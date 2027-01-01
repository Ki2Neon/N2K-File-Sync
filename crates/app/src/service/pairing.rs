//! Pairing is a short-lived rendezvous. No file list, path or grant leaves
//! the host until mutual proof of the code or both optical scans succeeds.
use super::*;
mod known;
mod registration;
pub(super) use known::Known;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use n2k_secure::CODE_LENGTH;
use n2k_secure::{Enrollment, Peer, Session};
use protocol::{read, send};
pub(super) use registration::Proposal;
pub use registration::RegistrationRequest;
use std::sync::mpsc;
#[cfg(any(target_os = "android", target_os = "ios", test))]
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use zeroize::Zeroizing;

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn make_code() -> Result<String> {
    // 7 * 36 fits in one byte. Reject the four excess values.
    let mut result = Zeroizing::new(String::with_capacity(CODE_LENGTH));
    while result.len() < CODE_LENGTH {
        let mut bytes = Zeroizing::new([0; 8]);
        getrandom::fill(&mut bytes[..]).map_err(|_| anyhow::anyhow!("コードを生成できない"))?;
        for b in bytes.iter().copied().filter(|&b| b < 252) {
            result.push(b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"[usize::from(b % 36)] as char);
            if result.len() == CODE_LENGTH {
                break;
            }
        }
    }

    Ok(std::mem::take(&mut *result))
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

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn qr1(id: &str, handle: &str, secret: &str, link: Link, port: u16, both: bool) -> String {
    let kind = if both {
        'A'
    } else if link == Link::Lan {
        'L'
    } else {
        'U'
    };
    let mut ips = Vec::new();
    if link == Link::Lan || both {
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
    // Avoid reallocating a partially formatted invitation.
    use std::fmt::Write as _;
    let mut code = String::with_capacity(512);
    write!(
        code,
        "N2K1:{kind}:{id}:{handle}:{secret}:{port}:{}",
        ips.join(",")
    )
    .expect("writing to a String");
    code
}

#[cfg(any(target_os = "android", target_os = "ios", test))]
pub(super) struct Invite {
    pub id: String,
    pub handle: String,
    pub secret: Secret,
    pub link: Link,
    pub both: bool,
    pub port: u16,
    pub endpoints: Vec<SocketAddrV4>,
}

#[cfg(any(target_os = "android", target_os = "ios", test))]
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
            "L" | "A" => {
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
            secret: secret.to_string().into(),
            link,
            both: *kind == "A",
            port,
            endpoints,
        })
    }
}

// Only a PC waiting for a phone's source asks the peer to send the offer.
#[derive(Serialize, Deserialize)]
enum First {
    RequestSource,
    #[serde(untagged)]
    Offer(Box<Offer>),
}

// The TCP listener / USB host stays the PC even when the phone sends Offer.
struct Route {
    host: bool,
    qr: bool,
    addr: Option<SocketAddrV4>,
    usb_key: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Offer {
    name: String,
    id: String,
    grant: String,
    label: String,
    kind: Kind,
    source: bool,
    prefer_source: bool,
    direction: Direction,
    features: Features,
}
#[derive(Serialize, Deserialize)]
struct Accept {
    name: String,
    id: String,
    // A receiver may have picked the parent again before it knew which
    // filename to expect. Only the exact previously paired item can resume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous_host: Option<String>,
    grant: String,
    mobile: bool,
    file: Option<String>,
    source: bool,
    prefer_source: bool,
    direction: Direction,
    features: Features,
}

// Only a proven invitation can supply this name. Always retain the key ID
// that was verified during the TLS handshake.
fn enrollment_peer(peer: &Peer, name: &str) -> Result<Peer> {
    n2k_secure::check_name(name)?;
    ensure!(name.chars().count() <= 32, "相手の端末名は 32 文字まで");
    Ok(Peer {
        name: name.to_owned(),
        ..peer.clone()
    })
}

#[cfg(test)]
#[test]
fn registration_requires_a_post_proof_name_and_retains_the_verified_id() -> Result<()> {
    let peer = Peer {
        id: "a".repeat(64),
        name: "previous".into(),
        code: "0000 1111 2222".into(),
    };
    for mut message in [
        serde_json::json!({"id":"h","grant":"g","label":"docs","kind":"Folder","source":true,
            "prefer_source":true,"direction":"Both","features":Features::default()}),
        serde_json::json!({"id":"g","grant":"g","mobile":true,"source":false,
            "prefer_source":true,"direction":"Both","features":Features::default()}),
    ] {
        if message.get("label").is_some() {
            assert!(serde_json::from_value::<Offer>(message.clone()).is_err());
            message["name"] = serde_json::json!("sender");
            assert_eq!(serde_json::from_value::<Offer>(message)?.name, "sender");
        } else {
            assert!(serde_json::from_value::<Accept>(message.clone()).is_err());
            message["name"] = serde_json::json!("receiver");
            assert_eq!(serde_json::from_value::<Accept>(message)?.name, "receiver");
        }
    }
    let updated = enrollment_peer(&peer, "phone")?;
    assert_eq!(updated.id, peer.id);
    assert_eq!(updated.name, "phone");
    for invalid in ["", "phone\u{202e}", &"a".repeat(33)] {
        assert!(enrollment_peer(&peer, invalid).is_err());
    }
    Ok(())
}

impl PairTarget {
    /// Only a source can request one-way transfers. Direction is encoded
    /// relative to the network listener, not to the PC or phone.
    fn direction(&self, host: bool) -> Direction {
        if self.source && self.send_only {
            if host {
                Direction::Phone
            } else {
                Direction::Pc
            }
        } else {
            Direction::Both
        }
    }

    fn agree(
        &mut self,
        host: bool,
        peer_source: bool,
        peer_direction: Direction,
        peer_features: Features,
    ) -> Result<Direction> {
        ensure!(
            self.source != peer_source,
            "両端で同じ役割が選ばれた。データを持つ端末を同期元、受け取る端末を同期先にする"
        );
        self.item.sharing.validate()?;
        peer_features.sharing.validate()?;
        Features::check_support(Some(peer_features), self.item.sharing, Link::Lan)?;
        ensure!(
            self.item.sharing.compatible(peer_features.sharing)
                && (self.item.sharing.normal() || peer_features.extensions),
            "同期の種類が一致しない。両端の N2K を更新する"
        );
        if let (Sharing::Clipboard(local), Sharing::Clipboard(peer)) =
            (self.item.sharing, peer_features.sharing)
        {
            let (request, consent) = if self.source {
                (local, peer)
            } else {
                (peer, local)
            };
            ensure!(
                consent.agreed(request) == consent,
                "相手が指定した方向と種類から選ぶ"
            );
        }
        let policy = peer_features
            .policy
            .context("相手の N2K を更新してから登録する")?;
        let remote = peer_features.one_way.unwrap_or_default();
        remote.validate()?;
        ensure!(
            !remote.active()
                || peer_source && peer_direction != Direction::Both && self.kind == Kind::Folder,
            "相手の送信条件が同期方向または種類と一致しない"
        );
        if self.source {
            ensure!(
                !self.rules.active() || peer_features.one_way.is_some(),
                "送信条件を利用するには相手の N2K を更新する"
            );
            let direction = self.direction(host);
            ensure!(!host || direction == peer_direction, "同期方向が一致しない");
            Ok(direction)
        } else {
            ensure!(
                peer_direction == Direction::Both
                    || peer_direction
                        == if host {
                            Direction::Pc
                        } else {
                            Direction::Phone
                        },
                "同期先からだけ送信する設定は無効"
            );
            self.item.set_policy(peer_features.gitignore, policy);
            self.rules = remote;
            self.keep_expired &= remote.limited();
            Ok(peer_direction)
        }
    }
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
            known: None,
            offer,
            busy: false,
            staging: None,
            destination: None,
            #[cfg(any(target_os = "android", target_os = "ios", test))]
            folder_choice: None,
            control: control.clone(),
            expires: Instant::now() + INVITE_LIFETIME,
            #[cfg(any(target_os = "android", target_os = "ios", test))]
            scans: None,
        });
        data.status.pair = view;
        self.publish();
        Ok(control)
    }

    #[cfg(all(test, not(any(target_os = "android", target_os = "ios"))))]
    pub fn offer(
        &self,
        id: &str,
        method: Method,
        direction: Direction,
        usb_id: Option<String>,
    ) -> Result<()> {
        let mut target = PairTarget::existing(self.settings().target(id)?.clone());
        target.source = direction != Direction::Pc;
        target.send_only = direction == Direction::Phone;
        self.offer_target(target, method, usb_id)
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub fn offer_target(
        &self,
        mut target: PairTarget,
        method: Method,
        usb_id: Option<String>,
    ) -> Result<()> {
        target.finalize_selection()?;
        ensure!(target.item.enabled, "一時停止を解除してから機器を追加する");
        self.invite(Some(target), method, usb_id)
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub fn receive_from_phone(&self, usb_id: Option<String>) -> Result<()> {
        self.invite(None, Method::Qr, usb_id)
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn invite(
        &self,
        target: Option<PairTarget>,
        method: Method,
        usb_id: Option<String>,
    ) -> Result<()> {
        ensure!(
            usb_id.is_none() || method == Method::Qr,
            "USB は QR で登録する"
        );
        let policy = self.settings().default_route;
        ensure!(
            if usb_id.is_some() {
                policy.usb()
            } else {
                policy.lan()
            },
            "通信設定で許可した経路を選ぶ"
        );
        let both = method == Method::Qr && policy == RoutePolicy::Auto;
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
        let secret = Secret::from(if method == Method::Code {
            make_code()?
        } else {
            random_hex(32)?
        });
        let display = match method {
            Method::Code => secret.clone(),
            Method::Qr => qr1(&self.id, &handle, &secret, link, self.port, both).into(),
        };
        let ticket = Ticket {
            target,
            handle,
            secret,
            method,
            link,
            both,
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
                legacy: false,
                expires: Instant::now() + INVITE_LIFETIME,
                tries: 0,
            },
        )?;
        Ok(())
    }

    #[cfg(all(test, not(any(target_os = "android", target_os = "ios"))))]
    pub fn join(self: &Arc<Self>, id: &str, code: String) -> Result<()> {
        let mut target = PairTarget::existing(self.settings().target(id)?.clone());
        target.source = false;
        self.join_target(Some(target), code)
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub fn join_target(
        self: &Arc<Self>,
        mut target: Option<PairTarget>,
        code: String,
    ) -> Result<()> {
        let mut code = Zeroizing::new(code);
        if let Some(t) = &mut target {
            t.finalize_selection()?;
            ensure!(t.item.enabled, "一時停止中の同期対象");
        }
        // Accept a pasted copy of the displayed code as well as plain input.
        if code.len() == CODE_LENGTH + 1 && code.as_bytes()[CODE_LENGTH / 2] == b' ' {
            code.remove(CODE_LENGTH / 2);
        }
        code.make_ascii_uppercase();
        ensure!(
            code.len() == CODE_LENGTH && code.bytes().all(|b| b.is_ascii_alphanumeric()),
            "コードは半角英数字で {CODE_LENGTH} 文字入力する"
        );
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

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn join_code(
        &self,
        target: Option<PairTarget>,
        code: Zeroizing<String>,
        control: &Control,
    ) -> Result<()> {
        if let Some(t) = &target {
            t.item.validate(&self.live_platform()?)?;
        }
        let mut found = lan::discover(self.port, false, None, &self.settings().default_route)?;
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
        let stream = control.attach(stream)?;
        let pending = n2k_secure::establish(
            stream,
            false,
            &self.platform.state,
            &self.settings().name,
            |p| p.id != self.id,
        )?;
        ensure!(
            self.inner()
                .prefs
                .permits_registration(&pending.peer().id, Some(*addr.ip())),
            "この機器の LAN 通信は許可されていない"
        );
        let enrollment = pending.request_pairing(&found[0].ticket, false)?;
        let mut session = n2k_secure::verify_code(enrollment, &code)?;
        drop(code);
        self.guest_register(&mut session, target, Some(addr), false, control)
    }

    #[cfg(all(test, not(target_os = "android")))]
    pub fn scan(self: &Arc<Self>, id: Option<String>) -> Result<()> {
        let target = id
            .map(|id| {
                let mut pending = PairTarget::existing(self.settings().target(&id)?.clone());
                pending.source = false;
                Ok::<_, anyhow::Error>(pending)
            })
            .transpose()?;
        self.scan_target(target)
    }

    #[cfg(any(target_os = "android", target_os = "ios", test))]
    pub fn scan_target(self: &Arc<Self>, mut target: Option<PairTarget>) -> Result<()> {
        if let Some(pending) = &mut target {
            pending.finalize_selection()?;
            ensure!(pending.item.enabled, "一時停止を解除してから登録する");
        }
        #[cfg(target_os = "android")]
        let held = target.as_ref().and_then(|draft| draft.hold.clone());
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
        }
        #[cfg(any(target_os = "android", target_os = "ios"))]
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
            drop(held);
            if let Err(e) = result
                && control.check().is_ok()
            {
                let msg = format!("{e:#}");
                #[cfg(any(target_os = "android", target_os = "ios"))]
                let _ = platform::scan_state(5, &msg);
                engine.fail_pair(&control, msg);
            }
        });
        Ok(())
    }

    #[cfg(any(target_os = "android", target_os = "ios", test))]
    pub fn scanned(&self, text: String) {
        let text = Zeroizing::new(text);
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

    #[cfg(any(target_os = "android", target_os = "ios", test))]
    fn read_invite(
        &self,
        target: Option<PairTarget>,
        control: &Control,
        rx: Receiver<Zeroizing<String>>,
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
            #[cfg(any(target_os = "android", target_os = "ios"))]
            platform::scan_state(2, "")?;
            Ok(std::mem::take(&mut *scan()?))
        };
        let prefs = self.settings();
        let policy = prefs.routes.get(&invite.id).unwrap_or(&prefs.default_route);
        let platform = self.live_platform()?;
        let lan = (invite.link == Link::Lan || invite.both) && policy.lan();
        let usb =
            !cfg!(target_os = "ios") && (invite.link == Link::Usb || invite.both) && policy.usb();
        ensure!(lan || usb, "この通信経路は設定で無効");
        if usb && (platform.usb || !lan) {
            ensure!(platform.usb, "USB ケーブルを接続して使用を許可する");
            #[cfg(target_os = "android")]
            {
                let pending = control.open_usb().and_then(|mut stream| {
                    if lan && platform.lan {
                        stream.first_response_timeout(Duration::from_secs(6));
                    }
                    n2k_secure::establish(stream, false, &self.platform.state, &prefs.name, |p| {
                        p.id == invite.id
                    })
                });
                match pending {
                    Ok(pending) => {
                        // After sending a one-time handle, never retry the proof
                        // over another transport.
                        let enrollment = pending.request_pairing(&invite.handle, true)?;
                        let mut session =
                            n2k_secure::confirm_qr(enrollment, &invite.secret, |_| confirm())?;
                        drop(invite.secret);
                        return self.guest_register(&mut session, target, None, true, control);
                    }
                    Err(e) if !lan || !platform.lan => return Err(e),
                    Err(_) => control.check()?,
                }
            }
        }
        ensure!(
            lan && platform.lan,
            "設定でローカルネットワークの利用を許可する"
        );
        let (pending, addr) = self.dial(
            &invite.endpoints,
            invite.port,
            &invite.id,
            prefs.wifi_only,
            control,
        )?;
        control.timeout(180)?;
        let enrollment = pending.request_pairing(&invite.handle, true)?;
        let mut session = n2k_secure::confirm_qr(enrollment, &invite.secret, |_| confirm())?;
        drop(invite.secret);
        self.guest_register(&mut session, target, Some(addr), true, control)
    }

    pub fn cancel_pair(&self) {
        let mut state = self.inner();
        if let Some(pair) = state.pair.take() {
            pair.control.cancel();
            if state.task.is_none()
                && let Some(usb) = &state.usb
            {
                usb.cancel();
            }
            #[cfg(any(target_os = "android", target_os = "ios"))]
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
            let reason = if reason.contains("close_notify") || reason.contains("os error 10060") {
                "相手との接続が途切れた。両端で登録をやり直す".into()
            } else {
                reason
            };
            state.status.pair = PairView::Failed(reason);
            self.publish();
        }
    }

    pub(super) fn expire(&self) {
        let mut data = self.inner();
        if data.prune_registrations() {
            self.publish();
        }
        let control = data
            .pair
            .as_ref()
            .filter(|p| {
                p.expires <= Instant::now()
                    || (!p.busy
                        && p.known
                            .as_ref()
                            .and_then(|k| k.review_until)
                            .is_some_and(|until| until <= Instant::now()))
            })
            .map(|p| p.control.clone());
        drop(data);
        if let Some(control) = control {
            self.fail_pair(&control, "登録の有効期限が切れた。もう一度登録する".into());
            #[cfg(any(target_os = "android", target_os = "ios"))]
            let _ = platform::scan_state(5, "登録の有効期限が切れた");
        }
    }

    pub(super) fn host_pair<S: Read + Write>(
        &self,
        session: Enrollment<S>,
        handle: &str,
        can_offer: bool,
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
                    && (ticket.both || (ticket.link == Link::Lan) == addr.is_some()),
                "無効な登録要求"
            );
            pair.busy = true;
            pair.control = control.clone();
            let ticket = ticket.clone();
            #[cfg(not(target_os = "android"))]
            if addr.is_none() {
                state.usb_host.deadline = None;
            } else if ticket.both
                && state.task.is_none()
                && let Some(usb) = &state.usb
            {
                usb.cancel();
            }
            ticket
        };
        let method = ticket.method;
        let tries = ticket.tries;
        let result = self.prove_host(session, ticket, can_offer, addr, control);
        if let Err(e) = &result {
            let mut data = self.inner();
            if let Some(pair) = data.pair.as_mut().filter(|p| p.control.same(control)) {
                if method == Method::Code
                    && e.is::<InvalidCode>()
                    && tries < 2
                    && let Some(t) = &mut pair.offer
                {
                    t.tries += 1;
                    pair.busy = false;
                    pair.control = Control::default();
                    data.status.pair = PairView::Show {
                        method: t.method,
                        value: t.display.clone(),
                        legacy: false,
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
        session: Enrollment<S>,
        ticket: Ticket,
        can_offer: bool,
        addr: Option<SocketAddrV4>,
        control: &Control,
    ) -> Result<()> {
        let mut session = match ticket.method {
            Method::Code => {
                let session =
                    n2k_secure::verify_code(session, &ticket.secret).context(InvalidCode)?;
                control.authorize()?;
                session
            }
            Method::Qr => n2k_secure::confirm_qr(session, &ticket.secret, |image| {
                control.authorize()?;
                control.timeout(180)?;
                let mut state = self.inner();
                let pair = state
                    .pair
                    .as_ref()
                    .filter(|p| p.control.same(control))
                    .context("接続を中止した")?;
                state.status.pair = PairView::Show {
                    method: Method::Qr,
                    value: image.to_owned().into(),
                    second: true,
                    legacy: false,
                    expires: pair.expires,
                    tries: 0,
                };
                self.publish();
                Ok(String::new())
            })?,
        };
        // The invitation cannot be retried once the proof succeeded.
        {
            let mut data = self.inner();
            let pair = data
                .pair
                .as_mut()
                .filter(|p| p.control.same(control))
                .context("登録が中止された")?;
            ensure!(Instant::now() < pair.expires, "登録の有効期限が切れた");
            pair.offer = None;
            data.status.pair = PairView::Joining("登録情報を確認中…".into());
            self.publish();
        }
        drop((ticket.secret, ticket.display));
        let session = &mut session;
        control.check()?;
        control.timeout(180)?;
        let route = Route {
            host: true,
            qr: ticket.method == Method::Qr,
            addr,
            usb_key: if addr.is_none() { ticket.usb_key } else { None },
        };
        if let Some(target) = ticket.target {
            return self.send_offer(session, target, route, control);
        }
        ensure!(route.qr && can_offer, "スマホの N2K を更新してから登録する");
        send(session, &First::RequestSource)?;
        let offer: Offer =
            read(session).context("スマホで「同期を始める」から同期する項目を選ぶ")?;
        self.accept_offer(session, offer, None, route, control)
    }

    fn send_offer<S: Read + Write>(
        &self,
        session: &mut Session<S>,
        mut local: PairTarget,
        route: Route,
        control: &Control,
    ) -> Result<()> {
        local.validate_selection()?;
        local.item.validate(&self.live_platform()?)?;
        let grant = random_hex(16)?;
        let name = session.local_name().to_owned();
        send(
            session,
            &Offer {
                name,
                id: local.item.id.clone(),
                grant: grant.clone(),
                // A receiving folder is a local decision, never a remote filename.
                label: if local.source {
                    local.item.label()
                } else {
                    String::new()
                },
                kind: local.kind,
                source: local.source,
                prefer_source: local.prefer_source,
                direction: local.direction(route.host),
                features: local
                    .item
                    .features(self.inner().prefs.instant)
                    .with_rules(local.rules),
            },
        )?;
        {
            let mut data = self.inner();
            control.check()?;
            data.status.pair = PairView::Joining(if local.source {
                "相手の保存先を確認中…".into()
            } else {
                "相手の登録を確認中…".into()
            });
            self.publish();
        }
        let guest: Accept =
            read(session).context("相手の登録を確認できない。同じ版の N2K でやり直す")?;
        let peer = enrollment_peer(session.peer(), &guest.name)?;
        ensure!(
            guest.mobile == (route.host && route.qr),
            "登録方法と接続した機器の種類が一致しない"
        );
        ensure!(
            is_hex(&guest.id, 32)
                && guest.grant == grant
                && (local.kind == Kind::File) == guest.file.is_some(),
            "相手の登録内容が不正"
        );
        if let Some(id) = &guest.previous_host {
            let previous = self.settings().target(id)?.clone();
            ensure!(
                local.is_new()
                    && !local.source
                    && local.kind == Kind::File
                    && previous.scope == local.item.scope
                    && previous.profile.selected.is_some()
                    && previous.profile.selected == guest.file
                    && previous
                        .binding(&peer.id)
                        .is_some_and(|b| b.remote == guest.id),
                "このファイルは別の場所に登録済み。項目の詳細から保存先を変更する"
            );
            local = PairTarget::existing(previous);
            local.source = false;
            local.item.validate(&self.live_platform()?)?;
        }
        let direction = local.agree(route.host, guest.source, guest.direction, guest.features)?;
        ensure!(
            !local.source
                || (guest.prefer_source == local.prefer_source && direction == guest.direction),
            "同期方向または初回の優先設定が一致しない"
        );
        if let Some(file) = &guest.file {
            local.item.limit_to(file)?;
        }
        if !local.source {
            self.confirm_rules(&mut local, &peer, control)?;
        }
        let addr = route.addr;
        let binding = Binding {
            peer: peer.id.clone(),
            name: peer.name.clone(),
            mobile: guest.mobile,
            via: None,
            peer_root: None,
            host: route.host,
            source: Some(local.source),
            rules: local.rules,
            keep_expired: local.keep_expired,
            range_revision: Default::default(),
            prefer_source: guest.prefer_source,
            remote: guest.id,
            grant,
            direction,
            link: if addr.is_some() { Link::Lan } else { Link::Usb },
            address: addr.map(|a| a.ip().to_string()).unwrap_or_default(),
            port: if route.host {
                self.port
            } else {
                addr.map(|a| a.port()).unwrap_or(self.port)
            },
            usb_key: route.usb_key,
            remote_features: Some(guest.features),
            excluded: false,
            enabled: true,
            last: None,
        };
        let pending = self.stage_registration(control, &local.item, binding, local.previous)?;
        send(session, &guest.grant)?;
        session.finish()?;
        self.registered(control, pending, &peer)
    }

    fn guest_register<S: Read + Write>(
        &self,
        session: &mut Session<S>,
        target: Option<PairTarget>,
        addr: Option<SocketAddrV4>,
        mobile: bool,
        control: &Control,
    ) -> Result<()> {
        control.timeout(180)?;
        let route = Route {
            host: false,
            qr: mobile,
            addr,
            usb_key: None,
        };
        match read(session).context("接続先の N2K を更新して登録し直す")? {
            First::RequestSource => {
                ensure!(mobile, "スマホ以外からの登録要求");
                let source = target
                    .filter(|t| t.source)
                    .context("両方が受信待ち。スマホの「同期を始める」から対象を選ぶ")?;
                #[cfg(any(target_os = "android", target_os = "ios"))]
                platform::scan_state(7, "")?;
                self.send_offer(session, source, route, control)
            }
            First::Offer(offer) => self.accept_offer(session, *offer, target, route, control),
        }
    }

    fn accept_offer<S: Read + Write>(
        &self,
        session: &mut Session<S>,
        offer: Offer,
        target: Option<PairTarget>,
        route: Route,
        control: &Control,
    ) -> Result<()> {
        let peer = enrollment_peer(session.peer(), &offer.name)?;
        ensure!(
            is_hex(&offer.id, 32) && is_hex(&offer.grant, 32) && offer.label.len() <= 1024,
            "相手の登録内容が不正"
        );
        ensure!(
            offer.source || target.as_ref().is_some_and(|t| t.source),
            "同期元でファイルかフォルダーを指定する"
        );
        offer.features.sharing.validate()?;
        Features::check_support(
            Some(offer.features),
            offer.features.sharing,
            if route.addr.is_some() {
                Link::Lan
            } else {
                Link::Usb
            },
        )?;
        ensure!(
            offer.features.sharing.normal()
                || (offer.source
                    && offer.features.extensions
                    && !offer.features.one_way.is_some_and(|r| r.active())
                    && offer.features.sharing.is_clipboard()
                        == (offer.direction == Direction::Both)),
            "相手の共有設定が不正"
        );
        if offer.kind == Kind::File && offer.source {
            n2k_sync::validate_file_name(&offer.label)?;
        }
        if let Some(chosen) = &target {
            ensure!(
                offer.kind == chosen.kind,
                "相手と同期対象の種類が異なる。ファイルかフォルダーかを確認する"
            );
        }
        // Re-scanning an existing pair should never create a second inbox
        // or silently move a grant from a different local location.
        let existing = self
            .settings()
            .targets
            .into_iter()
            .find(|t| t.binding(&peer.id).is_some_and(|b| b.remote == offer.id));
        let mut inbox = NewInbox::default();
        if let Some(pair) = self.inner().pair.as_ref()
            && pair.known.is_some()
        {
            ensure!(
                existing.is_none(),
                "この機器には登録済み。項目の設定を確認する"
            );
        }
        let ask = target.is_none() && existing.is_none();
        let mut local = match (existing, target) {
            (Some(previous), Some(chosen)) if previous.id != chosen.item.id => {
                // Only an exact re-scan of the same single-file link may
                // claim an existing selection through the folder picker.
                ensure!(
                    chosen.is_new()
                        && !chosen.source
                        && previous.scope == chosen.item.scope
                        && offer.kind == Kind::File
                        && previous.profile.selected.as_deref() == Some(offer.label.as_str()),
                    "この PC の同期先は別の項目に登録済み。項目の詳細から保存先を変更する"
                );
                let mut pending = PairTarget::existing(previous);
                pending.source = false;
                pending
            }
            (_, Some(chosen)) => chosen,
            (Some(previous), None) => {
                let mut pending = PairTarget::existing(previous);
                pending.source = false;
                pending
            }
            (None, None) => self.destination(&offer, &peer, route.host, control, &mut inbox)?,
        };
        local.validate_selection()?;
        ensure!(offer.kind == local.kind, "登録済みの項目と種類が異なる");
        let direction = local.agree(route.host, offer.source, offer.direction, offer.features)?;
        if !ask && !local.source {
            self.confirm_rules(&mut local, &peer, control)?;
        }
        let prefer_source = if local.source {
            local.prefer_source
        } else {
            offer.prefer_source
        };
        let PairTarget {
            item: mut target,
            previous,
            source,
            rules,
            keep_expired,
            #[cfg(target_os = "android")]
                hold: _hold,
            ..
        } = local;
        target.validate(&self.live_platform()?)?;
        ensure!(target.enabled, "同期対象が一時停止中");
        let previous_host = if source && offer.kind == Kind::File {
            target
                .binding(&peer.id)
                .filter(|b| b.remote != offer.id)
                .map(|b| b.remote.clone())
        } else {
            None
        };
        let remote = previous_host.as_ref().unwrap_or(&offer.id).clone();
        check_mapping(&target, &peer.id, &remote)?;
        if offer.kind == Kind::File && offer.source {
            target.limit_to(&offer.label)?;
        }
        control.check()?;
        let accept = Accept {
            name: session.local_name().to_owned(),
            id: target.id.clone(),
            previous_host,
            grant: offer.grant.clone(),
            mobile: !route.host && route.qr,
            source,
            prefer_source,
            direction,
            file: (!target.directory()).then(|| target.label()),
            features: target
                .features(self.inner().prefs.instant)
                .with_rules(if source { rules } else { Default::default() }),
        };
        let addr = route.addr;
        let binding = Binding {
            peer: peer.id.clone(),
            name: peer.name.clone(),
            mobile: route.host && route.qr,
            via: None,
            peer_root: None,
            host: route.host,
            source: Some(source),
            rules,
            keep_expired,
            range_revision: Default::default(),
            prefer_source,
            remote,
            grant: offer.grant,
            direction,
            link: if addr.is_some() { Link::Lan } else { Link::Usb },
            address: addr.map(|a| a.ip().to_string()).unwrap_or_default(),
            port: if route.host {
                self.port
            } else {
                addr.map(|a| a.port()).unwrap_or(self.port)
            },
            usb_key: route.usb_key,
            remote_features: Some(offer.features),
            excluded: false,
            enabled: true,
            last: None,
        };
        let pending = self.stage_registration(control, &target, binding, previous)?;
        send(session, &accept)?;
        let receipt: String = read(session)?;
        ensure!(receipt == accept.grant, "相手の登録が完了していない");
        session.finish()?;
        self.registered(control, pending, &peer)?;
        inbox.0 = None;
        Ok(())
    }

    /// The picker is asynchronous, including when Android recreated the view.
    /// Its result belongs only to the authenticated invitation that opened it.
    pub fn choose_destination(&self, expires: Instant, choice: SaveTo, keep_expired: bool) {
        let mut data = self.inner();
        if let Some(tx) = data
            .pair
            .as_mut()
            .filter(|p| p.expires == expires && expires > Instant::now())
            .and_then(|p| p.destination.take())
        {
            data.status.pair = PairView::Joining("保存先を確認中…".into());
            self.publish();
            // Releasing an unused Android grant can take the engine lock.
            drop(data);
            let _ = tx.try_send((choice, keep_expired));
        }
    }

    fn ask_destination(
        &self,
        control: &Control,
        view: impl FnOnce(Instant) -> PairView,
    ) -> Result<(SaveTo, bool)> {
        let (tx, rx) = mpsc::sync_channel(1);
        {
            let mut state = self.inner();
            let pair = state
                .pair
                .as_mut()
                .filter(|p| p.control.same(control) && p.expires > Instant::now())
                .context("登録が中止された")?;
            control.check()?;
            pair.destination = Some(tx);
            state.status.pair = view(pair.expires);
            self.publish();
        }
        #[cfg(any(target_os = "android", target_os = "ios"))]
        platform::scan_state(7, "")?;
        let result = rx.recv().context("保存先の選択を中止した")?;
        control.check()?;
        Ok(result)
    }

    fn destination(
        &self,
        offer: &Offer,
        peer: &Peer,
        host: bool,
        control: &Control,
        _inbox: &mut NewInbox,
    ) -> Result<PairTarget> {
        let rules = offer.features.one_way.unwrap_or_default();
        rules.validate()?;
        let both = offer.direction == Direction::Both;
        ensure!(
            offer.source
                && offer.features.policy.is_some()
                && (both
                    || offer.direction
                        == if host {
                            Direction::Pc
                        } else {
                            Direction::Phone
                        })
                && (!rules.active() || !both && offer.kind == Kind::Folder),
            "同期元の設定を確認できない。両端の N2K を更新する"
        );
        if let Sharing::Clipboard(request) = offer.features.sharing {
            ensure!(
                offer.kind == Kind::Folder && both && !offer.features.gitignore,
                "クリップボードの登録内容が不正"
            );
            let mut clip = Clipboard {
                send: request.receive,
                receive: request.send,
                kinds: request.kinds,
                ..Clipboard::default()
            };
            let (choice, _) = self.ask_destination(control, |expires| PairView::Destination {
                label: "クリップボード".into(),
                kind: Kind::Folder,
                peer: peer.name.clone(),
                both: true,
                rules: Default::default(),
                keep_expired: false,
                fixed: Some("クリップボード".into()),
                expires,
                sharing: Sharing::Clipboard(clip),
            })?;
            match choice {
                SaveTo::Clipboard(options) => {
                    options.validate()?;
                    clip = options;
                }
                #[cfg(test)]
                SaveTo::Fixed => {}
                _ => bail!("クリップボードの許可が必要"),
            }
            return Ok(PairTarget::new(Target::clipboard(&self.platform, clip)?));
        }
        let (choice, keep) = self.ask_destination(control, |expires| PairView::Destination {
            sharing: offer.features.sharing,
            label: offer.label.clone(),
            kind: offer.kind,
            peer: peer.name.clone(),
            both,
            rules,
            keep_expired: false,
            fixed: None,
            expires,
        })?;
        let mut local = match choice {
            SaveTo::Folder {
                profile,
                #[cfg(target_os = "android")]
                hold,
            } => {
                #[cfg(target_os = "android")]
                let profile = {
                    let mut profile = profile;
                    let uri = profile.tree_uri.as_deref().context("保存先の許可が必要")?;
                    profile.root = platform::tree_label(uri)?.into();
                    profile
                };
                #[allow(unused_mut)]
                let mut target = self.prepare(profile, offer.kind, false)?;
                #[cfg(target_os = "android")]
                {
                    target.hold = hold;
                }
                target
            }
            #[cfg(any(target_os = "android", target_os = "ios", test))]
            SaveTo::Inbox {
                #[cfg(target_os = "android")]
                hold,
            } => {
                #[cfg(target_os = "android")]
                if let Some(grant) = hold {
                    platform::prepare_inbox(&grant.0)?;
                }
                self.inbox_target(offer, &peer.name, control, _inbox)?
            }
            SaveTo::Fixed | SaveTo::Clipboard(_) => bail!("登録済みの保存先がない"),
        };
        if local.is_new() {
            local.item.sharing = offer.features.sharing;
        }
        ensure!(
            local.item.sharing.compatible(offer.features.sharing),
            "ほかの種類の同期が使用中"
        );
        local.keep_expired = keep && rules.limited();
        Ok(local)
    }

    // An explicitly selected target already has a destination. Only a new
    // restriction or deletion policy needs a decision from this receiver.
    fn confirm_rules(&self, local: &mut PairTarget, peer: &Peer, control: &Control) -> Result<()> {
        if !local.rules.active() {
            return Ok(());
        }
        let previous = local
            .item
            .binding(&peer.id)
            .filter(|d| d.source == Some(false));
        let keep_expired = previous.is_some_and(|d| d.keep_expired) && local.rules.limited();
        if previous.is_some_and(|d| d.rules == local.rules) {
            local.keep_expired = keep_expired;
            return Ok(());
        }
        let (choice, keep) = self.ask_destination(control, |expires| PairView::Destination {
            sharing: local.item.sharing,
            label: local.item.label(),
            kind: local.kind,
            peer: peer.name.clone(),
            both: false,
            rules: local.rules,
            keep_expired,
            fixed: Some(local.item.profile.root.display().to_string()),
            expires,
        })?;
        ensure!(
            matches!(choice, SaveTo::Fixed),
            "登録済みの保存先は変更できない"
        );
        local.keep_expired = keep && local.rules.limited();
        Ok(())
    }

    #[cfg(any(target_os = "android", target_os = "ios", test))]
    pub fn choose_existing(&self, expires: Instant, reuse: bool) {
        let mut data = self.inner();
        if let Some(tx) = data
            .pair
            .as_mut()
            .filter(|p| p.expires == expires && expires > Instant::now())
            .and_then(|p| p.folder_choice.take())
        {
            data.status.pair = PairView::Joining("保存先を確認中…".into());
            let _ = tx.try_send(reuse);
            self.publish();
        }
    }

    #[cfg(any(target_os = "android", target_os = "ios", test))]
    fn ask_reuse(&self, name: &str, peer: &str, control: &Control) -> Result<bool> {
        let (tx, rx) = mpsc::sync_channel(1);
        {
            let mut state = self.inner();
            let pair = state
                .pair
                .as_mut()
                .filter(|p| p.control.same(control))
                .context("登録が中止された")?;
            control.check()?;
            pair.folder_choice = Some(tx);
            state.status.pair = PairView::ExistingFolder {
                name: name.to_owned(),
                peer: peer.to_owned(),
                expires: pair.expires,
            };
            self.publish();
        }
        #[cfg(any(target_os = "android", target_os = "ios"))]
        platform::scan_state(7, "")?;
        let reuse = rx.recv().context("保存先の確認を中止した")?;
        control.check()?;
        Ok(reuse)
    }

    #[cfg(any(target_os = "android", target_os = "ios", test))]
    fn inbox_target(
        &self,
        offer: &Offer,
        peer: &str,
        control: &Control,
        created: &mut NewInbox,
    ) -> Result<PairTarget> {
        n2k_sync::validate_file_name(&offer.label)?;
        let platform = self.live_platform()?;
        ensure!(platform.inbox.is_absolute(), "保存場所が未設定");
        let mut profile = Profile::new(&platform);
        let folder = (offer.kind == Kind::Folder).then_some(offer.label.as_str());
        for t in &self.settings().targets {
            ensure!(
                !t.contains_folder(&platform.inbox)?,
                "N2K 全体が別の同期対象になっている。保存先を変更する"
            );
        }
        #[cfg(target_os = "android")]
        {
            let _ = created;
            let reuse = if let Some(name) = folder
                && platform::inbox_exists(name)?
            {
                self.ask_reuse(name, peer, control)?
            } else {
                false
            };
            control.check()?;
            let uri = platform::inbox_uri(folder, reuse)?;
            profile.root = platform::tree_label(&uri)?.into();
            profile.tree_uri = Some(uri);
        }
        #[cfg(not(target_os = "android"))]
        {
            // An iOS default inbox is native and isolated from the private state directory.
            profile.root = platform.inbox.clone();
            if let Some(name) = folder {
                let first = platform.inbox.join(name);
                let reuse = first.is_dir() && self.ask_reuse(name, peer, control)?;
                control.check()?;
                if reuse {
                    profile.root = first;
                } else {
                    for i in 1..=1000 {
                        let path = if i == 1 {
                            first.clone()
                        } else {
                            platform.inbox.join(format!("{name} ({i})"))
                        };
                        match std::fs::create_dir(&path) {
                            Ok(()) => {
                                created.0 = Some(path.clone());
                                profile.root = path;
                                break;
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
                            Err(e) => return Err(e.into()),
                        }
                    }
                    ensure!(created.0.is_some(), "保存先に同名の項目が多すぎる");
                }
            }
        }
        self.prepare(profile, offer.kind, false)
    }

    fn stage_registration(
        &self,
        control: &Control,
        target: &Target,
        binding: Binding,
        previous: Option<(bool, SyncPolicy)>,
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
        Features::check_support(binding.remote_features, target.sharing, binding.link)?;
        if let Some(k) = state.pair.as_ref().and_then(|p| p.known.as_ref()) {
            ensure!(
                k.authorized(&state.prefs) && binding.peer == k.binding.peer,
                "機器の登録が変更された"
            );
        }
        let before = state.prefs.clone();
        drop(state);
        let mut prefs = before.clone();
        let legacy = prefs
            .targets
            .iter()
            .any(|t| t.binding(&binding.peer).is_some());
        if !legacy && binding.remote_features.is_some_and(|f| f.extensions) {
            prefs
                .routes
                .entry(binding.peer.clone())
                .or_insert_with(|| prefs.default_route.clone());
        }
        ensure!(
            prefs.permits(
                &binding,
                if binding.link == Link::Lan {
                    Some(binding.address.parse()?)
                } else {
                    None
                }
            ) || (cfg!(test) && binding.link == Link::Usb && prefs.route(&binding).usb()),
            "選択した経路は許可されていない"
        );
        // The final file restriction is now known. Re-check even for a
        // previously added item, including one loaded from older settings.
        prefs.check_destination(target, previous.map(|_| target.id.as_str()))?;
        target.validate_destination_file()?;
        if previous.is_none() {
            prefs.targets.push(target.clone());
        }
        let current = prefs.target_mut(&target.id)?;
        ensure!(
            current.enabled
                && current.sharing == target.sharing
                && current.scope == target.scope
                && previous.is_none_or(|old| old == (current.gitignore, current.policy()))
                && (current.profile.selected.is_none()
                    || current.profile.selected == target.profile.selected),
            "同期対象の設定が変わった"
        );
        check_mapping(current, &binding.peer, &binding.remote)?;
        if binding.source == Some(false) {
            // A new QR or code must not roll back a revision already received
            // from the same owner over a different route.
            target
                .policy()
                .version
                .check_against(current.policy().version)?;
        }
        if let Some(owner) = current.upstream().filter(|b| b.peer != binding.peer) {
            ensure!(
                binding.source == Some(true),
                "この項目は既に「{}」の設定を使用中。この端末のデータを使って新しい機器を追加する",
                owner.name
            );
            ensure!(
                current.gitignore == target.gitignore && current.policy() == target.policy(),
                "除外設定は「{}」で変更する",
                owner.name
            );
        }
        current.set_policy(target.gitignore, target.policy());
        if let Some(name) = &target.profile.selected {
            current.limit_to(name)?;
        }
        direct::replace_registration(current, &binding);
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
            data.pair
                .as_ref()
                .is_some_and(|p| p.control.same(control) && p.expires > Instant::now()),
            "登録を中止したか、有効期限が切れた"
        );
        control.check()?;
        let Registration {
            id,
            before,
            next,
            staged,
        } = pending;
        if let Some(k) = data.pair.as_ref().and_then(|p| p.known.as_ref()) {
            ensure!(k.authorized(&data.prefs), "機器の登録が変更された");
        }
        let updated = next.target(&id)?;
        let filter_changed = before
            .target(&id)
            .is_ok_and(|t| t.gitignore != updated.gitignore || t.policy() != updated.policy());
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
            if let Some(policy) = next.routes.get(&peer.id) {
                prefs
                    .routes
                    .entry(peer.id.clone())
                    .or_insert_with(|| policy.clone());
            }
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
        #[cfg(any(target_os = "android", target_os = "ios"))]
        let _ = platform::scan_state(4, &peer.name);
        Ok(())
    }
}
