//! An Android target may introduce its paired PCs to one another. Introductions
//! travel only in a resumed, authenticated session for that same target. Each
//! PC still pins its counterpart's key and checks a separate reciprocal grant.
use super::*;
use crate::data::Bridge;
use protocol::{read, send};

#[cfg(test)]
#[path = "direct_tests.rs"]
mod tests;

// Bound both the frame size and the total number of grants a phone can offer
// in one exchange. Neither limit applies to normal file synchronization.
const BATCH: usize = 16;
const MAX_PEERS: usize = 128;
const RECENT: Duration = Duration::from_secs(90);
const FALLBACK: Duration = Duration::from_secs(3);

/// Short-lived routing hints only. Pausing or deleting a phone cannot affect
/// the direct grant, and stale hints never prevent the phone from catching up.
#[derive(Default)]
pub(super) struct Priority {
    direct: HashMap<String, Instant>,
    fallback: HashMap<String, Instant>,
}

impl Priority {
    pub(super) fn record(&mut self, b: &Binding, success: bool, now: Instant, interval: Duration) {
        self.fallback.remove(&b.grant);
        if b.via.is_some() {
            self.direct.retain(|_, until| *until > now);
            if success {
                // Keep the hint until the next scheduled poll even for a
                // long interval. The relay fallback remains three seconds.
                let lifetime = RECENT.max(interval + Duration::from_secs(10));
                self.direct.insert(b.grant.clone(), now + lifetime);
            } else {
                self.direct.remove(&b.grant);
            }
        }
    }

    /// Tell a phone only about routes it introduced on this target. The IDs
    /// are already known to it. Never advertise another registration or IP.
    pub(super) fn recent(&self, target: &Target, phone: &Binding, now: Instant) -> HashSet<String> {
        if !phone.mobile {
            return HashSet::new();
        }
        target
            .devices
            .iter()
            .filter(|b| {
                b.available()
                    && b.sends()
                    && b.via
                        .as_ref()
                        .is_some_and(|via| via.peer == phone.peer && via.grant == phone.grant)
                    && self.direct.get(&b.grant).is_some_and(|until| *until > now)
            })
            .map(|b| b.grant.clone())
            .take(MAX_PEERS)
            .collect()
    }

    pub(super) fn deferred(&self, b: &Binding, now: Instant) -> bool {
        self.fallback
            .get(&b.grant)
            .is_some_and(|until| *until > now)
    }
}

impl Schedule {
    /// When A sent bytes to Android and has a live direct route to B, wake
    /// that route now. Android keeps its own copy and still checks B shortly
    /// afterwards, so a departed PC cannot strand a file on the phone.
    pub(super) fn wake_others(
        &mut self,
        target: &Target,
        device: &Binding,
        totals: &Totals,
        exchange: &Exchange,
        propagate: bool,
        now: Instant,
    ) {
        let changed = propagate || totals.received > 0 || totals.folders > 0;
        for b in target
            .devices
            .iter()
            .filter(|b| b.enabled && b.peer != device.peer)
        {
            let direct = exchange.preferred.contains(&b.grant);
            if !(changed || direct && device.mobile && totals.sent > 0) {
                continue;
            }
            let key = (target.id.clone(), b.peer.clone());
            if direct && exchange.introducing && totals.received > 0 && !propagate {
                // Repeated writes cannot move the first fallback deadline.
                self.priority
                    .fallback
                    .entry(b.grant.clone())
                    .or_insert(now + FALLBACK);
            }
            self.wake(&key, now);
            if b.host {
                self.dirty.insert(key);
            }
        }
    }
}

#[derive(Serialize, Deserialize)]
enum Request {
    Sync,
    Introduce { recent: HashSet<String> },
    Direct { check_policy: bool, upstream: bool },
}

#[derive(Serialize, Deserialize)]
struct Introduction {
    peer: String,
    name: String,
    remote: String,
    grant: String,
    port: u16,
    host: bool,
    direction: Direction,
    check_policy: bool,
}

/// Never disclose either registration with the phone to another PC. A pair
/// of introductions is scoped to these exact grants, devices and targets.
fn direct_grant(phone: &str, id: &str, host: &Binding, guest: &Binding) -> String {
    let mut key = blake3::Hasher::new();
    key.update(b"N2K/introduced-lan/v1")
        .update(phone.as_bytes())
        .update(id.as_bytes());
    for pc in [host, guest] {
        key.update(pc.peer.as_bytes())
            .update(pc.remote.as_bytes())
            .update(pc.grant.as_bytes())
            .update(&[pc.direction.mode() as u8]);
    }
    key.finalize().to_hex()[..32].to_owned()
}

fn eligible(b: &Binding) -> bool {
    b.enabled && !b.host && !b.mobile && b.via.is_none() && !b.rules.active()
}

impl Introduction {
    /// Both bindings are viewed from the guest phone. Never compose a flow
    /// unless it is already possible through this phone in that direction.
    fn offer(phone: &str, id: &str, to: &Binding, other: &Binding) -> Option<Self> {
        if to.peer == other.peer
            || !eligible(to)
            || !eligible(other)
            || other.last.is_none()
            || other.remote_features.and_then(|f| f.policy).is_none()
        {
            return None;
        }
        let (owner, check_policy) = match (to.source, other.source) {
            (Some(false), Some(true)) => (true, false),
            (Some(true), Some(false)) => (false, false),
            _ => (to.peer < other.peer, true),
        };
        // A one-way link always listens on its sole sender, even when both
        // PCs originally inherited the phone's policy.
        let (host, direction) = match (
            to.receives() && other.sends(),
            other.receives() && to.sends(),
        ) {
            (true, true) => (owner, Direction::Both),
            (true, false) => (true, Direction::Phone),
            (false, true) => (false, Direction::Phone),
            (false, false) => return None,
        };
        let (first, second) = if host { (to, other) } else { (other, to) };
        Some(Self {
            peer: other.peer.clone(),
            name: other.name.clone(),
            remote: other.remote.clone(),
            grant: direct_grant(phone, id, first, second),
            port: other.port,
            host,
            direction,
            check_policy,
        })
    }

    /// Only the local, authenticated mobile grant determines the roots and
    /// upper bound on direction. A phone cannot supply a path or IP address.
    fn accept(self, local: &str, mobile: &Binding) -> Result<Binding> {
        let hex = |id: &str, len: usize| {
            id.len() == len
                && id
                    .bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        };
        ensure!(
            mobile.mobile
                && mobile.host
                && mobile.via.is_none()
                && mobile.enabled
                && self.peer != local
                && self.peer != mobile.peer
                && hex(&self.peer, 64)
                && hex(&self.remote, 32)
                && hex(&self.grant, 32)
                && self.grant != mobile.grant
                && self.port >= 1024
                && !self.name.trim().is_empty()
                && self.name.chars().count() <= 32
                && !self.name.chars().any(char::is_control),
            "スマホから受け取った接続情報が無効"
        );
        ensure!(
            self.direction != Direction::Pc
                && if self.check_policy {
                    self.direction == Direction::Phone || self.host == (local < self.peer.as_str())
                } else {
                    mobile.source == Some(self.host)
                },
            "直接接続の同期元が登録内容と一致しない"
        );
        let b = Binding {
            rules: Default::default(),
            keep_expired: false,
            range_revision: Default::default(),
            peer: self.peer,
            name: self.name,
            mobile: false,
            via: Some(Bridge {
                restricted: false,
                peer: mobile.peer.clone(),
                grant: mobile.grant.clone(),
                check_policy: self.check_policy,
                last_source: None,
            }),
            peer_root: None,
            remote: self.remote,
            grant: self.grant,
            host: self.host,
            source: Some(self.host),
            prefer_source: true,
            direction: self.direction,
            link: Link::Lan,
            // Use local discovery, never a network endpoint supplied by a peer.
            address: String::new(),
            port: self.port,
            usb_key: None,
            remote_features: None,
            excluded: false,
            enabled: true,
            last: None,
        };
        ensure!(
            (!b.sends() || mobile.sends()) && (!b.receives() || mobile.receives()),
            "直接接続の同期方向が登録の範囲を超えている"
        );
        Ok(b)
    }
}

#[derive(Default)]
pub(super) struct Exchange {
    pub(super) peer_root: Option<[u8; 32]>,
    roster: Vec<Binding>,
    pub(super) introducing: bool,
    pub(super) check_policy: bool,
    pub(super) source_is_host: Option<bool>,
    preferred: HashSet<String>,
}

impl Exchange {
    // When both PCs follow Android or each retains its own pre-0.4 source
    // registration, neither may replace the other's policy. A sole remaining
    // policy takes precedence, then the listener if both were removed.
    fn choose_source(&mut self, direction: Direction, host_upstream: bool, guest_upstream: bool) {
        // A one-way receiver cannot become the source. If it still follows
        // Android, the sole sender must respect that policy even after the
        // sender has removed its own phone registration.
        self.check_policy = guest_upstream && (host_upstream || direction == Direction::Phone);
        self.source_is_host =
            Some(direction == Direction::Phone || host_upstream || !guest_upstream);
    }

    pub(super) fn negotiate<S: Read + Write>(
        stream: &mut S,
        engine: &Engine,
        target: &Target,
        b: &Binding,
        remote: Option<Features>,
        recent: HashSet<String>,
    ) -> Result<Self> {
        let local = engine.id.as_str();
        let mut exchange = Self::default();
        if remote.and_then(|f| f.policy).is_none() {
            ensure!(b.via.is_none(), "直接接続する PC の N2K を更新する");
            return Ok(exchange);
        }
        let upstream = b.via.as_ref().is_some_and(|via| {
            via.has_local_source(target)
                || (via.check_policy
                    && target.devices.iter().any(|other| {
                        other.mobile && other.via.is_none() && other.source != Some(true)
                    }))
        });
        if b.host {
            if let Some(via) = &b.via {
                send(
                    stream,
                    &Request::Direct {
                        check_policy: via.check_policy,
                        upstream,
                    },
                )?;
                let guest_upstream: bool = read(stream)?;
                ensure!(
                    !guest_upstream || via.check_policy,
                    "直接接続の同期元が異なる"
                );
                exchange.choose_source(b.direction, upstream, guest_upstream);
                return Ok(exchange);
            }
            if b.mobile
                && remote
                    .and_then(|f| f.capabilities)
                    .is_none_or(|c| c.introduction)
                && !b.rules.active()
                && !remote.and_then(|f| f.one_way).is_some_and(|s| s.active())
            {
                send(
                    stream,
                    &Request::Introduce {
                        recent: recent.clone(),
                    },
                )?;
                exchange.preferred = recent;
                let count: usize = read(stream)?;
                ensure!(count <= MAX_PEERS, "直接接続する機器が多すぎる");
                let mut devices = Vec::with_capacity(count);
                let mut seen = HashSet::new();
                let mut grants = HashSet::new();
                while devices.len() < count {
                    let chunk: Vec<Introduction> = read(stream)?;
                    ensure!(
                        chunk.len() == BATCH.min(count - devices.len()),
                        "直接接続の機器数が一致しない"
                    );
                    for item in chunk {
                        ensure!(
                            seen.insert(item.peer.clone()) && grants.insert(item.grant.clone()),
                            "直接接続の機器が重複している"
                        );
                        devices.push(item.accept(local, b)?);
                    }
                }
                exchange.roster = devices;
            } else {
                send(stream, &Request::Sync)?;
            }
        } else {
            let recent = match (read::<_, Request>(stream)?, &b.via) {
                (Request::Sync, None) => return Ok(exchange),
                (
                    Request::Direct {
                        check_policy,
                        upstream: host_upstream,
                    },
                    Some(via),
                ) => {
                    ensure!(
                        via.check_policy == check_policy && (!host_upstream || check_policy),
                        "直接接続の同期元が異なる"
                    );
                    send(stream, &upstream)?;
                    exchange.choose_source(b.direction, host_upstream, upstream);
                    return Ok(exchange);
                }
                (Request::Introduce { recent }, None) if recent.len() <= MAX_PEERS => recent,
                _ => bail!("機器の登録方法が一致しない"),
            };
            // Only a mobile QR guest may disclose a roster, never a PC
            // paired by code or one of the introduced LAN routes itself.
            ensure!(
                (platform::MOBILE || cfg!(test))
                    && b.enabled
                    && !b.host
                    && !b.mobile
                    && b.via.is_none(),
                "スマホの登録以外では機器の紹介はできない"
            );
            // The request may arrive long after the TLS handshake and SAF
            // validation. A different PC could have been paused or unpaired
            // in that time. Never disclose its stale grant from the snapshot.
            let latest = engine.inner().prefs.target(&target.id)?.clone();
            ensure!(
                latest.enabled && latest.binding(&b.peer) == Some(b),
                "同期設定が変わった"
            );
            exchange.introducing = true;
            let mut roster = latest
                .devices
                .iter()
                .filter_map(|other| {
                    let offer = Introduction::offer(local, &target.id, b, other)?;
                    if recent.contains(&offer.grant) {
                        exchange.preferred.insert(other.grant.clone());
                    }
                    Some(offer)
                })
                .take(MAX_PEERS + 1)
                .collect::<Vec<_>>();
            if roster.len() > MAX_PEERS {
                // Fail closed without interrupting ordinary synchronization.
                roster.clear();
            }
            send(stream, &roster.len())?;
            for chunk in roster.chunks(BATCH) {
                send(stream, &chunk)?;
            }
        }
        Ok(exchange)
    }

    /// Accept new introductions only after sync and TLS close succeed.
    /// Once accepted, each PC registration stands on its own. A later phone
    /// roster (or removing the phone) cannot modify, resume or revoke it.
    pub(super) fn apply(self, prefs: &mut Settings, key: &Key, b: &Binding) -> Vec<Key> {
        let mut roster = self.roster;
        if roster.is_empty() {
            return Vec::new();
        }
        let assigned: HashSet<_> = prefs
            .targets
            .iter()
            .flat_map(|t| t.devices.iter().map(|b| b.grant.as_str()))
            .collect();
        roster.retain(|new| {
            !assigned.contains(new.grant.as_str())
                && !prefs.targets.iter().any(|t| {
                    t.id != key.0
                        && t.binding(&new.peer)
                            .is_some_and(|old| old.remote == new.remote)
                })
        });
        let Ok(t) = prefs.target_mut(&key.0) else {
            return Vec::new();
        };
        if !t.enabled
            || !t
                .binding(&key.1)
                .is_some_and(|m| m.enabled && m.grant == b.grant)
        {
            return Vec::new();
        }
        let mut changed = Vec::new();
        for new in roster {
            if t.binding(&new.peer).is_none() && !t.blocked_peers.contains(&new.peer) {
                changed.push((key.0.clone(), new.peer.clone()));
                t.devices.push(new);
            }
        }
        changed
    }
}

pub(super) fn baseline(target: &Target, b: &Binding) -> Option<n2k_sync::Relay> {
    let via = b.via.as_ref()?;
    let phone = via.introducer(target).filter(|p| p.enabled)?;
    Some(n2k_sync::Relay {
        peer_id: format!("{}:{}", phone.peer, phone.grant),
        item_id: format!("{}:{}", phone.peer, phone.remote),
        peer_root: phone.peer_root?,
    })
}

/// An explicit registration always supersedes a prior unpair or introduction.
pub(super) fn replace_registration(target: &mut Target, new: &Binding) {
    if new.mobile {
        target.restrict_routes(&new.peer, new.rules.active());
    }
    target.blocked_peers.retain(|id| *id != new.peer);
    target.devices.retain(|b| b.peer != new.peer);
}
