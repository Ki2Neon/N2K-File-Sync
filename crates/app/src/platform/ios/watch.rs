use super::*;
use std::{collections::BTreeMap, time::Instant};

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
) -> Result<bool> {
    if *remaining == 0 {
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
            && !fingerprint(&path, scope, hash, remaining)?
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
            if !fingerprint(path, scope, &mut hash, &mut remaining)? {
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
