use std::{collections::HashSet, fs};

use rusqlite::Connection;

use super::*;

fn sample() -> Result<(tempfile::TempDir, PathBuf)> {
    let state = tempfile::tempdir()?;
    let dir = state.path().join("sync");
    fs::create_dir(&dir)?;
    let path = baseline(&dir, &[1; 32], &[2; 32], "peer:grant");
    Ok((state, path))
}

fn legacy_data() -> Vec<u8> {
    let mut bytes = b"N2KBASE2".to_vec();
    bytes.extend(u64::MAX.to_le_bytes());
    bytes.extend([3; 32]);
    bytes.extend((u64::MAX - 1).to_le_bytes());
    bytes.extend([4; 32]);
    bytes.extend([5; 32]);
    bytes.extend(*blake3::hash(&bytes).as_bytes());
    bytes
}

#[cfg(unix)]
#[test]
fn session_unlocks_even_if_a_child_still_holds_a_duplicate() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let lock = lock_session(dir.path())?;
    let inherited = lock._file.try_clone()?;
    assert!(lock_session(dir.path()).is_err());
    drop(lock);
    let next = lock_session(dir.path())?;
    drop(inherited);
    assert!(lock_session(dir.path()).is_err());
    drop(next);
    Ok(())
}

#[test]
fn migration_round_trips_all_metadata_and_requires_exclusive_access() -> Result<()> {
    let (state, path) = sample()?;
    let bytes = legacy_data();
    fs::write(&path, &bytes)?;
    let lock = lock_session(path.parent().unwrap())?;
    let db = Store::load(&path)?.unwrap();
    assert_eq!(db.header.generation, u64::MAX);
    assert_eq!(db.header.observed.key, [3; 32]);
    assert_eq!(db.get(&[4; 32])?, Some([5; 32]));
    drop(db);
    assert!(restore_legacy_history(state.path()).is_err());
    drop(lock);
    assert_eq!(restore_legacy_history(state.path())?, 1);
    assert_eq!(fs::read(&path)?, bytes);
    assert_eq!(restore_legacy_history(state.path())?, 0);
    Ok(())
}

#[test]
fn migration_failure_preserves_the_original_file() -> Result<()> {
    let (_state, path) = sample()?;
    let mut bytes = legacy_data();
    bytes[62] ^= 1;
    fs::write(&path, &bytes)?;
    assert!(Store::load(&path).is_err());
    assert_eq!(fs::read(&path)?, bytes);

    let mut duplicate = b"N2KBASE1".to_vec();
    duplicate.extend([1; 128]);
    duplicate.extend(*blake3::hash(&duplicate).as_bytes());
    fs::write(&path, &duplicate)?;
    assert!(Store::load(&path).is_err());
    assert_eq!(fs::read(&path)?, duplicate);
    Ok(())
}

#[test]
fn uncommitted_sparse_update_rolls_back_and_committed_update_preserves_siblings() -> Result<()> {
    let (state, path) = sample()?;
    let make_key = |name: &str| *blake3::hash(name.as_bytes()).as_bytes();
    let cancel = AtomicBool::new(false);
    let db = Store::create(&path)?;
    let mut plan = Plan::default();
    plan.common.insert("edit".to_owned(), [1; 32]);
    plan.common.insert("keep".to_owned(), [2; 32]);
    plan.common.insert("gone".to_owned(), [3; 32]);
    let first = Header {
        generation: 1,
        entries: 3,
        ..Header::default()
    };
    assert!(db.apply(&plan, None, first, &cancel)?);
    assert!(!path.exists());
    db.commit(&path)?;
    let next = Header {
        generation: 2,
        entries: 2,
        ..first
    };
    plan.common.clear();
    plan.common.insert("edit".to_owned(), [4; 32]);
    for commit in [false, true] {
        let db = Store::load(&path)?.unwrap();
        assert_eq!(db.header, first);
        assert_eq!(db.get(&make_key("edit"))?, Some([1; 32]));
        let keys = HashSet::from([make_key("edit"), make_key("gone")]);
        assert!(db.apply(&plan, Some(keys), next, &cancel)?);
        if commit {
            db.commit(&path)?;
        }
    }
    assert_eq!(restore_legacy_history(state.path())?, 1);
    let db = Store::load(&path)?.unwrap();
    assert_eq!(db.header, next);
    assert_eq!(db.get(&make_key("edit"))?, Some([4; 32]));
    assert_eq!(db.get(&make_key("keep"))?, Some([2; 32]));
    assert_eq!(db.get(&make_key("gone"))?, None);
    Ok(())
}

#[test]
fn damaged_sqlite_values_and_wrong_link_are_rejected() -> Result<()> {
    let (state, path) = sample()?;
    fs::write(&path, legacy_data())?;
    drop(Store::load(&path)?);
    let other = baseline(path.parent().unwrap(), &[1; 32], &[2; 32], "other");
    fs::copy(&path, &other)?;
    assert!(Store::load(&other).is_err());
    fs::remove_file(other)?;
    Connection::open(&path)?.execute("UPDATE files SET hash=zeroblob(32)", [])?;
    let db = Store::load(&path)?.unwrap();
    assert!(db.get(&[4; 32]).is_err());
    drop(db);
    assert!(restore_legacy_history(state.path()).is_err());
    assert!(fs::read(&path)?.starts_with(b"SQLite format 3\0"));
    Connection::open(&path)?.execute("UPDATE baseline SET entries=5", [])?;
    assert!(Store::load(&path).is_err());
    Ok(())
}
