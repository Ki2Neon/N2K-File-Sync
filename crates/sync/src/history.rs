//! Each pair of authenticated endpoints and selected roots has its own
//! baseline. Persist only the hashes of common names and their contents.

use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};

use anyhow::{Context, Result, ensure};
use tempfile::NamedTempFile;

use crate::{Digest, Options, check, delta::Scope, manifest::MAX_ENTRIES, plan::Plan, wire::Hello};

const MAGIC: &[u8; 8] = b"N2KBASE1";
const RECORD: usize = 64;
const MAX_SIZE: usize = MAGIC.len() + MAX_ENTRIES * RECORD + 32;

pub struct History {
    _lock: File,
    path: PathBuf,
    files: HashMap<Digest, Digest>,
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
        let mut key = blake3::Hasher::new();
        key.update(MAGIC)
            .update(&local.id)
            .update(&remote.id)
            .update(opts.peer_id.as_bytes());
        let path = dir.join(format!("{}.bin", key.finalize().to_hex()));
        Ok(Self {
            _lock: lock,
            path,
            files: HashMap::new(),
        })
    }

    pub fn get(&self, path: &str) -> Option<Digest> {
        self.files
            .get(blake3::hash(path.as_bytes()).as_bytes())
            .copied()
    }

    pub fn exists(&self) -> Result<bool> {
        self.path.try_exists().context("同期履歴を確認できない")
    }

    pub fn load(&mut self) -> Result<()> {
        self.files = load(&self.path).context("同期履歴を読み込めない")?;
        Ok(())
    }

    pub fn merge(
        &mut self,
        plan: &Plan<'_>,
        mut scope: Option<Scope>,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        // Keep the original N2KBASE1 format. A sparse manifest says nothing
        // about siblings outside its scope, including their last common hash.
        let mut changed = scope.is_none();
        if changed {
            self.files.clear();
        }
        for (path, hash) in &plan.common {
            check(cancel)?;
            let key = *blake3::hash(path.as_bytes()).as_bytes();
            if let Some(scope) = &mut scope {
                scope.checked.remove(&key);
            }
            changed |= self.files.insert(key, *hash) != Some(*hash);
        }
        if let Some(scope) = scope {
            for key in scope.checked {
                check(cancel)?;
                changed |= self.files.remove(&key).is_some();
            }
        }
        ensure!(
            self.files.len() <= MAX_ENTRIES,
            "同期履歴の件数上限を超えた。全件を照合する"
        );
        Ok(changed)
    }

    pub fn stage(&self, cancel: &AtomicBool) -> Result<NamedTempFile> {
        let mut bytes = Vec::with_capacity(MAGIC.len() + self.files.len() * RECORD + 32);
        bytes.extend_from_slice(MAGIC);
        for (path, hash) in &self.files {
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

fn load(path: &Path) -> Result<HashMap<Digest, Digest>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(e) => return Err(e.into()),
    };
    let mut bytes = Vec::new();
    file.take(MAX_SIZE as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(
        (MAGIC.len() + 32..=MAX_SIZE).contains(&bytes.len()) && bytes.starts_with(MAGIC),
        "不正な履歴形式"
    );
    let (body, sum) = bytes.split_at(bytes.len() - 32);
    ensure!(blake3::hash(body).as_bytes() == sum, "履歴の整合性エラー");
    let records = &body[MAGIC.len()..];
    ensure!(records.len().is_multiple_of(RECORD), "履歴サイズが不正");
    let mut files = HashMap::with_capacity(records.len() / RECORD);
    for entry in records.chunks_exact(RECORD) {
        let (key, value) = entry.split_at(32);
        ensure!(
            files.insert(key.try_into()?, value.try_into()?).is_none(),
            "履歴に重複がある"
        );
    }
    Ok(files)
}
