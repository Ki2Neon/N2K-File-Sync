//! Only the app's own files and direct filesystem selections go through
//! inotify. Persisted document trees always use their content URI.
use std::{
    collections::{HashMap, HashSet},
    mem::MaybeUninit,
    os::{
        fd::OwnedFd,
        unix::{ffi::OsStrExt, fs::DirEntryExt},
    },
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use jni::objects::{GlobalRef, JString, JValue};
use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};

use super::{activity, call, device};
use crate::platform::{PendingPaths, WATCH_INTERVAL, WatchScope};

pub fn open_folder(path: &Path, tree_uri: Option<&str>) -> Result<()> {
    activity(|env, app| {
        let path = env.new_string(path.to_str().context("フォルダー名を読み取れない")?)?;
        let uri = env.new_string(tree_uri.unwrap_or_default())?;
        env.call_method(
            app,
            "openFolder",
            "(Ljava/lang/String;Ljava/lang/String;)V",
            &[JValue::Object(&path), JValue::Object(&uri)],
        )?;
        Ok(())
    })
}

// Target ID, native parent directory, optional SAF grant, watch scope.
type Item = (String, PathBuf, Option<String>, WatchScope);
type Changes = Vec<(String, Option<String>)>;

// Android owns one Engine and one document monitor for the process lifetime.
// Binder callbacks must never lock the engine or wait for its initialization.
static WORKER: OnceLock<thread::Thread> = OnceLock::new();
static NOTIFIED: AtomicBool = AtomicBool::new(false);

#[unsafe(no_mangle)]
extern "system" fn Java_io_n2k_sync_DocumentMonitor_nativeChanged(
    _: jni::JNIEnv,
    _: jni::objects::JObject,
) {
    NOTIFIED.store(true, Ordering::Release);
    if let Some(worker) = WORKER.get() {
        worker.unpark();
    }
}

#[derive(Default)]
struct DocumentSchedule(Option<Instant>);

impl DocumentSchedule {
    fn due(&mut self, now: Instant, notified: bool, flush: bool) -> bool {
        if notified {
            // Coalesce provider callbacks without postponing discovery.
            let wake = now + WATCH_INTERVAL;
            self.0 = Some(self.0.map_or(wake, |next| next.min(wake)));
        }
        flush || self.0.is_some_and(|next| now >= next)
    }

    fn schedule(&mut self, now: Instant, delay: Option<u64>) {
        self.0 = delay.map(|ms| now + Duration::from_millis(ms).max(WATCH_INTERVAL));
    }
}

pub struct FolderMonitor {
    native: Native,
    documents: Option<GlobalRef>,
    schedule: DocumentSchedule,
}

impl FolderMonitor {
    pub fn new() -> Result<Self> {
        Ok(Self {
            native: Native::default(),
            documents: None,
            schedule: DocumentSchedule::default(),
        })
    }

    pub fn configure(&mut self, items: &[Item]) -> Result<()> {
        let mut native = Vec::new();
        let mut trees = Vec::new();
        for (id, dir, tree, scope) in items {
            if let Some(uri) = tree {
                let (file, rules) = match scope {
                    WatchScope::Tree => (None, false),
                    WatchScope::File(name) => (Some(name.as_str()), false),
                    WatchScope::Rules => (Some(".gitignore"), true),
                };
                trees.push((id, uri, file, rules));
            } else {
                native.push((id.clone(), dir.clone(), scope.clone()));
            }
        }
        let local = self.native.configure(native);
        if trees.is_empty() {
            self.close_documents()?;
        } else {
            if self.documents.is_none() {
                WORKER.get_or_init(thread::current);
                self.documents = Some(device(|env, app| {
                    let value = env
                        .call_method(app, "folderMonitor", "()Lio/n2k/sync/DocumentMonitor;", &[])?
                        .l()?;
                    Ok(env.new_global_ref(value)?)
                })?);
            }
            self.schedule.0 = Some(Instant::now());
            let json = serde_json::to_string(&trees)?;
            call(self.documents.as_ref().unwrap(), |env, watcher| {
                let items = env.new_string(json)?;
                env.call_method(
                    watcher,
                    "configure",
                    "(Ljava/lang/String;)V",
                    &[JValue::Object(&items)],
                )?;
                Ok(())
            })?;
        }
        local
    }

    pub fn poll_interval(&self) -> Option<Duration> {
        let next = self
            .schedule
            .0
            .map(|at| at.saturating_duration_since(Instant::now()));
        if self.native.items.is_empty() {
            next
        } else {
            Some(next.unwrap_or(WATCH_INTERVAL).min(WATCH_INTERVAL))
        }
    }

    pub fn poll_changes(&mut self, flush: bool) -> Result<Changes> {
        // Only drain the pending paths once both sources have succeeded.
        // During retries a temporarily unavailable tree must not consume
        // notifications for the healthy local directories.
        if self.native.collect()? {
            self.native.watch()?;
        }
        let mut changed = if let Some(monitor) = &self.documents
            && self.schedule.due(
                Instant::now(),
                NOTIFIED.swap(false, Ordering::AcqRel),
                flush,
            ) {
            // On error, keep collecting other healthy watches while the
            // service schedules a repair, without hot-looping on this timer.
            self.schedule.schedule(Instant::now(), Some(0));
            let (delay, changes): (Option<u64>, Changes) = call(monitor, |env, watcher| {
                let value = env
                    .call_method(
                        watcher,
                        "changed",
                        "(Z)Ljava/lang/String;",
                        &[JValue::Bool(flush.into())],
                    )?
                    .l()?;
                if value.is_null() {
                    return Ok((None, Vec::new()));
                }
                let json: String = env.get_string(&JString::from(value))?.into();
                Ok(serde_json::from_str(&json)?)
            })?;
            self.schedule.schedule(Instant::now(), delay);
            changes
        } else {
            Vec::new()
        };
        for (i, pending) in self.native.pending.drain() {
            pending.emit(&self.native.items[i].0, &mut changed);
        }
        Ok(changed)
    }

    fn close_documents(&mut self) -> Result<()> {
        self.schedule = DocumentSchedule::default();
        if let Some(monitor) = self.documents.take() {
            call(&monitor, |env, watcher| {
                env.call_method(watcher, "close", "()V", &[])?;
                Ok(())
            })?;
        }
        Ok(())
    }
}

impl Drop for FolderMonitor {
    fn drop(&mut self) {
        let _ = self.close_documents();
    }
}

#[derive(Default)]
struct Native {
    events: Option<OwnedFd>,
    items: Vec<(String, PathBuf, WatchScope)>,
    // Several single files can share a directory and a watch descriptor.
    targets: HashMap<i32, Vec<(usize, PathBuf)>>,
    // Moving an entire subtree produces no events for the files inside it.
    rules: HashMap<usize, HashSet<(PathBuf, u64)>>,
    pending: HashMap<usize, PendingPaths>,
    failed: HashSet<usize>,
}

impl Native {
    fn configure(&mut self, items: Vec<(String, PathBuf, WatchScope)>) -> Result<()> {
        if self.items == items {
            return self.watch();
        }
        // Arm replacements before draining old descriptors. Match by the
        // complete registration, not just ID or the old vector position.
        let mut next = Self {
            items,
            ..Self::default()
        };
        let result = next.watch();
        let lost = self.collect().is_err();
        for (i, item) in next.items.iter().enumerate() {
            let Some(old) = self.items.iter().position(|candidate| candidate == item) else {
                continue;
            };
            if lost || (self.failed.contains(&old) && !next.failed.contains(&i)) {
                next.pending.entry(i).or_default().record(None);
            } else if let Some(pending) = self.pending.remove(&old) {
                next.pending.insert(i, pending);
            }
        }
        *self = next;
        result
    }

    fn watch(&mut self) -> Result<()> {
        if self.items.is_empty() {
            return Ok(());
        }
        let events = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
        let mut targets: HashMap<i32, Vec<(usize, PathBuf)>> = HashMap::new();
        let mut rules: HashMap<usize, HashSet<(PathBuf, u64)>> = HashMap::new();
        let mut failed = HashSet::new();
        let mut first_error = None;
        for (index, (_, root, scope)) in self.items.iter().enumerate() {
            let mut next = vec![root.clone()];
            while let Some(dir) = next.pop() {
                let result = (|| -> Result<()> {
                    let wd = inotify::add_watch(
                        &events,
                        &dir,
                        WatchFlags::ONLYDIR
                            | WatchFlags::DONT_FOLLOW
                            | WatchFlags::CREATE
                            | WatchFlags::MODIFY
                            | WatchFlags::CLOSE_WRITE
                            | WatchFlags::MOVE
                            | WatchFlags::DELETE
                            | WatchFlags::MOVE_SELF
                            | WatchFlags::DELETE_SELF,
                    )?;
                    let entries = targets.entry(wd).or_default();
                    if entries.iter().any(|(i, _)| *i == index) {
                        return Ok(());
                    }
                    entries.push((index, dir.strip_prefix(root)?.to_owned()));
                    if !matches!(scope, WatchScope::File(_)) {
                        for entry in std::fs::read_dir(&dir)? {
                            let entry = entry?;
                            if matches!(scope, WatchScope::Rules) {
                                let name = entry.file_name();
                                if name.eq_ignore_ascii_case(".git") {
                                    continue;
                                }
                                if name == ".gitignore" && entry.file_type()?.is_file() {
                                    rules
                                        .entry(index)
                                        .or_default()
                                        .insert((entry.path(), entry.ino()));
                                }
                            }
                            if entry.file_type()?.is_dir() {
                                next.push(entry.path());
                            }
                        }
                    }
                    Ok(())
                })();
                if let Err(error) = result {
                    failed.insert(index);
                    first_error.get_or_insert(error);
                }
            }
        }
        // Preserve events for unrelated targets during a topology rebuild.
        let lost = self.collect().is_err();
        if self.events.is_some() {
            for index in 0..self.items.len() {
                if lost
                    || self.rules.get(&index) != rules.get(&index)
                    || (self.failed.contains(&index) && !failed.contains(&index))
                {
                    self.pending.entry(index).or_default().record(None);
                }
            }
        }
        self.failed = failed;
        self.rules = rules;
        self.events = Some(events);
        self.targets = targets;
        first_error
            .map_or(Ok(()), Err)
            .context("フォルダーの変更を監視できない")
    }

    fn collect(&mut self) -> Result<bool> {
        let Some(events) = &self.events else {
            return Ok(false);
        };
        let mut buffer = [MaybeUninit::uninit(); 8192];
        let mut reader = inotify::Reader::new(events, &mut buffer);
        let mut rebuild = false;
        let mut count = 0;
        loop {
            let event = match reader.next() {
                Ok(e) => e,
                Err(rustix::io::Errno::AGAIN) => break,
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) => return Err(e.into()),
            };
            let flags = event.events();
            count += 1;
            if flags.contains(ReadFlags::QUEUE_OVERFLOW) || count > 16_384 {
                // Coalesce an event storm rather than indefinitely starving
                // the SAF and LAN checks running on this same worker.
                for index in 0..self.items.len() {
                    self.pending.entry(index).or_default().record(None);
                }
                rebuild = true;
                break;
            }
            let Some(indices) = self.targets.get(&event.wd()) else {
                continue;
            };
            for (index, parent) in indices {
                let index = *index;
                let scope = &self.items[index].2;
                // Only topology changes require another directory walk. Rearm
                // parents too when a watched directory is itself moved.
                rebuild |= flags.intersects(
                    ReadFlags::MOVE_SELF
                        | ReadFlags::DELETE_SELF
                        | ReadFlags::IGNORED
                        | ReadFlags::UNMOUNT,
                ) || (!matches!(scope, WatchScope::File(_))
                    && flags.contains(ReadFlags::ISDIR));
                let name = event.file_name().map(|name| name.to_bytes());
                match scope {
                    WatchScope::Tree => {}
                    WatchScope::File(file) => {
                        if name.is_some_and(|name| name != file.as_bytes()) {
                            continue;
                        }
                    }
                    WatchScope::Rules => {
                        if flags.contains(ReadFlags::ISDIR) || name != Some(b".gitignore") {
                            continue;
                        }
                        // Keep the path/inode set current for subsequent directory moves.
                        rebuild |= flags.intersects(
                            ReadFlags::CREATE
                                | ReadFlags::DELETE
                                | ReadFlags::MOVED_FROM
                                | ReadFlags::MOVED_TO,
                        );
                    }
                }
                let path = name
                    .map(|n| parent.join(std::ffi::OsStr::from_bytes(n)))
                    .unwrap_or_else(|| parent.clone());
                self.pending
                    .entry(index)
                    .or_default()
                    .record(scope.hint(&path));
            }
        }
        Ok(rebuild)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn idle_documents_wait_for_notifications_but_discovery_and_overflow_have_deadlines() {
        let mut schedule = DocumentSchedule::default();
        let now = Instant::now();
        assert!(!schedule.due(now, false, false));
        assert!(!schedule.due(now, true, false));
        assert!(!schedule.due(now + WATCH_INTERVAL / 2, true, false));
        assert!(schedule.due(now + WATCH_INTERVAL, false, false));
        schedule.schedule(now, Some(0));
        assert!(schedule.due(now + WATCH_INTERVAL, false, false));
        schedule.schedule(now, Some(900_000));
        assert!(!schedule.due(now + Duration::from_secs(899), false, false));
        assert!(schedule.due(now + Duration::from_secs(900), false, false));
        assert!(!schedule.due(now, true, false));
        assert!(schedule.due(now + WATCH_INTERVAL, false, false));
        schedule.schedule(now, None);
        assert!(!schedule.due(now + Duration::from_secs(900), false, false));
        assert!(schedule.due(now, false, true));
    }

    #[test]
    fn native_paths_survive_reconfiguration_and_renames() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::create_dir(root.join("nested"))?;
        let item = ("folder".into(), root.into(), None, WatchScope::Tree);
        let mut monitor = FolderMonitor::new()?;
        monitor.configure(std::slice::from_ref(&item))?;
        assert_eq!(monitor.poll_interval(), Some(WATCH_INTERVAL));
        fs::write(root.join("nested/原稿.md"), b"v1")?;
        monitor.configure(&[
            (
                "other".into(),
                root.into(),
                None,
                WatchScope::File("other".into()),
            ),
            item,
        ])?;
        assert_eq!(
            monitor.poll_changes(true)?,
            [("folder".into(), Some("nested/原稿.md".into()))]
        );
        fs::rename(root.join("nested/原稿.md"), root.join("draft.md"))?;
        assert_eq!(
            monitor.changes()?,
            [
                ("folder".into(), Some("draft.md".into())),
                ("folder".into(), Some("nested/原稿.md".into())),
            ]
        );
        Ok(())
    }

    #[test]
    fn monitors_moves_shared_file_parents_and_empty_configuration() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let mut monitor = FolderMonitor::new()?;
        monitor.configure(&[
            ("folder".into(), root.into(), None, WatchScope::Tree),
            (
                "note".into(),
                root.into(),
                None,
                WatchScope::File("note.txt".into()),
            ),
            (
                "other".into(),
                root.into(),
                None,
                WatchScope::File("other.txt".into()),
            ),
        ])?;
        fs::create_dir_all(root.join("a/b"))?;
        assert_eq!(monitor.changed()?, ["folder"]);
        fs::write(root.join("a/b/note.txt"), b"nested")?;
        assert_eq!(monitor.changed()?, ["folder"]);
        fs::rename(root.join("a"), root.join("moved"))?;
        assert_eq!(monitor.changed()?, ["folder"]);
        fs::write(root.join("moved/b/note.txt"), b"edited")?;
        assert_eq!(monitor.changed()?, ["folder"]);
        fs::write(root.join("draft"), b"saved")?;
        fs::rename(root.join("draft"), root.join("note.txt"))?;
        let mut ids = monitor.changed()?;
        ids.sort();
        assert_eq!(ids, ["folder", "note"]);
        fs::read(root.join("note.txt"))?;
        assert!(monitor.changed()?.is_empty());
        monitor.configure(&[])?;
        fs::write(root.join("other.txt"), b"stopped")?;
        assert!(monitor.changed()?.is_empty());
        Ok(())
    }

    #[test]
    fn receive_only_rules_track_moved_subtrees_and_ignore_data() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("root");
        let outside = temp.path().join("outside");
        fs::create_dir_all(root.join("a/b"))?;
        fs::write(root.join("a/b/.gitignore"), b"*.tmp")?;
        let mut monitor = FolderMonitor::new()?;
        monitor.configure(&[("rules".into(), root.clone(), None, WatchScope::Rules)])?;
        assert!(monitor.changed()?.is_empty());
        fs::write(root.join("a/b/note.txt"), b"data")?;
        fs::create_dir_all(root.join("data/sub"))?;
        assert!(monitor.changed()?.is_empty());
        fs::rename(root.join("data"), root.join("other"))?;
        assert!(monitor.changed()?.is_empty());
        fs::rename(root.join("a"), root.join("moved"))?;
        assert_eq!(monitor.changed()?, ["rules"]);
        fs::rename(root.join("moved"), &outside)?;
        assert_eq!(monitor.changed()?, ["rules"]);
        fs::rename(&outside, root.join("in"))?;
        assert_eq!(monitor.changed()?, ["rules"]);
        fs::remove_file(root.join("in/b/.gitignore"))?;
        assert_eq!(monitor.changed()?, ["rules"]);
        fs::write(root.join("other/sub/.gitignore"), b"*.log")?;
        assert_eq!(monitor.changed()?, ["rules"]);
        fs::write(root.join("other/sub/.gitignore"), b"*.tmp")?;
        assert_eq!(monitor.changed()?, ["rules"]);
        fs::create_dir(root.join("more"))?;
        assert!(monitor.changed()?.is_empty());
        Ok(())
    }

    #[test]
    fn missing_root_does_not_disable_other_watches() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let mut monitor = FolderMonitor::new()?;
        let valid = ("ok".into(), root.into(), None, WatchScope::Tree);
        let missing = (
            "missing".into(),
            root.join("missing"),
            None,
            WatchScope::Tree,
        );
        let items = [missing, valid];
        assert!(monitor.configure(&items).is_err());
        fs::write(root.join("test"), b"ok")?;
        assert_eq!(monitor.changed()?, ["ok"]);
        fs::create_dir(root.join("missing"))?;
        monitor.configure(&items)?;
        assert!(monitor.changes()?.contains(&("missing".into(), None)));
        Ok(())
    }
}
