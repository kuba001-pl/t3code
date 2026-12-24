//! `closeNonPrivateNetworkConnections` (`startupAccess.ts`): a server open to private networks
//! only listens on every interface, and hangs up on whatever comes from outside them.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::host_address::is_private_network_address;

/// So that a flood from outside cannot fill the log.
const LOG_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Default)]
pub struct PrivateOnly(Mutex<Log>);

#[derive(Default)]
struct Log {
    next: Option<Instant>,
    unlogged: u64,
}

/// Loopback, LAN, tailnet or CGNAT, over IPv4.
fn is_private(address: SocketAddr) -> bool {
    match address.ip().to_canonical() {
        IpAddr::V4(ip) => !ip.is_link_local() && is_private_network_address(IpAddr::V4(ip)),
        IpAddr::V6(_) => false,
    }
}

impl PrivateOnly {
    /// Both ends must be private: a cloud machine or a forwarded port hands public clients to a
    /// private local address.
    pub fn check(&self, stream: &tokio::net::TcpStream) {
        let ends = [stream.local_addr().ok(), stream.peer_addr().ok()];
        if ends.iter().all(|end| end.is_some_and(is_private)) {
            return;
        }
        let _ = socket2::SockRef::from(stream).shutdown(std::net::Shutdown::Both);
        let mut log = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        if log.next.is_some_and(|next| now < next) {
            log.unlogged += 1;
            return;
        }
        log.next = Some(now + LOG_INTERVAL);
        let [local, remote] = ends.map(|end| end.map_or("?".into(), |end| end.ip().to_string()));
        let more = match std::mem::take(&mut log.unlogged) {
            0 => String::new(),
            count => format!(" closedSinceLastLog={count}"),
        };
        eprintln!(
            "closed a connection outside the private network localAddress={local} \
             remoteAddress={remote}{more}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::is_private;

    #[test]
    fn only_private_ends_are_served() {
        for (address, private) in [
            ("127.0.0.1:1", true),
            ("192.168.1.4:1", true),
            ("100.64.0.9:1", true),
            ("[::ffff:10.0.0.1]:1", true),
            ("169.254.1.1:1", false),
            ("8.8.8.8:1", false),
            ("[::1]:1", false),
            ("[fd00::1]:1", false),
        ] {
            assert_eq!(is_private(address.parse().unwrap()), private, "{address}");
        }
    }
}
