//! Native change hints for the scheduler. The sync engine still validates the
//! registered root and compares contents before reading or replacing files.
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context, Result, ensure};
use notify::{
    Config, Event, EventKind, EventKindMask, RecommendedWatcher, RecursiveMode, WatchPathConfig,
    Watcher,
    event::{CreateKind, ModifyKind, RemoveKind, RenameMode},
};

use super::{PendingPaths, WatchScope};
type Location = (String, PathBuf, Option<String>, WatchScope);

struct Target {
    id: String,
    folder: PathBuf,
    scope: WatchScope,
    pending: Mutex<PendingPaths>,
    lost: AtomicBool,
    #[cfg(target_os = "macos")]
    identity: Mutex<Option<(u64, u64)>>,
}

#[cfg(target_os = "macos")]
fn identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = path.symlink_metadata().ok()?;
    meta.is_dir().then(|| (meta.dev(), meta.ino()))
}

impl Target {
    fn root_event(&self, _event: &Event, repair: &AtomicBool) {
        // FSEvents can coalesce a prior rename, removal and creation at
        // this path and deliver them after the replacement was subscribed.
        // Only ignore such hints if the watched object is still there.
        // Explicit RootChanged and mount events always invalidate the stream.
        #[cfg(target_os = "macos")]
        if !matches!(_event.info(), Some("root changed" | "mount"))
            && let Some(initial) = *self.identity.lock().unwrap()
            && identity(&self.folder) == Some(initial)
        {
            return;
        }
        self.lost.store(true, Ordering::Release);
        repair.store(true, Ordering::Release);
    }

    fn record(&self, path: Option<&Path>) {
        let relative = path
            .and_then(|p| p.strip_prefix(&self.folder).ok())
            .and_then(|p| self.scope.hint(p));
        self.pending.lock().unwrap().record(relative);
    }
}

// Windows reports the spelling stored on disk, which can differ from that
// selected by the user. Only the immediate child's name needs folding.
fn named(path: &Path, name: &str) -> bool {
    let Some(actual) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    actual == name
        || (cfg!(target_os = "macos")
            && n2k_sync::file_name_key(actual) == n2k_sync::file_name_key(name))
        || (cfg!(windows)
            && (actual.eq_ignore_ascii_case(name)
                || (!(actual.is_ascii() && name.is_ascii())
                    && actual.to_lowercase() == name.to_lowercase())))
}

#[derive(Default)]
struct Directory {
    // An editor can rename a temporary file over the original. Watch its
    // containing directory, shared by all files selected in the same place.
    targets: Vec<Arc<Target>>,
    // A directory handle can follow the old directory when it is renamed.
    // Observe just its entry in the parent to detect a replacement.
    children: Vec<Arc<Target>>,
}

impl Directory {
    fn mode(&self) -> RecursiveMode {
        if self
            .targets
            .iter()
            .any(|t| !matches!(t.scope, WatchScope::File(_)))
        {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        }
    }

    fn config(&self, path: &Path, key: u64) -> notify::Result<WatchPathConfig> {
        // notify accepts either a file or a directory. A previously registered
        // folder replaced by a file or symlink must not become a file watch.
        match path.symlink_metadata() {
            Ok(meta) if meta.is_dir() => Ok(WatchPathConfig::new(self.mode()).with_user_data(key)),
            Ok(_) => {
                Err(notify::Error::generic("フォルダー以外に変更された").add_path(path.to_owned()))
            }
            Err(e) => Err(notify::Error::io_watch(e).add_path(path.to_owned())),
        }
    }

    fn record(&self, event: &notify::Result<Event>, repair: &AtomicBool) {
        let Ok(event) = event else {
            for t in self.targets.iter().chain(&self.children) {
                t.lost.store(true, Ordering::Release);
            }
            repair.store(true, Ordering::Release);
            return;
        };
        if event.need_rescan() || event.paths.is_empty() {
            // The native buffer overflowed. Reconcile the entire item.
            for t in self.targets.iter().chain(&self.children) {
                t.record(None);
            }
            repair.store(true, Ordering::Release);
            return;
        }
        let structural = matches!(
            event.kind,
            EventKind::Remove(_) | EventKind::Create(_) | EventKind::Modify(ModifyKind::Name(_))
        );
        // A whole subtree can leave the watched root without a notification for
        // its .gitignore. ReadDirectoryChangesW reports a removal of unknown
        // type and the old path can no longer be inspected.
        let moved_subtree = matches!(
            event.kind,
            EventKind::Create(CreateKind::Folder)
                | EventKind::Remove(RemoveKind::Folder | RemoveKind::Any)
                // FSEvents does not identify the old end of a rename.
                | EventKind::Modify(ModifyKind::Name(RenameMode::From | RenameMode::Any))
        );
        for path in &event.paths {
            // Windows reports a directory's last-write time when a child
            // changes (including an internal staging file). Recursive watches
            // already deliver the child name. Keep all structural events,
            // including both ends of a directory rename.
            if matches!(event.kind, EventKind::Modify(_))
                && !structural
                && !self.targets.is_empty()
                && path.symlink_metadata().is_ok_and(|m| m.is_dir())
            {
                continue;
            }
            for t in &self.targets {
                if path == &t.folder && structural {
                    t.root_event(event, repair);
                } else if path.starts_with(&t.folder)
                    && match &t.scope {
                        WatchScope::Tree => true,
                        WatchScope::File(name) => {
                            path.parent() == Some(t.folder.as_path()) && named(path, name)
                        }
                        WatchScope::Rules => {
                            named(path, ".gitignore")
                                || moved_subtree
                                || (structural && path.symlink_metadata().is_ok_and(|m| m.is_dir()))
                        }
                    }
                {
                    t.record(Some(path));
                }
            }
            if structural {
                for t in &self.children {
                    if path.parent() == t.folder.parent()
                        && t.folder
                            .file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| named(path, n))
                    {
                        t.root_event(event, repair);
                    }
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn install_batch(
    groups: &[(PathBuf, Directory)],
    watcher: &mut RecommendedWatcher,
) -> Result<Vec<notify::Result<()>>> {
    use notify::PathOp;
    // watch_with starts a new FSEvents stream for each additional root,
    // replaying the previous stream's history. A fresh batch starts at
    // SinceNow once, after the parent and nested scopes are all registered.
    let mut ops = Vec::new();
    let mut results = Vec::with_capacity(groups.len());
    for (index, (path, dir)) in groups.iter().enumerate() {
        results.push(dir.config(path, index as u64).map(|config| {
            ops.push(PathOp::Watch(path.clone(), config));
        }));
    }
    while let Err(err) = watcher.update_paths(ops) {
        let Some(PathOp::Watch(_, config)) = err.origin else {
            return Err(err.source).context("フォルダーの変更監視を開始できない");
        };
        let key = config.user_data().context("監視先を識別できない")? as usize;
        results[key] = Err(err.source);
        ops = err.remaining;
    }
    Ok(results)
}

fn route_event(
    groups: &[(PathBuf, Directory)],
    event: &notify::Result<Event>,
    repair: &AtomicBool,
) {
    let key = match event {
        Ok(e) => e.user_data(),
        Err(e) => e.user_data(),
    };
    let Some((root, dir)) = key.and_then(|k| groups.get(k as usize)) else {
        // A backend-wide overflow may lack a watch identifier.
        for (_, dir) in groups {
            dir.record(event, repair);
        }
        return;
    };
    dir.record(event, repair);
    // inotify and FSEvents can report only the innermost watch key.
    // Its subtree is also covered by each recursive ancestor. Preserve
    // their own scope filters and compute hints relative to their roots.
    for parent in root.ancestors().skip(1) {
        if let Ok(i) = groups.binary_search_by(|(path, _)| path.as_path().cmp(parent))
            && groups[i].1.mode() == RecursiveMode::Recursive
        {
            groups[i].1.record(event, repair);
        }
    }
}

#[derive(Default)]
pub struct FolderMonitor {
    watcher: Option<RecommendedWatcher>,
    targets: Vec<Arc<Target>>,
    repair: Arc<AtomicBool>,
}

impl FolderMonitor {
    pub fn new() -> Result<Self> {
        Ok(Self::default())
    }

    pub fn configure(&mut self, items: &[Location]) -> Result<()> {
        if items.is_empty() {
            *self = Self::default();
            return Ok(());
        }
        let mut groups = BTreeMap::<PathBuf, Directory>::new();
        let mut targets = Vec::with_capacity(items.len());
        for (id, folder, uri, scope) in items {
            ensure!(
                uri.is_none() && folder.is_absolute(),
                "PC の監視先が正しくない"
            );
            // Install the new watches before dropping the old ones. Carry
            // outstanding events across only for identical registrations.
            let t = self
                .targets
                .iter()
                .find(|t| t.id == *id && t.folder == *folder && t.scope == *scope)
                .cloned()
                .unwrap_or_else(|| {
                    Arc::new(Target {
                        id: id.clone(),
                        folder: folder.clone(),
                        scope: scope.clone(),
                        pending: Mutex::default(),
                        lost: AtomicBool::new(false),
                        #[cfg(target_os = "macos")]
                        identity: Mutex::default(),
                    })
                });
            #[cfg(target_os = "macos")]
            {
                let mut id = t.identity.lock().unwrap();
                let current = identity(folder);
                if id.is_some() && *id != current {
                    t.lost.store(true, Ordering::Release);
                }
                *id = current;
            }
            groups
                .entry(folder.clone())
                .or_default()
                .targets
                .push(t.clone());
            if let Some(parent) = folder.parent() {
                groups
                    .entry(parent.to_owned())
                    .or_default()
                    .children
                    .push(t.clone());
            }
            targets.push(t);
        }
        let groups: Arc<[_]> = groups.into_iter().collect();
        let repair = Arc::new(AtomicBool::new(false));
        let notify = {
            let groups = groups.clone();
            let repair = repair.clone();
            move |event: notify::Result<Event>| route_event(&groups, &event, &repair)
        };
        let mut watcher = RecommendedWatcher::new(
            notify,
            Config::default()
                .with_follow_symlinks(false)
                .with_event_kinds(EventKindMask::CORE),
        )
        .context("フォルダーの変更監視を開始できない")?;
        let mut issue = None;
        #[cfg(target_os = "macos")]
        let results = install_batch(&groups, &mut watcher)?;
        #[cfg(not(target_os = "macos"))]
        let results = groups
            .iter()
            .enumerate()
            .map(|(i, (path, dir))| watcher.watch_with(path, dir.config(path, i as u64)?));
        for ((_, dir), result) in groups.iter().zip(results) {
            if let Err(e) = result {
                // A parent watch is optional when only the selected folder
                // is accessible. Do not let one offline disk stop the rest.
                for t in &dir.targets {
                    t.lost.store(true, Ordering::Release);
                }
                if !dir.targets.is_empty() {
                    issue.get_or_insert(e);
                }
            } else {
                for t in &dir.targets {
                    if t.lost.swap(false, Ordering::AcqRel) {
                        t.record(None);
                    }
                }
            }
        }
        self.watcher = Some(watcher);
        self.targets = targets;
        self.repair = repair;
        if let Some(e) = issue {
            return Err(e).context("一部のフォルダーを監視できない。保存場所とアクセス権を確認");
        }
        Ok(())
    }

    pub fn poll_interval(&self) -> Option<std::time::Duration> {
        Some(super::WATCH_INTERVAL)
    }

    pub fn poll_changes(&mut self, _flush: bool) -> Result<Vec<(String, Option<String>)>> {
        // The caller retries configure on error. Healthy watches remain
        // active and their events stay queued until the next poll.
        ensure!(
            !self.repair.swap(false, Ordering::AcqRel),
            "監視中のフォルダーに再接続中"
        );
        let mut changes = Vec::new();
        for t in &self.targets {
            let pending = std::mem::take(&mut *t.pending.lock().unwrap());
            pending.emit(&t.id, &mut changes);
        }
        Ok(changes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::Flag;
    use std::{
        collections::BTreeSet,
        fs, thread,
        time::{Duration, Instant},
    };

    fn watch(id: &str, dir: &Path, file: Option<&str>) -> Location {
        (
            id.to_owned(),
            dir.to_owned(),
            None,
            file.map_or(WatchScope::Tree, |name| WatchScope::File(name.into())),
        )
    }

    fn expect(monitor: &mut FolderMonitor, ids: &[&str]) {
        // Operating systems can split a single save into several notifications.
        let expected: BTreeSet<_> = ids.iter().copied().collect();
        let mut seen = BTreeSet::new();
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut last = Instant::now();
        while Instant::now() < deadline {
            let events = monitor.changed().unwrap();
            assert_eq!(events.len(), events.iter().collect::<BTreeSet<_>>().len());
            if !events.is_empty() {
                last = Instant::now();
                seen.extend(events);
            }
            if seen.len() >= ids.len() && last.elapsed() >= Duration::from_millis(120) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            seen.iter().map(String::as_str).collect::<BTreeSet<_>>(),
            expected
        );
    }

    #[test]
    fn recursive_changes_include_new_subdirectories_but_not_reads() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let mut monitor = FolderMonitor::new().unwrap();
        monitor.configure(&[watch("folder", &root, None)]).unwrap();
        // Exceed the traditional MAX_PATH, with the watch already active
        // before any of the intermediate directories exist.
        let dir = (0..24).fold(root.clone(), |path, i| {
            path.join(format!("作業フォルダー-{i:02}"))
        });
        fs::create_dir_all(&dir).unwrap();
        expect(&mut monitor, &["folder"]);
        let path = dir.join("原稿.md");
        fs::write(&path, b"first").unwrap();
        expect(&mut monitor, &["folder"]);
        fs::read(&path).unwrap();
        fs::read_dir(&dir).unwrap().next().unwrap().unwrap();
        expect(&mut monitor, &[]);
        fs::write(&path, b"again").unwrap();
        expect(&mut monitor, &["folder"]);
        fs::remove_file(&path).unwrap();
        expect(&mut monitor, &["folder"]);
        monitor.configure(&[]).unwrap();
        fs::write(&path, b"stopped").unwrap();
        expect(&mut monitor, &[]);
    }

    #[test]
    fn rules_only_wakes_for_nested_exclusions_and_skips_normal_writes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let nested = root.join("one/two");
        let mut monitor = FolderMonitor::new().unwrap();
        monitor
            .configure(&[("rules".into(), root.into(), None, WatchScope::Rules)])
            .unwrap();
        // A new subtree can contain rules. Observe its creation separately
        // so delayed FSEvents cannot be mistaken for the ordinary file write.
        fs::create_dir_all(&nested).unwrap();
        expect(&mut monitor, &["rules"]);
        fs::write(nested.join("report.txt"), b"ordinary").unwrap();
        expect(&mut monitor, &[]);
        let rule = nested.join(".gitignore");
        fs::write(&rule, "report.txt\n").unwrap();
        expect(&mut monitor, &["rules"]);
        fs::write(nested.join("report.txt"), b"changed").unwrap();
        expect(&mut monitor, &[]);
        fs::remove_file(&rule).unwrap();
        expect(&mut monitor, &["rules"]);
    }

    #[test]
    fn moving_a_directory_with_rules_out_of_a_receiver_wakes_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("receive");
        let subtree = root.join("child");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(subtree.join("nested")).unwrap();
        fs::write(subtree.join("nested/.gitignore"), "*.local\n").unwrap();
        let mut monitor = FolderMonitor::new().unwrap();
        monitor
            .configure(&[("rules".into(), root.clone(), None, WatchScope::Rules)])
            .unwrap();
        fs::rename(&subtree, &outside).unwrap();
        expect(&mut monitor, &["rules"]);
        fs::rename(&outside, &subtree).unwrap();
        expect(&mut monitor, &["rules"]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn delayed_directory_events_only_invalidate_a_replaced_root() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("folder");
        fs::create_dir(&folder).unwrap();
        let target = Arc::new(Target {
            id: "root".into(),
            folder: folder.clone(),
            scope: WatchScope::Tree,
            pending: Mutex::default(),
            lost: AtomicBool::new(false),
            identity: Mutex::new(identity(&folder)),
        });
        let parent = Directory {
            children: vec![target.clone()],
            ..Directory::default()
        };
        let watched = Directory {
            targets: vec![target.clone()],
            ..Directory::default()
        };
        let repair = AtomicBool::new(false);
        let stale = [
            EventKind::Create(CreateKind::Folder),
            EventKind::Remove(RemoveKind::File),
            EventKind::Modify(ModifyKind::Name(RenameMode::Any)),
        ];
        for kind in stale {
            let event = Ok(Event::new(kind).add_path(folder.clone()));
            parent.record(&event, &repair);
            watched.record(&event, &repair);
            assert!(!repair.load(Ordering::Acquire));
            assert!(!target.lost.load(Ordering::Acquire));
        }
        for info in ["root changed", "mount"] {
            let event = Event::new(EventKind::Remove(RemoveKind::Any))
                .set_info(info)
                .add_path(folder.clone());
            watched.record(&Ok(event), &repair);
            assert!(repair.swap(false, Ordering::AcqRel));
            assert!(target.lost.swap(false, Ordering::AcqRel));
        }
        fs::rename(&folder, temp.path().join("old")).unwrap();
        fs::create_dir(&folder).unwrap();
        for kind in stale {
            let event = Ok(Event::new(kind).add_path(folder.clone()));
            parent.record(&event, &repair);
            assert!(repair.swap(false, Ordering::AcqRel));
            assert!(target.lost.swap(false, Ordering::AcqRel));
        }
    }

    #[test]
    fn editor_replacement_and_rename_only_touch_selected_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let a = root.join("原稿.md");
        let b = root.join("Notes.txt");
        let temp = root.join("temp");
        let child = root.join("child");
        fs::create_dir(&child).unwrap();
        fs::write(&a, b"before").unwrap();
        let mut monitor = FolderMonitor::new().unwrap();
        let name = if cfg!(windows) {
            "原稿.MD"
        } else {
            "原稿.md"
        };
        monitor
            .configure(&[
                watch("a", &root, Some(name)),
                watch("b", &root, Some("Notes.txt")),
            ])
            .unwrap();
        fs::write(child.join("原稿.md"), b"unrelated").unwrap();
        fs::write(&temp, b"after").unwrap();
        expect(&mut monitor, &[]);
        fs::rename(&temp, &a).unwrap();
        expect(&mut monitor, &["a"]);
        fs::rename(&a, &b).unwrap();
        expect(&mut monitor, &["a", "b"]);
        fs::write(&b, b"saved").unwrap();
        expect(&mut monitor, &["b"]);
    }

    #[test]
    fn unavailable_root_does_not_block_other_watches_and_retries_when_back() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("mounted");
        let b = tmp.path().join("away");
        fs::create_dir(&a).unwrap();
        let items = [watch("a", &a, None), watch("b", &b, None)];
        let mut monitor = FolderMonitor::new().unwrap();
        assert!(monitor.configure(&items).is_err());
        fs::write(a.join("test"), b"saved").unwrap();
        expect(&mut monitor, &["a"]);
        fs::create_dir(&b).unwrap();
        monitor.configure(&items).unwrap();
        expect(&mut monitor, &["b"]);
        fs::write(b.join("test"), b"saved").unwrap();
        expect(&mut monitor, &["b"]);
    }

    #[test]
    fn folder_replaced_at_the_same_path_is_watched_again() {
        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path().join("folder");
        let old = tmp.path().join("previous");
        fs::create_dir(&folder).unwrap();
        let items = [watch("replace", &folder, None)];
        let mut monitor = FolderMonitor::new().unwrap();
        monitor.configure(&items).unwrap();
        fs::rename(&folder, &old).unwrap();
        let deadline = Instant::now() + Duration::from_secs(4);
        while monitor.changed().is_ok() {
            assert!(Instant::now() < deadline, "missing watch invalidation");
            thread::sleep(Duration::from_millis(10));
        }
        fs::write(&folder, b"wrong kind").unwrap();
        assert!(monitor.configure(&items).is_err());
        fs::remove_file(&folder).unwrap();
        fs::create_dir(&folder).unwrap();
        monitor.configure(&items).unwrap();
        expect(&mut monitor, &["replace"]);
        fs::write(old.join("unrelated"), b"old").unwrap();
        expect(&mut monitor, &[]);
        fs::write(folder.join("tracked"), b"new").unwrap();
        expect(&mut monitor, &["replace"]);
    }

    #[test]
    fn overlapping_folders_and_files_share_watches_without_widening_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let child = root.join("child");
        fs::create_dir(&child).unwrap();
        let mut monitor = FolderMonitor::new().unwrap();
        monitor
            .configure(&[
                watch("all", root, None),
                watch("child", &child, None),
                watch("file", root, Some("readme.md")),
            ])
            .unwrap();
        fs::write(child.join("readme.md"), b"nested").unwrap();
        expect(&mut monitor, &["all", "child"]);
        fs::write(root.join("readme.md"), b"direct").unwrap();
        expect(&mut monitor, &["all", "file"]);
    }

    #[test]
    fn innermost_watch_key_reaches_recursive_ancestors_with_their_own_hints() {
        let root = PathBuf::from("top");
        let middle = root.join("nested");
        let leaf = middle.join("child");
        let mut groups = BTreeMap::<PathBuf, Directory>::new();
        for (id, folder, scope) in [
            ("all", &root, WatchScope::Tree),
            ("direct", &root, WatchScope::File("readme.md".into())),
            ("nested", &middle, WatchScope::Tree),
            ("rules", &middle, WatchScope::Rules),
            ("selected", &leaf, WatchScope::File("readme.md".into())),
        ] {
            groups
                .entry(folder.clone())
                .or_default()
                .targets
                .push(Arc::new(Target {
                    id: id.into(),
                    folder: folder.clone(),
                    scope,
                    pending: Mutex::default(),
                    lost: AtomicBool::new(false),
                    #[cfg(target_os = "macos")]
                    identity: Mutex::default(),
                }));
        }
        let groups: Vec<_> = groups.into_iter().collect();
        let repair = AtomicBool::new(false);
        for file in ["readme.md", ".gitignore"] {
            let event = Event::new(EventKind::Any)
                .add_path(leaf.join(file))
                .set_user_data(2);
            route_event(&groups, &Ok(event), &repair);
        }
        let mut changes = Vec::new();
        for (_, dir) in groups {
            for t in dir.targets {
                std::mem::take(&mut *t.pending.lock().unwrap()).emit(&t.id, &mut changes);
            }
        }
        assert_eq!(
            changes,
            [
                ("all".into(), Some("nested/child/.gitignore".into())),
                ("all".into(), Some("nested/child/readme.md".into())),
                ("nested".into(), Some("child/.gitignore".into())),
                ("nested".into(), Some("child/readme.md".into())),
                ("rules".into(), None),
                ("selected".into(), Some("readme.md".into())),
            ]
        );
        assert!(!repair.load(Ordering::Acquire));
    }

    #[test]
    fn rename_and_ancestor_rule_hints_survive_reconfiguration() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let items = [
            watch("folder", root, None),
            watch("ancestor", root, Some(".gitignore")),
        ];
        let mut monitor = FolderMonitor::new().unwrap();
        monitor.configure(&items).unwrap();
        let dir = Directory {
            targets: monitor.targets.clone(),
            ..Directory::default()
        };
        let rename = Ok(
            Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
                .add_path(root.join("old/原稿.md"))
                .add_path(root.join("new/原稿.md")),
        );
        dir.record(&rename, &monitor.repair);
        dir.record(&rename, &monitor.repair);
        dir.record(
            &Ok(Event::new(EventKind::Any).add_path(root.join(".gitignore"))),
            &monitor.repair,
        );
        monitor.configure(&items).unwrap();
        assert_eq!(
            monitor.changes().unwrap(),
            [
                ("folder".into(), Some(".gitignore".into())),
                ("folder".into(), Some("new/原稿.md".into())),
                ("folder".into(), Some("old/原稿.md".into())),
                ("ancestor".into(), None),
            ]
        );
        assert!(monitor.changes().unwrap().is_empty());
    }

    #[test]
    fn overflow_and_large_bursts_are_bounded_across_reconfiguration() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let items = [
            watch("folder", root, None),
            watch("file", root, Some("selected")),
        ];
        let mut monitor = FolderMonitor::new().unwrap();
        monitor.configure(&items).unwrap();
        let dir = Directory {
            targets: monitor.targets.clone(),
            ..Directory::default()
        };
        let change = Ok(Event::new(EventKind::Any).add_path(root.join("other")));
        for _ in 0..10_000 {
            dir.record(&change, &monitor.repair);
        }
        assert_eq!(
            monitor.changes().unwrap(),
            [("folder".into(), Some("other".into()))]
        );
        assert!(monitor.changed().unwrap().is_empty());
        for i in 0..5000 {
            dir.record(
                &Ok(Event::new(EventKind::Any).add_path(root.join(i.to_string()))),
                &monitor.repair,
            );
        }
        dir.record(&change, &monitor.repair);
        assert_eq!(monitor.changes().unwrap(), [("folder".into(), None)]);
        let overflow = Ok(Event::new(EventKind::Other).set_flag(Flag::Rescan));
        dir.record(&overflow, &monitor.repair);
        assert!(monitor.changes().is_err());
        monitor.configure(&items).unwrap();
        assert_eq!(
            monitor.changes().unwrap(),
            [("folder".into(), None), ("file".into(), None)]
        );
        dir.record(&overflow, &monitor.repair);
        monitor
            .configure(&[watch("file", root, Some("different"))])
            .unwrap();
        assert!(monitor.changed().unwrap().is_empty());
    }
}
