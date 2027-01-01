//! IPv4 LAN discovery. A reply suggests where to try authenticated TLS.
//! Neither the invitation code nor the persistent host ID goes on UDP.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io::ErrorKind,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream, UdpSocket},
    sync::Mutex,
    time::{Duration, Instant},
};

use crate::data::RoutePolicy;
use anyhow::{Context, Result, ensure};
use if_addrs::{IfAddr, Ifv4Addr};
use socket2::{Domain, Protocol, Socket, Type};
mod changes;
pub use changes::{ChangeClient, Routes, Subscriptions};

pub const DEFAULT_PORT: u16 = 38765;
// All packets are the same size: kind, 16 random bytes and 32 bytes of data.
const FIND_PAIR: &[u8; 8] = b"N2K/2 P?";
const OFFER: &[u8; 8] = b"N2K/2 P!";
const FIND_HOST: &[u8; 8] = b"N2K/2 H?";
const IDLE: &[u8; 8] = b"N2K/2 H.";
const WANTED: &[u8; 8] = b"N2K/2 H!";
const PACKET_LEN: usize = 56;
type Packet = [u8; PACKET_LEN];

#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[derive(Clone, Debug, PartialEq)]
pub struct Interface {
    pub ip: Ipv4Addr,
    pub name: String,
}

fn local(ip: Ipv4Addr) -> bool {
    ip.is_private() || ip.is_loopback() || ip.is_link_local()
}

/// A test state directory must never open a listener on the user's LAN.
/// Emulator traffic to the host alias also arrives through loopback.
fn isolated() -> bool {
    cfg!(test)
        || (cfg!(all(debug_assertions, windows)) && std::env::var_os("N2K_TEST_DIR").is_some())
}

fn udp_bind_addr() -> Ipv4Addr {
    if isolated() {
        Ipv4Addr::LOCALHOST
    } else {
        Ipv4Addr::UNSPECIFIED
    }
}

fn reachable(ip: Ipv4Addr) -> bool {
    if isolated() {
        ip.is_loopback()
    } else {
        local(ip)
    }
}

pub fn parse(ip: &str, port: u16) -> Result<SocketAddrV4> {
    let ip: Ipv4Addr = ip.trim().parse().context("接続先の IPv4 アドレスが無効")?;
    ensure!(
        local(ip),
        "接続先は LAN 内のプライベート IPv4 アドレスに限定"
    );
    ensure!(port >= 1024, "ポート番号は 1024～65535 の範囲で指定");
    Ok(SocketAddrV4::new(ip, port))
}

fn local_interfaces() -> impl Iterator<Item = (String, Ifv4Addr)> {
    let interfaces = if isolated() {
        Vec::new()
    } else {
        if_addrs::get_if_addrs().unwrap_or_default()
    };
    interfaces
        .into_iter()
        .filter(|interface| interface.is_oper_up() && !interface.is_loopback())
        .filter_map(|interface| match interface.addr {
            IfAddr::V4(addr) if local(addr.ip) => Some((interface.name, addr)),
            _ => None,
        })
}

/// An introduced route is restricted to peers on a directly attached LAN.
/// In particular, a saved private address may now resolve over a router.
pub fn on_link(ip: Ipv4Addr) -> bool {
    ip.is_loopback()
        || (local(ip)
            && local_interfaces().any(|(_, addr)| (ip & addr.netmask) == (addr.ip & addr.netmask)))
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn interfaces() -> Vec<Interface> {
    let mut list: Vec<_> = local_interfaces()
        .map(|(name, addr)| Interface { name, ip: addr.ip })
        .collect();
    list.sort_by_key(|i| {
        let name = i.name.to_ascii_lowercase();
        let virtual_interface = [
            "virtual",
            "vpn",
            "vethernet",
            "nordlynx",
            "wireguard",
            "vbox",
            "vmware",
            "tun",
            "tap",
        ]
        .iter()
        .any(|s| name.contains(s));
        (
            i.ip.is_link_local(),
            virtual_interface,
            i.ip.octets()[3] == 1,
            i.ip,
        )
    });
    list.dedup_by_key(|i| i.ip);
    list.push(Interface {
        ip: Ipv4Addr::LOCALHOST,
        name: "この PC のみ".into(),
    });
    list
}

fn socket(kind: Type, protocol: Protocol, wifi_only: bool) -> Result<Socket> {
    let socket = Socket::new(Domain::IPV4, kind, Some(protocol))?;
    #[cfg(target_os = "android")]
    if wifi_only {
        use std::os::fd::AsRawFd;
        crate::platform::bind_wifi(socket.as_raw_fd())?;
    }
    #[cfg(not(target_os = "android"))]
    let _ = wifi_only;
    Ok(socket)
}

pub fn connect(addr: SocketAddrV4, wifi_only: bool) -> Result<TcpStream> {
    ensure!(
        reachable(*addr.ip()) && addr.port() >= 1024,
        "LAN の接続先が無効"
    );
    let socket = socket(Type::STREAM, Protocol::TCP, wifi_only)?;
    socket
        .connect_timeout(&addr.into(), Duration::from_millis(1500))
        .with_context(|| {
            format!("{addr} に接続できない。待受、IP、ポートとファイアウォールを確認")
        })?;
    Ok(socket.into())
}

fn lower_hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

// The host ID is public. A fresh challenge and a distinct response kind
// avoid a stable broadcast identifier. This hint does not authenticate a peer.
fn hint(host_id: &str, packet: &Packet) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(host_id.as_bytes());
    hasher.update(&packet[..24]);
    *hasher.finalize().as_bytes()
}

fn request(host_id: Option<&str>) -> Result<Packet> {
    let mut packet = [0u8; PACKET_LEN];
    getrandom::fill(&mut packet[8..24])
        .map_err(|_| anyhow::anyhow!("検索用の識別子を生成できない"))?;
    if let Some(id) = host_id {
        ensure!(lower_hex(id, 64), "機器 ID が無効");
        packet[..8].copy_from_slice(FIND_HOST);
        let tag = hint(id, &packet);
        packet[24..].copy_from_slice(&tag);
    } else {
        packet[..8].copy_from_slice(FIND_PAIR);
    }
    Ok(packet)
}

fn answer(
    request: &[u8],
    host_id: &str,
    code_ticket: Option<&str>,
    wanted: bool,
) -> Option<Packet> {
    let mut reply: Packet = request.try_into().ok()?;
    if request.starts_with(FIND_PAIR) && request[24..] == [0; 32] {
        let ticket = code_ticket.filter(|s| lower_hex(s, 32))?;
        reply[..8].copy_from_slice(OFFER);
        reply[24..].copy_from_slice(ticket.as_bytes());
    } else if request.starts_with(FIND_HOST)
        && lower_hex(host_id, 64)
        && request[24..] == hint(host_id, &reply)
    {
        reply[..8].copy_from_slice(if wanted { WANTED } else { IDLE });
        let tag = hint(host_id, &reply);
        reply[24..].copy_from_slice(&tag);
    } else {
        return None;
    }
    Some(reply)
}

#[derive(Clone, PartialEq, Eq)]
pub struct Found {
    pub addr: SocketAddrV4,
    pub ticket: String,
    pub wanted: bool,
}

fn parse_reply(
    addr: SocketAddrV4,
    packet: &[u8],
    query: &Packet,
    host_id: Option<&str>,
) -> Option<Found> {
    let reply: &Packet = packet.try_into().ok()?;
    if !local(*addr.ip()) || reply[8..24] != query[8..24] {
        return None;
    }
    let (ticket, wanted) = match host_id {
        Some(id)
            if (reply.starts_with(IDLE) || reply.starts_with(WANTED))
                && reply[24..] == hint(id, reply) =>
        {
            (String::new(), reply.starts_with(WANTED))
        }
        None if reply.starts_with(OFFER) => {
            let ticket = std::str::from_utf8(&reply[24..]).ok()?;
            if !lower_hex(ticket, 32) {
                return None;
            }
            (ticket.to_owned(), false)
        }
        _ => return None,
    };
    Some(Found {
        addr,
        ticket,
        wanted,
    })
}

struct Bindings {
    // Explicit bindings keep TCP off public interfaces.
    tcp: BTreeMap<Ipv4Addr, (Ipv4Addr, TcpListener)>,
    next_refresh: Instant,
}

impl Bindings {
    fn refresh(&mut self, port: u16) {
        self.next_refresh = Instant::now() + Duration::from_secs(4);
        let mut active = BTreeMap::from([(Ipv4Addr::LOCALHOST, Ipv4Addr::new(255, 0, 0, 0))]);
        active.extend(local_interfaces().map(|(_, addr)| (addr.ip, addr.netmask)));
        self.tcp.retain(|ip, _| active.contains_key(ip));
        for (ip, mask) in active {
            if let Some((previous, _)) = self.tcp.get_mut(&ip) {
                *previous = mask;
            } else if let Ok(tcp) = TcpListener::bind((ip, port))
                && tcp.set_nonblocking(true).is_ok()
            {
                // A disappearing adapter or an occupied port on one adapter
                // should not disable other adapters. Retry at the next refresh.
                self.tcp.insert(ip, (mask, tcp));
            }
        }
    }

    fn on_link(&self, sender: Ipv4Addr) -> bool {
        local(sender)
            && self.tcp.iter().any(|(ip, (mask, _))| {
                sender.is_loopback() == ip.is_loopback() && (sender & *mask) == (*ip & *mask)
            })
    }
}

pub struct Listener {
    port: u16,
    udp: UdpSocket,
    bindings: Mutex<Bindings>,
}

#[cfg(test)]
pub(crate) fn test_port() -> u16 {
    use std::sync::atomic::{AtomicU16, Ordering};
    // A TCP ephemeral port is not necessarily available for UDP
    // (e.g. Windows port exclusions). Check both, using disjoint candidates
    // across parallel tests before their actual listeners start.
    static NEXT: AtomicU16 = AtomicU16::new(23000);
    for _ in 0..2048 {
        let port = NEXT.fetch_add(1, Ordering::Relaxed);
        if Listener::bind(port).is_ok() {
            return port;
        }
    }
    panic!("No free TCP/UDP test port")
}

impl Listener {
    pub fn bind(port: u16) -> Result<Self> {
        ensure!(port == 0 || port >= 1024, "待受ポートが無効");
        let tcp = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
            .with_context(|| format!("TCP ポート {port} を使用できない"))?;
        tcp.set_nonblocking(true)?;
        let port = tcp.local_addr()?.port();
        // Broadcast reception on Windows needs a wildcard socket. Only reply
        // on local networks for which we also have an active TCP listener.
        let udp = UdpSocket::bind((udp_bind_addr(), port))
            .with_context(|| format!("UDP ポート {port} を使用できない"))?;
        udp.set_nonblocking(true)?;
        let mut bindings = Bindings {
            tcp: BTreeMap::from([(Ipv4Addr::LOCALHOST, (Ipv4Addr::BROADCAST, tcp))]),
            next_refresh: Instant::now(),
        };
        bindings.refresh(port);
        Ok(Self {
            port,
            udp,
            bindings: Mutex::new(bindings),
        })
    }

    #[cfg(test)]
    pub fn poll(
        &self,
        host_id: &str,
        code_ticket: Option<&str>,
        wanted: bool,
    ) -> Result<Option<(TcpStream, SocketAddrV4)>> {
        self.poll_with_changes(
            host_id,
            code_ticket,
            wanted,
            &HashMap::new(),
            &mut Subscriptions::default(),
        )
    }

    pub fn poll_with_changes(
        &self,
        host_id: &str,
        code_ticket: Option<&str>,
        wanted: bool,
        grants: &HashMap<String, bool>,
        subscriptions: &mut Subscriptions,
    ) -> Result<Option<(TcpStream, SocketAddrV4)>> {
        let mut bindings = self
            .bindings
            .lock()
            .map_err(|_| anyhow::anyhow!("LAN 待受エラー"))?;
        if Instant::now() >= bindings.next_refresh {
            bindings.refresh(self.port);
        }
        let mut buf = [0u8; PACKET_LEN + 1];
        // Bound the work per poll even under unsolicited UDP traffic.
        for _ in 0..16 {
            let Ok((n, SocketAddr::V4(from))) = self.udp.recv_from(&mut buf) else {
                break;
            };
            if !bindings.on_link(*from.ip()) || !subscriptions.allowed(*from.ip()) {
                continue;
            }
            let ticket = code_ticket.filter(|_| {
                subscriptions
                    .invite
                    .as_ref()
                    .is_none_or(|p| p.permits(*from.ip()))
            });
            if let Some(response) = answer(&buf[..n], host_id, ticket, wanted) {
                let _ = self.udp.send_to(&response, from);
            } else {
                subscriptions.accept(&self.udp, from, &buf[..n], grants);
            }
        }
        subscriptions.dispatch(&self.udp, grants);
        for (_, tcp) in bindings.tcp.values() {
            match tcp.accept() {
                Ok((stream, SocketAddr::V4(peer)))
                    if local(*peer.ip()) && subscriptions.allowed(*peer.ip()) =>
                {
                    stream.set_nonblocking(false)?;
                    return Ok(Some((stream, peer)));
                }
                Ok(_) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::WouldBlock
                            | ErrorKind::Interrupted
                            | ErrorKind::ConnectionAborted
                            | ErrorKind::ConnectionReset
                    ) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(None)
    }
}

fn targets() -> BTreeSet<Ipv4Addr> {
    // Directed broadcasts also cover multiple private adapters when a VPN
    // changes the default route. Never broadcast to a public subnet.
    let mut ips = BTreeSet::from([Ipv4Addr::LOCALHOST]);
    if isolated() || cfg!(target_os = "ios") {
        return ips;
    }
    for (_, addr) in local_interfaces() {
        if addr.prefixlen < 31 {
            let broadcast = addr.ip | !addr.netmask;
            if local(broadcast) {
                ips.insert(broadcast);
            }
        }
    }
    // Android may hide interface enumeration. Its socket still goes through
    // the selected Wi-Fi network, including on devices using a VPN.
    #[cfg(target_os = "android")]
    if ips.len() == 1 {
        ips.insert(Ipv4Addr::BROADCAST);
    }
    ips
}

fn search(
    port: u16,
    wifi_only: bool,
    host_id: Option<&str>,
    unicast: Option<Ipv4Addr>,
    timeout: Duration,
) -> Result<Vec<Found>> {
    search_allowed(
        port,
        wifi_only,
        host_id,
        unicast,
        timeout,
        &RoutePolicy::Lan,
    )
}

fn search_allowed(
    port: u16,
    wifi_only: bool,
    host_id: Option<&str>,
    unicast: Option<Ipv4Addr>,
    timeout: Duration,
    policy: &RoutePolicy,
) -> Result<Vec<Found>> {
    ensure!(policy.lan(), "LAN 通信が無効");
    ensure!(
        port >= 1024 && unicast.is_none_or(reachable),
        "検索先が無効"
    );
    let query = request(host_id)?;
    let socket = socket(Type::DGRAM, Protocol::UDP, wifi_only)?;
    #[cfg(not(target_os = "ios"))]
    socket.set_broadcast(!isolated() && unicast.is_none())?;
    socket.bind(&SocketAddrV4::new(udp_bind_addr(), 0).into())?;
    let socket = UdpSocket::from(socket);
    socket.set_read_timeout(Some(Duration::from_millis(50)))?;
    let mut destinations = unicast.map_or_else(targets, |ip| BTreeSet::from([ip]));
    if let RoutePolicy::Listed(entries) = policy {
        destinations.retain(|ip| policy.permits(*ip));
        destinations.extend(
            entries
                .iter()
                .filter_map(|n| n.single())
                .filter(|ip| reachable(*ip)),
        );
        if !isolated() && !cfg!(target_os = "ios") {
            destinations.extend(entries.iter().filter_map(|n| n.broadcast()));
        }
    }
    let mut result = BTreeMap::new();
    let start = Instant::now();
    let mut next_send = start;
    let mut buf = [0u8; 1024];
    while start.elapsed() < timeout {
        if Instant::now() >= next_send {
            let mut sent = false;
            for ip in &destinations {
                sent |= socket.send_to(&query, (*ip, port)).is_ok();
            }
            ensure!(sent, "LAN に検索要求を送信できない");
            next_send = Instant::now() + timeout / 3;
        }
        match socket.recv_from(&mut buf) {
            Ok((n, SocketAddr::V4(sender)))
                if sender.port() == port
                    && policy.permits(*sender.ip())
                    && unicast.is_none_or(|ip| *sender.ip() == ip) =>
            {
                if let Some(found) = parse_reply(sender, &buf[..n], &query, host_id) {
                    result.insert(sender, found);
                    if unicast.is_some() || result.len() >= 16 {
                        break;
                    }
                }
            }
            Ok(_) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock
                        | ErrorKind::TimedOut
                        | ErrorKind::Interrupted
                        | ErrorKind::ConnectionReset
                        | ErrorKind::ConnectionRefused
                ) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(result.into_values().collect())
}

/// None finds hosts currently displaying a PC invitation code. With an ID,
/// only the named host answers and no pairing ticket is sent.
pub fn discover(
    port: u16,
    wifi_only: bool,
    host_id: Option<&str>,
    policy: &RoutePolicy,
) -> Result<Vec<Found>> {
    search_allowed(
        port,
        wifi_only,
        host_id,
        None,
        Duration::from_secs(1),
        policy,
    )
}

/// A negative reply differs from an unreachable or moved host.
pub fn probe(addr: SocketAddrV4, wifi_only: bool, host_id: &str) -> Result<bool> {
    let matches = search(
        addr.port(),
        wifi_only,
        Some(host_id),
        Some(*addr.ip()),
        Duration::from_millis(300),
    )?;
    Ok(matches
        .first()
        .context("登録した機器から応答がない")?
        .wanted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        sync::mpsc::sync_channel,
        thread,
    };

    const ID: &str = "cafe0123456789abcdef0123456789abcdef0123456789abcdef0123456789ab";
    const OTHER: &str = "0000000000000000000000000000000000000000000000000000000000000000";
    const TICKET: &str = "a0b1c2d3e4f56789a0b1c2d3e4f56789";

    #[test]
    fn isolated_tests_never_listen_or_search_on_a_lan() {
        let listener = Listener::bind(test_port()).unwrap();
        let mut bindings = listener.bindings.lock().unwrap();
        bindings.refresh(listener.port);
        assert_eq!(bindings.tcp.len(), 1);
        assert!(
            bindings
                .tcp
                .values()
                .all(|(_, tcp)| tcp.local_addr().unwrap().ip().is_loopback())
        );
        assert!(listener.udp.local_addr().unwrap().ip().is_loopback());
        assert_eq!(targets(), BTreeSet::from([Ipv4Addr::LOCALHOST]));
        let lan = Ipv4Addr::new(192, 168, 0, 1);
        assert!(!reachable(lan));
        assert!(!on_link(lan));
    }

    #[test]
    fn address_policy() {
        for ip in [
            "192.168.1.6",
            "10.0.2.2",
            "172.31.0.200",
            "169.254.1.4",
            "127.0.0.1",
        ] {
            assert!(parse(ip, DEFAULT_PORT).is_ok());
        }
        for ip in [
            "localhost",
            "0.0.0.0",
            "example.org",
            "224.0.0.1",
            "172.32.1.2",
            "8.8.8.8",
            "",
        ] {
            assert!(parse(ip, DEFAULT_PORT).is_err());
        }
        assert!(parse("10.0.0.1", 80).is_err());
        assert!(
            probe(
                SocketAddrV4::new(Ipv4Addr::BROADCAST, DEFAULT_PORT),
                false,
                ID
            )
            .is_err()
        );
        assert!(Listener::bind(80).is_err());
        assert!(targets().contains(&Ipv4Addr::LOCALHOST));
    }

    #[test]
    fn pairing_requires_an_active_ticket_and_returns_no_sync_state() {
        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, DEFAULT_PORT);
        let query = request(None).unwrap();
        assert!(answer(&[0; PACKET_LEN], ID, Some(TICKET), false).is_none());
        assert!(answer(FIND_PAIR, ID, Some(TICKET), true).is_none());
        assert!(answer(&query, ID, None, true).is_none());
        assert!(answer(&query, ID, Some("AB12"), true).is_none());
        let mut reply = answer(&query, ID, Some(TICKET), true).unwrap();
        let found = parse_reply(addr, &reply, &query, None).unwrap();
        assert_eq!(found.ticket, TICKET);
        assert!(!found.wanted);
        assert!(parse_reply(addr, &reply, &request(None).unwrap(), None).is_none());
        reply[24] = b'Z';
        assert!(parse_reply(addr, &reply, &query, None).is_none());
    }

    #[test]
    fn targeted_queries_match_the_host_and_challenge() {
        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, DEFAULT_PORT);
        assert!(request(Some("abc")).is_err());
        let query = request(Some(ID)).unwrap();
        assert_ne!(query, request(Some(ID)).unwrap());
        assert!(answer(&query, OTHER, Some(TICKET), true).is_none());
        let mut reply = answer(&query, ID, Some(TICKET), true).unwrap();
        let found = parse_reply(addr, &reply, &query, Some(ID)).unwrap();
        assert_eq!(found.addr, addr);
        assert!(found.ticket.is_empty());
        assert!(found.wanted);
        assert!(parse_reply(addr, &reply, &query, None).is_none());
        assert!(parse_reply(addr, &reply, &query, Some(OTHER)).is_none());
        reply[..8].copy_from_slice(IDLE);
        assert!(parse_reply(addr, &reply, &query, Some(ID)).is_none());
    }

    #[test]
    fn udp_discovery_and_tcp_transfer_share_a_port() {
        let listener = Listener::bind(test_port()).unwrap();
        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, listener.port);
        assert!(listener.poll(ID, None, false).unwrap().is_none());
        // A poll can drain several datagrams using one wanted snapshot.
        // Change that snapshot between polls before sending the next probe.
        let (change, changed) = sync_channel(0);
        let worker = {
            thread::spawn(move || {
                let mut wanted = false;
                let started = Instant::now();
                while started.elapsed() < Duration::from_secs(5) {
                    if changed.try_recv().is_ok() {
                        wanted = true;
                    }
                    if let Some((mut stream, peer)) =
                        listener.poll(ID, Some(TICKET), wanted).unwrap()
                    {
                        assert!(peer.ip().is_loopback());
                        stream.write_all(b"ok").unwrap();
                        return;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                panic!("no loopback TCP connection");
            })
        };
        let found = search(
            addr.port(),
            false,
            None,
            Some(*addr.ip()),
            Duration::from_millis(500),
        )
        .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].addr, addr);
        assert_eq!(found[0].ticket, TICKET);
        assert!(!probe(addr, false, ID).unwrap());
        change.send(()).unwrap();
        assert!(probe(addr, false, ID).unwrap());
        assert!(probe(addr, false, OTHER).is_err());
        let mut client = connect(addr, false).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut bytes = [0; 2];
        client.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"ok");
        worker.join().unwrap();
    }
}
