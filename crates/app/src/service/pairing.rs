//! Pairing is a short-lived rendezvous. No file list, path or grant leaves
//! the host until mutual proof of the code or both optical scans succeeds.
use super::*;
use n2k_secure::{Peer, Session};
use protocol::{Hello, read, send};
#[cfg(any(target_os = "android", test))]
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};

#[cfg(not(target_os = "android"))]
fn make_code() -> Result<String> {
    // 7 * 36 fits in one byte. Reject the four excess values.
    let mut result = String::new();
    while result.len() < 4 {
        let mut bytes = [0; 8];
        getrandom::fill(&mut bytes).map_err(|_| anyhow::anyhow!("コードを生成できない"))?;
        for b in bytes.into_iter().filter(|&b| b < 252) {
            result.push(b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"[usize::from(b % 36)] as char);
            if result.len() == 4 {
                break;
            }
        }
    }

    Ok(result)
}

#[derive(Debug)]
struct InvalidCode;
impl std::fmt::Display for InvalidCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("コードを照合できない")
    }
}

fn check_mapping(target: &Target, peer: &str, remote: &str) -> Result<()> {
    ensure!(
        target.binding(peer).is_none_or(|b| b.remote == remote),
        "この機器は別の保存先で登録済み。変更するには先に機器の登録を解除する"
    );
    Ok(())
}

fn is_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(not(target_os = "android"))]
fn qr1(id: &str, handle: &str, secret: &str, link: Link, port: u16) -> String {
    let kind = if link == Link::Lan { 'L' } else { 'U' };
    let mut ips = Vec::new();
    if link == Link::Lan {
        ips = lan::interfaces()
            .into_iter()
            .filter(|a| !a.ip.is_loopback())
            .take(5)
            .map(|a| a.ip.to_string())
            .collect();
        #[cfg(debug_assertions)]
        if std::env::var_os("N2K_TEST_DIR").is_some() && std::env::var_os("N2K_EMULATOR").is_some()
        {
            ips.insert(0, "10.0.2.2".into());
        }
        if ips.is_empty() {
            ips.push("127.0.0.1".into());
        }
    }
    format!(
        "N2K1:{kind}:{id}:{handle}:{secret}:{port}:{}",
        ips.join(",")
    )
}

#[cfg(any(target_os = "android", test))]
pub(super) struct Invite {
    pub id: String,
    pub handle: String,
    pub secret: String,
    pub link: Link,
    pub port: u16,
    pub endpoints: Vec<SocketAddrV4>,
}

#[cfg(any(target_os = "android", test))]
impl Invite {
    pub fn parse(raw: &str) -> Result<Self> {
        ensure!(raw.len() <= 512 && raw.is_ascii(), "QR コードの形式が違う");
        let parts = raw.split(':').collect::<Vec<_>>();
        let ["N2K1", kind, id, handle, secret, port, hints] = parts.as_slice() else {
            bail!("接続用の QR コードが必要")
        };
        ensure!(
            is_hex(id, 64) && is_hex(handle, 32) && is_hex(secret, 64),
            "QR コードの内容が不正"
        );
        let port = port.parse::<u16>()?;
        ensure!(port >= 1024, "接続先のポートが不正");
        let (link, endpoints) = match *kind {
            "U" if hints.is_empty() => (Link::Usb, vec![]),
            "L" => {
                let ips: Vec<_> = hints
                    .split(',')
                    .map(|ip| lan::parse(ip, port))
                    .collect::<Result<_>>()?;
                ensure!((1..=6).contains(&ips.len()), "接続先が多すぎる");
                (Link::Lan, ips)
            }
            _ => bail!("接続方法が不明"),
        };
        Ok(Self {
            id: id.to_string(),
            handle: handle.to_string(),
            secret: secret.to_string(),
            link,
            port,
            endpoints,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct Offer {
    id: String,
    grant: String,
    label: String,
    directory: bool,
    direction: Direction,
    #[serde(default)]
    features: Option<Features>,
}
#[derive(Serialize, Deserialize)]
struct Accept {
    id: String,
    grant: String,
    mobile: bool,
    file: Option<String>,
    #[serde(default)]
    features: Option<Features>,
}

/// Neither endpoint publishes the new binding until both have a flushed
/// candidate file and the authenticated registration exchange has finished.
struct Registration {
    id: String,
    before: Settings,
    next: Settings,
    staged: tempfile::NamedTempFile,
}

/// Only clean up a directory created by this attempt, and only while empty.
#[derive(Default)]
struct NewInbox(Option<std::path::PathBuf>);
impl Drop for NewInbox {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_dir(path);
        }
    }
}

impl Engine {
    fn begin(&self, offer: Option<Ticket>, view: PairView) -> Result<Control> {
        let mut data = self.inner();
        ensure!(data.pair.is_none(), "別の登録を処理中");
        if let Some(usb) = &data.usb
            && data.task.is_none()
        {
            usb.cancel();
        }
        let control = Control::default();
        data.pair = Some(Pairing {
            offer,
            busy: false,
            staging: None,
            control: control.clone(),
            expires: Instant::now() + INVITE_LIFETIME,
            #[cfg(any(target_os = "android", test))]
            scans: None,
            #[cfg(any(target_os = "android", test))]
            inbox_filter: false,
        });
        data.status.pair = view;
        self.publish();
        Ok(control)
    }

    #[cfg(all(test, not(target_os = "android")))]
    pub fn offer(
        &self,
        id: &str,
        method: Method,
        direction: Direction,
        usb_id: Option<String>,
    ) -> Result<()> {
        self.offer_target(
            PairTarget::existing(self.settings().target(id)?.clone()),
            method,
            direction,
            usb_id,
        )
    }

    #[cfg(not(target_os = "android"))]
    pub fn offer_target(
        &self,
        target: PairTarget,
        method: Method,
        direction: Direction,
        usb_id: Option<String>,
    ) -> Result<()> {
        ensure!(target.item.enabled, "一時停止を解除してから機器を追加する");
        ensure!(
            usb_id.is_none() || method == Method::Qr,
            "USB は QR で登録する"
        );
        let link = if usb_id.is_some() {
            Link::Usb
        } else {
            Link::Lan
        };
        let usb_key = if let Some(id) = usb_id.as_ref() {
            n2k_usb::devices()?
                .into_iter()
                .find(|d| d.id == *id)
                .context("USB 端末が見つからない")?
                .key
        } else {
            None
        };
        let handle = random_hex(16)?;
        let secret = if method == Method::Code {
            make_code()?
        } else {
            random_hex(32)?
        };
        let display = match method {
            Method::Code => secret.clone(),
            Method::Qr => qr1(&self.id, &handle, &secret, link, self.port),
        };
        let ticket = Ticket {
            target,
            handle,
            secret,
            direction,
            method,
            link,
            display: display.clone(),
            usb_id,
            usb_key,
            tries: 0,
        };
        self.begin(
            Some(ticket),
            PairView::Show {
                method,
                value: display,
                second: false,
                expires: Instant::now() + INVITE_LIFETIME,
                tries: 0,
            },
        )?;
        Ok(())
    }

    #[cfg(all(test, not(target_os = "android")))]
    pub fn join(self: &Arc<Self>, id: &str, code: String) -> Result<()> {
        self.join_target(
            PairTarget::existing(self.settings().target(id)?.clone()),
            code,
        )
    }

    #[cfg(not(target_os = "android"))]
    pub fn join_target(self: &Arc<Self>, target: PairTarget, code: String) -> Result<()> {
        let code = code.to_ascii_uppercase();
        ensure!(
            code.len() == 4 && code.bytes().all(|b| b.is_ascii_alphanumeric()),
            "半角英数字 4 文字を入力"
        );
        ensure!(target.item.enabled, "一時停止中の同期対象");
        let control = self.begin(None, PairView::Joining("同じ LAN 上の PC を検索中…".into()))?;
        let engine = self.clone();
        thread::spawn(move || {
            let result = engine.join_code(target, code, &control);
            if let Err(e) = result {
                engine.fail_pair(&control, format!("{e:#}"));
            }
        });
        Ok(())
    }

    #[cfg(not(target_os = "android"))]
    fn join_code(&self, target: PairTarget, code: String, control: &Control) -> Result<()> {
        target.item.validate(&self.live_platform()?)?;
        let mut found = lan::discover(self.port, false, None)?;
        found.retain(|f| is_hex(&f.ticket, 32));

        ensure!(
            !found.is_empty(),
            "待ち受け中の PC が見つからない。両方の PC を同じ LAN に接続してコードを表示する"
        );
        ensure!(
            found.iter().all(|f| f.ticket == found[0].ticket),
            "複数の PC がコードを表示中。接続する 1 台だけ待ち受けにする"
        );
        let mut socket = None;
        for candidate in &found {
            control.check()?;
            if let Ok(stream) = lan::connect(candidate.addr, false) {
                socket = Some(stream);
                break;
            }
        }
        let stream = socket.context("PC に接続できない。LAN とファイアウォールの設定を確認")?;
        let std::net::SocketAddr::V4(addr) = stream.peer_addr()? else {
            bail!("IPv4 が必要")
        };
        control.attach(&stream)?;
        let mut session = n2k_secure::establish(
            stream,
            false,
            &self.platform.state,
            &self.settings().name,
            |p| p.id != self.id,
        )?;
        send(
            &mut session,
            &Hello::Pair {
                handle: found[0].ticket.clone(),
            },
        )?;
        n2k_secure::verify_code(&mut session, &code)?;
        self.guest_register(&mut session, Some(target), Some(addr), false, control)
    }

    #[cfg(any(target_os = "android", test))]
    pub fn scan(self: &Arc<Self>, id: Option<String>) -> Result<()> {
        self.scan_with_filter(id, false)
    }

    #[cfg(any(target_os = "android", test))]
    pub fn scan_with_filter(
        self: &Arc<Self>,
        id: Option<String>,
        inbox_filter: bool,
    ) -> Result<()> {
        let target = id
            .map(|id| {
                self.settings()
                    .target(&id)
                    .cloned()
                    .map(PairTarget::existing)
            })
            .transpose()?;
        self.scan_target(target, inbox_filter, None)
    }

    #[cfg(any(target_os = "android", test))]
    pub fn scan_target(
        self: &Arc<Self>,
        target: Option<PairTarget>,
        inbox_filter: bool,
        held: Option<String>,
    ) -> Result<()> {
        ensure!(
            target.as_ref().is_none_or(|t| t.item.enabled),
            "一時停止を解除してから登録する"
        );
        let control = self.begin(
            None,
            PairView::Joining("PC に表示された QR コードを読み取る".into()),
        )?;
        let (tx, rx) = mpsc::sync_channel(2);
        {
            let mut state = self.inner();
            let pair = state
                .pair
                .as_mut()
                .filter(|p| p.control.same(&control))
                .context("登録が中止された")?;
            pair.scans = Some(tx);
            pair.inbox_filter = inbox_filter;
        }
        #[cfg(target_os = "android")]
        if let Err(e) = platform::scan_start() {
            self.cancel_pair();
            return Err(e);
        }
        let engine = self.clone();
        thread::spawn(move || {
            let result = engine.read_invite(target, &control, rx);
            // The SAF grant is protected while the scanner is active. On
            // cancellation or failure retain only previously registered roots.
            #[cfg(target_os = "android")]
            if let Some(uri) = held {
                let _ = platform::finish_folder(&uri);
                let _ = engine.retain_folders();
            }
            #[cfg(not(target_os = "android"))]
            let _ = held;
            if let Err(e) = result
                && control.check().is_ok()
            {
                let msg = format!("{e:#}");
                #[cfg(target_os = "android")]
                let _ = platform::scan_state(5, &msg);
                engine.fail_pair(&control, msg);
            }
        });
        Ok(())
    }

    #[cfg(any(target_os = "android", test))]
    pub fn scanned(&self, text: String) {
        if text.is_empty() {
            self.cancel_pair();
            return;
        }
        if text.len() <= 768
            && let Some(tx) = self.inner().pair.as_ref().and_then(|p| p.scans.as_ref())
        {
            let _ = tx.try_send(text);
        }
    }

    #[cfg(any(target_os = "android", test))]
    fn read_invite(
        &self,
        target: Option<PairTarget>,
        control: &Control,
        rx: Receiver<String>,
    ) -> Result<()> {
        let scan = || loop {
            control.check()?;
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(s) => return Ok(s),
                Err(RecvTimeoutError::Timeout) => (),
                Err(_) => bail!("カメラを終了した"),
            }
        };
        let invite = Invite::parse(&scan()?)?;
        ensure!(invite.id != self.id, "同じ機器には接続できない");
        if let Some(t) = &target {
            t.item.validate(&self.live_platform()?)?;
        }
        let confirm = || {
            #[cfg(target_os = "android")]
            platform::scan_state(2, "")?;
            scan()
        };
        match invite.link {
            Link::Lan => {
                ensure!(
                    self.live_platform()?.lan,
                    "設定でローカルネットワークの利用を許可する"
                );
                let wifi = self.settings().wifi_only;
                let (mut session, addr) =
                    self.dial(&invite.endpoints, invite.port, &invite.id, wifi, control)?;
                control.timeout(180)?;
                send(
                    &mut session,
                    &Hello::Pair {
                        handle: invite.handle,
                    },
                )?;
                n2k_secure::confirm_qr(&mut session, &invite.secret, |_| confirm())?;
                self.guest_register(&mut session, target, Some(addr), true, control)
            }
            Link::Usb => {
                #[cfg(target_os = "android")]
                {
                    let name = self.settings().name;
                    let stream = platform::open_usb(control.stop.clone())?;
                    let mut session =
                        n2k_secure::establish(stream, false, &self.platform.state, &name, |p| {
                            p.id == invite.id
                        })?;
                    send(
                        &mut session,
                        &Hello::Pair {
                            handle: invite.handle,
                        },
                    )?;
                    n2k_secure::confirm_qr(&mut session, &invite.secret, |_| confirm())?;
                    self.guest_register(&mut session, target, None, true, control)
                }
                #[cfg(not(target_os = "android"))]
                bail!("USB 接続側は Android で実行する")
            }
        }
    }

    pub fn cancel_pair(&self) {
        let mut state = self.inner();
        if let Some(pair) = state.pair.take() {
            pair.control.cancel();
            #[cfg(target_os = "android")]
            let _ = platform::scan_state(6, "");
        }
        state.status.pair = PairView::None;
        self.publish();
    }

    pub fn dismiss_pair(&self) {
        let mut state = self.inner();
        if matches!(state.status.pair, PairView::Done(..) | PairView::Failed(_)) {
            state.status.pair = PairView::None;
            self.publish();
        }
    }

    pub(super) fn fail_pair(&self, control: &Control, reason: String) {
        let mut state = self.inner();
        if state.pair.as_ref().is_some_and(|p| p.control.same(control)) {
            state.pair = None;
            control.cancel();
            state.status.pair = PairView::Failed(reason);
            self.publish();
        }
    }

    pub(super) fn expire(&self) {
        let control = self
            .inner()
            .pair
            .as_ref()
            .filter(|p| p.expires <= Instant::now())
            .map(|p| p.control.clone());
        if let Some(control) = control {
            self.fail_pair(&control, "登録の有効期限が切れた。もう一度登録する".into());
            #[cfg(target_os = "android")]
            let _ = platform::scan_state(5, "登録の有効期限が切れた");
        }
    }

    pub(super) fn host_pair<S: Read + Write>(
        &self,
        session: &mut Session<S>,
        handle: &str,
        addr: Option<SocketAddrV4>,
        control: &Control,
    ) -> Result<()> {
        let ticket = {
            let mut state = self.inner();
            let pair = state.pair.as_mut().context("登録の待ち受けが終了した")?;
            let ticket = pair.offer.as_ref().context("登録の待ち受けがない")?;
            ensure!(
                !pair.busy
                    && pair.expires > Instant::now()
                    && ticket.handle == handle
                    && (ticket.link == Link::Lan) == addr.is_some(),
                "無効な登録要求"
            );
            pair.busy = true;
            pair.control = control.clone();
            ticket.clone()
        };
        let result = self.prove_host(session, &ticket, addr, control);
        if let Err(e) = &result {
            let mut data = self.inner();
            if let Some(pair) = data.pair.as_mut().filter(|p| p.control.same(control)) {
                if ticket.method == Method::Code
                    && e.is::<InvalidCode>()
                    && ticket.tries < 2
                    && let Some(t) = &mut pair.offer
                {
                    t.tries += 1;
                    pair.busy = false;
                    pair.control = Control::default();
                    data.status.pair = PairView::Show {
                        method: t.method,
                        value: t.display.clone(),
                        tries: t.tries,
                        expires: pair.expires,
                        second: false,
                    };
                    self.publish();
                } else {
                    drop(data);
                    self.fail_pair(control, format!("{e:#}"));
                }
            }
        }
        result
    }

    fn prove_host<S: Read + Write>(
        &self,
        session: &mut Session<S>,
        ticket: &Ticket,
        addr: Option<SocketAddrV4>,
        control: &Control,
    ) -> Result<()> {
        match ticket.method {
            Method::Code => {
                n2k_secure::verify_code(session, &ticket.secret).context(InvalidCode)?
            }
            Method::Qr => {
                control.timeout(180)?;
                n2k_secure::confirm_qr(session, &ticket.secret, |image| {
                    let mut state = self.inner();
                    let pair = state
                        .pair
                        .as_ref()
                        .filter(|p| p.control.same(control))
                        .context("接続を中止した")?;
                    state.status.pair = PairView::Show {
                        method: Method::Qr,
                        value: image.into(),
                        second: true,
                        expires: pair.expires,
                        tries: 0,
                    };
                    self.publish();
                    Ok(String::new())
                })?;
            }
        }
        control.check()?;
        control.timeout(60)?;
        let mut target = ticket.target.item.clone();
        target.validate(&self.live_platform()?)?;
        let grant = random_hex(16)?;
        let local = target.features(self.inner().prefs.instant);
        send(
            session,
            &Offer {
                id: target.id.clone(),
                grant: grant.clone(),
                label: target.label(),
                directory: target.directory(),
                direction: ticket.direction,
                features: Some(local),
            },
        )?;
        let guest: Accept = read(session)?;
        ensure!(
            !target.gitignore || guest.features.is_some(),
            "相手の N2K を更新してから .gitignore を使用する"
        );
        ensure!(
            is_hex(&guest.id, 32) && guest.grant == grant,
            "相手の登録内容が不正"
        );
        if let Some(file) = &guest.file {
            target.limit_to(file)?;
        }
        let binding = Binding {
            peer: session.peer.id.clone(),
            name: session.peer.name.clone(),
            mobile: guest.mobile,
            host: true,
            remote: guest.id,
            grant,
            direction: ticket.direction,
            link: ticket.link,
            address: addr.map(|a| a.ip().to_string()).unwrap_or_default(),
            port: self.port,
            usb_key: ticket.usb_key.clone(),
            remote_features: guest.features,
            excluded: false,
            enabled: true,
            last: None,
        };
        let pending =
            self.stage_registration(control, &target, binding, ticket.target.previous_filter)?;
        send(session, &guest.grant)?;
        session.finish()?;
        self.registered(control, pending, &session.peer)
    }

    fn guest_register<S: Read + Write>(
        &self,
        session: &mut Session<S>,
        target: Option<PairTarget>,
        addr: Option<SocketAddrV4>,
        mobile: bool,
        control: &Control,
    ) -> Result<()> {
        control.timeout(60)?;
        let offer: Offer = read(session)?;
        ensure!(
            is_hex(&offer.id, 32) && is_hex(&offer.grant, 32) && offer.label.len() <= 1024,
            "相手の登録内容が不正"
        );
        // Re-scanning an existing pair should never create a second inbox
        // or silently move a grant from a different local location.
        let existing = self.settings().targets.into_iter().find(|t| {
            t.binding(&session.peer.id)
                .is_some_and(|b| b.remote == offer.id)
        });
        if !offer.directory {
            n2k_sync::validate_file_name(&offer.label)?;
        }
        let target = match (existing, target) {
            (Some(previous), Some(chosen)) if previous.id != chosen.item.id => {
                // Only an exact re-scan of the same single-file link may
                // claim an existing selection through the folder picker.
                ensure!(
                    chosen.previous_filter.is_none()
                        && previous.scope == chosen.item.scope
                        && !offer.directory
                        && previous.profile.selected.as_deref() == Some(offer.label.as_str()),
                    "この PC の同期先は別の項目に登録済み。項目の詳細から保存先を変更する"
                );
                let mut pending = PairTarget::existing(previous);
                pending.item.gitignore |= chosen.item.gitignore;
                Some(pending)
            }
            (Some(previous), None) => Some(PairTarget::existing(previous)),
            (_, chosen) => chosen,
        };
        let mut inbox = NewInbox::default();
        let PairTarget {
            item: mut target,
            previous_filter,
        } = match target {
            Some(t) => t,
            None => PairTarget::new(self.inbox_target(&offer.label, &mut inbox)?),
        };
        #[cfg(any(target_os = "android", test))]
        {
            target.gitignore |= self
                .inner()
                .pair
                .as_ref()
                .is_some_and(|p| p.control.same(control) && p.inbox_filter);
        }
        ensure!(
            !target.gitignore || offer.features.is_some(),
            "相手の N2K を更新してから .gitignore を使用する"
        );
        target.validate(&self.live_platform()?)?;
        ensure!(target.enabled, "同期対象が一時停止中");
        check_mapping(&target, &session.peer.id, &offer.id)?;
        if !offer.directory {
            target.limit_to(&offer.label)?;
        }
        control.check()?;
        let accept = Accept {
            id: target.id.clone(),
            grant: offer.grant.clone(),
            mobile,
            file: (!target.directory()).then(|| target.label()),
            features: Some(target.features(self.inner().prefs.instant)),
        };
        let binding = Binding {
            peer: session.peer.id.clone(),
            name: session.peer.name.clone(),
            mobile: false,
            host: false,
            remote: offer.id,
            grant: offer.grant,
            direction: offer.direction,
            link: if addr.is_some() { Link::Lan } else { Link::Usb },
            address: addr.map(|a| a.ip().to_string()).unwrap_or_default(),
            port: addr.map(|a| a.port()).unwrap_or(self.port),
            usb_key: None,
            remote_features: offer.features,
            excluded: false,
            enabled: true,
            last: None,
        };
        let pending = self.stage_registration(control, &target, binding, previous_filter)?;
        send(session, &accept)?;
        let receipt: String = read(session)?;
        ensure!(receipt == accept.grant, "相手の登録が完了していない");
        session.finish()?;
        self.registered(control, pending, &session.peer)?;
        inbox.0 = None;
        Ok(())
    }

    fn inbox_target(&self, label: &str, created: &mut NewInbox) -> Result<Target> {
        // Never infer a grant to an existing directory from a peer's name.
        let clean: String = label
            .chars()
            .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_'))
            .take(40)
            .collect();
        let label = if clean.trim().is_empty() {
            "N2K"
        } else {
            clean.trim()
        };
        let platform = self.live_platform()?;
        ensure!(platform.inbox.is_absolute(), "保存場所が未設定");
        std::fs::create_dir_all(&platform.inbox).context("標準の Sync フォルダーを作成できない")?;
        let inbox = platform.inbox.canonicalize()?;
        for t in &self.settings().targets {
            ensure!(
                !t.contains_folder(&inbox)?,
                "Sync 全体が別の同期対象になっている。保存先のフォルダーを選んでから機器を追加する"
            );
        }
        for i in 1..=1000 {
            let mut profile = Profile::new(&platform);
            profile.root.push(if i == 1 {
                label.to_string()
            } else {
                format!("{label} ({i})")
            });
            match std::fs::create_dir(&profile.root) {
                Ok(()) => {
                    created.0 = Some(profile.root.clone());
                    return Target::create(&platform, profile);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
                Err(e) => return Err(e.into()),
            }
        }
        bail!("保存先に同名の項目が多すぎる")
    }

    fn stage_registration(
        &self,
        control: &Control,
        target: &Target,
        binding: Binding,
        previous_filter: Option<bool>,
    ) -> Result<Registration> {
        let mut state = self.inner();
        let now = Instant::now();
        ensure!(
            state
                .pair
                .as_ref()
                .is_some_and(|p| p.control.same(control) && p.expires > now),
            "登録が中止された"
        );
        control.check()?;
        ensure!(
            state
                .task
                .as_ref()
                .is_none_or(|((id, _), _)| id != &target.id),
            "この項目を同期中。完了後に機器を追加する"
        );
        state.pair.as_mut().unwrap().staging = Some(target.id.clone());
        let before = state.prefs.clone();
        drop(state);
        let mut prefs = before.clone();
        // The final file restriction is now known. Re-check even for a
        // previously added item, including one loaded from older settings.
        prefs.check_destination(target, previous_filter.map(|_| target.id.as_str()))?;
        if previous_filter.is_none() {
            prefs.targets.push(target.clone());
        }
        let current = prefs.target_mut(&target.id)?;
        ensure!(
            current.enabled
                && current.scope == target.scope
                && previous_filter.is_none_or(|previous| previous == current.gitignore)
                && (current.profile.selected.is_none()
                    || current.profile.selected == target.profile.selected),
            "同期対象の設定が変わった"
        );
        check_mapping(current, &binding.peer, &binding.remote)?;
        current.gitignore = target.gitignore;
        if let Some(name) = &target.profile.selected {
            current.limit_to(name)?;
        }
        current.devices.retain(|d| d.peer != binding.peer);
        current.devices.push(binding);
        Ok(Registration {
            id: target.id.clone(),
            before,
            staged: prefs.stage(&self.platform.state)?,
            next: prefs,
        })
    }

    fn registered(&self, control: &Control, pending: Registration, peer: &Peer) -> Result<()> {
        let mut data = self.inner();
        ensure!(
            data.pair.as_ref().is_some_and(|p| p.control.same(control)),
            "登録を中止した"
        );
        control.check()?;
        let Registration {
            id,
            before,
            next,
            staged,
        } = pending;
        let updated = next.target(&id)?;
        let filter_changed = before
            .target(&id)
            .is_ok_and(|t| t.gitignore != updated.gitignore);
        if before == data.prefs {
            staged.persist(self.platform.state.join("settings.json"))?;
            data.prefs = next;
        } else {
            // Unrelated sync completions or preference changes during the
            // handshake must not be overwritten with an old snapshot.
            ensure!(
                before.target(&id).ok() == data.prefs.target(&id).ok(),
                "登録中に同期対象が変更された"
            );
            let mut prefs = data.prefs.clone();
            let updated = next.target(&id)?.clone();
            prefs.check_destination(&updated, Some(&id))?;
            if let Ok(slot) = prefs.target_mut(&id) {
                *slot = updated;
            } else {
                prefs.targets.push(updated);
            }
            prefs.save(&self.platform.state)?;
            data.prefs = prefs;
        }
        if filter_changed {
            data.mark_changed(Some(&id));
        }
        let key = (id.clone(), peer.id.clone());
        data.schedule
            .requested
            .insert(key.clone(), Instant::now() + REQUEST_LIFETIME);
        data.schedule.next.remove(&key);
        data.schedule.dirty.remove(&key);
        self.invalidate_watches();
        data.status.errors.remove(&key);
        data.status.waiting.remove(&key);
        data.last_usb_check = None;
        data.pair = None;
        data.status.pair = PairView::Done(id, peer.name.clone());
        self.publish();
        drop(data);
        #[cfg(target_os = "android")]
        let _ = platform::scan_state(4, &peer.name);
        Ok(())
    }
}
