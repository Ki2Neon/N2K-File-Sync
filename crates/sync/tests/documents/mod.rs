//! Exercise the document API against an unmodified native peer. Use local
//! descriptors in a private test directory in place of Android provider IPC.

use super::{Fault, Link, MIB, Outcome, Pair, plain};
use anyhow::Result;
use n2k_sync::{
    DocumentStage, DocumentTree, Mode, Options, Policy, Summary, sync, sync_documents,
    sync_documents_selected, validate_document_file,
};
use std::{
    fs,
    io::{self, Read, Write},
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

    // Observe both directions above the authenticated transport. A raw
    // filesystem listing is never itself evidence of what went on the wire.
    fn capture(&self, pair: &Pair, selected: Option<&str>) -> Result<(Trace, Trace)> {
        let mut native = Trace::default();
        let mut documents = Trace::default();
        let cancel = AtomicBool::new(false);
        let (host, guest) = pair.run(
            |s, o| sync(&mut Recorder(s, &mut native.0), o, |_| {}, &cancel),
            |s, o| {
                let mut opts = o.clone();
                opts.root = URI.into();
                sync_documents_selected(
                    &mut Recorder(s, &mut documents.0),
                    &opts,
                    Arc::new(self.clone()),
                    selected,
                    |_| {},
                    &cancel,
                )
            },
        );
        host?;
        guest?;
        for sent in [&native, &documents] {
            assert!(!sent.contains(URI.as_bytes()));
            assert!(!sent.contains(self.root.as_os_str().as_encoded_bytes()));
            assert!(!sent.contains(pair.host.root.as_os_str().as_encoded_bytes()));
        }
        Ok((native, documents))
    }
}

#[derive(Default)]
struct Trace(Vec<u8>);

impl Trace {
    fn contains(&self, bytes: &[u8]) -> bool {
        self.0.windows(bytes.len()).any(|part| part == bytes)
    }

    fn name(&self, name: &str) -> bool {
        let mut encoded = (name.len() as u16).to_le_bytes().to_vec();
        encoded.extend_from_slice(name.as_bytes());
        self.contains(&encoded)
    }
}

struct Recorder<'a>(TcpStream, &'a mut Vec<u8>);

impl Read for Recorder<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.0.read(bytes)
    }
}

impl Write for Recorder<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = self.0.write(bytes)?;
        self.1.extend_from_slice(&bytes[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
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
        let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
        assert!(
            self.visited.lock().unwrap().iter().any(|p| p == parent),
            "open before SAF enumeration: {path}"
        );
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
fn inventory_uses_one_provider_listing_per_directory_even_with_rules() -> Result<()> {
    let mut pair = Pair::new()?;
    let tree = Tree::new(&pair)?;
    fs::create_dir(tree.root.join("sub"))?;
    fs::write(tree.root.join(".gitignore"), "*.tmp\n")?;
    fs::write(tree.root.join("sub/hide.tmp"), "ignored")?;
    fs::write(tree.root.join("sub/keep"), "keep")?;
    pair.guest.gitignore = true;
    pair.guest.root = URI.into();
    let mut inventory =
        n2k_sync::inventory::Inventory::open(&pair.guest, Some(Arc::new(tree.clone())), None)?;
    let mut got = Vec::new();
    inventory.walk(|rows| {
        got.extend(rows.iter().map(|row| row.path.clone()));
        Ok(())
    })?;
    assert!(got.iter().any(|p| p == "sub/keep"));
    assert!(!got.iter().any(|p| p == "sub/hide.tmp"));
    assert_eq!(*tree.visited.lock().unwrap(), ["", "sub"]);
    assert_eq!(*tree.opened.lock().unwrap(), [".gitignore"]);
    Ok(())
}

#[test]
fn one_way_provider_receipt_uses_a_read_handle_after_publish() -> Result<()> {
    use n2k_sync::{Delta, sync_delta};
    let mut pair = Pair::new()?;
    pair.mode(Mode::HostToGuest);
    let tree = Tree::new(&pair)?;
    fs::write(pair.host.root.join("note"), "text")?;
    fs::write(pair.host.root.join("other"), "two")?;
    let cancel = AtomicBool::new(false);
    let delta = Delta::default();
    let (a, b) = pair.run(
        |mut stream, opts| {
            sync_delta(&mut stream, opts, None, None, &delta, |_| {}, &cancel).map(|v| v.0)
        },
        |mut stream, opts| {
            let mut opts = opts.clone();
            opts.root = URI.into();
            let (stats, report) = sync_delta(
                &mut stream,
                &opts,
                Some(Arc::new(tree.clone())),
                None,
                &delta,
                |_| {},
                &cancel,
            )?;
            assert_eq!(report.created_files, ["note", "other"]);
            assert_eq!(report.published_versions.len(), 2);
            assert_ne!(
                report.published_versions["note"],
                report.published_versions["other"]
            );
            assert_eq!(*tree.opened.lock().unwrap(), ["note", "other"]);
            Ok(stats)
        },
    );
    assert_eq!(a?.sent_files, 2);
    assert_eq!(b?.received_files, 2);
    Ok(())
}

#[test]
fn sparse_window_enumerates_the_receiver_without_opening_unchanged_documents() -> Result<()> {
    use n2k_sync::{Delta, OneWay, WindowBaseline, inventory, sync_windowed};
    let mut pair = Pair::new()?;
    let tree = Tree::new(&pair)?;
    pair.mode(Mode::HostToGuest);
    pair.policy(
        Policy {
            source_is_host: true,
            exclude_git: false,
            prefer_source: true,
        },
        false,
    );
    for endpoint in [&mut pair.host, &mut pair.guest] {
        endpoint.one_way = Some(OneWay {
            mirror_deletes: true,
            ..OneWay::default()
        });
    }
    let mut old = WindowBaseline::default();
    for name in ["quiet", "hinted"] {
        let path = pair.host.root.join(name);
        fs::write(&path, b"photo")?;
        let md = fs::metadata(path)?;
        old.selected.insert(
            name.into(),
            (md.len(), inventory::nanos(md.modified()?).unwrap()),
        );
    }
    tree.run(&pair)?;
    for hints in [Vec::<String>::new(), vec!["hinted".into()]] {
        tree.opened.lock().unwrap().clear();
        tree.visited.lock().unwrap().clear();
        let compare = |mut stream: TcpStream, opts: &Options| {
            let mut opts = opts.clone();
            let documents = (!opts.is_host).then(|| {
                opts.root = URI.into();
                Arc::new(tree.clone()) as Arc<dyn DocumentTree>
            });
            let request = Delta {
                full: false,
                paths: if opts.is_host {
                    hints.clone()
                } else {
                    Vec::new()
                },
            };
            let (summary, report) = sync_windowed(
                &mut stream,
                &opts,
                documents,
                None,
                &request,
                |_| {},
                &AtomicBool::new(false),
                None,
                opts.is_host,
                &|| Ok(Some(old.clone())),
            )?;
            assert!(!report.full && report.complete_window());
            assert_eq!(report.checked, hints);
            assert_eq!(report.receiver_existing.unwrap(), ["hinted", "quiet"]);
            Ok(summary)
        };
        let (a, b) = pair.run(compare, compare);
        assert_eq!(a?.sent_files, 0);
        assert_eq!(b?.received_files, 0);
        assert!(!tree.visited.lock().unwrap().is_empty());
        assert_eq!(*tree.opened.lock().unwrap(), hints);
    }
    Ok(())
}

#[test]
fn one_way_document_sender_selects_before_hashing_and_checks_granted_paths() -> Result<()> {
    let mut pair = Pair::new()?;
    let tree = Tree::new(&pair)?;
    pair.mode(Mode::GuestToHost);
    pair.policy(
        Policy {
            source_is_host: false,
            exclude_git: true,
            prefer_source: true,
        },
        true,
    );
    for endpoint in [&mut pair.host, &mut pair.guest] {
        endpoint.one_way = Some(n2k_sync::OneWay {
            days: Some(1),
            max_bytes: Some(5),
            mirror_deletes: true,
        });
    }
    fs::create_dir(tree.root.join("photos"))?;
    fs::write(tree.root.join("photos/today"), b"today")?;
    fs::write(tree.root.join("photos/old"), b"old")?;
    fs::File::options()
        .write(true)
        .open(tree.root.join("photos/old"))?
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 86_400))?;
    fs::write(tree.root.join(".gitignore"), b".gitignore\nprivate\n")?;
    fs::write(tree.root.join("private"), b"private")?;
    fs::write(pair.host.root.join("private"), b"retained")?;
    let result = tree.run(&pair)?;
    assert_eq!(result.sent_files, 1);
    assert_eq!(fs::read(pair.host.root.join("photos/today"))?, b"today");
    assert!(!pair.host.root.join("photos/old").exists());
    assert!(!tree.opened.lock().unwrap().iter().any(|p| p == "private"));
    assert_eq!(fs::read(pair.host.root.join("private"))?, b"retained");
    Ok(())
}

#[test]
fn document_destination_check_rejects_ambiguous_or_unreadable_children() -> Result<()> {
    let pair = Pair::new()?;
    let mut tree = Tree::new(&pair)?;
    let check = |tree: &Tree, name: &str| validate_document_file(Arc::new(tree.clone()), name);
    assert!(check(&tree, "../child").is_err());
    assert!(tree.visited.lock().unwrap().is_empty());
    let file = tree.root.join("note.txt");
    check(&tree, "note.txt")?;
    assert!(!file.exists());
    fs::write(&file, "original")?;
    fs::write(tree.root.join("sibling"), "private")?;
    fs::create_dir(tree.root.join("folder"))?;
    check(&tree, "note.txt")?;
    assert!(check(&tree, "folder").is_err());
    assert!(check(&tree, "NOTE.txt").is_err());
    tree.listing = Some(vec![("note.txt".into(), false), ("Note.txt".into(), false)]);
    assert!(check(&tree, "note.txt").is_err());
    assert_eq!(*tree.opened.lock().unwrap(), ["note.txt"]);
    tree.listing = Some(vec![("unavailable".into(), false)]);
    assert!(check(&tree, "unavailable").is_err());
    assert_eq!(*tree.opened.lock().unwrap(), ["note.txt", "unavailable"]);
    assert!(tree.visited.lock().unwrap().iter().all(String::is_empty));
    assert_eq!(fs::read(file)?, b"original");
    assert_eq!(fs::read_dir(tree.root)?.count(), 3);
    Ok(())
}

#[test]
fn git_only_filter_skips_metadata_on_document_source_without_reading_ignore_rules() -> Result<()> {
    let mut pair = Pair::new()?;
    pair.policy(
        Policy {
            source_is_host: false,
            exclude_git: true,
            prefer_source: true,
        },
        false,
    );
    let mut tree = Tree::new(&pair)?;
    tree.invalid_children = Some(".git".into());
    fs::create_dir(tree.root.join(".git"))?;
    fs::write(tree.root.join(".git/config"), "skip")?;
    fs::write(tree.root.join(".gitignore"), [0xff])?;
    fs::write(tree.root.join("note"), "from phone")?;
    let result = tree.run(&pair)?;
    assert_eq!((result.sent_files, result.received_files), (2, 0));
    assert_eq!(fs::read(pair.host.root.join("note"))?, b"from phone");
    assert_eq!(fs::read(pair.host.root.join(".gitignore"))?, [0xff]);
    assert!(!pair.host.root.join(".git").exists());
    assert!(tree.checked.lock().unwrap().is_empty());
    assert_eq!(*tree.visited.lock().unwrap(), [""]);
    Ok(())
}

#[test]
fn document_rule_winner_is_used_before_overwriting_the_other_version() -> Result<()> {
    for source_is_host in [true, false] {
        let mut pair = Pair::new()?;
        pair.policy(
            Policy {
                source_is_host,
                exclude_git: false,
                prefer_source: true,
            },
            true,
        );
        let tree = Tree::new(&pair)?;
        let (winner, other) = if source_is_host {
            (&pair.host.root, &tree.root)
        } else {
            (&tree.root, &pair.host.root)
        };
        for root in [winner, other] {
            fs::create_dir(root.join("nested"))?;
        }
        fs::write(winner.join(".gitignore"), "*.tmp\n")?;
        fs::write(other.join(".gitignore"), [0xff])?;
        fs::write(other.join("nested/.gitignore"), "!reinclude.tmp\n")?;
        fs::write(winner.join("nested/reinclude.tmp"), "permitted")?;
        fs::write(other.join("nested/private.tmp"), "blocked")?;
        let result = tree.run(&pair)?;
        assert_eq!(result.conflicts, 1);
        assert_eq!(fs::read(other.join("nested/reinclude.tmp"))?, b"permitted");
        assert!(!winner.join("nested/private.tmp").exists());
        for root in [winner, other] {
            assert_eq!(fs::read(root.join(".gitignore"))?, b"*.tmp\n");
            assert_eq!(fs::read(root.join(&result.conflict_paths[0]))?, [0xff]);
        }
        assert_eq!(*tree.visited.lock().unwrap(), ["", "nested"]);
    }
    Ok(())
}

#[test]
fn document_roles_and_git_options_bound_the_names_and_contents_sent_to_the_peer() -> Result<()> {
    for source_is_host in [false, true] {
        for exclude_git in [false, true] {
            for gitignore in [false, true] {
                let mut pair = Pair::new()?;
                pair.policy(
                    Policy {
                        source_is_host,
                        exclude_git,
                        prefer_source: true,
                    },
                    gitignore,
                );
                let tree = Tree::new(&pair)?;
                let (source, dest) = if source_is_host {
                    (&pair.host.root, &tree.root)
                } else {
                    (&tree.root, &pair.host.root)
                };
                fs::create_dir(source.join(".git"))?;
                fs::write(source.join(".git/head"), "source metadata")?;
                fs::create_dir(dest.join(".git"))?;
                fs::write(dest.join(".git/index"), "recipient metadata")?;
                fs::write(source.join(".gitignore"), "*.tmp\n*.hidden/\n")?;
                fs::write(source.join("source.tmp"), "private source body")?;
                fs::write(dest.join("receiver.tmp"), "private destination body")?;
                fs::create_dir(dest.join("stash.hidden"))?;
                fs::write(dest.join("stash.hidden/pin"), "hidden body")?;
                fs::write(source.join("shared.txt"), "public note")?;

                let (pc, mobile) = tree.capture(&pair, None)?;
                let (sent, returned) = if source_is_host {
                    (pc, mobile)
                } else {
                    (mobile, pc)
                };
                assert!(sent.name("shared.txt") && sent.contains(b"public note"));
                for trace in [&sent, &returned] {
                    assert_eq!(trace.name(".git"), !exclude_git);
                }
                assert_eq!(sent.name(".git/head"), !exclude_git);
                assert_eq!(returned.name(".git/index"), !exclude_git);
                assert_eq!(sent.contains(b"source metadata"), !exclude_git);
                assert_eq!(returned.contains(b"recipient metadata"), !exclude_git);
                assert_eq!(dest.join(".git/head").exists(), !exclude_git);
                assert_eq!(source.join(".git/index").exists(), !exclude_git);
                assert_eq!(sent.name("source.tmp"), !gitignore);
                assert_eq!(sent.contains(b"private source body"), !gitignore);
                // The receiver presents immediate candidate names. A veto by
                // the source prevents opening files or listing any descendants.
                assert!(returned.name("receiver.tmp") && returned.name("stash.hidden"));
                assert_eq!(returned.contains(b"private destination body"), !gitignore);
                assert_eq!(returned.name("stash.hidden/pin"), !gitignore);
                assert_eq!(returned.contains(b"hidden body"), !gitignore);
                assert_eq!(
                    tree.visited.lock().unwrap().iter().any(|s| s == ".git"),
                    !exclude_git
                );
            }
        }
    }
    Ok(())
}

#[test]
fn pinned_document_never_announces_siblings_or_rule_paths() -> Result<()> {
    let mut pair = Pair::new()?;
    pair.policy(
        Policy {
            source_is_host: false,
            exclude_git: true,
            prefer_source: true,
        },
        true,
    );
    let tree = Tree::new(&pair)?;
    for root in [&tree.root, &pair.host.root] {
        fs::write(root.join("sibling.txt"), "unselected sibling")?;
        fs::write(root.join(".gitignore"), "unrelated pattern")?;
    }
    fs::write(tree.root.join("one.txt"), "selected text")?;
    let (native, documents) = tree.capture(&pair, Some("one.txt"))?;
    assert!(documents.name("one.txt") && documents.contains(b"selected text"));
    for trace in [&native, &documents] {
        assert!(!trace.name("sibling.txt"));
        assert!(!trace.name(".gitignore"));
        assert!(!trace.contains(b"unselected sibling"));
        assert!(!trace.contains(b"unrelated pattern"));
    }
    assert_eq!(fs::read(pair.host.root.join("one.txt"))?, b"selected text");
    Ok(())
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
    let first = sync(Some("single"), vec![])?;
    assert_eq!(first.skipped_files, 1);
    tree.visited.lock().unwrap().clear();
    tree.opened.lock().unwrap().clear();
    assert_eq!(
        sync(Some("single"), vec![])?,
        Summary {
            peer_root: first.peer_root,
            ..Summary::default()
        }
    );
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
    super::expect_excluded(&tree.run(&pair)?);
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
