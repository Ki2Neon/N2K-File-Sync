//! Choose a complete folder snapshot before opening any bodies for hashing.
//! Both peers rank the same sender attributes, never the receiver's clock or
//! the size of the incremental transfer. A missing name is distinct from an
//! age/size exclusion and from a veto by an ignore rule.
mod sparse;
pub use sparse::WindowBaseline;
pub(crate) use sparse::WindowRequest;

use std::{
    collections::{BTreeMap, HashSet},
    io::{BufReader, Read, Write},
    sync::atomic::AtomicBool,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};

use crate::{
    Heartbeat, Monitor, Phase, check,
    disk::Root,
    gitignore::Paths,
    history::History,
    manifest::{Budget, Entry, Manifest},
    names,
    plan::Plan,
    wire,
};

/// Per-registration settings. None on Options preserves the existing
/// protocol. Deletion is a local application decision after session commit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OneWay {
    pub days: Option<u32>,
    pub max_bytes: Option<u64>,
    pub mirror_deletes: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceFile {
    pub path: String,
    pub size: u64,
    pub modified: SystemTime,
    pub selected: bool,
}

pub(crate) struct Window {
    pub time: SystemTime,
    pub files: Vec<SourceFile>,
    pub absent: Vec<String>,
    pub receiver_existing: Vec<String>,
    pub out_of_range_dirs: Vec<String>,
    pub reserved: HashSet<String>,
    pub omitted_budget: Budget,
    missing: BTreeMap<String, HashSet<String>>,
    recheck_ranking: bool,
    // Aligned with the selected prefix of files. Only hashes agreed by
    // both endpoints may be carried through without a new body read.
    omitted: Vec<Option<crate::Digest>>,
}

// Keep nanoseconds in signed form until *after* ranking. Conversion to a
// Windows SystemTime truncates sub-100 ns precision of Android timestamps.
const SECOND: i128 = 1_000_000_000;

fn nanos(time: SystemTime) -> i128 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    }
}

fn system_time(value: i128) -> Result<SystemTime> {
    let abs = value.unsigned_abs();
    let d = Duration::new(
        (abs / SECOND as u128)
            .try_into()
            .context("更新日時が不正")?,
        (abs % SECOND as u128) as u32,
    );
    if value < 0 {
        UNIX_EPOCH.checked_sub(d)
    } else {
        UNIX_EPOCH.checked_add(d)
    }
    .context("更新日時が範囲外")
}

struct Stamp {
    path: String,
    size: u64,
    modified: i128,
}

impl OneWay {
    pub(crate) fn validate(self) -> Result<()> {
        ensure!(
            self != Self::default() && self.days != Some(0) && self.max_bytes != Some(0),
            "片方向の同期設定が不正"
        );
        Ok(())
    }

    fn rank(self, mut rows: Vec<Stamp>, time: i128) -> Result<Vec<SourceFile>> {
        rows.sort_unstable_by(|a, b| {
            b.modified
                .cmp(&a.modified)
                .then_with(|| a.path.cmp(&b.path))
        });
        let cutoff = self.days.map(|d| time - i128::from(d) * 86_400 * SECOND);
        let mut remaining = self.max_bytes;
        let mut selected = true;
        rows.into_iter()
            .map(|row| {
                selected &= cutoff.is_none_or(|c| row.modified >= c);
                if selected && let Some(left) = &mut remaining {
                    if row.size > *left {
                        // A strict newest prefix. Do not fill holes with older files.
                        selected = false;
                    } else {
                        *left -= row.size;
                    }
                }
                Ok(SourceFile {
                    path: row.path,
                    size: row.size,
                    modified: system_time(row.modified)?,
                    selected,
                })
            })
            .collect()
    }

    pub(crate) fn select<S: Read + Write>(
        self,
        stream: &mut BufReader<&mut S>,
        host: bool,
        sender: Option<&Root>,
        from: &mut Paths,
        to: &mut Paths,
        monitor: &mut Monitor<'_>,
    ) -> Result<Window> {
        let cancel = monitor.cancel;
        let mut budget = Budget::default();
        let mut names_seen = HashSet::new();
        let mut absent = Vec::new();
        let mut missing = BTreeMap::<String, HashSet<String>>::new();
        for (path, dir) in from
            .iter()
            .chain(to.iter().filter(|(p, _)| !from.contains_key(*p)))
        {
            check(cancel)?;
            budget.name(path)?;
            ensure!(
                names_seen.insert(names::key(path)),
                "大文字・小文字や文字正規化で名前が重複する {path}"
            );
            ensure!(
                to.get(path).is_none_or(|other| other == dir),
                "同名のファイルとフォルダーが衝突している {path}"
            );
            if !dir && !from.contains_key(path) {
                absent.push(path.clone());
                if sender.is_some() {
                    // The missing portion can be an entire subtree. Record
                    // only its first component below a known sender directory.
                    let (mut parent, mut child) = names::split(path);
                    while !parent.is_empty() && !from.contains_key(parent) {
                        (parent, child) = names::split(parent);
                    }
                    missing
                        .entry(parent.to_owned())
                        .or_default()
                        .insert(names::key(child));
                }
            }
        }

        let keys = || from.iter().filter_map(|(key, dir)| (!dir).then_some(key));
        let mut rows = Vec::new();
        if let Some(root) = sender {
            let mut tick = || wire::scan_status(stream, host, false, cancel);
            let mut pulse = Heartbeat::new(&mut tick);
            let mut current = "";
            let mut folder = root.base.clone();
            for path in keys() {
                monitor.at(Phase::Scanning, path)?;
                pulse.tick()?;
                let (parent, name) = names::split(path);
                if parent != current {
                    folder = root.directory(parent)?;
                    current = parent;
                }
                // Both native handles and SAF descriptors provide the exact
                // size and timestamp. Provider listing attributes are hints.
                let md = folder.read_file(name)?.metadata()?;
                let modified = md
                    .modified()
                    .with_context(|| format!("更新日時を確認できない {path}"))?;
                rows.push(Stamp {
                    path: path.clone(),
                    size: md.len(),
                    modified: nanos(modified.into_std()),
                });
            }
        }
        wire::scan_status(stream, host, true, cancel)?;
        // Names, types and order were already approved by both sides. No new
        // path or allocation count can be supplied in this round.
        let now = if sender.is_some() {
            let now = nanos(SystemTime::now());
            wire::turn(stream.get_mut(), |w| {
                w.write_all(&now.to_le_bytes())?;
                for row in &rows {
                    check(cancel)?;
                    w.write_all(&row.size.to_le_bytes())?;
                    w.write_all(&row.modified.to_le_bytes())?;
                }
                Ok(())
            })?;
            now
        } else {
            let now = i128::from_le_bytes(wire::read(stream)?);
            for path in keys() {
                check(cancel)?;
                rows.push(Stamp {
                    path: path.clone(),
                    size: u64::from_le_bytes(wire::read(stream)?),
                    modified: i128::from_le_bytes(wire::read(stream)?),
                });
            }
            now
        };
        let time = system_time(now)?;
        let files = self.rank(rows, now)?;
        let mut selected = HashSet::new();
        for row in files.iter().take_while(|f| f.selected) {
            check(cancel)?;
            let mut path = row.path.as_str();
            while !path.is_empty() && selected.insert(path) {
                path = names::split(path).0;
            }
        }
        let mirror_only = self.days.is_none() && self.max_bytes.is_none();
        let receiver_existing = to
            .iter()
            .filter_map(|(path, dir)| (!dir).then_some(path))
            .cloned()
            .collect();
        from.retain(|path, dir| selected.contains(path.as_str()) || (mirror_only && *dir));
        // Capture only Git-approved receiver directories. An omitted name
        // in the final manifest alone cannot distinguish an ignore rule.
        let mut out_of_range_dirs = Vec::new();
        to.retain(|path, dir| {
            let keep = from.contains_key(path);
            if !mirror_only && *dir && !keep {
                out_of_range_dirs.push(path.clone());
            }
            keep
        });
        // Names outside this comparison still occupy their locations. In
        // particular they must never be picked as generated backup names.
        for path in from.keys() {
            names_seen.remove(&names::key(path));
        }
        // A receiver may also use spare capacity to retain a missing source
        // when deletion mirroring is off. A changed file can alter that choice
        // even when the whole current source inventory initially fit.
        let recheck_ranking = files.last().is_some_and(|f| !f.selected)
            || (!self.mirror_deletes && self.max_bytes.is_some() && !missing.is_empty());
        Ok(Window {
            time,
            files,
            absent,
            receiver_existing,
            out_of_range_dirs,
            reserved: names_seen,
            omitted_budget: Budget::default(),
            missing,
            recheck_ranking,
            omitted: Vec::new(),
        })
    }
}

impl Window {
    /// A transfer can take long enough for the out-of-window files to
    /// change or for a previously absent sender path to be created. Never
    /// deliver cleanup evidence for such a stale snapshot.
    pub(crate) fn recheck(
        &self,
        root: &Root,
        cancel: &AtomicBool,
        mut heartbeat: impl FnMut() -> Result<()>,
    ) -> Result<()> {
        let mut beat = Heartbeat::new(&mut heartbeat);
        for (parent, missing) in &self.missing {
            check(cancel)?;
            beat.tick()?;
            root.directory(parent)?.listing()?.visit(|name, _| {
                check(cancel)?;
                beat.tick()?;
                ensure!(
                    !missing.contains(&names::key(&name)),
                    "同期元の項目を再確認する必要がある {name}"
                );
                Ok(())
            })?;
        }
        // A changed or removed *selected* file can free capacity and make
        // an older file eligible again. Check the whole ranking in that case.
        if self.recheck_ranking {
            let mut current = "";
            let mut folder = root.base.clone();
            for row in &self.files {
                check(cancel)?;
                beat.tick()?;
                let (parent, name) = names::split(&row.path);
                if parent != current {
                    folder = root.directory(parent)?;
                    current = parent;
                }
                let md = folder.read_file(name)?.metadata()?;
                ensure!(
                    md.len() == row.size && md.modified()?.into_std() == row.modified,
                    "対象の選定後にファイルが変更された {}",
                    row.path
                );
            }
        }
        Ok(())
    }

    pub(crate) fn verify(
        &self,
        source: &Manifest,
        local: bool,
        history: &History,
        plan: &mut Plan<'_>,
        cancel: &AtomicBool,
    ) -> Result<()> {
        for (i, row) in self.files.iter().enumerate() {
            check(cancel)?;
            if let Some(&Some(hash)) = self.omitted.get(i) {
                plan.common.insert(row.path.clone(), hash);
            } else if row.selected {
                ensure!(
                    matches!(source.get(&row.path), Some(Entry::File(file))
                    if file.size == row.size && (!local || file.modified == Some(row.modified))),
                    "対象の選定中にファイルが変更された {}",
                    row.path
                );
            } else if let Some(hash) = history.get(&row.path)?.direct {
                // Keep the last actual common content when the destination
                // retains its old copy. Never record unsynchronized contents.
                plan.common.insert(row.path.clone(), hash);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cutoff_is_inclusive_and_capacity_is_a_strict_prefix() -> Result<()> {
        let time = 10 * 86_400 * SECOND;
        let stamp = |name: &str, size, age| Stamp {
            path: name.into(),
            size,
            modified: time - age,
        };
        let rows = || {
            vec![
                stamp("b", 3, 0),
                stamp("a", 1, 0),
                stamp("c", 1, 1),
                stamp("d", 0, 86_400 * SECOND),
                stamp("e", 0, 86_400 * SECOND + 1),
            ]
        };
        for (max_bytes, selected) in [
            (None, 4),
            (Some(1), 1),
            (Some(2), 1),
            (Some(4), 2),
            (Some(5), 4),
        ] {
            let policy = OneWay {
                days: Some(1),
                max_bytes,
                mirror_deletes: false,
            };
            let ranked = policy.rank(rows(), time)?;
            assert_eq!(ranked[0].path, "a");
            assert_eq!(ranked[1].path, "b");
            for (index, row) in ranked.iter().enumerate() {
                assert_eq!(row.selected, index < selected);
            }
        }
        assert_eq!(nanos(system_time(-SECOND)?), -SECOND);
        assert!(system_time(i128::MIN).is_err());
        assert!(system_time(i128::MAX).is_err());
        Ok(())
    }
}
