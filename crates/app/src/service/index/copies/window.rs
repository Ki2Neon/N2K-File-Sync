//! A grant's last committed selection is independent of both common content
//! history (which retains out-of-window hashes) and ownership of received files.
use super::*;
use n2k_sync::WindowBaseline;

// An empty selection still has a snapshot. Removing a grant, changing the
// local root or replacing a window in a legacy build also drops its snapshot.
pub(in crate::service::index) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS window_snapshots (
 id TEXT NOT NULL, grant_id TEXT NOT NULL, peer_root BLOB NOT NULL, selected INTEGER NOT NULL,
 PRIMARY KEY(id,grant_id),
 FOREIGN KEY(id,grant_id) REFERENCES windows(id,grant_id) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS window_files (
 id TEXT NOT NULL, grant_id TEXT NOT NULL, path TEXT NOT NULL, size INTEGER NOT NULL, source_ns INTEGER NOT NULL,
 PRIMARY KEY(id,grant_id,path),
 FOREIGN KEY(id,grant_id) REFERENCES window_snapshots(id,grant_id) ON DELETE CASCADE
) WITHOUT ROWID;";

fn snapshot(db: &Connection, t: &Target, b: &Binding) -> Result<Option<(Option<i64>, usize)>> {
    let Some(root) = b.peer_root else {
        return Ok(None);
    };
    Ok(db
        .prepare_cached(
            "SELECT w.due,s.selected FROM windows w JOIN window_snapshots s USING(id,grant_id)
             WHERE w.id=? AND w.grant_id=? AND w.config=? AND s.peer_root=?",
        )?
        .query_row(params![t.id, b.grant, config(b)?, root], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?)
}

// Idle polls only read the header. A deadline triggers a fresh ranking,
// whereas an unknown snapshot requires inspecting all selected bodies.
pub(in crate::service::index) fn window_due(
    db: &Connection,
    t: &Target,
    b: &Binding,
) -> Result<Option<bool>> {
    Ok(snapshot(db, t, b)?.map(|(due, _)| due.is_some_and(|deadline| now() >= deadline)))
}

pub(in crate::service::index) fn baseline(
    db: &Connection,
    t: &Target,
    b: &Binding,
) -> Result<Option<WindowBaseline>> {
    let Some((_, count)) = snapshot(db, t, b)? else {
        return Ok(None);
    };
    let mut stmt = db
        .prepare_cached("SELECT path,size,source_ns FROM window_files WHERE id=? AND grant_id=?")?;
    let selected = stmt
        .query_map(params![t.id, b.grant], |row| {
            Ok((row.get(0)?, (row.get(1)?, row.get(2)?)))
        })?
        .collect::<rusqlite::Result<HashMap<_, _>>>()?;
    Ok((selected.len() == count).then_some(WindowBaseline { selected }))
}

// Called inside Index::finish, after successful session commit and cleanup.
// Never advance the selection independently of the per-grant acknowledgement.
pub(in crate::service::index) fn finish_window(
    db: &Connection,
    id: &str,
    grant: &str,
    peer_root: Option<&[u8; 32]>,
    report: &DeltaReport,
) -> Result<()> {
    let invalidate = || -> Result<()> {
        db.execute(
            "DELETE FROM window_snapshots WHERE id=? AND grant_id=?",
            params![id, grant],
        )?;
        Ok(())
    };
    let Some(root) = peer_root else {
        return invalidate();
    };
    let Some(files) = &report.source_files else {
        // An idle poll has no new snapshot. An excluded or unscoped run
        // cannot attest to the selection being unchanged.
        return if report.full || !report.checked.is_empty() || !report.files.is_empty() {
            invalidate()
        } else {
            Ok(())
        };
    };
    ensure!(report.complete_window(), "同期範囲を確認できない");
    let mut pending = HashMap::new();
    for f in files.iter().filter(|f| f.selected) {
        let Some(ns) = inventory::nanos(f.modified) else {
            // A timestamp outside the index's range cannot be reused safely.
            return invalidate();
        };
        pending.insert(f.path.as_str(), (f.size, ns));
    }
    db.execute(
        "INSERT INTO window_snapshots(id,grant_id,peer_root,selected) VALUES(?,?,?,?)
         ON CONFLICT(id,grant_id) DO UPDATE SET peer_root=excluded.peer_root,selected=excluded.selected
         WHERE peer_root<>excluded.peer_root OR selected<>excluded.selected",
        params![id, grant, root, pending.len()],
    )?;
    // Re-ranking a large library after one edit must not rewrite every row.
    // Finish reading the old selection before deleting any of its members.
    let mut stale = Vec::new();
    {
        let mut stmt = db.prepare_cached(
            "SELECT path,size,source_ns FROM window_files WHERE id=? AND grant_id=?",
        )?;
        let mut rows = stmt.query(params![id, grant])?;
        while let Some(row) = rows.next()? {
            let path = row.get_ref(0)?.as_str()?;
            match pending.get(path) {
                None => stale.push(path.to_owned()),
                Some(stamp) if *stamp == (row.get::<_, u64>(1)?, row.get::<_, i64>(2)?) => {
                    pending.remove(path);
                }
                _ => {}
            }
        }
    }
    let mut remove =
        db.prepare_cached("DELETE FROM window_files WHERE id=? AND grant_id=? AND path=?")?;
    for path in stale {
        remove.execute(params![id, grant, path])?;
    }
    let mut put = db.prepare_cached(
        "INSERT OR REPLACE INTO window_files(id,grant_id,path,size,source_ns) VALUES(?,?,?,?,?)",
    )?;
    for (path, (size, ns)) in pending {
        put.execute(params![id, grant, path, size, ns])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
