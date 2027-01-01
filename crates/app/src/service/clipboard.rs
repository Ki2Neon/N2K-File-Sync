//! Clipboard ownership is volatile. The only queue is the latest change
//! per connected peer. No offline history, device-wide implicit consent,
//! network filenames in UI, or clipboard bytes in settings and diagnostics.
use super::*;
use crate::data::{FILES, FOLDERS, MEDIA, TEXT};
use n2k_secure::Session;
use n2k_sync::archive::Archive;
use protocol::{read, send};
use std::{
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use tempfile::TempDir;
use zeroize::Zeroizing;

const MAX_TEXT: u64 = 8 * 1024 * 1024;
const CONFIRM: Duration = Duration::from_secs(90);
const CACHE_TTL: Duration = Duration::from_secs(24 * 3600);
const CACHE_COUNT: usize = 4;

// The OS may still hold file paths from a previous process. Account for
// those directories without restoring any clipboard content or metadata.
pub(super) enum CacheDir {
    Live { _owner: Arc<TempDir> },
    Prior(PathBuf),
}

impl Drop for CacheDir {
    fn drop(&mut self) {
        if let Self::Prior(path) = self {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

fn prior_cache(cache: &Path) -> Vec<(Instant, CacheDir)> {
    let mut dirs = Vec::new();
    if let Ok(entries) = std::fs::read_dir(cache) {
        let now = Instant::now();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(suffix) = name.to_str().and_then(|s| s.strip_prefix("n2k-clip-")) else {
                continue;
            };
            if suffix.len() != 16
                || !suffix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                || !entry.file_type().is_ok_and(|t| t.is_dir())
            {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let age = metadata
                .created()
                .or_else(|_| metadata.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .unwrap_or_default();
            if let Some(ttl) = CACHE_TTL.checked_sub(age) {
                dirs.push((now + ttl, CacheDir::Prior(entry.path())));
            } else {
                drop(CacheDir::Prior(entry.path()));
            }
        }
    }
    dirs.sort_by_key(|(expiry, _)| *expiry);
    dirs
}

#[cfg_attr(any(target_os = "linux", target_os = "macos"), derive(Clone))]
pub(crate) enum Data {
    Text(Secret),
    Paths(Vec<PathBuf>, Option<Arc<TempDir>>),
    Sensitive,
}

#[derive(Clone)]
pub struct Approval {
    pub token: String,
    pub peer: String,
    pub sending: bool,
    pub bytes: u64,
    pub count: u32,
    pub expires: Instant,
    answer: i8,
}

#[derive(Clone, Debug)]
pub struct Receipt {
    pub target: String,
    pub serial: u64,
    /// A zero count denotes text. No content or filenames in status.
    pub files: usize,
    pub has_folders: bool,
}

impl Receipt {
    fn new(target: &str, serial: u64, event: &Data) -> Self {
        let (files, has_folders) = match event {
            Data::Paths(paths, _) => (paths.len(), paths.iter().any(|p| p.is_dir())),
            _ => (0, false),
        };
        Self {
            target: target.to_owned(),
            serial,
            files,
            has_folders,
        }
    }

    #[cfg(windows)]
    fn message(&self) -> String {
        if self.files == 0 {
            "テキストをコピーした".into()
        } else if self.has_folders {
            format!("フォルダーを含む {} 項目をコピーした", self.files)
        } else {
            format!("{} 項目をコピーした", self.files)
        }
    }
}

#[derive(Clone, Copy)]
pub struct Notice {
    pub message: &'static str,
    pub since: Instant,
}

struct Pending {
    at: SystemTime,
    queued: Instant,
    data: Arc<Data>,
}

#[derive(Default)]
pub(super) struct Clips {
    pending: HashMap<Key, Pending>,
    connected: HashMap<Key, (SystemTime, Instant)>,
    version: u64,
    last: Option<SystemTime>,
    // Only the current connected grant can perform a delayed automatic write.
    #[cfg(any(test, target_os = "android", target_os = "ios", target_os = "linux", target_os = "macos"))]
    delivery: Option<(Key, u64, Instant)>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    desktop: Option<(u64, Data)>,
    retained: Vec<(Instant, CacheDir)>,
    #[cfg(test)]
    pub(super) received: Option<Data>,
}

impl Clips {
    pub(super) fn clear(&mut self) {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        { self.desktop = None; }
        self.pending.clear();
        self.connected.clear();
        #[cfg(any(test, target_os = "android", target_os = "ios", target_os = "linux", target_os = "macos"))]
        {
            self.delivery = None;
        }
    }

    // A response for a folder is not evidence that clipboard sharing was
    // running. Use the particular clipboard grant on both transports.
    pub(super) fn connected(&mut self, key: Key) {
        let now = Instant::now();
        if let Some((_, seen)) = self.connected.get_mut(&key)
            && now.duration_since(*seen) < presence::TTL
        {
            *seen = now;
        } else {
            self.pending.remove(&key);
            self.connected.insert(key, (SystemTime::now(), now));
        }
    }

    pub(super) fn discard(&mut self, id: &str, peer: Option<&str>) {
        #[cfg(any(test, target_os = "android", target_os = "ios", target_os = "linux", target_os = "macos"))]
        if self
            .delivery
            .as_ref()
            .is_some_and(|((t, p), _, _)| t == id && peer.is_none_or(|id| id == p))
        {
            self.delivery = None;
        }
        self.connected
            .retain(|(t, p), _| t != id || peer.is_some_and(|id| id != p));
        self.pending
            .retain(|(t, p), _| t != id || peer.is_some_and(|id| id != p));
    }

    pub(super) fn evict(&mut self, now: Instant) -> Vec<(Instant, CacheDir)> {
        let expired = self.retained.partition_point(|(at, _)| *at <= now);
        let excess = self.retained.len().saturating_sub(CACHE_COUNT);
        self.retained.drain(..expired.max(excess)).collect()
    }

    pub(super) fn expire(&mut self, status: &mut Status) -> bool {
        self.connected.retain(|(id, p), (_, at)| {
            status
                .active
                .as_ref()
                .is_some_and(|a| a.target == *id && a.peer == *p)
                || status.item_online(id, p).is_some() && at.elapsed() < presence::TTL
        });
        #[cfg(any(test, target_os = "android", target_os = "ios", target_os = "linux", target_os = "macos"))]
        if self.delivery.as_ref().is_some_and(|(key, _, at)| {
            !self.connected.contains_key(key) || at.elapsed() > SECOND * 120
        }) {
            self.delivery = None;
        }
        self.pending
            .retain(|k, v| self.connected.contains_key(k) && v.queued.elapsed() < presence::TTL);
        let expired = status.receipt.as_ref().is_some_and(|r| {
            if r.files > 0 {
                self.retained.is_empty()
            } else {
                #[cfg(any(test, target_os = "android", target_os = "ios", target_os = "linux", target_os = "macos"))]
                {
                    self.delivery.is_none()
                }
                #[cfg(not(any(test, target_os = "android", target_os = "ios", target_os = "linux", target_os = "macos")))]
                {
                    true
                }
            }
        });
        if expired {
            status.receipt = None;
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if status.receipt.is_none() {
            self.desktop = None;
        }
        if status
            .clip_notice
            .is_some_and(|n| n.since.elapsed() > SECOND * 10)
        {
            status.clip_notice = None;
            return true;
        }
        expired
    }
}

fn media(path: &str) -> bool {
    let Some((_, ext)) = path.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "jpe"
            | "heic"
            | "heif"
            | "webp"
            | "gif"
            | "bmp"
            | "tif"
            | "tiff"
            | "avif"
            | "dng"
            | "raw"
            | "mp4"
            | "webm"
            | "avi"
            | "mov"
            | "mkv"
            | "m4v"
            | "3gp"
            | "mts"
            | "m2ts"
            | "mpg"
            | "mpeg"
            | "wmv"
            | "mp3"
            | "wav"
            | "flac"
            | "ogg"
            | "aac"
            | "m4a"
            | "alac"
            | "opus"
            | "wma"
            | "aiff"
            | "amr"
    )
}

pub(crate) fn included(mask: u8, path: &str, dir: bool) -> bool {
    if dir {
        return mask & FOLDERS != 0;
    }
    if path.contains('/') && mask & FOLDERS == 0 {
        return false;
    }
    mask & (if media(path) { MEDIA } else { FILES }) != 0
}

fn millis(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

#[derive(Serialize, Deserialize)]
enum Kind {
    Text,
    Files,
}

#[derive(Serialize, Deserialize)]
struct Offer {
    kind: Kind,
    size: copy::Size,
    copied: u64,
}

enum Outgoing {
    Text(Secret),
    Files(copy::Batch, Arc<Data>),
}

impl Outgoing {
    fn offer(&self, copied: u64) -> Offer {
        let (kind, size) = match self {
            Self::Text(s) => (
                Kind::Text,
                copy::Size {
                    bytes: s.len() as u64,
                    entries: 1,
                },
            ),
            Self::Files(batch, _) => (Kind::Files, batch.size),
        };
        Offer { kind, size, copied }
    }
}

impl Inner {
    fn clip_peers(&self) -> impl Iterator<Item = (Key, Clipboard, SystemTime)> + '_ {
        self.prefs.targets.iter().filter_map(|target| {
            let Sharing::Clipboard(c) = target.sharing else {
                return None;
            };
            let b = target.devices.first()?;
            // Avoid reading formats the peer opted out of. The peer's
            // live settings are checked again before any data is sent.
            let c = c.last_agreement(b)?;
            let key = (target.id.clone(), b.peer.clone());
            let &(since, last) = self.clips.connected.get(&key)?;
            (self.prefs.resident
                && target.enabled
                && c.send
                && b.available()
                && last.elapsed() < presence::TTL
                && self.status.item_online(&target.id, &b.peer).is_some())
            .then_some((key, c, since))
        })
    }
}

impl Engine {
    pub(super) fn start_clipboard(self: &Arc<Self>) {
        if !cfg!(test) {
            if let Ok(cache) = platform::clip_cache(&self.platform) {
                let prior = prior_cache(&cache);
                let mut data = self.inner();
                data.clips.retained = prior;
                let excess = data.clips.evict(Instant::now());
                drop(data);
                drop(excess);
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            platform::monitor_clipboard(Arc::downgrade(self));
        }
    }

    #[cfg(any(test, target_os = "android", target_os = "ios"))]
    pub(crate) fn clip_since(&self) -> u64 {
        self.inner()
            .clip_peers()
            .map(|(_, _, since)| millis(since))
            .min()
            .unwrap_or_default()
    }

    #[cfg(any(test, target_os = "android", target_os = "ios", target_os = "linux", target_os = "macos"))]
    pub(crate) fn current_clip(&self, serial: u64) -> bool {
        let data = self.inner();
        data.prefs.resident
            && data
                .clips
                .delivery
                .as_ref()
                .is_some_and(|(key, expected, at)| {
                    *expected == serial
                        && at.elapsed() < SECOND * 120
                        && data.clips.connected.contains_key(key)
                        && data.status.item_online(&key.0, &key.1).is_some()
                        && data.prefs.target(&key.0).is_ok_and(|t| {
                            t.enabled
                                && matches!(t.sharing,Sharing::Clipboard(c) if c.receive)
                                && t.binding(&key.1).is_some_and(Binding::available)
                        })
                })
    }

    /// Explicit user actions can still use a retained receipt after the
    /// transfer has disconnected, but not after a stop, revocation or replacement.
    #[cfg(any(test, target_os = "android", target_os = "ios", target_os = "linux", target_os = "macos"))]
    pub(crate) fn retained_clip(&self, serial: u64) -> bool {
        let data = self.inner();
        data.prefs.resident
            && data.status.receipt.as_ref().is_some_and(|r| {
                r.serial == serial
                    && data.prefs.target(&r.target).is_ok_and(|t| {
                        t.enabled
                            && matches!(t.sharing, Sharing::Clipboard(c) if c.receive)
                            && t.devices.iter().any(Binding::available)
                    })
                    && (r.files > 0
                        || data
                            .clips
                            .delivery
                            .as_ref()
                            .is_some_and(|(_, n, at)| *n == serial && at.elapsed() < SECOND * 120))
            })
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn desktop_clip(&self, serial: u64, automatic: bool) -> Option<Data> {
        let valid = if automatic { self.current_clip(serial) } else { self.retained_clip(serial) };
        if !valid { return None; }
        let inner = self.inner();
        inner.status.receipt.as_ref().filter(|r| r.serial == serial)?;
        inner.clips.desktop.as_ref().filter(|(id, _)| *id == serial).map(|(_, data)| data.clone())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn desktop_receipt(&self) -> Option<(u64, bool)> {
        let data = self.inner();
        Some((data.status.receipt.as_ref()?.serial, data.prefs.auto_copy))
    }

    pub(crate) fn clip_mask(&self) -> u8 {
        self.inner()
            .clip_peers()
            .fold(0, |mask, (_, c, _)| mask | c.kinds)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn target_clip_mask(&self, target: &str) -> u8 {
        self.inner().clip_peers()
            .find(|((id, _), _, _)| id == target)
            .map_or(0, |(_, c, _)| c.kinds)
    }

    pub(crate) fn notify_os(&self, kind: NoticeKind, message: &str) {
        if !cfg!(test) && (message.is_empty() || self.inner().prefs.notifications.enabled(kind)) {
            platform::notice(kind, message);
        }
    }

    pub(crate) fn clip_notice(&self, message: &'static str) {
        self.clip_feedback(NoticeKind::Error, message);
    }

    fn clip_feedback(&self, kind: NoticeKind, message: &'static str) {
        self.inner().status.clip_notice = Some(Notice {
            message,
            since: Instant::now(),
        });
        self.publish();
        self.notify_os(kind, message);
    }

    pub(crate) fn clip_changed(&self, at: SystemTime) {
        let mut data = self.inner();
        if data.clips.last.is_some_and(|t| at < t)
            || at
                .duration_since(SystemTime::now())
                .is_ok_and(|d| d > SECOND * 2)
        {
            return;
        }
        data.clips.version = data.clips.version.wrapping_add(1);
        data.clips.last = Some(at);
        #[cfg(any(test, target_os = "android", target_os = "ios", target_os = "linux", target_os = "macos"))]
        {
            data.clips.delivery = None;
        }
        data.clips.pending.clear();
        // A changed clipboard invalidates outstanding approvals and reads.
        if let Some(((id, _), ctl)) = &data.task
            && data
                .prefs
                .target(id)
                .is_ok_and(|t| t.sharing.is_clipboard())
        {
            ctl.cancel();
        }
    }

    pub(crate) fn capture(&self, at: SystemTime, event: Data) {
        self.capture_for(at, event, None);
    }

    pub(crate) fn capture_for(&self, at: SystemTime, event: Data, target: Option<&str>) {
        if self.inner().clips.last != Some(at) {
            self.clip_changed(at);
        }
        let event = Arc::new(event);
        let data = self.inner();
        if data.clips.last != Some(at) {
            return;
        }
        let peers: Vec<_> = data
            .clip_peers()
            .filter(|((id, _), _, _)| target.is_none_or(|target| target == id))
            .filter(|(_, _, since)| millis(at) >= millis(*since))
            .collect();
        if peers.is_empty() {
            return;
        }
        let version = data.clips.version;
        drop(data);
        let mut suppressed = false;
        let mut blocked = HashMap::new();
        let mut ready = Vec::new();
        for (key, c, _) in peers {
            match &*event {
                Data::Sensitive => {
                    suppressed = true;
                    continue;
                }
                Data::Text(s) => {
                    if c.kinds & TEXT == 0 || s.is_empty() {
                        continue;
                    }
                    if s.len() as u64 > MAX_TEXT || s.contains('\0') {
                        self.clip_notice("テキストが大きすぎるか、同期できない形式");
                        return;
                    }
                    if c.exclude_private
                        && *blocked
                            .entry(c.filters)
                            .or_insert_with(|| privacy::private(s, c.filters))
                    {
                        suppressed = true;
                        continue;
                    }
                }
                Data::Paths(paths, _) if paths.is_empty() || c.kinds & !TEXT == 0 => continue,
                _ => {}
            }
            ready.push((key, c));
        }
        let mut data = self.inner();
        if data.clips.version != version {
            return;
        }
        for (key, c) in ready {
            if !data
                .clip_peers()
                .any(|(k, config, since)| k == key && config == c && millis(at) >= millis(since))
            {
                continue;
            }
            data.clips.pending.insert(
                key.clone(),
                Pending {
                    at,
                    queued: Instant::now(),
                    data: event.clone(),
                },
            );
            data.mark_links(Some(&key.0), Some(&key.1), false);
        }
        self.publish();
        drop(data);
        if suppressed {
            self.clip_feedback(
                NoticeKind::Excluded,
                "機密情報または個人情報のため同期しなかった",
            );
        }
    }

    pub fn set_clipboard(&self, id: &str, c: Clipboard) -> Result<()> {
        c.validate()?;
        let mut data = self.inner();
        let mut prefs = data.prefs.clone();
        let t = prefs.target_mut(id)?;
        ensure!(t.sharing.is_clipboard(), "クリップボードを選ぶ");
        t.sharing = Sharing::Clipboard(c);
        prefs.save(&self.platform.state)?;
        data.prefs = prefs;
        Self::stop_locked(&mut data, id, None);
        data.mark_changed(Some(id));
        self.publish();
        Ok(())
    }

    pub fn decide(&self, token: &str, accept: bool) {
        self.answer(token, accept, false);
    }

    #[cfg(any(test, target_os = "android", target_os = "ios"))]
    pub(crate) fn decide_from_notification(&self, token: &str, accept: bool) {
        self.answer(token, accept, true);
    }

    fn answer(&self, token: &str, accept: bool, from_notification: bool) {
        let mut data = self.inner();
        if from_notification
            && (!data.prefs.resident
                || !data.prefs.notifications.enabled(NoticeKind::Approval)
                || data
                    .task
                    .as_ref()
                    .is_none_or(|(_, ctl)| ctl.check().is_err()))
        {
            return;
        }
        if let Some(a) = &mut data.status.approval
            && a.token == token
            && a.expires > Instant::now()
            && a.answer == 0
        {
            a.answer = if accept { 1 } else { -1 };
            self.publish();
        }
    }

    fn approval<S: Read + Write>(
        &self,
        session: &mut S,
        host: bool,
        sending: bool,
        offer: &Offer,
        ctl: &Control,
    ) -> Result<bool> {
        let token = random_hex(16)?;
        let expires = Instant::now() + CONFIRM;
        let peer = {
            let data = self.inner();
            data.status
                .active
                .as_ref()
                .and_then(|a| data.prefs.target(&a.target).ok()?.binding(&a.peer))
                .map(|b| b.name.clone())
                .unwrap_or_default()
        };
        let approval = Approval {
            token: token.clone(),
            peer,
            sending,
            bytes: offer.size.bytes,
            count: offer.size.entries,
            expires,
            answer: 0,
        };
        self.inner().status.approval = Some(approval.clone());
        self.publish();
        #[cfg(target_os = "android")]
        if !cfg!(test)
            && self
                .inner()
                .prefs
                .notifications
                .enabled(NoticeKind::Approval)
        {
            platform::approval(Some(&approval));
        }
        #[cfg(not(target_os = "android"))]
        self.notify_os(NoticeKind::Approval, "クリップボード転送の確認");
        let answer = (|| -> Result<bool> {
            ctl.timeout(5)?;
            loop {
                ctl.check()?;
                let local = self
                    .inner()
                    .status
                    .approval
                    .as_ref()
                    .filter(|a| a.token == token && Instant::now() < a.expires)
                    .map_or(-1, |a| a.answer);
                let remote: i8 = if host {
                    send(session, &local)?;
                    read(session)?
                } else {
                    let remote = read(session)?;
                    send(session, &local)?;
                    remote
                };
                if local < 0 || !(0..=1).contains(&remote) {
                    return Ok(false);
                }
                if local == 1 || remote == 1 {
                    return Ok(true);
                }
                thread::sleep(Duration::from_millis(180));
            }
        })();
        self.inner().status.approval = None;
        #[cfg(target_os = "android")]
        if !cfg!(test) {
            platform::approval(None);
        }
        #[cfg(not(target_os = "android"))]
        self.notify_os(NoticeKind::Approval, "");
        self.publish();
        ctl.timeout(1800)?;
        answer
    }

    pub(crate) fn clip_temp(&self) -> Result<TempDir> {
        #[cfg(not(test))]
        let cache = platform::clip_cache(&self.platform)?;
        #[cfg(test)]
        let cache = self.platform.state.join("clipboard");
        std::fs::create_dir_all(&cache)?;
        Ok(tempfile::Builder::new()
            .prefix("n2k-clip-")
            .rand_bytes(16)
            .tempdir_in(cache)?)
    }

    fn clip_archive(&self, path: &Path, internal: bool) -> Result<Archive> {
        let state_dir = if internal {
            self.platform.state.join("clipboard-meta")
        } else {
            self.platform.state.clone()
        };
        Archive::open(
            &n2k_sync::Options {
                root: path.into(),
                state_dir,
                peer_id: "clipboard".into(),
                is_host: false,
                mode: n2k_sync::Mode::Both,
                gitignore: false,
                policy: None,
                one_way: None,
                relay: None,
            },
            None,
            None,
        )
    }

    fn outgoing(&self, clip: Arc<Data>, mask: u8, ctl: &Control) -> Result<Option<Outgoing>> {
        match &*clip {
            Data::Text(s) if mask & TEXT != 0 => Ok(Some(Outgoing::Text(s.clone()))),
            Data::Paths(paths, owner) => {
                ensure!(paths.len() <= 4096, "クリップボードの項目数が多すぎる");
                let mut batch = copy::Batch::default();
                for path in paths {
                    ctl.check()?;
                    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                        continue;
                    };
                    let dir = path.symlink_metadata()?.is_dir();
                    if !included(mask, name, dir) {
                        continue;
                    }
                    let internal = owner
                        .as_ref()
                        .is_some_and(|root| path.starts_with(root.path()));
                    let store = self.clip_archive(path, internal)?;
                    batch.add(store, if dir { name } else { "" }, ctl, |path, is_dir| {
                        included(mask, path, is_dir)
                    })?;
                }
                Ok((batch.size.entries > 0).then_some(Outgoing::Files(batch, clip)))
            }
            _ => Ok(None),
        }
    }

    pub(super) fn clipboard<S: Read + Write>(
        &self,
        session: &mut Session<S>,
        key: &Key,
        host: bool,
        ctl: &Control,
        local: Clipboard,
        remote: Clipboard,
    ) -> Result<Totals> {
        remote.validate()?;
        let allowed = local.agreed(remote);
        let mask = allowed.kinds;
        let sequence = if cfg!(test) {
            0
        } else {
            platform::clip_serial()
        };
        let (version, pending) = {
            let mut data = self.inner();
            let item = data.clips.pending.remove(key).filter(|item| {
                data.clips
                    .connected
                    .get(key)
                    .is_some_and(|(since, _)| millis(item.at) >= millis(*since))
                    && item.queued.elapsed() < presence::TTL
            });
            (data.clips.version, item)
        };
        let mut totals = Totals::default();
        let mut received = None;
        let mut outgoing = None;
        if let Some(pending) = pending
            && allowed.send
            && let Some(contents) = self.outgoing(pending.data, mask, ctl)?
        {
            outgoing = Some((contents.offer(millis(pending.at)), contents));
        }
        let local_time = outgoing.as_ref().map_or(0, |(o, _)| o.copied);
        for sending in [host, !host] {
            ctl.check()?;
            if sending {
                send(session, &outgoing.as_ref().map(|(o, _)| o))?;
                let Some((offer, payload)) = &outgoing else {
                    continue;
                };
                if !read::<_, bool>(session)? {
                    continue;
                }
                if offer.size.bytes >= remote.confirm_bytes
                    && !self.approval(session, host, true, offer, ctl)?
                {
                    continue;
                }
                match payload {
                    Outgoing::Text(text) => {
                        session.write_all(text.as_bytes())?;
                        session.flush()?;
                        ensure!(read::<_, bool>(session)?, "受信できなかった");
                        totals.sent += 1;
                        totals.sent_bytes += offer.size.bytes;
                    }
                    Outgoing::Files(batch, _keep_alive) => {
                        let (sent, _) = batch.send(self, session, ctl)?;
                        totals.sent += sent.sent;
                        totals.sent_bytes += sent.sent_bytes;
                    }
                }
            } else {
                let Some(offer) = read::<_, Option<Offer>>(session)? else {
                    continue;
                };
                let n = offer.size.bytes;
                let valid = allowed.receive
                    && offer.size.entries > 0
                    && match offer.kind {
                        Kind::Text => {
                            mask & TEXT != 0 && n > 0 && n <= MAX_TEXT && offer.size.entries == 1
                        }
                        Kind::Files => mask & !TEXT != 0 && offer.size.entries <= 150000,
                    };
                // Concurrent copies use the newer event; the listener wins
                // an exact tie. A change while receiving always wins locally.
                let accept = valid
                    && (local_time == 0
                        || offer.copied > local_time
                        || !host && offer.copied == local_time);
                send(session, &accept)?;
                if !accept {
                    continue;
                }
                if n >= local.confirm_bytes && !self.approval(session, host, false, &offer, ctl)? {
                    continue;
                }
                received = Some(match offer.kind {
                    Kind::Text => {
                        let mut bytes = Zeroizing::new(vec![0; n as usize]);
                        session.read_exact(&mut bytes)?;
                        let text = std::str::from_utf8(&bytes)?;
                        ensure!(!text.contains('\0'), "テキスト形式が不正");
                        send(session, &true)?;
                        totals.received += 1;
                        totals.received_bytes += n;
                        Data::Text(text.to_owned().into())
                    }
                    Kind::Files => {
                        let cache = Arc::new(self.clip_temp()?);
                        let dst = self.clip_archive(cache.path(), true)?;
                        let copied =
                            copy::receive(self, session, ctl, &dst, offer.size, None, |p, d| {
                                included(mask, p, d)
                            })?;
                        let mut paths = std::fs::read_dir(cache.path())?
                            .map(|e| e.map(|f| f.path()))
                            .collect::<std::io::Result<Vec<_>>>()?;
                        ensure!(!paths.is_empty() && paths.len() <= 4096, "受信項目数が不正");
                        paths.sort();
                        totals.received += copied.received;
                        totals.received_bytes += copied.received_bytes;
                        totals.folders += copied.folders;
                        Data::Paths(paths, Some(cache))
                    }
                });
            }
        }
        session.finish()?;
        if let Some(event) = received {
            ctl.check()?;
            {
                #[allow(unused_mut)]
                let mut data = self.inner();
                ctl.check()?;
                if data.clips.version != version || data.clips.pending.contains_key(key) {
                    return Ok(totals);
                }
                #[cfg(any(test, target_os = "android", target_os = "ios", target_os = "linux", target_os = "macos"))]
                {
                    data.clips.delivery = Some((key.clone(), sequence, Instant::now()));
                }
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            if !cfg!(test) && !platform::apply_clip(sequence, &event, &ctl.stop)? {
                return Ok(totals);
            }
            let receipt = Receipt::new(&key.0, sequence, &event);
            #[cfg(windows)]
            self.notify_os(NoticeKind::Receipt, &receipt.message());
            #[cfg(target_os = "ios")]
            self.notify_os(NoticeKind::Receipt, "クリップボードを受信した");
            let mut data = self.inner();
            if ctl.check().is_ok() && data.clips.version == version {
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                {
                    // CacheDir owns the directory and enforces its lifetime.
                    let mut cached = event.clone();
                    if let Data::Paths(_, owner) = &mut cached { *owner = None; }
                    data.clips.desktop = Some((sequence, cached));
                }
                data.status.receipt = Some(receipt);
            }
            if let Data::Paths(_, Some(owner)) = &event {
                data.clips.retained.push((
                    Instant::now() + CACHE_TTL,
                    CacheDir::Live {
                        _owner: owner.clone(),
                    },
                ));
            }
            #[cfg(test)]
            {
                data.clips.received = Some(event);
            }
            self.publish();
        }
        Ok(totals)
    }
}

#[test]
fn cache_age_and_count_apply_across_restarts_and_only_to_our_work_directories() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    for i in 0..6 {
        std::fs::create_dir(tmp.path().join(format!("n2k-clip-{i:016}")))?;
    }
    for name in ["unrelated", "n2k-clip-short", "n2k-clip-________12345678"] {
        std::fs::create_dir(tmp.path().join(name))?;
    }
    let mut clips = Clips {
        retained: prior_cache(tmp.path()),
        ..Default::default()
    };
    assert_eq!(clips.retained.len(), 6);
    let now = Instant::now();
    drop(clips.evict(now));
    assert_eq!(clips.retained.len(), 4);
    let dir = Arc::new(tempfile::tempdir_in(tmp.path())?);
    let path = dir.path().to_owned();
    clips
        .retained
        .push((now + CACHE_TTL, CacheDir::Live { _owner: dir }));
    drop(clips.evict(now));
    assert_eq!(std::fs::read_dir(tmp.path())?.count(), 7);
    assert!(path.exists());
    drop(clips.evict(now + CACHE_TTL));
    assert!(clips.retained.is_empty());
    assert!(!path.exists());
    assert_eq!(std::fs::read_dir(tmp.path())?.count(), 3);
    Ok(())
}
