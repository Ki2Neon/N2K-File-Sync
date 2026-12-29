//! The caller opens and authorizes each handle. Only file descriptors and
//! reusable buffers leave that thread, never provider state or the database.
use super::*;
use cap_std::fs::File;
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError},
    },
    time::Duration,
};

struct Completed {
    hashes: FileHashes,
    scratch: Vec<u8>,
    modified: Option<SystemTime>,
}

pub(super) struct Reads<'s, 'pool> {
    scope: &'s rayon::ScopeFifo<'pool>,
    cancel: &'pool AtomicBool,
    stopped: &'pool AtomicBool,
    pending: VecDeque<(String, Receiver<Result<Completed>>)>,
    scratch: Vec<Vec<u8>>,
}

pub(super) fn with_reads<T>(
    cancel: &AtomicBool,
    run: impl FnOnce(Reads<'_, '_>) -> Result<T>,
) -> Result<T> {
    let stopped = AtomicBool::new(false);
    crate::hash_pool()?.in_place_scope_fifo(|scope| {
        let result = run(Reads {
            scope,
            cancel,
            stopped: &stopped,
            pending: VecDeque::new(),
            scratch: Vec::new(),
        });
        stopped.store(true, Ordering::Release);
        result
    })
}

impl Reads<'_, '_> {
    pub(super) fn submit(
        &mut self,
        path: &str,
        file: File,
        size: u64,
        manifest: &mut Manifest,
        beat: &mut Heartbeat<'_>,
        monitor: &mut Monitor<'_>,
    ) -> Result<()> {
        if self.pending.len() >= crate::hash_pool()?.current_num_threads() {
            self.complete(manifest, beat, monitor)?;
        }
        let (tx, rx) = mpsc::sync_channel(1);
        let scratch = self.scratch.pop().unwrap_or_default();
        let (cancel, stopped) = (self.cancel, self.stopped);
        self.scope.spawn_fifo(move |_| {
            let _ = tx.send(compute(file, size, scratch, cancel, stopped));
        });
        self.pending.push_back((path.to_owned(), rx));
        Ok(())
    }

    pub(super) fn drain(
        &mut self,
        manifest: &mut Manifest,
        beat: &mut Heartbeat<'_>,
        monitor: &mut Monitor<'_>,
    ) -> Result<()> {
        while !self.pending.is_empty() {
            self.complete(manifest, beat, monitor)?;
        }
        Ok(())
    }

    fn complete(
        &mut self,
        manifest: &mut Manifest,
        beat: &mut Heartbeat<'_>,
        monitor: &mut Monitor<'_>,
    ) -> Result<()> {
        let (path, rx) = self.pending.pop_front().unwrap();
        let done = loop {
            monitor.at(Phase::Scanning, &path)?;
            beat.tick()?;
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(result) => break result.with_context(|| format!("読み込み失敗 {path}"))?,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(e) => return Err(e.into()),
            }
        };
        let Some(Entry::File(record)) = manifest.get_mut(&path) else {
            anyhow::bail!("走査対象が変わった {path}")
        };
        ensure!(
            record.modified == done.modified,
            "走査中にファイルが変更された {path}"
        );
        record.hash = done.hashes.hash;
        record.blocks = done.hashes.blocks;
        self.scratch.push(done.scratch);
        monitor.progress.completed_files += 1;
        Ok(())
    }
}

fn compute(
    mut file: File,
    size: u64,
    mut scratch: Vec<u8>,
    cancel: &AtomicBool,
    stopped: &AtomicBool,
) -> Result<Completed> {
    let mut hash = blake3::Hasher::new();
    let mut blocks = Vec::new();
    let mut remaining = size;
    let capacity = size.min(BLOCK as u64) as usize;
    if scratch.len() < capacity {
        scratch.reserve_exact(capacity - scratch.len());
        scratch.resize(capacity, 0);
    }
    while remaining > 0 {
        check(cancel)?;
        check(stopped)?;
        let n = remaining.min(BLOCK as u64) as usize;
        let data = &mut scratch[..n];
        file.read_exact(data)?;
        if size > BLOCK as u64 {
            let (_, block) = rayon::join(
                || {
                    hash.update_rayon(data);
                },
                || blake3::hash(data),
            );
            blocks.push(*block.as_bytes());
        } else {
            hash.update(data);
        }
        remaining -= n as u64;
    }
    let md = file.metadata()?;
    ensure!(md.len() == size, "走査中にサイズが変更された");
    Ok(Completed {
        hashes: FileHashes {
            hash: *hash.finalize().as_bytes(),
            blocks,
        },
        scratch,
        modified: md.modified().ok().map(|time| time.into_std()),
    })
}
