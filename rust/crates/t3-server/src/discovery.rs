//! Addresses other devices may reach this machine at (`apps/server/src/environment/`:
//! `DirectEndpoints.ts`, `RemoteOpenTargets.ts`, `staleWhileRevalidate.ts`).

use std::collections::HashSet;
use std::future::Future;
use std::net::IpAddr;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{OnceCell, watch};
use tokio::time::Instant;

use crate::config::{ServerConfig, format_host_for_url, is_loopback_host, is_wildcard_host};
use crate::host_address::{
    self, Interface, is_loopback_name, is_private_network_address, is_virtual_interface,
};
use crate::peer::hosts::is_tailnet;
use crate::tailscale;

const SSH_PORT: u16 = 22;
const TARGETS_TTL: Duration = Duration::from_secs(60);
const REFRESH_TIMEOUT: Duration = Duration::from_secs(30);
/// `CONFIG_DISCOVERY_TIMEOUT`.
const CONFIG_TIMEOUT: Duration = Duration::from_secs(5);
/// Below `CONFIG_TIMEOUT`, so that a slow Tailscale costs only the tailnet name.
const TAILSCALE_TIMEOUT: Duration = Duration::from_secs(3);
const PROBE_TIMEOUT: Duration = Duration::from_millis(2_500);
const SYSFS_NET: &str = "/sys/class/net";

/// What a config snapshot says about reaching this machine.
#[derive(Clone, Default)]
pub struct Found {
    pub remote_open_targets: Vec<Value>,
    pub direct_endpoints: Vec<Value>,
}

pub struct Discovery {
    host: Option<String>,
    port: u16,
    serve_port: Option<u16>,
    private_network_only: bool,
    environment_id: String,
    on_cloud_vm: OnceCell<bool>,
    /// The Tailscale Serve address that last answered as this server.
    served: Mutex<Option<String>>,
    targets: Refreshed,
}

impl Discovery {
    pub fn new(config: &ServerConfig, port: u16, environment_id: &str) -> Self {
        Self {
            host: config.host.clone(),
            port,
            serve_port: config.tailscale_serve_port,
            private_network_only: config.private_network_only,
            environment_id: environment_id.to_owned(),
            on_cloud_vm: OnceCell::new(),
            served: Mutex::default(),
            targets: Refreshed::default(),
        }
    }

    /// Whether this machine runs in a cloud. Only the service default listens on every interface
    /// without being asked, so only it checks.
    pub async fn on_cloud_vm(&self) -> bool {
        if !self.private_network_only {
            return false;
        }
        *self
            .on_cloud_vm
            .get_or_init(|| async {
                // AWS, GCP, Azure and the others serve instance metadata here. A plain connect
                // skips HTTP proxies, which would answer on a machine that is not in a cloud.
                accepts("169.254.169.254", 80, Duration::from_millis(300)).await
            })
            .await
    }

    /// `resolveAvailable`: what is known without asking Tailscale.
    pub async fn available_endpoints(&self) -> Vec<Value> {
        let on_cloud_vm = self.on_cloud_vm().await;
        let interfaces = host_address::interfaces();
        let isolated =
            if cfg!(target_os = "linux") && self.host.as_deref().is_some_and(is_wildcard_host) {
                isolated_bridges(&interfaces, Path::new(SYSFS_NET))
            } else {
                HashSet::new()
            };
        let mut endpoints = bound_endpoints(
            self.host.as_deref(),
            self.port,
            &interfaces,
            on_cloud_vm,
            &isolated,
        );
        let served = self.served.lock().unwrap_or_else(PoisonError::into_inner);
        endpoints.extend(
            served
                .as_ref()
                .map(|url| json!({"kind": "tailnet", "httpBaseUrl": url})),
        );
        endpoints
    }

    /// The Tailscale Serve address, if it answers as this server now. Setting up Serve can fail
    /// without stopping the start, and another app can hold its port.
    pub async fn served_address(&self) -> Option<String> {
        let serve_port = self.serve_port?;
        let ask = async {
            let name = tailscale::status().await.ok()?.magic_dns_name?;
            let url = tailscale::https_base_url(&name, serve_port);
            answers_as(&url, &self.environment_id).await.then_some(url)
        };
        let found = tokio::time::timeout(TAILSCALE_TIMEOUT, ask)
            .await
            .ok()
            .flatten();
        self.served
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone_from(&found);
        found
    }

    /// `resolve`.
    pub async fn endpoints(&self) -> Vec<Value> {
        self.served_address().await;
        self.available_endpoints().await
    }

    /// The targets known now; `None` starts looking for them.
    pub fn known_targets(&self) -> Option<Vec<Value>> {
        self.targets.lookup(open_targets).0
    }

    /// `resolveSettledTargets`: waits for the refresh of targets that are too old.
    pub async fn settled_targets(&self) -> Vec<Value> {
        let (known, running) = self.targets.lookup(open_targets);
        match running {
            Some(running) => self.targets.finished(running).await,
            None => known.unwrap_or_default(),
        }
    }

    /// For `server.getConfig`, which has no later event to deliver what is slow.
    pub async fn for_config(&self) -> Found {
        let targets = async {
            match self.known_targets() {
                Some(targets) => targets,
                None => self.settled_targets().await,
            }
        };
        let (targets, endpoints) = tokio::join!(
            tokio::time::timeout(CONFIG_TIMEOUT, targets),
            tokio::time::timeout(CONFIG_TIMEOUT, self.endpoints()),
        );
        Found {
            remote_open_targets: targets.unwrap_or_default(),
            direct_endpoints: endpoints.unwrap_or_default(),
        }
    }
}

/// Another app or another T3 server can answer there; only this server's own descriptor counts.
async fn answers_as(base_url: &str, environment_id: &str) -> bool {
    let ask = async {
        let client = crate::http_client::builder().build().ok()?;
        let answer = client
            .get(format!("{base_url}.well-known/t3/environment"))
            .send()
            .await
            .ok()?;
        if !answer.status().is_success() {
            return None;
        }
        let descriptor: Value = answer.json().await.ok()?;
        Some(descriptor["environmentId"] == environment_id)
    };
    tokio::time::timeout(PROBE_TIMEOUT, ask).await == Ok(Some(true))
}

async fn accepts(host: &str, port: u16, timeout: Duration) -> bool {
    let connect = tokio::net::TcpStream::connect((host, port));
    matches!(tokio::time::timeout(timeout, connect).await, Ok(Ok(_)))
}

/// Tokens travel over HTTP, so public addresses are left out.
fn is_advertisable(address: IpAddr) -> bool {
    address.is_ipv4() && !address.is_loopback() && is_private_network_address(address)
}

/// `resolveBoundEndpoints`.
fn bound_endpoints(
    host: Option<&str>,
    port: u16,
    interfaces: &[Interface],
    on_cloud_vm: bool,
    isolated: &HashSet<String>,
) -> Vec<Value> {
    let Some(host) = host.filter(|host| !host.is_empty() && !is_loopback_host(host)) else {
        return Vec::new();
    };
    // macOS names Tailscale's interface `utun`, which only its IPv6 range tells apart.
    let tailscale: HashSet<&str> = interfaces
        .iter()
        .filter(|interface| {
            interface.name.to_lowercase().starts_with("tailscale")
                || is_tailnet(&interface.address.to_string())
        })
        .map(|interface| interface.name.as_str())
        .collect();
    let tailnet: HashSet<IpAddr> = interfaces
        .iter()
        .filter(|interface| tailscale.contains(interface.name.as_str()))
        .map(|interface| interface.address)
        .collect();
    let mut addresses: Vec<IpAddr> = Vec::new();
    if is_wildcard_host(host) {
        for interface in interfaces {
            if !is_virtual_interface(&interface.name)
                && !isolated.contains(&interface.name)
                && !interface.internal
                && is_advertisable(interface.address)
                && !addresses.contains(&interface.address)
            {
                addresses.push(interface.address);
            }
        }
    } else {
        addresses.extend(host.parse::<IpAddr>().ok().filter(|address| {
            is_advertisable(*address) || (address.is_ipv6() && is_tailnet(host))
        }));
    }
    addresses
        .into_iter()
        // A cloud's private network belongs to the provider; no client is on it.
        .filter(|address| !on_cloud_vm || tailnet.contains(address))
        .map(|address| {
            json!({
                "kind": if tailnet.contains(&address) { "tailnet" } else { "lan" },
                "httpBaseUrl": format!("http://{}:{port}/", format_host_for_url(&address.to_string())),
            })
        })
        .collect()
}

/// Bridges with no port leading to a network card, such as a container network under any name.
/// A host bridge like `br0` holds the card, directly or through a bond or VLAN.
fn isolated_bridges(interfaces: &[Interface], root: &Path) -> HashSet<String> {
    let list = |path: &Path| -> Vec<String> {
        std::fs::read_dir(path)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect()
    };
    fn reaches_hardware(
        root: &Path,
        name: &str,
        depth: u8,
        list: &dyn Fn(&Path) -> Vec<String>,
    ) -> bool {
        let interface = root.join(name);
        interface.join("device").exists()
            || (depth > 0
                && list(&interface)
                    .iter()
                    .filter_map(|entry| entry.strip_prefix("lower_"))
                    .any(|lower| reaches_hardware(root, lower, depth - 1, list)))
    }
    interfaces
        .iter()
        .map(|interface| &interface.name)
        .filter(|name| root.join(name).join("bridge").exists())
        .filter(|name| {
            !list(&root.join(name).join("brif"))
                .iter()
                .any(|port| reaches_hardware(root, port, 3, &list))
        })
        .cloned()
        .collect()
}

async fn sshd_listens_on_any(addresses: impl Iterator<Item = &String>) -> bool {
    let probes = addresses.map(|address| accepts(address, SSH_PORT, Duration::from_millis(250)));
    futures_util::future::join_all(probes).await.contains(&true)
}

/// `discoverTargets`: the names an editor on another machine opens this one under, over SSH.
async fn open_targets() -> Vec<Value> {
    let target = |kind: &str, host: &str| {
        let mut target = json!({"kind": kind, "host": host});
        if let Some(username) = crate::feedback::username() {
            target["username"] = json!(username);
        }
        target
    };
    let hostname = crate::environment::hostname().unwrap_or_default();
    let status = tailscale::status().await.ok();
    let mut addresses: Vec<String> = host_address::interfaces()
        .iter()
        .map(|interface| interface.address.to_string())
        .collect();
    addresses.extend(
        tokio::net::lookup_host((hostname.as_str(), 0))
            .await
            .into_iter()
            .flatten()
            .map(|address| address.ip().to_string()),
    );
    addresses.sort();
    addresses.dedup();
    // The status lists only IPv4; the interfaces have the IPv6 address.
    let mut tailnet: HashSet<String> = status
        .iter()
        .flat_map(|status| status.tailnet_ipv4_addresses.iter().cloned())
        .collect();
    tailnet.extend(
        addresses
            .iter()
            .filter(|address| is_tailnet(address))
            .cloned(),
    );

    let mut targets = Vec::new();
    // `sshd` may listen on one of these networks only, and Tailscale SSH needs no `sshd`.
    if let Some(name) = status
        .filter(|status| status.running != Some(false))
        .and_then(|status| status.magic_dns_name)
        && (sshd_listens_on_any(tailnet.iter()).await || tailscale::ssh_enabled().await)
    {
        targets.push(target("tailscale", &name));
    }
    let lan = addresses
        .iter()
        .filter(|address| !is_loopback_name(address) && !tailnet.contains(*address));
    if !sshd_listens_on_any(lan).await {
        return targets;
    }
    // The host name may be a full domain name; mDNS uses its first label.
    let short = hostname.split('.').next().unwrap_or_default().trim();
    if !short.is_empty() {
        targets.push(target("mdns", &format!("{short}.local")));
    }
    targets
}

/// `makeStaleWhileRevalidate`: one scan at a time, and the last result while a newer one is found.
#[derive(Default)]
struct Refreshed {
    entry: Arc<Mutex<Entry>>,
}

#[derive(Default)]
struct Entry {
    found: Option<(Vec<Value>, Instant)>,
    /// Closes when the scan that runs now ends.
    running: Option<watch::Receiver<()>>,
}

impl Refreshed {
    /// The last result, and the scan that replaces it when it is too old.
    fn lookup<F>(&self, scan: fn() -> F) -> (Option<Vec<Value>>, Option<watch::Receiver<()>>)
    where
        F: Future<Output = Vec<Value>> + Send + 'static,
    {
        let mut entry = self.entry.lock().unwrap_or_else(PoisonError::into_inner);
        let known = entry.found.clone();
        let fresh = known
            .as_ref()
            .is_some_and(|(_, expires)| *expires > Instant::now());
        if entry.running.is_none() && !fresh {
            let (ended, running) = watch::channel(());
            entry.running = Some(running);
            let shared = self.entry.clone();
            let first = known.is_none();
            tokio::spawn(async move {
                let found = if first {
                    Some(scan().await)
                } else {
                    tokio::time::timeout(REFRESH_TIMEOUT, scan()).await.ok()
                };
                let mut entry = shared.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(found) = found {
                    entry.found = Some((found, Instant::now() + TARGETS_TTL));
                }
                entry.running = None;
                drop(ended);
            });
        }
        (known.map(|(found, _)| found), entry.running.clone())
    }

    async fn finished(&self, mut running: watch::Receiver<()>) -> Vec<Value> {
        // Nothing is ever sent: the error says that the scan ended.
        let _ = running.changed().await;
        let entry = self.entry.lock().unwrap_or_else(PoisonError::into_inner);
        entry
            .found
            .as_ref()
            .map(|(found, _)| found.clone())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn interface(name: &str, address: &str) -> Interface {
        Interface {
            name: name.into(),
            address: address.parse().expect("address"),
            internal: name == "lo",
        }
    }

    #[test]
    fn only_addresses_other_devices_reach_are_advertised() {
        let interfaces = [
            interface("lo", "127.0.0.1"),
            interface("docker0", "172.17.0.1"),
            interface("eth0", "192.168.1.5"),
            interface("eth0", "fe80::1"),
            interface("eth1", "8.8.8.8"),
            interface("mynet", "10.5.0.1"),
            interface("tailscale0", "100.100.1.2"),
        ];
        let isolated = HashSet::from(["mynet".to_owned()]);
        let urls = |host: Option<&str>, cloud| -> Vec<String> {
            bound_endpoints(host, 3773, &interfaces, cloud, &isolated)
                .iter()
                .map(|endpoint| {
                    format!(
                        "{} {}",
                        endpoint["kind"].as_str().unwrap(),
                        endpoint["httpBaseUrl"].as_str().unwrap()
                    )
                })
                .collect()
        };
        let lan = "lan http://192.168.1.5:3773/";
        let tailnet = "tailnet http://100.100.1.2:3773/";
        assert_eq!(urls(Some("0.0.0.0"), false), [lan, tailnet]);
        assert_eq!(urls(Some("0.0.0.0"), true), [tailnet]);
        assert_eq!(urls(Some("192.168.1.5"), false), [lan]);
        assert_eq!(
            urls(Some("fd7a:115c:a1e0::1"), false),
            ["lan http://[fd7a:115c:a1e0::1]:3773/"]
        );
        assert!(urls(Some("8.8.8.8"), false).is_empty());
        assert!(urls(Some("127.0.0.1"), false).is_empty());
        assert!(urls(None, false).is_empty());
    }

    #[test]
    fn a_bridge_that_holds_no_network_card_is_isolated() {
        let root = tempfile::tempdir().unwrap();
        let make = |path: &str| std::fs::create_dir_all(root.path().join(path)).unwrap();
        make("eth0/device");
        make("bond0/lower_eth0");
        make("br0/bridge");
        make("br0/brif/bond0");
        make("veth1");
        make("mynet/bridge");
        make("mynet/brif/veth1");
        let interfaces = ["eth0", "br0", "mynet"].map(|name| interface(name, "10.0.0.1"));
        assert_eq!(
            isolated_bridges(&interfaces, root.path()),
            HashSet::from(["mynet".to_owned()])
        );
    }
}
