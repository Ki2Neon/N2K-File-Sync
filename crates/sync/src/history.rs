//! Each pair of authenticated endpoints and selected roots has its own
//! baseline. Store hashed names and contents, plus per-link sync generations.
//! Generations are only compared on the same endpoint, never against a clock.

use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::{BufReader, ErrorKind, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};

use anyhow::{Context, Result, ensure};
use tempfile::NamedTempFile;

use crate::{
    Digest, Options, Relay, check,
    delta::Scope,
    manifest::MAX_ENTRIES,
    plan::Plan,
    wire::{self, Hello},
};

const MAGIC: &[u8; 8] = b"N2KBASE1";
const GENERATIONS: &[u8; 8] = b"N2KBASE2";
const HEADER: usize = GENERATIONS.len() + 8 + 32 + 8;
const RECORD: usize = 64;
const MAX_SIZE: usize = HEADER + MAX_ENTRIES * RECORD + 32;

#[derive(Clone, Copy, Debug)]
pub struct Previous {
    pub direct: Option<Digest>,
    pub relay: Option<Digest>,
}

impl Previous {
    pub fn common(self, other: Self) -> Option<Digest> {
        self.relay
            .filter(|hash| other.relay == Some(*hash))
            .or_else(|| self.direct.filter(|hash| other.direct == Some(*hash)))
    }
}

#[derive(Clone, Copy, Default)]
struct Observed {
    // Hash of this endpoint's exact registration and roots, never a path.
    key: Digest,
    generation: u64,
}

#[derive(Default)]
struct Snapshot {
    generation: u64,
    observed: Observed,
    files: HashMap<Digest, Digest>,
}

pub struct History {
    _lock: File,
    path: PathBuf,
    // An empty, successfully committed selection is distinct from a new link.
    direct: Option<Snapshot>,
    relay: Option<Snapshot>,
    generation: Option<u64>,
    observed: Observed,
}

fn baseline(dir: &Path, local: &Digest, remote: &Digest, peer: &str) -> PathBuf {
    let mut key = blake3::Hasher::new();
    key.update(MAGIC)
        .update(local)
        .update(remote)
        .update(peer.as_bytes());
    dir.join(format!("{}.bin", key.finalize().to_hex()))
}

impl History {
    pub fn open(opts: &Options, local: &Hello, remote: &Hello) -> Result<Self> {
        let dir = opts.state_dir.join("sync");
        std::fs::create_dir_all(&dir)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join("session.lock"))?;
        #[cfg(windows)]
        lock.try_lock().context("この端末で別の同期を実行中")?;
        // std::fs::File::try_lock returns Unsupported on Android.
        #[cfg(unix)]
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive)
            .context("同期履歴をロックできない。他の同期を終了して再試行")?;
        let path = baseline(&dir, &local.id, &remote.id, &opts.peer_id);
        Ok(Self {
            _lock: lock,
            path,
            direct: None,
            relay: None,
            generation: None,
            observed: Observed::default(),
        })
    }

    pub fn negotiate<S: Read + Write>(
        &mut self,
        stream: &mut BufReader<&mut S>,
        opts: &Options,
        local: &Hello,
    ) -> Result<bool> {
        // Delay reading the full snapshots until both peers agree there is
        // work. Idle polls do not constitute a fresh comparison with a relay.
        self.direct = load(&self.path).context("同期履歴を読み込めない")?;
        if opts.policy.is_none() {
            return Ok(false);
        }
        let last = self.direct.as_ref().map_or(0, |s| s.generation);
        self.generation = Some(
            last.checked_add(1)
                .context("同期履歴の世代が上限を超えた")?,
        );
        let candidate = match &opts.relay {
            Some(relay) => self.candidate(local, relay)?,
            None => None,
        };
        let (initial, shared) =
            wire::history(stream, opts.is_host, self.direct.is_none(), candidate)?;
        if !shared {
            self.relay = None;
        }
        Ok(initial)
    }

    // Reuse a relay baseline on first contact, or after both sides have
    // synchronized that same item with the relay since their last direct sync.
    // Record what was visible even if this pass cannot use it. The observation
    // and direct baseline become durable together, only after a successful sync.
    fn candidate(&mut self, local: &Hello, relay: &Relay) -> Result<Option<Digest>> {
        ensure!(
            !relay.peer_id.is_empty() && !relay.item_id.is_empty(),
            "中継履歴の指定が不正"
        );
        let dir = self.path.parent().context("履歴フォルダーがない")?;
        let path = baseline(dir, &local.id, &relay.peer_root, &relay.peer_id);
        ensure!(path != self.path, "直接接続を中継履歴として指定できない");
        let Some(snapshot) = load(&path).context("中継先との同期履歴を読み込めない")?
        else {
            return Ok(None);
        };
        let mut group = blake3::Hasher::new_derive_key("io.n2k.sync shared relay item v1");
        group
            .update(&relay.peer_root)
            .update(relay.item_id.as_bytes());
        let group = *group.finalize().as_bytes();
        let mut key = blake3::Hasher::new_derive_key("io.n2k.sync local relay link v1");
        key.update(&group)
            .update(&local.id)
            .update(relay.peer_id.as_bytes());
        self.observed = Observed {
            key: *key.finalize().as_bytes(),
            generation: snapshot.generation,
        };
        if let Some(last) = &self.direct
            && (last.observed.key != self.observed.key
                || last.observed.generation >= self.observed.generation)
        {
            return Ok(None);
        }
        self.relay = Some(snapshot);
        Ok(Some(group))
    }

    pub fn uses_relay(&self) -> bool {
        self.relay.is_some()
    }

    pub fn get(&self, path: &str) -> Previous {
        let name = blake3::hash(path.as_bytes());
        let lookup = |s: &Snapshot| s.files.get(name.as_bytes()).copied();
        Previous {
            direct: self.direct.as_ref().and_then(lookup),
            relay: self.relay.as_ref().and_then(lookup),
        }
    }

    pub fn exists(&self) -> Result<bool> {
        self.path.try_exists().context("同期履歴を確認できない")
    }

    pub fn merge(
        &mut self,
        plan: &Plan<'_>,
        mut scope: Option<Scope>,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        // Retain the last common hashes of siblings outside a sparse scan.
        let files = &mut self.direct.get_or_insert_with(Snapshot::default).files;
        let mut changed = scope.is_none();
        if changed {
            files.clear();
        }
        for (path, hash) in &plan.common {
            check(cancel)?;
            let key = *blake3::hash(path.as_bytes()).as_bytes();
            if let Some(scope) = &mut scope {
                scope.checked.remove(&key);
            }
            changed |= files.insert(key, *hash) != Some(*hash);
        }
        if let Some(scope) = scope {
            for key in scope.checked {
                check(cancel)?;
                changed |= files.remove(&key).is_some();
            }
        }
        ensure!(
            files.len() <= MAX_ENTRIES,
            "同期履歴の件数上限を超えた。全件を照合する"
        );
        // The policy protocol also commits the observed relay generation.
        Ok(changed || self.generation.is_some())
    }

    pub fn stage(&self, cancel: &AtomicBool) -> Result<NamedTempFile> {
        let files = &self.direct.as_ref().context("同期履歴が未確定")?.files;
        let mut bytes = Vec::with_capacity(HEADER + files.len() * RECORD + 32);
        if let Some(generation) = self.generation {
            bytes.extend_from_slice(GENERATIONS);
            bytes.extend_from_slice(&generation.to_le_bytes());
            bytes.extend_from_slice(&self.observed.key);
            bytes.extend_from_slice(&self.observed.generation.to_le_bytes());
        } else {
            bytes.extend_from_slice(MAGIC);
        }
        for (path, hash) in files {
            check(cancel)?;
            bytes.extend_from_slice(path);
            bytes.extend_from_slice(hash);
        }
        let sum = blake3::hash(&bytes);
        bytes.extend_from_slice(sum.as_bytes());
        let mut file = NamedTempFile::new_in(self.path.parent().context("履歴フォルダーがない")?)?;
        file.write_all(&bytes)?;
        file.as_file().sync_all()?;
        Ok(file)
    }

    pub fn commit(&self, file: NamedTempFile) -> Result<()> {
        file.persist(&self.path)
            .map_err(|e| e.error)
            .context("同期履歴を保存できない")?;
        Ok(())
    }
}

fn load(path: &Path) -> Result<Option<Snapshot>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut bytes = Vec::new();
    file.take(MAX_SIZE as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(
        (MAGIC.len() + 32..=MAX_SIZE).contains(&bytes.len()),
        "不正な履歴形式"
    );
    let (body, sum) = bytes.split_at(bytes.len() - 32);
    ensure!(blake3::hash(body).as_bytes() == sum, "履歴の整合性エラー");
    let (generation, observed, records) = if let Some(mut records) = body.strip_prefix(GENERATIONS)
    {
        let generation = u64::from_le_bytes(wire::read(&mut records)?);
        ensure!(generation > 0, "同期履歴の世代が不正");
        let observed = Observed {
            key: wire::read(&mut records)?,
            generation: u64::from_le_bytes(wire::read(&mut records)?),
        };
        (generation, observed, records)
    } else {
        (
            0,
            Observed::default(),
            body.strip_prefix(MAGIC).context("不正な履歴形式")?,
        )
    };
    ensure!(records.len().is_multiple_of(RECORD), "履歴サイズが不正");
    let mut files = HashMap::with_capacity(records.len() / RECORD);
    for entry in records.chunks_exact(RECORD) {
        let (key, value) = entry.split_at(32);
        ensure!(
            files.insert(key.try_into()?, value.try_into()?).is_none(),
            "履歴に重複がある"
        );
    }
    Ok(Some(Snapshot {
        generation,
        observed,
        files,
    }))
}
