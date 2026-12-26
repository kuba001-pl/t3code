//! Where other devices reach this computer's server (`DesktopServerExposure.ts`,
//! `tailscaleEndpointProvider.ts`).

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr};
use std::process::Stdio;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use nix::net::if_::InterfaceFlags;
use serde_json::Value;
use tokio::time::{Instant, timeout};
use url::Url;

use super::home::{Home, Settings};

const STATUS_TIMEOUT: Duration = Duration::from_millis(3_500);
const STATUS_FRESH: Duration = Duration::from_secs(60);
const PROBE_TIMEOUT: Duration = Duration::from_millis(2_500);

struct Interface {
    name: String,
    address: IpAddr,
}

/// The addresses of this computer that are not loopback ones.
fn interfaces() -> Vec<Interface> {
    let up = InterfaceFlags::IFF_UP | InterfaceFlags::IFF_RUNNING;
    let found = nix::ifaddrs::getifaddrs().into_iter().flatten();
    found
        .filter(|interface| {
            interface.flags.contains(up) && !interface.flags.contains(InterfaceFlags::IFF_LOOPBACK)
        })
        .filter_map(|interface| {
            let address = interface.address?;
            let v4 = address.as_sockaddr_in().map(|v4| IpAddr::V4(v4.ip()));
            let v6 = || address.as_sockaddr_in6().map(|v6| IpAddr::V6(v6.ip()));
            Some(Interface {
                name: interface.interface_name,
                address: v4.or_else(v6)?,
            })
        })
        .collect()
}

/// `isTailscaleIpv4Address`: 100.64.0.0/10, which other VPNs use as well.
fn is_shared_space(address: Ipv4Addr) -> bool {
    let [first, second, ..] = address.octets();
    first == 100 && (64..128).contains(&second)
}

fn v4(interface: &Interface) -> Option<Ipv4Addr> {
    match interface.address {
        IpAddr::V4(address) => Some(address),
        IpAddr::V6(_) => None,
    }
}

/// Private bridges and adapters of virtual machines, taken only when there is nothing else.
fn is_host_only(name: &str) -> bool {
    const PREFIXES: [&str; 13] = [
        "utun",
        "ipsec",
        "ppp",
        "tun",
        "tap",
        "wg",
        "docker",
        "veth",
        "virbr",
        "vmnet",
        "vboxnet",
        "VirtualBox",
        "VMware",
    ];
    let digit = |rest: &str| rest.starts_with(|first: char| first.is_ascii_digit());
    let docker_network = |id: &str| {
        id.len() == 12
            && id
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    };
    PREFIXES.iter().any(|prefix| name.starts_with(prefix))
        || name.strip_prefix("bridge").is_some_and(digit)
        || name.strip_prefix("br-").is_some_and(docker_network)
}

/// `resolveLanAdvertisedHost`.
fn network_host(interfaces: &[Interface], named: Option<&str>) -> Option<String> {
    if let Some(named) = named.map(str::trim).filter(|named| !named.is_empty()) {
        return Some(named.to_owned());
    }
    let usable: Vec<(&str, Ipv4Addr)> = interfaces
        .iter()
        .filter_map(|interface| Some((interface.name.as_str(), v4(interface)?)))
        .filter(|(_, ip)| !ip.is_loopback() && !ip.is_link_local() && !is_shared_space(*ip))
        .collect();
    let real = |(name, _): &&(&str, Ipv4Addr)| !is_host_only(name);
    // An isolated bridge can come before the network card.
    let best = (usable.iter())
        .find(|entry| real(entry) && !entry.0.starts_with("br-"))
        .or_else(|| usable.iter().find(real))
        .or(usable.first())?;
    Some(best.1.to_string())
}

/// `T3CODE_DESKTOP_LAN_HOST`: the address to advertise, for a computer behind another one.
fn named_host() -> Option<String> {
    std::env::var("T3CODE_DESKTOP_LAN_HOST").ok()
}

/// Whether listening on every address would let another device in.
pub fn has_network_address() -> bool {
    let interfaces = interfaces();
    network_host(&interfaces, named_host().as_deref()).is_some()
        || interfaces.iter().filter_map(v4).any(is_shared_space)
}

/// The settings as far as the organization's policy lets other devices connect: a server told to
/// do more would refuse to start. A policy that cannot be read allows nothing.
pub fn within_policy(settings: Settings) -> Settings {
    let path = if cfg!(target_os = "macos") {
        "/Library/Application Support/T3Code/policy.json"
    } else {
        "/etc/t3code/policy.json"
    };
    let allowed = match std::fs::read(path) {
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes).is_ok_and(|policy| {
            policy["limits"]["clients"]
                .as_array()
                .is_none_or(|clients| clients.iter().any(|client| client == "remote"))
        }),
    };
    if allowed {
        return settings;
    }
    Settings {
        network_access: false,
        tailscale_serve: false,
        ..settings
    }
}

/// One address of the server (`AdvertisedEndpoint`).
#[derive(Clone, Debug, PartialEq)]
pub struct Endpoint {
    /// `endpointDefaultPreferenceKey`.
    pub key: String,
    pub label: &'static str,
    pub url: String,
    pub available: bool,
    pub is_loopback: bool,
}

impl Endpoint {
    /// An address something else serves this computer on.
    pub fn is_public(&self) -> bool {
        self.key.starts_with("manual:public:")
    }

    /// `hostedHttpsApp: "compatible"`: the web app at app.t3.codes can talk to an HTTPS address.
    pub fn opens_hosted(&self) -> bool {
        self.key == TAILSCALE_HTTPS || self.is_public() && self.url.starts_with("https:")
    }
}

/// `tailscale:magicdns:https`, the one Tailscale Serve answers.
pub const TAILSCALE_HTTPS: &str = "tailscale:magicdns:https";
pub const NETWORK: &str = "desktop-core:lan:http";

#[derive(Clone, Debug, PartialEq)]
pub struct Exposure {
    pub settings: Settings,
    pub endpoints: Vec<Endpoint>,
}

impl Exposure {
    pub fn tailscale(&self) -> Option<&Endpoint> {
        self.endpoints
            .iter()
            .find(|endpoint| endpoint.key == TAILSCALE_HTTPS)
    }

    /// The addresses shown under Network access.
    pub fn network(&self) -> Vec<&Endpoint> {
        let shown = self.settings.network_access;
        let endpoints = self.endpoints.iter();
        endpoints
            .filter(|endpoint| shown && endpoint.key != TAILSCALE_HTTPS)
            .collect()
    }

    /// `selectPairingEndpoint` over the addresses the page lists.
    pub fn pairing(&self) -> Option<&Endpoint> {
        let chosen = self.settings.endpoint.as_deref();
        select(self.network().into_iter().chain(self.tailscale()), chosen)
    }
}

/// `selectPairingEndpoint`: the one that was chosen, else the network's, else any that another
/// device can use.
pub fn select<'a>(
    endpoints: impl IntoIterator<Item = &'a Endpoint>,
    chosen: Option<&str>,
) -> Option<&'a Endpoint> {
    let usable: Vec<_> = endpoints
        .into_iter()
        .filter(|endpoint| endpoint.available)
        .collect();
    let find = |wanted: &dyn Fn(&Endpoint) -> bool| {
        usable.iter().copied().find(|endpoint| wanted(endpoint))
    };
    find(&|endpoint| Some(endpoint.key.as_str()) == chosen)
        .or_else(|| find(&|endpoint| endpoint.key == NETWORK))
        .or_else(|| find(&|endpoint| !endpoint.is_loopback))
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Tailscale {
    dns_name: Option<String>,
    running: bool,
    addresses: Vec<String>,
}

fn parse_tailscale(text: &str) -> Option<Tailscale> {
    let status: Value = serde_json::from_str(text).ok()?;
    let own = &status["Self"];
    let name = own["DNSName"]
        .as_str()
        .map(|name| name.trim().trim_end_matches('.'));
    let addresses = own["TailscaleIPs"].as_array().into_iter().flatten();
    Some(Tailscale {
        dns_name: name.filter(|name| !name.is_empty()).map(str::to_owned),
        running: status["BackendState"]
            .as_str()
            .is_none_or(|state| state == "Running"),
        addresses: addresses
            .filter_map(|ip| ip.as_str().map(str::to_owned))
            .collect(),
    })
}

/// What `tailscale status` says, asked again after a minute or once the addresses changed.
async fn tailscale(addresses: &BTreeSet<Ipv4Addr>) -> Option<Tailscale> {
    type Known = (BTreeSet<Ipv4Addr>, Instant, Option<Tailscale>);
    static KNOWN: Mutex<Option<Known>> = Mutex::new(None);
    {
        let known = KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((of, at, status)) = known.as_ref()
            && of == addresses
            && at.elapsed() < STATUS_FRESH
        {
            return status.clone();
        }
    }
    let asked = tokio::process::Command::new("tailscale")
        .args(["status", "--json"])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let answer = timeout(STATUS_TIMEOUT, asked)
        .await
        .ok()
        .and_then(Result::ok);
    let status = answer
        .filter(|answer| answer.status.success())
        .and_then(|answer| parse_tailscale(&String::from_utf8_lossy(&answer.stdout)));
    *KNOWN.lock().unwrap_or_else(PoisonError::into_inner) =
        Some((addresses.clone(), Instant::now(), status.clone()));
    status
}

/// `isTailscaleInterface`: a stopped Tailscale on Linux keeps its interface without an address.
fn is_tailscale(name: &str, interfaces: &[Interface]) -> bool {
    let number = name.strip_prefix("tailscale").is_some_and(|rest| {
        matches!(rest, "" | "ipv4" | "ipv6") || rest.bytes().all(|byte| byte.is_ascii_digit())
    });
    let of_it = interfaces.iter().filter(|interface| interface.name == name);
    of_it.into_iter().any(|interface| match interface.address {
        IpAddr::V6(ip) => ip.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
        IpAddr::V4(ip) => number && is_shared_space(ip),
    })
}

fn private_endpoints(
    interfaces: &[Interface],
    status: Option<&Tailscale>,
    port: u16,
) -> Vec<Endpoint> {
    // A stopped Tailscale still reports the addresses it had.
    let reported = status
        .filter(|status| status.running)
        .map(|status| &status.addresses);
    let is_reported =
        |ip: Ipv4Addr| reported.is_some_and(|reported| reported.contains(&ip.to_string()));
    let runs_here = reported.is_some_and(|reported| !reported.is_empty())
        || interfaces
            .iter()
            .any(|interface| is_tailscale(&interface.name, interfaces));
    let mut seen = BTreeSet::new();
    let mut endpoints = Vec::new();
    for interface in interfaces {
        let Some(ip) = v4(interface).filter(|ip| is_shared_space(*ip)) else {
            continue;
        };
        let of_tailscale = is_reported(ip) || is_tailscale(&interface.name, interfaces);
        if (!of_tailscale && runs_here) || !seen.insert(ip) {
            continue;
        }
        let url = format!("http://{ip}:{port}");
        let (key, label) = if of_tailscale {
            ("tailscale:ip:http".to_owned(), "Tailscale IP")
        } else {
            (format!("vpn-ip:{url}"), "VPN IP")
        };
        endpoints.push(Endpoint {
            key,
            label,
            url,
            available: true,
            is_loopback: false,
        });
    }
    endpoints
}

/// `probeTailscaleHttpsEndpoint`: whether the server behind the address is this one.
async fn answers(url: &str, environment: &str) -> bool {
    let Ok(url) = Url::parse(url) else {
        return false;
    };
    let descriptor = t3_client::http::fetch_descriptor(&url);
    let answer = timeout(PROBE_TIMEOUT, descriptor).await;
    answer.is_ok_and(|answer| answer.is_ok_and(|found| found.environment_id == environment))
}

/// `T3CODE_DESKTOP_HTTPS_ENDPOINTS`: addresses that something else serves this computer on.
fn custom_endpoints() -> Vec<Endpoint> {
    let named = std::env::var("T3CODE_DESKTOP_HTTPS_ENDPOINTS").unwrap_or_default();
    let urls = named
        .split(',')
        .filter_map(|url| Url::parse(url.trim()).ok());
    urls.map(|url| {
        let label = if url.scheme() == "https" {
            "Custom HTTPS"
        } else {
            "Custom endpoint"
        };
        Endpoint {
            key: format!("manual:public:{}:{label}", url.scheme()),
            label,
            url: url.into(),
            available: true,
            is_loopback: false,
        }
    })
    .collect()
}

/// The addresses of the server on `port`, which is the environment `environment`.
pub async fn read(home: Home, port: u16, environment: String) -> Exposure {
    let mut settings = within_policy(home.settings());
    let interfaces = interfaces();
    let host = network_host(&interfaces, named_host().as_deref());
    let shared: BTreeSet<Ipv4Addr> = interfaces
        .iter()
        .filter_map(v4)
        .filter(|ip| is_shared_space(*ip))
        .collect();
    settings.network_access &= host.is_some() || !shared.is_empty();
    let mut endpoints = vec![Endpoint {
        key: "desktop-core:loopback:http".into(),
        label: "This machine",
        url: format!("http://127.0.0.1:{port}"),
        available: true,
        is_loopback: true,
    }];
    if settings.network_access {
        endpoints.extend(host.map(|host| Endpoint {
            key: NETWORK.into(),
            label: "Local network",
            url: format!("http://{host}:{port}"),
            available: true,
            is_loopback: false,
        }));
    }
    endpoints.extend(custom_endpoints());
    // Asking for the status can bring up a permission prompt on macOS.
    if settings.network_access || settings.tailscale_serve {
        let status = tailscale(&shared).await;
        endpoints.extend(private_endpoints(&interfaces, status.as_ref(), port));
        if let Some(name) = status.and_then(|status| status.dns_name) {
            let url = match settings.tailscale_port {
                443 => format!("https://{name}"),
                port => format!("https://{name}:{port}"),
            };
            endpoints.push(Endpoint {
                key: TAILSCALE_HTTPS.into(),
                label: "Tailscale HTTPS",
                available: settings.tailscale_serve && answers(&url, &environment).await,
                url,
                is_loopback: false,
            });
        }
    }
    for endpoint in &mut endpoints {
        endpoint.url = base_url(&endpoint.url);
    }
    Exposure {
        settings,
        endpoints,
    }
}

/// `normalizeHttpBaseUrl`: only the origin, which ends in a slash.
fn base_url(url: &str) -> String {
    let Ok(mut parsed) = Url::parse(url) else {
        return url.to_owned();
    };
    parsed.set_path("/");
    parsed.set_query(None);
    parsed.set_fragment(None);
    parsed.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(name: &str, address: &str) -> Interface {
        Interface {
            name: name.into(),
            address: address.parse().unwrap(),
        }
    }

    #[test]
    fn the_address_offered_to_other_devices_is_one_they_can_reach() {
        let host = |interfaces: &[Interface]| network_host(interfaces, None);
        let docker = || at("br-0123456789ab", "172.18.0.1");
        let bridge = || at("br-lan", "10.0.0.2");
        let card = || at("enp5s0", "192.168.1.20");
        assert_eq!(host(&[docker(), bridge(), card()]).unwrap(), "192.168.1.20");
        assert_eq!(host(&[docker(), bridge()]).unwrap(), "10.0.0.2");
        assert_eq!(host(&[docker()]).unwrap(), "172.18.0.1");
        assert_eq!(
            host(&[at("wlan0", "169.254.3.4"), at("wg0", "100.80.1.1")]),
            None
        );
        assert_eq!(
            network_host(&[card()], Some(" box.lan ")).unwrap(),
            "box.lan"
        );

        // Another VPN's address is offered only while Tailscale is not what runs here.
        let vpn = || at("wg0", "100.90.0.1");
        let labels = |interfaces: &[Interface], status: Option<&Tailscale>| {
            let found = private_endpoints(interfaces, status, 3773);
            found
                .iter()
                .map(|endpoint| endpoint.label)
                .collect::<Vec<_>>()
        };
        assert_eq!(labels(&[vpn()], None), ["VPN IP"]);
        let own = at("tailscale0", "100.80.1.1");
        assert_eq!(labels(&[vpn(), own], None), ["Tailscale IP"]);
        let stopped = Tailscale {
            addresses: vec!["100.90.0.1".into()],
            ..Tailscale::default()
        };
        assert_eq!(labels(&[vpn()], Some(&stopped)), ["VPN IP"]);
    }
}
