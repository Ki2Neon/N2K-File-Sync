//! The phone is the only side that can initiate a TLS handshake on AOA.
//! Keep that handshake for a short series of inexpensive change queries.
//! A hint can select a normal Resume, never grant access to any file.
use super::*;

// One frame is at most 128 * (32 + 3) bytes of grant IDs plus the envelope.
// Cap both work per frame and time holding an idle phone in a multi-USB setup.
const BATCH: usize = 128;
const ROUNDS: usize = 10;
const WINDOW: Duration = Duration::from_secs(5);

#[derive(Serialize, Deserialize)]
struct Notice {
    grants: Vec<String>,
    requested: usize,
    busy: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    // Indices into the query avoid echoing two 128-grant lists in 8 KiB.
    active: Option<Vec<u8>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    registration: Option<(u8, Proposal, u16)>,
}

fn notices(data: &Inner, peer: &str, grants: &[String], selected: Option<&Key>) -> Notice {
    if data.task.is_some() || data.pair.is_some() {
        return Notice {
            grants: Vec::new(),
            requested: 0,
            busy: true,
            active: Some(Vec::new()),
            registration: if selected.is_none() && data.pair.is_some() {
                grants.iter().enumerate().find_map(|(i, g)| {
                    data.outgoing_registration(peer, g, None)
                        .map(|(request, seconds)| (i as u8, request, seconds))
                })
            } else {
                None
            },
        };
    }
    let mut active = Vec::new();
    let mut requested = Vec::new();
    let mut changed = Vec::new();
    for t in data.prefs.targets.iter().filter(|t| t.enabled) {
        let Some(b) = t
            .binding(peer)
            .filter(|b| b.available() && b.host && data.prefs.usb(b) && grants.contains(&b.grant))
        else {
            continue;
        };
        let key = (t.id.clone(), peer.to_owned());
        if selected.is_some_and(|only| *only != key) {
            continue;
        }
        if data.prefs.resident
            && let Some(i) = grants.iter().position(|g| g == &b.grant)
        {
            active.push(i as u8);
        }
        if data.schedule.requested.contains_key(&key) {
            requested.push(b.grant.clone());
        } else if data.prefs.resident && data.schedule.dirty.contains(&key) {
            changed.push(b.grant.clone());
        }
    }
    let manual = requested.len();
    requested.extend(changed);
    Notice {
        grants: requested,
        requested: manual,
        busy: false,
        active: Some(active),
        registration: None,
    }
}

impl Engine {
    pub(super) fn answer_usb_watch<S: Read + Write>(
        &self,
        session: &mut Session<S>,
        mut grants: Vec<String>,
        selected: Option<&Key>,
        control: &Control,
    ) -> Result<Option<Hello>> {
        let start = Instant::now();
        // The first request may arrive near the end of an idle USB wait.
        // Still bound the extension, even for an unresponsive peer.
        #[cfg(not(target_os = "android"))]
        if selected.is_none() {
            let mut data = self.inner();
            if data.pair.is_none() && data.usb.as_ref().is_some_and(|c| c.same(control)) {
                data.usb_host.deadline = Some(start + WINDOW + SECOND * 3);
            }
        }
        for _ in 0..ROUNDS {
            control.check()?;
            ensure!(
                start.elapsed() <= WINDOW + SECOND * 2,
                "USB 変更照会がタイムアウトした"
            );
            ensure!(
                (1..=BATCH).contains(&grants.len())
                    && grants
                        .iter()
                        .all(|g| { g.len() == 32 && g.bytes().all(|b| b.is_ascii_hexdigit()) }),
                "USB 変更照会の登録情報が不正"
            );
            let notice = notices(&self.inner(), &session.peer().id, &grants, selected);
            self.usb_response(&session.peer().id, &grants, notice.active.as_deref());
            send(session, &notice)?;
            match read(session)? {
                Hello::UsbWatch { grants: next } => grants = next,
                Hello::UsbDone => return Ok(None),
                resume @ Hello::Resume { .. } => return Ok(Some(resume)),
                Hello::Lane { .. } | Hello::Add { .. } => bail!("USB では追加接続できない"),
            }
        }
        bail!("USB 変更照会の回数が上限を超えた")
    }
}

#[cfg(any(target_os = "android", test))]
mod phone {
    use super::*;

    // A PC can turn on immediate sync while the last negotiated setting was
    // off. One short control exchange also catches explicit "sync now" calls.
    const SLOW: Duration = Duration::from_secs(6);

    #[derive(Default)]
    pub(in crate::service) struct UsbWatch {
        pub(in crate::service) peer: Option<String>,
        pub(super) active: Option<(Control, Instant)>,
        retry: Duration,
        cursor: usize,
    }

    fn enabled(b: &Binding) -> bool {
        b.enabled && !b.host && b.remote_features.is_some()
    }

    fn immediate(b: &Binding, instant: bool) -> bool {
        instant || b.remote_features.is_some_and(|f| f.instant)
    }

    // Normal scheduled or manual transfers always have priority over opening
    // a new change channel. Never attempt to speak UsbWatch to a 0.2 peer.
    pub(super) fn available(data: &Inner, now: Instant) -> bool {
        if let Some((ctl, deadline)) = &data.schedule.usb_watch.active {
            // Cancel a stalled idle handshake, never an active transfer.
            if now >= *deadline && !data.task.as_ref().is_some_and(|(_, c)| c.same(ctl)) {
                ctl.cancel();
            }
            return false;
        }
        if !data.prefs.resident || data.task.is_some() || data.pair.is_some() || data.usb.is_some()
        {
            return false;
        }
        let watch = &data.schedule.usb_watch;
        if data
            .last_usb_check
            .is_some_and(|t| now.saturating_duration_since(t) < watch.retry.max(SECOND))
        {
            return false;
        }
        let mut found = false;
        for t in data.prefs.targets.iter().filter(|t| t.enabled) {
            for b in t
                .devices
                .iter()
                .filter(|b| b.enabled && !b.host && data.prefs.usb(b))
            {
                let key = (t.id.clone(), b.peer.clone());
                if data.schedule.next.get(&key).is_none_or(|at| *at <= now) {
                    return false;
                }
                let matches = data.last_usb_check.is_none()
                    || watch.peer.as_ref().is_none_or(|id| *id == b.peer);
                let due = immediate(b, data.prefs.instant)
                    || data
                        .last_usb_check
                        .is_none_or(|t| now.saturating_duration_since(t) >= SLOW);
                found |= matches && enabled(b) && due;
            }
        }
        found
    }

    pub(super) fn batch(data: &mut Inner, peer: &str) -> (Vec<String>, bool) {
        if !data.prefs.resident || data.task.is_some() || data.pair.is_some() {
            return (Vec::new(), false);
        }
        let all = data
            .prefs
            .targets
            .iter()
            .filter(|t| t.enabled)
            .filter_map(|t| t.binding(peer))
            .filter(|b| enabled(b) && data.prefs.usb(b))
            .collect::<Vec<_>>();
        if all.is_empty() {
            return (Vec::new(), false);
        }
        let pos = &mut data.schedule.usb_watch.cursor;
        *pos %= all.len();
        let grants = all
            .iter()
            .cycle()
            .skip(*pos)
            .take(all.len().min(BATCH))
            .map(|b| b.grant.clone())
            .collect();
        *pos = (*pos + BATCH.min(all.len())) % all.len();
        (grants, all.iter().any(|b| immediate(b, data.prefs.instant)))
    }

    pub(super) fn choose(
        data: &mut Inner,
        peer: &str,
        sent: &[String],
        notice: &Notice,
        now: Instant,
    ) -> Option<Key> {
        if !data.prefs.resident || data.task.is_some() || data.pair.is_some() || notice.busy {
            return None;
        }
        let mut candidates = Vec::new();
        for t in data.prefs.targets.iter().filter(|t| t.enabled) {
            let Some(b) = t
                .binding(peer)
                .filter(|b| b.enabled && !b.host && data.prefs.usb(b))
            else {
                continue;
            };
            let key = (t.id.clone(), peer.to_owned());
            let next = data.schedule.next.get(&key).copied();
            let due = next.is_none_or(|at| at <= now);
            let hint = notice
                .grants
                .iter()
                .position(|g| g == &b.grant)
                .filter(|_| sent.contains(&b.grant));
            if !data.schedule.requested.contains_key(&key)
                && hint.is_none_or(|index| index >= notice.requested)
                && data.schedule.priority.deferred(b, now)
            {
                continue;
            }
            if due || (hint.is_some() && !data.schedule.failures.contains_key(&key)) {
                // An explicit PC selection must win. Otherwise prefer the
                // oldest deadline: one constantly changing directory should
                // never starve another one that is later in the PC's list.
                candidates.push((
                    hint.is_none_or(|index| index >= notice.requested),
                    !data.schedule.requested.contains_key(&key),
                    next,
                    hint.unwrap_or(usize::MAX),
                    key,
                ));
            }
        }
        let (_, _, _, _, key) = candidates.into_iter().min()?;
        data.schedule.next.insert(key.clone(), now + SECOND * 5);
        Some(key)
    }

    impl Engine {
        pub(in crate::service::protocol) fn note_usb_peer(&self, peer: &str) {
            let mut data = self.inner();
            data.schedule.usb_watch.peer = Some(peer.to_owned());
            if data.schedule.usb_watch.active.is_none() {
                data.schedule.usb_watch.retry = Duration::ZERO;
            }
            data.last_usb_check = Some(Instant::now());
        }

        pub(super) fn watch_phone<S: Read + Write>(
            &self,
            stream: S,
            control: &Control,
        ) -> Result<()> {
            let pending = self.connect_peer(stream, Link::Usb, "", control)?;
            let peer = self
                .registered_peer(&pending.peer().id, false, Link::Usb)
                .context("USB 端末の登録が解除された")?;
            let mut session = pending.authenticate(&peer)?;
            self.note_usb_peer(&peer);
            let started = Instant::now();
            for round in 0..ROUNDS {
                control.check()?;
                let (grants, immediate) = batch(&mut self.inner(), &peer);
                if grants.is_empty() {
                    // A different, possibly legacy PC is physically attached.
                    // No new frame may be sent without a negotiated capability.
                    if round == 0 {
                        return Ok(());
                    }
                    break;
                }
                send(
                    &mut session,
                    &Hello::UsbWatch {
                        grants: grants.clone(),
                    },
                )?;
                let notice: Notice = read(&mut session)?;
                self.usb_response(&peer, &grants, notice.active.as_deref());
                control.check()?;
                if let Some((index, request, seconds)) = &notice.registration {
                    if let Some(g) = grants.get(usize::from(*index)) {
                        self.registration_notice(
                            &peer,
                            false,
                            g,
                            None,
                            (request.clone(), *seconds),
                        );
                    }
                } else if !notice.busy {
                    self.clear_host_notice(&peer, &grants);
                }
                let key = choose(&mut self.inner(), &peer, &grants, &notice, Instant::now());
                if let Some(key) = key {
                    if let Err(e) = self.resume(session, None, &key, control) {
                        self.connection_error(key, e);
                    }
                    return Ok(());
                }
                if !immediate || round + 1 == ROUNDS || started.elapsed() >= WINDOW || notice.busy {
                    break;
                }
                thread::sleep(Duration::from_millis(500));
            }
            send(&mut session, &Hello::UsbDone)?;
            session.finish()?;
            Ok(())
        }

        #[cfg(target_os = "android")]
        pub(in crate::service) fn usb_check(self: &Arc<Self>) {
            {
                let mut data = self.inner();
                let now = Instant::now();
                if !available(&data, now) {
                    return;
                }
                data.last_usb_check = Some(now);
            }
            if !self.live_platform().is_ok_and(|p| p.usb) {
                let mut data = self.inner();
                data.schedule.usb_watch.peer = None;
                data.schedule.usb_watch.retry = SLOW;
                return;
            }
            let control = Control::default();
            {
                let mut data = self.inner();
                if data.pair.is_some()
                    || data.usb.is_some()
                    || !data.prefs.resident
                    || data.task.is_some()
                {
                    return;
                }
                data.usb = Some(control.clone());
                data.schedule.usb_watch.active =
                    Some((control.clone(), Instant::now() + WINDOW + SECOND * 7));
            }
            let engine = self.clone();
            thread::spawn(move || {
                let result = control
                    .open_usb()
                    .and_then(|s| engine.watch_phone(s, &control));
                let mut data = engine.inner();
                let watch = &mut data.schedule.usb_watch;
                watch.active = None;
                watch.retry = if result.is_err() && control.check().is_ok() {
                    (watch.retry * 2).clamp(SECOND * 2, SECOND * 30)
                } else {
                    Duration::ZERO
                };
                if data.usb.as_ref().is_some_and(|c| c.same(&control)) {
                    data.usb = None;
                }
                if result.is_err() {
                    data.last_usb_check = Some(Instant::now());
                }
                drop(data);
                if let Some(worker) = engine.workers[1].get() {
                    worker.unpark();
                }
            });
        }
    }
}

#[cfg(any(target_os = "android", test))]
pub(in crate::service) use phone::UsbWatch;

#[cfg(all(test, not(target_os = "android")))]
#[path = "usb_watch_tests.rs"]
mod tests;
