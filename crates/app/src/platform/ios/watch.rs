use crate::platform::WatchScope;
use anyhow::{Result, ensure};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

type Location = (String, PathBuf, Option<String>, WatchScope);

/// Periodic metadata hints complement the normal inventory patrol. iOS has
/// no desktop FSEvents service. Never recurse into links or an unselected
/// sibling of a file. A large tree falls back to a bounded full invalidation.
#[derive(Default)]
pub struct FolderMonitor {
    folders: Vec<Location>,
    previous: BTreeMap<usize, blake3::Hash>,
    next: Option<Instant>,
    large: Option<Instant>,
}

fn fingerprint(
    dir: &Path,
    scope: &WatchScope,
    hash: &mut blake3::Hasher,
    remaining: &mut usize,
    depth: usize,
) -> Result<bool> {
    if depth >= 96 || *remaining == 0 {
        return Ok(false);
    }
    ensure!(dir.symlink_metadata()?.is_dir(), "選択フォルダーが変わった");
    let mut paths = vec![];
    if let WatchScope::File(name) = scope {
        let path = dir.join(name);
        if path.try_exists()? {
            paths.push(path);
        }
    } else {
        for item in std::fs::read_dir(dir)? {
            if paths.len() >= *remaining {
                return Ok(false);
            }
            paths.push(item?.path());
        }
        paths.sort();
    }
    for path in paths {
        if *remaining == 0 {
            return Ok(false);
        }
        *remaining -= 1;
        let md = path.symlink_metadata()?;
        if md.is_symlink() {
            continue;
        }
        hash.update(path.as_os_str().as_encoded_bytes());
        hash.update(&md.len().to_le_bytes());
        hash.update(
            &md.modified()?
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
                .to_le_bytes(),
        );
        if md.is_dir()
            && !matches!(scope, WatchScope::File(_))
            && !fingerprint(&path, scope, hash, remaining, depth + 1)?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

impl FolderMonitor {
    pub fn new() -> Result<Self> {
        Ok(Self::default())
    }
    pub fn configure(&mut self, items: &[Location]) -> Result<()> {
        self.folders = items.to_vec();
        self.previous.clear();
        self.next = None;
        self.large = None;
        Ok(())
    }
    pub fn poll_interval(&self) -> Option<Duration> {
        Some(Duration::from_secs(4))
    }
    pub fn poll_changes(&mut self, flush: bool) -> Result<Vec<(String, Option<String>)>> {
        let now = Instant::now();
        if !flush && self.next.is_some_and(|n| now < n) {
            return Ok(vec![]);
        }
        self.next = Some(now + Duration::from_secs(4));
        let mut events = vec![];
        let mut remaining = 4096;
        let mut overflow = false;
        for (index, (id, path, _, scope)) in self.folders.iter().enumerate() {
            let mut hash = blake3::Hasher::new();
            if !fingerprint(path, scope, &mut hash, &mut remaining, 0)? {
                if flush || self.large.is_none_or(|at| now >= at) {
                    events.push((id.clone(), None));
                    overflow = true;
                }
                continue;
            }
            let value = hash.finalize();
            if self
                .previous
                .insert(index, value)
                .is_some_and(|old| old != value)
            {
                events.push((id.clone(), None));
            }
        }
        if overflow {
            self.large = Some(now + Duration::from_secs(60))
        }
        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn ios_file_watch_does_not_follow_siblings() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut monitor = FolderMonitor::new()?;
        let selected = tmp.path().join("selected");
        fs::write(&selected, b"s")?;
        monitor.configure(&[(
            "file".into(),
            tmp.path().into(),
            None,
            WatchScope::File("selected".into()),
        )])?;
        assert!(monitor.poll_changes(true)?.is_empty());
        fs::write(tmp.path().join("sibling"), b"not shared")?;
        assert!(monitor.poll_changes(true)?.is_empty());
        fs::write(&selected, b"new data")?;
        assert_eq!(monitor.poll_changes(true)?, vec![("file".into(), None)]);
        fs::remove_file(selected)?;
        assert_eq!(monitor.poll_changes(true)?, vec![("file".into(), None)]);
        Ok(())
    }

    #[test]
    fn ios_tree_monitor_detects_nested_updates_and_missing_root() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let child = tmp.path().join("child");
        fs::create_dir(&child)?;
        let entry = child.join("entry");
        fs::write(&entry, b"1")?;
        let mut monitor = FolderMonitor::new()?;
        monitor.configure(&[("folder".into(), tmp.path().into(), None, WatchScope::Tree)])?;
        assert_eq!(monitor.poll_interval(), Some(Duration::from_secs(4)));
        assert!(monitor.poll_changes(true)?.is_empty());
        fs::write(&entry, b"2 bytes")?;
        assert_eq!(
            monitor.poll_changes(true)?,
            vec![("folder".to_string(), None)]
        );
        tmp.close()?;
        assert!(monitor.poll_changes(true).is_err());
        Ok(())
    }

    #[test]
    fn ios_watch_budget_falls_back_to_inventory() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        fs::write(tmp.path().join("a"), b"a")?;
        fs::write(tmp.path().join("b"), b"b")?;
        let mut budget = 1;
        let mut hash = blake3::Hasher::new();
        assert!(!fingerprint(
            tmp.path(),
            &WatchScope::Tree,
            &mut hash,
            &mut budget,
            0
        )?);
        assert!(!fingerprint(
            tmp.path(),
            &WatchScope::Tree,
            &mut hash,
            &mut budget,
            96
        )?);
        Ok(())
    }
}
