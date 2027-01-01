//! Bounded messages inside the authenticated channel. A resume is valid
//! only for an exact pair of reciprocal targets and the current grant.
use super::*;
use n2k_secure::{Incoming, PendingSession, Session};
use serde::de::DeserializeOwned;

#[path = "usb_watch.rs"]
mod usb_watch;
#[cfg(any(target_os = "android", test))]
pub(super) use usb_watch::UsbWatch;

const CONTROL_MAX: usize = 8192;

#[derive(Serialize, Deserialize)]
pub(super) enum Hello {
    Add {
        grant: String,
        source: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        registration: Option<(Proposal, u16)>,
    },
    Lane {
        ticket: String,
    },
    UsbWatch {
        grants: Vec<String>,
    },
    UsbDone,
    Resume {
        host: String,
        guest: String,
        grant: String,
        direction: Direction,
        #[serde(default)]
        features: Option<Features>,
        #[serde(default)]
        registrations: bool,
    },
}

#[derive(Serialize, Deserialize)]
enum Reply {
    ReadyWithRegistration(Features, Proposal, u16),
    Ready,
    ReadyWith(Features),
    Busy,
    Unavailable,
}

pub(super) fn send<S: Write + ?Sized, T: Serialize>(stream: &mut S, value: &T) -> Result<()> {
    let mut bytes = zeroize::Zeroizing::new(Vec::with_capacity(CONTROL_MAX));
    serde_json::to_writer(&mut *bytes, value)?;
    ensure!(bytes.len() <= CONTROL_MAX, "登録情報が大きすぎる");
    stream.write_all(&(bytes.len() as u32).to_be_bytes())?;
    stream.write_all(&bytes)?;
    stream.flush()?;
    Ok(())
}

pub(super) fn read<S: Read + ?Sized, T: DeserializeOwned>(stream: &mut S) -> Result<T> {
    let mut header = [0; 4];
    stream.read_exact(&mut header)?;
    let size = u32::from_be_bytes(header) as usize;
    ensure!((1..=CONTROL_MAX).contains(&size), "接続情報の長さが不正");
    let mut data = zeroize::Zeroizing::new(vec![0; size]);
    stream.read_exact(&mut data)?;
    Ok(serde_json::from_slice(&data)?)
}

// The initiator may be either endpoint. Take the stronger request after
// claiming the scheduled task, so a pull during a transfer is never lost.
fn scan_request<S: Read + Write>(
    stream: &mut S,
    host: bool,
    local: ScanRequest,
    supported: bool,
) -> Result<ScanRequest> {
    if !supported {
        // A legacy peer cannot refresh its attributes on demand. Its delta
        // protocol will still honor a bilateral full scan.
        return Ok(if local == ScanRequest::Auto {
            local
        } else {
            ScanRequest::Full
        });
    }
    let remote = if host {
        send(stream, &local)?;
        read(stream)?
    } else {
        let remote = read(stream)?;
        send(stream, &local)?;
        remote
    };
    Ok(local.max(remote))
}

fn link(addr: Option<SocketAddrV4>) -> Link {
    if addr.is_some() { Link::Lan } else { Link::Usb }
}

#[cfg(test)]
#[test]
fn previous_delta_peers_never_receive_an_extra_scan_message() -> Result<()> {
    let features: Features =
        serde_json::from_str(r#"{"delta":true,"fast_sync":1,"gitignore":false,"instant":false}"#)?;
    assert!(features.delta && !features.manual_delta && !features.window_delta);
    for host in [true, false] {
        let mut stream = std::io::Cursor::new(Vec::new());
        for (request, expected) in [
            (ScanRequest::Auto, ScanRequest::Auto),
            (ScanRequest::Changes, ScanRequest::Full),
            (ScanRequest::Full, ScanRequest::Full),
        ] {
            assert_eq!(
                scan_request(&mut stream, host, request, features.manual_delta)?,
                expected
            );
        }
        assert!(stream.into_inner().is_empty());
    }
    Ok(())
}

// When a receiver later enables a retention window, its filesystem mtime
// is the delivery date, not the source date. Use only the approved, ordered
// path list, never accept additional names. Active windows already carry
// sender timestamps in their pre-transfer exchange.
fn receipt_times<S: Read + Write>(
    stream: &mut S,
    detail: &n2k_sync::DeltaReport,
    sender: bool,
) -> Result<HashMap<String, i64>> {
    let mut times = HashMap::new();
    if detail.checked.is_empty() {
        return Ok(times);
    }
    if sender {
        let files = detail
            .files
            .iter()
            .map(|file| (file.path.as_str(), file.modified))
            .collect::<HashMap<_, _>>();
        let mut out = std::io::BufWriter::new(stream);
        for path in &detail.checked {
            let time = files
                .get(path.as_str())
                .copied()
                .flatten()
                .and_then(n2k_sync::inventory::nanos)
                .unwrap_or(-1);
            out.write_all(&time.to_le_bytes())?;
        }
        out.flush()?;
    } else {
        let mut buf = vec![0; detail.checked.len() * 8];
        stream.read_exact(&mut buf)?;
        for (path, raw) in detail.checked.iter().zip(buf.chunks_exact(8)) {
            let time = i64::from_le_bytes(raw.try_into()?);
            if time >= 0 {
                times.insert(path.clone(), time);
            }
        }
    }
    Ok(times)
}

/// Resolve policy from the authenticated source on every run. A stale cached
/// destination preference must neither widen nor narrow a new registration.
fn transfer_policy(
    target: &Target,
    device: &Binding,
    remote: Option<Features>,
    exchange: &direct::Exchange,
) -> Result<(bool, Option<n2k_sync::Policy>)> {
    let Some(source) = device.source else {
        return Ok((
            target.gitignore || remote.is_some_and(|f| f.gitignore),
            None,
        ));
    };
    let peer = remote.context("相手の N2K を更新して同期する")?;
    let policy = peer.policy.context("相手の N2K を更新して同期する")?;
    let local = target.policy();
    ensure!(
        !exchange.check_policy
            || (target.gitignore == peer.gitignore && local.exclude_git == policy.exclude_git),
        "除外設定が一致しない。設定元と同期し、両方の PC の除外設定を確認する"
    );
    let source_is_host = exchange.source_is_host.unwrap_or(source == device.host);
    let (gitignore, effective, previous) = if source_is_host == device.host {
        (target.gitignore, local, policy)
    } else {
        (peer.gitignore, policy, local)
    };
    // Either endpoint might see a newer revision through the direct route
    // first. Reject the stale route before scanning even a single directory.
    effective.version.check_against(previous.version)?;
    Ok((
        gitignore,
        Some(n2k_sync::Policy {
            source_is_host,
            exclude_git: effective.exclude_git,
            prefer_source: device.prefer_source,
        }),
    ))
}

// Only one PC can be attached to the phone. Postpone other USB routes
// until the next interval (or a cable-change wake-up), including the route
// that prompted this handshake. Otherwise it loops every five seconds.
#[cfg(any(target_os = "android", test))]
pub(super) fn usb_route(data: &mut Inner, expected: &Key, peer: &str, now: Instant) -> Option<Key> {
    let retry = now + Duration::from_secs(data.prefs.interval);
    let mut candidates = Vec::new();
    for t in data.prefs.targets.iter().filter(|t| t.enabled) {
        for b in t
            .devices
            .iter()
            .filter(|b| b.enabled && !b.host && data.prefs.usb(b))
        {
            let key = (t.id.clone(), b.peer.clone());
            if b.peer != peer {
                if !data.prefs.route(b).lan() {
                    data.schedule.next.insert(key, retry);
                }
                continue;
            }
            let requested = data.schedule.requested.contains_key(&key);
            if !requested && (!data.prefs.resident || data.schedule.priority.deferred(b, now)) {
                continue;
            }
            let next = data.schedule.next.get(&key).copied();
            if &key == expected || next.is_none_or(|at| at <= now) {
                candidates.push((&key != expected, !requested, next, key));
            }
        }
    }
    candidates.into_iter().min().map(|(_, _, _, key)| key)
}

impl Engine {
    pub(super) fn incoming<S: Read + Write + Send + 'static>(
        &self,
        stream: S,
        addr: Option<SocketAddrV4>,
        control: &Control,
        selected_usb: Option<&Key>,
    ) -> Result<()> {
        let name = self.inner().prefs.name.clone();
        let transport = link(addr);
        let allowed = |id: &str| {
            let data = self.inner();
            data.awaiting(id, true, transport)
                .is_some_and(|b| data.prefs.permits(b, addr.map(|a| *a.ip())))
                || data
                    .prefs
                    .targets
                    .iter()
                    .filter(|t| t.enabled)
                    .filter_map(|t| t.binding(id))
                    .any(|b| {
                        b.host && b.available() && data.prefs.permits(b, addr.map(|a| *a.ip()))
                    })
        };
        let pending = n2k_secure::establish_with(
            stream,
            true,
            &self.platform.state,
            &name,
            |id| {
                control.routing()?;
                Ok(selected_usb.is_none_or(|key| key.1 == id) && allowed(id))
            },
            |p| {
                if p.id == self.id || control.check().is_err() {
                    return false;
                }
                if let Some(key) = selected_usb {
                    return transport == Link::Usb
                        && p.id == key.1
                        && self.authorized(key, true, transport).is_some();
                }
                let state = self.inner();
                let offer = state
                    .prefs
                    .permits_registration(&p.id, addr.map(|a| *a.ip()))
                    && state.pair.as_ref().is_some_and(|p| {
                        !p.busy
                            && p.expires > Instant::now()
                            && p.offer.as_ref().is_some_and(|t| {
                                (t.link == transport || t.both)
                                    && addr
                                        .is_none_or(|a| state.prefs.default_route.permits(*a.ip()))
                            })
                    });
                drop(state);
                offer || allowed(&p.id)
            },
        )?;
        control.check()?;
        let peer_id = pending.peer().id.clone();
        let pin = allowed(&peer_id).then_some(peer_id.as_str());
        let (mut session, mut hello) = match pending.receive(pin)? {
            Incoming::LegacyPair { handle } => {
                let mut data = self.inner();
                if data.pair.as_ref().is_some_and(|p| {
                    !p.busy
                        && p.expires > Instant::now()
                        && p.offer
                            .as_ref()
                            .is_some_and(|o| (o.link == transport || o.both) && o.handle == handle)
                }) && let PairView::Show { legacy, .. } = &mut data.status.pair
                    && !*legacy
                {
                    *legacy = true;
                    self.publish();
                }
                bail!("新しく機器を登録するには、両方の端末で N2K の更新が必要。");
            }
            Incoming::Pair {
                enrollment,
                handle,
                can_offer,
            } => {
                ensure!(selected_usb.is_none(), "登録済みの USB 端末を選択する");
                ensure!(
                    self.inner()
                        .prefs
                        .permits_registration(&peer_id, addr.map(|a| *a.ip())),
                    "この経路での登録は許可されていない"
                );
                return self.host_pair(enrollment, &handle, can_offer, addr, control);
            }
            Incoming::Registered(session, bytes) => {
                (session, serde_json::from_slice::<Hello>(&bytes)?)
            }
        };
        if let Hello::UsbWatch { grants } = hello {
            ensure!(
                transport == Link::Usb,
                "USB 以外の接続では変更を照会できない"
            );
            let Some(resume) =
                self.answer_usb_watch(&mut session, grants, selected_usb, control)?
            else {
                session.finish()?;
                ensure!(
                    selected_usb.is_none(),
                    "選択した USB の同期対象が見つからない"
                );
                return Ok(());
            };
            hello = resume;
        }
        let (id, remote, grant, direction, remote_features, registrations) = match hello {
            Hello::Add {
                grant,
                source,
                registration,
            } => {
                ensure!(selected_usb.is_none(), "現在は USB 同期を実行中");
                return self.host_known(&mut session, addr, control, &grant, source, registration);
            }
            Hello::Lane { ticket } => {
                return self.accept_lane(
                    session,
                    addr.context("USB では追加接続できない")?,
                    control,
                    &ticket,
                );
            }
            Hello::UsbWatch { .. } | Hello::UsbDone => bail!("USB 変更照会の順序が不正"),
            Hello::Resume {
                host,
                guest,
                grant,
                direction,
                features,
                registrations,
            } => (host, guest, grant, direction, features, registrations),
        };
        let key = (id, session.peer().id.clone());
        let Some((target, device)) = self
            .authorized(&key, true, transport)
            .filter(|_| selected_usb.is_none_or(|selected| selected == &key))
            .filter(|(_, b)| self.inner().prefs.permits(b, addr.map(|a| *a.ip())))
            .filter(|(_, b)| b.via.is_none() || addr.is_some_and(|a| lan::on_link(*a.ip())))
            .filter(|(_, b)| b.remote == remote && b.grant == grant && b.direction == direction)
        else {
            send(&mut session, &Reply::Unavailable)?;
            bail!("この機器と同期対象の組み合わせは許可されていない");
        };
        control.authorize()?;
        let Ok(_gate) = self.transfer.try_lock() else {
            send(&mut session, &Reply::Busy)?;
            bail!("ほかの対象を同期中");
        };
        let reply = if device.source.is_some() && remote_features.and_then(|f| f.policy).is_none() {
            self.incompatible(&key);
            send(&mut session, &Reply::Unavailable)?;
            bail!("相手の N2K が同期設定に未対応");
        } else if remote_features.is_some() {
            // A listening PC cannot dial its guest. Piggyback on the
            // authorized resume so existing transfers continue during review.
            // Older clients never receive an unknown reply.
            let data = self.inner();
            let features = target.resume_features(data.prefs.instant, &device);
            if registrations
                && selected_usb.is_none()
                && let Some((proposal, seconds)) = data.outgoing_registration(&key.1, &grant, addr)
            {
                Reply::ReadyWithRegistration(features, proposal, seconds)
            } else {
                Reply::ReadyWith(features)
            }
        } else if target.gitignore {
            self.incompatible(&key);
            send(&mut session, &Reply::Unavailable)?;
            bail!("相手が .gitignore の除外に未対応");
        } else {
            Reply::Ready
        };
        send(&mut session, &reply)?;
        self.run_sync(session, control, target, device, addr, remote_features)
    }

    fn incompatible(&self, key: &Key) {
        self.inner().status.errors.insert(
            key.clone(),
            "同期設定を適用できないため停止。相手の N2K も同じ版に更新する。".into(),
        );
        self.publish();
    }

    /// A TLS peer may have access to two different targets. Never accept a
    /// peer ID alone, a guessed path, or state that predates the current grant.
    fn authorized(&self, key: &Key, host: bool, link: Link) -> Option<(Target, Binding)> {
        let data = self.inner();
        if !data.prefs.resident && !data.schedule.requested.contains_key(key) {
            return None;
        }
        #[cfg(not(target_os = "android"))]
        if link == Link::Lan
            && data
                .usb_host
                .selected
                .as_ref()
                .is_some_and(|(selected, _)| selected == key)
        {
            return None;
        }
        let t = data.prefs.target(&key.0).ok()?;
        let b = t.binding(&key.1)?;
        (t.enabled
            && b.available()
            && b.host == host
            && match link {
                Link::Usb => data.prefs.usb(b),
                Link::Lan => data.prefs.route(b).lan(),
            })
        .then(|| (t.clone(), b.clone()))
    }

    fn registered_peer(&self, id: &str, host: bool, transport: Link) -> Option<String> {
        let data = self.inner();
        if data.awaiting(id, host, transport).is_some() {
            return Some(id.to_owned());
        }
        data.prefs
            .targets
            .iter()
            .filter(|t| t.enabled)
            .filter_map(|t| t.binding(id))
            .find(|b| {
                b.available()
                    && b.host == host
                    && match transport {
                        Link::Usb => data.prefs.usb(b),
                        Link::Lan => data.prefs.route(b).lan(),
                    }
            })
            .map(|b| b.peer.clone())
    }

    pub(super) fn connect_peer<S: Read + Write>(
        &self,
        stream: S,
        transport: Link,
        expected_id: &str,
        control: &Control,
    ) -> Result<PendingSession<S>> {
        let name = self.inner().prefs.name.clone();
        n2k_secure::establish_with(
            stream,
            false,
            &self.platform.state,
            &name,
            |id| {
                Ok((transport == Link::Usb || id == expected_id)
                    && self.registered_peer(id, false, transport).is_some())
            },
            |p| {
                if control.check().is_err() || p.id == self.id {
                    return false;
                }
                if transport == Link::Usb {
                    self.registered_peer(&p.id, false, transport).is_some()
                } else {
                    p.id == expected_id
                }
            },
        )
    }

    #[cfg(target_os = "android")]
    pub(super) fn outgoing_usb<S: Read + Write>(
        &self,
        stream: S,
        expected: &Key,
        control: &Control,
        can_fallback: bool,
    ) -> Result<()> {
        let session = self.connect_peer(stream, Link::Usb, &expected.1, control)?;
        if can_fallback && session.peer().id != expected.1 {
            bail!("USB の接続先が異なる");
        }
        self.note_usb_peer(&session.peer().id);
        let Some(key) = usb_route(
            &mut self.inner(),
            expected,
            &session.peer().id,
            Instant::now(),
        ) else {
            return Ok(());
        };
        let session = session.authenticate(&key.1)?;
        if let Err(e) = self.resume(session, None, &key, control) {
            self.connection_error(key, e);
        }
        Ok(())
    }

    pub(super) fn resume<S: Read + Write>(
        &self,
        mut session: Session<S>,
        addr: Option<SocketAddrV4>,
        key: &Key,
        control: &Control,
    ) -> Result<()> {
        control.check()?;
        let transport = link(addr);
        ensure!(session.peer().id == key.1, "接続先の端末が異なる");
        let (target, binding) = self
            .authorized(key, false, transport)
            .context("同期設定が変更された")?;
        ensure!(
            binding.via.is_none() || addr.is_some_and(|a| lan::on_link(*a.ip())),
            "直接接続する PC は同じ LAN に接続する"
        );
        let _gate = self
            .transfer
            .try_lock()
            .map_err(|_| anyhow::anyhow!("ほかの対象を同期中"))?;
        let local = target.resume_features(self.inner().prefs.instant, &binding);
        send(
            &mut session,
            &Hello::Resume {
                host: binding.remote.clone(),
                guest: target.id.clone(),
                grant: binding.grant.clone(),
                direction: binding.direction,
                features: Some(local),
                registrations: true,
            },
        )?;
        let reply = read::<_, Reply>(&mut session)?;
        if matches!(reply, Reply::Ready | Reply::ReadyWith(_)) {
            self.clear_host_notice(&key.1, std::slice::from_ref(&binding.grant));
        }
        match reply {
            Reply::ReadyWithRegistration(remote, proposal, seconds) => {
                control.check()?;
                self.registration_notice(&key.1, false, &binding.grant, addr, (proposal, seconds));
                self.run_sync(session, control, target, binding, addr, Some(remote))
            }
            Reply::Ready if local.gitignore || binding.source.is_some() => {
                self.incompatible(key);
                bail!("相手の N2K を更新してから同期する")
            }
            Reply::Ready => self.run_sync(session, control, target, binding, addr, None),
            Reply::ReadyWith(remote) => {
                self.run_sync(session, control, target, binding, addr, Some(remote))
            }
            Reply::Busy => bail!("相手の PC が同期中。接続待ち"),
            Reply::Unavailable => bail!("相手側の同期が停止中、または機器の登録が解除された"),
        }
    }

    fn run_sync<S: Read + Write>(
        &self,
        mut session: Session<S>,
        control: &Control,
        target: Target,
        device: Binding,
        addr: Option<SocketAddrV4>,
        remote_features: Option<Features>,
    ) -> Result<()> {
        let key = (target.id.clone(), device.peer.clone());
        let mut profile = target.profile.clone();
        profile.direction = device.direction;
        profile.link = link(addr);
        profile.port = device.port;
        profile.address = addr.map(|a| a.ip().to_string()).unwrap_or_default();
        control.check()?;
        control.timeout(1800)?;
        if profile.link == Link::Usb {
            session.enable_usb_batching();
        }
        let started = Instant::now();
        let request;
        let recent = {
            let mut data = self.inner();
            control.check()?;
            #[cfg(not(target_os = "android"))]
            if profile.link == Link::Usb {
                data.usb_host.deadline = None;
            }
            let current = data.prefs.target(&key.0)?;
            ensure!(
                (data.prefs.resident || data.schedule.requested.contains_key(&key))
                    && data
                        .pair
                        .as_ref()
                        .is_none_or(|p| p.staging.as_deref() != Some(key.0.as_str()))
                    && current.enabled
                    && data.prefs.permits(&device, addr.map(|a| *a.ip()))
                    && current.sharing == target.sharing
                    && current.scope == target.scope
                    && current.profile.selected == target.profile.selected
                    && current.gitignore == target.gitignore
                    && current.policy() == target.policy()
                    && current.binding(&key.1) == Some(&device),
                "同期設定が変わった"
            );
            Features::check_support(remote_features, target.sharing, link(addr))?;
            ensure!(
                target
                    .sharing
                    .compatible(remote_features.map(|f| f.sharing).unwrap_or_default())
                    && (target.sharing.normal() || remote_features.is_some_and(|f| f.extensions)),
                "相手の共有設定が異なる。両端の N2K を更新する"
            );
            // Any change detected after this point must survive completion.
            data.schedule.backup_proofs.remove(&key);
            data.schedule.dirty.remove(&key);
            request = data.schedule.take_manual(&key);
            data.task = Some((key.clone(), control.clone()));
            let mut active = Active::new(key.0.clone(), &session.peer().name);
            active.initiated = request != ScanRequest::Auto;
            active.peer = key.1.clone();
            active.link = link(addr);
            data.seen(&key, active.link);
            if target.sharing.is_clipboard() {
                data.clips.connected(key.clone());
            }
            data.status.active = Some(active);
            self.publish();
            data.schedule.priority.recent(&target, &device, started)
        };
        let mut refresh_rules = false;
        let mut exchange = direct::Exchange::default();
        let mut cleanup = (0, 0);
        let mut effective = device.clone();
        let result = (|| -> Result<Totals> {
            if target.sharing.is_backup() {
                let (totals, root) =
                    self.backup(&mut session, &target, &device, control, request)?;
                exchange.peer_root = Some(root);
                return Ok(totals);
            }
            target.validate(&self.live_platform()?)?;
            if let Sharing::Clipboard(local) = target.sharing {
                let Some(Sharing::Clipboard(remote)) = remote_features.map(|f| f.sharing) else {
                    bail!("相手の設定を確認する")
                };
                return self.clipboard(&mut session, &key, device.host, control, local, remote);
            }
            let peer_rules = remote_features.and_then(|f| f.one_way);
            let shared = remote_features.is_some_and(|f| f.shared_range.is_some());
            if shared || device.rules.active() || peer_rules.is_some_and(|r| r.active()) {
                ensure!(
                    peer_rules.is_some()
                        && remote_features.is_some_and(|f| f.delta && f.policy.is_some()),
                    "片方向の同期設定に対応する版に両端の N2K を更新する"
                );
                ensure!(
                    device.via.is_none()
                        && device.direction != Direction::Both
                        && target.directory(),
                    "同期範囲を指定できない登録"
                );
            }
            if target.directory() && device.direction != Direction::Both && device.via.is_none() {
                effective.reconcile_range(remote_features)?;
            }
            let rules = effective.rules;
            exchange = direct::Exchange::negotiate(
                &mut session,
                self,
                &target,
                &device,
                remote_features,
                recent,
            )?;
            let (gitignore, policy) =
                transfer_policy(&target, &device, remote_features, &exchange)?;
            if policy.map_or(gitignore, |p| p.exclude_git) && profile.tree_uri.is_some() {
                ensure!(
                    !target
                        .location()?
                        .components()
                        .any(|part| part.as_os_str().eq_ignore_ascii_case(".git")),
                    "除外設定が有効なため .git 内は同期できない"
                );
            }
            let options = n2k_sync::Options {
                root: profile
                    .tree_uri
                    .as_deref()
                    .map(Into::into)
                    .unwrap_or_else(|| profile.root.clone()),
                state_dir: self.platform.state.clone(),
                peer_id: format!("{}:{}", device.peer, device.grant),
                is_host: device.host,
                mode: device.direction.mode(),
                one_way: rules.policy(),
                relay: direct::baseline(&target, &device),
                gitignore,
                policy,
            };
            let report = |progress: n2k_sync::Progress| {
                if let Some(active) = &mut self.inner().status.active {
                    active.update(progress, &device.name, Instant::now());
                    self.changes.send_replace(());
                }
            };
            control.check()?;
            let selected = profile.selected.as_deref();
            // Only the capabilities confirmed inside THIS authenticated
            // session select the wire format. Cached hints can be out of date.
            let summary = if let Some(features) = remote_features.filter(|f| f.delta) {
                let scan = scan_request(&mut session, device.host, request, features.manual_delta)?;
                let refresh = scan == ScanRequest::Changes;
                let windowed = features.window_delta && options.one_way.is_some();
                // A peer may veto a subtree that a local-only inventory cannot
                // read. In that case let the normal bilateral filter decide.
                let cold = self.prepare_index(&target, Some(control), refresh).is_err()
                    || (refresh && self.flush_watches(control).is_err());
                control.check()?;
                let ticket = self.index.begin(
                    &target,
                    &effective,
                    gitignore,
                    policy,
                    scan == ScanRequest::Full || cold,
                    windowed,
                )?;
                let tree = index::tree(&profile)?;
                let (summary, detail) = if features.fast_sync == 1 || windowed {
                    #[cfg(target_os = "android")]
                    if features.fast_sync == 1 && profile.link == Link::Usb {
                        control.usb_read_ahead.store(true, Ordering::Release);
                    }
                    let mut setup = lanes::Setup {
                        engine: self,
                        control,
                        device: &device,
                        addr,
                    };
                    if windowed {
                        n2k_sync::sync_windowed(
                            &mut session,
                            &options,
                            tree,
                            selected,
                            &ticket.delta,
                            report,
                            &control.stop,
                            (features.fast_sync == 1)
                                .then_some(&mut setup as &mut dyn n2k_sync::LaneSetup),
                            ticket.reselect,
                            &|| self.index.window_baseline(&target, &effective),
                        )?
                    } else {
                        n2k_sync::sync_fast(
                            &mut session,
                            &options,
                            tree,
                            selected,
                            &ticket.delta,
                            report,
                            &control.stop,
                            &mut setup,
                        )?
                    }
                } else {
                    n2k_sync::sync_delta(
                        &mut session,
                        &options,
                        tree,
                        selected,
                        &ticket.delta,
                        report,
                        &control.stop,
                    )?
                };
                let source_times = if target.directory()
                    && device.direction != Direction::Both
                    && !rules.active()
                    && peer_rules.is_some()
                {
                    receipt_times(&mut session, &detail, device.sends())?
                } else {
                    HashMap::new()
                };
                session.finish().context("相手の転送完了を確認できない")?;
                refresh_rules = gitignore && summary.received_rules;
                control.check()?;
                if target.directory() {
                    self.index.reconcile_copies(index::Reconcile {
                        target: &target,
                        device: &effective,
                        options: &options,
                        report: &detail,
                        peer_root: summary.peer_root,
                        started,
                        source_times,
                        control,
                        counts: &mut cleanup,
                    })?;
                }
                if self.index.finish(
                    ticket,
                    &target,
                    &detail,
                    refresh_rules,
                    windowed.then_some(&summary.peer_root),
                )? {
                    self.wake_others(&target, Some(&device.peer));
                }
                summary
            } else {
                let summary = match index::tree(&profile)? {
                    Some(tree) => n2k_sync::sync_documents_selected(
                        &mut session,
                        &options,
                        tree,
                        selected,
                        report,
                        &control.stop,
                    )?,
                    None => n2k_sync::sync_selected(
                        &mut session,
                        &options,
                        selected,
                        report,
                        &control.stop,
                    )?,
                };
                session.finish().context("相手の転送完了を確認できない")?;
                refresh_rules = gitignore && summary.received_rules;
                self.index.legacy(
                    &target,
                    &device,
                    summary.received_files > 0 || summary.created_dirs > 0,
                )?;
                summary
            };
            exchange.peer_root = Some(summary.peer_root);
            Ok(summary.into())
        })();
        let error = if control.check().is_err() {
            Some("同期を中止した".to_owned())
        } else if target.sharing.is_clipboard() {
            result
                .as_ref()
                .err()
                .map(|_| "クリップボード転送を完了できなかった".into())
        } else {
            result.as_ref().err().map(|e| format!("{e:#}"))
        };
        let mut totals = result.as_ref().ok().cloned().unwrap_or_default();
        totals.deleted += cleanup.0;
        totals.protected += cleanup.1;
        let entry = Entry {
            target_id: Some(key.0.clone()),
            backup: target.sharing.is_backup(),
            at: Entry::time(),
            profile,
            peer: session.peer().name.clone(),
            duration_ms: started.elapsed().as_millis() as u64,
            totals,
            error,
        };
        self.complete(
            key,
            &effective,
            entry,
            remote_features,
            refresh_rules,
            exchange,
        );
        if target.sharing.is_clipboard() {
            return Ok(());
        }
        result.map(|_| ())
    }

    fn complete(
        &self,
        key: Key,
        device: &Binding,
        entry: Entry,
        remote_features: Option<Features>,
        refresh_rules: bool,
        exchange: direct::Exchange,
    ) {
        let now = Instant::now();
        let mut data = self.inner();
        data.status.active = None;
        data.status.approval = None;
        data.status.waiting.remove(&key);
        // Each control belongs to one attempt. A late completion must not
        // consume requests queued after an explicit pause/resume.
        let cancelled = data
            .task
            .take()
            .is_some_and(|(_, ctl)| ctl.check().is_err());
        self.publish();
        if cancelled {
            if entry.totals.deleted > 0 {
                let mut prefs = data.prefs.clone();
                prefs.record(entry);
                match prefs.save(&self.platform.state) {
                    Ok(()) => data.prefs = prefs,
                    Err(e) => data.status.issue = format!("削除結果を保存できない。{e:#}"),
                }
            }
            return;
        }
        let manual = data.schedule.finish_manual(&key);
        let interval = Duration::from_secs(data.prefs.interval);
        data.schedule
            .priority
            .record(device, entry.error.is_none(), now, interval);
        let mut prefs = data.prefs.clone();
        let resident = prefs.resident;
        let immediate = prefs.instant || remote_features.is_some_and(|f| f.instant);
        let Ok(t) = prefs.target_mut(&key.0) else {
            return;
        };
        let Some(b) = t
            .devices
            .iter_mut()
            .find(|b| b.peer == key.1 && b.grant == device.grant)
        else {
            return;
        };
        let previous = b.last.clone();
        let changed = (entry.error.is_none() && entry.totals.excluded != b.excluded)
            || entry.totals.sent > 0
            || entry.totals.received > 0
            || entry.totals.deleted > 0
            || entry.totals.protected > 0
            || entry.totals.folders > 0
            || entry.totals.conflicts > 0;
        let muted = entry
            .error
            .as_ref()
            .is_some_and(|e| data.status.errors.get(&key) == Some(e));
        if let Some(error) = &entry.error {
            data.status.errors.insert(key.clone(), error.clone());
            if t.sharing.is_clipboard() {
                data.clips.discard(&key.0, Some(&key.1));
            }
        } else {
            data.status.errors.remove(&key);
            data.schedule.failures.remove(&key);
            b.last = Some(entry.at.clone());
            b.peer_root = exchange.peer_root;
            if let Some(via) = &mut b.via {
                via.last_source = exchange.source_is_host.map(|host| host == device.host);
            }
            b.excluded = entry.totals.excluded;
            b.name = entry.peer.clone();
            if entry.profile.link == Link::Lan {
                b.address = entry.profile.address.clone();
            }
            data.seen(&key, entry.profile.link);
            if t.sharing.is_clipboard() {
                data.clips.connected(key.clone());
            }
            if b.remote_features != remote_features || b.address != device.address {
                self.invalidate_watches();
            }
            b.remote_features = remote_features;
            if b.direction != Direction::Both && b.via.is_none() {
                b.rules = device.rules;
                b.keep_expired = device.keep_expired;
                b.range_revision = device.range_revision;
                if b.mobile {
                    t.restrict_routes(&device.peer, device.rules.active());
                }
            }
            let local_source = exchange
                .source_is_host
                .map(|host| host == device.host)
                .or(device.source);
            let mut policy_changed = false;
            // Before v0.4 a phone could have more than one manual upstream.
            // Use the first one as its displayed/forwarded policy. Each other
            // legacy link still uses its own sender's rules on the wire.
            if t.sharing.normal()
                && local_source == Some(false)
                && !exchange.check_policy
                && (device.via.is_some() || t.upstream().is_none_or(|b| b.peer == device.peer))
                && let Some(peer) = remote_features
                && let Some(policy) = peer.policy
                && (t.gitignore != peer.gitignore || t.policy() != policy)
            {
                t.set_policy(peer.gitignore, policy);
                policy_changed = true;
                self.invalidate_watches();
            }
            // A rule removed on the sender can still veto a file on the
            // receiver in this pass. Reconcile once with the new rule even
            // if an OS watcher is still starting or that side is receive-only.
            if resident && immediate && refresh_rules {
                data.schedule.dirty.insert(key.clone());
            }
            // A new or newly upgraded PC needs to be introduced to the
            // existing PCs even if the very first sync transferred no files.
            let introduce = exchange.introducing
                && (previous.is_none() || device.remote_features.and_then(|f| f.policy).is_none());
            if resident && t.sharing.normal() {
                data.schedule.wake_others(
                    t,
                    device,
                    &entry.totals,
                    &exchange,
                    introduce || policy_changed,
                    now,
                );
            }
            for changed in exchange.apply(&mut prefs, &key, device) {
                data.schedule.next.remove(&changed);
                data.schedule.failures.remove(&changed);
                data.schedule.dirty.remove(&changed);
                data.schedule.requested.remove(&changed);
                data.schedule.manual.remove(&changed);
                data.status.waiting.remove(&changed);
                data.status.errors.remove(&changed);
                self.invalidate_watches();
            }
        }
        if data.schedule.manual.contains_key(&key)
            || (data.schedule.dirty.contains(&key) && resident)
        {
            data.schedule.next.insert(key, now);
        } else {
            // Renew an outstanding notice even when UDP is unavailable.
            let interval = if data.status.registrations.iter().any(|r| r.key == key) {
                interval.min(SECOND * 10)
            } else {
                interval
            };
            data.schedule.next.insert(key, now + interval);
        }
        let report_failure = entry.error.is_some() && !muted;
        if manual
            || changed
            || (previous.is_none() && entry.error.is_none())
            || (entry.error.is_some() && !muted)
        {
            prefs.record(entry);
        }
        if prefs != data.prefs {
            match prefs.save(&self.platform.state) {
                Ok(()) => data.prefs = prefs,
                Err(e) => data.status.issue = format!("同期の記録を保存できない。{e:#}"),
            }
        }
        drop(data);
        if report_failure {
            self.notify_os(
                NoticeKind::Error,
                "同期できなかった項目がある。履歴で詳細を確認",
            );
        }
    }
}
