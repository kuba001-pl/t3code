//! Whether other devices reach this environment through its tunnel, and if not, why
//! (`cloud/ConnectReachability.ts`).

use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{Value, json};

use super::config::RUNTIME_CONFIG;
use super::runtime::ConnectorFacts;
use super::{Connect, always_on};
use crate::tailscale::ExitNode;
use crate::time;

/// Where cloudflared finds the edge; QUIC and HTTP/2 both use this port.
const TUNNEL_EDGE_HOSTS: [&str; 2] = ["region1.v2.argotunnel.com", "region2.v2.argotunnel.com"];
const TUNNEL_EDGE_PORT: u16 = 7844;
const EDGE_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const ENDPOINT_TIMEOUT: Duration = Duration::from_secs(10);
const ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(2);
/// An address, so that this machine's DNS does not answer, and HTTPS, as some networks answer
/// for port 53 themselves.
const PUBLIC_DNS: &str = "https://1.1.1.1/dns-query";
const PUBLIC_DNS_TIMEOUT: Duration = Duration::from_secs(5);
/// cloudflared registers several connections within seconds; they are one change.
const READINESS_DEBOUNCE: Duration = Duration::from_secs(3);
/// DNS, the origin and the edge can fail without cloudflared noticing.
const RECHECK_INTERVAL: Duration = Duration::from_secs(300);
/// cloudflared can go on reporting connections the edge has dropped. A 530 can also pass, so it
/// is restarted only once that lasts, and later after each restart that did not help.
const DEAD_RESTART_AFTER: Duration = Duration::from_secs(120);
const DEAD_RESTART_AFTER_MAX: Duration = Duration::from_secs(3600);

const RESTART: &str = "Restart T3 Code. If it stays, run `t3 connect` again.";

#[derive(Debug, Clone, PartialEq, Eq)]
enum Probe {
    Status {
        status: u16,
        cloudflare_error: Option<String>,
    },
    /// Whether public DNS has the name, if that could be asked.
    DnsFailed {
        exists_publicly: Option<bool>,
    },
    Timeout,
    NetworkError,
}

/// What one check learned; `None` for a step that did not run.
#[derive(Default)]
struct Facts {
    tunnel_configured: bool,
    connector: Option<ConnectorFacts>,
    endpoint: Option<Probe>,
    edge_reachable: Option<bool>,
    exit_node: Option<ExitNode>,
}

/// `EnvironmentConnectReachability`.
#[derive(Debug, Clone, PartialEq)]
enum Outcome {
    Reachable {
        ready_connections: Option<f64>,
        protocol: Option<String>,
    },
    Unreachable {
        cause: &'static str,
        reason: String,
        hint: Option<String>,
        fix: String,
    },
}

fn exit_node_hint(exit_node: Option<&ExitNode>) -> Option<String> {
    let name = exit_node?.name.as_ref();
    let name = name.map_or_else(String::new, |name| format!(" \"{name}\""));
    Some(format!(
        "Tailscale exit node{name} is on. Traffic to Cloudflare goes through it."
    ))
}

fn unreachable(cause: &'static str, reason: &str, fix: &str, hint: Option<String>) -> Outcome {
    Outcome::Unreachable {
        cause,
        reason: reason.to_owned(),
        hint,
        fix: fix.to_owned(),
    }
}

/// `classifyReachability`: the answer every surface shows.
fn classify(facts: &Facts) -> Outcome {
    let hint = || exit_node_hint(facts.exit_node.as_ref());
    if !facts.tunnel_configured {
        // A running server reads the link `t3 connect` stores only when it starts.
        return unreachable(
            "not_linked",
            "The server has not set up a T3 Connect tunnel.",
            "Run `t3 connect`, then restart T3 Code so it applies the link.",
            None,
        );
    }
    let Some(connector) = &facts.connector else {
        return unreachable(
            "connector_not_running",
            "The tunnel client (cloudflared) is not running.",
            "Restart T3 Code. If it stays down, check the server log for relay client errors.",
            None,
        );
    };
    let (status, cloudflare_error) = match &facts.endpoint {
        Some(Probe::Status {
            status,
            cloudflare_error,
        }) => (Some(*status), cloudflare_error.as_deref()),
        _ => (None, None),
    };
    if status == Some(200) {
        return Outcome::Reachable {
            ready_connections: connector.ready_connections,
            protocol: connector.protocol.clone(),
        };
    }
    let dns_failed = matches!(facts.endpoint, Some(Probe::DnsFailed { .. }));
    // The edge test is TCP only, so it must not hide what is wrong when QUIC works, when the
    // tunnel answers, or when the name does not resolve.
    if facts.edge_reachable == Some(false)
        && status != Some(502)
        && connector.ready_connections.is_none_or(|ready| ready <= 0.0)
        && !dns_failed
    {
        let fix = if facts.exit_node.is_some() {
            format!(
                "tailscale set --exit-node=   (or allow outbound {TUNNEL_EDGE_PORT} on that network)"
            )
        } else {
            format!(
                "Allow outbound TCP and UDP port {TUNNEL_EDGE_PORT}, or turn off the VPN or firewall that blocks it."
            )
        };
        return unreachable(
            "edge_unreachable",
            &format!("Cloudflare's tunnel port ({TUNNEL_EDGE_PORT}) times out from this machine."),
            &fix,
            hint().or_else(|| Some("A VPN, proxy, or firewall may block it.".into())),
        );
    }
    if status == Some(502) {
        return unreachable(
            "origin_unreachable",
            "The tunnel is up, but it cannot reach the T3 server on this machine.",
            "Restart T3 Code so the tunnel uses the port the server listens on.",
            None,
        );
    }
    let endpoint = facts.endpoint.as_ref();
    let Some(endpoint) = endpoint.filter(|_| connector.ready_connections != Some(0.0)) else {
        return unreachable(
            "connector_not_ready",
            "cloudflared has not connected to Cloudflare yet.",
            "Wait a minute. If it stays, check the network and the server log.",
            None,
        );
    };
    match endpoint {
        // 1033: the tunnel has no live connector. Starting it again does not mend other codes.
        Probe::Status { status: 530, .. } if matches!(cloudflare_error, None | Some("1033")) => {
            unreachable(
                "no_connector",
                "Cloudflare has no live connection from this machine for the tunnel.",
                RESTART,
                None,
            )
        }
        Probe::Status { status: 530, .. } if cloudflare_error == Some("1016") => unreachable(
            "dns_failed",
            "The T3 Connect address no longer points to this machine's tunnel (Cloudflare error 1016). T3 Connect may have removed this environment.",
            "Link this environment again. Turn T3 Connect off and on in Settings > Sharing & access, or run `t3 connect link` and then restart T3 Code.",
            None,
        ),
        Probe::Status { status, .. } => {
            let code = cloudflare_error
                .map_or_else(String::new, |code| format!(" (Cloudflare error {code})"));
            unreachable(
                "unexpected_response",
                &format!("The T3 Connect address answered with HTTP {status}{code}."),
                RESTART,
                None,
            )
        }
        // A lookup before the relay published the name leaves a cached answer for half an hour.
        Probe::DnsFailed {
            exists_publicly: Some(true),
        } => unreachable(
            "dns_failed",
            "The T3 Connect address resolves in public DNS, but this network's DNS still has an old cached answer that it does not exist.",
            "Wait. The cached answer usually clears within about 30 minutes.",
            hint(),
        ),
        Probe::DnsFailed {
            exists_publicly: Some(false),
        } => unreachable(
            "dns_failed",
            "The T3 Connect address is missing from public DNS. The relay did not publish it.",
            RESTART,
            None,
        ),
        Probe::DnsFailed {
            exists_publicly: None,
        } => unreachable(
            "dns_failed",
            "The T3 Connect address does not resolve from this machine.",
            "Check the DNS settings on this machine or its VPN.",
            hint(),
        ),
        Probe::Timeout | Probe::NetworkError => unreachable(
            "timeout",
            "The T3 Connect address did not answer from this machine.",
            "Check the network, VPN, or proxy on this machine.",
            hint(),
        ),
    }
}

/// `connectReachabilityHelpUrl`.
fn help_url(cause: &str) -> String {
    let section = match cause {
        "not_linked" => "sign-in-account-or-link-problems",
        "edge_unreachable" => "port-7844-is-blocked-on-the-host",
        "origin_unreachable" | "unexpected_response" => {
            "the-tunnel-works-but-t3-code-does-not-answer"
        }
        "dns_failed" | "timeout" => "the-t3-connect-address-does-not-resolve-or-answer",
        _ => "the-hosts-tunnel-is-offline",
    };
    format!(
        "https://github.com/pingdotgg/t3code/blob/main/docs/user/t3-connect-troubleshooting.md#{section}"
    )
}

/// `formatConnectReachable`, for an answer that says `reachable`.
pub fn format_reachable(result: &Value) -> String {
    let mut parts = vec!["Tunnel connected".to_owned()];
    if let Some(count) = result["readyConnections"].as_i64() {
        parts.push(format!(
            "{count} connection{}",
            if count == 1 { "" } else { "s" }
        ));
    }
    if let Some(protocol) = result["protocol"].as_str().filter(|it| !it.is_empty()) {
        parts.push(protocol.to_uppercase());
    }
    parts.join(" · ")
}

/// `formatReachabilityFailure`: what the command line prints and the server logs.
pub fn format_failure(result: &Value) -> String {
    let field = |name: &str| result[name].as_str().unwrap_or_default();
    let mut lines = vec![
        "✕ T3 Connect is NOT reachable from other devices".to_owned(),
        format!("  {}", field("reason")),
    ];
    if let Some(hint) = result["hint"].as_str().filter(|hint| !hint.is_empty()) {
        lines.push(format!("  {hint}"));
    }
    lines.push(format!("  Fix: {}", field("fix")));
    lines.push(format!("  More info: {}", help_url(field("cause"))));
    lines.join("\n")
}

fn encode(outcome: &Outcome, checked_at: &str) -> Value {
    match outcome {
        Outcome::Reachable {
            ready_connections,
            protocol,
        } => json!({
            "status": "reachable",
            "checkedAt": checked_at,
            "readyConnections": ready_connections.map(|count| count as i64),
            "protocol": protocol,
        }),
        Outcome::Unreachable {
            cause,
            reason,
            hint,
            fix,
        } => json!({
            "status": "unreachable",
            "checkedAt": checked_at,
            "cause": cause,
            "reason": reason,
            "hint": hint,
            "fix": fix,
        }),
    }
}

struct Checked {
    /// Checks rank by their start, so a slow one cannot replace a newer result.
    order: u64,
    /// Turning T3 Connect off and on stores the same tunnel but starts another relay client.
    tunnel: (bool, Option<u32>),
    result: Value,
}

#[derive(Clone, Copy)]
struct Streak {
    pid: u32,
    since: Instant,
    order: u64,
}

/// A relay client whose tunnel the edge says is dead. A healthy check ends what began before it.
#[derive(Clone, Copy)]
struct Dead {
    streak: Option<Streak>,
    restart_after: Duration,
    restart_order: u64,
}

#[derive(Default)]
struct Results {
    latest: Option<Checked>,
    started: u64,
    last_healthy: u64,
}

pub struct Reachability {
    results: Mutex<Results>,
    dead: tokio::sync::Mutex<Dead>,
}

impl Default for Reachability {
    fn default() -> Self {
        Self {
            results: Mutex::default(),
            dead: tokio::sync::Mutex::new(Dead {
                streak: None,
                restart_after: DEAD_RESTART_AFTER,
                restart_order: 0,
            }),
        }
    }
}

impl Reachability {
    fn results(&self) -> std::sync::MutexGuard<'_, Results> {
        self.results.lock().expect("reachability results")
    }

    /// The last result, if it is about the tunnel that runs now.
    pub fn latest(&self, configured: bool, pid: Option<u32>) -> Option<Value> {
        let results = self.results();
        let latest = results.latest.as_ref()?;
        (latest.tunnel == (configured, pid)).then(|| latest.result.clone())
    }

    fn is_latest(&self, order: u64) -> bool {
        let latest = &self.results().latest;
        latest.as_ref().is_none_or(|latest| latest.order <= order)
    }

    /// Restarts a relay client that has been dead for long enough. The streak that began with this
    /// check, and when to look again.
    async fn restart_dead(
        &self,
        connect: &Connect,
        dead_pid: Option<u32>,
        order: u64,
    ) -> Option<Duration> {
        let mut dead = self.dead.lock().await;
        let healthy = self.results().last_healthy;
        dead.streak = dead.streak.filter(|streak| streak.order > healthy);
        if dead.restart_order <= healthy {
            dead.restart_after = DEAD_RESTART_AFTER;
        }
        if !self.is_latest(order) {
            return None;
        }
        let Some(pid) = dead_pid else {
            dead.streak = None;
            return None;
        };
        let Some(streak) = dead.streak.filter(|streak| streak.pid == pid) else {
            dead.streak = Some(Streak {
                pid,
                since: Instant::now(),
                order,
            });
            return Some(dead.restart_after);
        };
        if streak.since.elapsed() < dead.restart_after {
            return None;
        }
        // Another check can prove it healthy while this one waits for its turn.
        let still_dead =
            async { self.is_latest(order) && self.results().last_healthy < streak.order };
        if connect.runtime.restart(pid, still_dead).await {
            *dead = Dead {
                streak: None,
                restart_after: (dead.restart_after * 2).min(DEAD_RESTART_AFTER_MAX),
                restart_order: order,
            };
        }
        None
    }
}

/// `existsInPublicDns`: status 0 means the name exists, 3 that it does not.
async fn exists_in_public_dns(connect: &Connect, hostname: &str) -> Option<bool> {
    let url = url::Url::parse_with_params(PUBLIC_DNS, [("name", hostname), ("type", "A")]).ok()?;
    let response = connect
        .http
        .get(url)
        .header("accept", "application/dns-json")
        .timeout(PUBLIC_DNS_TIMEOUT)
        .send();
    let answer: Value = response.await.ok()?.json().await.ok()?;
    match answer["Status"].as_f64() {
        Some(0.0) => Some(true),
        Some(3.0) => Some(false),
        _ => None,
    }
}

async fn probe_endpoint(connect: &Connect, hostname: &str) -> Probe {
    static CODE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?i)error[_ ]code"?:\s*(\d{4})"#).expect("error code"));
    static NO_REDIRECTS: LazyLock<reqwest::Client> = LazyLock::new(|| {
        // Like the relay's own check: a redirect is the endpoint's answer.
        crate::http_client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("a client with only a redirect policy builds")
    });
    let request = NO_REDIRECTS
        .get(format!("https://{hostname}/.well-known/t3/environment"))
        .header("accept", "application/json")
        .send();
    let response = match tokio::time::timeout(ENDPOINT_TIMEOUT, request).await {
        Err(_) => return Probe::Timeout,
        Ok(Ok(response)) => response,
        Ok(Err(_)) => {
            // Whether it was the name that failed, the resolver says better than the client.
            let looked_up = tokio::net::lookup_host((hostname, 443)).await;
            let Some(problem) = looked_up.err().map(|error| error.to_string()) else {
                return Probe::NetworkError;
            };
            // Only an answer that the name does not exist can be a cached one.
            let not_found = ["not known", "No address associated", "resource busy"]
                .iter()
                .any(|text| problem.contains(text));
            return Probe::DnsFailed {
                exists_publicly: if not_found {
                    exists_in_public_dns(connect, hostname).await
                } else {
                    None
                },
            };
        }
    };
    let status = response.status().as_u16();
    if status != 530 {
        return Probe::Status {
            status,
            cloudflare_error: None,
        };
    }
    let body = tokio::time::timeout(ERROR_BODY_TIMEOUT, response.text()).await;
    let body = body.ok().and_then(Result::ok).unwrap_or_default();
    Probe::Status {
        status,
        cloudflare_error: CODE.captures(&body).map(|code| code[1].to_owned()),
    }
}

async fn edge_is_reachable() -> bool {
    let open = |host: &'static str| async move {
        let stream = tokio::net::TcpStream::connect((host, TUNNEL_EDGE_PORT));
        matches!(
            tokio::time::timeout(EDGE_CONNECT_TIMEOUT, stream).await,
            Ok(Ok(_))
        )
    };
    let (first, second) = tokio::join!(open(TUNNEL_EDGE_HOSTS[0]), open(TUNNEL_EDGE_HOSTS[1]));
    first || second
}

async fn gather(connect: &Connect) -> Facts {
    let mut facts = Facts {
        tunnel_configured: matches!(connect.secrets.get(RUNTIME_CONFIG), Ok(Some(_))),
        ..Facts::default()
    };
    if !facts.tunnel_configured {
        return facts;
    }
    facts.connector = connect.runtime.inspect().await;
    let Some(connector) = &facts.connector else {
        return facts;
    };
    let ready = connector.ready_connections;
    if let Some(hostname) = connector.hostname.as_ref().filter(|_| ready != Some(0.0)) {
        facts.endpoint = Some(probe_endpoint(connect, hostname).await);
    }
    let status = match &facts.endpoint {
        Some(Probe::Status { status, .. }) => Some(*status),
        _ => None,
    };
    if status == Some(200) {
        return facts;
    }
    // Only what can change the answer is asked.
    let dns_failed = matches!(facts.endpoint, Some(Probe::DnsFailed { .. }));
    let ask_edge = status != Some(502) && ready.unwrap_or(0.0) == 0.0 && !dns_failed;
    let ask_exit_node = matches!(
        facts.endpoint,
        Some(
            Probe::Timeout
                | Probe::NetworkError
                | Probe::DnsFailed {
                    exists_publicly: None | Some(true)
                }
        )
    );
    let edge = async {
        if ask_edge {
            Some(edge_is_reachable().await)
        } else {
            None
        }
    };
    let exit_node = async {
        if ask_exit_node {
            crate::tailscale::exit_node().await
        } else {
            None
        }
    };
    (facts.edge_reachable, facts.exit_node) = tokio::join!(edge, exit_node);
    if !ask_exit_node && facts.edge_reachable == Some(false) {
        facts.exit_node = crate::tailscale::exit_node().await;
    }
    facts
}

/// Runs a check now. Boxed, as a dead relay client has it run again.
pub fn check(connect: &Arc<Connect>) -> std::pin::Pin<Box<dyn Future<Output = Value> + Send + '_>> {
    Box::pin(async move {
        let reachability = &connect.reachability;
        let order = {
            let mut results = reachability.results();
            results.started += 1;
            results.started
        };
        let facts = gather(connect).await;
        let outcome = classify(&facts);
        let result = encode(&outcome, &time::now_iso());
        let cause = match &outcome {
            Outcome::Reachable { .. } => None,
            Outcome::Unreachable { cause, .. } => Some(*cause),
        };
        // Without T3 Connect nothing measures this, so a running server counts as answering.
        if matches!(cause, None | Some("not_linked")) {
            always_on::save(&connect.secrets);
        }
        let previous = {
            let mut results = reachability.results();
            if cause.is_none() {
                results.last_healthy = results.last_healthy.max(order);
            }
            let newer = results.latest.as_ref().is_some_and(|it| it.order > order);
            if newer {
                return result;
            }
            let pid = facts.connector.as_ref().map(|connector| connector.pid);
            results.latest.replace(Checked {
                order,
                tunnel: (facts.tunnel_configured, pid),
                result: result.clone(),
            })
        };
        let dead = facts.connector.as_ref().filter(|connector| {
            cause == Some("no_connector") && connector.ready_connections.unwrap_or(0.0) > 0.0
        });
        let pid = dead.map(|connector| connector.pid);
        if let Some(after) = reachability.restart_dead(connect, pid, order).await {
            // Nothing else would look before the next regular check.
            let connect = connect.clone();
            tokio::spawn(async move {
                tokio::time::sleep(after).await;
                let streak = connect.reachability.dead.lock().await.streak;
                if streak.is_some_and(|streak| streak.order == order) {
                    check(&connect).await;
                }
            });
        }
        let unchanged = previous.is_some_and(|previous| {
            previous.result["status"] == result["status"]
                && previous.result["cause"] == result["cause"]
        });
        if !unchanged && cause != Some("not_linked") {
            if cause.is_some() {
                eprintln!("\n{}", format_failure(&result));
            } else {
                eprintln!(
                    "T3 Connect is reachable from other devices. {}",
                    format_reachable(&result)
                );
            }
        }
        result
    })
}

/// Checks whenever the tunnel's readiness changes, and every five minutes.
pub fn start(connect: &Arc<Connect>) {
    let watched = connect.clone();
    tokio::spawn(async move {
        loop {
            watched.runtime.readiness_changed().await;
            debounce(READINESS_DEBOUNCE, || watched.runtime.readiness_changed()).await;
            check(&watched).await;
        }
    });
    let connect = connect.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(RECHECK_INTERVAL).await;
            check(&connect).await;
        }
    });
}

/// Returns once `next` has been quiet for `quiet`.
pub(super) async fn debounce<F: Future<Output = ()>>(quiet: Duration, mut next: impl FnMut() -> F) {
    while tokio::time::timeout(quiet, next()).await.is_ok() {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_names_what_the_facts_show() {
        let connector = |ready| ConnectorFacts {
            pid: 1,
            ready_connections: ready,
            hostname: Some("x.example".into()),
            origin: None,
            protocol: Some("quic".into()),
        };
        let status = |status, error: Option<&str>| {
            Some(Probe::Status {
                status,
                cloudflare_error: error.map(str::to_owned),
            })
        };
        let cause = |ready, endpoint, edge_reachable| {
            let facts = Facts {
                tunnel_configured: true,
                connector: Some(connector(ready)),
                endpoint,
                edge_reachable,
                exit_node: None,
            };
            match classify(&facts) {
                Outcome::Reachable { .. } => "reachable",
                Outcome::Unreachable { cause, .. } => cause,
            }
        };
        let gone = |exists_publicly| Some(Probe::DnsFailed { exists_publicly });
        assert_eq!(cause(Some(4.0), status(200, None), None), "reachable");
        assert_eq!(cause(Some(0.0), None, Some(true)), "connector_not_ready");
        assert_eq!(cause(Some(0.0), None, Some(false)), "edge_unreachable");
        assert_eq!(
            cause(None, status(502, None), Some(false)),
            "origin_unreachable"
        );
        assert_eq!(cause(Some(4.0), status(530, None), None), "no_connector");
        assert_eq!(
            cause(Some(4.0), status(530, Some("1016")), None),
            "dns_failed"
        );
        assert_eq!(
            cause(Some(4.0), status(530, Some("1020")), None),
            "unexpected_response"
        );
        assert_eq!(cause(None, gone(Some(false)), Some(false)), "dns_failed");
        assert_eq!(
            cause(Some(4.0), Some(Probe::Timeout), Some(false)),
            "timeout"
        );
    }
}
