//! A listening socket and a discovery response are not proof of a peer.
use super::*;
use std::net::Ipv4Addr;

#[derive(Clone, Copy)]
enum Confirmation<'a> {
    Usb(&'a str),
    Lan(Ipv4Addr),
}

pub(super) const TTL: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
pub(super) struct Seen {
    usb: Option<Instant>,
    pub(super) last: Instant,
    published: Instant,
    pub(super) link: Link,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Counts {
    pub transferring: usize,
    pub connected: usize,
    pub interrupted: usize,
}

impl std::fmt::Display for Counts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "転送中({})・接続中({})・中断中({})",
            self.transferring, self.connected, self.interrupted
        )
    }
}

impl Seen {
    fn route(&self) -> Option<Link> {
        (self.last.elapsed() < TTL).then(|| {
            if self.usb.is_some_and(|at| at.elapsed() < TTL) {
                Link::Usb
            } else {
                self.link
            }
        })
    }
}

impl Status {
    /// A file grant being online does not mean a clipboard or a backup
    /// between the same two devices is enabled on the other side.
    pub fn item_online(&self, target: &str, peer: &str) -> Option<Link> {
        if let Some(job) = self
            .active
            .as_ref()
            .filter(|a| a.peer == peer && a.target == target)
        {
            return Some(job.link);
        }
        self.seen
            .get(&(target.to_owned(), peer.to_owned()))
            .and_then(Seen::route)
    }

    pub fn online(&self, peer: &str) -> Option<Link> {
        if let Some(job) = self.active.as_ref().filter(|a| a.peer == peer) {
            return Some(job.link);
        }
        self.seen
            .iter()
            .filter(|((_, p), _)| p == peer)
            .filter_map(|(_, s)| s.route())
            .max_by_key(|link| *link == Link::Usb)
    }

    pub fn counts(&self, prefs: &Settings) -> Counts {
        let mut states = HashMap::new();
        for target in &prefs.targets {
            for b in &target.devices {
                let state = states.entry(&b.peer).or_insert(0);
                if !target.enabled || !b.available() {
                    continue;
                }
                if self.active.as_ref().is_some_and(|a| {
                    a.peer == b.peer
                        && a.target == target.id
                        && a.progress.as_ref().is_some_and(|p| {
                            p.total_bytes > 0
                                && matches!(
                                    p.phase,
                                    n2k_sync::Phase::Sending | n2k_sync::Phase::Receiving
                                )
                        })
                }) {
                    *state = 2;
                } else if self.item_online(&target.id, &b.peer).is_some() {
                    *state = (*state).max(1);
                }
            }
        }
        let mut counts = Counts::default();
        for state in states.into_values() {
            match state {
                2 => counts.transferring += 1,
                1 => counts.connected += 1,
                _ => counts.interrupted += 1,
            }
        }
        counts
    }
}

impl Inner {
    pub(super) fn seen(&mut self, key: &Key, link: Link) -> bool {
        let now = Instant::now();
        if let Some(s) = self.status.seen.get_mut(key)
            && now.duration_since(s.last) < TTL
        {
            s.last = now;
            // UI snapshots contain timestamps. Refresh before a snapshot can
            // age out even if a peer keeps using exactly the same route.
            let changed = s.link != link || now.duration_since(s.published) >= TTL / 3;
            if changed {
                s.published = now;
            }
            s.link = link;
            if link == Link::Usb {
                s.usb = Some(now);
            }
            return changed;
        }
        self.status.seen.insert(
            key.clone(),
            Seen {
                usb: (link == Link::Usb).then_some(now),
                last: now,
                published: now,
                link,
            },
        );
        true
    }

    fn confirm_grant(&mut self, grant: &str, source: Confirmation<'_>) -> bool {
        if !self.prefs.resident {
            return false;
        }
        let Some((t, b)) = self
            .prefs
            .targets
            .iter()
            .filter(|t| t.enabled)
            .find_map(|t| {
                t.devices
                    .iter()
                    .find(|b| {
                        b.available()
                            && b.grant == grant
                            // Policy may have changed after polling the socket
                            // and before acquiring the engine lock.
                            && match source {
                                Confirmation::Usb(peer) => b.peer == peer && self.prefs.usb(b),
                                Confirmation::Lan(ip) => self.prefs.route(b).permits(ip),
                            }
                    })
                    .map(|b| (t, b))
            })
        else {
            return false;
        };
        let key = (t.id.clone(), b.peer.clone());
        if t.sharing.is_clipboard() {
            self.clips.connected(key.clone());
        }
        // Copying to another destination or re-reading a large local
        // file can take longer than the presence window. Only continuous
        // responses on the same grant can keep a receipt fresh. The active
        // grant's newly confirmed root isn't persisted until completion.
        if t.free_space
            && t.sharing.is_backup()
            && let Some((busy, _)) = &self.task
            && busy.0 == t.id
            && let Some((seen, root)) = self.schedule.backup_proofs.get_mut(&key)
            && seen.elapsed() < TTL
            && (busy == &key || Some(*root) == b.peer_root)
        {
            *seen = Instant::now();
        }
        self.seen(
            &key,
            match source {
                Confirmation::Usb(_) => Link::Usb,
                Confirmation::Lan(_) => Link::Lan,
            },
        )
    }
}

impl Engine {
    pub(super) fn usb_response(&self, peer: &str, grants: &[String], active: Option<&[u8]>) {
        let mut data = self.inner();
        if !data.prefs.resident {
            return;
        }
        let mut changed = false;
        if let Some(active) = active {
            for &i in active.iter().take(grants.len()) {
                if let Some(grant) = grants.get(usize::from(i)) {
                    changed |= data.confirm_grant(grant, Confirmation::Usb(peer));
                }
            }
        } else {
            // Older responses cannot confirm the new sharing types.
            let items: Vec<_> = data
                .prefs
                .targets
                .iter()
                .filter(|t| {
                    t.enabled
                        && t.sharing.normal()
                        && t.binding(peer).is_some_and(|b| {
                            b.available() && data.prefs.usb(b) && grants.contains(&b.grant)
                        })
                })
                .map(|t| (t.id.clone(), peer.to_owned()))
                .collect();
            for key in items {
                changed |= data.seen(&key, Link::Usb);
            }
        }
        if changed {
            self.publish();
        }
    }

    pub(super) fn confirmed(&self, grants: &mut Vec<(String, Ipv4Addr)>) {
        if grants.is_empty() {
            return;
        }
        let mut data = self.inner();
        let mut changed = false;
        for (grant, ip) in grants.drain(..) {
            changed |= data.confirm_grant(&grant, Confirmation::Lan(ip));
        }
        if changed {
            self.publish();
        }
    }

    pub(super) fn expire_presence(&self) {
        let mut data = self.inner();
        let active = data.task.as_ref().map(|(k, _)| k.clone());
        let old = data.status.seen.len();
        data.status
            .seen
            .retain(|id, s| active.as_ref() == Some(id) || s.last.elapsed() < TTL);
        let Inner { status, clips, .. } = &mut *data;
        let evicted = clips.evict(Instant::now());
        if clips.expire(status) || old != status.seen.len() {
            self.publish();
        }
        // A large tree must never be unlinked while holding the engine lock.
        drop(data);
        drop(evicted);
    }

    pub fn set_route(&self, peer: Option<&str>, policy: RoutePolicy) -> Result<()> {
        policy.validate()?;
        ensure!(
            policy != RoutePolicy::Usb || crate::data::Capabilities::LOCAL.usb,
            "この端末では USB 接続を使えない"
        );
        let mut data = self.inner();
        ensure!(data.pair.is_none(), "機器の登録完了後に経路を変更する");
        let mut prefs = data.prefs.clone();
        if let Some(id) = peer {
            ensure!(
                prefs.targets.iter().any(|t| t.binding(id).is_some()),
                "機器が登録されていない"
            );
            ensure!(
                policy != RoutePolicy::Usb
                    || cfg!(target_os = "android")
                    || prefs
                        .targets
                        .iter()
                        .filter_map(|t| t.binding(id))
                        .any(|b| b.mobile
                            && b.remote_features
                                .and_then(|f| f.capabilities)
                                .is_none_or(|c| c.usb)),
                "この機器とは LAN 接続のみ"
            );
            prefs.routes.insert(id.into(), policy);
        } else {
            prefs.default_route = policy;
        }
        prefs.save(&self.platform.state)?;
        data.prefs = prefs;
        if let Some(id) = peer {
            let ids: Vec<_> = data
                .prefs
                .targets
                .iter()
                .filter(|t| t.binding(id).is_some())
                .map(|t| t.id.clone())
                .collect();
            for target in ids {
                Self::stop_locked(&mut data, &target, Some(id));
            }
            data.schedule.probe.retain(|(p, _), _| p != id);
            data.mark_links(None, Some(id), false);
            if data.task.is_none()
                && let Some(usb) = &data.usb
            {
                usb.cancel();
            }
            data.last_usb_check = None;
        }
        self.invalidate_watches();
        self.publish();
        Ok(())
    }

    pub fn forget_peer(&self, peer: &str) -> Result<()> {
        let ids: Vec<_> = self
            .settings()
            .targets
            .iter()
            .filter(|t| t.binding(peer).is_some())
            .map(|t| t.id.clone())
            .collect();
        self.edit_checked(|prefs, active| {
            ensure!(
                active.is_none_or(|(_, p)| p != peer),
                "転送を停止してから解除する"
            );
            for t in &mut prefs.targets {
                if t.binding(peer).is_some() {
                    if !t.blocked_peers.iter().any(|p| p == peer) {
                        t.blocked_peers.push(peer.to_owned());
                    }
                    t.free_space = false;
                    t.devices.retain(|b| b.peer != peer);
                }
            }
            prefs
                .targets
                .retain(|t| !t.sharing.is_clipboard() || !t.devices.is_empty());
            prefs.routes.remove(peer);
            Ok(())
        })?;
        {
            let mut data = self.inner();
            for id in &ids {
                Self::stop_locked(&mut data, id, Some(peer));
            }
        }
        let prefs = self.settings();
        for id in &ids {
            self.index.retire(id, prefs.target(id).ok())?;
        }
        self.publish();
        Ok(())
    }
}
