//! The SOCKS5 proxy a previewed page loads through (`htmlRender/publicProxy.ts`): it reaches
//! public addresses only. It covers what Chrome's Local Network Access misses, including
//! prefetches made on speculation.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;

const MAX_FAKE_IP_HOSTS: usize = 3;
/// How long one of several addresses may take before the next is tried.
const NEXT_ADDRESS: Duration = Duration::from_millis(250);

// SOCKS5 (RFC 1928) replies.
const CONNECTED: u8 = 0;
const REFUSED: u8 = 2;
const UNSUPPORTED: u8 = 7;

type Hosts = Arc<Mutex<Vec<(String, IpAddr)>>>;

pub struct PublicProxy {
    pub port: u16,
    fake_ip_hosts: Hosts,
    /// Ends every connection with the proxy.
    _serving: JoinSet<()>,
}

const fn within(address: Ipv4Addr, network: [u8; 4], prefix: u32) -> bool {
    (address.to_bits() ^ u32::from_be_bytes(network)) >> (32 - prefix) == 0
}

const fn within6(address: Ipv6Addr, network: Ipv6Addr, prefix: u32) -> bool {
    (address.to_bits() ^ network.to_bits()) >> (128 - prefix) == 0
}

const fn v6(a: u16, b: u16, c: u16) -> Ipv6Addr {
    Ipv6Addr::new(a, b, c, 0, 0, 0, 0, 0)
}

const LOCAL: [([u8; 4], u32); 9] = [
    ([0, 0, 0, 0], 8),
    ([10, 0, 0, 0], 8),
    ([100, 64, 0, 0], 10),
    ([127, 0, 0, 0], 8),
    ([169, 254, 0, 0], 16),
    ([172, 16, 0, 0], 12),
    ([192, 168, 0, 0], 16),
    ([198, 18, 0, 0], 15),
    ([224, 0, 0, 0], 3),
];

/// Those that carry an IPv4 address are here too: a translator may route them without a check.
const LOCAL6: [(Ipv6Addr, u32); 6] = [
    (v6(0, 0, 0), 96),
    (v6(0x64, 0xff9b, 1), 48),
    (v6(0x2001, 0, 0), 32),
    (v6(0xfc00, 0, 0), 7),
    (v6(0xfe80, 0, 0), 10),
    (v6(0xff00, 0, 0), 8),
];

/// Clash and Mihomo answer names from here, inside a range that is blocked.
fn is_fake(address: IpAddr) -> bool {
    matches!(address, IpAddr::V4(address) if within(address, [198, 18, 0, 0], 15))
}

/// The address behind NAT64 or 6to4. Public ones stay reachable for hosts with IPv6 only.
fn embedded(address: Ipv6Addr) -> Option<Ipv4Addr> {
    let groups = address.segments();
    let at = if within6(address, v6(0x64, 0xff9b, 0), 96) {
        6
    } else if within6(address, v6(0x2002, 0, 0), 16) {
        1
    } else {
        return address.to_ipv4_mapped();
    };
    let bits = (u32::from(groups[at]) << 16) | u32::from(groups[at + 1]);
    Some(Ipv4Addr::from_bits(bits))
}

fn is_local(address: IpAddr) -> bool {
    // Only an address of this host can be bound.
    if UdpSocket::bind((address, 0)).is_ok() {
        return true;
    }
    match address {
        IpAddr::V4(address) => LOCAL
            .iter()
            .any(|(network, prefix)| within(address, *network, *prefix)),
        IpAddr::V6(address) => {
            LOCAL6
                .iter()
                .any(|(network, prefix)| within6(address, *network, *prefix))
                || embedded(address).is_some_and(|address| is_local(address.into()))
        }
    }
}

/// Only checked addresses are connected to, so a name cannot be rebound in between.
async fn public_addresses(host: &str, port: u16, fake: &Hosts) -> Vec<SocketAddr> {
    let literal = host.parse::<IpAddr>().ok();
    let found: Vec<SocketAddr> = match literal {
        Some(address) => vec![(address, port).into()],
        None => tokio::net::lookup_host((host, port))
            .await
            .map(Iterator::collect)
            .unwrap_or_default(),
    };
    if !found.iter().any(|address| is_local(address.ip())) {
        return found;
    }
    if literal.is_none() && found.iter().all(|address| is_fake(address.ip())) {
        let mut fake = fake.lock().expect("fake addresses");
        if fake.len() < MAX_FAKE_IP_HOSTS && !fake.iter().any(|(known, _)| known == host) {
            fake.push((host.to_owned(), found[0].ip()));
        }
    }
    Vec::new()
}

async fn connect(addresses: &[SocketAddr]) -> Option<TcpStream> {
    let (last, earlier) = addresses.split_last()?;
    for address in earlier {
        let tried = tokio::time::timeout(NEXT_ADDRESS, TcpStream::connect(address)).await;
        if let Ok(Ok(stream)) = tried {
            return Some(stream);
        }
    }
    TcpStream::connect(last).await.ok()
}

/// The host and port asked for; `None` when the request is not one this proxy takes.
async fn read_request(client: &mut TcpStream) -> std::io::Result<Option<(String, u16)>> {
    let mut head = [0; 4];
    client.read_exact(&mut head).await?;
    let [version, command, reserved, kind] = head;
    if version != 5 || reserved != 0 {
        return Ok(None);
    }
    let host = match kind {
        1 => Ipv4Addr::from_bits(client.read_u32().await?).to_string(),
        3 => {
            let mut name = vec![0; usize::from(client.read_u8().await?)];
            client.read_exact(&mut name).await?;
            name.into_iter().map(char::from).collect()
        }
        4 => Ipv6Addr::from_bits(client.read_u128().await?).to_string(),
        _ => return Ok(None),
    };
    let port = client.read_u16().await?;
    Ok((command == 1 && port != 0).then_some((host, port)))
}

async fn serve(mut client: TcpStream, fake: Hosts) -> std::io::Result<()> {
    let reply = |code: u8| [5, code, 0, 1, 0, 0, 0, 0, 0, 0];
    let version = client.read_u8().await?;
    let mut methods = vec![0; usize::from(client.read_u8().await?)];
    client.read_exact(&mut methods).await?;
    if version != 5 || !methods.contains(&0) {
        return client.write_all(&[5, 0xff]).await;
    }
    client.write_all(&[5, 0]).await?;
    let Some((host, port)) = read_request(&mut client).await? else {
        return client.write_all(&reply(UNSUPPORTED)).await;
    };
    let addresses = public_addresses(&host, port, &fake).await;
    if addresses.is_empty() {
        return client.write_all(&reply(REFUSED)).await;
    }
    if let Some(mut upstream) = connect(&addresses).await {
        client.write_all(&reply(CONNECTED)).await?;
        tokio::io::copy_bidirectional(&mut client, &mut upstream).await?;
    }
    Ok(())
}

impl PublicProxy {
    pub async fn start() -> std::io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let fake_ip_hosts = Hosts::default();
        let hosts = fake_ip_hosts.clone();
        let mut serving = JoinSet::new();
        serving.spawn(async move {
            let mut clients = JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        if let Ok((client, _)) = accepted {
                            let hosts = hosts.clone();
                            clients.spawn(async move { drop(serve(client, hosts).await) });
                        }
                    }
                    Some(_) = clients.join_next() => {}
                }
            }
        });
        Ok(Self {
            port,
            fake_ip_hosts,
            _serving: serving,
        })
    }

    pub fn fake_ip_hosts(&self) -> Vec<(String, IpAddr)> {
        self.fake_ip_hosts.lock().expect("fake addresses").clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_of_this_network_are_local_however_they_are_written() {
        for address in [
            "127.0.0.1",
            "10.1.2.3",
            "100.64.0.1",
            "172.31.0.1",
            "192.168.1.1",
            "198.19.0.1",
            "255.255.255.255",
            "::1",
            "::ffff:10.0.0.1",
            "64:ff9b::a00:1",
            "2002:a00:1::",
            "2001:0:1::",
            "fd00::1",
            "fe80::1",
        ] {
            assert!(is_local(address.parse().unwrap()), "{address}");
        }
        for address in [
            "1.1.1.1",
            "172.32.0.1",
            "100.128.0.1",
            "64:ff9b::101:101",
            "2002:101:101::",
            "2606:4700::1",
        ] {
            assert!(!is_local(address.parse().unwrap()), "{address}");
        }
    }

    #[tokio::test]
    async fn a_page_cannot_reach_this_machine() {
        let site = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = PublicProxy::start().await.unwrap();
        let mut client = TcpStream::connect(("127.0.0.1", proxy.port)).await.unwrap();
        let mut request = vec![5, 1, 0, 5, 1, 0, 3, 9];
        request.extend(b"localhost");
        request.extend(site.local_addr().unwrap().port().to_be_bytes());
        client.write_all(&request).await.unwrap();
        let mut answer = Vec::new();
        client.read_to_end(&mut answer).await.unwrap();
        assert_eq!(answer, [5, 0, 5, REFUSED, 0, 1, 0, 0, 0, 0, 0, 0]);
    }
}
