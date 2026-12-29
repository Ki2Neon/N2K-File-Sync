//! A sparse window always starts with the complete bilateral name review and
//! sender ranking. Only the subsequent body reads can be narrowed.
use super::*;
use crate::{Delta, Digest, delta::Scan, inventory};
use std::collections::HashMap;

#[derive(Clone, Debug, Default)]
pub struct WindowBaseline {
    /// Previously selected paths with the sender's size and modification
    /// time in nanoseconds, as seen on this endpoint. A missing path must
    /// be read even if a retained copy still has a common history entry.
    pub selected: HashMap<String, (u64, i64)>,
}

pub(crate) struct WindowRequest<'a> {
    pub reselect: bool,
    pub load: &'a dyn Fn() -> Result<Option<WindowBaseline>>,
}

impl WindowRequest<'_> {
    pub fn negotiate<S: Read + Write>(
        self,
        stream: &mut BufReader<&mut S>,
        host: bool,
        delta: &Delta,
        initial: bool,
        cancel: &AtomicBool,
    ) -> Result<Scan> {
        check(cancel)?;
        let local = if initial || delta.full {
            2
        } else {
            u8::from(self.reselect || !delta.paths.is_empty())
        };
        let [tag, version, remote] = wire::exchange(
            stream,
            host,
            |w| Ok(w.write_all(&[b'W', 1, local])?),
            wire::read,
        )?;
        ensure!(
            tag == b'W' && version == 1 && remote <= 2,
            "片方向の差分条件が不正"
        );
        match local.max(remote) {
            0 => return Ok(Scan::Idle),
            2 => return Ok(Scan::Full),
            _ => {}
        }
        let previous = (self.load)()?;
        check(cancel)?;
        let [available] = wire::exchange(
            stream,
            host,
            |w| Ok(w.write_all(&[u8::from(previous.is_some())])?),
            wire::read,
        )?;
        ensure!(available <= 1, "前回の選定状態が不正");
        Ok(match previous {
            Some(previous) if available == 1 => Scan::Window(previous),
            _ => Scan::Full,
        })
    }
}

#[derive(Default)]
struct Hints {
    trees: HashSet<String>,
    shallow: HashSet<String>,
}

impl Hints {
    fn new(delta: &Delta, cancel: &AtomicBool) -> Result<Self> {
        let mut hints = Self::default();
        let mut budget = Budget::default();
        for hint in &delta.paths {
            check(cancel)?;
            if let Some(path) = hint.strip_suffix('/') {
                if !path.is_empty() {
                    budget.name(path)?;
                }
                hints.shallow.insert(names::key(path));
            } else {
                budget.name(hint)?;
                hints.trees.insert(names::key(hint));
            }
        }
        Ok(hints)
    }

    fn contains(&self, path: &str) -> bool {
        let key = names::key(path);
        if self.shallow.contains(&key) || self.shallow.contains(names::split(&key).0) {
            return true;
        }
        let mut prefix = key.as_str();
        while !prefix.is_empty() {
            if self.trees.contains(prefix) {
                return true;
            }
            prefix = names::split(prefix).0;
        }
        false
    }
}

impl Window {
    /// Return false to fall back to all selected bodies. No path outside the
    /// approved ranking can be requested: both bitmaps have a derived length.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn narrow<S: Read + Write>(
        &mut self,
        stream: &mut BufReader<&mut S>,
        host: bool,
        from: &mut Paths,
        to: &mut Paths,
        previous: &WindowBaseline,
        delta: &Delta,
        history: &History,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        let count = self.files.partition_point(|f| f.selected);
        let selected = &self.files[..count];
        let mut local = vec![0u8; count.div_ceil(8)];
        let mut hashes = Vec::with_capacity(count);
        let hints = Hints::new(delta, cancel)?;
        let mut budget = Budget::default();
        let mut tick = || wire::scan_status(stream, host, false, cancel);
        let mut pulse = Heartbeat::new(&mut tick);
        for (i, file) in selected.iter().enumerate() {
            check(cancel)?;
            pulse.tick()?;
            budget.blocks(file.size)?;
            let matched = inventory::nanos(file.modified)
                .is_some_and(|ns| previous.selected.get(&file.path) == Some(&(file.size, ns)));
            let hash = if matched && to.contains_key(&file.path) && !hints.contains(&file.path) {
                history.get(&file.path)?.direct
            } else {
                None
            };
            if hash.is_none() {
                local[i / 8] |= 1 << (i % 8);
            }
            hashes.push(hash);
        }
        wire::scan_status(stream, host, true, cancel)?;
        let remote = wire::exchange(
            stream,
            host,
            |w| {
                w.write_all(&(count as u32).to_le_bytes())?;
                Ok(w.write_all(&local)?)
            },
            |r| {
                ensure!(
                    u32::from_le_bytes(wire::read(r)?) as usize == count,
                    "選定件数が一致しない"
                );
                let mut bits = vec![0u8; local.len()];
                r.read_exact(&mut bits)?;
                let tail = count % 8;
                ensure!(
                    tail == 0 || bits[count / 8] >> tail == 0,
                    "選定範囲外の差分指定"
                );
                Ok(bits)
            },
        )?;

        // The ranking is identical on both endpoints, including when the
        // receiving platform rounds sender timestamps. Compare common hashes
        // by exact path and size before removing any entry from the manifest.
        let mut summary = blake3::Hasher::new();
        for (i, (file, hash)) in selected.iter().zip(&mut hashes).enumerate() {
            check(cancel)?;
            if remote[i / 8] & (1 << (i % 8)) != 0 {
                *hash = None;
            }
            if let Some(digest) = hash {
                summary.update(&(file.path.len() as u32).to_le_bytes());
                summary.update(file.path.as_bytes());
                summary.update(&file.size.to_le_bytes());
                summary.update(digest);
            }
        }
        let token = *summary.finalize().as_bytes();
        let other: Digest = wire::exchange(stream, host, |w| Ok(w.write_all(&token)?), wire::read)?;
        if token != other {
            return Ok(false);
        }
        for (file, hash) in selected.iter().zip(&hashes) {
            check(cancel)?;
            if hash.is_some() {
                from.remove(&file.path);
                to.remove(&file.path);
                // Skipped files still count towards plan limits, including
                // when a generated conflict copy would spill over the cap.
                self.omitted_budget.name(&file.path)?;
                self.omitted_budget.blocks(file.size)?;
                // A conflict copy for a different file must not take this name.
                self.reserved.insert(names::key(&file.path));
            }
        }
        self.omitted = hashes;
        Ok(true)
    }
}
