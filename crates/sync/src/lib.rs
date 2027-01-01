//! Two-party, non-deleting synchronization over an already authenticated byte stream.
//! The caller owns peer authentication, I/O timeouts and closing the stream on failure.

#![forbid(unsafe_code)]

pub mod archive;
mod delta;
mod disk;
mod documents;
mod gitignore;
mod history;
pub mod inventory;
mod lanes;
mod manifest;
mod names;
mod one_way;
mod plan;
mod transfer;
mod wire;

use std::{
    io::{BufReader, Read, Write},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};

use crate::{
    disk::Root,
    history::History,
    plan::{Plan, Resolution},
    wire::Hello,
};
pub use delta::{Delta, DeltaReport, IndexedFile};
pub use disk::{ReceiverFiles, contains_path, validate_destination_file};
pub use documents::{DocumentStage, DocumentTree, validate_document_file};
pub use gitignore::gitignore_ancestors;
pub use history::restore_legacy_history;
pub use lanes::{Duplex, Lane, LaneSetup};
pub use names::{component as validate_file_name, key as file_name_key};
pub use one_way::{OneWay, SourceFile, WindowBaseline};

type Digest = [u8; 32];
const BUFFER: usize = 256 * 1024;
const BLOCK: usize = 1024 * 1024;
const CHECKPOINT_BLOCKS: usize = 64;
const CHECKPOINT_BYTES: u64 = (CHECKPOINT_BLOCKS * BLOCK) as u64;

// All syncs share a bounded pool. Keep rayon work out of the UI and
// unrelated global executors, including nested BLAKE3 parallel hashing.
fn hash_pool() -> Result<&'static rayon::ThreadPool> {
    static POOL: std::sync::OnceLock<rayon::ThreadPool> = std::sync::OnceLock::new();
    static START: std::sync::Mutex<()> = std::sync::Mutex::new(());
    if let Some(pool) = POOL.get() {
        return Ok(pool);
    }
    let _guard = START.lock().unwrap_or_else(|err| err.into_inner());
    if POOL.get().is_none() {
        let limit = if cfg!(target_os = "android") { 4 } else { 8 };
        let threads = std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(limit);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|n| format!("n2k-hash-{n}"))
            .build()
            .context("同期ワーカーを起動できない")?;
        return Ok(POOL.get_or_init(|| pool));
    }
    POOL.get().context("同期ワーカーが未初期化")
}

/// Both endpoints must independently choose the same direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Mode {
    Both = 0,
    HostToGuest = 1,
    GuestToHost = 2,
}

/// Settings chosen before pairing. The data source can be either end of the
/// authenticated connection, independently of which endpoint listens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Policy {
    pub source_is_host: bool,
    pub exclude_git: bool,
    pub prefer_source: bool,
}

/// A previously synchronized link to the same item on a shared relay.
/// Both values come from the caller's local authenticated registration.
#[derive(Clone, Debug)]
pub struct Relay {
    /// The shared relay's authenticated device ID and item ID, excluding the
    /// pair-specific grant. This must identify the same item on both PCs.
    pub item_id: String,
    /// The exact Options::peer_id used for the relay, including its grant.
    pub peer_id: String,
    /// The last root reported by the relay in a successful session.
    pub peer_root: [u8; 32],
}

#[derive(Clone, Debug)]
pub struct Options {
    /// An existing local file or folder. A file limits both peers to that name.
    /// With [`sync_documents`], the exact persisted content URI of the folder.
    pub root: PathBuf,
    /// A private application directory, disjoint from the synchronized tree.
    pub state_dir: PathBuf,
    /// Stable identity established by the authenticated transport.
    pub peer_id: String,
    pub is_host: bool,
    pub mode: Mode,
    /// The source's .gitignore setting, agreed by both endpoints.
    pub gitignore: bool,
    /// None retains the legacy exchange, including its combined exclusions.
    pub policy: Option<Policy>,
    /// Optional per-destination selection. Only for one-way folder grants.
    pub one_way: Option<OneWay>,
    /// Optional shared baseline for a direct connection. Never changes
    /// the scope, credentials, or destination of the direct session.
    pub relay: Option<Relay>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Scanning,
    Comparing,
    Sending,
    Receiving,
    Finishing,
}

/// Counts for both directions combined. Byte counts exclude protocol overhead
/// and chunks reused from the destination. Totals become known after planning.
#[derive(Clone, Debug)]
pub struct Progress {
    pub phase: Phase,
    pub path: String,
    pub completed_files: u64,
    pub total_files: u64,
    pub transferred_bytes: u64,
    pub total_bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    /// Opaque identifier for this peer's selected root, not a pathname.
    pub peer_root: [u8; 32],
    /// A rule on either side excludes the selection itself (including a
    /// single file). No manifest or file data was exchanged in this case.
    pub excluded: bool,
    /// A received rule file may change the set of approved paths on retry.
    pub received_rules: bool,
    pub sent_files: u64,
    pub received_files: u64,
    pub skipped_files: u64,
    pub conflicts: u64,
    pub sent_bytes: u64,
    pub received_bytes: u64,
    pub reused_bytes: u64,
    pub created_dirs: u64,
    /// Relative names of preserved versions, capped at 128 for display.
    pub conflict_paths: Vec<String>,
}

struct Monitor<'a> {
    report: &'a dyn Fn(Progress),
    cancel: &'a AtomicBool,
    progress: Progress,
    last: Option<Instant>,
}

fn check(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "同期を中止した");
    Ok(())
}

struct Heartbeat<'a> {
    last: Instant,
    send: &'a mut dyn FnMut() -> Result<()>,
}

impl<'a> Heartbeat<'a> {
    fn new(send: &'a mut dyn FnMut() -> Result<()>) -> Self {
        Self {
            last: Instant::now(),
            send,
        }
    }

    fn tick(&mut self) -> Result<()> {
        if self.last.elapsed() >= Duration::from_secs(15) {
            (self.send)()?;
            self.last = Instant::now();
        }
        Ok(())
    }
}

impl<'a> Monitor<'a> {
    fn new(report: &'a dyn Fn(Progress), cancel: &'a AtomicBool) -> Self {
        Self {
            report,
            cancel,
            progress: Progress {
                phase: Phase::Scanning,
                path: String::new(),
                completed_files: 0,
                total_files: 0,
                transferred_bytes: 0,
                total_bytes: 0,
            },
            last: None,
        }
    }

    fn at(&mut self, phase: Phase, path: &str) -> Result<()> {
        check(self.cancel)?;
        if self.progress.phase != phase
            || self
                .last
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(80))
        {
            self.progress.phase = phase;
            self.progress.path = path.to_owned();
            (self.report)(self.progress.clone());
            self.last = Some(Instant::now());
            check(self.cancel)?;
        }
        Ok(())
    }
}

/// Run once on each side of the same authenticated connection. The host starts
/// each negotiation round. Data travels in two ordered batches. Large local
/// rebuilds send progress checkpoints. A failure can leave completed files in place.
pub fn sync<S: Read + Write>(
    stream: &mut S,
    options: &Options,
    report: impl Fn(Progress),
    cancel: &AtomicBool,
) -> Result<Summary> {
    sync_selected(stream, options, None, report, cancel)
}

/// Like [`sync`], with an optional single filename pinned to this endpoint.
/// With a directory root, only that direct child can be synchronized, even
/// when relaying it to a peer that selected an entire directory. With a file
/// root, the exact filename must match. Passing `None` preserves [`sync`].
pub fn sync_selected<S: Read + Write>(
    stream: &mut S,
    options: &Options,
    selected: Option<&str>,
    report: impl Fn(Progress),
    cancel: &AtomicBool,
) -> Result<Summary> {
    run(
        stream,
        options,
        || Root::open(options),
        selected,
        None,
        report,
        cancel,
        None,
        None,
    )
    .map(|(summary, _)| summary)
}

/// Like [`sync`], operating directly on the granted document tree. The caller
/// must bind `tree` to the exact content URI stored in [`Options::root`] and
/// keep its private [`Options::state_dir`] outside that tree. Only the root
/// identifier derived from the URI is exchanged with the peer.
pub fn sync_documents<S: Read + Write>(
    stream: &mut S,
    options: &Options,
    tree: Arc<dyn DocumentTree>,
    report: impl Fn(Progress),
    cancel: &AtomicBool,
) -> Result<Summary> {
    sync_documents_selected(stream, options, tree, None, report, cancel)
}

/// Like [`sync_documents`], optionally limited to a direct child by its exact
/// display name. The persisted grant and [`Options::root`] still identify the
/// folder. The filename is never interpreted as a URI or a path.
pub fn sync_documents_selected<S: Read + Write>(
    stream: &mut S,
    options: &Options,
    tree: Arc<dyn DocumentTree>,
    selected: Option<&str>,
    report: impl Fn(Progress),
    cancel: &AtomicBool,
) -> Result<Summary> {
    run(
        stream,
        options,
        || Root::documents(options, tree),
        selected,
        None,
        report,
        cancel,
        None,
        None,
    )
    .map(|(summary, _)| summary)
}

/// Run after the application has negotiated delta support on this authenticated
/// session. Either endpoint can require a full scan. A hint is always relative
/// to the registered root, and never establishes a new scope or permission.
pub fn sync_delta<S: Read + Write>(
    stream: &mut S,
    options: &Options,
    tree: Option<Arc<dyn DocumentTree>>,
    selected: Option<&str>,
    delta: &Delta,
    report: impl Fn(Progress),
    cancel: &AtomicBool,
) -> Result<(Summary, DeltaReport)> {
    run(
        stream,
        options,
        || match tree {
            Some(tree) => Root::documents(options, tree),
            None => Root::open(options),
        },
        selected,
        Some(delta),
        report,
        cancel,
        None,
        None,
    )
}

/// Use only after both authenticated endpoints negotiated fast sync v1.
/// USB callers supply a setup that returns no additional connections.
#[allow(clippy::too_many_arguments)]
pub fn sync_fast<S: Read + Write>(
    stream: &mut S,
    options: &Options,
    tree: Option<Arc<dyn DocumentTree>>,
    selected: Option<&str>,
    delta: &Delta,
    report: impl Fn(Progress),
    cancel: &AtomicBool,
    lanes: &mut dyn LaneSetup,
) -> Result<(Summary, DeltaReport)> {
    run(
        stream,
        options,
        || match tree {
            Some(tree) => Root::documents(options, tree),
            None => Root::open(options),
        },
        selected,
        Some(delta),
        report,
        cancel,
        Some(lanes),
        None,
    )
}

/// Use only after both authenticated peers negotiated sparse one-way windows.
/// A deadline requests another selection even without filesystem hints. The
/// caller loads the previous successful selection for this grant and root
/// only when either side requests a comparison. Missing evidence on either
/// endpoint forces both to inspect every selected file.
#[allow(clippy::too_many_arguments)]
pub fn sync_windowed<S: Read + Write>(
    stream: &mut S,
    options: &Options,
    tree: Option<Arc<dyn DocumentTree>>,
    selected: Option<&str>,
    delta: &Delta,
    report: impl Fn(Progress),
    cancel: &AtomicBool,
    lanes: Option<&mut dyn LaneSetup>,
    reselect: bool,
    load: &dyn Fn() -> Result<Option<WindowBaseline>>,
) -> Result<(Summary, DeltaReport)> {
    ensure!(options.one_way.is_some(), "片方向の同期範囲が未指定");
    run(
        stream,
        options,
        || match tree {
            Some(tree) => Root::documents(options, tree),
            None => Root::open(options),
        },
        selected,
        Some(delta),
        report,
        cancel,
        lanes,
        Some(one_way::WindowRequest { reselect, load }),
    )
}

#[allow(clippy::too_many_arguments)]
fn run<S: Read + Write>(
    stream: &mut S,
    options: &Options,
    open: impl FnOnce() -> Result<Root>,
    selected: Option<&str>,
    delta: Option<&Delta>,
    report: impl Fn(Progress),
    cancel: &AtomicBool,
    lanes: Option<&mut dyn LaneSetup>,
    window_request: Option<one_way::WindowRequest<'_>>,
) -> Result<(Summary, DeltaReport)> {
    let mut monitor = Monitor::new(&report, cancel);
    let fast = lanes.is_some();
    monitor.at(Phase::Scanning, "")?;
    let mut root = open()?;
    if let Some(name) = selected {
        root.select_file(name)?;
    }
    let host = options.is_host;
    let mut stream = BufReader::with_capacity(BUFFER, stream);
    let local = Hello::new(options, &root);
    let remote = wire::exchange(&mut stream, host, |w| local.write(w), Hello::read)
        .context("相手と同期条件を交換できなかった")?;
    let selection = local.negotiate(&remote)?;
    let mut history = History::open(options, &local, &remote)?;
    let scan = match (delta, window_request) {
        (Some(request), Some(window)) => {
            window.negotiate(&mut stream, host, request, !history.exists()?, cancel)?
        }
        (Some(request), None) => delta::Scope::negotiate(
            &mut stream,
            host,
            request,
            !history.exists()?
                || ((selection.is_some() || options.one_way.is_some())
                    && !request.paths.is_empty()),
            cancel,
        )?,
        (None, _) => delta::Scan::Full,
    };
    let (mut scope, previous_window) = match scan {
        delta::Scan::Idle => {
            monitor.at(Phase::Finishing, "")?;
            return Ok((
                Summary {
                    peer_root: remote.id,
                    ..Summary::default()
                },
                DeltaReport::default(),
            ));
        }
        delta::Scan::Full => (None, None),
        delta::Scan::Window(previous) => (None, Some(previous)),
        delta::Scan::Partial(scope) => {
            ensure!(selection.is_none(), "単一ファイルを差分の範囲にできない");
            ensure!(
                options.one_way.is_none(),
                "片方向の同期範囲を部分走査で判定できない"
            );
            (Some(scope), None)
        }
    };
    let initial = history.negotiate(&mut stream, options, &local)?;
    let resolution = Resolution {
        mode: options.mode,
        prefer_host: !initial
            || options
                .policy
                .is_none_or(|p| p.prefer_source == p.source_is_host),
    };
    let gitignore = local.gitignore || remote.gitignore;
    let source = options.policy.is_none_or(|p| p.source_is_host == host);
    let agree_rules =
        gitignore && options.policy.is_some() && options.mode == Mode::Both && selection.is_none();
    let filter = gitignore::Filter {
        read_rules: gitignore && (source || agree_rules),
        source,
        resolution: agree_rules.then_some(resolution),
        exclude_git: options
            .policy
            .map_or(gitignore, |policy| policy.exclude_git),
    };
    let filtered = gitignore || filter.exclude_git;
    let mut full = scope.is_none() && previous_window.is_none();
    let preapproved = filtered || !full || options.one_way.is_some();
    let mut window = None;
    let (approved, mut peer_approved, checks) = if preapproved {
        let Some((mut ours, mut theirs, checks)) = gitignore::select(
            &mut stream,
            host,
            &root,
            gitignore::Selection {
                selected: selection,
                filter,
                history: &history,
                scope: scope.as_mut(),
            },
            &mut monitor,
        )?
        else {
            monitor.at(Phase::Finishing, "")?;
            return Ok((
                Summary {
                    peer_root: remote.id,
                    excluded: true,
                    ..Summary::default()
                },
                DeltaReport {
                    full,
                    ..DeltaReport::default()
                },
            ));
        };
        if let Some(policy) = options.one_way {
            let (from, to) = if source {
                (&mut ours, &mut theirs)
            } else {
                (&mut theirs, &mut ours)
            };
            let mut selection = policy.select(
                &mut stream,
                host,
                source.then_some(&root),
                from,
                to,
                &mut monitor,
            )?;
            if let Some((previous, request)) = previous_window.zip(delta) {
                full = !selection.narrow(
                    &mut stream,
                    host,
                    from,
                    to,
                    &previous,
                    request,
                    &history,
                    cancel,
                )?;
            }
            window = Some(selection);
        }
        (Some(ours), Some(theirs), checks)
    } else {
        (None, None, gitignore::Checks::default())
    };
    let can_send = match options.mode {
        Mode::HostToGuest => host,
        Mode::GuestToHost => !host,
        Mode::Both => true,
    };
    let mut mine = manifest::scan(
        &root,
        selection,
        approved,
        &history,
        &mut monitor,
        &|path| {
            fast && can_send
                && peer_approved
                    .as_ref()
                    .is_none_or(|paths| !paths.contains_key(path))
        },
        || wire::scan_status(&mut stream, host, false, cancel),
    )?;
    let other = if fast {
        checks.verify(&root, cancel, || {
            wire::scan_status(&mut stream, host, false, cancel)
        })?;
        wire::scan_status(&mut stream, host, true, cancel)?;
        let mut peer = wire::exchange(
            &mut stream,
            host,
            |w| wire::write_manifest(w, &mine, preapproved, true, cancel),
            |r| {
                wire::read_manifest(
                    r,
                    selection,
                    peer_approved.take(),
                    history.uses_relay(),
                    true,
                    cancel,
                )
            },
        )?;
        manifest::resolve(&root, &mut mine, &mut peer, options, &mut monitor, || {
            wire::scan_status(&mut stream, host, false, cancel)
        })?;
        Some(peer)
    } else {
        None
    };
    monitor.progress.completed_files = 0;
    monitor.at(Phase::Comparing, "")?;
    checks.verify(&root, cancel, || {
        wire::scan_status(&mut stream, host, false, cancel)
    })?;
    wire::scan_status(&mut stream, host, true, cancel)?;
    let theirs = if let Some(mut peer) = other {
        wire::digests(&mut stream, host, &mine, &mut peer, cancel)?;
        peer
    } else {
        wire::exchange(
            &mut stream,
            host,
            |w| wire::write_manifest(w, &mine, preapproved, false, cancel),
            |r| {
                wire::read_manifest(
                    r,
                    selection,
                    peer_approved,
                    history.uses_relay(),
                    false,
                    cancel,
                )
            },
        )
        .context("ファイル一覧を交換できなかった")?
    };
    let (pc, guest) = if host {
        (&mine, &theirs)
    } else {
        (&theirs, &mine)
    };
    if let Some(name) = selection {
        match options.mode {
            Mode::HostToGuest => ensure!(
                pc.contains_key(name),
                "ホスト側に送信するファイルがない {name}"
            ),
            Mode::GuestToHost => ensure!(
                guest.contains_key(name),
                "ゲスト側に送信するファイルがない {name}"
            ),
            Mode::Both => ensure!(
                pc.contains_key(name) || guest.contains_key(name),
                "選択中のファイルがなくなった {name}"
            ),
        }
    }
    let (reserved, budget) = window
        .as_mut()
        .map(|w| {
            (
                std::mem::take(&mut w.reserved),
                std::mem::take(&mut w.omitted_budget),
            )
        })
        .unwrap_or_default();
    let mut plan = Plan::build(resolution, pc, guest, reserved, budget, cancel)?;
    if let Some(window) = &window {
        window.verify(
            if source { &mine } else { &theirs },
            source,
            &history,
            &mut plan,
            cancel,
        )?;
    }
    history.validate(&plan, scope.as_ref(), cancel)?;
    wire::agree(&mut stream, host, &plan.fingerprint())?;
    let mut published = transfer::PublicationLog::default();
    let result = lanes::execute(
        &mut stream,
        lanes,
        host,
        &root,
        &plan,
        &mut monitor,
        remote.id,
        delta.map(|_| &mut published),
    )?;
    monitor.at(Phase::Finishing, "")?;
    if let Some(window) = &window {
        if source {
            window.recheck(&root, cancel, || {
                wire::scan_status(&mut stream, host, false, cancel)
            })?;
            checks.verify(&root, cancel, || {
                wire::scan_status(&mut stream, host, false, cancel)
            })?;
        }
        wire::scan_status(&mut stream, host, true, cancel)?;
    }
    plan.resolve_deferred()?;
    let changed = history.merge(&plan, scope, cancel)?;
    let staged = changed.then(|| history.stage(cancel)).transpose()?;
    wire::agree(&mut stream, host, b"ready")?;
    if let Some(staged) = staged {
        history.commit(staged)?;
    }
    wire::agree(&mut stream, host, b"saved")?;
    let details = if delta.is_some() {
        let mut details = DeltaReport::new(full, host, &plan, &mine, &theirs, published);
        if let Some(window) = window {
            details.source_files = Some(window.files);
            details.source_absent = window.absent;
            details.receiver_existing = Some(window.receiver_existing);
            details.out_of_range_dirs = window.out_of_range_dirs;
            details.source_time = Some(window.time);
        }
        details
    } else {
        DeltaReport::default()
    };
    Ok((result, details))
}
