//! `t3 pair` (`cli/pair.ts`): a one-time pairing link for the server running on a T3 home, found
//! through what it wrote down and confirmed to answer.

use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use crate::host::managed_policy;
use crate::tailscale::{self, Diagnostic, RootHolder, TailscaleError, Target};
use crate::{auth, host_address, startup};

use super::invocation::{host_cli_command, shell_word};
use super::parser::Args;
use super::running_server::live_runtime_state;
use super::{Failure, Outcome};

const PROBE_TIMEOUT: Duration = Duration::from_millis(2_500);
/// Tailscale's first HTTPS request may take seconds to provision a certificate.
const TAILSCALE_PROBE_ATTEMPTS: usize = 5;
const PROTOCOL_VERSION: i64 = 2;

/// Whether a `.git` file belongs to a linked worktree: its gitdir is `…/worktrees/<name>`.
fn points_at_linked_worktree(contents: &str) -> bool {
    let Some(gitdir) = contents
        .lines()
        .find_map(|line| line.trim().strip_prefix("gitdir:"))
    else {
        return false;
    };
    let gitdir = gitdir.trim().replace('\\', "/");
    let mut segments: Vec<&std::ffi::OsStr> = Vec::new();
    for part in Path::new(&gitdir).components() {
        match part {
            Component::Normal(name) => segments.push(name),
            Component::ParentDir if !segments.is_empty() => {
                segments.pop();
            }
            _ => {}
        }
    }
    segments.len() >= 3 && segments[segments.len() - 2] == "worktrees"
}

/// `resolveWorktreeT3Home`: the `.t3` of the linked worktree around `cwd`, existing or not.
pub fn worktree_home(cwd: &Path) -> Option<PathBuf> {
    let root = cwd
        .ancestors()
        .find(|dir| std::fs::metadata(dir.join(".git")).is_ok())?;
    let git = root.join(".git");
    let linked = git.is_file()
        && std::fs::read_to_string(&git).is_ok_and(|text| points_at_linked_worktree(&text));
    linked.then(|| root.join(".t3"))
}

enum Probe {
    Descriptor(Value),
    Unreachable,
    NotT3,
}

async fn probe(http: &reqwest::Client, base: &str) -> Probe {
    let Some(url) = url::Url::parse(base)
        .ok()
        .and_then(|base| base.join("/.well-known/t3/environment").ok())
    else {
        return Probe::Unreachable;
    };
    let Ok(Ok(response)) = tokio::time::timeout(PROBE_TIMEOUT, http.get(url).send()).await else {
        return Probe::Unreachable;
    };
    // Gateway errors identify stale proxy mappings that pairing may repair.
    if matches!(response.status().as_u16(), 502..=504) {
        return Probe::Unreachable;
    }
    if !response.status().is_success() {
        return Probe::NotT3;
    }
    match response.json::<Value>().await {
        Ok(descriptor)
            if ["environmentId", "label", "serverVersion"]
                .iter()
                .all(|key| descriptor[key].is_string()) =>
        {
            Probe::Descriptor(descriptor)
        }
        _ => Probe::NotT3,
    }
}

/// A server that runs and answers.
pub struct Running {
    pub state_dir: PathBuf,
    /// What it wrote down (`server-runtime.json`).
    pub state: Value,
    pub descriptor: Value,
    dev_state: bool,
}

impl Running {
    fn text(&self, key: &str) -> Option<&str> {
        self.state[key].as_str()
    }

    pub fn origin(&self) -> &str {
        self.text("origin").unwrap_or_default()
    }

    fn port(&self) -> u16 {
        self.state["port"]
            .as_u64()
            .and_then(|port| port.try_into().ok())
            .unwrap_or_default()
    }

    fn private_network_only(&self) -> bool {
        self.state["privateNetworkOnly"] == true
    }

    /// `resolveDirectPairingBaseUrl`.
    fn direct_url(&self) -> String {
        self.text("devUrl").map_or_else(
            || {
                host_address::connection_string(
                    self.text("host"),
                    self.port(),
                    self.private_network_only(),
                )
            },
            str::to_owned,
        )
    }
}

/// `discoverPairTarget`.
async fn discover(http: &reqwest::Client, base_dir: Option<&str>) -> Result<Running, Failure> {
    let explicit = base_dir.filter(|dir| !dir.trim().is_empty());
    let cwd = std::env::current_dir().unwrap_or_default();
    // Inside a linked worktree only its own `.t3` counts: this build's schema may be ahead of the
    // one the shared home is on.
    let worktree = match explicit {
        Some(_) => None,
        None => worktree_home(&cwd),
    };
    let in_linked_worktree = worktree.is_some();
    let base = match worktree {
        Some(home) => home,
        None => crate::config::ServerConfig::base_dir_from(explicit.map(str::to_owned))?,
    };
    let mut checked = String::new();
    for variant in ["userdata", "dev"] {
        let state_dir = base.join(variant);
        checked.push_str(&format!(
            "\n  checked {}",
            state_dir.join("server-runtime.json").display()
        ));
        // A dead server's port may be another's by now, whose database this is not.
        let Some(state) = live_runtime_state(&state_dir) else {
            continue;
        };
        let origin = state["origin"].as_str().unwrap_or_default();
        if let Probe::Descriptor(descriptor) = probe(http, origin).await {
            return Ok(Running {
                state_dir,
                state,
                descriptor,
                dev_state: variant == "dev",
            });
        }
    }
    let args: Vec<&str> = explicit
        .map(|dir| vec!["--base-dir", dir])
        .unwrap_or_default();
    let elsewhere = if in_linked_worktree {
        "\nIn a linked worktree, pass --base-dir to pair with a server outside it."
    } else {
        ""
    };
    Err(Failure::error(
        "NoRunningServerError",
        format_args!(
            "No running T3 Code server found.{checked}{elsewhere}\nStart one with `{}`, or \
             connect this machine with T3 Connect: `{}`.",
            host_cli_command("serve", &args),
            host_cli_command("connect", &args)
        ),
    ))
}

fn check_protocol(running: &Running, base_dir: Option<&str>) -> Outcome {
    let protocol = running.descriptor["orchestrationProtocolVersion"]
        .as_i64()
        .unwrap_or(1);
    if protocol == PROTOCOL_VERSION {
        return Ok(());
    }
    let version = running.descriptor["serverVersion"]
        .as_str()
        .unwrap_or_default();
    let base_dir = base_dir
        .filter(|dir| !dir.trim().is_empty())
        .map(|dir| format!(" --base-dir {}", shell_word(dir)))
        .unwrap_or_default();
    Err(Failure::error(
        "IncompatibleServerProtocolError",
        format_args!(
            "The running T3 Code server ({version}) speaks orchestration protocol {protocol}, but \
             this CLI speaks protocol {PROTOCOL_VERSION}.\nPair with the matching CLI instead: \
             `npx t3@{version} pair{base_dir}`."
        ),
    ))
}

/// Where Tailscale Serve leads: the web origin of a dev server, which proxies the backend.
fn local_target(running: &Running) -> Result<(Option<String>, u16), Failure> {
    if let Some(dev_url) = running.text("devUrl") {
        let url = url::Url::parse(dev_url).ok();
        let Some(url) = url.filter(|url| url.scheme() == "http") else {
            return Err(Failure::error(
                "DevServerNotProxiableError",
                format_args!(
                    "Tailscale Serve can only proxy plain-HTTP local targets, and this dev server \
                     runs at {dev_url}. Pair without --tailscale instead."
                ),
            ));
        };
        let host = url.host_str().unwrap_or_default().to_owned();
        let local = host != "[::1]" && host_address::is_loopback_name(&host);
        return Ok(((!local).then_some(host), url.port().unwrap_or(80)));
    }
    let host = running
        .text("host")
        .filter(|host| !crate::config::is_wildcard_host(host))
        .map(crate::config::format_host_for_url);
    Ok((host, running.port()))
}

fn unavailable(_: TailscaleError) -> Failure {
    Failure::error(
        "TailscaleUnavailableError",
        "Could not talk to Tailscale. Is tailscaled running? Try `tailscale status`.",
    )
}

fn occupied(serve_port: u16) -> Failure {
    Failure::error(
        "ServePortOccupiedError",
        format_args!(
            "HTTPS port {serve_port} on the tailnet already serves something that is not a T3 Code \
             server. Pass --tailscale-serve-port to publish this one on another port."
        ),
    )
}

/// `resolveTailscalePairingBase`: the tailnet address of `running`, published there if need be.
async fn publish(
    http: &reqwest::Client,
    running: &Running,
    serve_port: u16,
    notes: &mut Vec<String>,
) -> Result<String, Failure> {
    let status = tailscale::status().await.map_err(unavailable)?;
    let Some(name) = status.magic_dns_name else {
        return Err(Failure::error(
            "MagicDnsNameMissingError",
            "This machine has no MagicDNS name. Run `tailscale up` and enable MagicDNS.",
        ));
    };
    if status.https_serve_enabled == Some(false) {
        return Err(Failure::error(
            "TailscaleServeNotEnabledError",
            "Tailscale Serve is not enabled on your tailnet. Enable HTTPS certificates at \
             https://login.tailscale.com/admin/dns, then run this command again.",
        ));
    }
    let base = tailscale::https_base_url(&name, serve_port);
    let same = |descriptor: &Value| {
        if descriptor["environmentId"] == running.descriptor["environmentId"] {
            return Ok(());
        }
        Err(Failure::error(
            "ServesOtherEnvironmentError",
            format_args!(
                "Tailscale Serve on HTTPS port {serve_port} already fronts a different T3 Code \
                 server. Pass --tailscale-serve-port to publish this one on another port."
            ),
        ))
    };
    // Only unreachable ports or this environment's mappings are safe to reconfigure.
    match probe(http, &base).await {
        Probe::Descriptor(descriptor) => {
            same(&descriptor)?;
            // A dev backend answers here too, but /pair needs the web origin.
            if running.text("devUrl").is_none() {
                return Ok(base);
            }
        }
        Probe::NotT3 => return Err(occupied(serve_port)),
        Probe::Unreachable => {}
    }
    let (host, port) = local_target(running)?;
    let url_host = host.as_deref().unwrap_or("127.0.0.1");
    // The probe also fails when this machine cannot reach its own MagicDNS name, so the Serve
    // configuration decides whether the port is free.
    let target = Target {
        host: url_host.trim_matches(['[', ']']).to_owned(),
        port,
    };
    let holder = tailscale::root_holder(serve_port, &target)
        .await
        .map_err(unavailable)?;
    if holder == RootHolder::Other {
        return Err(occupied(serve_port));
    }
    if let Err(error) = tailscale::ensure_serve(url_host, port, serve_port).await {
        let diagnostic = match &error {
            TailscaleError::Exit { diagnostic, .. } => *diagnostic,
            _ => None,
        };
        return Err(match (diagnostic, &host) {
            (Some(Diagnostic::UnsupportedTarget), Some(host)) => Failure::error(
                "TailscaleServeTargetRefusedError",
                format_args!(
                    "This Tailscale install can only proxy to localhost, and the server listens \
                     on {host}. Restart it with `--host 127.0.0.1` or `--host 0.0.0.0`, then run \
                     this command again."
                ),
            ),
            // Only Linux tailscaled has an operator; elsewhere a denial needs another fix.
            (Some(Diagnostic::PermissionDenied), _) if cfg!(target_os = "linux") => Failure::error(
                "TailscaleOperatorRequiredError",
                "Tailscale refused the Serve config because this user is not its operator. Run \
                 `sudo tailscale set --operator=$USER` once, then run this command again.",
            ),
            _ => Failure::error(
                "TailscaleServeFailedError",
                format_args!(
                    "tailscale serve failed for HTTPS port {serve_port}. Run `tailscale serve \
                     --https={serve_port} --bg <local-url>` by hand to see why."
                ),
            ),
        });
    }
    notes.push(format!(
        "Tailscale Serve now maps {base} to this server and persists across restarts. Remove it \
         with `tailscale serve --https={serve_port} --set-path=/ off`."
    ));
    for _ in 0..TAILSCALE_PROBE_ATTEMPTS {
        if let Probe::Descriptor(descriptor) = probe(http, &base).await {
            same(&descriptor)?;
            return Ok(base);
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    notes.push(
        "The HTTPS endpoint has not answered yet. First use can take a moment while Tailscale \
         provisions certificates."
            .into(),
    );
    Ok(base)
}

pub async fn run(args: &Args) -> Outcome {
    let base_dir = args.text("base-dir");
    let http = crate::http_client::builder()
        .build()
        .map_err(|error| Failure::error("HttpClientError", error))?;
    let running = discover(&http, base_dir).await?;
    check_protocol(&running, base_dir)?;
    let mut notes = Vec::new();
    let base = if args.flag("tailscale") {
        // Serve stays on after this command exits, so refuse before turning it on.
        let policy = managed_policy::load(&managed_policy::path())
            .map_err(|message| Failure::error("ManagedPolicyFileError", message))?;
        if let Some(policy) = &policy
            && !managed_policy::allows_remote_clients(&policy.document)
        {
            return Err(Failure::error(
                "ManagedPolicyRefusedError",
                managed_policy::refused(
                    &policy.document,
                    "remote clients",
                    Some("so Tailscale Serve cannot be turned on"),
                ),
            ));
        }
        let serve_port = args
            .port("tailscale-serve-port")
            .unwrap_or(tailscale::DEFAULT_SERVE_PORT);
        publish(&http, &running, serve_port, &mut notes).await?
    } else {
        let base = running.direct_url();
        let loopback = url::Url::parse(&base)
            .is_ok_and(|url| url.host_str().is_some_and(host_address::is_loopback_name));
        if loopback {
            notes.push(
                "This URL is only reachable from this machine. To reach it from your other \
                 devices, run `t3 up`, or re-run with --tailscale."
                    .to_owned(),
            );
        } else if running.private_network_only() {
            notes.push(
                "This URL works only from this machine's local network. From elsewhere, re-run \
                 with --tailscale or use T3 Connect."
                    .to_owned(),
            );
        }
        if running.dev_state && running.text("devUrl").is_none() {
            notes.push(
                "This dev server did not record its web URL; restart it so pairing can go through \
                 the web origin."
                    .to_owned(),
            );
        }
        base
    };
    let connection = rusqlite::Connection::open(running.state_dir.join("statev2.sqlite"))?;
    connection.busy_timeout(Duration::from_secs(5))?;
    let link = auth::create_pairing_link(
        &connection,
        &super::auth::scopes(args),
        auth::PAIRING_LINK_SUBJECT,
        Some(args.text("label").unwrap_or("t3 pair")),
        args.int("ttl").unwrap_or(auth::PAIRING_TTL_MS),
    )?;
    let pairing_url = auth::pairing_url(&base, &link.credential);
    println!(
        "Pairing with {} ({}).\n\n{}\n",
        running.descriptor["label"].as_str().unwrap_or_default(),
        running.origin(),
        startup::terminal_qr_code(&pairing_url)
    );
    println!("Pairing URL: {pairing_url}");
    println!("App link: {}", auth::pairing_app_link(&pairing_url));
    println!("Token: {}", link.credential);
    println!("Expires: {}", crate::time::format_iso(link.expires_at_ms));
    for note in notes {
        println!("\nNote: {note}");
    }
    println!();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_linked_worktree_has_a_home_of_its_own() {
        assert!(points_at_linked_worktree(
            "gitdir: /repo/.git/worktrees/a\n"
        ));
        assert!(points_at_linked_worktree(
            "gitdir: ../../bare.git/worktrees/a/"
        ));
        // A submodule's `.git` is a file too.
        assert!(!points_at_linked_worktree("gitdir: ../.git/modules/a"));
        assert!(!points_at_linked_worktree("worktrees/a"));
    }
}
