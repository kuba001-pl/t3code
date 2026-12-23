//! Which addresses are this machine, its network or the tailnet
//! (`packages/shared/src/hostClassification.ts`, `apps/server/src/startupAccess.ts`).

use std::net::{IpAddr, Ipv4Addr};

use crate::config::{format_host_for_url, is_wildcard_host};

/// Lowercase, without brackets or the root dot.
pub fn normalize_hostname(host: &str) -> String {
    let host = host.to_lowercase();
    let host = host.strip_prefix('[').unwrap_or(&host);
    let host = host.strip_suffix(']').unwrap_or(host);
    host.trim_end_matches('.').to_owned()
}

/// `isLocalLoopbackHost`.
pub fn is_loopback_name(host: &str) -> bool {
    let host = normalize_hostname(host);
    host == "localhost"
        || host == "::1"
        || host
            .parse::<Ipv4Addr>()
            .is_ok_and(|address| address.is_loopback())
}

fn is_shared_address_space(address: Ipv4Addr) -> bool {
    let [first, second, ..] = address.octets();
    first == 100 && (64..=127).contains(&second)
}

/// `isPrivateNetworkAddress`: an IPv4 address of this machine's own networks.
pub fn is_private_network_address(address: IpAddr) -> bool {
    let address = match address {
        IpAddr::V4(address) => address,
        IpAddr::V6(address) => match address.to_ipv4_mapped() {
            Some(address) => address,
            None => return false,
        },
    };
    let [first, second, ..] = address.octets();
    address.is_private()
        || address.is_loopback()
        || first == 0
        || is_shared_address_space(address)
        || (first == 198 && (18..=19).contains(&second))
}

/// Interfaces of containers and virtual machines, which no other device reaches.
fn is_virtual_interface(name: &str) -> bool {
    const PREFIXES: [&str; 14] = [
        "docker",
        "veth",
        "virbr",
        "vmnet",
        "vboxnet",
        "vEthernet",
        "podman",
        "cni",
        "flannel",
        "cali",
        "tunl",
        "kube-ipvs",
        "lxcbr",
        "lxdbr",
    ];
    const CONTAINERS: [&str; 3] = ["ve-", "vb-", "vz-"];
    let bridge = name.strip_prefix("br-").is_some_and(|id| {
        id.len() == 12
            && id
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    }) || name.strip_prefix("bridge").is_some_and(|number| {
        let digits = number.as_bytes();
        digits.len() >= 3
            && matches!(digits[0], b'1'..=b'9')
            && digits[1..3].iter().all(u8::is_ascii_digit)
    });
    bridge
        || PREFIXES.iter().any(|prefix| name.starts_with(prefix))
        || (cfg!(target_os = "linux") && CONTAINERS.iter().any(|prefix| name.starts_with(prefix)))
}

/// `(interface, address)` of this machine, grouped by interface as `os.networkInterfaces()` is.
#[cfg(unix)]
fn interface_addresses() -> Vec<(String, IpAddr)> {
    let Ok(found) = nix::ifaddrs::getifaddrs() else {
        return Vec::new();
    };
    let mut names: Vec<String> = Vec::new();
    let mut addresses = Vec::new();
    for interface in found {
        let Some(address) = interface.address else {
            continue;
        };
        let address = if let Some(v4) = address.as_sockaddr_in() {
            IpAddr::V4(v4.ip().into())
        } else if let Some(v6) = address.as_sockaddr_in6() {
            IpAddr::V6(v6.ip())
        } else {
            continue;
        };
        if !names.contains(&interface.interface_name) {
            names.push(interface.interface_name.clone());
        }
        addresses.push((interface.interface_name, address));
    }
    addresses.sort_by_key(|(name, _)| names.iter().position(|known| known == name));
    addresses
}

#[cfg(not(unix))]
fn interface_addresses() -> Vec<(String, IpAddr)> {
    Vec::new()
}

/// `resolveHeadlessConnectionString`: the address another device would reach this server at.
pub fn connection_string(host: Option<&str>, port: u16, private_network_only: bool) -> String {
    let host = connection_host(host, private_network_only, interface_addresses());
    format!("http://{}:{port}", format_host_for_url(&host))
}

fn connection_host(
    host: Option<&str>,
    private_network_only: bool,
    mut interfaces: Vec<(String, IpAddr)>,
) -> String {
    let bare = |host: &str| {
        host.strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(host)
            .to_owned()
    };
    let Some(host) = host.filter(|host| !host.is_empty()) else {
        return "127.0.0.1".to_owned();
    };
    if !is_wildcard_host(host) {
        return bare(host);
    }
    let own = if bare(host) == "::" {
        "::1"
    } else {
        "127.0.0.1"
    };
    interfaces.retain(|(name, address)| {
        !address.is_loopback() && !(private_network_only && is_virtual_interface(name))
    });
    if private_network_only {
        // A user-made bridge may be a container network, so it comes last.
        interfaces.sort_by_key(|(name, _)| name.starts_with("br-"));
    }
    let v4 = interfaces.iter().filter_map(|(_, address)| match address {
        IpAddr::V4(address) => Some(*address),
        IpAddr::V6(_) => None,
    });
    if private_network_only {
        let mut v4 = v4.filter(|address| {
            is_private_network_address(IpAddr::V4(*address)) && !address.is_link_local()
        });
        let first = v4.clone().next();
        return v4
            .find(|address| !is_shared_address_space(*address))
            .or(first)
            .map_or_else(|| own.to_owned(), |address| address.to_string());
    }
    v4.map(|address| address.to_string())
        .next()
        .or_else(|| {
            interfaces
                .iter()
                .find(|(_, address)| address.is_ipv6())
                .map(|(_, address)| address.to_string())
        })
        .unwrap_or_else(|| own.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shared_server_names_the_address_other_devices_reach() {
        let interfaces: Vec<(String, IpAddr)> = [
            ("docker0", "172.17.0.1"),
            ("br-lan", "10.9.0.1"),
            ("tailscale0", "100.100.1.2"),
            ("eth0", "192.168.1.5"),
        ]
        .map(|(name, address)| (name.to_owned(), address.parse().expect("address")))
        .to_vec();
        let host = |private, interfaces: &[(String, IpAddr)]| {
            connection_host(Some("0.0.0.0"), private, interfaces.to_vec())
        };
        assert_eq!(host(false, &interfaces), "172.17.0.1");
        assert_eq!(host(true, &interfaces), "192.168.1.5");
        assert_eq!(host(true, &interfaces[..3]), "10.9.0.1");
        assert_eq!(host(true, &interfaces[..1]), "127.0.0.1");
    }
}
