use std::{collections::BTreeMap, io::Read, time::SystemTime};

use anyhow::{Context, Result, ensure};

use crate::{
    BLOCK, Digest, Heartbeat, Monitor, Phase,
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
pub struct Record {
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
    mut heartbeat: impl FnMut() -> Result<()>,
) -> Result<Manifest> {
    let mut scanner = Scanner {
        manifest: Manifest::new(),
        budget: Budget::default(),
        history,
        monitor,
        heartbeat: Heartbeat::new(&mut heartbeat),
        buffer: vec![0u8; BLOCK],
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
    Ok(scanner.manifest)
}

struct Scanner<'a, 'm> {
    manifest: Manifest,
    budget: Budget,
    history: &'a History,
    monitor: &'a mut Monitor<'m>,
    heartbeat: Heartbeat<'a>,
    buffer: Vec<u8>,
}

impl Scanner<'_, '_> {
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
        let mut file = folder.read_file(name)?;
        let md = file.metadata()?;
        let size = md.len();
        let modified = md.modified().ok().map(|time| time.into_std());
        let count = self.budget.blocks(size)?;
        let mut blocks = Vec::with_capacity(count);
        let mut hash = blake3::Hasher::new();
        let mut remaining = size;
        while remaining > 0 {
            self.tick(path)?;
            let n = remaining.min(BLOCK as u64) as usize;
            let buf = &mut self.buffer[..n];
            file.read_exact(buf)?;
            hash.update(buf);
            if count != 0 {
                blocks.push(*blake3::hash(buf).as_bytes());
            }
            remaining -= n as u64;
        }
        let after = file.metadata()?;
        ensure!(
            size == after.len() && modified == after.modified().ok().map(|time| time.into_std()),
            "走査中にファイルが変更された {path}"
        );
        self.manifest.insert(
            path.to_owned(),
            Entry::File(Record {
                size,
                hash: *hash.finalize().as_bytes(),
                blocks,
                previous: self.history.get(path),
                modified,
            }),
        );
        self.monitor.progress.completed_files += 1;
        Ok(())
    }
}
