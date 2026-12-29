use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::time::SystemTime;

use anyhow::{Context, Result, ensure};
use cap_fs_ext::MetadataExt;
use cap_std::fs::File;

use crate::{
    BLOCK, BUFFER, CHECKPOINT_BLOCKS, CHECKPOINT_BYTES, Digest, Monitor, Phase, Summary, check,
    disk::{Folder, Root, Stage},
    manifest::Record,
    names,
    plan::{Batch, Job, Plan},
    wire,
};

pub fn execute<S: Read + Write>(
    stream: &mut BufReader<&mut S>,
    host: bool,
    root: &Root,
    plan: &Plan<'_>,
    monitor: &mut Monitor<'_>,
    peer_root: Digest,
    published: Option<&mut Vec<Option<SystemTime>>>,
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
    }
    let mut buf = vec![0u8; BLOCK];
    // A conflict copy must reach the preferred peer before the other
    // endpoint receives a replacement for its original.
    if host == plan.host_first {
        write_batch(stream.get_mut(), root, send, monitor, &mut buf)?;
        read_batch(stream, root, receive, monitor, &mut buf, published)?;
    } else {
        read_batch(stream, root, receive, monitor, &mut buf, published)?;
        write_batch(stream.get_mut(), root, send, monitor, &mut buf)?;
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
    buf: &mut [u8],
) -> Result<()> {
    check(monitor.cancel)?;
    let mut w = BufWriter::with_capacity(BUFFER, stream);
    w.write_all(b"B")?;
    for job in &batch.jobs {
        monitor.at(Phase::Sending, job.source)?;
        send(&mut w, root, job, monitor, buf)
            .with_context(|| format!("送信失敗 {}", job.source))?;
        monitor.progress.completed_files += 1;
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
    buf: &mut [u8],
    mut published: Option<&mut Vec<Option<SystemTime>>>,
) -> Result<()> {
    check(monitor.cancel)?;
    ensure!(&wire::read::<1>(r)? == b"B", "転送開始を確認できない");
    for job in &batch.jobs {
        monitor.at(Phase::Receiving, &job.target)?;
        let modified = receive(r, root, job, monitor, buf, published.is_some())
            .with_context(|| format!("受信失敗 {}", job.target))?;
        if let Some(times) = &mut published {
            times.push(modified);
        }
        monitor.progress.completed_files += 1;
    }
    ensure!(&wire::read::<1>(r)? == b"E", "転送完了を確認できない");
    Ok(())
}

fn check_source(file: &File, from: &Record) -> Result<()> {
    let md = file.metadata()?;
    ensure!(
        md.len() == from.size && md.modified().ok().map(|t| t.into_std()) == from.modified,
        "走査後に送信元が変更された"
    );
    Ok(())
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
    buf: &mut [u8],
) -> Result<()> {
    let (dir, name) = root.parent(job.source)?;
    let mut file = dir.read_file(name)?;
    check_source(&file, job.from)?;
    let mut cursor = 0;
    for index in 0..job.from.size.div_ceil(BLOCK as u64) as usize {
        monitor.at(Phase::Sending, job.source)?;
        if job.reused(index).is_some() {
            if (index + 1).is_multiple_of(CHECKPOINT_BLOCKS) {
                wait_checkpoint(w, b'R')?;
            }
            continue;
        }
        let at = index as u64 * BLOCK as u64;
        if cursor != at {
            file.seek(SeekFrom::Start(at))?;
        }
        let data = &mut buf[..job.from.block_len(index)];
        file.read_exact(data)?;
        cursor = at + data.len() as u64;
        let expected = job.from.blocks.get(index).unwrap_or(&job.from.hash);
        ensure!(
            blake3::hash(data).as_bytes() == expected,
            "送信元の内容が変更された"
        );
        w.write_all(data)?;
        monitor.progress.transferred_bytes += data.len() as u64;
    }
    check_source(&file, job.from)?;
    check(monitor.cancel)?;
    w.write_all(b"F")?;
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
    buf: &mut [u8],
    record_time: bool,
) -> Result<Option<SystemTime>> {
    let (dir, name) = root.parent(&job.target)?;
    let mut stage = Stage::new(&dir)?;
    let mut previous = if job.to.is_some() {
        Some(dir.read_file(name)?)
    } else {
        None
    };
    let mut hash = blake3::Hasher::new();
    let mut cursor = 0;
    for index in 0..job.from.size.div_ceil(BLOCK as u64) as usize {
        monitor.at(Phase::Receiving, &job.target)?;
        let data = &mut buf[..job.from.block_len(index)];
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
        hash.update(data);
        stage.file().write_all(data)?;
    }
    ensure!(&wire::read::<1>(r)? == b"F", "ファイル完了を確認できない");
    ensure!(
        hash.finalize().as_bytes() == &job.from.hash,
        "受信ファイルの整合性エラー"
    );
    stage.file().sync_data()?;
    if let (Some(old), Some(expected)) = (previous.as_mut(), job.to) {
        verify_existing(&dir, old, expected, job, monitor, buf, r.get_mut())?;
    }
    // Windows rejects replacement while the old destination is still open.
    drop(previous);
    check(monitor.cancel)?;
    if job.target != job.source {
        preserve(stage, &dir, name, job.from, monitor, buf)?;
        return Ok(None);
    }
    // A provider rename preserves the staged inode. Read only its metadata,
    // before handing the descriptor back. Windows finalizes mtime at close.
    let modified = if record_time && matches!(&*dir, Folder::Documents(_)) {
        stage.file().metadata().and_then(|m| m.modified()).ok()
    } else {
        None
    };
    stage
        .persist(name, job.to.is_some())
        .context("同名ファイルの作成または変更を検出したか、書き込みが許可されていない")?;
    if record_time && let Folder::Native(native) = &*dir {
        return Ok(native
            .dir
            .symlink_metadata(name)
            .and_then(|m| m.modified())
            .ok()
            .map(|m| m.into_std()));
    }
    Ok(modified)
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
    buf: &mut [u8],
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
    let mut remaining = expected.size;
    let mut hash = blake3::Hasher::new();
    while remaining > 0 {
        check(monitor.cancel)?;
        let data = &mut buf[..remaining.min(BLOCK as u64) as usize];
        copy.read_exact(data)?;
        hash.update(data);
        remaining -= data.len() as u64;
    }
    ensure!(
        hash.finalize().as_bytes() == &expected.hash && copy.metadata()?.len() == expected.size,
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
    buf: &mut [u8],
    reply: &mut impl Write,
) -> Result<()> {
    let initial = old.metadata()?;
    ensure!(initial.len() == expected.size, "受信先が変更された");
    let mut backup = job.backup.as_ref().map(|_| Stage::new(dir)).transpose()?;
    old.rewind()?;
    let mut remaining = expected.size;
    let mut hash = blake3::Hasher::new();
    while remaining > 0 {
        monitor.at(Phase::Receiving, &job.target)?;
        let data = &mut buf[..remaining.min(BLOCK as u64) as usize];
        old.read_exact(data)?;
        hash.update(data);
        if let Some(file) = &mut backup {
            file.file().write_all(data)?;
        }
        remaining -= data.len() as u64;
        if (expected.size - remaining).is_multiple_of(CHECKPOINT_BYTES) {
            checkpoint(reply, b'V')?;
        }
    }
    ensure!(
        hash.finalize().as_bytes() == &expected.hash,
        "受信先が同期中に変更された"
    );
    if let (Some(mut file), Some(path)) = (backup, &job.backup) {
        ensure!(
            names::split(path).0 == names::split(&job.target).0,
            "競合コピー先が不正"
        );
        file.file().sync_all()?;
        check(monitor.cancel)?;
        preserve(file, dir, names::split(path).1, expected, monitor, buf)
            .with_context(|| format!("競合コピーを保存できない {path}"))?;
    }
    let current = dir.read_file(names::split(&job.target).1)?.metadata()?;
    ensure!(
        initial.dev() == current.dev()
            && initial.ino() == current.ino()
            && initial.len() == current.len()
            && initial.modified().ok() == current.modified().ok(),
        "ファイルの確認中に受信先が変更された"
    );
    Ok(())
}
