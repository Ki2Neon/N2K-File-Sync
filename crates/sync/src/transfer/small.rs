//! Independent single-block files have no checkpoint turns or conflict
//! copies. Overlap their disk operations on Windows while
//! keeping the wire and the published-mtime vector in agreed job order.
use std::{
    collections::VecDeque,
    sync::{atomic::Ordering, mpsc::sync_channel},
};

use super::*;

type Group<'a, 'b> = &'a [Job<'b>];

pub(super) fn group<'a, 'b>(
    root: &Root,
    jobs: Group<'a, 'b>,
) -> Option<(Group<'a, 'b>, Group<'a, 'b>)> {
    // Document providers have a single last-read version and recovery journal.
    // Never overlap operations on a grant, even on Windows provider tests.
    if !cfg!(windows) || !matches!(&*root.base, Folder::Native(_)) {
        return None;
    }
    let count = jobs
        .iter()
        .take_while(|job| {
            job.from.size <= BLOCK as u64
                && job.to.is_none_or(|old| old.size <= BLOCK as u64)
                && job.reuse.is_empty()
                && job.target == job.source
                && job.backup.is_none()
        })
        .count();
    (count >= 2).then(|| jobs.split_at(count))
}

fn run<Input: Send, Output: Send>(
    jobs: &[Job<'_>],
    monitor: &mut Monitor<'_>,
    buffers: &mut pipeline::Buffers,
    mut start: impl FnMut(&Job<'_>, &mut [u8], &mut Monitor<'_>) -> Result<Input>,
    work: impl Fn(&Job<'_>, &mut [u8], Input, &AtomicBool) -> Result<Output> + Sync,
    mut complete: impl FnMut(&Job<'_>, &[u8], Output, &mut Monitor<'_>) -> Result<()>,
) -> Result<()> {
    let pool = crate::hash_pool()?;
    let width = pool.current_num_threads().min(8).min(jobs.len());
    // A slot is reused for checking the old version once the new one is staged.
    let max = jobs
        .iter()
        .map(|job| job.from.size.max(job.to.map_or(0, |old| old.size)))
        .max()
        .unwrap_or(0) as usize;
    let mut available: Vec<_> = buffers.reserve(width, max).iter_mut().collect();
    let stopped = AtomicBool::new(false);
    let (work, stop) = (&work, &stopped);
    pool.in_place_scope_fifo(|scope| {
        let mut pending = VecDeque::with_capacity(width);
        let mut next = jobs.iter();
        let result = (|| -> Result<()> {
            for job in jobs {
                while !available.is_empty()
                    && let Some(item) = next.next()
                {
                    let buf = available.pop().expect("available buffer");
                    let len = item.from.size as usize;
                    let input = start(item, &mut buf[..len], monitor)?;
                    let (tx, rx) = sync_channel(1);
                    scope.spawn_fifo(move |_| {
                        let done = check(stop).and_then(|()| work(item, buf, input, stop));
                        let _ = tx.send((buf, done));
                    });
                    pending.push_back(rx);
                }
                let (buf, done) = pending.pop_front().expect("scheduled file").recv()?;
                let done = done.with_context(|| format!("ファイル転送失敗 {}", job.target))?;
                check(monitor.cancel)?;
                complete(job, &buf[..job.from.size as usize], done, monitor)?;
                monitor.progress.completed_files += 1;
                available.push(buf);
            }
            Ok(())
        })();
        stopped.store(true, Ordering::Release);
        result
    })
}

pub(super) fn send(
    w: &mut impl Write,
    root: &Root,
    jobs: &[Job<'_>],
    monitor: &mut Monitor<'_>,
    buffers: &mut pipeline::Buffers,
) -> Result<()> {
    let cancel = monitor.cancel;
    run(
        jobs,
        monitor,
        buffers,
        |job, _, monitor| monitor.at(Phase::Sending, job.source),
        |job, buf, (), _| {
            check(cancel)?;
            let data = &mut buf[..job.from.size as usize];
            let (dir, name) = root.parent(job.source)?;
            let mut file = dir.read_file(name)?;
            check_source(&file, job.from)?;
            file.read_exact(data)?;
            let hashes = pipeline::single(data)?;
            ensure!(
                job.from.deferred.is_some() || hashes.hash == job.from.hash,
                "送信元の内容が変更された"
            );
            Ok((file, hashes))
        },
        |job, data, (file, hashes), monitor| {
            w.write_all(data)?;
            monitor.progress.transferred_bytes += data.len() as u64;
            finish_send(w, root, job, &file, hashes, cancel)
        },
    )
}

pub(super) fn receive(
    r: &mut impl Read,
    root: &Root,
    jobs: &[Job<'_>],
    monitor: &mut Monitor<'_>,
    buffers: &mut pipeline::Buffers,
    mut published: Option<&mut Vec<Option<SystemTime>>>,
) -> Result<()> {
    let record_time = published.is_some();
    let cancel = monitor.cancel;
    run(
        jobs,
        monitor,
        buffers,
        |job, data, monitor| {
            monitor.at(Phase::Receiving, &job.target)?;
            r.read_exact(data)?;
            monitor.progress.transferred_bytes += data.len() as u64;
            read_end(r, job.from)
        },
        |job, buf, expected, stop| {
            check(cancel)?;
            let data = &buf[..job.from.size as usize];
            let hashes = pipeline::single(data)?;
            ensure!(hashes.hash == expected, "受信ファイルの整合性エラー");
            let (dir, name) = root.parent(&job.target)?;
            let mut stage = Stage::new(&dir)?;
            let previous = job.to.map(|_| dir.read_file(name)).transpose()?;
            stage.file().write_all(data)?;
            stage.file().sync_data()?;
            if let (Some(mut old), Some(version)) = (previous, job.to) {
                let initial = existing_version(&old, version)?;
                let original = &mut buf[..version.size as usize];
                old.read_exact(original)?;
                ensure!(
                    pipeline::single(original)?.hash == version.hash,
                    "受信先が同期中に変更された"
                );
                recheck_destination(&dir, name, &initial)?;
                // Windows requires both destination handles closed before persist.
            }
            check(cancel)?;
            check(stop)?;
            remember(job.from, hashes)?;
            publish(stage, &dir, name, job.to.is_some(), record_time)
        },
        |_, _, modified, _| {
            if let Some(times) = &mut published {
                times.push(modified);
            }
            Ok(())
        },
    )
}
