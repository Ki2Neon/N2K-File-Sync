//! A baseline belongs to exactly one pair of authenticated endpoints and
//! selected roots. Only generations on the same endpoint are comparable.
//! The private inventory is deliberately never a substitute for this history.

mod legacy;
mod store;
#[cfg(test)]
mod tests;

use std::{
    fs::{File, OpenOptions},
    io::{BufReader, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};

use anyhow::{Context, Result, ensure};

use crate::{
    Digest, Options, Relay, check,
    delta::Scope,
    manifest::MAX_ENTRIES,
    plan::Plan,
    wire::{self, Hello},
};
pub use legacy::restore_legacy_history;
use store::Store;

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

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct Observed {
    // Hash of this endpoint's exact registration and roots, never a path.
    key: Digest,
    generation: u64,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct Header {
    generation: u64,
    observed: Observed,
    entries: usize,
}

pub struct History {
    path: PathBuf,
    // An empty, successfully committed selection is distinct from a new link.
    direct: Option<Store>,
    relay: Option<Store>,
    generation: Option<u64>,
    observed: Observed,
    validated_count: Option<usize>,
    // Drop database connections before releasing the cross-process lock.
    _lock: SessionLock,
}

pub struct Staged(Store);

fn baseline(dir: &Path, local: &Digest, remote: &Digest, peer: &str) -> PathBuf {
    let mut key = blake3::Hasher::new();
    key.update(legacy::MAGIC)
        .update(local)
        .update(remote)
        .update(peer.as_bytes());
    dir.join(format!("{}.bin", key.finalize().to_hex()))
}

struct SessionLock {
    _file: File,
}

#[cfg(unix)]
impl Drop for SessionLock {
    fn drop(&mut self) {
        // A concurrent fork may still hold a duplicate until exec. Closing
        // our file alone would leave the previous session locked meanwhile.
        let _ = rustix::fs::flock(&self._file, rustix::fs::FlockOperation::Unlock);
    }
}

fn lock_session(dir: &Path) -> Result<SessionLock> {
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
    Ok(SessionLock { _file: lock })
}

impl History {
    pub fn open(opts: &Options, local: &Hello, remote: &Hello) -> Result<Self> {
        let dir = opts.state_dir.join("sync");
        std::fs::create_dir_all(&dir)?;
        let lock = lock_session(&dir)?;
        let path = baseline(&dir, &local.id, &remote.id, &opts.peer_id);
        Ok(Self {
            path,
            direct: None,
            relay: None,
            generation: None,
            observed: Observed::default(),
            validated_count: None,
            _lock: lock,
        })
    }

    pub fn negotiate<S: Read + Write>(
        &mut self,
        stream: &mut BufReader<&mut S>,
        opts: &Options,
        local: &Hello,
    ) -> Result<bool> {
        // Delay opening and migrating databases until both peers agree there is
        // work. Idle polls do not constitute a fresh comparison with a relay.
        self.direct = Store::load(&self.path).context("同期履歴を読み込めない")?;
        if opts.policy.is_none() {
            return Ok(false);
        }
        let last = self.direct.as_ref().map_or(0, |s| s.header.generation);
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
        let Some(snapshot) = Store::load(&path).context("中継先との同期履歴を読み込めない")?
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
            generation: snapshot.header.generation,
        };
        if let Some(last) = &self.direct
            && (last.header.observed.key != self.observed.key
                || last.header.observed.generation >= self.observed.generation)
        {
            return Ok(None);
        }
        self.relay = Some(snapshot);
        Ok(Some(group))
    }

    pub fn uses_relay(&self) -> bool {
        self.relay.is_some()
    }

    pub fn get(&self, path: &str) -> Result<Previous> {
        let name = blake3::hash(path.as_bytes());
        let lookup = |s: &Option<Store>| match s {
            Some(store) => store.get(name.as_bytes()),
            None => Ok(None),
        };
        Ok(Previous {
            direct: lookup(&self.direct)?,
            relay: lookup(&self.relay)?,
        })
    }

    pub fn exists(&self) -> Result<bool> {
        self.path.try_exists().context("同期履歴を確認できない")
    }

    // Check the old rows and the *resulting* size before any files can be
    // published. Keep the same SQLite read snapshot through the ready barrier.
    pub fn validate(
        &mut self,
        plan: &Plan<'_>,
        scope: Option<&Scope>,
        cancel: &AtomicBool,
    ) -> Result<()> {
        let mut count = plan.common.len();
        if let Some(old) = &self.direct {
            if let Some(scope) = scope {
                // Subtract previous values for the union of checked paths and
                // generated conflict names. Untouched siblings stay in place.
                let mut removed = 0;
                for key in &scope.checked {
                    check(cancel)?;
                    removed += usize::from(old.get(key)?.is_some());
                }
                for path in plan.common.keys() {
                    check(cancel)?;
                    let key = blake3::hash(path.as_bytes());
                    if !scope.checked.contains(key.as_bytes()) {
                        removed += usize::from(old.get(key.as_bytes())?.is_some());
                    }
                }
                count += old
                    .header
                    .entries
                    .checked_sub(removed)
                    .context("同期履歴の件数が不正")?;
            } else {
                old.visit(|_, _| check(cancel))?;
            }
        }
        ensure!(
            count <= MAX_ENTRIES,
            "同期履歴の件数上限を超えた。全件を照合する"
        );
        self.validated_count = Some(count);
        Ok(())
    }

    pub fn merge(
        &mut self,
        plan: &Plan<'_>,
        scope: Option<Scope>,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        check(cancel)?;
        let header = Header {
            generation: self.generation.unwrap_or_default(),
            observed: self.observed,
            entries: self
                .validated_count
                .take()
                .context("同期履歴の件数が未確認")?,
        };
        if self.direct.is_none() {
            self.direct = Some(Store::create(&self.path)?);
        }
        let store = self.direct.as_ref().context("同期履歴を開けない")?;
        store.apply(plan, scope.map(|s| s.checked), header, cancel)
    }

    pub fn stage(&mut self, cancel: &AtomicBool) -> Result<Staged> {
        check(cancel)?;
        Ok(Staged(self.direct.take().context("同期履歴が未確定")?))
    }

    pub fn commit(&self, staged: Staged) -> Result<()> {
        staged
            .0
            .commit(&self.path)
            .context("同期履歴を保存できない")
    }
}
