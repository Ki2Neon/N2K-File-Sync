//! Both sides derive this same plan, always using host/guest order. No
//! timestamp comparison or remote overwrite command is involved.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::atomic::AtomicBool,
};

use anyhow::{Result, bail, ensure};

use crate::{
    CHECKPOINT_BLOCKS, CHECKPOINT_BYTES, Digest, Mode, check,
    manifest::{Budget, Entry, Manifest, Record},
    names,
};

/// Resolve ordinary files and the rule files used to select them identically.
#[derive(Clone, Copy)]
pub struct Resolution {
    pub mode: Mode,
    pub prefer_host: bool,
}

impl Resolution {
    pub fn host_sends(self, host: Digest, guest: Digest, baseline: Option<Digest>) -> bool {
        match self.mode {
            Mode::HostToGuest => true,
            Mode::GuestToHost => false,
            Mode::Both if baseline == Some(host) => false,
            Mode::Both if baseline == Some(guest) => true,
            Mode::Both => self.prefer_host,
        }
    }
}

pub struct Job<'a> {
    pub source: &'a str,
    pub target: String,
    pub from: &'a Record,
    pub to: Option<&'a Record>,
    pub backup: Option<String>,
    /// For each source block, the index of matching destination content.
    /// An empty vector means there are no reusable blocks.
    pub reuse: Vec<Option<u32>>,
    pub bytes: u64,
}

impl Job<'_> {
    pub fn reused(&self, index: usize) -> Option<u32> {
        self.reuse.get(index).copied().flatten()
    }
}

#[derive(Default)]
pub struct Batch<'a> {
    pub dirs: Vec<&'a str>,
    pub jobs: Vec<Job<'a>>,
    pub bytes: u64,
    pub reused: u64,
}

impl<'a> Batch<'a> {
    fn add(
        &mut self,
        source: &'a str,
        target: &str,
        from: &'a Record,
        to: Option<&'a Record>,
        backup: Option<String>,
    ) {
        let mut bytes = from.size;
        let mut reuse = Vec::new();
        if let Some(old) = to.filter(|file| !file.blocks.is_empty() && !from.blocks.is_empty()) {
            let index: HashMap<&Digest, u32> = old
                .blocks
                .iter()
                .enumerate()
                .map(|(i, h)| (h, i as u32))
                .collect();
            reuse.reserve(from.blocks.len());
            for (i, h) in from.blocks.iter().enumerate() {
                let same = if old.blocks.get(i) == Some(h) {
                    Some(i as u32)
                } else {
                    index.get(h).copied()
                }
                .filter(|&j| old.block_len(j as usize) == from.block_len(i));
                if same.is_some() {
                    bytes -= from.block_len(i) as u64;
                }
                reuse.push(same);
            }
        }
        self.reused += from.size - bytes;
        self.bytes += bytes;
        self.jobs.push(Job {
            source,
            target: target.to_owned(),
            from,
            to,
            backup,
            reuse,
            bytes,
        });
    }
}

#[derive(Default)]
pub struct Plan<'a> {
    /// Send the version that needs preserving before replacing that original.
    pub host_first: bool,
    pub to_host: Batch<'a>,
    pub to_guest: Batch<'a>,
    pub skipped: u64,
    pub conflicts: u64,
    pub conflict_paths: Vec<String>,
    pub common: BTreeMap<String, Digest>,
}

impl<'a> Plan<'a> {
    pub fn build(
        resolution: Resolution,
        host: &'a Manifest,
        guest: &'a Manifest,
        cancel: &AtomicBool,
    ) -> Result<Self> {
        let mode = resolution.mode;
        let paths: BTreeSet<&str> = host
            .keys()
            .chain(guest.keys())
            .map(String::as_str)
            .collect();
        let mut names = HashSet::new();
        let mut budget = Budget::default();
        for path in &paths {
            check(cancel)?;
            budget.name(path)?;
            ensure!(
                names.insert(names::key(path)),
                "大文字・小文字や文字正規化で名前が重複する {path}"
            );
        }
        let mut plan = Self {
            host_first: mode == Mode::Both && !resolution.prefer_host,
            ..Self::default()
        };
        for path in paths {
            check(cancel)?;
            let (a, b) = (host.get(path), guest.get(path));
            let hash = match (a, b) {
                (Some(Entry::Dir), Some(Entry::Dir)) => continue,
                (Some(Entry::Dir), None) => {
                    if mode != Mode::GuestToHost {
                        plan.to_guest.dirs.push(path);
                    }
                    continue;
                }
                (None, Some(Entry::Dir)) => {
                    if mode != Mode::HostToGuest {
                        plan.to_host.dirs.push(path);
                    }
                    continue;
                }
                (Some(Entry::File(from)), None) => {
                    budget.blocks(from.size)?;
                    if mode == Mode::GuestToHost {
                        plan.skipped += 1;
                        continue;
                    }
                    plan.to_guest.add(path, path, from, None, None);
                    from.hash
                }
                (None, Some(Entry::File(from))) => {
                    budget.blocks(from.size)?;
                    if mode == Mode::HostToGuest {
                        plan.skipped += 1;
                        continue;
                    }
                    plan.to_host.add(path, path, from, None, None);
                    from.hash
                }
                (Some(Entry::File(host)), Some(Entry::File(guest))) if host.hash == guest.hash => {
                    ensure!(
                        host.size == guest.size,
                        "ハッシュとサイズが矛盾している {path}"
                    );
                    budget.blocks(host.size)?;
                    plan.skipped += 1;
                    host.hash
                }
                (Some(Entry::File(host)), Some(Entry::File(guest))) => {
                    let baseline = host.previous.common(guest.previous);
                    let host_sends = resolution.host_sends(host.hash, guest.hash, baseline);
                    let (from, to) = if host_sends {
                        (host, guest)
                    } else {
                        (guest, host)
                    };
                    budget.blocks(from.size)?;
                    let backup = if baseline != Some(to.hash) {
                        let copy = next_copy(path, &to.hash, &mut names)?;
                        budget.name(&copy)?;
                        budget.blocks(to.size)?;
                        plan.conflicts += 1;
                        if plan.conflict_paths.len() < 128 {
                            plan.conflict_paths.push(copy.clone());
                        }
                        if mode == Mode::Both {
                            let batch = if host_sends {
                                &mut plan.to_host
                            } else {
                                &mut plan.to_guest
                            };
                            batch.add(path, &copy, to, None, None);
                            plan.common.insert(copy.clone(), to.hash);
                        }
                        Some(copy)
                    } else {
                        None
                    };
                    let batch = if host_sends {
                        &mut plan.to_guest
                    } else {
                        &mut plan.to_host
                    };
                    batch.add(path, path, from, Some(to), backup);
                    from.hash
                }
                _ => bail!("同名のファイルとフォルダーが衝突している {path}"),
            };
            plan.common.insert(path.to_owned(), hash);
        }
        Ok(plan)
    }

    /// A deferred digest belongs to a previously absent destination. No
    /// placeholder may enter a committed common baseline.
    pub fn resolve_deferred(&mut self) -> Result<()> {
        for job in self.to_host.jobs.iter().chain(&self.to_guest.jobs) {
            if let Some(value) = &job.from.deferred {
                let hashes = value
                    .get()
                    .ok_or_else(|| anyhow::anyhow!("ファイルの照合が完了していない"))?;
                self.common.insert(job.target.clone(), hashes.hash);
            }
        }
        Ok(())
    }

    /// Detect incompatible plans before either endpoint starts to write.
    pub fn fingerprint(&self) -> Digest {
        fn name(h: &mut blake3::Hasher, s: &str) {
            h.update(&(s.len() as u32).to_le_bytes())
                .update(s.as_bytes());
        }
        let mut h = blake3::Hasher::new();
        if self.host_first {
            h.update(b"host-first");
        }
        for batch in [&self.to_host, &self.to_guest] {
            h.update(&(batch.dirs.len() as u32).to_le_bytes());
            for dir in &batch.dirs {
                name(&mut h, dir);
            }
            h.update(&(batch.jobs.len() as u32).to_le_bytes());
            for job in &batch.jobs {
                name(&mut h, job.source);
                name(&mut h, &job.target);
                name(&mut h, job.backup.as_deref().unwrap_or(""));
                if job.from.deferred.is_some() {
                    h.update(b"stream-digest-v1");
                }
                h.update(&job.from.hash)
                    .update(&job.from.size.to_le_bytes())
                    .update(&job.bytes.to_le_bytes());
                if job.reuse.len() >= CHECKPOINT_BLOCKS
                    || job.to.is_some_and(|file| file.size >= CHECKPOINT_BYTES)
                {
                    h.update(&CHECKPOINT_BYTES.to_le_bytes());
                }
                for index in &job.reuse {
                    h.update(&index.unwrap_or(u32::MAX).to_le_bytes());
                }
            }
        }
        *h.finalize().as_bytes()
    }
}

fn next_copy(path: &str, hash: &Digest, names: &mut HashSet<String>) -> Result<String> {
    for index in 0..=names.len() as u32 {
        let copy = names::conflict(path, hash, index)?;
        if names.insert(names::key(&copy)) {
            return Ok(copy);
        }
    }
    bail!("競合コピーの名前を決められない {path}")
}
