use super::{HalfDuplex, MIB, Pair};
use anyhow::Result;
use n2k_sync::{Delta, DeltaReport, Mode, Options, Phase, Summary, sync_delta};
use std::{
    fs,
    io::{self, Read, Write},
    net::TcpStream,
    sync::atomic::AtomicBool,
    thread,
};

type ResultPair = ((Summary, DeltaReport), (Summary, DeltaReport));

fn hints(names: &[&str]) -> Delta {
    Delta {
        full: false,
        paths: names.iter().map(|s| s.to_string()).collect(),
    }
}

fn run(pair: &Pair, host: &Delta, guest: &Delta) -> Result<ResultPair> {
    let (mut a, mut b) = HalfDuplex::pair();
    let sync = |stream: &mut HalfDuplex, opts: &Options, request: &Delta| {
        sync_delta(
            stream,
            opts,
            None,
            None,
            request,
            |_| {},
            &AtomicBool::new(false),
        )
    };
    let (left, right) = thread::scope(|scope| {
        let l = scope.spawn(move || sync(&mut a, &pair.host, host));
        let r = sync(&mut b, &pair.guest, guest);
        (l.join().unwrap(), r)
    });
    match (left, right) {
        (Ok(a), Ok(b)) => Ok((a, b)),
        (a, b) => anyhow::bail!("host {a:?}, guest {b:?}"),
    }
}

#[test]
fn sparse_history_corruption_stops_both_peers_before_publication() -> Result<()> {
    let pair = Pair::new()?;
    let left = pair.host.root.join("memo");
    let right = pair.guest.root.join("memo");
    fs::write(&left, "original")?;
    let empty = hints(&[]);
    run(&pair, &empty, &empty)?;
    let path = fs::read_dir(pair.host.state_dir.join("sync"))?
        .filter_map(|e| e.ok().map(|entry| entry.path()))
        .find(|p| p.extension().is_some_and(|x| x == "bin"))
        .unwrap();
    let changed =
        rusqlite::Connection::open(path)?.execute("UPDATE files SET hash=zeroblob(32)", [])?;
    assert_eq!(changed, 1);
    fs::write(&right, "update")?;
    let error = run(&pair, &empty, &hints(&["memo"])).unwrap_err();
    assert!(format!("{error:#}").contains("同期履歴の整合性エラー"));
    assert_eq!(fs::read(left)?, b"original");
    assert_eq!(fs::read(right)?, b"update");
    Ok(())
}

#[test]
fn direct_delta_uses_fresh_phone_baseline_and_keeps_unscanned_direct_siblings() -> Result<()> {
    let (a, b, direct) = super::policy::linked_pcs()?;
    let empty = hints(&[]);
    let note = hints(&["note"]);
    let ((first, report), _) = run(&direct, &empty, &empty)?;
    assert!(report.full);
    fs::write(a.host.root.join("note"), "both PCs saw this via Android")?;
    run(&a, &note, &empty)?;
    run(&b, &empty, &note)?;
    // An idle direct connection must not consume the evidence from Android.
    let ((idle, report), _) = run(&direct, &empty, &empty)?;
    assert!(report.checked.is_empty() && idle.peer_root == first.peer_root);
    fs::write(b.host.root.join("note"), "edit after relay")?;
    let ((stats, report), _) = run(&direct, &empty, &note)?;
    assert_eq!(stats.conflicts, 0);
    assert_eq!(report.checked, ["note"]);
    assert_eq!(fs::read(a.host.root.join("note"))?, b"edit after relay");

    fs::write(a.host.root.join("other"), "independent")?;
    let ((stats, report), _) = run(&direct, &hints(&["other"]), &empty)?;
    assert_eq!(stats.conflicts, 0);
    assert_eq!(report.checked, ["other"]);
    assert_eq!(fs::read(b.host.root.join("other"))?, b"independent");
    Ok(())
}

#[test]
fn partial_selection_keeps_initial_guest_priority_and_independent_git_filter() -> Result<()> {
    let mut pair = Pair::new()?;
    pair.policy(
        n2k_sync::Policy {
            source_is_host: false,
            prefer_source: true,
            exclude_git: true,
        },
        true,
    );
    let a = &pair.host.root;
    let b = &pair.guest.root;
    fs::write(a.join("note"), "host")?;
    fs::write(b.join("note"), "guest")?;
    fs::write(a.join(".gitignore"), "visible\n")?;
    fs::write(b.join(".gitignore"), "private\n")?;
    fs::create_dir(a.join(".git"))?;
    fs::write(a.join(".git/config"), "git metadata")?;
    let empty = hints(&[]);
    let ((_, first), _) = run(&pair, &empty, &empty)?;
    assert!(first.full);
    assert_eq!(fs::read(a.join("note"))?, b"guest");
    fs::write(a.join("visible"), "send")?;
    fs::write(a.join("private"), "skip")?;
    let ((stats, report), _) = run(
        &pair,
        &hints(&["visible", "private", ".git/config"]),
        &empty,
    )?;
    assert!(!report.full && stats.conflicts == 0);
    assert_eq!(report.checked, ["visible"]);
    assert_eq!(fs::read(b.join("visible"))?, b"send");
    assert!(!b.join("private").exists() && !b.join(".git").exists());
    Ok(())
}

#[test]
fn first_or_forced_run_is_full_empty_run_skips_and_old_api_keeps_baseline() -> Result<()> {
    let pair = Pair::new()?;
    let a = &pair.host.root;
    let b = &pair.guest.root;
    fs::create_dir(a.join("root"))?;
    fs::write(a.join("root/large"), vec![47; MIB + 8])?;
    fs::write(a.join("memo"), "first")?;
    let ((first, left), (_, right)) = run(&pair, &hints(&[]), &hints(&[]))?;
    assert!(left.full && right.full);
    assert_eq!(left.checked, ["memo", "root", "root/large"]);
    assert_eq!(left.checked, right.checked);
    assert_eq!(right.files[1].blocks.len(), 2);
    assert_eq!(right.files[1].hash, left.files[1].hash);
    assert_eq!(
        right.files[1].modified,
        Some(fs::metadata(b.join("root/large"))?.modified()?)
    );
    assert_eq!(right.received, ["root", "memo", "root/large"]);
    let path = fs::read_dir(pair.host.state_dir.join("sync"))?
        .flatten()
        .map(|f| f.path())
        .find(|p| p.extension().is_some_and(|x| x == "bin"))
        .unwrap();
    let before = fs::metadata(&path)?.modified()?;
    fs::write(b.join("memo"), "second")?;
    let ((a_stats, details), _) = run(&pair, &hints(&[]), &hints(&[]))?;
    assert!(!details.full && details.checked.is_empty() && details.files.is_empty());
    assert_eq!(
        a_stats,
        Summary {
            peer_root: first.peer_root,
            ..Summary::default()
        }
    );
    assert_eq!(fs::metadata(&path)?.modified()?, before);
    assert_eq!(fs::read(a.join("memo"))?, b"first");
    let ((_, details), _) = run(&pair, &hints(&["root/large"]), &hints(&[]))?;
    assert_eq!(details.checked, ["root", "root/large"]);
    assert!(!details.full);
    assert_eq!(fs::metadata(&path)?.modified()?, before);
    assert_eq!(pair.good()?.0.conflicts, 0);
    assert_eq!(fs::read(a.join("memo"))?, b"second");
    let full = Delta {
        full: true,
        paths: Vec::new(),
    };
    assert!(run(&pair, &hints(&["memo"]), &full)?.0.1.full);
    fs::remove_file(path)?;
    assert!(run(&pair, &hints(&[]), &hints(&[]))?.1.1.full);
    Ok(())
}

#[test]
fn union_is_exact_and_a_missing_ancestor_is_restored_without_siblings() -> Result<()> {
    let pair = Pair::new()?;
    pair.good()?;
    let a = &pair.host.root;
    let b = &pair.guest.root;
    fs::create_dir_all(a.join("new/nested"))?;
    fs::write(a.join("new/nested/first"), "1")?;
    fs::write(a.join("new/nested/other"), "other")?;
    fs::write(b.join("second"), "2")?;
    fs::write(b.join("unseen"), "later")?;
    let ((_, host), (_, guest)) = run(&pair, &hints(&["second"]), &hints(&["new/nested/first"]))?;
    assert_eq!(
        host.checked,
        ["new", "new/nested", "new/nested/first", "second"]
    );
    assert_eq!(host.received, ["second"]);
    assert_eq!(guest.received, ["new", "new/nested", "new/nested/first"]);
    assert!(!a.join("unseen").exists() && !b.join("new/nested/other").exists());
    fs::remove_file(b.join("new/nested/first"))?;
    let (_, (_, guest)) = run(&pair, &hints(&[]), &hints(&["new/nested/first"]))?;
    assert_eq!(guest.received, ["new/nested/first"]);
    assert_eq!(fs::read(b.join("new/nested/first"))?, b"1");
    Ok(())
}

#[test]
fn shallow_and_recursive_requests_compose_and_one_way_keeps_receiver_only_files() -> Result<()> {
    let mut pair = Pair::new()?;
    pair.mode(Mode::HostToGuest);
    pair.good()?;
    let a = &pair.host.root;
    let b = &pair.guest.root;
    for path in ["d/e", "s/u", "whole/sub"] {
        fs::create_dir_all(a.join(path))?;
        fs::write(a.join(path).join("memo"), "deep")?;
    }
    fs::write(a.join("top"), "top")?;
    fs::write(a.join("d/one"), "one")?;
    fs::write(b.join("local"), "keep")?;
    let ((_, host), _) = run(&pair, &hints(&["/", "d/"]), &hints(&["whole"]))?;
    assert_eq!(
        host.checked,
        [
            "d",
            "d/e",
            "d/one",
            "local",
            "s",
            "top",
            "whole",
            "whole/sub",
            "whole/sub/memo"
        ]
    );
    assert!(b.join("d/e").is_dir() && b.join("s").is_dir());
    assert!(!b.join("d/e/memo").exists() && !b.join("s/u").exists());
    assert_eq!(fs::read(b.join("whole/sub/memo"))?, b"deep");
    assert!(!a.join("local").exists());
    assert_eq!(fs::read(b.join("local"))?, b"keep");
    Ok(())
}

#[test]
fn one_hint_rehashes_both_sides_even_with_identical_size_and_timestamp() -> Result<()> {
    for mode in [Mode::Both, Mode::HostToGuest] {
        let mut pair = Pair::new()?;
        pair.mode(mode);
        let a = pair.host.root.join("same");
        let b = pair.guest.root.join("same");
        fs::write(&a, "base")?;
        pair.good()?;
        for (path, text) in [(&a, "host"), (&b, "peer")] {
            let old = fs::metadata(path)?.modified()?;
            let mut file = fs::File::create(path)?;
            file.write_all(text.as_bytes())?;
            file.set_modified(old)?;
        }
        let ((stats, host), (_, guest)) = run(&pair, &hints(&["same"]), &hints(&[]))?;
        assert_eq!(stats.conflicts, 1);
        let copy = &stats.conflict_paths[0];
        assert!(guest.received.contains(copy));
        assert_eq!(host.received.contains(copy), mode == Mode::Both);
        assert_eq!(fs::read(pair.guest.root.join(copy))?, b"peer");
        assert_eq!(fs::read(&b)?, b"host");
        assert_eq!(
            guest.files.iter().find(|f| &f.path == copy).unwrap().hash,
            *blake3::hash(b"peer").as_bytes()
        );
        assert_eq!(
            guest.files.iter().find(|f| f.path == "same").unwrap().hash,
            *blake3::hash(b"host").as_bytes()
        );
    }
    Ok(())
}

struct Capture(TcpStream, Vec<u8>);

impl Read for Capture {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for Capture {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = self.0.write(bytes)?;
        self.1.extend_from_slice(&bytes[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

#[test]
fn rule_veto_prevents_descent_and_ignored_hints_do_not_disclose_local_names() -> Result<()> {
    let mut pair = Pair::new()?;
    pair.host.gitignore = true;
    pair.good()?;
    let a = &pair.host.root;
    let b = &pair.guest.root;
    fs::write(a.join(".gitignore"), "only-local\n")?;
    fs::write(b.join(".gitignore"), "private/\n")?;
    fs::create_dir(a.join("private"))?;
    fs::write(a.join("private/.gitignore"), [0xff])?;
    fs::write(a.join("private/hidden-name"), "secret")?;
    fs::write(a.join("only-local"), "no")?;
    fs::write(a.join("ok"), "yes")?;
    let (x, y) = pair.run(
        |stream, opts| {
            let mut link = Capture(stream, Vec::new());
            let delta = hints(&["only-local", "private/hidden-name", "ok"]);
            let (summary, report) = sync_delta(
                &mut link,
                opts,
                None,
                None,
                &delta,
                |_| {},
                &AtomicBool::new(false),
            )?;
            for name in ["only-local", "hidden-name"] {
                assert!(!link.1.windows(name.len()).any(|s| s == name.as_bytes()));
            }
            assert_eq!(report.checked, ["ok"]);
            Ok(summary)
        },
        |mut stream, opts| {
            sync_delta(
                &mut stream,
                opts,
                None,
                None,
                &hints(&[]),
                |_| {},
                &AtomicBool::new(false),
            )
            .map(|v| v.0)
        },
    );
    assert_eq!(x?.sent_files, 1);
    assert_eq!(y?.received_files, 1);
    assert!(!b.join("private").exists() && !b.join("only-local").exists());
    Ok(())
}

#[test]
fn invalid_hints_and_case_or_type_collisions_abort_before_writes() -> Result<()> {
    let pair = Pair::new()?;
    pair.good()?;
    let a = &pair.host.root;
    let b = &pair.guest.root;
    fs::write(a.join("ok"), "not yet")?;
    fs::write(a.join("Upper"), "left")?;
    fs::write(b.join("upper"), "right")?;
    fs::create_dir(a.join("dir"))?;
    fs::write(b.join("dir"), "not a directory")?;
    for hint in ["../outside", "C:/bad", "upper", "dir/child"] {
        let bad = hints(&["ok", hint]);
        let (left, right) = pair.run(
            |mut s, opts| {
                sync_delta(
                    &mut s,
                    opts,
                    None,
                    None,
                    &bad,
                    |_| {},
                    &AtomicBool::new(false),
                )
                .map(|v| v.0)
            },
            |mut s, opts| {
                sync_delta(
                    &mut s,
                    opts,
                    None,
                    None,
                    &hints(&[]),
                    |_| {},
                    &AtomicBool::new(false),
                )
                .map(|v| v.0)
            },
        );
        assert!(left.is_err() && right.is_err(), "{hint} {left:?} {right:?}");
        assert!(!b.join("ok").exists());
    }
    Ok(())
}

#[test]
fn edit_after_the_sparse_manifest_stops_publication_and_preserves_the_previous_baseline()
-> Result<()> {
    let pair = Pair::new()?;
    let a = pair.host.root.join("note");
    let b = pair.guest.root.join("note");
    fs::write(&a, "base")?;
    pair.good()?;
    fs::write(&a, "host")?;
    let (host, guest) = pair.run(
        |mut s, opts| {
            sync_delta(
                &mut s,
                opts,
                None,
                None,
                &hints(&["note"]),
                |_| {},
                &AtomicBool::new(false),
            )
            .map(|v| v.0)
        },
        |mut s, opts| {
            sync_delta(
                &mut s,
                opts,
                None,
                None,
                &hints(&[]),
                |event| {
                    if event.phase == Phase::Comparing {
                        fs::write(&b, "peer").unwrap();
                    }
                },
                &AtomicBool::new(false),
            )
            .map(|v| v.0)
        },
    );
    assert!(host.is_err() && guest.is_err());
    assert_eq!(fs::read(&b)?, b"peer");
    let ((stats, _), _) = run(&pair, &hints(&["note"]), &hints(&[]))?;
    assert_eq!(stats.conflicts, 1);
    assert_eq!(
        fs::read(pair.host.root.join(&stats.conflict_paths[0]))?,
        b"peer"
    );
    assert_eq!(fs::read(b)?, b"host");
    Ok(())
}
