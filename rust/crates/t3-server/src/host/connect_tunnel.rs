//! The part of T3 Connect's managed tunnel (`cloud/ManagedEndpointRuntime.ts`,
//! `CloudLink.startManagedTunnelIfOriginConfirmed`) that guest links need: at startup a tunnel
//! whose origin the relay confirmed for this listener runs its relay client (`cloudflared`), and
//! `inspectConnector` reads the hostname it serves from the client's metrics `/config`. Linking,
//! recovery and the relay itself belong to the T3 Connect port.

use std::path::Path;
use std::process::Stdio;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use regex::Regex;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};

const RUNTIME_CONFIG: &str = "cloud-endpoint-runtime-config";
const CONFIRMED_ORIGIN: &str = "cloud-endpoint-confirmed-origin";
const METRICS_REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

static METRICS_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\bStarting metrics server on (127\.0\.0\.1:\d+)/metrics\b").expect("metrics line")
});

struct Active {
    child: Child,
    metrics: Option<String>,
}

static ACTIVE: Mutex<Option<Active>> = Mutex::new(None);

fn text(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// `RelayManagedEndpointRuntimeConfig`, decoded: provider, token, tunnel id and name.
fn decode_config(value: &Value) -> Option<(String, String, Option<String>, Option<String>)> {
    let provider = value.get("providerKind")?.as_str()?.to_owned();
    if !matches!(provider.as_str(), "cloudflare_tunnel" | "manual") {
        return None;
    }
    Some((
        provider,
        text(value, "connectorToken")?,
        text(value, "tunnelId"),
        text(value, "tunnelName"),
    ))
}

/// Starts the relay client when the stored runtime config and the origin the relay confirmed
/// for it match this listener (`startManagedTunnelIfOriginConfirmed`). Failures only log.
pub async fn start_if_origin_confirmed(base_dir: &Path, secrets_dir: &Path, host: &str, port: u16) {
    let store = crate::secrets::SecretStore::new(secrets_dir.to_path_buf());
    let read = |name: &str| {
        store
            .get(name)
            .ok()
            .flatten()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
    };
    let (Some(runtime), Some(marker)) = (read(RUNTIME_CONFIG), read(CONFIRMED_ORIGIN)) else {
        return;
    };
    let Some(config) = decode_config(&runtime) else {
        return;
    };
    if config.0 != "cloudflare_tunnel" {
        return;
    }
    // The tunnel's ingress targets the origin the relay confirmed; any other port can be held
    // by another process, so only a confirmed match for this config and listener starts it.
    let origin = &marker["origin"];
    if decode_config(&marker["config"]).as_ref() != Some(&config)
        || origin.get("localHttpHost").and_then(Value::as_str) != Some(host)
        || origin.get("localHttpPort").and_then(Value::as_u64) != Some(u64::from(port))
    {
        return;
    }
    let executable = super::relay_client::resolve(base_dir).await;
    if executable.get("status").and_then(Value::as_str) != Some("available") {
        eprintln!("T3 Connect: the relay client is not installed; the tunnel was not started.");
        return;
    }
    let Some(path) = executable.get("executablePath").and_then(Value::as_str) else {
        return;
    };
    let mut command = Command::new(path);
    command
        .args([
            "tunnel",
            "--no-autoupdate",
            "--loglevel",
            "info",
            "--output",
            "default",
            "--metrics",
            "127.0.0.1:0",
            "run",
        ])
        .env("TUNNEL_TOKEN", &config.1)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // cloudflared otherwise still offers the edge classical P-256 key agreement; the user's own
    // value wins.
    if std::env::var("TUNNEL_POST_QUANTUM").map_or(true, |v| v.trim().is_empty()) {
        command.env("TUNNEL_POST_QUANTUM", "true");
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            eprintln!("T3 Connect: failed to start the relay client: {error}");
            return;
        }
    };
    let outputs = [
        child
            .stdout
            .take()
            .map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Send + Unpin>),
        child
            .stderr
            .take()
            .map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Send + Unpin>),
    ];
    *ACTIVE.lock().expect("tunnel") = Some(Active {
        child,
        metrics: None,
    });
    for output in outputs.into_iter().flatten() {
        tokio::spawn(async move {
            let mut lines = BufReader::new(output).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(address) = METRICS_LINE.captures(&line).map(|c| c[1].to_owned())
                    && let Some(active) = ACTIVE.lock().expect("tunnel").as_mut()
                    && active.metrics.is_none()
                {
                    active.metrics = Some(address);
                }
            }
        });
    }
}

/// `inspectConnector().hostname`: the hostname the running relay client's ingress serves, or
/// `None` without a running client, its metrics address, or a hostname rule.
pub async fn hostname() -> Option<String> {
    let metrics = {
        let mut active = ACTIVE.lock().expect("tunnel");
        let active = active.as_mut()?;
        if !matches!(active.child.try_wait(), Ok(None)) {
            return None;
        }
        active.metrics.clone()?
    };
    let client = crate::http_client::builder()
        .timeout(METRICS_REQUEST_TIMEOUT)
        .no_proxy()
        .build()
        .ok()?;
    let config: Value = client
        .get(format!("http://{metrics}/config"))
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    config["config"]["ingress"]
        .as_array()?
        .iter()
        .filter_map(|rule| rule.get("hostname").and_then(Value::as_str))
        .find(|hostname| !hostname.is_empty())
        .map(str::to_owned)
}

/// Stops the relay client on shutdown.
pub async fn stop() {
    let active = ACTIVE.lock().expect("tunnel").take();
    if let Some(mut active) = active {
        let _ = active.child.kill().await;
    }
}
