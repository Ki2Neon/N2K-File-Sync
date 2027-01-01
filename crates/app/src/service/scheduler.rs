//! A lightweight listener answers discovery even while a file is being sent.
//! Work is serialized at the file boundary, including PC-to-phone-to-PC hops.
use super::*;

#[derive(Debug)]
struct Disconnected(&'static str);
impl std::fmt::Display for Disconnected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for Disconnected {}

enum Action {
    Connect(Key, Binding, Control),
    Probe(Key, Binding),
}

impl Schedule {
    pub(super) fn queue_manual(
        &mut self,
        key: Key,
        host: bool,
        batch: bool,
        scan: ScanRequest,
        now: Instant,
    ) -> bool {
        let entry = self.manual.entry(key.clone());
        let entry = match entry {
            std::collections::hash_map::Entry::Vacant(entry) => entry,
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                let current = entry.get_mut();
                if current.phase != ManualPhase::Running {
                    current.scan = current.scan.max(scan);
                }
                return false;
            }
        };
        // Hosts start listening immediately. A guest can be queued behind a
        // long transfer, so start its two-minute window at the first dial.
        let phase = if host {
            ManualPhase::Waiting
        } else {
            ManualPhase::Queued
        };
        entry.insert(Manual {
            scan,
            phase,
            batch,
            connecting: None,
        });
        self.next.remove(&key);
        self.requested.insert(key, now + REQUEST_LIFETIME);
        true
    }

    fn begin_attempt(&mut self, key: &Key, now: Instant) -> bool {
        if let Some(request) = self.manual.get_mut(key)
            && request.phase == ManualPhase::Queued
        {
            request.phase = ManualPhase::Waiting;
            self.requested.insert(key.clone(), now + REQUEST_LIFETIME);
            return true;
        }
        false
    }

    pub(super) fn take_manual(&mut self, key: &Key) -> ScanRequest {
        let Some(request) = self.manual.get_mut(key) else {
            return ScanRequest::Auto;
        };
        request.connecting = None;
        request.phase = ManualPhase::Running;
        request.scan
    }

    pub(super) fn finish_manual(&mut self, key: &Key) -> bool {
        if self
            .manual
            .get(key)
            .is_some_and(|r| r.phase != ManualPhase::Running)
        {
            // A pull during an automatic transfer still needs its own scan.
            self.requested
                .insert(key.clone(), Instant::now() + REQUEST_LIFETIME);
            return false;
        }
        self.manual.remove(key);
        self.requested.remove(key).is_some()
    }

    fn expire_requests(
        &mut self,
        now: Instant,
        active: Option<&(Key, Control)>,
        status: &mut Status,
    ) -> bool {
        let before = self.requested.len();
        self.requested.retain(|key, deadline| {
            *deadline > now
                || active.is_some_and(|(running, _)| running == key)
                || self
                    .manual
                    .get(key)
                    .is_some_and(|r| r.phase == ManualPhase::Queued)
        });
        if self.requested.len() == before {
            return false;
        }
        self.manual.retain(|key, request| {
            if self.requested.contains_key(key) {
                return true;
            }
            request.cancel_connection(active);
            status.waiting.remove(key);
            status
                .errors
                .entry(key.clone())
                .or_insert_with(|| "接続待ちがタイムアウトした".into());
            false
        });
        true
    }

    /// Preserve the age of a queued request across successive edits.
    /// Missing deadlines are reserved for new and explicit requests.
    pub(super) fn wake(&mut self, key: &Key, now: Instant) {
        self.next
            .entry(key.clone())
            .and_modify(|t| *t = (*t).min(now))
            .or_insert(now);
    }
}

impl Schedule {
    fn usb_peer_matches(&self, _peer: &str) -> bool {
        #[cfg(target_os = "android")]
        {
            self.usb_watch.peer.as_deref().is_none_or(|p| p == _peer)
        }
        #[cfg(not(target_os = "android"))]
        {
            false
        }
    }
}

impl Engine {
    pub(super) fn start(self: &Arc<Self>) {
        self.start_monitor();
        let weak = Arc::downgrade(self);
        thread::spawn(move || {
            let mut listener = None;
            let mut subscriptions = lan::Subscriptions::default();
            let mut retry = Instant::now();
            while let Some(engine) = weak.upgrade() {
                if engine.stopping() {
                    break;
                }
                engine.workers[0].get_or_init(thread::current);
                engine.expire();
                engine.expire_presence();
                let sleep = engine.listen(&mut listener, &mut subscriptions, &mut retry);
                drop(engine);
                thread::park_timeout(sleep);
            }
        });
        let weak = Arc::downgrade(self);
        thread::spawn(move || {
            while let Some(engine) = weak.upgrade() {
                if engine.stopping() {
                    break;
                }
                engine.workers[1].get_or_init(thread::current);
                #[cfg(not(target_os = "ios"))]
                engine.usb_check();
                let nap = match engine.next_action() {
                    Some(Action::Connect(key, b, control)) => {
                        let result = engine.connect_guest(&key, &b, &control);
                        engine.inner().schedule.dialing = None;
                        if let Some(request) = engine.inner().schedule.manual.get_mut(&key) {
                            request.connecting = None;
                        }
                        if let Err(e) = result
                            && control.check().is_ok()
                        {
                            engine.connection_error(key, e);
                        }
                        Duration::from_millis(100)
                    }
                    Some(Action::Probe(key, b)) => {
                        engine.poll_request(&key, &b);
                        Duration::from_millis(100)
                    }
                    None => {
                        let data = engine.inner();
                        if data
                            .prefs
                            .targets
                            .iter()
                            .any(|t| t.enabled && t.devices.iter().any(|b| b.enabled))
                            || data.pair.is_some()
                        {
                            SECOND
                        } else {
                            SECOND * 60
                        }
                    }
                };
                drop(engine);
                thread::park_timeout(nap);
            }
        });
    }

    pub(super) fn stopping(&self) -> bool {
        #[cfg(test)]
        if self.stopped.load(Ordering::Acquire) {
            return true;
        }
        false
    }

    fn listen(
        self: &Arc<Self>,
        listener: &mut Option<lan::Listener>,
        subscriptions: &mut lan::Subscriptions,
        retry: &mut Instant,
    ) -> Duration {
        let mut data = self.inner();
        let now = Instant::now();
        let Inner {
            schedule,
            status,
            task,
            ..
        } = &mut *data;
        if schedule.expire_requests(now, task.as_ref(), status) {
            self.publish();
        }
        let offer = data
            .pair
            .as_ref()
            .and_then(|p| p.offer.as_ref())
            .filter(|t| t.link == Link::Lan || t.both);
        subscriptions.invite = offer.map(|_| data.prefs.default_route.clone());
        subscriptions.policies.clear();
        let mut wanted = false;
        let mut grants = HashMap::new();
        let mut listen = offer.is_some();
        for b in data
            .pair
            .as_ref()
            .and_then(|p| p.known.as_ref())
            .into_iter()
            .flat_map(|k| k.candidates())
            .filter(|b| b.host && data.prefs.route(b).lan())
        {
            listen = true;
            subscriptions
                .policies
                .insert(b.grant.clone(), data.prefs.route(b).clone());
            grants.insert(b.grant.clone(), false);
        }
        for t in data.prefs.targets.iter().filter(|t| t.enabled) {
            for b in t
                .devices
                .iter()
                .filter(|b| b.host && b.available() && data.prefs.route(b).lan())
            {
                let key = (t.id.clone(), b.peer.clone());
                let manual = data.schedule.requested.contains_key(&key);
                let changed = data.prefs.resident && data.schedule.dirty.contains(&key);
                if data.prefs.resident || manual {
                    listen = true;
                    subscriptions
                        .policies
                        .insert(b.grant.clone(), data.prefs.route(b).clone());
                    let notify =
                        (manual || changed) && data.task.as_ref().is_none_or(|(id, _)| *id != key);
                    if b.remote_features.is_some() {
                        grants.insert(b.grant.clone(), notify);
                    } else {
                        wanted |= notify;
                    }
                }
            }
        }
        let handle = offer
            .filter(|t| t.method == Method::Code)
            .map(|t| t.handle.clone());
        // Wake a single subscribed route. Only the authenticated resume
        // can deliver the request, never the datagram itself.
        let Inner { pair, prefs, .. } = &mut *data;
        if let Some(p) = pair.as_mut().filter(|p| !p.busy && p.expires > now)
            && let Some(known) = p.known.as_mut()
            && let Some(grant) = known.hint(prefs, subscriptions, now)
        {
            grants.insert(grant, true);
        }
        if !listen {
            *listener = None;
            subscriptions.suspend();
            if data.status.issue.starts_with("LAN 待受") {
                data.status.issue.clear();
                self.publish();
            }
            return if data.pair.is_some()
                || !data.status.registrations.is_empty()
                || !data.status.seen.is_empty()
                || !data.schedule.requested.is_empty()
            {
                SECOND
            } else {
                SECOND * 60
            };
        }
        drop(data);
        if listener.is_none() {
            if now < *retry {
                return Duration::from_millis(200);
            }
            match lan::Listener::bind(self.port) {
                Ok(socket) => {
                    *listener = Some(socket);
                    let mut data = self.inner();
                    if data.status.issue.starts_with("LAN 待受") {
                        data.status.issue.clear();
                        self.publish();
                    }
                }
                Err(e) => {
                    let mut data = self.inner();
                    data.status.issue =
                        format!("LAN 待受を開始できない。ポート {} を確認。{e:#}", self.port);
                    if data
                        .pair
                        .as_ref()
                        .is_some_and(|p| p.offer.as_ref().is_some_and(|o| o.link == Link::Lan))
                    {
                        data.pair = None;
                        data.status.pair = PairView::Failed(data.status.issue.clone());
                    }
                    self.publish();
                    *retry = now + SECOND * 3;
                    return Duration::from_millis(200);
                }
            }
        }
        match listener.as_ref().unwrap().poll_with_changes(
            &self.id,
            handle.as_deref(),
            wanted,
            &grants,
            subscriptions,
        ) {
            Ok(Some((stream, addr))) => {
                if let Some(permit) = self.connections.admit(*addr.ip(), Instant::now()) {
                    let engine = self.clone();
                    let _ = thread::Builder::new().spawn(move || {
                        let ctl = Control {
                            admission: Some(permit.clone()),
                            ..Control::default()
                        };
                        if let Ok(stream) = ctl.attach(stream) {
                            let stream = admission::Incoming::new(stream, permit);
                            let _ = engine.incoming(stream, Some(addr), &ctl, None);
                        }
                    });
                }
            }
            Err(_) => {
                *listener = None;
                *retry = now + SECOND;
            }
            _ => (),
        }
        self.confirmed(&mut subscriptions.confirmed);
        // During lane setup the next TLS connection is already on its way.
        if self.lanes.lock().unwrap().is_some() {
            Duration::from_millis(2)
        } else {
            Duration::from_millis(35)
        }
    }

    fn next_action(&self) -> Option<Action> {
        #[cfg(target_os = "ios")]
        if platform::suspended() {
            return None;
        }
        let mut data = self.inner();
        if data.task.is_some() || data.pair.is_some() {
            return None;
        }
        let now = Instant::now();
        let mut due = Vec::new();
        let mut probe = None;
        for target in data.prefs.targets.iter().filter(|t| t.enabled) {
            #[cfg(target_os = "ios")]
            if target.sharing.is_clipboard() && !platform::foreground() {
                continue;
            }
            for b in target.devices.iter().filter(|b| b.available() && !b.host) {
                // An Android change query can reuse its USB session for a
                // due transfer. Do not claim the same route or fd twice.
                if data.prefs.usb(b) && !data.prefs.route(b).lan() && data.usb.is_some() {
                    continue;
                }
                let key = (target.id.clone(), b.peer.clone());
                let requested = data.schedule.requested.contains_key(&key);
                if !requested && (!data.prefs.resident || data.schedule.priority.deferred(b, now)) {
                    continue;
                }
                let when = data.schedule.next.get(&key).copied();
                if when.is_none_or(|t| t <= now) {
                    due.push((!requested, when, key, b));
                } else if data.prefs.route(b).lan()
                    && b.remote_features.is_none()
                    && data
                        .schedule
                        .probe
                        .get(&(b.peer.clone(), b.port))
                        .is_none_or(|t| *t <= now)
                {
                    probe = Some((key, b.clone()));
                }
            }
        }
        if let Some((_, _, key, device)) = due
            .into_iter()
            .min_by_key(|(auto, time, _, _)| (*auto, *time))
        {
            let b = device.clone();
            if data.schedule.begin_attempt(&key, now) {
                self.publish();
            }
            let control = Control::default();
            if let Some(request) = data.schedule.manual.get_mut(&key) {
                request.connecting = Some(control.clone());
            }
            data.schedule.next.insert(key.clone(), now + SECOND * 5);
            data.schedule
                .probe
                .insert((b.peer.clone(), b.port), now + SECOND * 5);
            data.schedule.dialing = Some((key.clone(), control.clone()));
            return Some(Action::Connect(key, b, control));
        }
        if let Some((key, b)) = probe {
            data.schedule
                .probe
                .insert((b.peer.clone(), b.port), now + SECOND * 5);
            return Some(Action::Probe(key, b));
        }
        None
    }

    fn poll_request(&self, key: &Key, b: &Binding) {
        let Ok(addr) = lan::parse(&b.address, b.port) else {
            return;
        };
        let wifi = self.inner().prefs.wifi_only;
        if !self.inner().prefs.route(b).permits(*addr.ip()) {
            return;
        }
        if let Ok(true) = lan::probe(addr, wifi, &b.peer) {
            let mut data = self.inner();
            if !data.prefs.resident {
                return;
            }
            // A probe is an unauthenticated wake-up hint only. A fresh
            // mutually authenticated session must still prove the exact grant.
            let keys: Vec<Key> = data
                .prefs
                .targets
                .iter()
                .filter(|t| {
                    t.enabled
                        && t.binding(&key.1).is_some_and(|x| {
                            x.enabled && !x.host && data.prefs.route(x).permits(*addr.ip())
                        })
                })
                .map(|t| (t.id.clone(), key.1.clone()))
                .collect();
            for k in keys {
                data.schedule.next.remove(&k);
            }
        }
    }

    pub(super) fn dial(
        &self,
        addresses: &[SocketAddrV4],
        port: u16,
        id: &str,
        wifi: bool,
        control: &Control,
    ) -> Result<(n2k_secure::PendingSession<Socket>, SocketAddrV4)> {
        let prefs = self.settings();
        let mut legacy = prefs
            .targets
            .iter()
            .filter_map(|t| t.binding(id))
            .peekable();
        let policy = prefs.routes.get(id).unwrap_or_else(|| {
            if legacy.peek().is_none() {
                &prefs.default_route
            } else if legacy.any(|b| b.link == Link::Lan) {
                &RoutePolicy::Lan
            } else {
                &RoutePolicy::Usb
            }
        });
        ensure!(policy.lan(), "LAN 通信が無効");
        // A saved IP or a QR hint may now belong to another N2K device.
        // Do not send a pairing handle or a resume request to a candidate.
        let mut failure =
            Disconnected("接続待ち。PC の起動と同じ LAN に接続していることを確認").into();
        let mut attempt = |addr: SocketAddrV4| -> Result<_> {
            if !policy.permits(*addr.ip()) {
                return Ok(None);
            }
            control.check()?;
            let Ok(stream) = lan::connect(addr, wifi) else {
                return Ok(None);
            };
            let stream = control.attach(stream)?;
            let result = self.connect_peer(stream, Link::Lan, id, control);
            control.check()?;
            match result {
                Ok(session) => Ok(Some((session, addr))),
                Err(e) => {
                    failure = e;
                    Ok(None)
                }
            }
        };
        for &addr in addresses {
            if let Some(pair) = attempt(addr)? {
                return Ok(pair);
            }
        }
        control.check()?;
        for found in lan::discover(port, wifi, Some(id), policy)? {
            if let Some(pair) = attempt(found.addr)? {
                return Ok(pair);
            }
        }
        control.check()?;
        Err(failure)
    }

    #[cfg(all(test, not(target_os = "android")))]
    pub(super) fn sync_guest(&self, key: &Key, b: &Binding) -> Result<()> {
        self.connect_guest(key, b, &Control::default())
    }

    fn connect_guest(&self, key: &Key, b: &Binding, control: &Control) -> Result<()> {
        control.check()?;
        let platform = self.live_platform()?;
        let prefs = self.settings();
        let use_usb = prefs.usb(b)
            && (!prefs.route(b).lan()
                || (platform.usb && {
                    let d = self.inner();
                    d.usb.is_none() && d.schedule.usb_peer_matches(&b.peer)
                }));
        let lan = prefs.route(b).lan() && platform.lan;
        if use_usb {
            #[cfg(target_os = "android")]
            {
                ensure!(platform.usb, Disconnected("USB ケーブルの接続待ち"));
                {
                    let mut data = self.inner();
                    ensure!(data.pair.is_none() && data.usb.is_none(), "USB を使用中");
                    data.usb = Some(control.clone());
                }
                let result = control.open_usb().and_then(|mut stream| {
                    if lan {
                        stream.first_response_timeout(Duration::from_secs(6));
                    }
                    self.outgoing_usb(stream, key, control, lan)
                });
                self.inner().usb = None;
                // outgoing_usb takes ownership of errors after resume. Only
                // failures before the transfer can fall through to LAN.
                if result.is_ok() || !lan {
                    return result;
                }
                control.check()?;
            }
            #[cfg(not(target_os = "android"))]
            bail!("Android 端末を接続する")
        }
        ensure!(lan, "ローカルネットワークを許可する");
        let endpoints: Vec<_> = lan::parse(&b.address, b.port)
            .into_iter()
            .filter(|a| b.via.is_none() || lan::on_link(*a.ip()))
            .collect();
        let (session, addr) = self.dial(&endpoints, b.port, &b.peer, prefs.wifi_only, control)?;
        self.resume(session.authenticate(&b.peer)?, Some(addr), key, control)
    }

    pub(super) fn connection_error(&self, key: Key, error: anyhow::Error) {
        let message = format!("{error:#}");
        let mut data = self.inner();
        data.schedule.backup_proofs.remove(&key);
        data.clips.discard(&key.0, Some(&key.1));
        if !data
            .prefs
            .target(&key.0)
            .is_ok_and(|t| t.enabled && t.binding(&key.1).is_some_and(Binding::available))
            || (!data.prefs.resident && !data.schedule.requested.contains_key(&key))
            || data.pair.is_some()
        {
            return;
        }
        if data
            .schedule
            .next
            .get(&key)
            .is_some_and(|t| *t > Instant::now() + SECOND * 5)
        {
            return;
        }
        let failures = data.schedule.failures.entry(key.clone()).or_default();
        *failures = failures.saturating_add(1).min(5);
        let seconds = (1u64 << *failures).min(data.prefs.interval);
        data.schedule
            .next
            .insert(key.clone(), Instant::now() + Duration::from_secs(seconds));
        if error.is::<Disconnected>() {
            data.status.errors.remove(&key);
            if data.status.waiting.insert(key) {
                self.publish();
            }
        } else if data.status.errors.get(&key) != Some(&message) {
            data.status.waiting.remove(&key);
            data.status.errors.insert(key, message);
            self.publish();
        }
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub fn select_usb(&self, id: &str, peer: &str, attachment: String) -> Result<()> {
        let mut data = self.inner();
        let key = (id.to_owned(), peer.to_owned());
        ensure!(!attachment.is_empty(), "USB 端末を選択する");
        ensure!(usb_binding(&data.prefs, &key), "有効な USB の登録がない");
        ensure!(
            data.pair.is_none() && data.task.is_none() && data.usb_host.selected.is_none(),
            "同期または接続処理の完了後に選択する"
        );
        // Let the idle listener release its interface before reopening it.
        if let Some(usb) = &data.usb {
            usb.cancel();
        }
        data.schedule.queue_manual(
            key.clone(),
            true,
            false,
            ScanRequest::Changes,
            Instant::now(),
        );
        data.status.errors.remove(&key);
        data.usb_host.selected = Some((key, attachment));
        data.last_usb_check = None;
        self.publish();
        Ok(())
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn usb_check(self: &Arc<Self>) {
        let mut data = self.inner();
        if let Some(usb) = &data.usb {
            if data.usb_host.deadline.is_some_and(|t| t <= Instant::now())
                && data.task.as_ref().is_none_or(|(_, task)| !task.same(usb))
            {
                usb.cancel();
            }
            return;
        }
        if data.task.is_some()
            || data
                .last_usb_check
                .is_some_and(|t| t.elapsed() < SECOND * 2)
        {
            return;
        }
        if let Some((key, _)) = &data.usb_host.selected
            && (data.pair.is_some()
                || !data.schedule.requested.contains_key(key)
                || !usb_binding(&data.prefs, key))
        {
            data.usb_host.selected = None;
        }
        let selected = data.usb_host.selected.clone();
        let pair = data.pair.as_ref();
        let offer = pair.and_then(|p| {
            let t = p.offer.as_ref()?;
            if p.busy || (!t.both && t.link != Link::Usb) {
                return None;
            }
            // An automatic probe must not cancel the parallel LAN invitation.
            let control = if t.both {
                Control::default()
            } else {
                p.control.clone()
            };
            Some((t.usb_id.clone(), control, t.both))
        });
        let known = pair.is_some_and(|p| {
            !p.busy
                && p.known
                    .as_ref()
                    .is_some_and(|k| k.candidates().any(|b| b.host && data.prefs.usb(b)))
        });
        if pair.is_some() && offer.is_none() && !known {
            return;
        }
        if offer.is_none() && usb_routes(&data).next().is_none() {
            return;
        }
        let requested = selected
            .as_ref()
            .and_then(|(key, _)| data.schedule.requested.get(key))
            .copied();
        let control = offer
            .as_ref()
            .map(|(_, c, _)| c.clone())
            .unwrap_or_default();
        data.last_usb_check = Some(Instant::now());
        data.usb = Some(control.clone());
        drop(data);
        let engine = self.clone();
        thread::spawn(move || {
            let mut routing_hint = None;
            let result = (|| -> Result<()> {
                let mut stream = if let Some((Some(id), _, _)) = &offer {
                    let (stream, hint) = n2k_usb::open_identified(id, control.stop.clone())?;
                    let mut state = engine.inner();
                    control.check()?;
                    let ticket = state
                        .pair
                        .as_mut()
                        .filter(|p| !p.busy)
                        .and_then(|p| p.offer.as_mut())
                        .filter(|o| o.usb_id.as_ref() == Some(id))
                        .context("USB の登録を中止した")?;
                    ensure!(ticket.usb_key == hint, "USB 機器が変わった。選択し直す");
                    stream
                } else if let Some((_, id)) = &selected {
                    let (stream, hint) = n2k_usb::open_identified(id, control.stop.clone())?;
                    routing_hint = hint;
                    stream
                } else {
                    let devices = n2k_usb::devices()?;
                    let mut data = engine.inner();
                    let mut auto: Vec<_> = usb_routes(&data).map(|b| b.usb_key.clone()).collect();
                    if offer.is_some() {
                        auto.push(None);
                    }
                    let Some((device, key)) =
                        usb_choice(&devices, &auto, data.usb_host.previous.as_deref())
                    else {
                        return Ok(());
                    };
                    data.usb_host.previous = Some(device.id.clone());
                    drop(data);
                    n2k_usb::open_auto(&device.id, key, control.stop.clone())?
                };
                if offer.as_ref().is_none_or(|(_, _, both)| *both) {
                    // Rotate even when an idle phone was connected first.
                    // The registration wait has its own QR expiry.
                    let wait = if selected.is_some() { 60 } else { 8 };
                    engine.inner().usb_host.deadline = Some(Instant::now() + SECOND * wait);
                }
                stream.wait_for_peer();
                engine.incoming(
                    stream,
                    None,
                    &control,
                    selected.as_ref().map(|(key, _)| key),
                )
            })();
            if offer.as_ref().is_some_and(|(_, _, both)| !*both)
                && let Err(e) = &result
            {
                engine.fail_pair(&control, format!("{e:#}"));
            }
            let mut data = engine.inner();
            if let Some((key, _)) = &selected
                && data.usb_host.selected == selected
                && (control.check().is_ok()
                    || data.schedule.requested.get(key).copied() == requested)
            {
                data.usb_host.selected = None;
                // Only a completed, explicitly selected, pinned USB session
                // can associate a new hardware hint with this peer.
                if result.is_ok()
                    && control.check().is_ok()
                    && let Some(hint) = routing_hint
                {
                    let mut prefs = data.prefs.clone();
                    for t in &mut prefs.targets {
                        for b in &mut t.devices {
                            if b.peer == key.1 && b.host && b.mobile && b.via.is_none() {
                                b.usb_key = Some(hint.clone());
                            }
                        }
                    }
                    if prefs != data.prefs {
                        match prefs.save(&engine.platform.state) {
                            Ok(()) => data.prefs = prefs,
                            Err(e) => {
                                data.status.issue = format!("USB の接続先を保存できない。{e:#}")
                            }
                        }
                    }
                }
                if let Err(e) = result
                    && data.schedule.requested.remove(key).is_some()
                {
                    data.schedule.manual.remove(key);
                    let message = if control.check().is_err() {
                        "USB の応答がない。スマホの接続と USB の許可を確認する".into()
                    } else {
                        format!("{e:#}")
                    };
                    data.status.errors.insert(key.clone(), message);
                }
                engine.publish();
            }
            data.usb_host.deadline = None;
            data.usb = None;
        });
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn usb_routes(data: &Inner) -> impl Iterator<Item = &Binding> {
    let known = data
        .pair
        .as_ref()
        .and_then(|p| p.known.as_ref())
        .into_iter()
        .flat_map(|k| k.candidates())
        .filter(|b| b.host && data.prefs.usb(b));
    known.chain(
        data.prefs
            .targets
            .iter()
            .filter(|t| t.enabled)
            .flat_map(move |t| {
                t.devices.iter().filter(move |d| {
                    d.enabled
                        && d.host
                        && data.prefs.usb(d)
                        && (data.prefs.resident
                            || data
                                .schedule
                                .requested
                                .contains_key(&(t.id.clone(), d.peer.clone())))
                })
            }),
    )
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn usb_binding(prefs: &Settings, key: &Key) -> bool {
    prefs.target(&key.0).is_ok_and(|target| {
        target.enabled
            && target
                .binding(&key.1)
                .is_some_and(|b| b.enabled && b.host && prefs.usb(b))
    })
}

// A serial-less device is eligible only if it is already the sole AOA
// accessory. Never use an attachment ID in place of a stored serial.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn usb_choice<'a>(
    devices: &'a [n2k_usb::DeviceInfo],
    keys: &[Option<String>],
    previous: Option<&str>,
) -> Option<(&'a n2k_usb::DeviceInfo, Option<&'a str>)> {
    if keys.is_empty() {
        return None;
    }
    let start = devices
        .iter()
        .position(|d| Some(d.id.as_str()) == previous)
        .map_or(0, |i| i + 1);
    let single = devices.iter().filter(|d| d.accessory).count() == 1;
    devices
        .iter()
        .cycle()
        .skip(start)
        .take(devices.len())
        .find_map(|d| {
            if d.key.is_some()
                && keys.contains(&d.key)
                && (d.accessory || devices.iter().filter(|other| other.key == d.key).count() == 1)
            {
                Some((d, d.key.as_deref()))
            } else if single && d.accessory {
                Some((d, None))
            } else {
                None
            }
        })
}

#[cfg(all(test, not(any(target_os = "android", target_os = "ios"))))]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use tempfile::tempdir;

    // Distinct loopback ports stand in for machines on distinct LAN addresses.
    // Each accepts the TCP connection and presents its own device identity.
    fn endpoint(guest_id: &str) -> (SocketAddrV4, String, thread::JoinHandle<Option<u8>>) {
        let guest_id = guest_id.to_owned();
        let state = tempdir().unwrap();
        let id = n2k_secure::local_id(state.path()).unwrap();
        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, lan::test_port());
        let listener = lan::Listener::bind(addr.port()).unwrap();
        let host_id = id.clone();
        let worker = thread::spawn(move || {
            let start = Instant::now();
            let stream = loop {
                if let Some((stream, _)) = listener.poll(&host_id, None, false).unwrap() {
                    break stream;
                }
                assert!(start.elapsed() < SECOND * 12, "candidate was never tried");
                thread::sleep(Duration::from_millis(10));
            };
            let control = Control::default();
            let stream = control.attach(stream).unwrap();
            let mut session = n2k_secure::establish(stream, true, state.path(), "host", |_| true)
                .ok()?
                .authenticate(&guest_id)
                .ok()?;
            let mut byte = [0];
            session.read_exact(&mut byte).ok()?;
            Some(byte[0])
        });
        (addr, id, worker)
    }

    fn test_engine(home: &std::path::Path) -> Arc<Engine> {
        std::fs::create_dir(home.join("State")).unwrap();
        std::fs::create_dir(home.join("Sync")).unwrap();
        Engine::new(
            Platform {
                state: home.join("State"),
                inbox: home.join("Sync"),
                shared: home.to_owned(),
                device: "guest".into(),
                all_files: true,
                lan: true,
                usb: false,
                dark: false,
                resident: true,
                resident_error: String::new(),
            },
            lan::test_port(),
        )
        .unwrap()
    }

    fn check_address_change(discover: bool) {
        let home = tempdir().unwrap();
        let guest = test_engine(home.path());
        let (stale, _, wrong) = endpoint(&guest.id);
        let (current, id, right) = endpoint(&guest.id);
        let mut hints = vec![stale];
        if !discover {
            hints.push(current);
        }
        // Disable successful discovery in the explicit-candidate case.
        let port = if discover {
            current.port()
        } else {
            stale.port()
        };
        let control = Control::default();
        let (session, addr) = guest.dial(&hints, port, &id, false, &control).unwrap();
        let mut session = session.authenticate(&id).unwrap();
        assert_eq!(addr, current);
        assert_eq!(session.peer().id, id);
        session.write_all(&[42]).unwrap();
        session.flush().unwrap();
        assert_eq!(wrong.join().unwrap(), None);
        assert_eq!(right.join().unwrap(), Some(42));
    }

    #[test]
    fn dial_rejects_another_device_and_tries_the_next_qr_address() {
        check_address_change(false);
    }

    #[test]
    fn dial_rediscovers_the_paired_device_after_ip_reuse() {
        check_address_change(true);
    }

    fn attachment(id: &str, key: Option<&str>, accessory: bool) -> n2k_usb::DeviceInfo {
        n2k_usb::DeviceInfo {
            id: id.into(),
            label: id.into(),
            key: key.map(String::from),
            accessory,
        }
    }

    #[test]
    fn usb_rotates_registered_phones_without_switching_ambiguous_mtp() {
        let keys = [Some("one".into()), None, Some("two".into())];
        let mut devices = vec![
            attachment("unknown", None, false),
            attachment("a", Some("one"), false),
            attachment("another", Some("other"), false),
            attachment("b", Some("two"), true),
        ];
        assert_eq!(
            usb_choice(&devices, &keys, None),
            Some((&devices[1], Some("one")))
        );
        assert_eq!(
            usb_choice(&devices, &keys, Some("a")),
            Some((&devices[3], Some("two")))
        );
        assert_eq!(
            usb_choice(&devices, &keys, Some("b")),
            Some((&devices[1], Some("one")))
        );
        devices.push(attachment("duplicate", Some("one"), false));
        assert!(usb_choice(&devices[..1], &keys, None).is_none());
        devices.remove(3);
        assert!(usb_choice(&devices, &keys, None).is_none());
        devices[0].accessory = true;
        assert_eq!(usb_choice(&devices, &keys, None), Some((&devices[0], None)));
        assert!(usb_choice(&devices, &[], None).is_none());
        devices.push(attachment("ambiguous", None, true));
        assert!(usb_choice(&devices, &keys, None).is_none());
    }

    fn binding(peer: &str, host: bool) -> Binding {
        Binding {
            peer: peer.into(),
            name: peer.into(),
            mobile: host,
            rules: Default::default(),
            keep_expired: false,
            range_revision: Default::default(),
            via: None,
            peer_root: None,
            source: None,
            prefer_source: true,
            host,
            remote: "remote".into(),
            grant: "grant".into(),
            remote_features: None,
            excluded: false,
            direction: Direction::Both,
            link: Link::Usb,
            address: String::new(),
            port: lan::DEFAULT_PORT,
            usb_key: None,
            enabled: true,
            last: None,
        }
    }

    #[test]
    fn notification_counts_distinct_peers_and_ages_each_item_independently() {
        let home = tempdir().unwrap();
        let engine = test_engine(home.path());
        let one = engine.add(Profile::new(&engine.platform)).unwrap();
        let mut d = engine.inner();
        let a = (one.clone(), "one".into());
        let b: Key = ("another".to_owned(), "one".into());
        assert_eq!(
            d.status.counts(&d.prefs).to_string(),
            "転送中(0)・接続中(0)・中断中(0)"
        );
        let t = d.prefs.target_mut(&one).unwrap();
        t.devices = vec![
            binding("one", true),
            binding("off", true),
            binding("two", true),
        ];
        t.devices[1].enabled = false;
        let mut duplicate = t.clone();
        duplicate.id = b.0.clone();
        duplicate.devices.truncate(1);
        d.prefs.targets.push(duplicate);
        d.seen(&a, Link::Usb);
        d.seen(&a, Link::Lan);
        d.seen(&(one.clone(), "two".into()), Link::Lan);
        assert_eq!(d.status.item_online(&one, "one"), Some(Link::Usb));
        assert_eq!(d.status.item_online(&b.0, "one"), None);
        assert_eq!(
            d.status.counts(&d.prefs).to_string(),
            "転送中(0)・接続中(2)・中断中(1)"
        );
        let mut job = Active::new(b.0.clone(), "one");
        job.peer = "one".into();
        let mut event = n2k_sync::Progress {
            phase: n2k_sync::Phase::Receiving,
            path: String::new(),
            transferred_bytes: 0,
            completed_files: 0,
            total_bytes: 0,
            total_files: 0,
        };
        job.update(event.clone(), "one", Instant::now());
        d.status.active = Some(job.clone());
        assert_eq!(d.status.counts(&d.prefs).transferring, 0);
        event.total_bytes = 100;
        job.update(event, "one", Instant::now());
        d.status.active = Some(job);
        assert_eq!(
            d.status.counts(&d.prefs).to_string(),
            "転送中(1)・接続中(1)・中断中(1)"
        );
        d.status.seen.get_mut(&a).unwrap().last = Instant::now() - presence::TTL;
        d.status.active = None;
        assert_eq!(
            d.status.counts(&d.prefs).to_string(),
            "転送中(0)・接続中(1)・中断中(2)"
        );
    }

    #[test]
    fn pause_batch_persists_only_the_unfinished_requests() -> Result<()> {
        let home = tempdir()?;
        let e = test_engine(home.path());
        let first = e.add(Profile::new(&e.platform))?;
        let mut other = Profile::new(&e.platform);
        other.root = home.path().join("other");
        std::fs::create_dir(&other.root)?;
        let second = e.add(other)?;
        let make = |c: &str| Binding {
            peer: c.repeat(64),
            grant: c.repeat(32),
            remote: c.repeat(32),
            ..binding(c, false)
        };
        {
            let mut d = e.inner();
            d.prefs.target_mut(&first)?.devices = vec![make("a"), make("b"), make("c")];
            d.prefs.target_mut(&first)?.devices[2].enabled = false;
            d.prefs.target_mut(&second)?.devices = vec![make("d")];
        }
        e.request_all()?;
        let ctl = Control::default();
        {
            let mut d = e.inner();
            let done = (first.clone(), "a".repeat(64));
            d.schedule.take_manual(&done);
            assert!(d.schedule.finish_manual(&done));
            let busy = (first.clone(), "b".repeat(64));
            d.schedule.take_manual(&busy);
            d.task = Some((busy, ctl.clone()));
        }
        e.pause_batch()?;
        assert!(ctl.check().is_err());
        assert!(e.snapshot().1.batch.is_none());
        let prefs = Settings::load(&e.platform)?;
        let t = prefs.target(&first)?;
        assert!(
            t.enabled && t.devices[0].enabled && !t.devices[1].enabled && !t.devices[2].enabled
        );
        let t = prefs.target(&second)?;
        assert!(!t.enabled && t.devices[0].enabled);
        assert!(e.request(&second).is_err());
        Ok(())
    }

    #[test]
    fn pull_filters_paused_links_and_queues_each_enabled_pair_once() {
        let home = tempdir().unwrap();
        let engine = test_engine(home.path());
        let first = engine.add(Profile::new(&engine.platform)).unwrap();
        let mut folder = Profile::new(&engine.platform);
        folder.root = home.path().join("Second");
        std::fs::create_dir(&folder.root).unwrap();
        let second = engine.add(folder).unwrap();
        assert!(engine.request_all().is_err());
        {
            let mut data = engine.inner();
            data.prefs.resident = false;
            let t = data.prefs.target_mut(&first).unwrap();
            t.devices = vec![
                binding("one", false),
                binding("off", false),
                binding("two", false),
            ];
            t.devices[1].enabled = false;
            let t = data.prefs.target_mut(&second).unwrap();
            t.devices = vec![binding("one", false)];
            t.enabled = false;
        }
        assert!(engine.request(&second).is_err());
        engine.request_all().unwrap();
        let one = (first.clone(), "one".into());
        let two = (first.clone(), "two".into());
        assert_eq!(engine.snapshot().1.batch, Some((2, 2)));
        assert!(matches!(engine.next_action(), Some(Action::Connect(k, ..)) if k == one));
        let transfer = Control::default();
        {
            let mut data = engine.inner();
            assert_eq!(data.schedule.take_manual(&one), ScanRequest::Changes);
            data.task = Some((one.clone(), transfer.clone()));
            let Inner {
                schedule,
                status,
                task,
                ..
            } = &mut *data;
            assert!(!schedule.expire_requests(
                Instant::now() + REQUEST_LIFETIME * 3,
                task.as_ref(),
                status
            ));
        }
        assert!(engine.next_action().is_none());
        {
            let mut data = engine.inner();
            data.task = None;
            assert!(data.schedule.finish_manual(&one));
        }
        engine.request_all().unwrap();
        assert_eq!(engine.snapshot().1.batch, Some((1, 2)));
        assert!(matches!(engine.next_action(), Some(Action::Connect(k, ..)) if k == two));
        {
            let mut data = engine.inner();
            assert_eq!(data.schedule.take_manual(&two), ScanRequest::Changes);
            data.task = Some((two, transfer.clone()));
        }
        engine.cancel_batch();
        assert!(transfer.check().is_err());
        assert!(engine.inner().schedule.requested.is_empty());
        assert!(engine.snapshot().1.batch.is_none());
    }

    #[test]
    fn manual_scan_during_auto_transfer_survives_completion_and_uses_a_fresh_deadline() {
        let mut schedule = Schedule::default();
        let key = ("target".to_owned(), "pc".to_owned());
        let start = Instant::now();
        // Registration and relay wake-ups do not imply a manual scan.
        schedule
            .requested
            .insert(key.clone(), start + REQUEST_LIFETIME);
        assert_eq!(schedule.take_manual(&key), ScanRequest::Auto);
        assert!(schedule.queue_manual(key.clone(), false, false, ScanRequest::Changes, start));
        assert!(!schedule.finish_manual(&key));
        let dial = start + REQUEST_LIFETIME * 4;
        let mut status = Status::default();
        assert!(!schedule.expire_requests(dial, None, &mut status));
        assert!(schedule.begin_attempt(&key, dial));
        assert_eq!(schedule.requested[&key], dial + REQUEST_LIFETIME);
        assert!(!schedule.queue_manual(
            key.clone(),
            false,
            false,
            ScanRequest::Changes,
            dial + SECOND
        ));
        assert!(!schedule.begin_attempt(&key, dial + SECOND));
        status.waiting.insert(key.clone());
        assert!(schedule.expire_requests(dial + REQUEST_LIFETIME, None, &mut status));
        assert!(status.waiting.is_empty());
        assert!(status.errors.contains_key(&key));
        assert!(schedule.manual.is_empty());
        assert!(schedule.requested.is_empty());
    }

    #[test]
    fn pending_full_request_takes_priority_over_repeated_pulls() {
        let mut schedule = Schedule::default();
        let key = ("target".to_owned(), "pc".to_owned());
        let now = Instant::now();
        assert!(schedule.queue_manual(key.clone(), false, true, ScanRequest::Changes, now));
        assert!(!schedule.queue_manual(key.clone(), false, false, ScanRequest::Full, now));
        assert!(!schedule.queue_manual(key.clone(), false, true, ScanRequest::Changes, now));
        assert_eq!(schedule.take_manual(&key), ScanRequest::Full);
        assert!(schedule.finish_manual(&key));
        assert_eq!(schedule.take_manual(&key), ScanRequest::Auto);
    }

    #[test]
    fn cancelling_a_batch_keeps_independent_manual_requests_and_auto_transfers() {
        let home = tempdir().unwrap();
        let engine = test_engine(home.path());
        let id = engine.add(Profile::new(&engine.platform)).unwrap();
        let one = (id.clone(), "one".to_string());
        let two = (id.clone(), "two".to_string());
        let auto = Control::default();
        {
            let mut data = engine.inner();
            data.prefs.targets[0].devices = vec![binding("one", false), binding("two", false)];
            data.schedule.queue_manual(
                one.clone(),
                false,
                false,
                ScanRequest::Changes,
                Instant::now(),
            );
            data.task = Some((two, auto.clone()));
        }
        engine.request_all().unwrap();
        assert_eq!(engine.snapshot().1.batch, Some((1, 1)));
        engine.cancel_batch();
        assert!(auto.check().is_ok());
        let mut data = engine.inner();
        assert_eq!(data.schedule.requested.len(), 1);
        assert_eq!(data.schedule.take_manual(&one), ScanRequest::Changes);
        assert!(data.schedule.finish_manual(&one));
    }

    #[test]
    fn cancelling_a_pull_before_a_dial_prevents_an_automatic_connection() {
        let home = tempdir().unwrap();
        let engine = test_engine(home.path());
        let id = engine.add(Profile::new(&engine.platform)).unwrap();
        engine.inner().prefs.targets[0].devices = vec![binding("pc", false)];
        engine.request_all().unwrap();
        let Some(Action::Connect(key, device, control)) = engine.next_action() else {
            panic!("manual request must take priority");
        };
        assert_eq!(key.0, id);
        engine.inner().status.waiting.insert(key.clone());
        engine.cancel_batch();
        assert!(engine.inner().status.waiting.is_empty());
        assert!(control.check().is_err());
        assert!(engine.connect_guest(&key, &device, &control).is_err());
        assert!(engine.next_action().is_none());
    }

    #[test]
    fn repeated_edits_keep_the_oldest_pending_transfer_first() {
        let home = tempdir().unwrap();
        let engine = test_engine(home.path());
        let id = engine.add(Profile::new(&engine.platform)).unwrap();
        let hot = (id.clone(), "hot".to_string());
        let ready = (id.clone(), "ready".to_string());
        {
            let mut data = engine.inner();
            let t = data.prefs.target_mut(&id).unwrap();
            for peer in ["hot", "ready"] {
                let mut b = binding(peer, false);
                b.link = Link::Lan;
                t.devices.push(b);
            }
            let now = Instant::now();
            data.schedule.next.insert(hot.clone(), now + SECOND * 300);
            data.schedule.next.insert(ready.clone(), now + SECOND * 300);
            data.schedule.wake(&ready, now - SECOND);
            data.schedule.wake(&hot, now);
            data.schedule.wake(&ready, now);
        }
        assert!(matches!(engine.next_action(), Some(Action::Connect(k, ..)) if k == ready));
        assert!(matches!(engine.next_action(), Some(Action::Connect(k, ..)) if k == hot));
    }

    #[test]
    fn choosing_a_usb_phone_rejects_even_another_registered_phone() {
        let home = tempdir().unwrap();
        let host = test_engine(home.path());
        let id = host.add(Profile::new(&host.platform)).unwrap();
        let a = tempdir().unwrap();
        let b = tempdir().unwrap();
        let a_id = n2k_secure::local_id(a.path()).unwrap();
        let b_id = n2k_secure::local_id(b.path()).unwrap();
        host.inner().prefs.targets[0].devices = vec![binding(&a_id, true), binding(&b_id, true)];
        let selected = (id, a_id);
        // Substitute a local byte stream for the physical cable. A full
        // mutual TLS handshake must succeed before the phone sends a Hello.
        let admitted = |phone: &std::path::Path| {
            let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let guest = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (stream, _) = listener.accept().unwrap();
            thread::scope(|scope| {
                scope.spawn(|| {
                    let ctl = Control::default();
                    let stream = ctl.attach(stream).unwrap();
                    let _ = host.incoming(stream, None, &ctl, Some(&selected));
                });
                let ctl = Control::default();
                let guest = ctl.attach(guest).unwrap();
                n2k_secure::establish(guest, false, phone, "phone", |p| p.id == host.id).is_ok()
            })
        };
        assert!(admitted(a.path()));
        assert!(!admitted(b.path()));
    }

    #[test]
    fn usb_selection_requires_an_enabled_host_binding_and_cancels_only_the_wait() {
        let home = tempdir().unwrap();
        let engine = test_engine(home.path());
        let id = engine.add(Profile::new(&engine.platform)).unwrap();
        let key = (id.clone(), "phone".to_owned());
        let select = || engine.select_usb(&id, "phone", "mtp".into());
        assert!(select().is_err());
        let mut b = binding("phone", true);
        b.link = Link::Lan;
        engine.inner().prefs.targets[0].devices.push(b);
        assert!(select().is_err());
        engine.inner().prefs.targets[0].devices[0].link = Link::Usb;
        engine.inner().prefs.targets[0].devices[0].enabled = false;
        assert!(select().is_err());
        let active = Control::default();
        {
            let mut data = engine.inner();
            data.prefs.targets[0].devices[0].enabled = true;
            data.usb = Some(active.clone());
            data.usb_host.deadline = Some(Instant::now());
            data.task = Some((key.clone(), active.clone()));
        }
        assert!(select().is_err());
        engine.usb_check();
        assert!(active.check().is_ok());
        engine.inner().task = None;
        engine.usb_check();
        assert!(active.check().is_err());
        let idle = Control::default();
        engine.inner().usb = Some(idle.clone());
        select().unwrap();
        assert!(idle.check().is_err());
        assert_eq!(engine.inner().usb_host.selected, Some((key, "mtp".into())));
        assert!(select().is_err());
        engine.stop_matching(&id, None);
        assert!(engine.inner().usb_host.selected.is_none());
        assert!(engine.inner().schedule.requested.is_empty());
    }

    #[test]
    fn phone_defers_other_pcs_and_never_repeats_a_recent_usb_sync() {
        let home = tempdir().unwrap();
        let phone = test_engine(home.path());
        let id = phone.add(Profile::new(&phone.platform)).unwrap();
        let a = (id.clone(), "pc-a".into());
        let b = (id.clone(), "pc-b".into());
        let mut data = phone.inner();
        data.prefs.targets[0].devices = vec![binding("pc-a", false), binding("pc-b", false)];
        let now = Instant::now();
        data.schedule.next.insert(a.clone(), now + SECOND * 5);
        assert_eq!(
            protocol::usb_route(&mut data, &a, "pc-b", now),
            Some(b.clone())
        );
        assert_eq!(
            data.schedule.next[&a],
            now + Duration::from_secs(data.prefs.interval)
        );
        data.schedule.next.insert(b.clone(), now + SECOND * 20);
        assert_eq!(protocol::usb_route(&mut data, &a, "pc-b", now), None);
        data.prefs.resident = false;
        data.schedule.next.remove(&b);
        assert_eq!(protocol::usb_route(&mut data, &a, "pc-b", now), None);
        data.schedule
            .requested
            .insert(b.clone(), now + REQUEST_LIFETIME);
        assert_eq!(protocol::usb_route(&mut data, &a, "pc-b", now), Some(b));
    }
}
