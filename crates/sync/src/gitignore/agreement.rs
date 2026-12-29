//! Decide which version of each in-scope rule file will survive this pass
//! before selecting files. Only hashes and already approved directory names
//! cross the wire here. Rules themselves remain local until normal transfer.

use std::{
    collections::BTreeMap,
    io::{BufReader, Read, Write},
    sync::atomic::AtomicBool,
};

use anyhow::{Result, ensure};

use super::{Layer, MAX_FILES, Paths, Rules, Source};
use crate::{
    Digest, Heartbeat, check,
    disk::{Listing, Root},
    history::{History, Previous},
    manifest::{MAX_ENTRIES, MAX_NAMES},
    names,
    plan::Resolution,
    wire,
};

pub(super) struct Level<'a> {
    pub root: &'a Root,
    pub parents: &'a [String],
    pub peer: &'a Paths,
    pub depth: usize,
    pub history: &'a History,
    pub cancel: &'a AtomicBool,
}

struct Version {
    hash: Digest,
    previous: Previous,
}

type Candidates = BTreeMap<String, (Version, Vec<u8>)>;

fn write(w: &mut dyn Write, files: &Candidates, cancel: &AtomicBool) -> Result<()> {
    w.write_all(&u32::try_from(files.len())?.to_le_bytes())?;
    for (parent, (version, _)) in files {
        check(cancel)?;
        wire::write_name(w, parent)?;
        w.write_all(&version.hash)?;
        w.write_all(&[version.previous.flags()])?;
        version.previous.write(w)?;
    }
    Ok(())
}

fn read(
    r: &mut dyn Read,
    peer: &Paths,
    depth: usize,
    total: &mut usize,
    relay: bool,
    cancel: &AtomicBool,
) -> Result<BTreeMap<String, Version>> {
    let count = u32::from_le_bytes(wire::read(r)?) as usize;
    ensure!(
        count <= MAX_FILES - *total,
        "相手の .gitignore の数が上限を超えた"
    );
    *total += count;
    let mut versions = BTreeMap::new();
    for _ in 0..count {
        check(cancel)?;
        let parent = wire::read_name(r)?;
        ensure!(
            (depth == 0 && parent.is_empty())
                || (peer.get(&parent) == Some(&true) && parent.matches('/').count() + 1 == depth),
            "対象範囲外の .gitignore が指定された"
        );
        let hash = wire::read(r)?;
        let [flags] = wire::read(r)?;
        let previous = Previous::read(r, flags, relay)?;
        ensure!(
            versions
                .insert(parent, Version { hash, previous })
                .is_none(),
            ".gitignore の指定に重複がある"
        );
    }
    Ok(versions)
}

impl Rules {
    pub(super) fn agree<S: Read + Write>(
        &mut self,
        stream: &mut BufReader<&mut S>,
        host: bool,
        resolution: Resolution,
        level: Level<'_>,
    ) -> Result<()> {
        let mut local = Candidates::new();
        let cancel = level.cancel;
        let mut heartbeat = || wire::scan_status(stream, host, false, cancel);
        let mut pulse = Heartbeat::new(&mut heartbeat);
        let mut name_bytes = 0;
        let mut count = 0;
        for parent in level.parents {
            check(cancel)?;
            pulse.tick()?;
            let folder = level.root.directory(parent)?;
            let listing = folder.listing()?;
            if listing.has_rules()? {
                let (bytes, hash) = self.read(&folder, Source::Local(parent.clone()))?;
                let previous = level.history.get(&names::join(parent, ".gitignore"))?;
                local.insert(parent.clone(), (Version { hash, previous }, bytes));
            }
            if let Listing::Documents(entries) = listing {
                count += entries.len();
                name_bytes += entries.iter().map(|(name, _)| name.len()).sum::<usize>();
                ensure!(
                    count <= MAX_ENTRIES && name_bytes <= MAX_NAMES,
                    "ファイル一覧の上限を超えた"
                );
                self.document_lists.insert(parent.clone(), entries);
            }
        }
        wire::scan_status(stream, host, true, cancel)?;
        let remote = wire::exchange(
            stream,
            host,
            |w| write(w, &local, cancel),
            |r| {
                read(
                    r,
                    level.peer,
                    level.depth,
                    &mut self.remote_files,
                    level.history.uses_relay(),
                    cancel,
                )
            },
        )?;
        for (parent, theirs) in remote {
            check(cancel)?;
            if let Some((ours, _)) = local.get(&parent) {
                // For identical rules both sides can omit ignored names.
                if ours.hash == theirs.hash {
                    continue;
                }
                let baseline = ours.previous.common(theirs.previous);
                let (a, b) = if host {
                    (ours.hash, theirs.hash)
                } else {
                    (theirs.hash, ours.hash)
                };
                if resolution.host_sends(a, b, baseline) == host {
                    continue;
                }
                local.remove(&parent);
            }
            self.by_directory.insert(
                self.scope(&parent),
                Layer {
                    rank: level.depth as u16 + 2,
                    matcher: None,
                },
            );
        }
        for (parent, (_, bytes)) in local {
            check(cancel)?;
            self.compile(Some(&parent), &bytes)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rule_versions_are_limited_to_previously_approved_directories() -> Result<()> {
        let peer = Paths::from([("open".into(), true), ("memo".into(), false)]);
        let cancel = AtomicBool::new(false);
        let parse = |paths: &[&str], depth, kind, mut prior| {
            let mut data = (paths.len() as u32).to_le_bytes().to_vec();
            for parent in paths {
                wire::write_name(&mut data, parent)?;
                data.extend_from_slice(&[7; 32]);
                data.push(kind);
            }
            read(
                &mut data.as_slice(),
                &peer,
                depth,
                &mut prior,
                false,
                &cancel,
            )
        };
        assert!(parse(&[""], 0, 0, 0)?.contains_key(""));
        assert!(parse(&["open"], 1, 0, 0)?.contains_key("open"));
        for name in ["../unsafe", "", "closed", "memo", "open/child"] {
            assert!(parse(&[name], 1, 0, 0).is_err());
        }
        assert!(parse(&["open"], 0, 0, 0).is_err());
        assert!(parse(&["open"], 2, 0, 0).is_err());
        assert!(parse(&["open"], 1, 0, MAX_FILES).is_err());
        assert!(parse(&["open"], 1, 2, 0).is_err());
        assert!(parse(&["open", "open"], 1, 0, 0).is_err());
        Ok(())
    }
}
