use std::{fs, io::Cursor, sync::OnceLock};

use super::*;
use crate::history::Previous;

fn deferred(size: usize) -> Record {
    Record {
        size: size as u64,
        deferred: Some(OnceLock::new()),
        identity: None,
        hash: [0; 32],
        blocks: Vec::new(),
        modified: None,
        previous: Previous {
            direct: None,
            relay: None,
        },
    }
}

fn new_file<'a>(name: &'a str, from: &'a Record) -> Job<'a> {
    Job {
        source: name,
        target: name.to_owned(),
        from,
        to: None,
        backup: None,
        reuse: Vec::new(),
        bytes: from.size,
    }
}

fn known(data: &[u8]) -> Record {
    Record {
        deferred: None,
        hash: *blake3::hash(data).as_bytes(),
        ..deferred(data.len())
    }
}

#[test]
fn independent_updates_recheck_both_files_before_replacement() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = Root {
        id: [0; 32],
        selection: None,
        base: Folder::native(temp.path())?.into(),
    };
    let cancel = AtomicBool::new(false);
    let mut monitor = Monitor::new(&|_| {}, &cancel);
    let mut buffers = pipeline::Buffers::default();
    let old = known(b"old-value");
    let new = known(b"new");
    let a = temp.path().join("a");
    let b = temp.path().join("b");
    let jobs = [
        Job {
            to: Some(&old),
            ..new_file("a", &new)
        },
        Job {
            to: Some(&old),
            ..new_file("b", &new)
        },
    ];
    #[cfg(windows)]
    assert!(small::group(&root, &jobs).is_some());
    for changed in [false, true] {
        fs::write(&a, b"old-value")?;
        fs::write(&b, if changed { b"my-change" } else { b"old-value" })?;
        let result = small::receive(
            &mut &b"newFnewF"[..],
            &root,
            &jobs,
            &mut monitor,
            &mut buffers,
            None,
        );
        if changed {
            assert!(format!("{:#}", result.unwrap_err()).contains("受信先が同期中に変更された"));
            assert_eq!(fs::read(&b)?, b"my-change");
        } else {
            result?;
            assert_eq!(fs::read(&a)?, b"new");
            assert_eq!(fs::read(&b)?, b"new");
        }
        assert_eq!(fs::read_dir(temp.path())?.count(), 2);
    }
    // Preserve metadata to exercise the content check independently of mtime.
    let mut stale = known(b"old-value");
    stale.modified = Some(fs::metadata(&b)?.modified()?);
    let jobs = [Job {
        to: Some(&new),
        ..new_file("b", &stale)
    }];
    let mut wire = Vec::new();
    let error = small::send(&mut wire, &root, &jobs, &mut monitor, &mut buffers).unwrap_err();
    assert!(format!("{error:#}").contains("送信元の内容が変更された"));
    assert!(wire.is_empty());
    Ok(())
}

#[test]
fn deferred_partial_tail_and_bad_trailer() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = Root {
        id: [0; 32],
        selection: None,
        base: Folder::native(temp.path())?.into(),
    };
    let cancel = AtomicBool::new(false);
    let mut monitor = Monitor::new(&|_| {}, &cancel);
    let mut buffers = pipeline::Buffers::default();
    let mut data = vec![31; BLOCK + 7];
    data[BLOCK..].fill(55);
    let record = deferred(data.len());
    let job = new_file("payload", &record);
    let mut wire = Vec::new();
    let mut reads = Vec::new();
    let sent = buffers.upload(
        &job,
        &cancel,
        |index, block| {
            reads.push((index, block.len()));
            let offset = index * BLOCK;
            block.copy_from_slice(&data[offset..offset + block.len()]);
            Ok(())
        },
        |_, block| {
            wire.extend_from_slice(block);
            Ok(())
        },
    )?;
    assert_eq!(reads, [(0, BLOCK), (1, 7)]);
    assert_eq!(sent.hash, *blake3::hash(&data).as_bytes());
    let expected: Vec<_> = data
        .chunks(BLOCK)
        .map(|b| *blake3::hash(b).as_bytes())
        .collect();
    assert_eq!(sent.blocks, expected);
    wire.extend_from_slice(&sent.hash);
    wire.push(b'F');
    for corrupt in [true, false] {
        wire[data.len()] ^= 1;
        let mut peer = Cursor::new(&mut wire);
        let result = receive(
            &mut BufReader::new(&mut peer),
            &root,
            &job,
            &mut monitor,
            &mut buffers,
            false,
        );
        if corrupt {
            assert!(result.unwrap_err().to_string().contains("整合性"));
            assert!(record.deferred.as_ref().unwrap().get().is_none());
            assert_eq!(fs::read_dir(temp.path())?.count(), 0);
        } else {
            result?;
            let received = record.deferred.as_ref().unwrap().get().unwrap();
            assert_eq!(received.blocks, sent.blocks);
            assert_eq!(received.hash, sent.hash);
            assert_eq!(fs::read(temp.path().join("payload"))?, data);
        }
    }
    Ok(())
}

#[test]
fn second_read_can_overlap_the_first_write() -> Result<()> {
    use std::{sync::mpsc, time::Duration};
    let record = deferred(BLOCK + 3);
    let job = new_file("stream", &record);
    let caller = std::thread::current().id();
    let (started, wait_start) = mpsc::channel();
    let (done, wait_done) = mpsc::channel();
    let timeout = Duration::from_secs(3);
    pipeline::Buffers::default().upload(
        &job,
        &AtomicBool::new(false),
        move |index, _| {
            assert_ne!(caller, std::thread::current().id());
            if index == 1 {
                started.send(())?;
                wait_done.recv_timeout(timeout)?;
            }
            Ok(())
        },
        |index, _| {
            assert_eq!(caller, std::thread::current().id());
            if index == 0 {
                wait_start.recv_timeout(timeout)?;
                done.send(())?;
            }
            Ok(())
        },
    )?;
    Ok(())
}

#[test]
fn failed_consumer_releases_limited_read_ahead() {
    let cancel = AtomicBool::new(false);
    let record = deferred(10 * BLOCK);
    let job = new_file("interrupted", &record);
    let mut buffers = pipeline::Buffers::default();
    let mut reads = 0;
    let err = buffers
        .upload(
            &job,
            &cancel,
            |_, _| {
                reads += 1;
                Ok(())
            },
            |_, _| anyhow::bail!("disconnect"),
        )
        .unwrap_err();
    assert_eq!(err.to_string(), "disconnect");
    assert!((1..=8).contains(&reads));
}

#[test]
fn independent_new_files_include_empty_and_never_overwrite_existing() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = Root {
        id: [0; 32],
        selection: None,
        base: Folder::native(temp.path())?.into(),
    };
    let records: Vec<_> = (0..13).map(deferred).collect();
    let names: Vec<_> = (0..records.len()).map(|i| format!("item-{i}")).collect();
    let jobs: Vec<_> = names
        .iter()
        .zip(&records)
        .map(|(name, file)| new_file(name, file))
        .collect();
    let cancel = AtomicBool::new(false);
    let mut monitor = Monitor::new(&|_| {}, &cancel);
    let mut buffers = pipeline::Buffers::default();
    let mut times = Vec::new();
    let mut wire = Vec::new();
    for i in 0..jobs.len() {
        let data = vec![i as u8; i];
        wire.extend_from_slice(&data);
        wire.extend_from_slice(blake3::hash(&data).as_bytes());
        wire.push(b'F');
    }
    small::receive(
        &mut wire.as_slice(),
        &root,
        &jobs,
        &mut monitor,
        &mut buffers,
        Some(&mut times),
    )?;
    assert_eq!(times.len(), jobs.len());
    for (i, job) in jobs.iter().enumerate() {
        assert_eq!(fs::read(temp.path().join(&job.target))?, vec![i as u8; i]);
    }
    let saved = temp.path().join("item-0");
    fs::write(&saved, b"outside edit")?;
    let overlap = deferred(0);
    let result = small::receive(
        &mut wire.as_slice(),
        &root,
        &[new_file("item-0", &overlap)],
        &mut monitor,
        &mut buffers,
        None,
    );
    assert!(result.is_err());
    assert_eq!(fs::read(saved)?, b"outside edit");
    Ok(())
}
