//! `packages/shared/src/hostClassification.ts`: the two host checks links rely on.

fn normalize(host: &str) -> String {
    let lowered = host.to_lowercase();
    let bare = lowered.strip_prefix('[').unwrap_or(&lowered);
    bare.strip_suffix(']')
        .unwrap_or(bare)
        .trim_end_matches('.')
        .to_owned()
}

/// `isLocalLoopbackHost`: this machine itself.
pub fn is_loopback(host: &str) -> bool {
    let host = normalize(host);
    host == "localhost"
        || host == "::1"
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// `isTailnetHost`: a MagicDNS name or Tailscale's own IPv6 range. A shared 100.64.0.0/10
/// address alone does not show Tailscale.
pub fn is_tailnet(host: &str) -> bool {
    let host = normalize(host);
    host.ends_with(".ts.net")
        || host
            .parse::<std::net::Ipv6Addr>()
            .is_ok_and(|ip| ip.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0])
}
