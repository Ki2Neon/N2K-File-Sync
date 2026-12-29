//! A short-lived, item-specific UDP return path. The connecting side keeps an
//! outbound mapping open, including on networks where unsolicited inbound
//! traffic is blocked. A notification ONLY schedules a normal TLS resume.
//! Nothing in a datagram chooses a path, a peer address, or a direction.
use super::*;

const WATCH: &[u8; 8] = b"N2K/3 W?";
const QUEUED: &[u8; 8] = b"N2K/3 W.";
const CHANGED: &[u8; 8] = b"N2K/3 W!";
const KEEPALIVE: Duration = Duration::from_secs(15);
const RETRY: Duration = Duration::from_secs(3);

fn message(mut packet: Packet, grant: &str, kind: &[u8; 8]) -> Packet {
    packet[..8].copy_from_slice(kind);
    let tag = hint(grant, &packet);
    packet[24..].copy_from_slice(&tag);
    packet
}

struct Subscriber {
    addr: SocketAddrV4,
    nonce: Packet,
    valid_until: Instant,
}

#[derive(Default)]
pub struct Subscriptions(HashMap<String, Subscriber>);

impl Subscriptions {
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
        if !query.starts_with(WATCH) {
            return;
        }
        // One short-lived slot per registered link. Only reply to the sender
        // seen on the local interface, never a port supplied in a payload.
        let Some((grant, _)) = grants
            .iter()
            .find(|(grant, _)| message(packet, grant, WATCH) == packet)
        else {
            return;
        };
        let _ = socket.send_to(&message(packet, grant, QUEUED), from);
        self.0.insert(
            grant.clone(),
            Subscriber {
                addr: from,
                nonce: packet,
                valid_until: Instant::now() + KEEPALIVE * 2,
            },
        );
    }

    pub(super) fn dispatch(&mut self, socket: &UdpSocket, grants: &HashMap<String, bool>) {
        let now = Instant::now();
        self.0.retain(|grant, sub| {
            if now >= sub.valid_until {
                return false;
            }
            // Pausing releases the socket. Hold the challenge until expiry
            // without notifying an absent or disabled registration.
            if grants.get(grant) != Some(&true) {
                return true;
            }
            // Only one response per challenge. Dropped datagrams are retried
            // with a fresh challenge, and periodic reconciliation still runs.
            let _ = socket.send_to(&message(sub.nonce, grant, CHANGED), sub.addr);
            false
        });
    }
}

pub type Routes = HashMap<String, SocketAddrV4>;

struct Pending {
    query: Packet,
    next: Instant,
}

#[derive(Default)]
pub struct ChangeClient {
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
        self.pending.retain(|grant, _| routes.contains_key(grant));
        let mut changed = Vec::new();
        let mut buf = [0; PACKET_LEN + 1];
        for _ in 0..64 {
            let Ok((PACKET_LEN, SocketAddr::V4(addr))) = s.recv_from(&mut buf) else {
                break;
            };
            let received = &buf[..PACKET_LEN];
            for (grant, endpoint) in routes {
                if *endpoint != addr {
                    continue;
                }
                let Some(p) = self.pending.get_mut(grant) else {
                    continue;
                };
                if p.query[8..24] != received[8..24] {
                    continue;
                }
                if received == message(p.query, grant, CHANGED) {
                    changed.push(grant.clone());
                    // Retire this nonce immediately, including for duplicate packets.
                    self.pending.remove(grant);
                } else if received == message(p.query, grant, QUEUED) {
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
            let query = message(request(None)?, grant, WATCH);
            // A route to one saved address can disappear while other peers
            // are online. Retry only this challenge on the next retry tick.
            let _ = s.send_to(&query, endpoint);
            self.pending.insert(
                grant.clone(),
                Pending {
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
        let old = client.pending[&active].query;
        let mut addr = client.socket.as_ref().unwrap().local_addr().unwrap();
        addr.set_ip(Ipv4Addr::LOCALHOST.into());
        let start = Instant::now();
        loop {
            server
                .poll_with_changes(&"c".repeat(64), None, false, &grants, &mut subscriptions)
                .unwrap();
            let changed = client.poll(&routes, false).unwrap();
            if !changed.is_empty() {
                assert_eq!(changed, vec![active.clone()]);
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(10));
        }
        server
            .udp
            .send_to(&message(old, &active, CHANGED), addr)
            .unwrap();
        assert!(client.poll(&routes, false).unwrap().is_empty());
        client.poll(&Routes::new(), false).unwrap();
        assert!(client.socket.is_none() && client.pending.is_empty());
    }
}
