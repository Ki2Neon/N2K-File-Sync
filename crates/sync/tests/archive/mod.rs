//! Run both in private app storage and on Android's shared storage.
use super::*;
use n2k_sync::archive::{Archive, DigestCache, Scan, Source};
use std::time::{SystemTime, UNIX_EPOCH};

fn single(root: &Archive, mode: Scan<'_>) -> Result<Source> {
    let mut files = Vec::new();
    root.scan(
        &AtomicBool::new(false),
        mode,
        |_, _| true,
        |_, item| {
            if let Some(item) = item {
                files.push(item);
            }
            Ok(())
        },
    )?;
    assert_eq!(files.len(), 1);
    Ok(files.pop().unwrap())
}

#[test]
fn release_is_bound_to_identity_content_and_final_authorization() -> Result<()> {
    let pair = Pair::new()?;
    let path = pair.host.root.join("photo.jpg");
    fs::write(&path, b"AAAA")?;
    let source = Archive::open(&pair.host, None, None)?;
    let cache = DigestCache::default();
    let item = single(
        &source,
        Scan::Backup {
            cache: &cache,
            cutoff: None,
        },
    )?;
    let modified = item.modified.unwrap();
    let boundary = modified + Duration::from_secs(30 * 86400);
    // SystemTime on Windows is represented in 100-nanosecond FILETIME ticks.
    let tick = Duration::from_nanos(if cfg!(windows) { 100 } else { 1 });
    let before = boundary - tick;
    assert!(before < boundary);
    assert!(!item.due(before, 30));
    assert!(item.due(boundary, 30));
    let conflict = Source {
        path: "album/photo (n2k-conflict-old).jpg".into(),
        ..item.clone()
    };
    assert!(!conflict.due(boundary, 30));
    assert!(!item.due(modified - Duration::from_secs(1), 1));
    assert!(!item.due(SystemTime::now(), 0));
    for time in [None, Some(UNIX_EPOCH)] {
        let invalid = Source {
            modified: time,
            ..item.clone()
        };
        assert!(!invalid.due(boundary, 1));
    }
    let stop = AtomicBool::new(false);
    let denied = source.remove_verified_source(
        &item,
        &stop,
        || -> Result<()> { anyhow::bail!("paused") },
        #[cfg(windows)]
        |_| panic!("no authorization"),
    );
    assert!(denied.is_err() && path.exists());
    fs::write(&path, b"BBBB")?;
    fs::File::options()
        .write(true)
        .open(&path)?
        .set_modified(modified)?;
    let updated = single(
        &source,
        Scan::Backup {
            cache: &cache,
            cutoff: Some((boundary, 30)),
        },
    )?;
    assert_ne!(item.digest, updated.digest);
    assert!(!source.remove_verified_source(
        &item,
        &stop,
        || Ok(()),
        #[cfg(windows)]
        |_| panic!("different bytes")
    )?);
    stop.store(true, Ordering::Release);
    assert!(
        source
            .remove_verified_source(
                &updated,
                &stop,
                || Ok(()),
                #[cfg(windows)]
                |_| panic!("cancelled")
            )
            .is_err()
    );
    assert_eq!(fs::read(&path)?, b"BBBB");
    #[cfg(any(target_os = "android", target_os = "linux"))]
    {
        stop.store(false, Ordering::Release);
        assert!(source.remove_verified_source(&updated, &stop, || Ok(()))?);
        assert!(!path.exists());
    }
    Ok(())
}

#[cfg(any(target_os = "android", target_os = "linux"))]
#[test]
fn replaced_file_is_restored_even_if_the_name_changes_at_cleanup() -> Result<()> {
    let pair = Pair::new()?;
    let path = pair.host.root.join("source.jpg");
    let moved = pair.host.root.join("moved.jpg");
    fs::write(&path, b"verified")?;
    let root = Archive::open(&pair.host, None, None)?;
    let item = single(&root, Scan::Fresh)?;
    let stop = AtomicBool::new(false);
    // Last possible race between re-hashing the open handle and isolating
    // the directory entry. Never remove the replacement at this path.
    let result = root.remove_verified_source(&item, &stop, || {
        fs::rename(&path, &moved)?;
        fs::write(&path, b"new file")?;
        Ok(())
    });
    assert!(result.is_err());
    assert_eq!(fs::read(&path)?, b"new file");
    assert_eq!(fs::read(&moved)?, b"verified");
    assert_eq!(fs::read_dir(&pair.host.root)?.count(), 2);
    Ok(())
}

#[test]
fn destination_checks_each_publication_and_never_clobbers_a_racing_file() -> Result<()> {
    let pair = Pair::new()?;
    let receiver = Archive::open(&pair.guest, None, None)?;
    let mut dst = receiver.destination();
    let stop = AtomicBool::new(false);
    let digest = *blake3::hash(b"safe").as_bytes();
    let plan = dst.plan("album/photo", 4, digest, &stop, None)?;
    assert!(!plan.present());
    let file = pair.guest.root.join("album/photo");
    fs::write(&file, b"race")?;
    assert!(
        dst.receive(&plan, &mut b"safe".as_slice(), &stop, |_| {})
            .is_err()
    );
    assert_eq!(fs::read(&file)?, b"race");
    let mut dst = receiver.destination();
    let alternate = dst.plan("album/photo", 4, digest, &stop, None)?;
    assert!(alternate.alternate() && !alternate.present());
    assert!(
        dst.receive(&alternate, &mut b"bad!".as_slice(), &stop, |_| {})
            .is_err()
    );
    assert_eq!(fs::read_dir(file.parent().unwrap())?.count(), 1);
    dst.receive(&alternate, &mut b"safe".as_slice(), &stop, |_| {})?;
    dst.confirm(&alternate, &stop)?;
    let existing = dst.plan("album/photo", 4, digest, &stop, None)?;
    assert!(existing.alternate() && existing.present());
    for other in fs::read_dir(file.parent().unwrap())? {
        let other = other?.path();
        if other != file {
            fs::write(other, b"edit")?;
        }
    }
    assert!(dst.confirm(&existing, &stop).is_err());
    assert!(dst.plan("../private", 4, digest, &stop, None).is_err());
    assert!(dst.directory("album/../sibling").is_err());
    let selected = Archive::open(&pair.guest, None, Some("fixed"))?;
    assert!(
        selected
            .destination()
            .plan("other", 4, digest, &stop, None)
            .is_err()
    );
    assert!(selected.destination().directory("fixed").is_err());
    Ok(())
}
