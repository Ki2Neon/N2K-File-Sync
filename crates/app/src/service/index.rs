//! Private, recoverable local inventory. This is not the common ancestor:
//! only the two-party sync engine may change the latter.
use super::*;
use n2k_sync::{
    Delta, DeltaReport,
    inventory::{self, Attribute, Inventory},
};
use rusqlite::{Connection, ErrorCode, OptionalExtension, params};
use std::{
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

mod backup;
mod copies;
pub(super) use copies::Reconcile;
#[cfg(windows)]
pub(super) use copies::dispose;

const DAY: i64 = 86_400;
const ATTRS: i64 = 900;
const BATTERY_GRACE: i64 = 2 * DAY;
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS roots (
 id TEXT PRIMARY KEY, location BLOB NOT NULL, rules BLOB, last_walk INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS entries (
 id TEXT NOT NULL REFERENCES roots ON DELETE CASCADE,
 path TEXT NOT NULL, parent TEXT NOT NULL, dir INTEGER NOT NULL, size INTEGER, mtime INTEGER, identity TEXT,
 digest BLOB, blocks BLOB, verified INTEGER, due INTEGER, seen TEXT,
 PRIMARY KEY(id,path)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS audit ON entries(id,due) WHERE due IS NOT NULL;
CREATE INDEX IF NOT EXISTS siblings ON entries(id,parent);
CREATE TABLE IF NOT EXISTS folders (
 id TEXT NOT NULL REFERENCES roots ON DELETE CASCADE, path TEXT NOT NULL, due INTEGER NOT NULL, rules BLOB,
 PRIMARY KEY(id,path)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS patrol ON folders(id,due);
CREATE TABLE IF NOT EXISTS changes (
 seq INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT NOT NULL REFERENCES roots ON DELETE CASCADE,
 path TEXT NOT NULL, UNIQUE(id,path)
);
CREATE INDEX IF NOT EXISTS pending ON changes(id,seq);
CREATE TABLE IF NOT EXISTS links (
 id TEXT NOT NULL REFERENCES roots ON DELETE CASCADE, grant_id TEXT NOT NULL,
 ack INTEGER NOT NULL DEFAULT 0, interrupted INTEGER NOT NULL DEFAULT 1, filtered INTEGER NOT NULL,
 PRIMARY KEY(id,grant_id)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS windows (
 id TEXT NOT NULL REFERENCES roots ON DELETE CASCADE, grant_id TEXT NOT NULL,
 config BLOB NOT NULL, due INTEGER, PRIMARY KEY(id,grant_id)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS copies (
 id TEXT NOT NULL REFERENCES roots ON DELETE CASCADE, grant_id TEXT NOT NULL,
 peer_root BLOB NOT NULL, path TEXT NOT NULL, size INTEGER NOT NULL, source_ns INTEGER,
 version BLOB NOT NULL, digest BLOB NOT NULL,
 PRIMARY KEY(id,path)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS directory_copies (
 id TEXT NOT NULL REFERENCES roots ON DELETE CASCADE, grant_id TEXT NOT NULL,
 peer_root BLOB NOT NULL, path TEXT NOT NULL, version BLOB NOT NULL,
 PRIMARY KEY(id,path)
) WITHOUT ROWID;";

// Replacing a row assigns it a fresh generation even if the same path is
// already in flight. Never clear a later edit when an older transfer finishes.
const NOTE: &str = "INSERT OR REPLACE INTO changes(id,path) VALUES(?1,?2)";
const MAX_PENDING: usize = 150_000;

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(p, _)| p)
}

fn spread(path: &str, period: i64) -> i64 {
    let n = u32::from_le_bytes(
        blake3::hash(path.as_bytes()).as_bytes()[..4]
            .try_into()
            .unwrap(),
    );
    1 + i64::from(n) % period
}

pub(super) fn tree(profile: &Profile) -> Result<Option<Arc<dyn n2k_sync::DocumentTree>>> {
    match profile.tree_uri.as_deref() {
        None => Ok(None),
        #[cfg(target_os = "android")]
        Some(uri) => Ok(Some(platform::open_tree(uri)?)),
        #[cfg(target_os = "ios")]
        Some(uri) => platform::open_tree(uri).map(Some),
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        Some(_) => bail!("Android の保存先は PC では開けない"),
    }
}

fn connect(path: &Path) -> Result<Connection> {
    let db = Connection::open(path)?;
    db.execute_batch(
        "PRAGMA foreign_keys=ON; PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL;",
    )?;
    let integrity: String = db.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
    if integrity != "ok" {
        return Err(Broken.into());
    }
    db.execute_batch(SCHEMA)?;
    db.execute_batch(copies::SCHEMA)?;
    db.execute_batch(backup::SCHEMA)?;
    Ok(db)
}

#[derive(Debug)]
struct Broken;
impl std::fmt::Display for Broken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "走査インデックスの整合性エラー")
    }
}
impl std::error::Error for Broken {}

fn corrupt(e: &anyhow::Error) -> bool {
    e.is::<Broken>()
        || matches!(
            e.downcast_ref::<rusqlite::Error>()
                .and_then(|e| e.sqlite_error_code()),
            Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
        )
}

pub(super) struct Index {
    db: Mutex<Connection>,
    #[cfg(test)]
    deadline_queries: AtomicUsize,
    // Only startup and recovery walks are serialized. Neither I/O nor a
    // peer round trip holds the database mutex.
    warm: Mutex<HashMap<String, Vec<u8>>>,
    startup: Mutex<()>,
    pub(super) monitor_revision: AtomicUsize,
}

struct Stamp {
    directory: bool,
    size: Option<u64>,
    mtime: Option<i64>,
    identity: Option<String>,
}

pub(super) struct Ticket {
    pub delta: Delta,
    pub reselect: bool,
    through: i64,
    id: String,
    grant: String,
}

fn signature(target: &Target) -> Result<Vec<u8>> {
    let bytes = serde_json::to_vec(&(&target.scope, &target.profile.selected))?;
    Ok(blake3::hash(&bytes).as_bytes().to_vec())
}

fn bind(db: &Connection, t: &Target) -> Result<()> {
    let sig = signature(t)?;
    db.execute(
        "DELETE FROM roots WHERE id=? AND location<>?",
        params![t.id, sig],
    )?;
    db.execute(
        "INSERT OR IGNORE INTO roots(id,location) VALUES(?,?)",
        params![t.id, sig],
    )?;
    prune_links(db, t)?;
    Ok(())
}

// A removed or re-paired grant must not keep a low acknowledgement
// watermark forever. Paused bindings deliberately retain their backlog.
fn prune_links(db: &Connection, t: &Target) -> Result<()> {
    let mut query = db.prepare_cached("SELECT grant_id FROM links WHERE id=?")?;
    let stale = query
        .query_map([&t.id], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for grant in stale
        .into_iter()
        .filter(|g| !t.devices.iter().any(|b| b.grant == *g))
    {
        db.execute(
            "DELETE FROM links WHERE id=? AND grant_id=?",
            params![t.id, grant],
        )?;
        db.execute(
            "DELETE FROM windows WHERE id=? AND grant_id=?",
            params![t.id, grant],
        )?;
        db.execute(
            "DELETE FROM copies WHERE id=? AND grant_id=?",
            params![t.id, grant],
        )?;
        db.execute(
            "DELETE FROM directory_copies WHERE id=? AND grant_id=?",
            params![t.id, grant],
        )?;
    }
    Ok(())
}

fn note(db: &Connection, id: &str, path: &str) -> Result<()> {
    db.prepare_cached(NOTE)?.execute(params![id, path])?;
    Ok(())
}

impl Index {
    pub(super) fn open(state: &Path) -> Result<Self> {
        let path = state.join("inventory.sqlite3");
        let db = match connect(&path) {
            Ok(db) => db,
            Err(e) if corrupt(&e) => {
                // Quarantine only this disposable cache, not settings, keys
                // or common history. Access errors must never trigger reset.
                let suffix = random_hex(8)?;
                for file in [&path, &state.join("inventory.sqlite3-journal")] {
                    if file.try_exists()? {
                        std::fs::rename(file, file.with_added_extension(format!("{suffix}.bad")))?;
                    }
                }
                connect(&path)?
            }
            Err(e) => return Err(e),
        };
        Ok(Self {
            db: Mutex::new(db),
            #[cfg(test)]
            deadline_queries: AtomicUsize::new(0),
            warm: Default::default(),
            startup: Mutex::new(()),
            // A standalone engine without workers has no watches to wait for.
            monitor_revision: AtomicUsize::new(usize::MAX),
        })
    }

    pub(super) fn invalidate(&self, id: &str) {
        self.warm.lock().unwrap().remove(id);
    }

    pub(super) fn retire(&self, id: &str, t: Option<&Target>) -> Result<()> {
        self.invalidate(id);
        let db = self.db.lock().unwrap();
        if let Some(target) = t.filter(|t| !t.devices.is_empty()) {
            prune_links(&db, target)?;
            db.execute("DELETE FROM backup_files WHERE id=?", [id])?;
        } else {
            db.execute("DELETE FROM roots WHERE id=?", [id])?;
        }
        Ok(())
    }

    pub(super) fn record(&self, events: &[(String, Option<String>)]) -> Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        let mut touched = HashSet::new();
        for (id, path) in events {
            // A new target without an inventory always does a full initial sync.
            if !tx
                .prepare_cached("SELECT 1 FROM roots WHERE id=?")?
                .exists([id])?
            {
                continue;
            }
            touched.insert(id);
            let path = path.as_deref().unwrap_or("");
            note(&tx, id, path)?;
        }
        for id in touched {
            let count: usize =
                tx.query_row("SELECT COUNT(*) FROM changes WHERE id=?", [id], |r| {
                    r.get(0)
                })?;
            if count > MAX_PENDING {
                tx.execute("DELETE FROM changes WHERE id=?", [id])?;
                note(&tx, id, "")?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub(super) fn window_baseline(
        &self,
        t: &Target,
        b: &Binding,
    ) -> Result<Option<n2k_sync::WindowBaseline>> {
        copies::baseline(&self.db.lock().unwrap(), t, b)
    }

    pub(super) fn begin(
        &self,
        t: &Target,
        b: &Binding,
        gitignore: bool,
        policy: Option<n2k_sync::Policy>,
        force: bool,
        windowed: bool,
    ) -> Result<Ticket> {
        // A change of rule owner or of either independent exclusion can
        // expose files that have never appeared in the local inventory.
        let filtered = u8::from(gitignore)
            | policy.map_or(0, |p| {
                2 | (u8::from(p.exclude_git) << 2) | (u8::from(p.source_is_host) << 3)
            });
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        bind(&tx, t)?;
        let (ack, interrupted, previous) = tx
            .query_row(
                "SELECT ack,interrupted,filtered FROM links WHERE id=? AND grant_id=?",
                params![t.id, b.grant],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, bool>(1)?,
                        r.get::<_, u8>(2)?,
                    ))
                },
            )
            .optional()?
            .unwrap_or((0, true, 0));
        let mut full =
            force || interrupted || previous != filtered || b.last.is_none() || b.excluded;
        let mut reselect = false;
        if !full {
            if windowed {
                match copies::window_due(&tx, t, b)? {
                    Some(due) => reselect = due,
                    None => full = true,
                }
            } else {
                full = copies::due(&tx, &t.id, b)?;
            }
        }
        let mut paths = Vec::new();
        let mut through = ack;
        let mut bytes = 0;
        if !full {
            let mut stmt =
                tx.prepare("SELECT seq,path FROM changes WHERE id=? AND seq>? ORDER BY seq")?;
            let mut rows = stmt.query(params![t.id, ack])?;
            while let Some(row) = rows.next()? {
                through = row.get(0)?;
                let path: String = row.get(1)?;
                bytes += path.len();
                if path.is_empty()
                    || bytes > 24 * 1024 * 1024
                    || (gitignore
                        && path
                            .rsplit('/')
                            .next()
                            .is_some_and(|p| p.eq_ignore_ascii_case(".gitignore")))
                {
                    full = true;
                    paths.clear();
                    break;
                } else {
                    paths.push(path);
                }
            }
        }
        if full {
            // Capture the same transaction's high water mark without visiting
            // every queued path. Never acknowledge a later edit.
            through = tx.query_row(
                "SELECT coalesce(max(seq), ?2) FROM changes WHERE id=?1 AND seq>?2",
                params![t.id, ack],
                |row| row.get(0),
            )?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO links(id,grant_id,ack,interrupted,filtered) VALUES(?,?,?,1,?)",
            params![t.id, b.grant, ack, filtered],
        )?;
        tx.commit()?;
        Ok(Ticket {
            delta: Delta { full, paths },
            reselect,
            through,
            id: t.id.clone(),
            grant: b.grant.clone(),
        })
    }

    pub(super) fn finish(
        &self,
        ticket: Ticket,
        t: &Target,
        data: &DeltaReport,
        refresh_rules: bool,
        window_root: Option<&[u8; 32]>,
    ) -> Result<bool> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        let clock = now();
        let id = &ticket.id;
        let mut relay = false;
        let selected = t.folder()?.1;
        let mut received = data
            .received
            .iter()
            .map(String::as_str)
            .collect::<HashSet<_>>();
        {
            let mut known =
                tx.prepare_cached("SELECT 1 FROM entries WHERE id=? AND path=? AND digest=?")?;
            let mut update = tx.prepare_cached(
                "INSERT INTO entries(id,path,parent,dir,size,mtime,digest,blocks,verified,due) VALUES(?,?,?,0,?,?,?,?,?,?)
                 ON CONFLICT(id,path) DO UPDATE SET dir=0,size=excluded.size,
                 mtime=excluded.mtime,digest=excluded.digest,blocks=excluded.blocks,
                 identity=CASE WHEN ? THEN NULL ELSE entries.identity END,
                 verified=excluded.verified,due=excluded.due")?;
            for f in &data.files {
                // A conflict copy beside a selected single file is outside
                // that selection. Do not schedule inspection of the sibling.
                let replaced = received.remove(f.path.as_str());
                if selected.is_some_and(|name| name != f.path) {
                    continue;
                }
                // A forced reconciliation may be the first observation of a
                // local change missed by the OS. Preserve it for other links
                // before replacing the shared local digest.
                if t.devices.len() > 1 && !known.exists(params![id, f.path, f.hash.as_slice()])? {
                    note(&tx, id, &f.path)?;
                    relay = true;
                }
                let mut mtime = f.modified.and_then(inventory::nanos);
                if t.profile.tree_uri.is_some() {
                    mtime = mtime.map(|v| v / 1_000_000 * 1_000_000);
                }
                // Spread the first audit across one day. Subsequent audits are
                // due one day after their actual verification.
                let next = clock + spread(&f.path, DAY);
                update.execute(params![
                    id,
                    f.path,
                    parent(&f.path),
                    f.size,
                    mtime,
                    f.hash.as_slice(),
                    f.blocks.as_flattened(),
                    clock,
                    next,
                    replaced
                ])?;
            }
        }
        // Remaining received names are the directories created here. Their
        // children were already checked, even if the OS emitted no event.
        for path in received {
            tx.execute(
                "INSERT INTO entries(id,path,parent,dir) VALUES(?,?,?,1)
                 ON CONFLICT(id,path) DO UPDATE SET dir=1,identity=NULL,
                 size=NULL,mtime=NULL,digest=NULL,blocks=NULL,verified=NULL,due=NULL",
                params![id, path, parent(path)],
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO folders(id,path,due) VALUES(?,?,?)",
                params![id, path, clock + spread(path, ATTRS)],
            )?;
        }
        // Relay changes to every other binding, even if that PC is offline.
        // A later local notification for the same path must remain pending.
        if t.devices.len() > 1 {
            for p in &data.received {
                if selected.is_none_or(|name| name == p) {
                    note(&tx, id, p)?;
                }
            }
        }
        if refresh_rules {
            note(&tx, id, "")?;
        }
        copies::finish_window(&tx, id, &ticket.grant, window_root, data)?;
        let updated = tx.execute(
            "UPDATE links SET ack=?,interrupted=0 WHERE id=? AND grant_id=?",
            params![ticket.through, id, ticket.grant],
        )?;
        ensure!(updated == 1, "同期対象の走査情報が変更された");
        let floor: i64 =
            tx.query_row("SELECT min(ack) FROM links WHERE id=?", [id], |r| r.get(0))?;
        tx.execute(
            "DELETE FROM changes WHERE id=? AND seq<=?",
            params![id, floor],
        )?;
        tx.commit()?;
        Ok(relay)
    }

    // A legacy peer always sends the whole manifest. Invalidate its own
    // checkpoint and wake any bridge destinations after a receive.
    pub(super) fn legacy(&self, t: &Target, b: &Binding, received: bool) -> Result<()> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        bind(&tx, t)?;
        tx.execute(
            "DELETE FROM links WHERE id=? AND grant_id=?",
            params![t.id, b.grant],
        )?;
        // The old protocol cannot identify paths shared with this peer.
        // Its full scan may have used any managed copy as a second source.
        if t.devices.len() > 1 {
            tx.execute(
                "DELETE FROM copies WHERE id=? AND grant_id<>?",
                params![t.id, b.grant],
            )?;
        }
        // Legacy sessions do not report directory creations or shared paths.
        tx.execute("DELETE FROM directory_copies WHERE id=?", [&t.id])?;
        tx.execute(
            "DELETE FROM windows WHERE id=? AND grant_id=?",
            params![t.id, b.grant],
        )?;
        if received {
            note(&tx, &t.id, "")?;
        }
        tx.commit()?;
        Ok(())
    }
}

pub(super) fn inventory_options(t: &Target, platform: &Platform) -> n2k_sync::Options {
    // Only a policy owner may apply repository ancestors. A receiver's own
    // rules never govern a one-way transfer or an incoming pinned file.
    let enabled = || t.devices.iter().filter(|b| b.enabled);
    let source =
        |b: &Binding| b.via.as_ref().and_then(|v| v.last_source).or(b.source) != Some(false);
    let read_rules = enabled().all(|b| {
        if b.source.is_none() {
            t.gitignore || b.remote_features.is_some_and(|f| f.gitignore)
        } else {
            t.gitignore && (source(b) || (b.direction == Direction::Both && t.directory()))
        }
    });
    n2k_sync::Options {
        root: t
            .profile
            .tree_uri
            .as_deref()
            .map(Into::into)
            .unwrap_or_else(|| t.profile.root.clone()),
        state_dir: platform.state.clone(),
        peer_id: "local-inventory".into(),
        is_host: enabled().all(source),
        mode: n2k_sync::Mode::Both,
        gitignore: read_rules,
        policy: Some(n2k_sync::Policy {
            source_is_host: true,
            exclude_git: t.exclude_git,
            prefer_source: true,
        }),
        one_way: None,
        relay: None,
    }
}

fn warm_key(t: &Target) -> Result<Vec<u8>> {
    let mut key = signature(t)?;
    key.push(u8::from(t.gitignore));
    key.push(u8::from(t.exclude_git));
    for b in t.devices.iter().filter(|b| b.enabled) {
        key.extend_from_slice(b.grant.as_bytes());
        key.push(u8::from(
            b.via.as_ref().and_then(|v| v.last_source).or(b.source) != Some(false),
        ));
        key.push(u8::from(b.remote_features.is_some_and(|f| f.gitignore)));
    }
    Ok(key)
}

impl Index {
    fn ready(&self, t: &Target) -> Result<bool> {
        Ok(self.warm.lock().unwrap().get(&t.id) == Some(&warm_key(t)?))
    }

    fn next_due(&self, id: &str, grace: i64) -> Result<Option<i64>> {
        #[cfg(test)]
        self.deadline_queries.fetch_add(1, Ordering::Relaxed);
        let db = self.db.lock().unwrap();
        let mut query = db.prepare_cached(
            "SELECT min(at_time) FROM (
             SELECT min(due) AS at_time FROM folders WHERE id=?1
             UNION ALL SELECT min(due)+?2 FROM entries WHERE id=?1 AND due IS NOT NULL AND dir=0)",
        )?;
        Ok(query.query_row(params![id, grace], |r| r.get(0))?)
    }

    // Keep the pass marker in memory. No durable writes are needed just to
    // prove that we saw an unchanged file. Scope this to one parent on patrol.
    fn previous(&self, id: &str, parent: Option<&str>) -> Result<HashMap<String, Stamp>> {
        let db = self.db.lock().unwrap();
        let mut stmt = db.prepare_cached(if parent.is_some() {
            "SELECT path,dir,size,mtime,identity FROM entries WHERE id=?1 AND parent=?2"
        } else {
            "SELECT path,dir,size,mtime,identity FROM entries WHERE id=?1"
        })?;
        let mut rows = if let Some(path) = parent {
            stmt.query(params![id, path])?
        } else {
            stmt.query([id])?
        };
        let mut previous = HashMap::new();
        while let Some(row) = rows.next()? {
            previous.insert(
                row.get(0)?,
                Stamp {
                    directory: row.get(1)?,
                    size: row.get(2)?,
                    mtime: row.get(3)?,
                    identity: row.get(4)?,
                },
            );
        }
        Ok(previous)
    }

    fn observe(
        &self,
        id: &str,
        previous: &mut HashMap<String, Stamp>,
        rows: &[Attribute],
    ) -> Result<bool> {
        let mut updates = Vec::new();
        for row in rows {
            let old = previous.remove(&row.path);
            let changed = old.as_ref().is_none_or(|old| {
                old.directory != row.directory
                    || (old.identity.is_some() && old.identity != row.identity)
                    || (!row.directory
                        && (row.mtime.is_none() || old.mtime != row.mtime || old.size != row.size))
            });
            // Newly received entries acquire their local identity at the
            // next listing. This alone is not a new edit to send back.
            if changed || old.is_some_and(|s| s.identity != row.identity) {
                updates.push((row, changed));
            }
        }
        if updates.is_empty() {
            return Ok(false);
        }
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        let mut changed = false;
        {
            let mut put = tx.prepare_cached(
                "INSERT INTO entries(id,path,parent,dir,size,mtime,identity) VALUES(?,?,?,?,?,?,?)
                 ON CONFLICT(id,path) DO UPDATE SET dir=excluded.dir,size=excluded.size,mtime=excluded.mtime,
                    identity=excluded.identity")?;
            let mut mark = tx.prepare_cached(NOTE)?;
            let mut folder =
                tx.prepare_cached("INSERT OR IGNORE INTO folders(id,path,due) VALUES(?,?,?)")?;
            for (row, dirty) in updates {
                if row.directory {
                    folder.execute(params![id, row.path, now() + spread(&row.path, ATTRS)])?;
                }
                put.execute(params![
                    id,
                    row.path,
                    parent(&row.path),
                    row.directory,
                    row.size,
                    row.mtime,
                    row.identity
                ])?;
                if dirty {
                    mark.execute(params![id, row.path])?;
                    changed = true;
                }
            }
        }
        tx.commit()?;
        Ok(changed)
    }

    // Only called after enumeration and cancellation checks succeeded.
    fn missing(db: &Connection, id: &str, unseen: &HashMap<String, Stamp>) -> Result<bool> {
        let mut remove = db.prepare_cached("DELETE FROM entries WHERE id=? AND path=?")?;
        let mut mark = db.prepare_cached(NOTE)?;
        for path in unseen.keys() {
            mark.execute(params![id, path])?;
            remove.execute(params![id, path])?;
        }
        Ok(!unseen.is_empty())
    }

    fn walk(
        &self,
        t: &Target,
        platform: &Platform,
        mut yield_walk: impl FnMut(usize) -> Result<()>,
    ) -> Result<bool> {
        t.validate(platform)?;
        let mut inventory = Inventory::open(
            &inventory_options(t, platform),
            tree(&t.profile)?,
            t.profile.selected.as_deref(),
        )?;
        {
            let mut db = self.db.lock().unwrap();
            let tx = db.transaction()?;
            bind(&tx, t)?;
            tx.commit()?;
        }
        let mut previous = self.previous(&t.id, None)?;
        let mut changed = false;
        inventory.walk(|rows| {
            yield_walk(rows.len())?;
            changed |= self.observe(&t.id, &mut previous, rows)?;
            Ok(())
        })?;
        yield_walk(0)?;
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        changed |= Self::missing(&tx, &t.id, &previous)?;
        tx.execute("DELETE FROM folders WHERE id=? AND path<>'' AND NOT EXISTS (SELECT 1 FROM entries WHERE entries.id=folders.id AND entries.path=folders.path AND dir=1)",[&t.id])?;
        tx.execute(
            "INSERT OR IGNORE INTO folders(id,path,due) VALUES(?,'',?)",
            params![t.id, now() + ATTRS],
        )?;
        let rules = inventory.fingerprint();
        let differs: bool = tx.query_row(
            "SELECT last_walk<>0 AND rules IS NOT ? FROM roots WHERE id=?",
            params![rules, t.id],
            |r| r.get(0),
        )?;
        if differs {
            note(&tx, &t.id, "")?;
            changed = true;
        }
        tx.execute(
            "UPDATE roots SET last_walk=?1,rules=?2 WHERE id=?3 AND (last_walk=0 OR rules IS NOT ?2)",
            params![now(), rules, t.id],
        )?;
        {
            let current: HashMap<_, _> = inventory.directory_rules().collect();
            let mut existing =
                tx.prepare("SELECT path FROM folders WHERE id=? AND rules IS NOT NULL")?;
            let old = existing
                .query_map([&t.id], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut save = tx.prepare(
                "UPDATE folders SET rules=?1 WHERE id=?2 AND path=?3 AND rules IS NOT ?1",
            )?;
            for path in old {
                if !current.contains_key(path.as_str()) {
                    save.execute(params![Option::<Vec<u8>>::None, t.id, path])?;
                }
            }
            for (parent, digest) in current {
                save.execute(params![digest, t.id, parent])?;
            }
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Each known directory has a persistent due time. Changed subtrees
    /// enter the sync queue immediately; sibling directories keep their turn.
    fn attributes(
        &self,
        t: &Target,
        platform: &Platform,
        mut checkpoint: impl FnMut() -> Result<()>,
    ) -> Result<bool> {
        let clock = now();
        let due = {
            let db = self.db.lock().unwrap();
            let mut stmt = db
                .prepare("SELECT path FROM folders WHERE id=? AND due<=? ORDER BY due LIMIT 128")?;
            stmt.query_map(params![t.id, clock], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        if due.is_empty() {
            return Ok(false);
        }
        t.validate(platform)?;
        let opts = inventory_options(t, platform);
        let mut changed = false;
        let mut count = 0;
        for path in due {
            checkpoint()?;
            let mut inventory =
                Inventory::open(&opts, tree(&t.profile)?, t.profile.selected.as_deref())?;
            let mut previous = self.previous(&t.id, Some(&path))?;
            inventory.only_directory(&path)?;
            inventory.walk(|rows| {
                checkpoint()?;
                count += rows.len();
                changed |= self.observe(&t.id, &mut previous, rows)?;
                if rows.len() >= 512 {
                    thread::sleep(Duration::from_millis(8));
                }
                Ok(())
            })?;
            checkpoint()?;
            let mut db = self.db.lock().unwrap();
            let tx = db.transaction()?;
            let missing = previous.values().any(|row| row.directory);
            changed |= Self::missing(&tx, &t.id, &previous)?;
            let rules = inventory
                .directory_rules()
                .find_map(|(dir, digest)| (dir == path).then_some(digest));
            let rules_changed = tx
                .prepare("SELECT 1 FROM folders WHERE id=? AND path=? AND rules IS NOT ?")?
                .exists(params![t.id, path, rules])?;
            if rules_changed {
                note(&tx, &t.id, &path)?;
                changed = true;
            }
            tx.execute(
                "UPDATE folders SET due=?,rules=? WHERE id=? AND path=?",
                params![clock + ATTRS, rules, t.id, path],
            )?;
            tx.commit()?;
            if missing {
                // Rebuild the list of directories after moves/deletions. Keep
                // descendant records until a complete walk confirms absence.
                self.invalidate(&t.id);
                break;
            }
            if count >= 4096 {
                break;
            }
        }
        Ok(changed)
    }

    fn audit(
        &self,
        t: &Target,
        platform: &Platform,
        grace: i64,
        mut yield_io: impl FnMut(usize) -> Result<()>,
    ) -> Result<bool> {
        let clock = now();
        let rows = {
            let db = self.db.lock().unwrap();
            let mut stmt = db.prepare(
                "SELECT path,digest FROM entries WHERE id=? AND due IS NOT NULL
                 AND due<=? AND dir=0 ORDER BY due LIMIT 64",
            )?;
            stmt.query_map(params![t.id, clock - grace], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        if rows.is_empty() {
            return Ok(false);
        }
        t.validate(platform)?;
        let inventory = Inventory::open(
            &inventory_options(t, platform),
            tree(&t.profile)?,
            t.profile.selected.as_deref(),
        )?;
        let mut total = 0;
        let mut results = Vec::with_capacity(rows.len());
        for (path, digest) in rows {
            yield_io(0)?;
            let result = inventory.digest(&path, |n| {
                total += n;
                yield_io(n)
            });
            // A pause during digest is not a failed read or an edit.
            yield_io(0)?;
            let verified = matches!(&result, Ok(Some(_)));
            let different = !matches!(&result,Ok(Some(hash)) if digest==hash);
            results.push((path, digest, verified, different));
            if total >= 16 * 1024 * 1024 {
                break;
            }
        }
        // A single durable commit per audit batch. All disk reads and
        // waits happen outside the lock. Never supersede a newer digest.
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        let mut changed = false;
        for (path, digest, verified, different) in results {
            // A transient read error should never bury a candidate or block
            // the remaining files. Leave the old digest and retry it soon.
            let next = clock + if verified { DAY } else { 900 };
            let updated = tx.execute(
                "UPDATE entries SET due=?, verified=CASE WHEN ? THEN ? ELSE verified END
                WHERE id=? AND path=? AND digest=? AND due<=?",
                params![next, verified, clock, t.id, path, digest, clock],
            )?;
            if different && updated != 0 {
                note(&tx, &t.id, &path)?;
                changed = true;
            }
        }
        tx.commit()?;
        Ok(changed)
    }
}

impl Engine {
    pub fn restore_legacy_history(&self) -> Result<usize> {
        let _gate = self
            .transfer
            .try_lock()
            .map_err(|_| anyhow::anyhow!("同期の終了を待ってから変換する"))?;
        {
            let data = self.inner();
            ensure!(
                !data.prefs.resident,
                "先にバックグラウンドでの自動同期をオフにする"
            );
            ensure!(
                data.task.is_none() && data.pair.is_none() && data.schedule.requested.is_empty(),
                "同期と機器登録を終了してから変換する"
            );
        }
        n2k_sync::restore_legacy_history(&self.platform.state)
    }

    fn set_patrol_error(&self, id: &str, error: Option<String>) {
        let mut data = self.inner();
        if data.status.patrol_errors.get(id) != error.as_ref() {
            if let Some(msg) = error {
                data.status.patrol_errors.insert(id.into(), msg);
            } else {
                data.status.patrol_errors.remove(id);
            }
            self.changes.send_replace(());
        }
    }
    pub(super) fn prepare_index(
        &self,
        t: &Target,
        control: Option<&Control>,
        refresh: bool,
    ) -> Result<()> {
        let check = || -> Result<()> {
            if let Some(control) = control {
                control.check()?;
            } else {
                ensure!(
                    self.patrol_allowed(t) && !self.patrol_busy(),
                    "変更確認を停止した"
                );
            }
            Ok(())
        };
        // Arm the watcher before taking a baseline. A slow or unavailable
        // provider cannot stall a manual sync indefinitely: the caller falls
        // back to bilateral full inspection without caching this baseline.
        let revision = self.watch_revision.load(Ordering::Acquire);
        let deadline = Instant::now() + SECOND * 3;
        while self.index.monitor_revision.load(Ordering::Acquire) < revision {
            check()?;
            ensure!(Instant::now() < deadline, "変更監視の開始を待機中");
            thread::sleep(Duration::from_millis(10));
        }
        let _start = self.index.startup.lock().unwrap();
        if !refresh && self.index.ready(t)? {
            return Ok(());
        }
        check()?;
        let changed = self.index.walk(t, &self.live_platform()?, |_| check())?;
        if self.watch_revision.load(Ordering::Acquire) == revision {
            self.index
                .warm
                .lock()
                .unwrap()
                .insert(t.id.clone(), warm_key(t)?);
        }
        if changed {
            let active = self
                .inner()
                .task
                .as_ref()
                .filter(|(k, _)| k.0 == t.id)
                .map(|(k, _)| k.1.clone());
            self.wake_others(t, active.as_deref());
        }
        Ok(())
    }

    pub(super) fn wake_others(&self, t: &Target, active: Option<&str>) {
        let mut data = self.inner();
        for b in t.devices.iter().filter(|b| active != Some(b.peer.as_str())) {
            data.mark_links(Some(&t.id), Some(&b.peer), true);
        }
        self.publish();
    }

    fn wake_indexed(&self, t: &Target) {
        self.inner().mark_links(Some(&t.id), None, true);
        self.publish();
    }

    fn patrol_allowed(&self, t: &Target) -> bool {
        if self.stopping() {
            return false;
        }
        let data = self.inner();
        data.prefs.resident
            && data.prefs.target(&t.id).is_ok_and(|current| {
                current.enabled
                    && current.scope == t.scope
                    && current.gitignore == t.gitignore
                    && current.exclude_git == t.exclude_git
                    && current.devices.iter().any(|b| b.enabled)
            })
    }

    #[cfg(any(target_os = "android", test))]
    pub(crate) fn power_changed(&self) {
        self.power_revision.fetch_add(1, Ordering::Release);
        self.wake_patrol();
    }

    pub(super) fn wake_patrol(&self) {
        if let Some(wake) = self.patrol.get() {
            // One queued notification covers all changes up to the next pass.
            let _ = wake.try_send(());
        }
    }

    fn patrol_busy(&self) -> bool {
        let data = self.inner();
        data.task.is_some() || !data.schedule.manual.is_empty()
    }

    pub(super) fn start_patrol(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        let (wake, notifications) = std::sync::mpsc::sync_channel(1);
        if self.patrol.set(wake).is_err() {
            return;
        }
        thread::spawn(move || {
            let mut retry = HashMap::new();
            while let Some(engine) = weak.upgrade() {
                if engine.stopping() {
                    break;
                }
                let items = {
                    let data = engine.inner();
                    if !data.prefs.resident
                        || data.task.is_some()
                        || !data.schedule.manual.is_empty()
                        || engine.index.monitor_revision.load(Ordering::Acquire)
                            < engine.watch_revision.load(Ordering::Acquire)
                    {
                        Vec::new()
                    } else {
                        data.prefs
                            .targets
                            .iter()
                            .filter(|t| {
                                t.sharing.normal()
                                    && t.enabled
                                    && t.devices.iter().any(|b| b.enabled)
                            })
                            .cloned()
                            .collect::<Vec<_>>()
                    }
                };
                let mut next = None;
                let power = engine.power_revision.load(Ordering::Acquire);
                let grace = if items.is_empty() || platform::charging() {
                    0
                } else {
                    BATTERY_GRACE
                };
                for target in items {
                    if engine.patrol_busy() {
                        break;
                    }
                    let deadline = match retry.get(&target.id).copied() {
                        Some(at) if at > Instant::now() => at,
                        _ => match engine.patrol_target(&target, grace, power) {
                            Ok(due) => {
                                retry.remove(&target.id);
                                engine.set_patrol_error(&target.id, None);
                                let Some(due) = due else { continue };
                                // Bound each batch. Leave time for sync and other
                                // targets even after a long suspension on battery.
                                let delay =
                                    Duration::from_secs(due.saturating_sub(now()).max(0) as u64);
                                Instant::now()
                                    + delay.clamp(Duration::from_millis(500), SECOND * ATTRS as u32)
                            }
                            Err(e) => {
                                if engine.patrol_busy()
                                    || !engine.patrol_allowed(&target)
                                    || power != engine.power_revision.load(Ordering::Acquire)
                                {
                                    break;
                                }
                                engine.index.invalidate(&target.id);
                                let at = Instant::now() + SECOND * 10;
                                retry.insert(target.id.clone(), at);
                                engine.set_patrol_error(
                                    &target.id,
                                    Some(format!("{} の変更確認を再試行中。{e:#}", target.label())),
                                );
                                at
                            }
                        },
                    };
                    next = Some(next.map_or(deadline, |old: Instant| old.min(deadline)));
                }
                drop(engine);
                // A notification arriving during the scan stays queued. A
                // spurious thread wake must not cause another database query.
                if let Some(deadline) = next {
                    let _ = notifications
                        .recv_timeout(deadline.saturating_duration_since(Instant::now()));
                } else if notifications.recv().is_err() {
                    break;
                }
            }
        });
    }

    fn patrol_target(&self, t: &Target, grace: i64, power: usize) -> Result<Option<i64>> {
        let checkpoint = || -> Result<()> {
            ensure!(
                self.patrol_allowed(t) && !self.patrol_busy(),
                "変更確認を停止した"
            );
            Ok(())
        };
        checkpoint()?;
        if !self.index.ready(t)? {
            self.prepare_index(t, None, false)?;
        }
        let due = self.index.next_due(&t.id, grace)?;
        if due.is_none_or(|at| at > now()) {
            return Ok(due);
        }
        checkpoint()?;
        let info = self.live_platform()?;
        {
            // A foreground refresh waits only to the next checkpoint. Never
            // let a suspended listing prune entries added by that refresh.
            let _guard = self.index.startup.lock().unwrap();
            checkpoint()?;
            if self.index.attributes(t, &info, checkpoint)? {
                self.wake_indexed(t);
            }
        }
        checkpoint()?;
        if self.index.audit(t, &info, grace, |n| {
            checkpoint()?;
            // Unplugging must also stop a multi-GiB audit already in flight.
            ensure!(
                power == self.power_revision.load(Ordering::Acquire),
                "充電状態が変わった"
            );
            if n > 0 {
                thread::sleep(Duration::from_millis(2));
            }
            Ok(())
        })? {
            self.wake_indexed(t);
        }
        if !self.index.ready(t)? {
            return Ok(Some(now()));
        }
        self.index.next_due(&t.id, grace)
    }
}

#[cfg(test)]
mod tests;
