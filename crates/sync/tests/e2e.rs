use std::{
    cell::{Cell, RefCell},
    fs,
    io::{self, Read, Seek, SeekFrom, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use n2k_sync::{
    Mode, Options, Phase, Progress, Summary, sync, sync_selected, validate_destination_file,
};

mod archive;
mod delta;
mod documents;
mod fast;
mod gitignore;
mod one_way;
mod policy;

const MIB: usize = 1024 * 1024;
type Outcome = Result<Summary>;

struct Pair {
    _temp: tempfile::TempDir,
    _shared: Option<tempfile::TempDir>,
    host: Options,
    guest: Options,
}

impl Pair {
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        // Android shared storage is a separate mount. Keep private history
        // on the app-data filesystem during a shared-storage test.
        let shared = std::env::var_os("N2K_TEST_DATA_DIR")
            .map(tempfile::tempdir_in)
            .transpose()?;
        let side = |name: &str, is_host: bool| -> Result<Options> {
            let root = shared.as_ref().unwrap_or(&temp).path().join(name);
            fs::create_dir(&root)?;
            Ok(Options {
                root,
                state_dir: temp.path().join(format!("state-{name}")),
                peer_id: if is_host {
                    "android".into()
                } else {
                    "pc".into()
                },
                mode: Mode::Both,
                is_host,
                gitignore: false,
                policy: None,
                one_way: None,
                relay: None,
            })
        };
        Ok(Self {
            host: side("host", true)?,
            guest: side("guest", false)?,
            _temp: temp,
            _shared: shared,
        })
    }

    fn run(
        &self,
        a: impl FnOnce(TcpStream, &Options) -> Outcome + Send,
        b: impl FnOnce(TcpStream, &Options) -> Outcome,
    ) -> (Outcome, Outcome) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let guest = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (host, _) = listener.accept().unwrap();
        for stream in [&host, &guest] {
            stream.set_nodelay(true).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(20)))
                .unwrap();
        }
        thread::scope(|scope| {
            let sender = scope.spawn(move || a(host, &self.host));
            let receiver = b(guest, &self.guest);
            (sender.join().unwrap(), receiver)
        })
    }

    fn good(&self) -> Result<(Summary, Summary)> {
        let (a, b) = self.run(plain, plain);
        let (a, b) = match (a, b) {
            (Ok(a), Ok(b)) => (a, b),
            (a, b) => anyhow::bail!("host {a:?}, guest {b:?}"),
        };
        assert_eq!(a.sent_bytes, b.received_bytes);
        assert_eq!(a.received_bytes, b.sent_bytes);
        assert_eq!(a.sent_files, b.received_files);
        assert_eq!(a.received_files, b.sent_files);
        assert_eq!(a.conflicts, b.conflicts);
        assert_eq!(a.reused_bytes, b.reused_bytes);
        Ok((a, b))
    }

    fn mode(&mut self, mode: Mode) {
        self.host.mode = mode;
        self.guest.mode = mode;
    }
}

fn expect_excluded(result: &Summary) {
    assert_eq!(
        result,
        &Summary {
            peer_root: result.peer_root,
            excluded: true,
            ..Summary::default()
        }
    );
}

fn plain(mut stream: TcpStream, options: &Options) -> Outcome {
    let events = RefCell::new(Vec::<Progress>::new());
    let result = sync(
        &mut stream,
        options,
        |event| events.borrow_mut().push(event),
        &AtomicBool::new(false),
    )?;
    let events = events.into_inner();
    assert_eq!(events.first().unwrap().phase, Phase::Scanning);
    let last = events.last().unwrap();
    assert_eq!(last.phase, Phase::Finishing);
    assert_eq!(
        last.completed_files,
        result.sent_files + result.received_files
    );
    assert_eq!(last.completed_files, last.total_files);
    assert_eq!(
        last.transferred_bytes,
        result.sent_bytes + result.received_bytes
    );
    assert_eq!(last.transferred_bytes, last.total_bytes);
    Ok(result)
}

fn selected(mut stream: TcpStream, options: &Options, name: &str) -> Outcome {
    sync_selected(
        &mut stream,
        options,
        Some(name),
        |_| {},
        &AtomicBool::new(false),
    )
}

fn expect_clean(path: &Path) -> Result<()> {
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        assert!(
            !entry
                .file_name()
                .to_string_lossy()
                .starts_with(".n2k-stage-")
        );
    }
    Ok(())
}

#[test]
fn recursive_unicode_empty_directories_and_no_delete() -> Result<()> {
    let pair = Pair::new()?;
    let a = &pair.host.root;
    let b = &pair.guest.root;
    fs::create_dir_all(a.join("写真/空/2025"))?;
    fs::create_dir_all(b.join("資料"))?;
    fs::write(a.join("写真/風景.jpg"), b"abc")?;
    fs::write(b.join("資料/📄.txt"), b"hello")?;
    fs::write(a.join("empty"), [])?;
    let (first, second) = pair.good()?;
    assert_eq!((first.sent_files, first.sent_bytes), (2, 3));
    assert_eq!((second.sent_files, second.sent_bytes), (1, 5));
    assert_eq!((first.created_dirs, second.created_dirs), (1, 3));
    assert!(b.join("写真/空/2025").is_dir());
    assert_eq!(fs::read(a.join("資料/📄.txt"))?, b"hello");
    assert_eq!(fs::read(b.join("写真/風景.jpg"))?, b"abc");
    assert_eq!(fs::metadata(b.join("empty"))?.len(), 0);
    let (again, _) = pair.good()?;
    assert_eq!(again.skipped_files, 3);
    assert_eq!(again.sent_bytes + again.received_bytes, 0);
    fs::remove_file(a.join("写真/風景.jpg"))?;
    assert_eq!(pair.good()?.0.received_files, 1);
    assert_eq!(fs::read(a.join("写真/風景.jpg"))?, b"abc");
    Ok(())
}

#[test]
fn divergent_versions_survive_first_sync_and_later_concurrent_edits() -> Result<()> {
    let pair = Pair::new()?;
    let a = pair.host.root.join("note.txt");
    let b = pair.guest.root.join("note.txt");
    fs::write(&a, "pc")?;
    fs::write(&b, "android")?;
    let (result, _) = pair.good()?;
    assert_eq!(result.conflicts, 1);
    let initial = &result.conflict_paths[0];
    for root in [&pair.host.root, &pair.guest.root] {
        assert_eq!(fs::read(root.join("note.txt"))?, b"pc");
        assert_eq!(fs::read(root.join(initial))?, b"android");
    }
    let (again, _) = pair.good()?;
    assert_eq!((again.skipped_files, again.conflicts), (2, 0));
    fs::write(&b, "guest only")?;
    let (reverse, _) = pair.good()?;
    assert_eq!((reverse.received_files, reverse.conflicts), (1, 0));
    assert_eq!(fs::read(&a)?, b"guest only");
    fs::write(&a, "pc again")?;
    fs::write(&b, "android")?;
    let (both, _) = pair.good()?;
    assert_eq!(both.conflicts, 1);
    let next = &both.conflict_paths[0];
    assert_ne!(initial, next);
    for root in [&pair.host.root, &pair.guest.root] {
        assert_eq!(fs::read(root.join("note.txt"))?, b"pc again");
        assert_eq!(fs::read(root.join(initial))?, b"android");
        assert_eq!(fs::read(root.join(next))?, b"android");
    }
    assert_eq!(pair.good()?.0.skipped_files, 3);
    Ok(())
}

#[test]
fn one_way_protects_local_changes_and_does_not_propagate_extras() -> Result<()> {
    let mut pair = Pair::new()?;
    pair.mode(Mode::HostToGuest);
    let a = pair.host.root.join("work");
    let b = pair.guest.root.join("work");
    fs::write(&a, "v1")?;
    fs::write(pair.guest.root.join("unrelated"), "keep")?;
    pair.good()?;
    assert!(!pair.host.root.join("unrelated").exists());
    fs::write(&a, "v2")?;
    assert_eq!(pair.good()?.0.conflicts, 0);
    fs::write(&b, "private")?;
    let (_, changed) = pair.good()?;
    assert_eq!(changed.conflicts, 1);
    assert_eq!(fs::read(&b)?, b"v2");
    assert_eq!(
        fs::read(pair.guest.root.join(&changed.conflict_paths[0]))?,
        b"private"
    );
    assert!(!pair.host.root.join(&changed.conflict_paths[0]).exists());
    pair.mode(Mode::GuestToHost);
    fs::write(&b, "v3")?;
    assert_eq!(pair.good()?.0.conflicts, 0);
    assert_eq!(fs::read(&a)?, b"v3");
    Ok(())
}

#[test]
fn single_file_limits_both_peers_and_rejects_disagreement() -> Result<()> {
    let mut pair = Pair::new()?;
    fs::write(pair.host.root.join("unselected"), "secret")?;
    fs::write(pair.guest.root.join("ignored"), "ignore")?;
    pair.host.root.push("only.txt");
    fs::write(&pair.host.root, "A")?;
    pair.good()?;
    assert_eq!(fs::read(pair.guest.root.join("only.txt"))?, b"A");
    assert!(!pair.guest.root.join("unselected").exists());
    assert!(!pair.host.root.parent().unwrap().join("ignored").exists());
    fs::write(pair.guest.root.join("only.txt"), "B")?;
    assert_eq!(pair.good()?.0.received_files, 1);
    assert_eq!(fs::read(&pair.host.root)?, b"B");
    pair.guest.root.push("only.txt");
    assert_eq!(pair.good()?.0.skipped_files, 1);
    pair.guest.root.set_file_name("ignored");
    let (a, b) = pair.run(plain, plain);
    assert!(a.unwrap_err().to_string().contains("ファイル名"));
    assert!(b.unwrap_err().to_string().contains("ファイル名"));
    assert_eq!(fs::read(&pair.guest.root)?, b"ignore");
    Ok(())
}

#[test]
fn a_single_file_stays_selected_when_relayed_to_a_folder_on_another_pc() -> Result<()> {
    let name = "設計図.txt";
    let mut first = Pair::new()?;
    first.host.root.push(name);
    fs::write(&first.host.root, "A")?;
    let phone = &first.guest.root;
    fs::write(phone.join("private"), "phone only")?;
    let (a, mobile) = first.run(plain, |s, o| selected(s, o, name));
    assert_eq!(a?.sent_files, 1);
    assert_eq!(mobile?.received_files, 1);

    let mut second = Pair::new()?;
    second.guest = first.guest.clone();
    second.guest.peer_id = "another-pc".into();
    fs::write(second.host.root.join("unrelated"), "second PC only")?;
    let (b, mobile) = second.run(plain, |s, o| selected(s, o, name));
    assert_eq!(b?.received_files, 1);
    assert_eq!(mobile?.sent_files, 1);
    assert_eq!(fs::read(second.host.root.join(name))?, b"A");
    assert!(!second.host.root.join("private").exists());
    assert!(!phone.join("unrelated").exists());

    fs::write(second.host.root.join(name), "B")?;
    let (b, mobile) = second.run(plain, |s, o| selected(s, o, name));
    assert_eq!(b?.sent_files, 1);
    assert_eq!(mobile?.conflicts, 0);
    let (a, mobile) = first.run(|s, o| selected(s, o, name), |s, o| selected(s, o, name));
    assert_eq!(a?.received_files, 1);
    assert_eq!(mobile?.conflicts, 0);
    assert_eq!(fs::read(&first.host.root)?, b"B");
    Ok(())
}

#[test]
fn pinned_selection_rejects_non_components_and_disagreements_before_transfer() -> Result<()> {
    let mut pair = Pair::new()?;
    fs::write(pair.host.root.join("a"), "one")?;
    fs::write(pair.guest.root.join("b"), "two")?;
    for invalid in [
        "",
        "a/b",
        "../b",
        "NUL",
        "a.",
        ".n2k-stage-0123456789abcdef0123456789abcdef.part",
    ] {
        let mut stream = io::Cursor::new(Vec::new());
        assert!(
            sync_selected(
                &mut stream,
                &pair.host,
                Some(invalid),
                |_| {},
                &AtomicBool::new(false)
            )
            .is_err()
        );
        assert!(stream.get_ref().is_empty());
    }
    let (a, b) = pair.run(|s, o| selected(s, o, "a"), |s, o| selected(s, o, "b"));
    assert!(a.unwrap_err().to_string().contains("ファイル名"));
    assert!(b.unwrap_err().to_string().contains("ファイル名"));
    let (a, b) = pair.run(|s, o| selected(s, o, "missing"), plain);
    assert!(a.is_err() && b.is_err());
    assert!(!pair.guest.root.join("a").exists());
    assert!(!pair.host.root.join("b").exists());
    pair.host.root.push("a");
    let (a, b) = pair.run(|s, o| selected(s, o, "b"), plain);
    assert!(a.unwrap_err().to_string().contains("ファイル名"));
    assert!(b.is_err());
    assert_eq!(fs::read(&pair.host.root)?, b"one");
    Ok(())
}

#[test]
fn pinned_names_and_whole_folders_do_not_replace_each_others_history() -> Result<()> {
    let pair = Pair::new()?;
    for name in ["whole", "one", "two"] {
        fs::write(pair.host.root.join(name), "base")?;
    }
    pair.good()?;
    for name in ["one", "two"] {
        let (a, b) = pair.run(|s, o| selected(s, o, name), plain);
        assert_eq!(a?.skipped_files, 1);
        assert_eq!(b?.skipped_files, 1);
    }
    fs::write(pair.guest.root.join("one"), "changed")?;
    let (a, b) = pair.run(|s, o| selected(s, o, "one"), plain);
    assert_eq!(a?.received_files, 1);
    assert_eq!(b?.conflicts, 0);
    fs::write(pair.guest.root.join("whole"), "new")?;
    assert_eq!(pair.good()?.0.conflicts, 0);
    assert_eq!(fs::read(pair.host.root.join("one"))?, b"changed");
    assert_eq!(fs::read(pair.host.root.join("whole"))?, b"new");
    Ok(())
}

#[test]
fn native_destination_check_is_read_only_and_limited_to_one_file() -> Result<()> {
    let pair = Pair::new()?;
    let root = &pair.guest.root;
    let file = root.join("メモ.txt");
    let folder = root.join("folder");
    fs::create_dir(&folder)?;
    validate_destination_file(root, "メモ.txt")?;
    assert!(!file.exists());
    fs::write(&file, "original")?;
    validate_destination_file(root, "メモ.txt")?;
    assert!(validate_destination_file(root, "folder").is_err());
    assert!(validate_destination_file(root, "folder/file").is_err());
    assert!(validate_destination_file(root, "../file").is_err());
    assert!(validate_destination_file(&file, "child").is_err());
    assert!(validate_destination_file(&root.join("missing"), "child").is_err());
    assert_eq!(fs::read(file)?, b"original");
    assert_eq!(fs::read_dir(root)?.count(), 2);
    Ok(())
}

#[test]
fn single_file_does_not_overwrite_a_case_alias() -> Result<()> {
    let mut pair = Pair::new()?;
    pair.host.root.push("Name.txt");
    fs::write(&pair.host.root, "incoming")?;
    let local = pair.guest.root.join("name.txt");
    fs::write(&local, "keep")?;
    let alias = pair.guest.root.join("Name.txt");
    if alias.exists() {
        assert!(validate_destination_file(&pair.guest.root, "Name.txt").is_err());
        let (host, guest) = pair.run(plain, plain);
        assert!(host.is_err() && guest.is_err());
    } else {
        validate_destination_file(&pair.guest.root, "Name.txt")?;
        pair.good()?;
        assert_eq!(fs::read(&alias)?, b"incoming");
    }
    assert_eq!(fs::read(local)?, b"keep");
    Ok(())
}

#[test]
fn single_file_repeat_conflict_verifies_any_existing_copy() -> Result<()> {
    let mut pair = Pair::new()?;
    pair.host.root.push("same");
    pair.guest.root.push("same");
    fs::write(&pair.host.root, "first")?;
    fs::write(&pair.guest.root, "guest")?;
    let initial = pair.good()?.0;
    let backup = pair
        .host
        .root
        .parent()
        .unwrap()
        .join(&initial.conflict_paths[0]);
    fs::write(&pair.host.root, "second")?;
    fs::write(&pair.guest.root, "guest")?;
    assert_eq!(pair.good()?.0.conflicts, 1);
    assert_eq!(fs::read(&backup)?, b"guest");
    assert_eq!(fs::read(&pair.guest.root)?, b"second");
    fs::write(&pair.host.root, "third")?;
    fs::write(&pair.guest.root, "guest")?;
    fs::write(&backup, "edits")?;
    let (a, b) = pair.run(plain, plain);
    assert!(a.is_err() && b.is_err());
    assert_eq!(fs::read(&backup)?, b"edits");
    assert_eq!(fs::read(&pair.host.root)?, b"third");
    assert_eq!(fs::read(&pair.guest.root)?, b"guest");
    Ok(())
}

#[test]
fn only_changed_blocks_travel_even_after_reordering() -> Result<()> {
    let pair = Pair::new()?;
    let a = pair.host.root.join("blocks");
    let b = pair.guest.root.join("blocks");
    let mut bytes: Vec<u8> = (0..5).flat_map(|i| std::iter::repeat_n(i, MIB)).collect();
    bytes.extend_from_slice(b"tail");
    fs::write(&a, &bytes)?;
    assert_eq!(pair.good()?.0.sent_bytes, bytes.len() as u64);
    bytes[MIB + 33] = 9;
    fs::write(&a, &bytes)?;
    let (delta, _) = pair.good()?;
    assert_eq!(delta.sent_bytes, MIB as u64);
    assert_eq!(delta.reused_bytes, (4 * MIB + 4) as u64);
    assert_eq!(fs::read(&b)?, bytes);
    bytes[..5 * MIB].rotate_left(MIB);
    fs::write(&b, &bytes)?;
    let (reverse, _) = pair.good()?;
    assert_eq!(reverse.received_files, 1);
    assert_eq!(reverse.received_bytes, 0);
    assert_eq!(reverse.reused_bytes, bytes.len() as u64);
    assert_eq!(fs::read(&a)?, bytes);
    Ok(())
}

#[test]
fn mode_type_and_case_mismatches_abort_before_changes() -> Result<()> {
    let mut pair = Pair::new()?;
    fs::write(pair.host.root.join("file"), "host")?;
    pair.guest.mode = Mode::GuestToHost;
    let (a, b) = pair.run(plain, plain);
    assert!(a.unwrap_err().to_string().contains("同期方向"));
    assert!(b.unwrap_err().to_string().contains("同期方向"));
    assert!(!pair.guest.root.join("file").exists());
    pair.mode(Mode::Both);
    fs::write(pair.guest.root.join("FILE"), "guest")?;
    let (a, b) = pair.run(plain, plain);
    assert!(a.is_err() && b.is_err());
    assert_eq!(fs::read(pair.guest.root.join("FILE"))?, b"guest");
    fs::remove_file(pair.guest.root.join("FILE"))?;
    fs::create_dir(pair.guest.root.join("file"))?;
    let (a, b) = pair.run(plain, plain);
    assert!(a.is_err() && b.is_err());
    assert!(pair.guest.root.join("file").is_dir());
    assert_eq!(fs::read(pair.host.root.join("file"))?, b"host");
    Ok(())
}

#[test]
#[cfg(not(target_os = "android"))] // Android shell cannot create hard links.
fn hardlinks_are_not_exported() -> Result<()> {
    let pair = Pair::new()?;
    let outside = pair._temp.path().join("private");
    fs::create_dir(&outside)?;
    fs::write(outside.join("key"), "secret")?;
    let link = pair.host.root.join("linked");
    fs::hard_link(outside.join("key"), &link)?;
    assert!(validate_destination_file(&pair.host.root, "linked").is_err());
    let (a, b) = pair.run(plain, plain);
    assert!(a.is_err() && b.is_err());
    assert!(!pair.guest.root.join("linked").exists());
    Ok(())
}

#[test]
fn linked_directory_is_not_exported() -> Result<()> {
    let pair = Pair::new()?;
    let outside = pair._temp.path().join("private");
    fs::create_dir(&outside)?;
    fs::write(outside.join("key"), "secret")?;
    let link = pair.host.root.join("linked");
    #[cfg(windows)]
    junction::create(&outside, &link)?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, &link)?;
    assert!(validate_destination_file(&pair.host.root, "linked").is_err());
    assert!(validate_destination_file(&link, "key").is_err());
    let (a, b) = pair.run(plain, plain);
    assert!(a.is_err() && b.is_err());
    assert!(!pair.guest.root.join("linked").exists());
    Ok(())
}

#[test]
fn private_state_is_not_exported() -> Result<()> {
    let mut pair = Pair::new()?;
    pair.host.state_dir = pair.host.root.join("state");
    let (a, b) = pair.run(plain, plain);
    assert!(a.unwrap_err().to_string().contains("管理領域"));
    assert!(b.is_err());
    Ok(())
}

#[test]
fn concurrent_edits_and_competing_new_files_are_preserved() -> Result<()> {
    for preexisting in [true, false] {
        let pair = Pair::new()?;
        let source = pair.host.root.join("pending");
        let target = pair.guest.root.join("pending");
        if preexisting {
            fs::write(&source, "old-file")?;
            pair.good()?;
        }
        fs::write(&source, "new-file")?;
        let (a, b) = pair.run(plain, |mut stream, opts| {
            let edited = Cell::new(false);
            sync(
                &mut stream,
                opts,
                |event| {
                    if event.phase == Phase::Receiving && !edited.replace(true) {
                        fs::write(&target, "my-edits").unwrap();
                    }
                },
                &AtomicBool::new(false),
            )
        });
        assert!(a.is_err() && b.is_err());
        assert_eq!(fs::read(&target)?, b"my-edits");
        expect_clean(&pair.guest.root)?;
    }
    Ok(())
}

#[test]
fn cancellation_does_not_publish_a_partial_file() -> Result<()> {
    let pair = Pair::new()?;
    fs::write(pair.host.root.join("payload"), vec![88; 2 * MIB])?;
    let cancel = AtomicBool::new(false);
    let (a, b) = pair.run(plain, |mut stream, opts| {
        sync(
            &mut stream,
            opts,
            |event| {
                if event.phase == Phase::Receiving {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
            &cancel,
        )
    });
    assert!(a.is_err());
    assert!(format!("{:#}", b.unwrap_err()).contains("中止"));
    assert!(!pair.guest.root.join("payload").exists());
    expect_clean(&pair.guest.root)?;
    assert_eq!(pair.good()?.0.sent_bytes, (2 * MIB) as u64);
    Ok(())
}

#[test]
fn changed_peer_and_corrupt_history_never_authorize_an_overwrite() -> Result<()> {
    let mut pair = Pair::new()?;
    let a = pair.host.root.join("memo");
    let b = pair.guest.root.join("memo");
    fs::write(&a, "host")?;
    pair.good()?;
    fs::write(&b, "guest")?;
    pair.host.peer_id = "new-device".into();
    let result = pair.good()?.0;
    assert_eq!(result.conflicts, 1);
    assert_eq!(
        fs::read(pair.guest.root.join(&result.conflict_paths[0]))?,
        b"guest"
    );
    for f in fs::read_dir(pair.host.state_dir.join("sync"))? {
        let path = f?.path();
        if path.extension().is_some_and(|e| e == "bin") {
            fs::write(path, b"damaged")?;
        }
    }
    fs::write(&b, "new guest")?;
    let (host, guest) = pair.run(plain, plain);
    assert!(host.unwrap_err().to_string().contains("履歴"));
    assert!(guest.is_err());
    assert_eq!(fs::read(&a)?, b"host");
    assert_eq!(fs::read(&b)?, b"new guest");
    Ok(())
}

#[derive(Clone, Copy)]
enum Fault {
    Disconnect,
    Corrupt,
    Fragment,
    None,
}

struct Link {
    stream: TcpStream,
    fault: Fault,
    bytes: u64,
    failed: bool,
}

impl Link {
    fn new(stream: TcpStream, fault: Fault) -> Self {
        Self {
            stream,
            fault,
            bytes: 0,
            failed: false,
        }
    }
}

impl Read for Link {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = if matches!(self.fault, Fault::Fragment) {
            buf.len().min(17)
        } else {
            buf.len()
        };
        let count = self.stream.read(&mut buf[..n])?;
        self.bytes += count as u64;
        Ok(count)
    }
}

impl Write for Link {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let count = match self.fault {
            Fault::Disconnect if self.failed => return Err(io::ErrorKind::BrokenPipe.into()),
            Fault::Disconnect if buf.len() >= 65536 => {
                self.failed = true;
                self.stream.write(&buf[..8192])?
            }
            Fault::Corrupt if buf.len() >= 65536 && !self.failed => {
                let mut flipped = buf.to_vec();
                flipped[0] ^= 1;
                self.failed = true;
                self.stream.write(&flipped)?
            }
            Fault::Fragment => self.stream.write(&buf[..buf.len().min(23)])?,
            _ => self.stream.write(buf)?,
        };
        self.bytes += count as u64;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

#[test]
fn interrupted_or_corrupted_updates_leave_original_and_allow_retry() -> Result<()> {
    for fault in [Fault::Disconnect, Fault::Corrupt] {
        let pair = Pair::new()?;
        let a = pair.host.root.join("payload");
        let b = pair.guest.root.join("payload");
        fs::write(&a, "safe")?;
        pair.good()?;
        fs::write(&a, vec![42; 3 * MIB])?;
        let (a_result, b_result) = pair.run(
            move |stream, opts| {
                let mut link = Link::new(stream, fault);
                let result = sync(&mut link, opts, |_| {}, &AtomicBool::new(false));
                assert!(link.failed);
                result
            },
            plain,
        );
        assert!(a_result.is_err() && b_result.is_err());
        if matches!(fault, Fault::Corrupt) {
            assert!(format!("{:#}", b_result.unwrap_err()).contains("整合性"));
        }
        assert_eq!(fs::read(&b)?, b"safe");
        expect_clean(&pair.guest.root)?;
        assert_eq!(pair.good()?.0.conflicts, 0);
        assert_eq!(fs::read(&b)?, fs::read(&a)?);
    }
    Ok(())
}

#[test]
fn short_reads_and_writes_are_supported() -> Result<()> {
    let pair = Pair::new()?;
    fs::write(pair.host.root.join("payload"), vec![23; 8191])?;
    fs::write(pair.guest.root.join("notes"), vec![97; 3750])?;
    let fragmented = |stream: TcpStream, opts: &Options| {
        sync(
            &mut Link::new(stream, Fault::Fragment),
            opts,
            |_| {},
            &AtomicBool::new(false),
        )
    };
    let (host, guest) = pair.run(fragmented, fragmented);
    assert_eq!(host?.received_bytes, 3750);
    assert_eq!(guest?.received_bytes, 8191);
    assert_eq!(fs::read(pair.host.root.join("notes"))?, vec![97; 3750]);
    Ok(())
}

// A write only succeeds after the other endpoint has entered read. If both
// sides try to write at once this fails, unlike a buffered loopback socket.
struct HalfDuplex {
    send: std::sync::mpsc::Sender<(Vec<u8>, std::sync::mpsc::Sender<()>)>,
    recv: std::sync::mpsc::Receiver<(Vec<u8>, std::sync::mpsc::Sender<()>)>,
    current: io::Cursor<Vec<u8>>,
    receipts: Vec<u8>,
}

impl HalfDuplex {
    fn pair() -> (Self, Self) {
        let (tx, rx) = std::sync::mpsc::channel();
        let (other_tx, other_rx) = std::sync::mpsc::channel();
        let side = |send, recv| Self {
            send,
            recv,
            current: io::Cursor::default(),
            receipts: Vec::new(),
        };
        (side(tx, other_rx), side(other_tx, rx))
    }
}

impl Write for HalfDuplex {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let n = data.len().min(16 * 1024);
        let (confirm, wait) = std::sync::mpsc::channel();
        self.send
            .send((data[..n].to_vec(), confirm))
            .map_err(io::Error::other)?;
        wait.recv_timeout(Duration::from_secs(10))
            .map_err(io::Error::other)?;
        if matches!(data, b"R" | b"V") {
            self.receipts.push(data[0]);
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Read for HalfDuplex {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        if self.current.position() == self.current.get_ref().len() as u64 {
            let (bytes, confirm) = self
                .recv
                .recv_timeout(Duration::from_secs(10))
                .map_err(io::Error::other)?;
            self.current = io::Cursor::new(bytes);
            confirm.send(()).map_err(io::Error::other)?;
        }
        self.current.read(data)
    }
}

#[test]
fn half_duplex_large_rebuild_and_verification_checkpoints() -> Result<()> {
    let pair = Pair::new()?;
    let source = pair.host.root.join("large");
    let target = pair.guest.root.join("large");
    for path in [&source, &target] {
        fs::File::create(path)?.set_len((65 * MIB) as u64)?;
    }
    assert_eq!(pair.good()?.0.skipped_files, 1);
    let run = || -> Result<(Summary, Vec<u8>, Vec<u8>)> {
        let (mut a, mut b) = HalfDuplex::pair();
        let cancel = AtomicBool::new(false);
        let (host, guest) = thread::scope(|scope| {
            let worker = scope.spawn(|| sync(&mut a, &pair.host, |_| {}, &cancel));
            let guest = sync(&mut b, &pair.guest, |_| {}, &cancel);
            (worker.join().unwrap(), guest)
        });
        let result = host?;
        assert_eq!(result.sent_bytes, guest?.received_bytes);
        Ok((result, a.receipts, b.receipts))
    };
    fs::OpenOptions::new()
        .write(true)
        .open(&source)?
        .write_all(b"X")?;
    let (first, a, b) = run()?;
    assert_eq!(first.sent_bytes, MIB as u64);
    assert_eq!(first.reused_bytes, (64 * MIB) as u64);
    assert!(a.is_empty());
    assert_eq!(b, b"RV");
    let mut byte = [0u8; 1];
    fs::File::open(&target)?.read_exact(&mut byte)?;
    assert_eq!(byte, [b'X']);
    // A short replacement still requires rechecking the old, large file.
    fs::write(&target, b"small")?;
    let (second, a, b) = run()?;
    assert_eq!(second.received_bytes, 5);
    assert_eq!(a, b"V");
    assert!(b.is_empty());
    assert_eq!(fs::read(&source)?, b"small");
    Ok(())
}

#[test]
#[ignore = "Run with --release --ignored --nocapture for local measurements"]
fn benchmark_loopback() -> Result<()> {
    let pair = Pair::new()?;
    let payload = pair.host.root.join("payload");
    {
        let mut file = fs::File::create(&payload)?;
        for byte in 0..96u8 {
            file.write_all(&vec![byte; MIB])?;
        }
        file.sync_all()?;
    }
    let measure = |label: &str| -> Result<(Summary, u64)> {
        let bytes = std::sync::atomic::AtomicU64::new(0);
        let start = Instant::now();
        let (host, guest) = pair.run(
            |stream, opts| {
                let mut link = Link::new(stream, Fault::None);
                let summary = sync(&mut link, opts, |_| {}, &AtomicBool::new(false))?;
                bytes.store(link.bytes, Ordering::Relaxed);
                Ok(summary)
            },
            plain,
        );
        let elapsed = start.elapsed();
        let summary = host.context("host")?;
        guest.context("guest")?;
        let wire = bytes.load(Ordering::Relaxed);
        println!(
            "{label}  {:.2} ms  {} files  {} payload B  {} wire B  {:.1} MiB/s",
            elapsed.as_secs_f64() * 1000.0,
            summary.sent_files,
            summary.sent_bytes,
            wire,
            summary.sent_bytes as f64 / elapsed.as_secs_f64() / MIB as f64
        );
        Ok((summary, wire))
    };
    let (first, _) = measure("initial")?;
    assert_eq!(first.sent_bytes, (96 * MIB) as u64);
    let (repeat, wire) = measure("unchanged")?;
    assert_eq!(repeat.sent_bytes, 0);
    assert!(wire < 64 * 1024);
    let mut file = fs::OpenOptions::new().write(true).open(&payload)?;
    file.seek(SeekFrom::Start((42 * MIB + 103) as u64))?;
    file.write_all(b"modified")?;
    file.sync_all()?;
    drop(file);
    let (delta, wire) = measure("delta")?;
    assert_eq!(delta.sent_bytes, MIB as u64);
    assert!(wire < (MIB + 64 * 1024) as u64);
    let folder = pair.host.root.join("small");
    fs::create_dir(&folder)?;
    for i in 0..500 {
        fs::write(folder.join(format!("file-{i}.bin")), vec![0; 4096])?;
    }
    assert_eq!(measure("500 small")?.0.sent_files, 500);
    assert_eq!(measure("repeat 501")?.0.skipped_files, 501);
    Ok(())
}
