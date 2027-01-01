//! A short-lived, item-specific UDP return path. The connecting side keeps an
//! outbound mapping open, including on networks where unsolicited inbound
//! traffic is blocked. A notification ONLY schedules a normal TLS resume.
//! Nothing in a datagram chooses a path, a peer address, or a direction.
use super::*;
use zeroize::Zeroizing;

const WATCH: &[u8; 8] = b"N2K/4 W?";
const CHALLENGE: &[u8; 8] = b"N2K/4 W+";
const PROVE: &[u8; 8] = b"N2K/4 W=";
const QUEUED: &[u8; 8] = b"N2K/4 W.";
const CHANGED: &[u8; 8] = b"N2K/4 W!";
const KEEPALIVE: Duration = Duration::from_secs(15);
const RETRY: Duration = Duration::from_secs(3);

fn tag(packet: &Packet, grant: &str, binding: &[u8]) -> blake3::Hash {
    let key = Zeroizing::new(blake3::derive_key(
        "N2K-File-Sync 2026-12-30 UDP change notifications v4",
        grant.as_bytes(),
    ));
    blake3::Hasher::new_keyed(&key)
        .update(&packet[..24])
        .update(binding)
        .finalize()
}

fn message(mut packet: Packet, grant: &str, kind: &[u8; 8], binding: &[u8]) -> Packet {
    packet[..8].copy_from_slice(kind);
    let mac = tag(&packet, grant, binding);
    packet[24..].copy_from_slice(mac.as_bytes());
    packet
}

// One short-lived cookie key per grant. A replayed WATCH cannot evict the
// active subscriber or invalidate a challenge already sent to another port.
// Consuming a valid proof discards the key and all its outstanding cookies.
struct Challenge {
    key: Zeroizing<[u8; 32]>,
    valid_until: Instant,
}

impl Challenge {
    fn new(now: Instant) -> Option<Self> {
        let mut key = Zeroizing::new([0; 32]);
        getrandom::fill(&mut key[..]).ok()?;
        Some(Self {
            key,
            valid_until: now + RETRY * 2,
        })
    }

    fn cookie(&self, from: SocketAddrV4) -> [u8; 16] {
        let mut addr = [0; 6];
        addr[..4].copy_from_slice(&from.ip().octets());
        addr[4..].copy_from_slice(&from.port().to_be_bytes());
        let mac = blake3::keyed_hash(&self.key, &addr);
        mac.as_bytes()[..16].try_into().unwrap()
    }
}

struct Subscriber {
    addr: SocketAddrV4,
    nonce: Packet,
    valid_until: Instant,
}

#[derive(Default)]
pub struct Subscriptions {
    pub policies: HashMap<String, RoutePolicy>,
    pub invite: Option<RoutePolicy>,
    pub confirmed: Vec<(String, Ipv4Addr)>,
    challenges: HashMap<String, Challenge>,
    active: HashMap<String, Subscriber>,
}

impl Subscriptions {
    pub(crate) fn has_subscriber(&self, grant: &str) -> bool {
        self.active
            .get(grant)
            .is_some_and(|s| s.valid_until > Instant::now())
    }

    pub(super) fn allowed(&self, ip: Ipv4Addr) -> bool {
        (self.policies.is_empty() && self.invite.is_none())
            || self.invite.as_ref().is_some_and(|p| p.permits(ip))
            || self.policies.values().any(|p| p.permits(ip))
    }

    pub(crate) fn suspend(&mut self) {
        self.policies.clear();
        self.invite = None;
        self.confirmed.clear();
        self.challenges.clear();
        let now = Instant::now();
        self.active.retain(|_, sub| now < sub.valid_until);
    }

    pub(super) fn accept(
        &mut self,
        socket: &UdpSocket,
        from: SocketAddrV4,
        query: &[u8],
        grants: &HashMap<String, bool>,
    ) {
        let Ok(packet) = <Packet>::try_from(query) else {
            return;
        };
        if !query.starts_with(WATCH) && !query.starts_with(PROVE) {
            return;
        }
        // Compare the keyed tag as a BLAKE3 Hash, never as a byte array.
        let Some(grant) = grants
            .keys()
            .find(|grant| tag(&packet, grant, &[]) == packet[24..])
        else {
            return;
        };
        if self
            .policies
            .get(grant)
            .is_some_and(|p| !p.permits(*from.ip()))
        {
            return;
        }
        let now = Instant::now();
        if query.starts_with(WATCH) {
            if self
                .challenges
                .get(grant)
                .is_none_or(|c| c.valid_until <= now)
            {
                let Some(challenge) = Challenge::new(now) else {
                    return;
                };
                self.challenges.insert(grant.clone(), challenge);
            }
            let mut response = [0; PACKET_LEN];
            response[8..24].copy_from_slice(&self.challenges[grant].cookie(from));
            // Bind this reply to the client's watch nonce. Only the endpoint
            // that receives the cookie can prove the return path.
            let reply = message(response, grant, CHALLENGE, &packet[8..24]);
            let _ = socket.send_to(&reply, from);
            return;
        }
        if !self
            .challenges
            .get(grant)
            .is_some_and(|c| now < c.valid_until && c.cookie(from) == packet[8..24])
        {
            return;
        }
        self.challenges.remove(grant);
        let _ = socket.send_to(&message(packet, grant, QUEUED, &[]), from);
        self.confirmed.push((grant.clone(), *from.ip()));
        self.active.insert(
            grant.clone(),
            Subscriber {
                addr: from,
                nonce: packet,
                valid_until: now + KEEPALIVE * 2,
            },
        );
    }

    pub(super) fn dispatch(&mut self, socket: &UdpSocket, grants: &HashMap<String, bool>) {
        let now = Instant::now();
        self.challenges
            .retain(|grant, c| now < c.valid_until && grants.contains_key(grant));
        self.active.retain(|grant, sub| {
            if now >= sub.valid_until
                || self
                    .policies
                    .get(grant)
                    .is_some_and(|p| !p.permits(*sub.addr.ip()))
            {
                return false;
            }
            // Preserve an already confirmed path during a brief pause. A
            // missing or disabled registration cannot trigger notifications.
            if grants.get(grant) != Some(&true) {
                return true;
            }
            // Only one response per challenge. Dropped datagrams are retried
            // with a fresh challenge, and periodic reconciliation still runs.
            let _ = socket.send_to(&message(sub.nonce, grant, CHANGED, &[]), sub.addr);
            false
        });
    }
}

pub type Routes = HashMap<String, SocketAddrV4>;

struct Pending {
    endpoint: SocketAddrV4,
    query: Packet,
    next: Instant,
}

#[derive(Default)]
pub struct ChangeClient {
    pub confirmed: Vec<(String, Ipv4Addr)>,
    socket: Option<UdpSocket>,
    wifi_only: bool,
    pending: HashMap<String, Pending>,
}

impl ChangeClient {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn poll(&mut self, routes: &Routes, wifi_only: bool) -> Result<Vec<String>> {
        if wifi_only != self.wifi_only || routes.is_empty() {
            self.reset();
            self.wifi_only = wifi_only;
        }
        if routes.is_empty() {
            return Ok(Vec::new());
        }
        if self.socket.is_none() {
            let s = socket(Type::DGRAM, Protocol::UDP, wifi_only)?;
            s.bind(&SocketAddrV4::new(udp_bind_addr(), 0).into())?;
            s.set_nonblocking(true)?;
            self.socket = Some(s.into());
        }
        let s = self.socket.as_ref().unwrap();
        let now = Instant::now();
        self.pending
            .retain(|grant, p| routes.get(grant) == Some(&p.endpoint) && now < p.next);
        let mut changed = Vec::new();
        let mut buf = [0; PACKET_LEN + 1];
        for _ in 0..64 {
            let Ok((PACKET_LEN, SocketAddr::V4(addr))) = s.recv_from(&mut buf) else {
                break;
            };
            let received: &Packet = buf[..PACKET_LEN].try_into().unwrap();
            for (grant, endpoint) in routes {
                if *endpoint != addr {
                    continue;
                }
                let Some(p) = self.pending.get_mut(grant) else {
                    continue;
                };
                if p.query.starts_with(WATCH) {
                    if received.starts_with(CHALLENGE)
                        && tag(received, grant, &p.query[8..24]) == received[24..]
                    {
                        p.query = message(*received, grant, PROVE, &[]);
                        let _ = s.send_to(&p.query, endpoint);
                        break;
                    }
                    continue;
                }
                if p.query[8..24] != received[8..24] || tag(received, grant, &[]) != received[24..]
                {
                    continue;
                }
                if received.starts_with(CHANGED) {
                    self.confirmed.push((grant.clone(), *addr.ip()));
                    changed.push(grant.clone());
                    // Retire this nonce immediately, including for duplicate packets.
                    self.pending.remove(grant);
                } else if p.query.starts_with(PROVE) && received.starts_with(QUEUED) {
                    // Only the first ACK may extend the retry deadline.
                    self.confirmed.push((grant.clone(), *addr.ip()));
                    p.query = *received;
                    p.next = now + KEEPALIVE;
                }
                break;
            }
        }
        for (grant, endpoint) in routes {
            if !reachable(*endpoint.ip())
                || self.pending.get(grant).is_some_and(|p| p.next > now)
                || changed.contains(grant)
            {
                continue;
            }
            let query = message(request(None)?, grant, WATCH, &[]);
            // A route to one saved address can disappear while other peers
            // are online. Retry only this challenge on the next retry tick.
            let _ = s.send_to(&query, endpoint);
            self.pending.insert(
                grant.clone(),
                Pending {
                    endpoint: *endpoint,
                    query,
                    next: now + RETRY,
                },
            );
        }
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receive(socket: &UdpSocket) -> Packet {
        let mut packet = [0; PACKET_LEN];
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        assert_eq!(socket.recv_from(&mut packet).unwrap().0, PACKET_LEN);
        packet
    }

    #[test]
    fn old_watches_or_proofs_cannot_displace_or_revive_a_subscription() {
        let host = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let client = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let other = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = |socket: &UdpSocket| match socket.local_addr().unwrap() {
            SocketAddr::V4(addr) => addr,
            _ => unreachable!(),
        };
        let grant = "d".repeat(32);
        let grants = HashMap::from([(grant.clone(), false)]);
        let mut subscriptions = Subscriptions::default();
        let watch = message(request(None).unwrap(), &grant, WATCH, &[]);
        let mut legacy = watch;
        legacy[..8].copy_from_slice(b"N2K/3 W?");
        let old_tag = hint(&grant, &legacy);
        legacy[24..].copy_from_slice(&old_tag);
        subscriptions.accept(&host, addr(&client), &legacy, &grants);
        let mut bad = watch;
        bad[24] ^= 1;
        subscriptions.accept(&host, addr(&client), &bad, &grants);
        assert!(subscriptions.challenges.is_empty() && subscriptions.active.is_empty());
        subscriptions.accept(&host, addr(&client), &watch, &grants);
        let challenge = receive(&client);
        assert!(challenge.starts_with(CHALLENGE));
        assert_eq!(tag(&challenge, &grant, &watch[8..24]), challenge[24..]);
        let proof = message(challenge, &grant, PROVE, &[]);
        subscriptions.accept(&host, addr(&other), &watch, &grants);
        subscriptions.accept(&host, addr(&other), &proof, &grants);
        assert!(subscriptions.active.is_empty());
        subscriptions.accept(&host, addr(&client), &proof, &grants);
        assert!(receive(&client).starts_with(QUEUED));
        assert!(subscriptions.challenges.is_empty());
        let expires = subscriptions.active[&grant].valid_until;
        subscriptions.accept(&host, addr(&other), &watch, &grants);
        for from in [addr(&other), addr(&client)] {
            subscriptions.accept(&host, from, &proof, &grants);
        }
        assert_eq!(subscriptions.active[&grant].addr, addr(&client));
        assert_eq!(subscriptions.active[&grant].valid_until, expires);
        subscriptions.dispatch(&host, &HashMap::from([(grant.clone(), true)]));
        assert!(receive(&client).starts_with(CHANGED));
        subscriptions.accept(&host, addr(&client), &proof, &grants);
        assert!(subscriptions.active.is_empty());
        subscriptions.dispatch(&host, &HashMap::new());
        assert!(subscriptions.challenges.is_empty());
    }

    #[test]
    fn duplicate_acknowledgements_cannot_extend_a_watch_indefinitely() {
        let server = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let SocketAddr::V4(endpoint) = server.local_addr().unwrap() else {
            unreachable!()
        };
        let grant = "d".repeat(32);
        let routes = Routes::from([(grant.clone(), endpoint)]);
        let mut client = ChangeClient::default();
        client.poll(&routes, false).unwrap();
        let watch = receive(&server);
        let addr = client.socket.as_ref().unwrap().local_addr().unwrap();
        let bad = message(request(None).unwrap(), &grant, CHALLENGE, &[]);
        server.send_to(&bad, addr).unwrap();
        client.poll(&routes, false).unwrap();
        assert_eq!(client.pending[&grant].query, watch);
        let challenge = message(request(None).unwrap(), &grant, CHALLENGE, &watch[8..24]);
        server.send_to(&challenge, addr).unwrap();
        let start = Instant::now();
        loop {
            client.poll(&routes, false).unwrap();
            if client.pending[&grant].query.starts_with(PROVE) {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(5));
        }
        let proof = receive(&server);
        let ack = message(proof, &grant, QUEUED, &[]);
        server.send_to(&ack, addr).unwrap();
        loop {
            client.poll(&routes, false).unwrap();
            if client.pending[&grant].query.starts_with(QUEUED) {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(5));
        }
        let expires = client.pending[&grant].next;
        server.send_to(&ack, addr).unwrap();
        std::thread::sleep(Duration::from_millis(10));
        assert!(client.poll(&routes, false).unwrap().is_empty());
        assert_eq!(client.pending[&grant].next, expires);
    }

    #[test]
    fn only_the_matching_live_challenge_and_link_can_wake() {
        let port = test_port();
        let endpoint = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
        let server = Listener::bind(port).unwrap();
        let mut subscriptions = Subscriptions::default();
        let mut client = ChangeClient::default();
        let active = "b".repeat(32);
        let grants = HashMap::from([("a".repeat(32), false), (active.clone(), true)]);
        let routes: Routes = grants.keys().map(|g| (g.clone(), endpoint)).collect();
        assert!(client.poll(&routes, false).unwrap().is_empty());
        let mut old = client.pending[&active].query;
        let mut addr = client.socket.as_ref().unwrap().local_addr().unwrap();
        addr.set_ip(Ipv4Addr::LOCALHOST.into());
        let start = Instant::now();
        loop {
            server
                .poll_with_changes(&"c".repeat(64), None, false, &grants, &mut subscriptions)
                .unwrap();
            let changed = client.poll(&routes, false).unwrap();
            // The QUEUED acknowledgment and CHANGED datagram can arrive
            // in separate polls. Retain the original proof for the replay.
            if let Some(p) = client.pending.get(&active)
                && p.query.starts_with(PROVE)
            {
                old = p.query;
            }
            if !changed.is_empty() {
                assert_eq!(changed, vec![active.clone()]);
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(old.starts_with(PROVE));
        server
            .udp
            .send_to(&message(old, &active, CHANGED, &[]), addr)
            .unwrap();
        assert!(client.poll(&routes, false).unwrap().is_empty());
        client.poll(&Routes::new(), false).unwrap();
        assert!(client.socket.is_none() && client.pending.is_empty());
    }
}
