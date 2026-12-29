//! Two-party, non-deleting synchronization over an already authenticated byte stream.
//! The caller owns peer authentication, I/O timeouts and closing the stream on failure.

#![forbid(unsafe_code)]

mod disk;
mod documents;
mod history;
mod manifest;
mod names;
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

use crate::{disk::Root, history::History, plan::Plan, wire::Hello};
pub use documents::{DocumentStage, DocumentTree};
pub use names::component as validate_file_name;

type Digest = [u8; 32];
const BUFFER: usize = 256 * 1024;
const BLOCK: usize = 1024 * 1024;
const CHECKPOINT_BLOCKS: usize = 64;
const CHECKPOINT_BYTES: u64 = (CHECKPOINT_BLOCKS * BLOCK) as u64;

/// Both endpoints must independently choose the same direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Mode {
    Both = 0,
    HostToGuest = 1,
    GuestToHost = 2,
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
        report,
        cancel,
    )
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
        report,
        cancel,
    )
}

fn run<S: Read + Write>(
    stream: &mut S,
    options: &Options,
    open: impl FnOnce() -> Result<Root>,
    selected: Option<&str>,
    report: impl Fn(Progress),
    cancel: &AtomicBool,
) -> Result<Summary> {
    let mut monitor = Monitor::new(&report, cancel);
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
    let history = History::open(options, &local, &remote)?;
    let mine = manifest::scan(&root, selection, &history, &mut monitor, || {
        wire::scan_status(&mut stream, host, false, cancel)
    })?;
    monitor.progress.completed_files = 0;
    monitor.at(Phase::Comparing, "")?;
    wire::scan_status(&mut stream, host, true, cancel)?;
    let theirs = wire::exchange(
        &mut stream,
        host,
        |w| wire::write_manifest(w, &mine, cancel),
        |r| wire::read_manifest(r, selection, cancel),
    )
    .context("ファイル一覧を交換できなかった")?;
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
    let plan = Plan::build(options.mode, pc, guest, cancel)?;
    wire::agree(&mut stream, host, &plan.fingerprint())?;
    let result = transfer::execute(&mut stream, host, &root, &plan, &mut monitor)?;
    monitor.at(Phase::Finishing, "")?;
    let staged = history.stage(&plan, cancel)?;
    wire::agree(&mut stream, host, b"ready")?;
    history.commit(staged)?;
    wire::agree(&mut stream, host, b"saved")?;
    Ok(result)
}
