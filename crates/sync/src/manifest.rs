use cap_fs_ext::MetadataExt;
use std::{collections::BTreeMap, io::Read, sync::OnceLock, time::SystemTime};
mod workers;
use workers::Reads;

use anyhow::{Context, Result, ensure};

use crate::{
    BLOCK, Digest, Heartbeat, Monitor, Phase, check,
    disk::{Folder, Root},
    gitignore::Paths,
    history::{History, Previous},
    names,
};

pub const MAX_ENTRIES: usize = 150_000;
pub const MAX_NAMES: usize = 24 * 1024 * 1024;
const MAX_BLOCKS: u64 = 1_048_576;

pub type Manifest = BTreeMap<String, Entry>;

#[derive(Debug)]
pub enum Entry {
    Dir,
    File(Record),
}

#[derive(Debug)]
pub struct FileHashes {
    pub hash: Digest,
    pub blocks: Vec<Digest>,
}

#[derive(Debug)]
pub struct Record {
    // Only a file absent on the destination may acquire its hash during send.
    pub deferred: Option<OnceLock<Box<FileHashes>>>,
    pub identity: Option<(u64, u64)>,
    pub size: u64,
    pub hash: Digest,
    pub blocks: Vec<Digest>,
    pub previous: Previous,
    /// Only used for local mutation checks. Never used to decide equality.
    pub modified: Option<SystemTime>,
}

impl Record {
    pub fn block_len(&self, index: usize) -> usize {
        (self.size - (index as u64 * BLOCK as u64)).min(BLOCK as u64) as usize
    }
}

/// Bound path storage, per-entry overhead and block indexes before allocation.
/// Apply the same limits to local scans and untrusted remote manifests.
#[derive(Default)]
pub struct Budget {
    entries: usize,
    bytes: usize,
    blocks: u64,
}

impl Budget {
    pub fn name(&mut self, path: &str) -> Result<()> {
        names::relative(path)?;
        self.entries += 1;
        self.bytes += path.len();
        ensure!(
            self.entries <= MAX_ENTRIES && self.bytes <= MAX_NAMES,
            "ファイル一覧の上限を超えた"
        );
        Ok(())
    }

    pub fn blocks(&mut self, size: u64) -> Result<usize> {
        let count = size.div_ceil(BLOCK as u64);
        self.blocks += count;
        ensure!(self.blocks <= MAX_BLOCKS, "合計ブロック数が上限を超えた");
        Ok(if count < 2 { 0 } else { count as usize })
    }
}

pub fn scan(
    root: &Root,
    selection: Option<&str>,
    approved: Option<Paths>,
    history: &History,
    monitor: &mut Monitor<'_>,
    can_defer: &dyn Fn(&str) -> bool,
    mut heartbeat: impl FnMut() -> Result<()>,
) -> Result<Manifest> {
    workers::with_reads(monitor.cancel, |reads| {
        let mut scanner = Scanner {
            manifest: Manifest::new(),
            budget: Budget::default(),
            history,
            monitor,
            heartbeat: Heartbeat::new(&mut heartbeat),
            reads,
            can_defer,
        };
        if let Some(approved) = approved {
            scanner.approved(root, approved)?;
        } else {
            match selection {
                Some(name) if root.base.listing()?.selected(name)? => {
                    scanner.budget.name(name)?;
                    scanner
                        .file(&root.base, name, name)
                        .with_context(|| format!("読み込み失敗 {name}"))?;
                }
                Some(_) => (),
                None => scanner.folder(&root.base, "")?,
            }
        }
        scanner.reads.drain(
            &mut scanner.manifest,
            &mut scanner.heartbeat,
            &mut *scanner.monitor,
        )?;
        Ok(scanner.manifest)
    })
}

struct Scanner<'a, 'm, 's, 'pool> {
    manifest: Manifest,
    budget: Budget,
    history: &'a History,
    monitor: &'a mut Monitor<'m>,
    heartbeat: Heartbeat<'a>,
    reads: Reads<'s, 'pool>,
    can_defer: &'a dyn Fn(&str) -> bool,
}

impl Scanner<'_, '_, '_, '_> {
    fn tick(&mut self, path: &str) -> Result<()> {
        self.monitor.at(Phase::Scanning, path)?;
        self.heartbeat.tick()
    }

    fn folder(&mut self, folder: &Folder, parent: &str) -> Result<()> {
        folder.listing()?.visit(|name, directory| {
            let directory =
                directory.with_context(|| format!("リンクや特殊ファイルは同期できない {name}"))?;
            if !directory && names::is_stage(&name) {
                return Ok(());
            }
            let path = names::join(parent, &name);
            self.tick(&path)?;
            self.budget.name(&path)?;
            if directory {
                let child = folder
                    .child(&name)
                    .with_context(|| format!("フォルダーを開けない {path}"))?;
                self.manifest.insert(path.clone(), Entry::Dir);
                self.folder(&child, &path)?;
            } else {
                self.file(folder, &name, &path)
                    .with_context(|| format!("読み込み失敗 {path}"))?;
            }
            Ok(())
        })
    }

    // The peer can only remove names from the original local walk. Keep just
    // one parent handle open while hashing immediate siblings in path order.
    fn approved(&mut self, root: &Root, paths: Paths) -> Result<()> {
        let mut parent = String::new();
        let mut folder = root.base.clone();
        for (path, directory) in paths {
            self.tick(&path)?;
            if directory {
                self.manifest.insert(path, Entry::Dir);
                continue;
            }
            let (dir, name) = names::split(&path);
            if dir != parent {
                folder = root.parent(&path)?.0;
                dir.clone_into(&mut parent);
            }
            self.file(&folder, name, &path)
                .with_context(|| format!("読み込み失敗 {path}"))?;
        }
        Ok(())
    }

    fn file(&mut self, folder: &Folder, name: &str, path: &str) -> Result<()> {
        let file = folder.read_file(name)?;
        let md = file.metadata()?;
        let size = md.len();
        let modified = md.modified().ok().map(|time| time.into_std());
        self.budget.blocks(size)?;
        let previous = self.history.get(path)?;
        // Native Windows reads exclude open writers (see Folder::read_file).
        // A stable identity is checked again before and after sending. Providers
        // and other platforms use the existing full scan and revalidation.
        let stable = (self.can_defer)(path)
            && cfg!(windows)
            && matches!(folder, Folder::Native(_))
            && modified.is_some()
            && md.ino() != 0
            && !name.eq_ignore_ascii_case(".gitignore");
        let record = Record {
            size,
            hash: [0; 32],
            blocks: Vec::new(),
            previous,
            modified,
            identity: stable.then(|| (md.dev(), md.ino())),
            deferred: stable.then(OnceLock::new),
        };
        self.manifest.insert(path.to_owned(), Entry::File(record));
        if !stable {
            self.reads.submit(
                path,
                file,
                size,
                &mut self.manifest,
                &mut self.heartbeat,
                self.monitor,
            )?;
        }
        Ok(())
    }
}

/// The peer can only affect which approved files require a second pass.
/// Neither the scope nor the direction can be expanded here.
pub fn resolve(
    root: &Root,
    mine: &mut Manifest,
    peer: &mut Manifest,
    options: &crate::Options,
    monitor: &mut Monitor<'_>,
    mut heartbeat: impl FnMut() -> Result<()>,
) -> Result<()> {
    let send = |host| match options.mode {
        crate::Mode::Both => true,
        crate::Mode::HostToGuest => host,
        crate::Mode::GuestToHost => !host,
    };
    for (path, entry) in peer.iter_mut() {
        check(monitor.cancel)?;
        if let Entry::File(file) = entry
            && (!send(!options.is_host) || mine.contains_key(path))
        {
            file.deferred = None;
        }
    }
    let mut beat = Heartbeat::new(&mut heartbeat);
    workers::with_reads(monitor.cancel, |mut reads| {
        let mut current = String::new();
        let mut dir = root.base.clone();
        // Only a peer entry can turn a deferred send into a comparison.
        // Borrow the peer's keys instead of duplicating the entire path list.
        for path in peer.keys() {
            let Some(Entry::File(record)) = mine.get_mut(path) else {
                continue;
            };
            if record.deferred.take().is_none() {
                continue;
            }
            monitor.at(Phase::Scanning, path)?;
            beat.tick()?;
            let (parent, name) = names::split(path);
            if current != parent {
                dir = root.directory(parent)?;
                parent.clone_into(&mut current);
            }
            let file = dir.read_file(name)?;
            let md = file.metadata()?;
            ensure!(
                record.identity == Some((md.dev(), md.ino()))
                    && record.size == md.len()
                    && record.modified == md.modified().ok().map(|time| time.into_std()),
                "走査中にファイルが変更された {path}"
            );
            reads.submit(path, file, record.size, mine, &mut beat, monitor)?;
        }
        reads.drain(mine, &mut beat, monitor)
    })
}

#[cfg(all(windows, test))]
#[test]
fn native_new_files_skip_the_content_scan_but_existing_files_do_not() -> Result<()> {
    use crate::{Mode, Options, wire::Hello};
    use std::{fs, sync::atomic::AtomicBool};
    let temp = tempfile::tempdir()?;
    let opts = Options {
        root: temp.path().join("files"),
        state_dir: temp.path().join("state"),
        is_host: true,
        mode: Mode::Both,
        gitignore: false,
        policy: None,
        one_way: None,
        relay: None,
        peer_id: "other".into(),
    };
    fs::create_dir(&opts.root)?;
    fs::write(opts.root.join("added"), b"new file")?;
    fs::write(opts.root.join("both"), b"existing file")?;
    let root = Root::open(&opts)?;
    let hello = Hello::new(&opts, &root);
    let history = History::open(&opts, &hello, &hello)?;
    let cancel = AtomicBool::new(false);
    let mut monitor = Monitor::new(&|_| {}, &cancel);
    let mut mine = scan(&root, None, None, &history, &mut monitor, &|_| true, || {
        Ok(())
    })?;
    // Only completed body reads count towards scanning progress.
    assert_eq!(monitor.progress.completed_files, 0);
    let mut peer = scan(
        &root,
        Some("both"),
        None,
        &history,
        &mut monitor,
        &|_| true,
        || Ok(()),
    )?;
    resolve(&root, &mut mine, &mut peer, &opts, &mut monitor, || Ok(()))?;
    assert_eq!(monitor.progress.completed_files, 1);
    let Entry::File(new) = &mine["added"] else {
        unreachable!()
    };
    assert!(
        new.deferred
            .as_ref()
            .is_some_and(|slot| slot.get().is_none())
    );
    let Entry::File(existing) = &mine["both"] else {
        unreachable!()
    };
    assert!(existing.deferred.is_none());
    assert_eq!(&existing.hash, blake3::hash(b"existing file").as_bytes());
    Ok(())
}
