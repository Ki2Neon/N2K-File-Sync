//! One reader, one ordered hash stage and one writer. Only disk I/O moves
//! off the caller's thread. The TLS stream and callbacks need not be Send.
use std::{
    fs,
    io::Write,
    sync::{
        atomic::AtomicBool,
        mpsc::{Receiver, SyncSender, sync_channel},
    },
    thread::{self, ScopedJoinHandle},
};

use anyhow::{Result, anyhow, ensure};

use super::{BLOCK, Digest, FileHashes, Job, Record, check};
use crate::hash_pool;

// Each token is a loan of one buffer, circulating through all three stages.
// A slow consumer stops both upstream stages without allocating more memory.
const WINDOW: usize = if cfg!(target_os = "android") { 4 } else { 8 };

#[derive(Default)]
pub(super) struct Buffers(Vec<Vec<u8>>);

impl Buffers {
    pub(super) fn reserve(&mut self, count: usize, len: usize) -> &mut [Vec<u8>] {
        debug_assert!(count <= WINDOW && len <= BLOCK);
        while self.0.len() < count {
            self.0.push(Vec::new());
        }
        for buf in &mut self.0[..count] {
            if buf.len() < len {
                buf.reserve_exact(len - buf.len());
                buf.resize(len, 0);
            }
        }
        &mut self.0[..count]
    }

    fn stages(&mut self, record: &Record) -> (Reader<'_>, Hasher<'_>, Writer<'_>) {
        let count = WINDOW.min(record.size.div_ceil(BLOCK as u64) as usize);
        let (recycle, spare) = sync_channel(count);
        let (raw, input) = sync_channel(count);
        let (ready, output) = sync_channel(count);
        for buf in self.reserve(count, BLOCK) {
            recycle.send(buf.as_mut_slice()).expect("new buffer queue");
        }
        (
            Reader { spare, raw },
            Hasher { input, ready },
            Writer { output, recycle },
        )
    }

    pub(super) fn upload(
        &mut self,
        job: &Job<'_>,
        cancel: &AtomicBool,
        mut read: impl FnMut(usize, &mut [u8]) -> Result<()> + Send,
        mut write: impl FnMut(usize, &[u8]) -> Result<()>,
    ) -> Result<FileHashes> {
        let file = job.from;
        if file.size <= BLOCK as u64 {
            let data = &mut self.reserve(1, file.size as usize)[0][..file.size as usize];
            read(0, data)?;
            let hashes = single(data)?;
            ensure!(
                file.deferred.is_some() || hashes.hash == file.hash,
                "送信元の内容が変更された"
            );
            write(0, data)?;
            return Ok(hashes);
        }
        thread::scope(|scope| {
            let (reader, hasher, writer) = self.stages(file);
            let source = thread::Builder::new()
                .name("n2k-read".into())
                .spawn_scoped(scope, move || reader.run(file, cancel, read))?;
            let hashing = thread::Builder::new()
                .name("n2k-hash".into())
                .spawn_scoped(scope, move || hasher.run(file, Some(job), cancel))?;
            let sent = writer.run(file, cancel, write);
            let hashes = finish(hashing);
            let read = finish(source);
            sent?;
            read?;
            hashes
        })
    }

    pub(super) fn download(
        &mut self,
        file: &Record,
        cancel: &AtomicBool,
        mut read: impl FnMut(usize, &mut [u8]) -> Result<()>,
        mut destination: Option<&mut fs::File>,
    ) -> Result<FileHashes> {
        if file.size <= BLOCK as u64 {
            check(cancel)?;
            let data = &mut self.reserve(1, file.size as usize)[0][..file.size as usize];
            read(0, data)?;
            let hashes = single(data)?;
            if let Some(out) = destination {
                out.write_all(data)?;
            }
            return Ok(hashes);
        }
        thread::scope(|scope| {
            let (reader, hasher, writer) = self.stages(file);
            let hashing = thread::Builder::new()
                .name("n2k-hash".into())
                .spawn_scoped(scope, move || hasher.run(file, None, cancel))?;
            let disk = thread::Builder::new()
                .name("n2k-write".into())
                .spawn_scoped(scope, move || {
                    writer.run(file, cancel, |_, data| {
                        if let Some(out) = &mut destination {
                            out.write_all(data)?;
                        }
                        Ok(())
                    })
                })?;
            let read = reader.run(file, cancel, read);
            let hashes = finish(hashing);
            let written = finish(disk);
            read?;
            written?;
            hashes
        })
    }
}

pub(super) fn finish<T>(worker: ScopedJoinHandle<'_, Result<T>>) -> Result<T> {
    worker
        .join()
        .map_err(|_| anyhow!("転送ワーカーが異常終了した"))?
}

fn block_hash(data: &[u8]) -> Digest {
    *blake3::Hasher::new()
        .update_rayon(data)
        .finalize()
        .as_bytes()
}

pub(super) fn single(data: &[u8]) -> Result<FileHashes> {
    let hash = if data.len() >= 128 * 1024 {
        hash_pool()?.install(|| block_hash(data))
    } else {
        *blake3::hash(data).as_bytes()
    };
    Ok(FileHashes {
        hash,
        blocks: Vec::new(),
    })
}

// Disconnects only mean another stage has already failed. Each stage owns
// its endpoints and drops them before any joins. This wakes the other two
// stages even if the reader was waiting for a buffer when the writer failed.
struct Reader<'a> {
    spare: Receiver<&'a mut [u8]>,
    raw: SyncSender<&'a mut [u8]>,
}

impl Reader<'_> {
    fn run(
        self,
        file: &Record,
        cancel: &AtomicBool,
        mut read: impl FnMut(usize, &mut [u8]) -> Result<()>,
    ) -> Result<()> {
        for index in 0..file.size.div_ceil(BLOCK as u64) as usize {
            let Ok(buf) = self.spare.recv() else { break };
            check(cancel)?;
            read(index, &mut buf[..file.block_len(index)])?;
            if self.raw.send(buf).is_err() {
                break;
            }
        }
        Ok(())
    }
}

struct Hasher<'a> {
    input: Receiver<&'a mut [u8]>,
    ready: SyncSender<&'a mut [u8]>,
}

impl Hasher<'_> {
    fn run(self, file: &Record, send: Option<&Job<'_>>, cancel: &AtomicBool) -> Result<FileHashes> {
        let pool = hash_pool()?;
        let mut full = blake3::Hasher::new();
        let mut blocks = Vec::new();
        let mut count = 0;
        for (index, buf) in self.input.into_iter().enumerate() {
            check(cancel)?;
            let data = &buf[..file.block_len(index)];
            if file.deferred.is_some() {
                // The whole-file digest is stateful. The per-block digest
                // is independent and must match the next scan's manifest.
                let digest = pool.install(|| {
                    rayon::join(
                        || {
                            full.update_rayon(data);
                        },
                        || block_hash(data),
                    )
                    .1
                });
                blocks.push(digest);
            } else if let Some(job) = send {
                if job.reused(index).is_none() {
                    let digest = pool.install(|| block_hash(data));
                    ensure!(
                        file.blocks.get(index) == Some(&digest),
                        "送信元の内容が変更された"
                    );
                }
            } else {
                pool.install(|| {
                    full.update_rayon(data);
                });
            }
            if self.ready.send(buf).is_err() {
                break;
            }
            count += 1;
        }
        ensure!(
            count == file.size.div_ceil(BLOCK as u64) as usize,
            "転送が途中で停止した"
        );
        let hash = if send.is_some() && file.deferred.is_none() {
            file.hash
        } else {
            *full.finalize().as_bytes()
        };
        Ok(FileHashes { hash, blocks })
    }
}

struct Writer<'a> {
    output: Receiver<&'a mut [u8]>,
    recycle: SyncSender<&'a mut [u8]>,
}

impl Writer<'_> {
    fn run(
        self,
        file: &Record,
        cancel: &AtomicBool,
        mut write: impl FnMut(usize, &[u8]) -> Result<()>,
    ) -> Result<()> {
        for (index, buf) in self.output.into_iter().enumerate() {
            check(cancel)?;
            write(index, &buf[..file.block_len(index)])?;
            // The source can finish before the last buffers are returned.
            let _ = self.recycle.send(buf);
        }
        Ok(())
    }
}
