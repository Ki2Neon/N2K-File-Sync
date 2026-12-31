//! Additive, verified file transport for backups and transient clipboard trees.
//! There is no overwrite or mirror-delete operation on the destination.
use super::{BUFFER, Digest, DocumentTree, Options, ReceiverFiles, Root, check, disk, names};
use anyhow::{Context, Result, bail, ensure};
use cap_std::fs::File;
use disk::{Folder, Stage};
use std::{
    collections::{HashMap, HashSet},
    io::{Read, Write},
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub use crate::manifest::Budget;
pub use crate::names::{key, relative};

pub struct Archive(Root);

/// A bounded, process-local optimization for non-destructive inventories.
/// Eligibility for removal always bypasses it on both ends. Never populate
/// from a remote manifest or extend the lifetime on a cache hit.
#[derive(Default)]
pub struct DigestCache(Mutex<HashMap<Digest, (Instant, Digest)>>);

impl DigestCache {
    const AGE: Duration = Duration::from_secs(15 * 60);

    fn find(&self, key: Digest) -> Option<Digest> {
        self.0
            .lock()
            .unwrap()
            .get(&key)
            .filter(|(at, _)| at.elapsed() < Self::AGE)
            .map(|(_, d)| *d)
    }

    fn store(&self, key: Digest, digest: Digest) {
        let mut map = self.0.lock().unwrap();
        if map.len() >= 150_000 {
            map.retain(|_, (at, _)| at.elapsed() < Self::AGE);
        }
        if map.len() >= 150_000 {
            map.clear();
        }
        map.insert(key, (Instant::now(), digest));
    }
}

#[derive(Clone, Copy)]
pub enum Scan<'a> {
    Preview,
    Fresh,
    Backup {
        cache: &'a DigestCache,
        cutoff: Option<(SystemTime, u32)>,
    },
}

#[derive(Clone, Debug)]
pub struct Source {
    pub path: String,
    pub size: u64,
    pub version: Option<Digest>,
    pub modified: Option<SystemTime>,
    pub digest: Digest,
}

impl Source {
    pub fn due(&self, now: SystemTime, days: u32) -> bool {
        let Some(mtime) = self.modified.filter(|m| *m > UNIX_EPOCH) else {
            return false;
        };
        let (_, name) = names::split(&self.path);
        days > 0
            && !name.contains(" (n2k-conflict-")
            && !name.starts_with("n2k-recovery-")
            && !names::is_stage(name)
            && self.version.is_some()
            && now
                .duration_since(mtime)
                .is_ok_and(|age| age.as_secs() >= u64::from(days) * 86400)
    }
}

fn pump(
    input: &mut impl Read,
    output: &mut impl Write,
    size: u64,
    stop: &AtomicBool,
    mut progress: impl FnMut(u64),
) -> Result<Digest> {
    let mut left = size;
    let mut buf = vec![0; BUFFER.min(size as usize).max(1)];
    let mut hash = blake3::Hasher::new();
    while left != 0 {
        check(stop)?;
        let n = left.min(buf.len() as u64) as usize;
        input.read_exact(&mut buf[..n])?;
        hash.update(&buf[..n]);
        output.write_all(&buf[..n])?;
        left -= n as u64;
        progress(n as u64);
    }
    check(stop)?;
    Ok(hash.finalize().into())
}

fn hash_file(file: &mut File, size: u64, stop: &AtomicBool) -> Result<Digest> {
    let digest = pump(file, &mut std::io::sink(), size, stop, |_| {})?;
    ensure!(file.read(&mut [0])? == 0, "読み取り中にサイズが変更された");
    Ok(digest)
}

fn fingerprint(
    file: &mut File,
    metadata: &cap_std::fs::Metadata,
    stop: &AtomicBool,
    cache: Option<&DigestCache>,
) -> Result<Digest> {
    let version = disk::identity(metadata).ok();
    let cached = cache.zip(version);
    if let Some((cache, key)) = cached
        && let Some(result) = cache.find(key)
    {
        return Ok(result);
    }
    let digest = hash_file(file, metadata.len(), stop)?;
    let after = file.metadata()?;
    ensure!(
        after.len() == metadata.len() && disk::identity(&after).ok() == version,
        "確認中にファイルが変わった"
    );
    if let Some((cache, key)) = cached {
        cache.store(key, digest);
    }
    Ok(digest)
}

impl Archive {
    pub fn open(
        options: &Options,
        tree: Option<Arc<dyn DocumentTree>>,
        selection: Option<&str>,
    ) -> Result<Self> {
        let mut root = match tree {
            Some(tree) => Root::documents(options, tree)?,
            None => Root::open(options)?,
        };
        if let Some(name) = selection {
            root.select_file(name)?;
        }
        Ok(Self(root))
    }

    pub fn id(&self) -> Digest {
        self.0.id
    }

    pub fn selected(&self) -> Option<&str> {
        self.0.selection.as_deref()
    }

    fn permitted(&self, path: &str) -> Result<()> {
        relative(path)?;
        ensure!(
            self.selected().is_none_or(|name| name == path),
            "選択したファイルの範囲外"
        );
        Ok(())
    }

    /// Visit directories before their children. The predicate runs before
    /// opening each regular file, so excluded formats never enter the stream.
    pub fn scan(
        &self,
        stop: &AtomicBool,
        mode: Scan<'_>,
        include: impl Fn(&str, bool) -> bool,
        mut visit: impl FnMut(&str, Option<Source>) -> Result<()>,
    ) -> Result<()> {
        let mut budget = Budget::default();
        let mut unique = HashSet::new();
        let mut pending = vec![String::new()];
        while let Some(parent) = pending.pop() {
            check(stop)?;
            let dir = self.0.directory(&parent)?;
            let mut entry = |name: String, is_dir: Option<bool>| -> Result<()> {
                check(stop)?;
                let Some(is_dir) = is_dir else { return Ok(()) };
                if names::is_stage(&name.to_ascii_lowercase()) || name.starts_with("n2k-recovery-")
                {
                    return Ok(());
                }
                let path = names::join(&parent, &name);
                if !include(&path, is_dir) {
                    return Ok(());
                }
                budget.name(&path)?;
                ensure!(unique.insert(key(&path)), "区別できない同名ファイルがある");
                if is_dir {
                    visit(&path, None)?;
                    pending.push(path);
                    return Ok(());
                }
                let mut file = dir.read_file(&name)?;
                let before = file.metadata()?;
                let version = disk::identity(&before).ok();
                let mut item = Source {
                    path: path.clone(),
                    size: before.len(),
                    version,
                    modified: before.modified().ok().map(|t| t.into_std()),
                    digest: [0; 32],
                };
                if !matches!(mode, Scan::Preview) {
                    let cache = match mode {
                        Scan::Backup { cache, cutoff }
                            if !cutoff.is_some_and(|(now, days)| item.due(now, days)) =>
                        {
                            Some(cache)
                        }
                        _ => None,
                    };
                    item.digest = fingerprint(&mut file, &before, stop, cache)?;
                }
                visit(&path, Some(item))
            };
            match self.selected() {
                Some(name) => {
                    if !dir.listing()?.selected(name)? {
                        if matches!(mode, Scan::Backup { .. }) {
                            continue;
                        }
                        bail!("選択したファイルが見つからない");
                    }
                    entry(name.to_owned(), Some(false))?;
                }
                None => dir.listing()?.visit(entry)?,
            }
        }
        Ok(())
    }

    pub fn send(
        &self,
        src: &Source,
        output: &mut impl Write,
        stop: &AtomicBool,
        progress: impl FnMut(u64),
    ) -> Result<()> {
        self.permitted(&src.path)?;
        let (dir, name) = self.0.parent(&src.path)?;
        let mut file = dir.read_file(name)?;
        let meta = file.metadata()?;
        ensure!(
            meta.len() == src.size && disk::identity(&meta).ok() == src.version,
            "送信前にファイルが変わった"
        );
        let digest = pump(&mut file, output, src.size, stop, progress)?;
        ensure!(
            digest == src.digest
                && file.read(&mut [0])? == 0
                && disk::identity(&file.metadata()?).ok() == src.version,
            "送信中にファイルが変わった"
        );
        output.flush()?;
        Ok(())
    }

    /// Called only after all destination receipts and the session close
    /// have been authenticated. Re-open, re-hash, then dispose that identity.
    pub fn remove_verified_source<G>(
        &self,
        src: &Source,
        stop: &AtomicBool,
        authorize: impl FnOnce() -> Result<G>,
        #[cfg(windows)] dispose: impl FnOnce(&std::fs::File) -> Result<()>,
    ) -> Result<bool> {
        self.permitted(&src.path)?;
        let Some(version) = src.version else {
            return Ok(false);
        };
        ReceiverFiles(self.0.clone()).remove_checked(
            &src.path,
            &version,
            &src.digest,
            stop,
            authorize,
            #[cfg(windows)]
            dispose,
        )
    }

    pub fn destination(&self) -> Destination<'_> {
        Destination {
            archive: self,
            entries: HashMap::new(),
            loaded: HashSet::new(),
            budget: Budget::default(),
        }
    }
}

pub struct Destination<'a> {
    archive: &'a Archive,
    entries: HashMap<String, (String, Option<bool>)>,
    loaded: HashSet<String>,
    budget: Budget,
}

pub struct WritePlan {
    path: String,
    original: String,
    root: Digest,
    digest: Digest,
    size: u64,
    present: bool,
}

impl WritePlan {
    pub fn present(&self) -> bool {
        self.present
    }
    pub fn alternate(&self) -> bool {
        self.original != self.path
    }
}

impl Destination<'_> {
    fn load(&mut self, parent: &str, dir: &Folder) -> Result<()> {
        if self.loaded.insert(parent.to_owned()) {
            dir.listing()?.visit(|name, kind| {
                if names::is_stage(&name.to_ascii_lowercase()) {
                    return Ok(());
                }
                let path = names::join(parent, &name);
                self.budget.name(&path)?;
                ensure!(
                    self.entries.insert(key(&path), (path, kind)).is_none(),
                    "保存先の名前を区別できない"
                );
                Ok(())
            })?;
        }
        Ok(())
    }

    pub fn directory(&mut self, path: &str) -> Result<bool> {
        self.archive.permitted(path)?;
        ensure!(
            self.archive.selected().is_none(),
            "単一ファイルにはフォルダーを作れない"
        );
        let mut created = false;
        let mut parent = String::new();
        let mut dir = self.archive.0.base.clone();
        for name in path.split('/') {
            self.load(&parent, &dir)?;
            parent = names::join(&parent, name);
            let k = key(&parent);
            match self.entries.get(&k) {
                None => {
                    dir.create_dir(name)?;
                    self.entries.insert(k, (parent.clone(), Some(true)));
                    created = true;
                }
                Some((existing, kind)) => ensure!(
                    existing == &parent && *kind == Some(true),
                    "保存先に同名のファイルまたはリンクがある"
                ),
            }
            dir = dir.child(name)?;
        }
        Ok(created)
    }

    // A changed file gets a deterministic, human-readable sibling name.
    // Even a collision in the short suffix requires a full digest match.
    pub fn plan(
        &mut self,
        path: &str,
        size: u64,
        digest: Digest,
        stop: &AtomicBool,
        cache: Option<&DigestCache>,
    ) -> Result<WritePlan> {
        self.archive.permitted(path)?;
        let (parent, _) = names::split(path);
        if !parent.is_empty() {
            self.directory(parent)?;
        }
        let dir = self.archive.0.directory(parent)?;
        self.load(parent, &dir)?;
        for i in 0..=1024 {
            check(stop)?;
            let candidate = if i == 0 {
                path.to_owned()
            } else {
                let alt = names::conflict(path, &digest, i - 1)?;
                let (_, name) = names::split(&alt);
                let at = name
                    .rfind(" (n2k-conflict-")
                    .context("別名を作成できない")?;
                names::join(
                    parent,
                    &format!(
                        "{}{}",
                        &name[..at],
                        name[at..].replacen("n2k-conflict-", "n2k-backup-", 1)
                    ),
                )
            };
            let present = match self.entries.get(&key(&candidate)) {
                None => false,
                Some((actual, Some(false))) if *actual == candidate => {
                    let mut file = dir.read_file(names::split(actual).1)?;
                    let metadata = file.metadata()?;
                    if metadata.len() != size
                        || fingerprint(&mut file, &metadata, stop, cache)? != digest
                    {
                        continue;
                    }
                    true
                }
                _ => continue,
            };
            return Ok(WritePlan {
                root: self.archive.id(),
                original: path.to_owned(),
                path: candidate,
                size,
                digest,
                present,
            });
        }
        bail!("同名ファイルが多すぎる")
    }

    /// A long batch may outlive earlier files. Verify the published name
    /// and bytes again at the acknowledgement boundary for cleanup requests.
    pub fn confirm(&self, plan: &WritePlan, stop: &AtomicBool) -> Result<()> {
        ensure!(plan.root == self.archive.id(), "保存先が変更された");
        let (dir, name) = self.archive.0.parent(&plan.path)?;
        let mut file = dir.read_file(name)?;
        let metadata = file.metadata()?;
        ensure!(
            metadata.len() == plan.size
                && fingerprint(&mut file, &metadata, stop, None)? == plan.digest,
            "保存先からの確認前に内容が変わった"
        );
        Ok(())
    }

    pub fn receive(
        &mut self,
        plan: &WritePlan,
        input: &mut impl Read,
        stop: &AtomicBool,
        progress: impl FnMut(u64),
    ) -> Result<()> {
        ensure!(
            plan.root == self.archive.id() && !plan.present,
            "保存先が変更された"
        );
        self.archive.permitted(&plan.original)?;
        let (dir, name) = self.archive.0.parent(&plan.path)?;
        let mut stage = Stage::new(&dir)?;
        let digest = pump(input, stage.file(), plan.size, stop, progress)?;
        ensure!(digest == plan.digest, "受信データが一致しない");
        stage.file().sync_all()?;
        check(stop)?;
        stage.persist(name, false)?;
        let mut published = dir.read_file(name)?;
        ensure!(
            published.metadata()?.len() == plan.size
                && hash_file(&mut published, plan.size, stop)? == plan.digest,
            "保存後のファイルを確認できない"
        );
        self.entries
            .insert(key(&plan.path), (plan.path.clone(), Some(false)));
        Ok(())
    }
}
