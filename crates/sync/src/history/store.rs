//! One SQLite file per link, retaining its original hashed filename. A session
//! uses one snapshot. Any exit before commit rolls back its pending writes.

use std::{collections::HashSet, path::Path, sync::atomic::AtomicBool};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use tempfile::{NamedTempFile, TempPath};

use super::{Digest, Header, MAX_ENTRIES, Observed, Plan, check, legacy};

const SCHEMA: &str = "
CREATE TABLE baseline (
    id INTEGER PRIMARY KEY CHECK(id=1),
    generation BLOB NOT NULL, relay BLOB NOT NULL, observed BLOB NOT NULL,
    entries INTEGER NOT NULL, checksum BLOB NOT NULL
) STRICT;
CREATE TABLE files (
    path BLOB PRIMARY KEY, hash BLOB NOT NULL, checksum BLOB NOT NULL
) STRICT, WITHOUT ROWID;";

const LOOKUP: &str = "SELECT hash,checksum FROM files WHERE path=?";

pub(super) struct Store {
    // Close the connection before deleting an unpublished database.
    db: Connection,
    temporary: Option<TempPath>,
    link: Digest,
    pub(super) header: Header,
}

// Bind each value to both its link and its key. Even a valid SQLite database
// with a damaged value must not silently authorize replacement of a file.
fn value_sum(link: &Digest, path: &Digest, hash: &Digest) -> Digest {
    let mut sum = blake3::Hasher::new();
    sum.update(link).update(path).update(hash);
    *sum.finalize().as_bytes()
}

impl Header {
    fn checksum(&self, link: &Digest) -> Digest {
        let mut sum = blake3::Hasher::new();
        sum.update(b"n2k baseline v1")
            .update(link)
            .update(&self.generation.to_le_bytes())
            .update(&self.observed.key)
            .update(&self.observed.generation.to_le_bytes())
            .update(&(self.entries as u64).to_le_bytes());
        *sum.finalize().as_bytes()
    }
}

fn link_id(path: &Path) -> Result<Digest> {
    let name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .context("履歴名が不正")?;
    Ok(*blake3::Hash::from_hex(name)?.as_bytes())
}

fn connect(path: &Path) -> Result<Connection> {
    // Never implicitly recreate a missing or damaged database.
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.execute_batch(
        "PRAGMA trusted_schema=OFF;
         PRAGMA journal_mode=DELETE;
         PRAGMA synchronous=FULL;
         BEGIN;",
    )?;
    Ok(db)
}

impl Store {
    pub(super) fn create(path: &Path) -> Result<Self> {
        let dir = path.parent().context("履歴フォルダーがない")?;
        let temp = NamedTempFile::new_in(dir)?.into_temp_path();
        let db = connect(&temp)?;
        db.execute_batch(SCHEMA)?;
        Ok(Self {
            db,
            temporary: Some(temp),
            link: link_id(path)?,
            header: Header::default(),
        })
    }

    pub(super) fn load(path: &Path) -> Result<Option<Self>> {
        if !legacy::prepare(path)? {
            return Ok(None);
        }
        Self::open(path).map(Some)
    }

    pub(super) fn open(path: &Path) -> Result<Self> {
        let db = connect(path)?;
        let link = link_id(path)?;
        let (header, sum) = db.query_row(
            "SELECT generation,relay,observed,entries,checksum FROM baseline WHERE id=1",
            [],
            |row| {
                Ok((
                    Header {
                        generation: u64::from_le_bytes(row.get(0)?),
                        observed: Observed {
                            key: row.get(1)?,
                            generation: u64::from_le_bytes(row.get(2)?),
                        },
                        entries: row.get(3)?,
                    },
                    row.get::<_, Digest>(4)?,
                ))
            },
        )?;
        ensure!(
            header.entries <= MAX_ENTRIES && header.checksum(&link) == sum,
            "同期履歴のヘッダーが不正"
        );
        Ok(Self {
            db,
            temporary: None,
            link,
            header,
        })
    }

    pub(super) fn get(&self, key: &Digest) -> Result<Option<Digest>> {
        let row = self
            .db
            .prepare_cached(LOOKUP)?
            .query_row([key], |r| {
                Ok((r.get::<_, Digest>(0)?, r.get::<_, Digest>(1)?))
            })
            .optional()?;
        if let Some((value, checksum)) = row {
            ensure!(
                value_sum(&self.link, key, &value) == checksum,
                "同期履歴の整合性エラー"
            );
            Ok(Some(value))
        } else {
            Ok(None)
        }
    }

    // Full scans and exports must validate even rows whose files disappeared.
    // A sparse scan instead checks every row it consults or removes.
    pub(super) fn visit(&self, mut emit: impl FnMut(Digest, Digest) -> Result<()>) -> Result<()> {
        let mut stmt = self.db.prepare("SELECT path,hash,checksum FROM files")?;
        let mut rows = stmt.query([])?;
        let mut count = 0;
        while let Some(row) = rows.next()? {
            let path = row.get::<_, Digest>(0)?;
            let hash = row.get::<_, Digest>(1)?;
            let sum = row.get::<_, Digest>(2)?;
            count += 1;
            ensure!(
                count <= self.header.entries && value_sum(&self.link, &path, &hash) == sum,
                "同期履歴の整合性エラー"
            );
            emit(path, hash)?;
        }
        ensure!(count == self.header.entries, "同期履歴の件数が不正");
        Ok(())
    }

    pub(super) fn import_row(&self, path: Digest, hash: Digest) -> Result<()> {
        self.db
            .prepare_cached("INSERT INTO files VALUES(?,?,?)")?
            .execute(params![path, hash, value_sum(&self.link, &path, &hash)])?;
        Ok(())
    }

    pub(super) fn save_header(&self, header: Header) -> Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO baseline VALUES(1,?,?,?,?,?)",
            params![
                header.generation.to_le_bytes(),
                header.observed.key,
                header.observed.generation.to_le_bytes(),
                header.entries,
                header.checksum(&self.link)
            ],
        )?;
        Ok(())
    }

    pub(super) fn apply(
        &self,
        plan: &Plan<'_>,
        mut checked: Option<HashSet<Digest>>,
        header: Header,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        // During a full pass, keep the new set in an SQLite temporary table.
        // The on-disk table only writes rows with actual content changes.
        let mut keep = if checked.is_none() && self.header.entries != 0 {
            self.db
                .execute_batch("CREATE TEMP TABLE keep(path BLOB PRIMARY KEY) WITHOUT ROWID")?;
            Some(self.db.prepare("INSERT INTO keep VALUES(?)")?)
        } else {
            None
        };
        let mut upsert = self.db.prepare(
            "INSERT INTO files VALUES(?,?,?)
             ON CONFLICT(path) DO UPDATE SET hash=excluded.hash,checksum=excluded.checksum
             WHERE files.hash<>excluded.hash",
        )?;
        let mut changed = self.temporary.is_some() || self.header != header;
        for (path, hash) in &plan.common {
            check(cancel)?;
            let key = *blake3::hash(path.as_bytes()).as_bytes();
            if let Some(checked) = &mut checked {
                checked.remove(&key);
            }
            if let Some(keep) = &mut keep {
                keep.execute([key])?;
            }
            changed |= upsert.execute(params![key, hash, value_sum(&self.link, &key, hash)])? != 0;
        }
        if let Some(checked) = checked {
            let mut remove = self.db.prepare("DELETE FROM files WHERE path=?")?;
            for key in checked {
                check(cancel)?;
                changed |= remove.execute([key])? != 0;
            }
        } else if keep.is_some() {
            changed |= self.db.execute(
                "DELETE FROM files WHERE path NOT IN (SELECT path FROM keep)",
                [],
            )? != 0;
        }
        if self.temporary.is_some() || self.header != header {
            self.save_header(header)?;
        }
        Ok(changed)
    }

    pub(super) fn commit(self, path: &Path) -> Result<()> {
        self.db.execute_batch("COMMIT")?;
        self.db.close().map_err(|(_, error)| error)?;
        if let Some(temp) = self.temporary {
            // SQLite has synced its rollback journal and closed every handle.
            // A migration only replaces the old baseline at this last step.
            temp.persist(path).map_err(|error| error.error)?;
        }
        Ok(())
    }
}

#[test]
fn sparse_lookup_uses_the_index_and_only_writes_the_change_and_generation() -> Result<()> {
    use rusqlite::StatementStatus;

    let dir = tempfile::tempdir()?;
    let path = dir.path().join(format!("{}.bin", "01".repeat(32)));
    let cancel = AtomicBool::new(false);
    let store = Store::create(&path)?;
    let mut plan = Plan::default();
    for n in 0..8 {
        plan.common.insert(n.to_string(), [n; 32]);
    }
    let initial = Header {
        entries: plan.common.len(),
        generation: 1,
        ..Header::default()
    };
    store.apply(&plan, None, initial, &cancel)?;
    store.commit(&path)?;

    let store = Store::load(&path)?.unwrap();
    let key = *blake3::hash(b"5").as_bytes();
    assert_eq!(store.get(&key)?, Some([5; 32]));
    let lookup = store.db.prepare_cached(LOOKUP)?;
    assert_eq!(lookup.get_status(StatementStatus::Run), 1);
    assert_eq!(lookup.get_status(StatementStatus::FullscanStep), 0);
    drop(lookup);
    plan.common.clear();
    plan.common.insert("5".into(), [9; 32]);
    for (generation, writes) in [(2, 2), (3, 1)] {
        let before = store.db.total_changes();
        let header = Header {
            generation,
            ..initial
        };
        store.apply(&plan, Some(HashSet::from([key])), header, &cancel)?;
        assert_eq!(store.db.total_changes() - before, writes);
    }
    Ok(())
}
