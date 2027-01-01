//! One engine per state directory. There is no WebView or foreground-Activity
//! lifetime dependency in the scheduler, transport or sync worker.
mod admission;
mod backup;
pub use backup::Preview;
pub(crate) mod clipboard;
mod copy;
mod direct;
mod index;
mod lanes;
mod pairing;
mod presence;
mod privacy;
mod progress;
mod protocol;
mod scheduler;
#[cfg(all(test, any(target_os = "linux", target_vendor = "apple")))]
#[path = "../../secure/tests/support/keyring.rs"]
mod test_keyring;
#[cfg(all(test, target_os = "android"))]
#[path = "../../secure/tests/support/keystore.rs"]
mod test_store;
#[cfg(all(test, not(target_os = "android")))]
#[path = "tests.rs"]
mod tests;
mod watch;

use crate::{
    data::{
        Binding, Clipboard, Direction, Entry, Features, Link, NoticeKind, Profile, RoutePolicy,
        Settings, Sharing, SyncPolicy, Target, Totals, random_hex,
    },
    lan,
    platform::{self, Platform},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{Read, Write},
    net::{Shutdown, SocketAddrV4, TcpStream},
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const SECOND: Duration = Duration::from_secs(1);
const INVITE_LIFETIME: Duration = Duration::from_secs(180);
const REQUEST_LIFETIME: Duration = Duration::from_secs(120);
type Key = (String, String); // Local target and peer fingerprint.

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum Method {
    Code,
    Qr,
}

/// Invitation data can outlive a UI refresh. All snapshots share one buffer,
/// erased on the last drop. Avoid implicit logging via Debug or Display.
#[derive(Clone, Default, PartialEq)]
pub struct Secret(Arc<zeroize::Zeroizing<String>>);

impl From<String> for Secret {
    fn from(value: String) -> Self {
        Self(Arc::new(zeroize::Zeroizing::new(value)))
    }
}

impl std::ops::Deref for Secret {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Default)]
pub enum PairView {
    #[default]
    None,
    Show {
        method: Method,
        value: Secret,
        second: bool,
        legacy: bool,
        expires: Instant,
        tries: u8,
    },
    Joining(String),
    Destination {
        sharing: Sharing,
        label: String,
        kind: Kind,
        peer: String,
        both: bool,
        rules: crate::data::SendRules,
        keep_expired: bool,
        fixed: Option<String>,
        expires: Instant,
    },
    #[cfg(any(target_os = "android", target_os = "ios", test))]
    ExistingFolder {
        name: String,
        peer: String,
        expires: Instant,
    },
    Done(String, String),
    Failed(String),
}

use pairing::Proposal;
pub use pairing::RegistrationRequest;
pub use progress::Active;

#[derive(Clone, Default)]
pub struct Status {
    seen: HashMap<Key, presence::Seen>,
    pub active: Option<Active>,
    pub approval: Option<clipboard::Approval>,
    pub clip_notice: Option<clipboard::Notice>,
    pub receipt: Option<clipboard::Receipt>,
    pub pair: PairView,
    registrations: Vec<RegistrationRequest>,
    pub requests: HashSet<String>,
    pub manual: HashSet<String>,
    pub queued: HashSet<String>,
    // Remaining and original number of target/device pairs in a pull-to-sync.
    pub batch: Option<(usize, usize)>,
    pub issue: String,
    pub watch_issue: String,
    patrol_errors: std::collections::BTreeMap<String, String>,
    errors: HashMap<Key, String>,
    waiting: HashSet<Key>,
}
impl Status {
    pub fn registrations(&self) -> impl Iterator<Item = &RegistrationRequest> {
        // The scheduler publishes removals. A cloned UI snapshot must not
        // age out a request that was renewed without a visible change.
        self.registrations.iter().filter(|r| !r.dismissed)
    }

    pub fn waiting(&self, id: &str, peer: &str) -> bool {
        self.waiting.contains(&(id.into(), peer.into()))
    }
    pub fn error(&self, id: &str, peer: &str) -> Option<&str> {
        self.errors
            .get(&(id.to_owned(), peer.to_owned()))
            .map(String::as_str)
    }
}

// Windows keeps receive/send timeouts on each socket handle. Share the
// actual handle used for I/O with the controller (including data lanes).
struct Socket(Arc<TcpStream>);

impl Read for Socket {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        self.0.as_ref().read(bytes)
    }
}

impl Write for Socket {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.as_ref().write(bytes)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.as_ref().flush()
    }
}

#[derive(Clone, Default)]
struct Control {
    admission: Option<Arc<admission::Permit>>,
    stop: Arc<AtomicBool>,
    #[cfg(target_os = "android")]
    usb_read_ahead: Arc<AtomicBool>,
    socket: Arc<Mutex<Option<Arc<TcpStream>>>>,
    lanes: Arc<Mutex<Vec<std::sync::Weak<TcpStream>>>>,
}
impl Control {
    #[cfg(target_os = "android")]
    fn open_usb(&self) -> Result<n2k_usb::UsbStream> {
        self.usb_read_ahead.store(false, Ordering::Release);
        let mut stream = platform::open_usb(self.stop.clone())?;
        stream.read_ahead_when(self.usb_read_ahead.clone());
        Ok(stream)
    }

    fn attach(&self, stream: TcpStream) -> Result<Socket> {
        stream.set_nodelay(true)?;
        let socket = Arc::new(stream);
        *self.socket.lock().unwrap() = Some(socket.clone());
        self.timeout(10)?;
        self.check()?;
        Ok(Socket(socket))
    }
    fn timeout(&self, secs: u64) -> Result<()> {
        if let Some(socket) = self.socket.lock().unwrap().as_ref() {
            socket.set_read_timeout(Some(Duration::from_secs(secs)))?;
            socket.set_write_timeout(Some(Duration::from_secs(secs)))?;
        }
        Ok(())
    }
    fn cancel(&self) {
        self.stop.store(true, Ordering::Release);
        self.shutdown();
    }
    fn shutdown(&self) {
        if let Some(socket) = self.socket.lock().unwrap().take() {
            let _ = socket.shutdown(Shutdown::Both);
        }
        for socket in self
            .lanes
            .lock()
            .unwrap()
            .drain(..)
            .filter_map(|s| s.upgrade())
        {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
    fn check(&self) -> Result<()> {
        ensure!(!self.stop.load(Ordering::Acquire), "接続を中止した");
        Ok(())
    }
    fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.stop, &other.stop)
    }
}

/// A directory chosen to receive a single file is never permission to serve
/// its other files, even if the other endpoint selected an entire folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    Folder,
    File,
}

impl Kind {
    pub fn of(item: &Target) -> Self {
        if item.directory() {
            Self::Folder
        } else {
            Self::File
        }
    }
}

/// The local choice and any policy change remain provisional until both
/// devices have authenticated and committed the same enrollment.
#[derive(Clone, PartialEq)]
pub struct PairTarget {
    pub item: Target,
    previous: Option<(bool, SyncPolicy)>,
    pub kind: Kind,
    pub source: bool,
    pub send_only: bool,
    pub rules: crate::data::SendRules,
    pub keep_expired: bool,
    pub prefer_source: bool,
    #[cfg(target_os = "android")]
    pub hold: Option<Arc<FolderGrant>>,
}

/// The platform picker grants access before the authenticated peer is known.
/// Keep that grant alive across the settings dialog, scanner and final commit.
#[cfg(target_os = "android")]
#[derive(PartialEq)]
pub struct FolderGrant(pub String);

#[cfg(target_os = "android")]
impl Drop for FolderGrant {
    fn drop(&mut self) {
        let _ = platform::finish_folder(&self.0);
        if let Ok(engine) = engine() {
            let _ = engine.retain_folders();
        }
    }
}

impl PairTarget {
    pub fn existing(item: Target) -> Self {
        Self {
            previous: Some((item.gitignore, item.policy())),
            kind: Kind::of(&item),
            source: true,
            send_only: item.sharing.is_backup(),
            rules: Default::default(),
            keep_expired: false,
            prefer_source: true,
            #[cfg(target_os = "android")]
            hold: None,
            item,
        }
    }
    fn new(item: Target) -> Self {
        Self {
            kind: Kind::of(&item),
            source: false,
            send_only: item.sharing.is_backup(),
            rules: Default::default(),
            keep_expired: false,
            prefer_source: true,
            #[cfg(target_os = "android")]
            hold: None,
            item,
            previous: None,
        }
    }

    pub fn is_new(&self) -> bool {
        self.previous.is_none()
    }

    fn validate_selection(&self) -> Result<()> {
        ensure!(
            Kind::of(&self.item) == self.kind
                || (!self.source
                    && self.kind == Kind::File
                    && self.item.directory()
                    && self.item.devices.is_empty()),
            "同期する項目の種類が違う。ファイルかフォルダーかを確認する"
        );
        Ok(())
    }

    /// Stage edits before advertising the source's settings. A cancelled
    /// pairing must leave the registered item and its revision untouched.
    fn finalize_selection(&mut self) -> Result<()> {
        self.validate_selection()?;
        self.item.sharing.validate()?;
        if !self.item.sharing.normal() {
            ensure!(
                self.source && !self.rules.active(),
                "追加機能の同期設定が無効"
            );
            self.send_only = self.item.sharing.is_backup();
        }
        self.rules.validate()?;
        ensure!(
            !self.rules.active() || self.kind == Kind::Folder && self.source && self.send_only,
            "送信条件はフォルダーの一方向同期にのみ設定できる"
        );
        if self.source && self.send_only {
            self.prefer_source = true;
        }
        if self.source
            && let Some((gitignore, policy)) = self.previous
            && (gitignore != self.item.gitignore || policy.exclude_git != self.item.exclude_git)
        {
            ensure!(
                self.item.upstream().is_none(),
                "除外設定はデータを提供した機器で変更する"
            );
            self.item.revise_policy()?;
        }
        Ok(())
    }
}

#[derive(Clone)]
struct Ticket {
    // An Android source supplies the target only after both QR challenges.
    target: Option<PairTarget>,
    handle: String,
    secret: Secret,
    method: Method,
    link: Link,
    both: bool,
    display: Secret,
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    usb_id: Option<String>,
    usb_key: Option<String>,
    tries: u8,
}

pub enum SaveTo {
    Clipboard(Clipboard),
    Folder {
        profile: Profile,
        #[cfg(target_os = "android")]
        hold: Option<Arc<FolderGrant>>,
    },
    #[cfg(any(target_os = "android", target_os = "ios", test))]
    Inbox {
        #[cfg(target_os = "android")]
        hold: Option<Arc<FolderGrant>>,
    },
    Fixed,
}

struct Pairing {
    known: Option<pairing::Known>,
    offer: Option<Ticket>,
    expires: Instant,
    control: Control,
    busy: bool,
    staging: Option<String>,
    destination: Option<std::sync::mpsc::SyncSender<(SaveTo, bool)>>,
    #[cfg(any(target_os = "android", target_os = "ios", test))]
    folder_choice: Option<std::sync::mpsc::SyncSender<bool>>,
    #[cfg(any(target_os = "android", target_os = "ios", test))]
    scans: Option<std::sync::mpsc::SyncSender<zeroize::Zeroizing<String>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ManualPhase {
    Queued,
    Waiting,
    Running,
}

/// Negotiated for this session only, never cached with a binding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
enum ScanRequest {
    Auto,
    Changes,
    Full,
}

struct Manual {
    scan: ScanRequest,
    phase: ManualPhase,
    batch: bool,
    connecting: Option<Control>,
}

impl Manual {
    fn cancel_connection(&self, active: Option<&(Key, Control)>) {
        // A USB probe can be reused for another registered PC. The transfer
        // itself belongs to the route selected after authentication.
        if let Some(control) = &self.connecting
            && active.is_none_or(|(_, task)| !task.same(control))
        {
            control.cancel();
        }
    }
}

#[derive(Default)]
struct Schedule {
    next: HashMap<Key, Instant>,
    dialing: Option<(Key, Control)>,
    priority: direct::Priority,
    requested: HashMap<Key, Instant>,
    // RegistrationRequest and relay wake-ups also use requested.
    manual: HashMap<Key, Manual>,
    batch_size: usize,
    // Distinct from a manual request: never overrides pause or background settings.
    dirty: HashSet<Key>,
    #[cfg(any(target_os = "android", test))]
    usb_watch: protocol::UsbWatch,
    probe: HashMap<(String, u16), Instant>,
    failures: HashMap<Key, u32>,
    backup_proofs: HashMap<Key, (Instant, [u8; 32])>,
}

#[cfg(not(target_os = "android"))]
#[derive(Default)]
struct UsbHost {
    // The attachment ID is valid for one explicit attempt only.
    selected: Option<(Key, String)>,
    #[cfg(not(target_os = "ios"))]
    previous: Option<String>,
    deadline: Option<Instant>,
}

struct Inner {
    prefs: Settings,
    status: Status,
    schedule: Schedule,
    clips: clipboard::Clips,
    pair: Option<Pairing>,
    task: Option<(Key, Control)>,
    usb: Option<Control>,
    #[cfg(not(target_os = "android"))]
    usb_host: UsbHost,
    last_usb_check: Option<Instant>,
}

pub struct Engine {
    pub platform: Platform,
    pub id: String,
    _lock: File,
    port: u16,
    inner: Mutex<Inner>,
    transfer: Mutex<()>,
    lanes: Mutex<Option<lanes::Pending>>,
    #[cfg(all(test, not(target_os = "android")))]
    lane_test: lanes::TestConfig,
    index: index::Index,
    backup_cache: n2k_sync::archive::DigestCache,
    changes: tokio::sync::watch::Sender<()>,
    workers: [OnceLock<thread::Thread>; 4],
    watch_revision: AtomicUsize,
    watch_flush: watch::Flush,
    patrol: OnceLock<std::sync::mpsc::SyncSender<()>>,
    power_revision: AtomicUsize,
    connections: admission::Pool,
    #[cfg(test)]
    stopped: AtomicBool,
}

static ENGINE: OnceLock<Result<Arc<Engine>, String>> = OnceLock::new();
pub fn engine() -> Result<&'static Arc<Engine>> {
    let result = ENGINE.get_or_init(|| {
        let init = || -> Result<_> {
            let info = platform::init()?;
            let port = lan::DEFAULT_PORT;
            #[cfg(all(debug_assertions, not(target_os = "android")))]
            let port = if std::env::var_os("N2K_TEST_DIR").is_some() {
                std::env::var("N2K_TEST_PORT")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(port)
            } else {
                port
            };
            let engine = Engine::new(info, port)?;
            // Process death during an Android picker confirmation or QR scan
            // can bypass the provisional grant's normal cleanup. Only reconcile
            // after a successful settings load, outside legacy migration.
            #[cfg(target_os = "android")]
            if !engine.settings().migrated {
                let _ = engine.retain_folders();
            }
            #[cfg(target_os = "android")]
            {
                let prefs = engine.settings();
                platform::configure_notifications(prefs.notifications, prefs.auto_copy);
            }
            #[cfg(target_os = "ios")]
            platform::configure(engine.settings().resident);
            engine.start_progress();
            engine.start_clipboard();
            engine.start();
            Ok(engine)
        };
        init().map_err(|e| format!("{e:#}"))
    });
    result.as_ref().map_err(|text| anyhow::anyhow!("{text}"))
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub fn already_running() -> bool {
    engine().is_err_and(|e| e.to_string().contains("既に起動中"))
        && platform::info().is_ok_and(|info| crate::tray::restore_existing(&info.state))
}

impl Engine {
    fn new(platform: Platform, port: u16) -> Result<Arc<Self>> {
        #[cfg(all(test, target_os = "android"))]
        n2k_secure::install_android_keystore(test_store::transform);
        #[cfg(all(test, any(target_os = "linux", target_vendor = "apple")))]
        n2k_secure::install_identity_store(test_keyring::keyring);
        let lock = n2k_secure::storage::StateDir::open(&platform.state)?.instance_lock()?;
        #[cfg(not(target_os = "android"))]
        lock.try_lock()
            .context("同じ保存場所を使う N2K が既に起動中")?;
        #[cfg(target_os = "android")]
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive)
            .context("同じ保存場所を使う N2K が既に起動中")?;
        let prefs = Settings::load(&platform)?;
        let id = n2k_secure::local_id(&platform.state)?;
        Ok(Arc::new(Self {
            index: index::Index::open(&platform.state)?,
            backup_cache: Default::default(),
            platform,
            id,
            port,
            _lock: lock,
            changes: tokio::sync::watch::channel(()).0,
            workers: Default::default(),
            watch_revision: AtomicUsize::new(1),
            watch_flush: Default::default(),
            patrol: Default::default(),
            power_revision: AtomicUsize::new(0),
            transfer: Mutex::new(()),
            lanes: Mutex::new(None),
            #[cfg(all(test, not(target_os = "android")))]
            lane_test: Default::default(),
            connections: admission::Pool::default(),
            inner: Mutex::new(Inner {
                prefs,
                status: Status::default(),
                schedule: Schedule::default(),
                clips: Default::default(),
                pair: None,
                task: None,
                usb: None,
                #[cfg(not(target_os = "android"))]
                usb_host: UsbHost::default(),
                last_usb_check: None,
            }),
            #[cfg(test)]
            stopped: AtomicBool::new(false),
        }))
    }
    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap()
    }
    pub fn changes(&self) -> tokio::sync::watch::Receiver<()> {
        self.changes.subscribe()
    }
    fn publish(&self) {
        self.changes.send_replace(());
        self.wake_patrol();
        for worker in &self.workers {
            if let Some(worker) = worker.get() {
                worker.unpark();
            }
        }
    }
    pub fn snapshot(&self) -> (Settings, Status) {
        let data = self.inner();
        let mut status = data.status.clone();
        if status.watch_issue.is_empty()
            && let Some((_, error)) = status.patrol_errors.iter().find(|(id, _)| {
                data.prefs.resident
                    && data
                        .prefs
                        .target(id)
                        .is_ok_and(|t| t.enabled && t.devices.iter().any(|b| b.enabled))
            })
        {
            status.watch_issue.clone_from(error);
        }
        status.requests = data
            .schedule
            .requested
            .keys()
            .map(|(id, _)| id.clone())
            .collect();
        let mut remaining = 0;
        for ((id, _), request) in &data.schedule.manual {
            status.manual.insert(id.clone());
            if request.phase == ManualPhase::Queued {
                status.queued.insert(id.clone());
            }
            remaining += usize::from(request.batch);
        }
        status.batch = (remaining != 0).then_some((remaining, data.schedule.batch_size));
        (data.prefs.clone(), status)
    }
    pub fn settings(&self) -> Settings {
        self.inner().prefs.clone()
    }
    fn live_platform(&self) -> Result<Platform> {
        #[cfg(target_os = "android")]
        {
            platform::info()
        }
        #[cfg(not(target_os = "android"))]
        {
            Ok(self.platform.clone())
        }
    }

    /// Serialize writes, commit to disk before publishing, never overwrite a
    /// background completion with an old settings snapshot from the UI.
    pub fn edit(&self, update: impl FnOnce(&mut Settings) -> Result<()>) -> Result<()> {
        self.edit_checked(|prefs, _| update(prefs))
    }

    fn edit_checked(
        &self,
        update: impl FnOnce(&mut Settings, Option<&Key>) -> Result<()>,
    ) -> Result<()> {
        let mut state = self.inner();
        let mut next = state.prefs.clone();
        update(&mut next, state.task.as_ref().map(|(key, _)| key))?;
        if let Some(id) = state.pair.as_ref().and_then(|p| p.staging.as_deref()) {
            ensure!(
                state.prefs.target(id).ok() == next.target(id).ok(),
                "この同期対象の機器を登録中。完了後に変更する"
            );
        }
        if state.prefs == next {
            return Ok(());
        }
        next.save(&self.platform.state)?;
        let previous = std::mem::replace(&mut state.prefs, next);
        state.prune_registrations();
        #[cfg(target_os = "ios")]
        if previous.resident != state.prefs.resident {
            platform::configure(state.prefs.resident);
        }
        if previous.resident != state.prefs.resident {
            for t in &state.prefs.targets {
                self.index.invalidate(&t.id);
            }
        }
        self.invalidate_watches();
        if previous.resident != state.prefs.resident
            || previous.wifi_only != state.prefs.wifi_only
            || previous.interval != state.prefs.interval
            || previous.instant != state.prefs.instant
        {
            state.schedule.next.clear();
            state.schedule.probe.clear();
            if !state.prefs.resident {
                state.status.seen.clear();
                state.schedule.backup_proofs.clear();
                state.clips.clear();
                state.status.receipt = None;
                if let Some((_, ctl)) = state.schedule.dialing.take() {
                    ctl.cancel();
                }
                state.schedule.requested.clear();
                state.schedule.manual.clear();
                state.schedule.dirty.clear();
                if let Some((_, ctl)) = &state.task {
                    ctl.cancel();
                }
                if let Some(ctl) = &state.usb {
                    ctl.cancel();
                }
            }
        }
        if state.prefs.resident && (!previous.resident || previous.instant != state.prefs.instant) {
            state.mark_changed(None);
        }
        self.publish();
        #[cfg(target_os = "android")]
        {
            let display = (previous.notifications != state.prefs.notifications
                || previous.auto_copy != state.prefs.auto_copy)
                .then_some((state.prefs.notifications, state.prefs.auto_copy));
            let theme = (previous.theme != state.prefs.theme).then_some(state.prefs.theme);
            let resident =
                (previous.resident != state.prefs.resident).then_some(state.prefs.resident);
            drop(state);
            if let Some((notifications, auto_copy)) = display {
                platform::configure_notifications(notifications, auto_copy);
            }
            if let Some(theme) = theme {
                platform::set_theme(theme.key())?;
            }
            if let Some(on) = resident {
                platform::set_resident(on)?;
            }
        }
        Ok(())
    }

    #[cfg(target_os = "android")]
    pub fn stop_from_notification(&self) {
        let mut state = self.inner();
        state.prefs.resident = false;
        state.schedule.backup_proofs.clear();
        state.clips.clear();
        state.status.receipt = None;
        state.status.registrations.clear();
        state.status.seen.clear();
        if let Err(e) = state.prefs.save(&self.platform.state) {
            state.status.issue = e.to_string();
        }
        if let Some((_, ctl)) = state.schedule.dialing.take() {
            ctl.cancel();
        }
        state.schedule.requested.clear();
        state.schedule.manual.clear();
        state.schedule.dirty.clear();
        self.invalidate_watches();
        if let Some((_, ctl)) = &state.task {
            ctl.cancel();
        }
        if let Some(ctl) = &state.usb {
            ctl.cancel();
        }
        self.publish();
    }

    #[cfg(target_os = "ios")]
    pub(crate) fn suspend_ios(&self) {
        let mut data = self.inner();
        if !platform::suspended() {
            return;
        }
        data.schedule.backup_proofs.clear();
        if let Some((_, control)) = &data.schedule.dialing {
            control.cancel();
        }
        if let Some((_, control)) = &data.task {
            control.cancel();
        }
        self.publish();
    }

    #[cfg(any(target_os = "android", target_os = "ios"))]
    pub fn wake(&self) {
        let mut state = self.inner();
        self.invalidate_watches();
        state.last_usb_check = None;
        state.schedule.probe.clear();
        for t in state.schedule.next.values_mut() {
            *t = (*t).min(Instant::now() + SECOND * 2);
        }
        self.publish();
    }

    #[cfg(target_os = "android")]
    pub fn retain_folders(&self) -> Result<()> {
        let state = self.inner();
        let uris: Vec<_> = state
            .prefs
            .targets
            .iter()
            .filter_map(|t| t.profile.tree_uri.as_deref())
            .collect();
        platform::retain_folders(&uris)
    }

    /// A single-file destination stays provisional until the authenticated
    /// peer supplies its filename. It cannot borrow a folder-wide grant.
    pub fn prepare_clipboard(&self, clip: Clipboard) -> Result<PairTarget> {
        let mut t = PairTarget::new(Target::clipboard(&self.platform, clip)?);
        t.source = true;
        Ok(t)
    }

    pub fn prepare(&self, profile: Profile, kind: Kind, source: bool) -> Result<PairTarget> {
        let item = Target::create(&self.live_platform()?, profile)?;
        ensure!(
            if source {
                Kind::of(&item) == kind
            } else {
                item.directory()
            },
            "選択した項目の種類が違う。保存場所を選び直す"
        );
        let prefs = self.settings();
        let mut pending = if !source && kind == Kind::File {
            PairTarget::new(item)
        } else if let Some(old) = prefs
            .targets
            .into_iter()
            .find(|t| t.scope == item.scope && t.profile.selected == item.profile.selected)
        {
            PairTarget::existing(old)
        } else {
            self.inner().prefs.check_destination(&item, None)?;
            PairTarget::new(item)
        };
        pending.kind = kind;
        pending.source = source;
        pending.validate_selection()?;
        Ok(pending)
    }

    #[cfg(all(test, not(target_os = "android")))]
    /// An explicit destination may already exist. Reuse the registered item
    /// without silently resetting its filter or single-file restriction.
    pub fn add(&self, profile: Profile) -> Result<String> {
        let target = Target::create(&self.live_platform()?, profile)?;
        let mut id = target.id.clone();
        self.edit(|prefs| {
            if let Some(old) = prefs
                .targets
                .iter_mut()
                .find(|t| t.scope == target.scope && t.profile.selected == target.profile.selected)
            {
                id = old.id.clone();
                old.profile.root = target.profile.root;
                old.profile.tree_uri = target.profile.tree_uri;
            } else {
                prefs.check_destination(&target, None)?;
                prefs.targets.push(target);
            }
            Ok(())
        })?;
        #[cfg(target_os = "android")]
        self.retain_folders()?;
        Ok(id)
    }

    #[cfg(all(test, not(target_os = "android")))]
    pub fn set_gitignore(&self, id: &str, enabled: bool) -> Result<()> {
        self.set_exclusions(id, Some(enabled), None)
    }

    pub fn set_exclusions(
        &self,
        id: &str,
        gitignore: Option<bool>,
        git: Option<bool>,
    ) -> Result<()> {
        self.edit_checked(|prefs, active| {
            let target = prefs.target_mut(id)?;
            ensure!(
                target.sharing.normal(),
                "通常同期のみに除外設定を適用できる"
            );
            ensure!(
                target.upstream().is_none(),
                "除外設定はデータを提供した機器で変更する"
            );
            ensure!(
                active.is_none_or(|(t, _)| t != id),
                "同期の完了後に除外設定を変更する"
            );
            let old = (target.gitignore, target.exclude_git);
            if let Some(enabled) = gitignore {
                target.gitignore = enabled;
            }
            if let Some(enabled) = git {
                target.exclude_git = enabled;
            }
            if old != (target.gitignore, target.exclude_git) {
                target.revise_policy()?;
            }
            Ok(())
        })?;
        self.inner().mark_changed(Some(id));
        self.publish();
        Ok(())
    }

    pub fn save_sync_range(
        &self,
        id: &str,
        before: &Binding,
        rules: crate::data::SendRules,
        keep: bool,
    ) -> Result<()> {
        self.edit_checked(|prefs, active| {
            ensure!(
                active.is_none_or(|(t, _)| t != id),
                "同期の完了後に設定を変更する"
            );
            let target = prefs.target_mut(id)?;
            ensure!(
                target.sharing.normal() && target.directory(),
                "通常のフォルダー同期にのみ設定できる"
            );
            let b = target
                .devices
                .iter_mut()
                .find(|b| {
                    b.peer == before.peer
                        && b.grant == before.grant
                        && b.via.is_none()
                        && b.direction != Direction::Both
                })
                .context("片方向の登録が変更された。設定画面を開き直す")?;
            ensure!(
                b.rules == before.rules
                    && b.keep_expired == before.keep_expired
                    && b.range_revision == before.range_revision,
                "同期範囲が変更された。設定画面を開き直す"
            );
            // Do not persist an edit a legacy peer could ignore. Its original
            // sender controls selection and its receiver controls retention.
            let needs_shared = if b.sends() {
                keep != b.keep_expired
            } else {
                rules != b.rules
            };
            ensure!(
                !needs_shared || b.remote_features.is_some_and(|f| f.shared_range.is_some()),
                "両端の N2K を更新して一度同期してから、同期範囲を変更する"
            );
            b.set_range(rules, keep)?;
            if b.mobile && rules.active() {
                // Only a successful negotiation can reopen a shortcut that
                // would otherwise bypass the phone's last confirmed limits.
                target.restrict_routes(&before.peer, true);
            }
            Ok(())
        })?;
        self.inner().mark_changed(Some(id));
        self.publish();
        Ok(())
    }

    pub fn open_folder(&self, id: &str) -> Result<()> {
        let target = self.inner().prefs.target(id)?.clone();
        let (folder, _) = target.folder()?;
        if let Some(uri) = target.profile.tree_uri.as_deref() {
            target.validate(&self.live_platform()?)?;
            return platform::open_folder(&target.location()?, Some(uri));
        }
        let expected = if target.scope.directory {
            target.scope.resolved.as_path()
        } else {
            target
                .scope
                .resolved
                .parent()
                .context("保存先が見つからない")?
        };
        ensure!(
            folder
                .canonicalize()
                .context("保存先のフォルダーが見つからない")?
                == expected,
            "参照先が変わったため開けない。保存先を確認する"
        );
        platform::open_folder(folder, None)
    }

    /// Change a local destination after explicit confirmation. Never move or
    /// delete files. The sync engine keys history by both roots, so the new
    /// folder gets a first reconciliation, including conflict preservation.
    pub fn relocate(&self, before: &Target, mut profile: Profile) -> Result<()> {
        ensure!(
            before.sharing.normal()
                || (before.sharing.is_backup() && before.devices.iter().all(|b| !b.sends())),
            "バックアップ元は登録し直す"
        );
        let id = &before.id;
        profile.selected = (!before.directory()).then(|| before.label());
        let candidate = Target::create(&self.live_platform()?, profile)?;
        ensure!(candidate.scope.directory, "保存先のフォルダーを選択する");
        candidate.validate_destination_file()?;
        self.edit_checked(|prefs, active| {
            ensure!(
                active.is_none_or(|(t, _)| t != id),
                "同期の完了後に保存先を変更する"
            );
            let old = prefs.target(id)?;
            ensure!(
                old.scope == before.scope
                    && old.profile.selected == before.profile.selected
                    && old.devices.len() == before.devices.len()
                    && old.devices.iter().all(|b| before
                        .binding(&b.peer)
                        .is_some_and(|prev| prev.grant == b.grant)),
                "同期対象の登録が変わった。保存先を選び直す"
            );
            prefs.check_destination(&candidate, Some(id))?;
            let target = prefs.target_mut(id)?;
            if target.scope == candidate.scope
                && target.profile.selected == candidate.profile.selected
            {
                return Ok(());
            }
            target.profile = candidate.profile;
            target.scope = candidate.scope;
            for b in &mut target.devices {
                b.last = None;
                b.peer_root = None;
                b.excluded = false;
            }
            Ok(())
        })?;
        self.stop_matching(id, None);
        self.inner().mark_changed(Some(id));
        self.publish();
        #[cfg(target_os = "android")]
        self.retain_folders()?;
        Ok(())
    }

    pub fn request(&self, id: &str) -> Result<()> {
        self.request_targets(Some(id), ScanRequest::Changes)
    }

    pub fn request_full(&self, id: &str) -> Result<()> {
        self.request_targets(Some(id), ScanRequest::Full)
    }

    pub fn request_all(&self) -> Result<()> {
        self.request_targets(None, ScanRequest::Changes)
    }

    fn request_targets(&self, id: Option<&str>, scan: ScanRequest) -> Result<()> {
        let mut data = self.inner();
        let Inner {
            prefs, schedule, ..
        } = &mut *data;
        let batch = id.is_none();
        if let Some(id) = id {
            prefs.target(id)?;
        } else if schedule.manual.values().any(|r| r.batch) {
            // Do not re-enqueue the first half of a batch on another pull.
            return Ok(());
        }
        let now = Instant::now();
        let mut eligible = false;
        let mut added = 0;
        for t in prefs
            .targets
            .iter()
            .filter(|t| t.enabled && id.is_none_or(|i| i == t.id))
        {
            for b in t.devices.iter().filter(|b| b.available()) {
                eligible = true;
                let key = (t.id.clone(), b.peer.clone());
                if schedule.queue_manual(key, b.host, batch, scan, now) {
                    added += 1;
                }
            }
        }
        ensure!(eligible, "同期できる機器がないか、一時停止中");
        if batch {
            schedule.batch_size = added;
        }
        self.publish();
        Ok(())
    }

    #[cfg(all(test, not(target_os = "android")))]
    fn cancel_batch(&self) {
        Self::cancel_batch_locked(&mut self.inner());
    }

    fn cancel_batch_locked(data: &mut Inner) {
        let until = Instant::now() + Duration::from_secs(data.prefs.interval);
        let Inner {
            schedule,
            status,
            task,
            ..
        } = &mut *data;
        schedule.manual.retain(|key, request| {
            if !request.batch {
                return true;
            }
            request.cancel_connection(task.as_ref());
            if request.phase == ManualPhase::Waiting {
                status.waiting.remove(key);
                status.errors.remove(key);
                schedule.failures.remove(key);
            }
            if request.phase == ManualPhase::Running
                && let Some((active, control)) = task.as_ref()
                && active == key
            {
                control.cancel();
            }
            schedule.requested.remove(key);
            if !schedule.dirty.contains(key) {
                schedule.next.insert(key.clone(), until);
            }
            false
        });
    }

    /// A batch only owns the remaining manual requests. Never pause an
    /// unrelated manual request or an automatic job already in progress.
    pub fn pause_batch(&self) -> Result<()> {
        let mut state = self.inner();
        let keys: Vec<_> = state
            .schedule
            .manual
            .iter()
            .filter(|(k, r)| {
                r.batch
                    && (r.phase == ManualPhase::Running
                        || state.task.as_ref().is_none_or(|(busy, _)| busy != *k))
            })
            .map(|(k, _)| k.clone())
            .collect();
        let mut next = state.prefs.clone();
        let affected: HashSet<_> = keys.iter().collect();
        for target in &mut next.targets {
            let includes = |b: &Binding| affected.contains(&(target.id.clone(), b.peer.clone()));
            if !target.devices.iter().any(includes) {
                continue;
            }
            // When all remaining links belong to this batch, make the
            // main Resume button sufficient and preserve individual pauses.
            if target.devices.iter().filter(|b| b.enabled).all(includes) {
                target.enabled = false;
            } else {
                for b in &mut target.devices {
                    if includes(b) {
                        b.enabled = false;
                    }
                }
            }
        }
        if next != state.prefs {
            next.save(&self.platform.state)?;
            state.prefs = next;
        }
        Self::cancel_batch_locked(&mut state);
        for (id, peer) in keys {
            self.index.invalidate(&id);
            Self::stop_locked(&mut state, &id, Some(&peer));
        }
        self.invalidate_watches();
        self.publish();
        Ok(())
    }

    fn stop_matching(&self, id: &str, peer: Option<&str>) {
        Self::stop_locked(&mut self.inner(), id, peer);
        self.publish();
    }

    fn stop_locked(state: &mut Inner, id: &str, peer: Option<&str>) {
        let matches = |(t, p): &Key| t == id && peer.is_none_or(|b| b == p);
        state.status.registrations.retain(|r| !matches(&r.key));
        if let Some((key, control)) = &state.schedule.dialing
            && matches(key)
            && state
                .task
                .as_ref()
                .is_none_or(|(busy, running)| matches(busy) || !control.same(running))
        {
            control.cancel();
        }
        if let Some((key, control)) = &state.task
            && matches(key)
        {
            control.cancel();
        }
        #[cfg(not(target_os = "android"))]
        if state
            .usb_host
            .selected
            .as_ref()
            .is_some_and(|(k, _)| matches(k))
        {
            state.usb_host.selected = None;
            if state.pair.is_none()
                && let Some(usb) = &state.usb
                && state.task.as_ref().is_none_or(|(_, task)| !task.same(usb))
            {
                usb.cancel();
            }
        }
        if state.task.is_none()
            && state.pair.is_none()
            && !state
                .prefs
                .targets
                .iter()
                .any(|t| t.enabled && t.devices.iter().any(|b| b.enabled && state.prefs.usb(b)))
            && let Some(usb) = &state.usb
        {
            usb.cancel();
        }
        state.status.seen.retain(|key, _| !matches(key));
        state.clips.discard(id, peer);
        if state
            .status
            .receipt
            .as_ref()
            .is_some_and(|receipt| receipt.target == id)
        {
            state.status.receipt = None;
        }
        state.schedule.backup_proofs.retain(|k, _| k.0 != id);
        state.schedule.requested.retain(|k, _| !matches(k));
        let Inner { schedule, task, .. } = &mut *state;
        schedule.manual.retain(|key, request| {
            if matches(key) {
                request.cancel_connection(task.as_ref());
                return false;
            }
            true
        });
        state.schedule.dirty.retain(|k| !matches(k));
        state.schedule.failures.retain(|k, _| !matches(k));
        state.status.waiting.retain(|k| !matches(k));
        state.status.errors.retain(|k, _| !matches(k));
        state.schedule.next.retain(|k, _| !matches(k));
    }

    pub fn toggle(&self, id: &str, peer: Option<&str>, enabled: bool) -> Result<()> {
        let mut state = self.inner();
        ensure!(
            state
                .pair
                .as_ref()
                .is_none_or(|p| p.staging.as_deref() != Some(id)),
            "登録処理の完了を待つ"
        );
        let mut next = state.prefs.clone();
        let target = next.target_mut(id)?;
        if let Some(peer) = peer {
            target
                .devices
                .iter_mut()
                .find(|d| d.peer == peer)
                .context("登録済みの機器がない")?
                .enabled = enabled;
        } else {
            target.enabled = enabled;
        }
        next.save(&self.platform.state)?;
        state.prefs = next;
        Self::stop_locked(&mut state, id, peer);
        self.index.invalidate(id);
        self.invalidate_watches();
        if enabled {
            state.mark_links(Some(id), peer, false);
        }
        self.publish();
        Ok(())
    }
    pub fn remove(&self, id: &str, peer: Option<&str>) -> Result<()> {
        self.edit_checked(|settings, active| {
            // The document provider can be between backing up an existing file
            // and publishing its replacement. Never revoke its URI mid-commit.
            ensure!(
                !active.is_some_and(|(t, p)| t == id && peer.is_none_or(|b| b == p)),
                "同期中の登録は解除できない。同期を中止するか、完了後に解除する"
            );
            if let Some(peer) = peer {
                let target = settings.target_mut(id)?;
                if target.binding(peer).is_some_and(|b| !b.mobile)
                    && !target.blocked_peers.iter().any(|p| p == peer)
                {
                    target.blocked_peers.push(peer.to_owned());
                }
                if target.binding(peer).is_some() {
                    target.free_space = false;
                    target.devices.retain(|d| d.peer != peer);
                    settings
                        .targets
                        .retain(|t| t.id != id || !t.sharing.is_clipboard());
                }
            } else {
                settings.targets.retain(|t| t.id != id);
            }
            settings
                .routes
                .retain(|peer, _| settings.targets.iter().any(|t| t.binding(peer).is_some()));
            Ok(())
        })?;
        self.stop_matching(id, peer);

        let remaining = self.inner().prefs.target(id).ok().cloned();
        self.index.retire(id, remaining.as_ref())?;
        #[cfg(target_os = "android")]
        self.retain_folders()?;
        Ok(())
    }
}
