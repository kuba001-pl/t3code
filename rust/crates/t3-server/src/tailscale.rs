//! The `tailscale` command (`packages/tailscale/src/tailscale.ts`): this machine's tailnet name,
//! and publishing a local port over Tailscale Serve.

use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde_json::Value;

use crate::host_address::{is_loopback_name, normalize_hostname};

pub const DEFAULT_SERVE_PORT: u16 = 443;
const STATUS_TIMEOUT: Duration = Duration::from_millis(3_500);
const SERVE_TIMEOUT: Duration = Duration::from_secs(10);
const REPAIR_INTERVAL: Duration = Duration::from_secs(30);

/// What a failed command's stderr says went wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Diagnostic {
    NoExistingHandler,
    NotLoggedIn,
    NotRunning,
    PermissionDenied,
    UnsupportedTarget,
    Unknown,
}

fn diagnose(stderr: &str) -> Option<Diagnostic> {
    static PATTERNS: LazyLock<Vec<(Regex, Diagnostic)>> = LazyLock::new(|| {
        [
            (r"(?i)handler does not exist", Diagnostic::NoExistingHandler),
            (
                r"(?i)not logged in|logged out|needs? login",
                Diagnostic::NotLoggedIn,
            ),
            (
                r"(?i)doesn't appear to be running|tailscaled\.service not running|tailscale is stopped|tailscaled: the system cannot find the file specified|failed to connect to local tailscale(?s:.*)(connection refused|no such file or directory|cannot find the file)",
                Diagnostic::NotRunning,
            ),
            (
                r"(?i)permission denied|access denied|must be root|operation not permitted",
                Diagnostic::PermissionDenied,
            ),
            (
                r"(?i)doesn't support connecting to remote destinations",
                Diagnostic::UnsupportedTarget,
            ),
        ]
        .into_iter()
        .map(|(pattern, diagnostic)| (Regex::new(pattern).expect("stderr pattern"), diagnostic))
        .collect()
    });
    if stderr.trim().is_empty() {
        return None;
    }
    let known = PATTERNS
        .iter()
        .find(|(pattern, _)| pattern.is_match(stderr));
    Some(known.map_or(Diagnostic::Unknown, |(_, diagnostic)| *diagnostic))
}

#[derive(Debug, thiserror::Error)]
pub enum TailscaleError {
    #[error("Failed to spawn tailscale {0}.")]
    Spawn(String),
    #[error("tailscale {command} exited with code {code}.")]
    Exit {
        command: String,
        code: i32,
        diagnostic: Option<Diagnostic>,
    },
    #[error("tailscale {0} timed out after {1}ms.")]
    Timeout(String, u128),
    #[error("Failed to decode tailscale status JSON.")]
    Unreadable,
    #[error(
        "Tailscale Serve needs HTTPS enabled on the tailnet. Enable HTTPS certificates at https://login.tailscale.com/admin/dns."
    )]
    HttpsDisabled,
}

async fn run(args: &[&str], timeout: Duration) -> Result<String, TailscaleError> {
    let command = args[0].to_owned();
    let executable = if cfg!(windows) {
        "tailscale.exe"
    } else {
        "tailscale"
    };
    let child = tokio::process::Command::new(executable)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| TailscaleError::Spawn(command.clone()))?;
    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| TailscaleError::Timeout(command.clone(), timeout.as_millis()))?
        .map_err(|_| TailscaleError::Spawn(command.clone()))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    Err(TailscaleError::Exit {
        command,
        code: output.status.code().unwrap_or(1),
        diagnostic: diagnose(&String::from_utf8_lossy(&output.stderr)),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub running: Option<bool>,
    pub magic_dns_name: Option<String>,
    pub tailnet_ipv4_addresses: Vec<String>,
    pub https_serve_enabled: Option<bool>,
}

fn parse_status(text: &str) -> Option<Status> {
    let status: Value = serde_json::from_str(text).ok()?;
    let status = status.as_object()?;
    let own = match status.get("Self") {
        None => None,
        Some(own) => Some(own.as_object()?),
    };
    let own = |key: &str| own.and_then(|own| own.get(key));
    Some(Status {
        running: status.get("BackendState").map(|state| state == "Running"),
        magic_dns_name: own("DNSName")
            .and_then(Value::as_str)
            .map(|name| {
                let name = name.trim();
                name.strip_suffix('.').unwrap_or(name).to_owned()
            })
            .filter(|name| !name.is_empty()),
        tailnet_ipv4_addresses: own("TailscaleIPs")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|address| {
                address
                    .parse::<std::net::Ipv4Addr>()
                    .is_ok_and(crate::host_address::is_shared_address_space)
            })
            .map(str::to_owned)
            .collect(),
        https_serve_enabled: own("CapMap")
            .and_then(Value::as_object)
            .map(|capabilities| capabilities.contains_key("https")),
    })
}

pub async fn status() -> Result<Status, TailscaleError> {
    parse_status(&run(&["status", "--json"], STATUS_TIMEOUT).await?)
        .ok_or(TailscaleError::Unreadable)
}

/// `readTailscaleSshEnabled`: the status does not say it for this machine itself. `tailscale down`
/// keeps `RunSSH` and clears `WantRunning`.
pub async fn ssh_enabled() -> bool {
    let Ok(preferences) = run(&["debug", "prefs"], STATUS_TIMEOUT).await else {
        return false;
    };
    serde_json::from_str::<Value>(&preferences).is_ok_and(|preferences| {
        preferences["RunSSH"] == true && preferences["WantRunning"] != false
    })
}

/// The exit node this machine's traffic goes through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExitNode {
    pub name: Option<String>,
}

fn parse_exit_node(text: &str) -> Option<ExitNode> {
    let status: Value = serde_json::from_str(text).ok()?;
    status.get("ExitNodeStatus")?.as_object()?;
    // The status names no node; the peer that is it does. Its DNS label follows a rename, which
    // the host name does not.
    let mut peers = status["Peer"]
        .as_object()
        .into_iter()
        .flat_map(|all| all.values());
    let peer = peers.find(|peer| peer["ExitNode"] == true);
    let field = |name: &str| {
        peer.and_then(|peer| peer[name].as_str())
            .unwrap_or_default()
    };
    let label = field("DNSName").split('.').next().unwrap_or_default();
    let name = if label.is_empty() {
        field("HostName").trim()
    } else {
        label
    };
    Some(ExitNode {
        name: (!name.is_empty()).then(|| name.to_owned()),
    })
}

/// `readTailscaleExitNode`; `None` without one, or without Tailscale.
pub async fn exit_node() -> Option<ExitNode> {
    crate::workspace::editor::which("tailscale")?;
    parse_exit_node(&run(&["status", "--json"], STATUS_TIMEOUT).await.ok()?)
}

pub fn https_base_url(magic_dns_name: &str, serve_port: u16) -> String {
    if serve_port == DEFAULT_SERVE_PORT {
        format!("https://{magic_dns_name}/")
    } else {
        format!("https://{magic_dns_name}:{serve_port}/")
    }
}

/// Where a Serve route leads: the server's bind address, without brackets, and its port.
#[derive(Debug, Clone)]
pub struct Target {
    pub host: String,
    pub port: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reach {
    Exact,
    /// A name, or both loopback families: it may lead to this server.
    Either,
}

fn reaches(hostname: &str, bind_host: &str) -> Option<Reach> {
    let mut address = normalize_hostname(hostname);
    if let Ok(v6) = address.parse::<std::net::Ipv6Addr>() {
        address = match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => v6.to_string(),
        };
    }
    if address.parse::<std::net::IpAddr>().is_err() && !address.contains(':') {
        return Some(Reach::Either);
    }
    if address == "::" {
        return matches!(bind_host, "127.0.0.1" | "::1").then_some(Reach::Either);
    }
    let address = if address == "0.0.0.0" {
        "127.0.0.1"
    } else {
        &address
    };
    (address == bind_host).then_some(Reach::Exact)
}

fn expand_proxy(proxy: &str) -> String {
    if !proxy.is_empty() && proxy.bytes().all(|byte| byte.is_ascii_digit()) {
        format!("http://127.0.0.1:{proxy}")
    } else if let Some(rest) = proxy.strip_prefix("https+insecure://") {
        format!("https://{rest}")
    } else if ["http://", "https://", "unix:"]
        .iter()
        .any(|scheme| proxy.starts_with(scheme))
    {
        proxy.to_owned()
    } else {
        format!("http://{proxy}")
    }
}

fn dialed(url: &str) -> Option<(String, u16)> {
    static PATTERN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(https?|tcp)://(?:[^@/?#]*@)?(\[[^\]]*\]|[^/?#:]*)(?::(\d*))?")
            .expect("address pattern")
    });
    let found = PATTERN.captures(url)?;
    let port = match found.get(3).map(|port| port.as_str()) {
        Some(port) if !port.is_empty() => port.parse().ok()?,
        _ if found[1].eq_ignore_ascii_case("https") => 443,
        _ => 80,
    };
    Some((found[2].to_owned(), port))
}

fn reaches_target(url: &str, target: &Target) -> Option<Reach> {
    let (host, port) = dialed(url)?;
    (port == target.port)
        .then(|| reaches(&host, &target.host))
        .flatten()
}

/// Whose the root route of a Serve port is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootHolder {
    Nobody,
    Ours,
    Other,
    /// A route to a local port nobody listens on any more.
    Dead,
}

#[derive(Debug, PartialEq, Eq)]
enum Holder {
    Ours,
    Other(Option<(String, u16)>),
}

/// `parseTailscaleServeRootHolders`: `None` when the status is not what Tailscale writes.
fn root_holders(text: &str, serve_port: u16, target: &Target) -> Option<Vec<Holder>> {
    let status: Value = serde_json::from_str(text).ok()?;
    if status.is_null() {
        return Some(Vec::new());
    }
    let status = status.as_object()?;
    let mut holders = Vec::new();
    if status
        .get("TCP")
        .and_then(|tcp| tcp.get(serve_port.to_string())?.get("TCPForward"))
        .is_some()
    {
        holders.push(Holder::Other(None));
    }
    for (host_port, site) in status
        .get("Web")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        let port = host_port
            .rsplit(':')
            .next()
            .and_then(|port| port.parse().ok());
        let Some(root) = site.get("Handlers").and_then(|handlers| handlers.get("/")) else {
            continue;
        };
        if port != Some(serve_port) {
            continue;
        }
        let Some(proxy) = root.get("Proxy").and_then(Value::as_str) else {
            holders.push(Holder::Other(None));
            continue;
        };
        let url = expand_proxy(proxy);
        holders.push(if reaches_target(&url, target).is_some() {
            Holder::Ours
        } else {
            Holder::Other(
                dialed(&url)
                    .filter(|(host, _)| is_loopback_name(host))
                    .map(|(host, port)| (normalize_hostname(&host), port)),
            )
        });
    }
    Some(holders)
}

async fn has_listener(host: &str, port: u16) -> bool {
    let connect = tokio::net::TcpStream::connect((host, port));
    matches!(
        tokio::time::timeout(Duration::from_secs(1), connect).await,
        Ok(Ok(_)) | Err(_)
    )
}

pub async fn root_holder(serve_port: u16, target: &Target) -> Result<RootHolder, TailscaleError> {
    let status = run(&["serve", "status", "--json"], SERVE_TIMEOUT).await?;
    let holders = root_holders(&status, serve_port, target).ok_or(TailscaleError::Unreadable)?;
    if holders.is_empty() {
        return Ok(RootHolder::Nobody);
    }
    if holders.contains(&Holder::Ours) {
        return Ok(RootHolder::Ours);
    }
    for holder in holders {
        let live = match holder {
            Holder::Other(Some((host, port))) => has_listener(&host, port).await,
            _ => true,
        };
        if live {
            return Ok(RootHolder::Other);
        }
    }
    Ok(RootHolder::Dead)
}

/// `ensureTailscaleServe`: publishes `http://<url_host>:<local_port>` on `serve_port`.
pub async fn ensure_serve(
    url_host: &str,
    local_port: u16,
    serve_port: u16,
) -> Result<(), TailscaleError> {
    // Without HTTPS on the tailnet, `serve` waits for the user to enable it in a browser.
    if status()
        .await
        .is_ok_and(|status| status.https_serve_enabled == Some(false))
    {
        return Err(TailscaleError::HttpsDisabled);
    }
    let https = format!("--https={serve_port}");
    let target = format!("http://{url_host}:{local_port}");
    run(&["serve", "--bg", &https, &target], SERVE_TIMEOUT).await?;
    Ok(())
}

/// `manageTailscaleServe`: publishes a running server, repairs the route while it runs, and takes
/// it down with it.
pub struct Published {
    url_host: String,
    target: Target,
    serve_port: u16,
    repair: tokio::task::JoinHandle<()>,
}

impl Published {
    pub async fn start(url_host: String, port: u16, serve_port: u16) -> Option<Self> {
        let target = Target {
            host: url_host.trim_matches(['[', ']']).to_owned(),
            port,
        };
        match root_holder(serve_port, &target).await {
            Ok(RootHolder::Other) => {
                eprintln!(
                    "Tailscale Serve left off; its port already serves another server or app"
                );
            }
            Err(_) => {
                eprintln!("Tailscale Serve left off; its current routes could not be read");
            }
            Ok(_) => match ensure_serve(&url_host, port, serve_port).await {
                Ok(()) => println!("Tailscale Serve configured on HTTPS port {serve_port}"),
                Err(TailscaleError::Exit {
                    diagnostic: Some(Diagnostic::UnsupportedTarget),
                    ..
                }) => {
                    eprintln!(
                        "Tailscale Serve left off; this Tailscale install can only proxy to \
                         localhost, not {url_host}. Bind --host 127.0.0.1 or 0.0.0.0 instead"
                    );
                    return None;
                }
                Err(error) => eprintln!("Failed to configure Tailscale Serve: {error}"),
            },
        }
        let repair = tokio::spawn({
            let (url_host, target) = (url_host.clone(), target.clone());
            async move {
                loop {
                    tokio::time::sleep(REPAIR_INTERVAL).await;
                    if let Ok(RootHolder::Nobody | RootHolder::Dead) =
                        root_holder(serve_port, &target).await
                        && ensure_serve(&url_host, port, serve_port).await.is_ok()
                    {
                        println!("Tailscale Serve repaired on HTTPS port {serve_port}");
                    }
                }
            }
        });
        Some(Self {
            url_host,
            target,
            serve_port,
            repair,
        })
    }

    /// Turns the route off, unless it is no longer known to be this server's.
    pub async fn stop(self) {
        self.repair.abort();
        let (serve, status) =
            tokio::join!(run(&["serve", "status", "--json"], SERVE_TIMEOUT), status());
        let ours = match (serve, status) {
            (Ok(serve), Ok(status)) => owns_root(&serve, &status, self.serve_port, &self.target),
            _ => false,
        };
        if !ours {
            println!(
                "Tailscale Serve left on; its root route is not known to lead to {}",
                self.url_host
            );
            return;
        }
        let https = format!("--https={}", self.serve_port);
        if let Err(error) = run(&["serve", &https, "--set-path=/", "off"], SERVE_TIMEOUT).await {
            eprintln!("Failed to disable Tailscale Serve: {error}");
        }
    }
}

/// Whether this machine's own root route on `serve_port` leads exactly to `target`.
fn owns_root(serve: &str, status: &Status, serve_port: u16, target: &Target) -> bool {
    let (Ok(serve), Some(name)) = (
        serde_json::from_str::<Value>(serve),
        status.magic_dns_name.as_deref(),
    ) else {
        return false;
    };
    let wanted = format!("{name}:{serve_port}");
    serve["Web"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(host_port, _)| host_port.eq_ignore_ascii_case(&wanted))
        .filter_map(|(_, site)| site["Handlers"]["/"]["Proxy"].as_str())
        .any(|proxy| reaches_target(&expand_proxy(proxy), target) == Some(Reach::Exact))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_serve_port_belongs_to_whoever_its_root_route_reaches() {
        let target = Target {
            host: "127.0.0.1".into(),
            port: 3773,
        };
        let holders = |proxy: &str| {
            let status = serde_json::json!({
                "Web": {"box.ts.net:443": {"Handlers": {"/": {"Proxy": proxy}}}}
            });
            root_holders(&status.to_string(), 443, &target)
        };
        assert_eq!(root_holders("null", 443, &target), Some(vec![]));
        assert_eq!(root_holders("[]", 443, &target), None);
        assert_eq!(holders("3773"), Some(vec![Holder::Ours]));
        assert_eq!(holders("http://localhost:3773"), Some(vec![Holder::Ours]));
        assert_eq!(
            holders("http://127.0.0.1:9000"),
            Some(vec![Holder::Other(Some(("127.0.0.1".into(), 9000)))])
        );
        assert_eq!(
            holders("http://10.0.0.2:3773"),
            Some(vec![Holder::Other(None)])
        );
    }
}
