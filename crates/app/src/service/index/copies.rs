//! Receipts are local to one grant, source root and destination. A common
//! history hash or a matching filename alone never establishes ownership.
use super::*;
use std::collections::BTreeMap;

mod window;
pub(super) use window::{SCHEMA, baseline, finish_window, window_due};

pub(in crate::service) struct Reconcile<'a> {
    pub target: &'a Target,
    pub device: &'a Binding,
    pub options: &'a n2k_sync::Options,
    pub report: &'a DeltaReport,
    pub peer_root: [u8; 32],
    pub started: Instant,
    pub source_times: HashMap<String, i64>,
    pub control: &'a Control,
    pub counts: &'a mut (u64, u64),
}

fn config(b: &Binding) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&(b.rules, b.keep_expired))?)
}

// Idle delta sync is still possible until membership might change solely
// through the passage of time. Never infer expiration from a local timer.
pub(super) fn due(db: &Connection, id: &str, b: &Binding) -> Result<bool> {
    let old = db
        .query_row(
            "SELECT config,due FROM windows WHERE id=? AND grant_id=?",
            params![id, b.grant],
            |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Option<i64>>(1)?)),
        )
        .optional()?;
    Ok(match old {
        None => b.rules.active(),
        Some((old, next)) => {
            !b.rules.active() || old != config(b)? || next.is_some_and(|deadline| now() >= deadline)
        }
    })
}

struct Receipt {
    size: u64,
    source_ns: Option<i64>,
    version: [u8; 32],
    digest: [u8; 32],
}

fn load(
    db: &Connection,
    t: &Target,
    b: &Binding,
    root: &[u8; 32],
    report: &DeltaReport,
) -> Result<BTreeMap<String, Receipt>> {
    let read = |row: &rusqlite::Row<'_>| {
        Ok((
            row.get(0)?,
            Receipt {
                size: row.get(1)?,
                source_ns: row.get(2)?,
                version: row.get(3)?,
                digest: row.get(4)?,
            },
        ))
    };
    // A one-file incremental edit must not load an entire photo library.
    // Active limits always use a full snapshot before authorizing cleanup.
    let query = "SELECT path,size,source_ns,version,digest FROM copies WHERE id=? AND grant_id=? AND peer_root=?";
    if !report.full && !report.complete_window() {
        let mut stmt = db.prepare_cached(&format!("{query} AND path=?"))?;
        let mut result = BTreeMap::new();
        for f in &report.files {
            if let Some((path, receipt)) = stmt
                .query_row(params![t.id, b.grant, root, f.path], read)
                .optional()?
            {
                result.insert(path, receipt);
            }
        }
        return Ok(result);
    }
    let mut stmt = db.prepare_cached(query)?;
    let rows = stmt.query_map(params![t.id, b.grant, root], read)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

// The inventory includes pre-existing and ignored directories. Only a
// successful local creation with an identity can establish a receipt.
fn directory_receipts<'a>(
    db: &Connection,
    t: &Target,
    b: &Binding,
    root: &[u8; 32],
    report: &'a DeltaReport,
) -> Result<Vec<(&'a str, [u8; 32])>> {
    if t.devices.len() > 1 {
        let mut revoke = db
            .prepare_cached("DELETE FROM directory_copies WHERE id=? AND path=? AND grant_id<>?")?;
        // Even a comparison with no new bytes may reuse another grant's
        // directory, including the ancestors of a single changed file.
        for path in &report.checked {
            revoke.execute(params![t.id, path, b.grant])?;
        }
    }
    if report.full || report.complete_window() || b.peer_root.as_ref() != Some(root) {
        db.execute(
            "DELETE FROM directory_copies WHERE id=? AND grant_id=? AND peer_root<>?",
            params![t.id, b.grant, root],
        )?;
    }
    if b.sends() {
        return Ok(Vec::new());
    }
    // A recreated name with no usable identity must not inherit an old one.
    let mut forget = db.prepare_cached("DELETE FROM directory_copies WHERE id=? AND path=?")?;
    for path in &report.received {
        forget.execute(params![t.id, path])?;
    }
    let mut save = db.prepare_cached(
        "INSERT INTO directory_copies(id,grant_id,peer_root,path,version) VALUES(?,?,?,?,?)",
    )?;
    for (path, version) in &report.created_dirs {
        save.execute(params![t.id, b.grant, root, path, version])?;
    }

    let mut expired = Vec::new();
    if report.complete_window() && b.rules.limited() && !b.keep_expired {
        let mut lookup = db.prepare_cached(
            "SELECT version FROM directory_copies WHERE id=? AND path=? AND grant_id=? AND peer_root=?",
        )?;
        for path in &report.out_of_range_dirs {
            if let Some(version) = lookup
                .query_row(params![t.id, path, b.grant, root], |r| r.get(0))
                .optional()?
            {
                expired.push((path.as_str(), version));
            }
        }
    }
    Ok(expired)
}

#[cfg(windows)]
pub(in crate::service) fn dispose(file: &std::fs::File) -> Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_DISPOSITION_INFO, FileDispositionInfo, SetFileInformationByHandle,
    };
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: the checked handle stays open and the disposition record is
    // exactly the native size. No path is looked up after verification.
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            std::ptr::from_ref(&info).cast(),
            std::mem::size_of_val(&info) as u32,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

struct Decision<'a> {
    remove: Vec<&'a str>,
    next: Option<i64>,
}

fn cleanup_plan<'a>(
    b: &Binding,
    report: &'a DeltaReport,
    owned: &'a BTreeMap<String, Receipt>,
    started: Instant,
) -> Result<Decision<'a>> {
    let mut remove = Vec::new();
    let mut next = None;
    let Some(files) = &report.source_files else {
        return Ok(Decision { remove, next });
    };
    ensure!(report.complete_window(), "同期範囲の選定が終わっていない");
    let clock = report
        .source_time
        .and_then(inventory::nanos)
        .context("送信元の時刻が不正")?;
    // The source snapshot predates transfer. Bias the next recheck earlier,
    // so a slow transfer cannot postpone expiration by its own duration.
    let local = now().saturating_sub(started.elapsed().as_secs() as i64);
    let mut expired = |mtime: Option<i64>| {
        let Some((ns, days)) = mtime.zip(b.rules.days) else {
            return false;
        };
        let remaining =
            i128::from(ns) + i128::from(days) * i128::from(DAY) * 1_000_000_000 - i128::from(clock);
        if remaining < 0 {
            return true;
        }
        let at = local + (remaining / 1_000_000_000) as i64 + 1;
        next = Some(next.map_or(at, |old: i64| old.min(at)));
        false
    };
    let mut capacity = b.rules.max_bytes.unwrap_or(u64::MAX);
    for f in files {
        if f.selected {
            capacity = capacity.saturating_sub(f.size);
            expired(inventory::nanos(f.modified));
        } else if !b.keep_expired
            && owned.contains_key(&f.path)
            && report
                .receiver_existing
                .as_ref()
                .is_some_and(|names| names.binary_search(&f.path).is_ok())
        {
            remove.push(f.path.as_str());
        }
    }
    // Deletion mirroring and retention are independent. A missing source
    // can continue to occupy spare space until its own cutoff is reached.
    let mut missing = report
        .source_absent
        .iter()
        .filter_map(|path| owned.get(path).map(|copy| (path.as_str(), copy)))
        .collect::<Vec<_>>();
    missing.sort_unstable_by(|a, b| b.1.source_ns.cmp(&a.1.source_ns).then_with(|| a.0.cmp(b.0)));
    let mut fits = true;
    for (path, copy) in missing {
        if b.rules.mirror_deletes {
            remove.push(path);
        } else if !b.keep_expired {
            if expired(copy.source_ns) {
                remove.push(path);
            } else if b.rules.max_bytes.is_some() {
                fits &= copy.size <= capacity;
                if fits {
                    capacity -= copy.size;
                } else {
                    remove.push(path);
                }
            }
        }
    }
    Ok(Decision { remove, next })
}

impl Index {
    pub(in crate::service) fn reconcile_copies(&self, pass: Reconcile<'_>) -> Result<()> {
        let Reconcile {
            target: t,
            device: b,
            options,
            report,
            peer_root,
            started,
            source_times,
            control,
            counts,
        } = pass;
        if report.source_files.is_some()
            || report.source_time.is_some()
            || report.receiver_existing.is_some()
            || !report.source_absent.is_empty()
            || !report.out_of_range_dirs.is_empty()
        {
            ensure!(
                b.rules.active() && b.direction != Direction::Both && report.complete_window(),
                "同期範囲を確認できない"
            );
        }
        if (b.direction == Direction::Both && t.devices.len() == 1)
            || (report.source_files.is_none() && !report.full && report.checked.is_empty())
        {
            return Ok(());
        }
        let receiver = !b.sends();
        // Another registration using the same path ends exclusive ownership,
        // even if no bytes were exchanged. Do not infer it again on unpair.
        let (owned, mut directories) = {
            let mut db = self.db.lock().unwrap();
            let tx = db.transaction()?;
            if t.devices.len() > 1 {
                let mut revoke =
                    tx.prepare_cached("DELETE FROM copies WHERE id=? AND path=? AND grant_id<>?")?;
                for f in &report.files {
                    revoke.execute(params![t.id, f.path, b.grant])?;
                }
                if !report.full
                    && let Some(files) = &report.source_files
                {
                    // A shared file may be selected without opening its body.
                    // Avoid one DELETE per skipped file in a large library.
                    let mut stmt =
                        tx.prepare_cached("SELECT path FROM copies WHERE id=? AND grant_id<>?")?;
                    let other = stmt
                        .query_map(params![t.id, b.grant], |row| row.get(0))?
                        .collect::<rusqlite::Result<HashSet<String>>>()?;
                    for f in files
                        .iter()
                        .filter(|f| f.selected && other.contains(&f.path))
                    {
                        revoke.execute(params![t.id, f.path, b.grant])?;
                    }
                }
            }
            if report.full || report.complete_window() || b.peer_root != Some(peer_root) {
                tx.execute(
                    "DELETE FROM copies WHERE id=? AND grant_id=? AND peer_root<>?",
                    params![t.id, b.grant, peer_root],
                )?;
            }
            let directories = directory_receipts(&tx, t, b, &peer_root, report)?;
            tx.commit()?;
            let owned = if receiver {
                load(&db, t, b, &peer_root, report)?
            } else {
                BTreeMap::new()
            };
            (owned, directories)
        };
        let decision = cleanup_plan(b, report, &owned, started)?;
        let mut updated = Vec::new();
        let mut discarded = Vec::new();
        let mut removed = Vec::new();
        let source = report
            .source_files
            .as_ref()
            .filter(|_| receiver)
            .map(|files| {
                files
                    .iter()
                    .filter(|f| f.selected)
                    .map(|f| (f.path.as_str(), inventory::nanos(f.modified)))
                    .collect::<HashMap<_, _>>()
            })
            .unwrap_or_else(|| {
                source_times
                    .iter()
                    .map(|(path, time)| (path.as_str(), Some(*time)))
                    .collect()
            });
        if receiver && !report.received.is_empty() {
            let created: HashSet<_> = report.created_files.iter().collect();
            let received: HashSet<_> = report.received.iter().collect();
            for f in &report.files {
                control.check()?;
                if !received.contains(&f.path)
                    || (!created.contains(&f.path) && !owned.contains_key(&f.path))
                {
                    continue;
                }
                let Some(&version) = report.published_versions.get(&f.path) else {
                    discarded.push(f.path.as_str());
                    continue;
                };
                let source_ns = source.get(f.path.as_str()).copied().flatten();
                updated.push((
                    &f.path,
                    Receipt {
                        size: f.size,
                        source_ns,
                        version,
                        digest: f.hash,
                    },
                ));
            }
        }
        // Record ownership before removing anything. A failed or cancelled
        // cleanup must not turn freshly received files into unknown originals.
        if receiver {
            let mut db = self.db.lock().unwrap();
            let tx = db.transaction()?;
            for (path, receipt) in updated {
                tx.prepare_cached("INSERT OR REPLACE INTO copies(id,grant_id,peer_root,path,size,source_ns,version,digest) VALUES(?,?,?,?,?,?,?,?)")?
                    .execute(params![t.id,b.grant,peer_root,path,receipt.size,receipt.source_ns,receipt.version,receipt.digest])?;
            }
            for (path, stamp) in source {
                if owned.get(path).is_some_and(|r| r.source_ns != stamp) {
                    tx.prepare_cached(
                        "UPDATE copies SET source_ns=? WHERE id=? AND grant_id=? AND path=?",
                    )?
                    .execute(params![stamp, t.id, b.grant, path])?;
                }
            }
            if let (Some(files), Some(existing)) = (&report.source_files, &report.receiver_existing)
            {
                for f in files {
                    if !f.selected
                        && owned.contains_key(&f.path)
                        && existing.binary_search(&f.path).is_err()
                    {
                        tx.prepare_cached(
                            "DELETE FROM copies WHERE id=? AND grant_id=? AND path=?",
                        )?
                        .execute(params![t.id, b.grant, f.path])?;
                    }
                }
            }
            tx.commit()?;
        }
        let mut retired_dirs = Vec::new();
        if receiver && (!decision.remove.is_empty() || !directories.is_empty()) {
            let storage = n2k_sync::ReceiverFiles::open(options, tree(&t.profile)?)?;
            for path in decision.remove {
                control.check()?;
                let receipt = &owned[path];
                let result = storage.remove_if_unchanged(
                    path,
                    &receipt.version,
                    &receipt.digest,
                    &control.stop,
                    #[cfg(windows)]
                    dispose,
                );
                match result {
                    Ok(true) => {
                        counts.0 += 1;
                        removed.push(path);
                    }
                    Ok(false) => {
                        counts.1 += 1;
                    }
                    Err(err)
                        if err
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) => {}
                    Err(e) => return Err(e.context(format!("受信ファイルを整理できない {path}"))),
                }
                discarded.push(path);
            }
            // Each parent must be checked after its children. A nonempty
            // folder can become eligible again in a later complete scan.
            directories.sort_unstable_by_key(|(path, _)| std::cmp::Reverse(path.len()));
            for (path, version) in directories {
                control.check()?;
                let result = storage
                    .remove_empty_directory(
                        path,
                        &version,
                        &control.stop,
                        #[cfg(windows)]
                        dispose,
                    )
                    .with_context(|| format!("受信フォルダーを整理できない {path}"))?;
                let Some(deleted) = result else { continue };
                retired_dirs.push(path);
                if deleted {
                    counts.0 += 1;
                    removed.push(path);
                } else {
                    counts.1 += 1;
                }
            }
        }
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        for path in discarded {
            tx.prepare_cached("DELETE FROM copies WHERE id=? AND grant_id=? AND path=?")?
                .execute(params![t.id, b.grant, path])?;
        }
        for path in retired_dirs {
            tx.prepare_cached("DELETE FROM directory_copies WHERE id=? AND grant_id=? AND path=?")?
                .execute(params![t.id, b.grant, path])?;
        }
        for path in removed {
            tx.prepare_cached("DELETE FROM entries WHERE id=? AND path=?")?
                .execute(params![t.id, path])?;
            tx.prepare_cached("DELETE FROM folders WHERE id=? AND path=?")?
                .execute(params![t.id, path])?;
            if t.devices.len() > 1 {
                note(&tx, &t.id, path)?;
            }
        }
        if report.complete_window() {
            // Keep the previous selection until finish() commits the new one
            // with its change watermark. Replacing a configuration (including
            // in older builds) invalidates the old selection by cascade.
            let rules = config(b)?;
            if tx.execute(
                "UPDATE windows SET due=? WHERE id=? AND grant_id=? AND config=?",
                params![decision.next, t.id, b.grant, rules],
            )? == 0
            {
                tx.execute(
                    "INSERT OR REPLACE INTO windows(id,grant_id,config,due) VALUES(?,?,?,?)",
                    params![t.id, b.grant, rules, decision.next],
                )?;
            }
        } else if !b.rules.active() {
            tx.execute(
                "DELETE FROM windows WHERE id=? AND grant_id=?",
                params![t.id, b.grant],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}
