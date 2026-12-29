//! Exercise the document API against an unmodified native peer. Use local
//! descriptors in a private test directory in place of Android provider IPC.

use super::{Fault, Link, MIB, Outcome, Pair, plain};
use anyhow::Result;
use n2k_sync::{
    DocumentStage, DocumentTree, Mode, Options, Summary, sync_documents, sync_documents_selected,
};
use std::{
    fs,
    io::Write,
    net::TcpStream,
    path::PathBuf,
    sync::{Arc, Mutex, atomic::AtomicBool},
};
use tempfile::NamedTempFile;

const URI: &str =
    "content://com.android.externalstorage.documents/tree/primary%3ADocuments%2FNotes";

#[derive(Default, Clone)]
struct Tree {
    root: PathBuf,
    listing: Option<Vec<(String, bool)>>,
    invalid_children: Option<String>,
    visited: Arc<Mutex<Vec<String>>>,
    checked: Arc<Mutex<Vec<String>>>,
    opened: Arc<Mutex<Vec<String>>>,
    dirty_stage: bool,
}

impl Tree {
    fn new(pair: &Pair) -> Result<Self> {
        let root = pair._temp.path().join("documents");
        fs::create_dir(&root)?;
        Ok(Self {
            root,
            ..Self::default()
        })
    }

    fn sync(&self, mut stream: TcpStream, opts: &Options, uri: &str) -> Outcome {
        let mut opts = opts.clone();
        opts.root = uri.into();
        sync_documents(
            &mut stream,
            &opts,
            Arc::new(self.clone()),
            |_| {},
            &AtomicBool::new(false),
        )
    }

    fn run(&self, pair: &Pair) -> Result<Summary> {
        let (host, guest) = pair.run(plain, |s, o| self.sync(s, o, URI));
        let result = guest?;
        assert_eq!(host?.sent_bytes, result.received_bytes);
        Ok(result)
    }
}

fn assert_relative(path: &str) {
    assert!(!path.contains(['\\', ':']));
    assert!(path.split('/').all(|s| !matches!(s, "" | "." | "..")));
}

impl DocumentTree for Tree {
    fn has_gitignore(&self, parent: &str) -> Result<bool> {
        if !parent.is_empty() {
            assert_relative(parent);
        }
        self.checked.lock().unwrap().push(parent.into());
        match fs::symlink_metadata(self.root.join(parent).join(".gitignore")) {
            Ok(meta) => Ok(!meta.is_dir()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    fn entries(&self, parent: &str) -> Result<Vec<(String, bool)>> {
        self.visited.lock().unwrap().push(parent.into());
        if self.invalid_children.as_deref() == Some(parent) {
            return Ok(vec![("COM1".into(), false), ("a/b".into(), false)]);
        }
        if !parent.is_empty() {
            assert_relative(parent);
        } else if let Some(entries) = &self.listing {
            return Ok(entries.clone());
        }
        let mut entries = Vec::new();
        for entry in fs::read_dir(self.root.join(parent))? {
            let entry = entry?;
            entries.push((
                entry.file_name().into_string().unwrap(),
                entry.file_type()?.is_dir(),
            ));
        }
        Ok(entries)
    }

    fn create_dir(&self, path: &str) -> Result<()> {
        assert_relative(path);
        Ok(fs::create_dir(self.root.join(path))?)
    }

    fn open(&self, path: &str) -> Result<fs::File> {
        assert_relative(path);
        self.opened.lock().unwrap().push(path.into());
        Ok(fs::File::open(self.root.join(path))?)
    }

    fn stage(&self, parent: &str) -> Result<Box<dyn DocumentStage>> {
        if !parent.is_empty() {
            assert_relative(parent);
        }
        let mut file = NamedTempFile::new_in(self.root.join(parent))?;
        if self.dirty_stage {
            file.write_all(b"unexpected")?;
        }
        Ok(Box::new(Stage(file)))
    }
}

struct Stage(NamedTempFile);

impl DocumentStage for Stage {
    fn file(&mut self) -> &mut fs::File {
        self.0.as_file_mut()
    }

    fn persist(self: Box<Self>, name: &str, replace: bool) -> Result<()> {
        assert_relative(name);
        assert!(!name.contains('/'));
        let path = self.0.path().with_file_name(name);
        if replace {
            assert!(path.is_file());
            self.0.persist(path).map_err(|e| e.error)?;
        } else {
            self.0.persist_noclobber(path).map_err(|e| e.error)?;
        }
        Ok(())
    }
}

#[test]
fn delta_reads_only_approved_branches_and_never_reopens_an_idle_pinned_file() -> Result<()> {
    use n2k_sync::{Delta, sync_delta};

    let mut pair = Pair::new()?;
    pair.guest.gitignore = true;
    let tree = Tree::new(&pair)?;
    for folder in ["selected", "untouched"] {
        fs::create_dir(tree.root.join(folder))?;
        fs::write(tree.root.join(folder).join("memo"), "original")?;
    }
    fs::write(tree.root.join("single"), "pinned")?;
    tree.run(&pair)?;
    let sync = |selected: Option<&str>, paths: Vec<String>| -> Result<Summary> {
        let (a, b) = pair.run(
            |mut s, o| {
                let request = Delta { full: false, paths };
                sync_delta(
                    &mut s,
                    o,
                    None,
                    selected,
                    &request,
                    |_| {},
                    &AtomicBool::new(false),
                )
                .map(|v| v.0)
            },
            |mut s, o| {
                let mut options = o.clone();
                options.root = URI.into();
                sync_delta(
                    &mut s,
                    &options,
                    Some(Arc::new(tree.clone())),
                    selected,
                    &Delta::default(),
                    |_| {},
                    &AtomicBool::new(false),
                )
                .map(|v| v.0)
            },
        );
        a?;
        b
    };
    tree.visited.lock().unwrap().clear();
    tree.opened.lock().unwrap().clear();
    fs::write(tree.root.join("selected/memo"), "phone")?;
    fs::write(tree.root.join("untouched/memo"), "later")?;
    assert_eq!(sync(None, vec!["selected/memo".into()])?.sent_files, 1);
    assert_eq!(*tree.visited.lock().unwrap(), ["", "selected"]);
    assert!(
        tree.opened
            .lock()
            .unwrap()
            .iter()
            .all(|s| s == "selected/memo")
    );
    assert_eq!(
        fs::read(pair.host.root.join("untouched/memo"))?,
        b"original"
    );
    assert_eq!(sync(Some("single"), vec![])?.skipped_files, 1);
    tree.visited.lock().unwrap().clear();
    tree.opened.lock().unwrap().clear();
    assert_eq!(sync(Some("single"), vec![])?, Summary::default());
    assert!(tree.visited.lock().unwrap().is_empty());
    assert!(tree.opened.lock().unwrap().is_empty());
    fs::write(tree.root.join("single"), "changed")?;
    assert_eq!(sync(Some("single"), vec!["/".into()])?.sent_files, 1);
    assert_eq!(fs::read(pair.host.root.join("single"))?, b"changed");
    Ok(())
}

#[test]
fn gitignore_skips_native_and_document_bodies_and_lists_each_directory_once() -> Result<()> {
    let mut pair = Pair::new()?;
    pair.guest.gitignore = true;
    let mut tree = Tree::new(&pair)?;
    tree.invalid_children = Some("pc-only".into());
    let pc = &pair.host.root;
    fs::write(pc.join(".gitignore"), "pc-only/\nfrom-phone.tmp\n")?;
    fs::create_dir_all(pc.join("notes"))?;
    fs::write(pc.join("notes/pc.tmp"), "do not send")?;
    fs::write(pc.join("notes/letter"), "from PC")?;
    fs::create_dir_all(tree.root.join("notes/cache"))?;
    fs::create_dir_all(tree.root.join("pc-only"))?;
    fs::write(tree.root.join("notes/.gitignore"), "*.tmp\ncache/\n")?;
    fs::write(tree.root.join("notes/cache/state"), "ignore subtree")?;
    fs::write(tree.root.join("from-phone.tmp"), "do not even hash")?;
    fs::write(tree.root.join("notes/doc"), "from phone")?;
    fs::create_dir_all(tree.root.join(".git"))?;
    fs::write(tree.root.join(".git/index"), "private")?;
    let result = tree.run(&pair)?;
    assert_eq!((result.sent_files, result.received_files), (2, 2));
    assert!(!pc.join(".git").exists());
    assert!(!pc.join("from-phone.tmp").exists());
    assert!(!pc.join("notes/cache").exists());
    assert!(!tree.root.join("notes/pc.tmp").exists());
    assert_eq!(fs::read(pc.join("notes/doc"))?, b"from phone");
    assert_eq!(fs::read(tree.root.join("notes/letter"))?, b"from PC");
    assert_eq!(*tree.visited.lock().unwrap(), ["", "notes"]);
    assert_eq!(*tree.checked.lock().unwrap(), [""]);
    assert!(tree.opened.lock().unwrap().iter().all(|s| {
        !s.ends_with(".tmp") && !s.starts_with(".git/") && !s.starts_with("notes/cache/")
    }));
    Ok(())
}

#[test]
fn new_document_rules_can_veto_a_remote_only_child_before_writes() -> Result<()> {
    let mut pair = Pair::new()?;
    pair.host.gitignore = true;
    let tree = Tree::new(&pair)?;
    fs::create_dir(tree.root.join("notes"))?;
    fs::create_dir(tree.root.join("empty"))?;
    fs::create_dir(pair.host.root.join("notes"))?;
    fs::create_dir(pair.host.root.join("remote-only"))?;
    fs::write(pair.host.root.join("remote-only/public"), "visible")?;
    fs::write(pair.host.root.join("notes/secret"), "private")?;
    let rules = tree.root.join("notes/.gitignore");
    let (host, guest) = pair.run(plain, |mut stream, options| {
        let mut options = options.clone();
        options.root = URI.into();
        sync_documents(
            &mut stream,
            &options,
            Arc::new(tree.clone()),
            |p| {
                if p.phase == n2k_sync::Phase::Comparing {
                    fs::write(&rules, ".gitignore\nsecret\n").unwrap();
                }
            },
            &AtomicBool::new(false),
        )
    });
    assert!(guest.unwrap_err().to_string().contains(".gitignore"));
    assert!(host.is_err());
    // No query for an empty child or a directory absent on the local side.
    assert_eq!(*tree.checked.lock().unwrap(), ["", "notes"]);
    assert!(!tree.root.join("remote-only").exists());
    assert!(!tree.root.join("notes/secret").exists());
    assert_eq!(tree.run(&pair)?.received_files, 1);
    assert_eq!(fs::read(tree.root.join("remote-only/public"))?, b"visible");
    assert!(!tree.root.join("notes/secret").exists());
    Ok(())
}

#[test]
fn gitignore_in_a_document_tree_can_veto_a_single_file() -> Result<()> {
    let mut pair = Pair::new()?;
    pair.host.gitignore = true;
    let tree = Tree::new(&pair)?;
    pair.host.root.push("report.txt");
    fs::write(&pair.host.root, "initial")?;
    fs::write(tree.root.join("sibling"), "private")?;
    fs::write(tree.root.join(".gitignore"), "/report.txt\n")?;
    assert_eq!(
        tree.run(&pair)?,
        Summary {
            excluded: true,
            ..Summary::default()
        }
    );
    assert!(!tree.root.join("report.txt").exists());
    assert_eq!(*tree.visited.lock().unwrap(), [""]);
    tree.visited.lock().unwrap().clear();
    fs::write(tree.root.join(".gitignore"), "*.tmp\n")?;
    assert_eq!(tree.run(&pair)?.received_files, 1);
    assert_eq!(fs::read(tree.root.join("report.txt"))?, b"initial");
    assert_eq!(*tree.visited.lock().unwrap(), [""]);
    assert!(tree.opened.lock().unwrap().iter().all(|s| s != "sibling"));
    assert!(!pair.host.root.with_file_name(".gitignore").exists());
    Ok(())
}

#[test]
fn nested_directories_direct_deltas_and_bidirectional_edits() -> Result<()> {
    let mut pair = Pair::new()?;
    let tree = Tree::new(&pair)?;
    fs::create_dir_all(pair.host.root.join("写真/空"))?;
    fs::create_dir(tree.root.join("資料"))?;
    let a = pair.host.root.join("写真/data");
    let b = tree.root.join("写真/data");
    let mut payload = vec![10u8; 3 * MIB];
    fs::write(&a, &payload)?;
    fs::write(tree.root.join("資料/📝.txt"), "メモ")?;
    let first = tree.run(&pair)?;
    assert_eq!(
        (first.sent_files, first.received_files, first.created_dirs),
        (1, 1, 2)
    );
    assert_eq!(
        fs::read_to_string(pair.host.root.join("資料/📝.txt"))?,
        "メモ"
    );
    assert!(tree.root.join("写真/空").is_dir());
    assert_eq!(fs::read(&b)?, payload);
    assert_eq!(tree.run(&pair)?.skipped_files, 2);
    payload[MIB] = 42;
    fs::write(&a, &payload)?;
    let delta = tree.run(&pair)?;
    assert_eq!(
        (delta.received_bytes, delta.reused_bytes),
        (MIB as u64, (2 * MIB) as u64)
    );
    assert_eq!(fs::read(&b)?, payload);
    payload[2 * MIB] = 24;
    fs::write(&b, &payload)?;
    assert_eq!(tree.run(&pair)?.sent_bytes, MIB as u64);
    assert_eq!(fs::read(&a)?, payload);

    pair.mode(Mode::HostToGuest);
    fs::write(&b, "独自編集")?;
    let copy = tree.run(&pair)?.conflict_paths.remove(0);
    assert_eq!(fs::read_to_string(tree.root.join(&copy))?, "独自編集");
    assert!(!pair.host.root.join(copy).exists());
    assert_eq!(fs::read(&b)?, payload);
    assert_eq!(fs::read_dir(&pair.guest.root)?.count(), 0);
    assert_eq!(fs::read_dir(&pair.guest.state_dir)?.count(), 1);
    Ok(())
}

#[test]
fn single_file_checks_exact_names_and_never_reads_siblings() -> Result<()> {
    let mut pair = Pair::new()?;
    let mut tree = Tree::new(&pair)?;
    fs::write(tree.root.join("secret"), "private")?;
    pair.host.root.push("note.txt");
    fs::write(&pair.host.root, "hello")?;
    for listing in [
        vec![("NOTE.txt".into(), false)],
        vec![("note.txt".into(), true)],
        vec![("note.txt".into(), false); 2],
    ] {
        tree.listing = Some(listing);
        assert!(tree.run(&pair).is_err());
    }
    assert!(tree.opened.lock().unwrap().is_empty());
    tree.listing = None;
    assert_eq!(tree.run(&pair)?.received_files, 1);
    let local = tree.root.join("note.txt");
    assert_eq!(fs::read(&local)?, b"hello");
    fs::write(&local, "world")?;
    assert_eq!(tree.run(&pair)?.sent_files, 1);
    assert_eq!(fs::read(&pair.host.root)?, b"world");
    assert!(tree.opened.lock().unwrap().iter().all(|s| s == "note.txt"));
    // A previously preserved conflict copy is checked before reuse.
    for edit in ["first", "second"] {
        fs::write(&pair.host.root, edit)?;
        fs::write(&local, "other")?;
        let copy = tree.run(&pair)?.conflict_paths.remove(0);
        assert_eq!(fs::read(tree.root.join(copy))?, b"other");
        assert_eq!(fs::read_to_string(&local)?, edit);
    }
    assert_eq!(fs::read(tree.root.join("secret"))?, b"private");
    assert!(!pair.host.root.with_file_name("secret").exists());
    Ok(())
}

#[test]
fn pinned_document_in_a_granted_folder_limits_both_directory_peers() -> Result<()> {
    let pair = Pair::new()?;
    let tree = Tree::new(&pair)?;
    let send = |mut stream: TcpStream, options: &Options, name: &str| {
        let mut options = options.clone();
        options.root = URI.into();
        sync_documents_selected(
            &mut stream,
            &options,
            Arc::new(tree.clone()),
            Some(name),
            |_| {},
            &AtomicBool::new(false),
        )
    };
    let name = "note.txt";
    fs::write(pair.host.root.join("private"), "PC only")?;
    fs::write(tree.root.join("other"), "phone only")?;
    fs::create_dir(tree.root.join("folder"))?;
    fs::write(tree.root.join(name), "from phone")?;
    let (host, guest) = pair.run(plain, |s, o| send(s, o, name));
    assert_eq!(host?.received_files, 1);
    assert_eq!(guest?.sent_files, 1);
    assert_eq!(fs::read(pair.host.root.join(name))?, b"from phone");
    fs::write(pair.host.root.join(name), "from PC")?;
    let (host, guest) = pair.run(plain, |s, o| send(s, o, name));
    assert_eq!(host?.sent_files, 1);
    assert_eq!(guest?.conflicts, 0);
    assert_eq!(fs::read(tree.root.join(name))?, b"from PC");
    for bad in ["folder", "folder/note.txt", "..", "content://example"] {
        let (host, guest) = pair.run(plain, |s, o| send(s, o, bad));
        assert!(host.is_err() && guest.is_err());
    }
    assert!(tree.opened.lock().unwrap().iter().all(|s| s == name));
    assert!(!pair.host.root.join("folder").exists());
    assert!(!pair.host.root.join("other").exists());
    assert!(!tree.root.join("private").exists());
    Ok(())
}

#[test]
fn opaque_tree_identity_separates_history_from_other_grants() -> Result<()> {
    let pair = Pair::new()?;
    let tree = Tree::new(&pair)?;
    let local = tree.root.join("item");
    fs::write(pair.host.root.join("item"), "pc")?;
    tree.run(&pair)?;
    fs::write(&local, "other grant")?;
    let (host, guest) = pair.run(plain, |s, o| tree.sync(s, o, &format!("{URI}-2")));
    assert_eq!(host?.conflicts, 1);
    let copy = guest?.conflict_paths.remove(0);
    for root in [&pair.host.root, &tree.root] {
        assert_eq!(fs::read(root.join(&copy))?, b"other grant");
        assert_eq!(fs::read(root.join("item"))?, b"pc");
    }
    for uri in [
        "",
        "content://",
        "file:///mnt/test",
        "content://host/tree/x\n",
    ] {
        let (host, guest) = pair.run(plain, |s, o| tree.sync(s, o, uri));
        assert!(host.is_err());
        assert!(guest.unwrap_err().to_string().contains("URI"));
    }
    Ok(())
}

#[test]
fn refuses_unsafe_provider_names_duplicates_and_nonempty_stages() -> Result<()> {
    let pair = Pair::new()?;
    let mut tree = Tree::new(&pair)?;
    fs::write(pair.host.root.join("payload"), "incoming")?;
    for name in [
        "",
        "..",
        "safe/subdir",
        "/root",
        "..\\outside",
        "COM1",
        "x.",
    ] {
        tree.listing = Some(vec![(name.into(), false)]);
        assert!(tree.run(&pair).is_err());
    }
    assert!(tree.opened.lock().unwrap().is_empty());
    fs::write(tree.root.join("entry"), "local")?;
    tree.listing = Some(vec![("entry".into(), false); 2]);
    assert!(tree.run(&pair).is_err());
    assert!(tree.opened.lock().unwrap().is_empty());
    assert!(!pair.host.root.join("entry").exists());
    tree.listing = None;
    tree.dirty_stage = true;
    let failure = tree.run(&pair).unwrap_err();
    assert!(format!("{failure:#}").contains("空の一時ファイル"));
    assert!(!tree.root.join("payload").exists());
    assert_eq!(fs::read_dir(&tree.root)?.count(), 1);
    Ok(())
}

#[test]
fn interrupted_updates_discard_staging_and_keep_previous_version() -> Result<()> {
    let pair = Pair::new()?;
    let tree = Tree::new(&pair)?;
    let source = pair.host.root.join("payload");
    let target = tree.root.join("payload");
    fs::write(&source, "original")?;
    tree.run(&pair)?;
    fs::write(&source, vec![42; MIB * 3])?;
    for fault in [Fault::Disconnect, Fault::Corrupt] {
        let (host, guest) = pair.run(
            move |s, o| {
                n2k_sync::sync(&mut Link::new(s, fault), o, |_| {}, &AtomicBool::new(false))
            },
            |s, o| tree.sync(s, o, URI),
        );
        assert!(host.is_err() && guest.is_err());
        assert_eq!(fs::read(&target)?, b"original");
        assert_eq!(fs::read_dir(&tree.root)?.count(), 1);
    }
    assert_eq!(tree.run(&pair)?.conflicts, 0);
    assert_eq!(fs::read(&target)?, fs::read(&source)?);
    Ok(())
}
