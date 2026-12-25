//! The servers this app is paired with, and pairing with another one. Tokens are kept in
//! `environments.json` in the config directory, readable by its owner only
//! ([`credentials::write_private`]).

use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use t3_client::{ConnectError, Route, describe, http, protocol_error};
use url::{Host, Url};

use crate::credentials::{config_dir, write_private};
use crate::i18n::t;

const DESCRIBE_TIMEOUT: Duration = Duration::from_secs(10);

/// One address of a server, and the token paired at it.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedRoute {
    pub url: String,
    pub token: String,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedEnvironment {
    /// Unknown only for a server paired by a build that did not save it, until it next connects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub label: String,
    pub enabled: bool,
    #[serde(default)]
    pub pinned: bool,
    /// In the order they are tried.
    pub routes: Vec<SavedRoute>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    shared_pulls: Option<SharedPulls>,
    /// The server this app runs itself. Its address and token are new with every start and never
    /// saved.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub own: bool,
}

/// Whether other trusted machines may use this one's source control access for pull requests.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Sharing {
    Off,
    Read,
    ReadWrite,
}

/// Trust in the addresses saved when it was given: a new or changed one ends it.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct SharedPulls {
    addresses: Vec<String>,
    permission: Sharing,
}

impl Default for SavedEnvironment {
    fn default() -> Self {
        Self {
            id: None,
            label: String::new(),
            enabled: true,
            pinned: false,
            routes: Vec::new(),
            shared_pulls: None,
            own: false,
        }
    }
}

/// A pairing code was accepted.
pub struct Paired {
    pub id: String,
    pub label: String,
    pub route: SavedRoute,
}

impl From<Paired> for SavedEnvironment {
    fn from(paired: Paired) -> Self {
        Self {
            id: Some(paired.id),
            label: paired.label,
            routes: vec![paired.route],
            ..Self::default()
        }
    }
}

impl SavedEnvironment {
    fn addresses(&self) -> Vec<String> {
        let mut addresses: Vec<String> = (self.routes.iter())
            .map(|route| route.url.trim_end_matches('/').to_owned())
            .collect();
        addresses.sort();
        addresses
    }

    pub fn sharing(&self) -> Sharing {
        match &self.shared_pulls {
            Some(shared) if shared.addresses == self.addresses() => shared.permission,
            _ => Sharing::Off,
        }
    }

    pub fn share_pulls(&mut self, permission: Sharing) {
        self.shared_pulls = (permission != Sharing::Off).then(|| SharedPulls {
            addresses: self.addresses(),
            permission,
        });
    }

    pub fn client_routes(&self) -> Vec<Route> {
        self.routes
            .iter()
            .filter_map(|route| {
                Some(Route {
                    base_url: Url::parse(&route.url).ok()?,
                    token: Some(route.token.clone()),
                })
            })
            .collect()
    }

    pub fn token_for(&self, url: &Url) -> Option<&str> {
        self.routes
            .iter()
            .find(|route| same_address(&route.url, url.as_str()))
            .map(|route| route.token.as_str())
    }

    pub fn is_loopback(&self) -> bool {
        let mut kinds = self.routes.iter().map(|route| RouteKind::of(&route.url));
        self.own || kinds.any(|kind| kind == RouteKind::Loopback)
    }

    fn has_address(&self, url: &str) -> bool {
        self.routes
            .iter()
            .any(|route| same_address(&route.url, url))
    }

    pub fn matches(&self, paired: &Paired) -> bool {
        match &self.id {
            Some(id) => *id == paired.id,
            None => self.has_address(&paired.route.url),
        }
    }

    /// `upsertRoute`: a known address gets the new token; a new one goes first among its kind, so
    /// its fresh credential is the one used.
    pub fn upsert(&mut self, paired: Paired) {
        self.id = Some(paired.id);
        self.label = paired.label;
        let route = paired.route;
        if let Some(held) =
            (self.routes.iter_mut()).find(|held| same_address(&held.url, &route.url))
        {
            *held = route;
            return;
        }
        let kind = RouteKind::of(&route.url);
        let at = self.routes.iter().position(|held| {
            let held = RouteKind::of(&held.url);
            held.rank() > kind.rank() || held == kind
        });
        self.routes.insert(at.unwrap_or(self.routes.len()), route);
    }
}

pub fn same_address(a: &str, b: &str) -> bool {
    a.trim_end_matches('/') == b.trim_end_matches('/')
}

/// `ConnectionRouteKind` for the addresses this app can be paired at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteKind {
    Loopback,
    Lan,
    Tailnet,
    Vpn,
    Public,
}

impl RouteKind {
    pub fn of(url: &str) -> Self {
        let Ok(url) = Url::parse(url) else {
            return Self::Public;
        };
        if is_loopback(&url) {
            return Self::Loopback;
        }
        match url.host() {
            Some(Host::Domain(name)) => {
                let name = name.trim_end_matches('.');
                if name.ends_with(".ts.net") {
                    Self::Tailnet
                } else if name.ends_with(".localhost")
                    || name.ends_with(".local")
                    || name == "home.arpa"
                    || name.ends_with(".home.arpa")
                    || !name.contains('.')
                {
                    Self::Lan
                } else {
                    Self::Public
                }
            }
            Some(Host::Ipv4(ip)) => Self::of_ipv4(ip),
            Some(Host::Ipv6(ip)) => Self::of_ipv6(ip),
            None => Self::Public,
        }
    }

    fn of_ipv4(ip: Ipv4Addr) -> Self {
        match ip.octets() {
            // Shared address space, which VPNs hand out.
            [100, 64..=127, ..] => Self::Vpn,
            [198, 18 | 19, ..] | [0, ..] => Self::Lan,
            _ if ip.is_private() || ip.is_link_local() => Self::Lan,
            _ => Self::Public,
        }
    }

    fn of_ipv6(ip: Ipv6Addr) -> Self {
        let segments = ip.segments();
        if segments[..3] == [0xfd7a, 0x115c, 0xa1e0] {
            Self::Tailnet
        } else if let Some(ip) = ip.to_ipv4_mapped() {
            Self::of_ipv4(ip)
        } else if ip.is_unspecified() || ip.is_unique_local() || ip.is_unicast_link_local() {
            Self::Lan
        } else {
            Self::Public
        }
    }

    fn rank(self) -> u8 {
        match self {
            Self::Loopback => 0,
            Self::Lan => 1,
            Self::Tailnet | Self::Vpn => 2,
            Self::Public => 3,
        }
    }
}

/// `connectionRouteLabelText`.
pub fn route_label(url: &str) -> String {
    match RouteKind::of(url) {
        RouteKind::Loopback => t("This device").into(),
        RouteKind::Lan => "LAN".into(),
        RouteKind::Tailnet if url.starts_with("https:") => t("Tailscale HTTPS").into(),
        RouteKind::Tailnet => "Tailscale".into(),
        RouteKind::Vpn => "VPN".into(),
        RouteKind::Public => Url::parse(url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
            .unwrap_or_else(|| t("Remote link").into()),
    }
}

/// `isLocalLoopbackHost`: `localhost`, `::1` or 127.0.0.0/8.
pub fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(name)) => name.trim_end_matches('.') == "localhost",
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

#[derive(Serialize, Deserialize)]
struct File<T> {
    version: u32,
    environments: Vec<T>,
}

fn path() -> Option<PathBuf> {
    config_dir().map(|dir| dir.join("environments.json"))
}

/// The one server an earlier build kept in `server.json`.
#[derive(Deserialize)]
struct LegacyServer {
    url: String,
    token: String,
    label: Option<String>,
}

pub fn load() -> Vec<SavedEnvironment> {
    let Some(path) = path() else {
        return Vec::new();
    };
    match std::fs::read(&path) {
        Ok(bytes) => {
            // A file copied in may be readable by others.
            let _ = crate::credentials::make_private(&path);
            serde_json::from_slice::<File<SavedEnvironment>>(&bytes)
                .map(|file| file.environments)
                .unwrap_or_else(|error| {
                    // Kept: the next save would otherwise replace it with nothing.
                    let _ = std::fs::rename(&path, path.with_extension("json.unreadable"));
                    eprintln!("environments.json could not be read: {error}");
                    Vec::new()
                })
        }
        Err(_) => migrate(&path.with_file_name("server.json")),
    }
}

fn migrate(legacy: &std::path::Path) -> Vec<SavedEnvironment> {
    let Some(server) = std::fs::read(legacy)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<LegacyServer>(&bytes).ok())
    else {
        return Vec::new();
    };
    let environment = SavedEnvironment {
        label: server.label.unwrap_or_else(|| route_label(&server.url)),
        routes: vec![SavedRoute {
            url: server.url,
            token: server.token,
        }],
        ..SavedEnvironment::default()
    };
    if save(&[&environment]).is_ok() {
        let _ = std::fs::remove_file(legacy);
    }
    vec![environment]
}

pub fn save(environments: &[&SavedEnvironment]) -> std::io::Result<()> {
    let path = path().ok_or_else(|| std::io::Error::other("no config directory"))?;
    let file = File {
        version: 1,
        environments: (environments.iter())
            .map(|environment| SavedEnvironment {
                routes: if environment.own {
                    Vec::new()
                } else {
                    environment.routes.clone()
                },
                ..(*environment).clone()
            })
            .collect(),
    };
    write_private(&path, serde_json::to_string_pretty(&file)?.as_bytes())
}

/// `parseRemotePairingFields`: the host and the code, taken apart when a whole pairing link was
/// pasted into the host field.
pub fn pairing_fields(host: &str, code: &str) -> Result<(String, String), &'static str> {
    if let Some(fields) = parse_link(host) {
        return Ok(fields);
    }
    match (host.trim(), code.trim()) {
        ("", _) => Err(t("Enter a backend host.")),
        (_, "") => Err(t("Enter a pairing code.")),
        (host, code) => Ok((host.to_owned(), code.to_owned())),
    }
}

/// `parsePairingUrlFields`: `https://host/pair#token=CODE`, or a hosted link that names the host.
pub fn parse_link(input: &str) -> Option<(String, String)> {
    let url = Url::parse(&with_scheme(input.trim())).ok()?;
    let read = |pairs: url::form_urlencoded::Parse<'_>, name: &str| {
        pairs
            .into_iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    let hash = url.fragment().unwrap_or_default().as_bytes();
    let token = read(url::form_urlencoded::parse(hash), "token")
        .or_else(|| read(url.query_pairs(), "token"))?;
    let host =
        read(url.query_pairs(), "host").unwrap_or_else(|| url.origin().ascii_serialization());
    Some((host, token))
}

fn with_scheme(input: &str) -> String {
    if input.contains("://") {
        input.to_owned()
    } else {
        format!("https://{}", input.trim_start_matches('/'))
    }
}

/// `normalizeRemoteBaseUrl`, as the HTTP origin.
fn base_url(host: &str) -> Result<Url, String> {
    let invalid = || "Backend URL is invalid.".to_owned();
    let mut url = Url::parse(&with_scheme(host.trim())).map_err(|_| invalid())?;
    let scheme = match url.scheme() {
        "http" | "ws" => "http",
        "https" | "wss" => "https",
        _ => return Err(invalid()),
    };
    // `set_scheme` refuses to leave `ws` for `http` only when the port would change meaning.
    url.set_scheme(scheme).map_err(|()| invalid())?;
    url.set_path("/");
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

/// `preparePairingRegistration`: asks who answers at the address before the one-time code goes
/// there, so a wrong link does not spend it. `expected` is the environment a route is added to.
pub async fn pair(
    host: String,
    code: String,
    expected: Option<String>,
    saved: Vec<SavedEnvironment>,
) -> Result<Paired, String> {
    let base = base_url(&host)?;
    let detail = |error: ConnectError| error.detail;
    let descriptor = describe(&base, DESCRIBE_TIMEOUT).await.map_err(detail)?;
    let (id, label) = (descriptor.environment_id.clone(), descriptor.label.clone());
    if expected.as_ref().is_some_and(|expected| *expected != id) {
        return Err(tr!(
            "That address reaches {host}, a different machine. Add it as its own environment instead.",
            host = label
        ));
    }
    let known = saved.iter().find(|saved| saved.id.as_ref() == Some(&id));
    if expected.is_none()
        && let Some(known) = known
        && !known.has_address(base.as_str())
    {
        return Err(tr!(
            "That address claims to be {host}, which is already saved. Add it as a route from that environment's settings instead.",
            host = known.label
        ));
    }
    if let Some(error) = protocol_error(&descriptor)
        && !error.server_update_required
    {
        return Err(error.detail);
    }
    let issued = http::pair(&base, &code, Some("T3 Code desktop"))
        .await
        .map_err(|error| ConnectError::from_http(&error, &base).detail)?;
    Ok(Paired {
        id,
        label,
        route: SavedRoute {
            url: base.to_string(),
            token: issued.access_token,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paired(url: &str) -> Paired {
        Paired {
            id: "env".into(),
            label: "Studio".into(),
            route: SavedRoute {
                url: url.into(),
                token: format!("token for {url}"),
            },
        }
    }

    #[test]
    fn routes_are_told_apart_by_address() {
        for (url, kind) in [
            ("http://127.0.0.1:3773/", RouteKind::Loopback),
            ("http://[::1]:3773/", RouteKind::Loopback),
            ("http://localhost:3773/", RouteKind::Loopback),
            ("http://192.168.1.4:3773/", RouteKind::Lan),
            ("http://studio.local/", RouteKind::Lan),
            ("http://studio/", RouteKind::Lan),
            ("http://100.101.2.3:3773/", RouteKind::Vpn),
            ("https://studio.tail1.ts.net/", RouteKind::Tailnet),
            ("http://[fd7a:115c:a1e0::1]/", RouteKind::Tailnet),
            ("https://backend.example.com/", RouteKind::Public),
        ] {
            assert_eq!(RouteKind::of(url), kind, "{url}");
        }
    }

    #[test]
    fn a_new_address_goes_first_among_its_kind_and_a_known_one_is_renewed() {
        let mut saved = SavedEnvironment::from(paired("http://127.0.0.1:1/"));
        saved.upsert(paired("https://studio.example.com/"));
        saved.upsert(paired("http://192.168.1.4:1/"));
        saved.upsert(paired("http://192.168.1.5:1/"));
        let mut renewed = paired("http://192.168.1.4:1");
        renewed.route.token = "new".into();
        saved.upsert(renewed);
        let urls: Vec<&str> = saved
            .routes
            .iter()
            .map(|route| route.url.as_str())
            .collect();
        assert_eq!(
            urls,
            [
                "http://127.0.0.1:1/",
                "http://192.168.1.5:1/",
                "http://192.168.1.4:1",
                "https://studio.example.com/"
            ]
        );
        let url = Url::parse("http://192.168.1.4:1/").unwrap();
        assert_eq!(saved.token_for(&url), Some("new"));
    }

    #[test]
    fn a_pasted_link_fills_both_fields() {
        let link = "http://127.0.0.1:7033/pair#token=W8LQ8Q3VPX8M";
        let fields = ("http://127.0.0.1:7033".into(), "W8LQ8Q3VPX8M".into());
        assert_eq!(pairing_fields(link, ""), Ok(fields));
        let hosted = "https://app.t3.codes/pair?host=http%3A%2F%2Fstudio%3A3773#token=ABC";
        let fields = ("http://studio:3773".into(), "ABC".into());
        assert_eq!(pairing_fields(hosted, "old"), Ok(fields));
        assert!(pairing_fields("studio.example.com", "").is_err());
        assert_eq!(
            base_url("studio.example.com/x").unwrap().as_str(),
            "https://studio.example.com/"
        );
        assert_eq!(
            base_url("ws://studio:3773").unwrap().as_str(),
            "http://studio:3773/"
        );
        assert!(base_url("ftp://studio").is_err());
    }
}
