//! Receipts survive restart for inventory, but the cleanup decision also
//! requires a fresh authenticated session with every configured destination.
use super::*;
use crate::service::copy::Batch;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS backup_files(
 id TEXT NOT NULL REFERENCES roots ON DELETE CASCADE, grant_id TEXT NOT NULL,
 peer TEXT NOT NULL, remote TEXT NOT NULL, peer_root BLOB NOT NULL,
 path TEXT NOT NULL, version BLOB, digest BLOB NOT NULL, size INTEGER NOT NULL,
 checked_at INTEGER NOT NULL,
 PRIMARY KEY(id,grant_id,path)
) WITHOUT ROWID;";

impl Index {
    pub(in crate::service) fn backup_receipts(
        &self,
        t: &Target,
        device: &Binding,
        root: [u8; 32],
        batch: &Batch,
        control: &Control,
    ) -> Result<HashSet<String>> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        bind(&tx, t)?;
        tx.execute(
            "DELETE FROM backup_files WHERE id=? AND grant_id=?",
            params![t.id, device.grant],
        )?;
        let stamp = now();
        {
            let mut insert=tx.prepare_cached("INSERT INTO backup_files(id,grant_id,peer,remote,peer_root,path,version,digest,size,checked_at)
                VALUES(?,?,?,?,?,?,?,?,?,?)")?;
            for (_, file, verify) in batch.files() {
                control.check()?;
                let version = file.version;
                #[cfg(target_os = "ios")]
                let version = if t.profile.tree_uri.as_deref() == Some(platform::PHOTOS) {
                    // Exports get a fresh inode on every invocation. Match the
                    // stable asset identifier, resource index and edit time
                    // across peers. The query also requires equal digests and
                    // sizes. Removal still rechecks the actual export inode.
                    version.and_then(|_| file.modified).and_then(|stamp| {
                        let mut hash = blake3::Hasher::new();
                        hash.update(file.path.as_bytes());
                        hash.update(
                            &stamp
                                .duration_since(UNIX_EPOCH)
                                .ok()?
                                .as_nanos()
                                .to_le_bytes(),
                        );
                        Some(*hash.finalize().as_bytes())
                    })
                } else {
                    version
                };
                insert.execute(params![
                    t.id,
                    device.grant,
                    device.peer,
                    device.remote,
                    root,
                    file.path,
                    version,
                    file.digest,
                    file.size,
                    if verify { stamp } else { 0 }
                ])?;
            }
        }
        let mut verified = HashSet::new();
        // Never count a stale peer, even if the number of destinations did
        // not change. Require the exact grant, tree, local inode and digest.
        let mut counts = HashMap::<String, usize>::new();
        if t.free_space {
            let mut query=tx.prepare_cached("SELECT a.path FROM backup_files a JOIN backup_files b
                ON a.id=b.id AND a.path=b.path AND a.version=b.version AND a.digest=b.digest
                AND a.size=b.size AND a.checked_at>0 AND b.checked_at>0 WHERE a.id=? AND a.grant_id=? AND b.grant_id=? AND b.peer=?
                AND b.remote=? AND b.peer_root=?")?;
            for b in &t.devices {
                let other = if b.peer == device.peer {
                    Some(root)
                } else {
                    b.peer_root
                };
                let Some(other) = other else { continue };
                let rows = query.query_map(
                    params![t.id, device.grant, b.grant, b.peer, b.remote, other],
                    |row| row.get::<_, String>(0),
                )?;
                for row in rows {
                    control.check()?;
                    *counts.entry(row?).or_default() += 1;
                }
            }
            for (path, count) in counts {
                if count == t.devices.len() {
                    verified.insert(path);
                }
            }
        }
        tx.commit()?;
        Ok(verified)
    }
}
