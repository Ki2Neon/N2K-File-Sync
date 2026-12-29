mod pipeline;
mod small;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::sync::atomic::AtomicBool;
use std::time::SystemTime;

use anyhow::{Context, Result, ensure};
use cap_fs_ext::MetadataExt;
use cap_std::fs::{File, Metadata};

use crate::{
    BLOCK, BUFFER, CHECKPOINT_BLOCKS, CHECKPOINT_BYTES, Digest, Monitor, Phase, Summary, check,
    disk::{Folder, Root, Stage},
    manifest::{FileHashes, Record},
    names,
    plan::{Batch, Job, Plan},
    wire,
};

#[derive(Debug, Default)]
pub struct Published {
    pub modified: Option<SystemTime>,
    pub version: Option<Digest>,
}

#[derive(Default)]
pub struct PublicationLog {
    pub files: Vec<Published>,
    pub created_dirs: HashMap<String, Digest>,
}

pub fn execute<S: Read + Write>(
    stream: &mut BufReader<&mut S>,
    host: bool,
    root: &Root,
    plan: &Plan<'_>,
    monitor: &mut Monitor<'_>,
    peer_root: Digest,
    mut published: Option<&mut PublicationLog>,
) -> Result<Summary> {
    let (send, receive) = if host {
        (&plan.to_guest, &plan.to_host)
    } else {
        (&plan.to_host, &plan.to_guest)
    };
    monitor.progress.total_files = (send.jobs.len() + receive.jobs.len()) as u64;
    monitor.progress.total_bytes = send.bytes + receive.bytes;
    for path in &receive.dirs {
        monitor.at(Phase::Receiving, path)?;
        let (dir, name) = root.parent(path)?;
        dir.create_dir(name)
            .with_context(|| format!("フォルダーを作成できない {path}"))?;
        // Missing identity disables later cleanup, not the transfer.
        if let Some(log) = &mut published
            && let Ok(Some(id)) = dir.directory_identity(name)
        {
            log.created_dirs.insert((*path).to_owned(), id);
        }
    }
    let published = published.map(|log| &mut log.files);
    let mut buffers = pipeline::Buffers::default();
    // A conflict copy must reach the preferred peer before the other
    // endpoint receives a replacement for its original.
    if host == plan.host_first {
        write_batch(stream.get_mut(), root, send, monitor, &mut buffers)?;
        read_batch(stream, root, receive, monitor, &mut buffers, published)?;
    } else {
        read_batch(stream, root, receive, monitor, &mut buffers, published)?;
        write_batch(stream.get_mut(), root, send, monitor, &mut buffers)?;
    }
    Ok(Summary {
        peer_root,
        excluded: false,
        received_rules: receive
            .jobs
            .iter()
            .any(|job| names::split(&job.target).1 == ".gitignore"),
        sent_files: send.jobs.len() as u64,
        received_files: receive.jobs.len() as u64,
        skipped_files: plan.skipped,
        conflicts: plan.conflicts,
        sent_bytes: send.bytes,
        received_bytes: receive.bytes,
        reused_bytes: send.reused + receive.reused,
        created_dirs: receive.dirs.len() as u64,
        conflict_paths: plan.conflict_paths.clone(),
    })
}

fn write_batch<S: Read + Write>(
    stream: &mut S,
    root: &Root,
    batch: &Batch<'_>,
    monitor: &mut Monitor<'_>,
    buffers: &mut pipeline::Buffers,
) -> Result<()> {
    check(monitor.cancel)?;
    let mut w = BufWriter::with_capacity(BUFFER, stream);
    w.write_all(b"B")?;
    let mut jobs = batch.jobs.as_slice();
    while let Some((job, rest)) = jobs.split_first() {
        if let Some((group, tail)) = small::group(root, jobs) {
            small::send(&mut w, root, group, monitor, buffers)?;
            jobs = tail;
            continue;
        }
        monitor.at(Phase::Sending, job.source)?;
        send(&mut w, root, job, monitor, buffers)
            .with_context(|| format!("送信失敗 {}", job.source))?;
        monitor.progress.completed_files += 1;
        jobs = rest;
    }
    w.write_all(b"E")?;
    w.flush()?;
    Ok(())
}

fn read_batch<S: Read + Write>(
    r: &mut BufReader<&mut S>,
    root: &Root,
    batch: &Batch<'_>,
    monitor: &mut Monitor<'_>,
    buffers: &mut pipeline::Buffers,
    mut published: Option<&mut Vec<Published>>,
) -> Result<()> {
    check(monitor.cancel)?;
    ensure!(&wire::read::<1>(r)? == b"B", "転送開始を確認できない");
    let mut jobs = batch.jobs.as_slice();
    while let Some((job, rest)) = jobs.split_first() {
        if let Some((group, tail)) = small::group(root, jobs) {
            small::receive(r, root, group, monitor, buffers, published.as_deref_mut())?;
            jobs = tail;
            continue;
        }
        monitor.at(Phase::Receiving, &job.target)?;
        let result = receive(r, root, job, monitor, buffers, published.is_some())
            .with_context(|| format!("受信失敗 {}", job.target))?;
        if let Some(items) = &mut published {
            items.push(result);
        }
        monitor.progress.completed_files += 1;
        jobs = rest;
    }
    ensure!(&wire::read::<1>(r)? == b"E", "転送完了を確認できない");
    Ok(())
}

fn check_source(file: &File, from: &Record) -> Result<Metadata> {
    let md = file.metadata()?;
    ensure!(
        md.len() == from.size
            && md.modified().ok().map(|t| t.into_std()) == from.modified
            && from.identity.is_none_or(|id| id == (md.dev(), md.ino())),
        "走査後に送信元が変更された"
    );
    Ok(md)
}

fn same_version(initial: &Metadata, current: &Metadata) -> bool {
    initial.dev() == current.dev()
        && initial.ino() == current.ino()
        && initial.len() == current.len()
        && initial.modified().ok() == current.modified().ok()
}

fn remember(from: &Record, hashes: FileHashes) -> Result<()> {
    if let Some(slot) = &from.deferred {
        ensure!(slot.set(Box::new(hashes)).is_ok(), "転送ハッシュの重複");
    }
    Ok(())
}

fn finish_send(
    w: &mut impl Write,
    root: &Root,
    job: &Job<'_>,
    file: &File,
    hashes: FileHashes,
    cancel: &AtomicBool,
) -> Result<()> {
    let sent = check_source(file, job.from)?;
    if job.from.deferred.is_some()
        || (cfg!(windows)
            && job.from.size <= BLOCK as u64
            && matches!(&*root.base, Folder::Native(_)))
    {
        // The open handle alone would not detect a rename followed by a new
        // file under the original path. Re-resolve inside the granted root.
        let (dir, name) = root.parent(job.source)?;
        let current = dir.read_file(name)?.metadata()?;
        ensure!(same_version(&sent, &current), "送信中に送信元が変更された");
    }
    if job.from.deferred.is_some() {
        w.write_all(&hashes.hash)?;
        remember(job.from, hashes)?;
    }
    check(cancel)?;
    w.write_all(b"F")?;
    Ok(())
}

fn read_end(r: &mut impl Read, from: &Record) -> Result<Digest> {
    let expected = if from.deferred.is_some() {
        wire::read(r)?
    } else {
        from.hash
    };
    ensure!(&wire::read::<1>(r)? == b"F", "ファイル完了を確認できない");
    Ok(expected)
}

// Reusing and verifying many GiB locally can be slower than the transport's
// idle timeout. The writer yields the stream at deterministic boundaries so
// even a strictly half-duplex accessory can report progress.
fn wait_checkpoint<S: Read + Write>(w: &mut BufWriter<&mut S>, expected: u8) -> Result<()> {
    w.flush()?;
    ensure!(
        wire::read::<1>(w.get_mut())? == [expected],
        "差分処理の進捗確認に失敗した"
    );
    Ok(())
}

fn checkpoint(w: &mut impl Write, marker: u8) -> Result<()> {
    w.write_all(&[marker])?;
    w.flush()?;
    Ok(())
}

fn send<S: Read + Write>(
    w: &mut BufWriter<&mut S>,
    root: &Root,
    job: &Job<'_>,
    monitor: &mut Monitor<'_>,
    buffers: &mut pipeline::Buffers,
) -> Result<()> {
    let (dir, name) = root.parent(job.source)?;
    let mut file = dir.read_file(name)?;
    check_source(&file, job.from)?;
    let mut cursor = 0;
    let hashes = buffers.upload(
        job,
        monitor.cancel,
        |index, data| {
            if job.reused(index).is_none() {
                let at = index as u64 * BLOCK as u64;
                if cursor != at {
                    file.seek(SeekFrom::Start(at))?;
                }
                file.read_exact(data)?;
                cursor = at + data.len() as u64;
            }
            Ok(())
        },
        |index, data| {
            monitor.at(Phase::Sending, job.source)?;
            if job.reused(index).is_some() {
                if (index + 1).is_multiple_of(CHECKPOINT_BLOCKS) {
                    wait_checkpoint(w, b'R')?;
                }
            } else {
                w.write_all(data)?;
                monitor.progress.transferred_bytes += data.len() as u64;
            }
            Ok(())
        },
    )?;
    finish_send(w, root, job, &file, hashes, monitor.cancel)?;
    if let Some(old) = job.to {
        for _ in 0..old.size / CHECKPOINT_BYTES {
            check(monitor.cancel)?;
            wait_checkpoint(w, b'V')?;
        }
    }
    Ok(())
}

fn receive<S: Read + Write>(
    r: &mut BufReader<&mut S>,
    root: &Root,
    job: &Job<'_>,
    monitor: &mut Monitor<'_>,
    buffers: &mut pipeline::Buffers,
    record: bool,
) -> Result<Published> {
    let (dir, name) = root.parent(&job.target)?;
    let mut stage = Stage::new(&dir)?;
    let mut previous = if job.to.is_some() {
        Some(dir.read_file(name)?)
    } else {
        None
    };
    let mut cursor = 0;
    let hashes = buffers.download(
        job.from,
        monitor.cancel,
        |index, data| {
            monitor.at(Phase::Receiving, &job.target)?;
            if let Some(old_index) = job.reused(index) {
                let source = previous.as_mut().context("再利用するファイルがない")?;
                let at = old_index as u64 * BLOCK as u64;
                if cursor != at {
                    source.seek(SeekFrom::Start(at))?;
                }
                source.read_exact(data)?;
                cursor = at + data.len() as u64;
                if (index + 1).is_multiple_of(CHECKPOINT_BLOCKS) {
                    checkpoint(r.get_mut(), b'R')?;
                }
            } else {
                r.read_exact(data)?;
                monitor.progress.transferred_bytes += data.len() as u64;
            }
            Ok(())
        },
        Some(stage.file()),
    )?;
    let expected = read_end(r, job.from)?;
    ensure!(hashes.hash == expected, "受信ファイルの整合性エラー");
    remember(job.from, hashes)?;
    stage.file().sync_data()?;
    if let (Some(old), Some(expected)) = (previous.as_mut(), job.to) {
        verify_existing(&dir, old, expected, job, monitor, buffers, r.get_mut())?;
    }
    // Windows rejects replacement while the old destination is still open.
    drop(previous);
    check(monitor.cancel)?;
    if job.target != job.source {
        preserve(stage, &dir, name, job.from, monitor, buffers)?;
        return Ok(Published::default());
    }
    publish(stage, &dir, name, job.to.is_some(), record)
}

fn publish(
    mut stage: Stage<'_>,
    dir: &Folder,
    name: &str,
    replace: bool,
    record: bool,
) -> Result<Published> {
    // Keep proof from the held handle. A name-only lookup after all transfers
    // could accidentally claim a user replacement, even with the same bytes.
    let staged = record
        .then(|| Metadata::from_file(stage.file()).ok())
        .flatten();
    stage
        .persist(name, replace)
        .context("同名ファイルの作成または変更を検出したか、書き込みが許可されていない")?;
    let Some(staged) = staged else {
        return Ok(Published::default());
    };
    // Windows finalizes mtime on close. The local Android provider verifies
    // the renamed file in rw mode, but r mode can expose a different device.
    // Capture the latter as cleanup also uses a read-only descriptor.
    let metadata = match dir {
        Folder::Native(folder) => folder
            .dir
            .symlink_metadata(name)
            .ok()
            .filter(|m| m.dev() == staged.dev() && m.ino() == staged.ino()),
        Folder::Documents(_) => dir
            .read_file(name)
            .ok()
            .and_then(|file| file.metadata().ok())
            .filter(|m| m.dev() != staged.dev() || m.ino() == staged.ino()),
    };
    let Some(md) = metadata.filter(|md| md.len() == staged.len()) else {
        return Ok(Published::default());
    };
    Ok(Published {
        modified: md.modified().ok().map(|time| time.into_std()),
        version: crate::disk::identity(&md).ok(),
    })
}

/// An individual-file selection does not enumerate adjacent conflict copies.
/// If an interrupted or repeated sync targets the very same copy, accept it
/// only after comparing the bytes. Never overwrite another adjacent file.
fn preserve(
    stage: Stage<'_>,
    dir: &Folder,
    name: &str,
    expected: &Record,
    monitor: &Monitor<'_>,
    buffers: &mut pipeline::Buffers,
) -> Result<()> {
    match stage.persist(name, false) {
        Ok(()) => return Ok(()),
        Err(err)
            if err
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::AlreadyExists) => {}
        Err(err) => return Err(err),
    }
    let mut copy = dir.read_file(name)?;
    ensure!(
        copy.metadata()?.len() == expected.size,
        "競合コピーの保存先に別のファイルがある {name}"
    );
    let hashes = buffers.download(
        expected,
        monitor.cancel,
        |_, data| {
            copy.read_exact(data)?;
            Ok(())
        },
        None,
    )?;
    ensure!(
        hashes.hash == expected.hash && copy.metadata()?.len() == expected.size,
        "競合コピーの保存先に別のファイルがある {name}"
    );
    Ok(())
}

/// Do not replace a file edited after the manifest was built. Preserve any
/// divergent local version under a new name before publishing the update.
fn verify_existing(
    dir: &Folder,
    old: &mut File,
    expected: &Record,
    job: &Job<'_>,
    monitor: &mut Monitor<'_>,
    buffers: &mut pipeline::Buffers,
    reply: &mut impl Write,
) -> Result<()> {
    let initial = existing_version(old, expected)?;
    let mut backup = job.backup.as_ref().map(|_| Stage::new(dir)).transpose()?;
    old.rewind()?;
    let mut verified = 0;
    let hashes = buffers.download(
        expected,
        monitor.cancel,
        |_, data| {
            monitor.at(Phase::Receiving, &job.target)?;
            old.read_exact(data)?;
            verified += data.len() as u64;
            if verified != 0 && verified.is_multiple_of(CHECKPOINT_BYTES) {
                checkpoint(reply, b'V')?;
            }
            Ok(())
        },
        backup.as_mut().map(Stage::file),
    )?;
    ensure!(hashes.hash == expected.hash, "受信先が同期中に変更された");
    if let (Some(mut file), Some(path)) = (backup, &job.backup) {
        ensure!(
            names::split(path).0 == names::split(&job.target).0,
            "競合コピー先が不正"
        );
        file.file().sync_all()?;
        check(monitor.cancel)?;
        preserve(file, dir, names::split(path).1, expected, monitor, buffers)
            .with_context(|| format!("競合コピーを保存できない {path}"))?;
    }
    recheck_destination(dir, names::split(&job.target).1, &initial)
}

fn existing_version(old: &File, expected: &Record) -> Result<Metadata> {
    let initial = old.metadata()?;
    ensure!(initial.len() == expected.size, "受信先が変更された");
    Ok(initial)
}

fn recheck_destination(dir: &Folder, name: &str, initial: &Metadata) -> Result<()> {
    let current = dir.read_file(name)?.metadata()?;
    ensure!(
        same_version(initial, &current),
        "ファイルの確認中に受信先が変更された"
    );
    Ok(())
}
