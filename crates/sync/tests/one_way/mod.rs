mod sparse;

use super::{HalfDuplex, Pair, plain, selected};
use anyhow::Result;
use n2k_sync::{
    Delta, DeltaReport, Duplex, Lane, LaneSetup, Mode, OneWay, Options, Phase, Policy, Summary,
    sync_delta, sync_fast,
};
use std::{
    fs,
    path::Path,
    sync::atomic::AtomicBool,
    thread,
    time::{Duration, SystemTime},
};

const LIMITED: OneWay = OneWay {
    days: Some(2),
    max_bytes: Some(4),
    mirror_deletes: false,
};

fn configure(pair: &mut Pair, host: bool, limit: Option<OneWay>) {
    pair.mode(if host {
        Mode::HostToGuest
    } else {
        Mode::GuestToHost
    });
    pair.policy(
        Policy {
            source_is_host: host,
            prefer_source: true,
            exclude_git: true,
        },
        true,
    );
    pair.host.one_way = limit;
    pair.guest.one_way = limit;
}

struct Primary;

impl LaneSetup for Primary {
    fn open(&mut self, _: &mut dyn Duplex, _: u64) -> Result<Vec<Box<dyn Lane>>> {
        Ok(vec![])
    }
}

type Sync = (Summary, DeltaReport);

fn run(pair: &Pair, fast: bool, request: Delta) -> Result<(Sync, Sync)> {
    let (mut a, mut b) = HalfDuplex::pair();
    let side = |stream: &mut HalfDuplex, opts: &Options, hints: &Delta| {
        let stop = AtomicBool::new(false);
        if fast {
            sync_fast(stream, opts, None, None, hints, |_| {}, &stop, &mut Primary)
        } else {
            sync_delta(stream, opts, None, None, hints, |_| {}, &stop)
        }
    };
    let (host, guest) = thread::scope(|s| {
        let h = s.spawn(move || side(&mut a, &pair.host, &request));
        let g = side(&mut b, &pair.guest, &Delta::default());
        (h.join().unwrap(), g)
    });
    match (host, guest) {
        (Ok(a), Ok(b)) => {
            assert_eq!(a.1.source_files, b.1.source_files);
            assert_eq!(a.1.source_absent, b.1.source_absent);
            assert_eq!(a.1.receiver_existing, b.1.receiver_existing);
            assert_eq!(a.1.out_of_range_dirs, b.1.out_of_range_dirs);
            assert_eq!(a.1.source_time, b.1.source_time);
            Ok(if pair.host.mode == Mode::HostToGuest {
                (a, b)
            } else {
                (b, a)
            })
        }
        (a, b) => anyhow::bail!("host {a:?}, guest {b:?}"),
    }
}

fn write(root: &Path, path: &str, bytes: &str, age: u64) -> Result<()> {
    let file = root.join(path);
    fs::write(&file, bytes)?;
    fs::File::options()
        .write(true)
        .open(file)?
        .set_modified(SystemTime::now() - Duration::from_secs(age))?;
    Ok(())
}

fn full() -> Delta {
    Delta {
        full: true,
        paths: vec![],
    }
}

fn hint(path: &str) -> Delta {
    Delta {
        full: false,
        paths: vec![path.into()],
    }
}

// test-android.ps1 runs this on both internal storage and the shared mount.
// The latter may expose different inode and rename behavior.
#[cfg(target_os = "android")]
#[test]
fn created_directory_receipt_allows_only_empty_directory_removal() -> Result<()> {
    let mut pair = Pair::new()?;
    configure(&mut pair, true, None);
    fs::create_dir(pair.host.root.join("album"))?;
    let (_, (_, report)) = run(&pair, true, full())?;
    let version = &report.created_dirs["album"];
    let storage = n2k_sync::ReceiverFiles::open(&pair.guest, None)?;
    let cancel = AtomicBool::new(false);
    let path = pair.guest.root.join("album");
    let added = path.join("local");
    fs::write(&added, b"keep")?;
    assert_eq!(
        storage.remove_empty_directory("album", version, &cancel)?,
        None
    );
    assert_eq!(fs::read(&added)?, b"keep");
    fs::remove_file(&added)?;
    assert_eq!(
        storage.remove_empty_directory("album", version, &cancel)?,
        Some(true)
    );
    assert!(!path.exists());
    assert!(pair.guest.root.is_dir() && pair.host.root.join("album").is_dir());
    Ok(())
}

#[test]
fn both_directions_rank_after_git_and_rescan_the_whole_scope_on_hints() -> Result<()> {
    for fast in [false, true] {
        for host in [true, false] {
            let mut p = Pair::new()?;
            configure(&mut p, host, Some(LIMITED));
            let (src, dst) = if host {
                (&p.host.root, &p.guest.root)
            } else {
                (&p.guest.root, &p.host.root)
            };
            fs::create_dir(src.join("nested"))?;
            fs::create_dir(src.join(".git"))?;
            fs::create_dir(src.join("old"))?;
            fs::create_dir(dst.join("only-here"))?;
            fs::write(src.join(".git/config"), "excluded")?;
            fs::write(src.join(".gitignore"), ".gitignore\nprivate\n")?;
            fs::write(src.join("private"), "excluded")?;
            fs::write(dst.join("private"), "mine")?;
            fs::write(dst.join("only-here/local"), "other")?;
            write(src, "nested/a", "abc", 60)?;
            write(src, "b", "12", 120)?;
            write(src, "c", "1", 180)?;
            write(src, "old/x", "", 3 * 86_400)?;
            let ((s, _), (_, r)) = run(&p, fast, Delta::default())?;
            assert_eq!(s.sent_bytes, 3);
            assert!(r.full && r.source_time.is_some());
            assert_eq!(r.created_files, ["nested/a"]);
            assert_eq!(r.created_dirs.len(), 1);
            assert!(r.created_dirs.contains_key("nested"));
            assert_eq!(r.out_of_range_dirs, ["only-here"]);
            assert!(r.published_versions.contains_key("nested/a"));
            assert_eq!(r.published_versions.len(), 1);
            assert_eq!(r.source_absent, ["only-here/local"]);
            assert_eq!(r.receiver_existing.unwrap(), ["only-here/local"]);
            assert_eq!(r.checked, ["nested", "nested/a"]);
            assert_eq!(
                r.source_files
                    .unwrap()
                    .into_iter()
                    .map(|f| (f.path, f.selected))
                    .collect::<Vec<_>>(),
                [
                    ("nested/a".into(), true),
                    ("b".into(), false),
                    ("c".into(), false),
                    ("old/x".into(), false)
                ]
            );
            assert_eq!(fs::read(dst.join("nested/a"))?, b"abc");
            for name in ["b", "c", "old", ".git", ".gitignore"] {
                assert!(!dst.join(name).exists());
            }
            assert_eq!(fs::read(dst.join("private"))?, b"mine");
            let ((_, idle), _) = run(&p, fast, Delta::default())?;
            assert!(!idle.full && idle.source_files.is_none() && idle.source_time.is_none());
            assert!(idle.source_absent.is_empty());
            assert!(idle.receiver_existing.is_none());
            assert!(idle.out_of_range_dirs.is_empty());
            assert!(idle.created_dirs.is_empty());
            // Do not give the next four bytes to older files on every poll.
            let ((s, _), _) = run(&p, fast, full())?;
            assert_eq!(s.sent_bytes, 0);
            assert!(!dst.join("b").exists());
            fs::remove_file(src.join("nested/a"))?;
            let ((_, _), (_, r)) = run(&p, fast, hint("nested/a"))?;
            assert!(r.full);
            assert_eq!(r.created_files, ["b", "c"]);
            assert!(r.created_dirs.is_empty());
            assert_eq!(r.out_of_range_dirs, ["nested", "only-here"]);
            assert!(r.published_versions.contains_key("b"));
            assert!(r.published_versions.contains_key("c"));
            assert_eq!(r.published_versions.len(), 2);
            assert_eq!(r.source_absent, ["nested/a", "only-here/local"]);
            assert_eq!(
                r.receiver_existing.unwrap(),
                ["nested/a", "only-here/local"]
            );
            assert_eq!(fs::read(dst.join("nested/a"))?, b"abc");
            assert!(!dst.join("old").exists());
        }
    }
    Ok(())
}

#[test]
fn limits_keep_selected_ancestors_and_never_offer_ignored_directories() -> Result<()> {
    for fast in [false, true] {
        let mut pair = Pair::new()?;
        configure(&mut pair, true, None);
        for path in ["album/old/sub", "album/new", "ignored", "empty"] {
            fs::create_dir_all(pair.host.root.join(path))?;
        }
        fs::create_dir(pair.guest.root.join("album"))?;
        write(&pair.host.root, "album/old/sub/a", "12", 3 * 86_400)?;
        write(&pair.host.root, "album/new/b", "abc", 60)?;
        let ((_, sender), (_, received)) = run(&pair, fast, full())?;
        assert!(sender.created_dirs.is_empty());
        assert!(received.out_of_range_dirs.is_empty());
        assert_eq!(received.created_dirs.len(), 5);
        assert!(!received.created_dirs.contains_key("album"));
        for path in [
            "album/old",
            "album/old/sub",
            "album/new",
            "ignored",
            "empty",
        ] {
            assert!(received.created_dirs.contains_key(path));
            assert!(received.received.iter().any(|name| name == path));
        }
        fs::write(pair.host.root.join(".gitignore"), ".gitignore\nignored/\n")?;
        configure(&mut pair, true, Some(LIMITED));
        let (_, (_, report)) = run(&pair, fast, full())?;
        assert!(report.created_dirs.is_empty());
        assert_eq!(
            report.out_of_range_dirs,
            ["album/old", "album/old/sub", "empty"]
        );
        assert_eq!(report.checked, ["album", "album/new", "album/new/b"]);
        // The application makes the cleanup decision after both peers finish.
        assert!(pair.guest.root.join("album/old/sub/a").exists());
    }
    Ok(())
}

#[test]
fn kept_out_of_range_version_retains_its_real_baseline_and_creation_provenance() -> Result<()> {
    let mut p = Pair::new()?;
    configure(&mut p, true, None);
    write(&p.host.root, "memo", "old", 600)?;
    let (_, (_, r)) = run(&p, false, full())?;
    assert_eq!(r.created_files, ["memo"]);
    assert!(r.source_files.is_none());
    configure(&mut p, true, Some(LIMITED));
    write(&p.host.root, "other", "12345", 60)?;
    let (_, (_, r)) = run(&p, true, full())?;
    assert!(r.created_files.is_empty() && r.checked.is_empty());
    assert!(r.source_files.unwrap().iter().all(|f| !f.selected));
    assert_eq!(fs::read(p.guest.root.join("memo"))?, b"old");
    write(&p.host.root, "memo", "new", 0)?;
    let (_, (s, r)) = run(&p, false, hint("memo"))?;
    assert!(r.created_files.is_empty());
    assert_eq!(r.received, ["memo"]);
    assert!(r.published_versions.contains_key("memo"));
    assert_eq!(s.conflicts, 0);
    assert_eq!(fs::read(p.guest.root.join("memo"))?, b"new");
    Ok(())
}

#[test]
fn receiver_missing_and_git_vetoed_copies_are_not_cleanup_candidates() -> Result<()> {
    let mut p = Pair::new()?;
    configure(&mut p, true, Some(LIMITED));
    for name in ["gone", "kept", "ignored"] {
        write(&p.host.root, name, "a", 600)?;
    }
    let (_, (_, r)) = run(&p, true, full())?;
    assert_eq!(r.created_files, ["gone", "ignored", "kept"]);
    assert!(r.receiver_existing.unwrap().is_empty());
    fs::remove_file(p.guest.root.join("gone"))?;
    fs::write(p.host.root.join(".gitignore"), ".gitignore\nignored\n")?;
    write(&p.host.root, "new", "full", 0)?;
    let (_, (_, r)) = run(&p, false, full())?;
    assert_eq!(r.created_files, ["new"]);
    assert_eq!(r.receiver_existing.unwrap(), ["kept"]);
    assert!(r.source_absent.is_empty());
    let mut out: Vec<_> = r
        .source_files
        .unwrap()
        .into_iter()
        .filter(|f| !f.selected)
        .map(|f| f.path)
        .collect();
    out.sort();
    assert_eq!(out, ["gone", "kept"]);
    Ok(())
}

#[test]
fn mirror_without_limits_reports_absence_but_never_claims_preexisting_files() -> Result<()> {
    let mut p = Pair::new()?;
    configure(
        &mut p,
        true,
        Some(OneWay {
            mirror_deletes: true,
            ..OneWay::default()
        }),
    );
    fs::create_dir(p.host.root.join("empty"))?;
    fs::create_dir(p.guest.root.join("local-empty"))?;
    fs::write(p.host.root.join("note"), "from sender")?;
    fs::write(p.guest.root.join("note"), "local edits")?;
    fs::write(p.guest.root.join("else"), "original")?;
    let (_, (s, r)) = run(&p, true, full())?;
    assert_eq!(s.conflicts, 1);
    assert!(r.created_files.is_empty());
    assert_eq!(r.published_versions.len(), 1);
    assert!(r.published_versions.contains_key("note"));
    assert!(p.guest.root.join("empty").is_dir());
    assert!(r.created_dirs.contains_key("empty"));
    assert!(r.out_of_range_dirs.is_empty());
    assert_eq!(r.source_absent, ["else"]);
    assert_eq!(r.receiver_existing.unwrap(), ["else", "note"]);
    assert_eq!(fs::read(p.guest.root.join("else"))?, b"original");
    assert_eq!(
        fs::read(p.guest.root.join(&s.conflict_paths[0]))?,
        b"local edits"
    );
    Ok(())
}

#[test]
fn invalid_mismatched_or_file_settings_stop_before_publication() -> Result<()> {
    let mut p = Pair::new()?;
    fs::write(p.host.root.join("note"), "source")?;
    for other in [
        None,
        Some(OneWay {
            days: Some(1),
            ..LIMITED
        }),
        Some(OneWay {
            mirror_deletes: true,
            ..LIMITED
        }),
        Some(OneWay {
            max_bytes: Some(0),
            ..LIMITED
        }),
    ] {
        configure(&mut p, true, Some(LIMITED));
        p.guest.one_way = other;
        let (a, b) = p.run(plain, plain);
        assert!(a.is_err() && b.is_err());
    }
    configure(&mut p, true, Some(LIMITED));
    let (a, b) = p.run(plain, |s, o| selected(s, o, "note"));
    assert!(a.is_err() && b.is_err());
    p.mode(Mode::Both);
    let (a, b) = p.run(plain, plain);
    assert!(a.is_err() && b.is_err());
    assert!(!p.guest.root.join("note").exists());
    Ok(())
}

#[test]
fn replacement_during_finish_cannot_acquire_the_publication_identity() -> Result<()> {
    let mut p = Pair::new()?;
    configure(&mut p, true, Some(LIMITED));
    fs::write(p.host.root.join("item"), b"same")?;
    let mut received = None;
    let (a, b) = p.run(plain_delta, |mut stream, opts| {
        let (stats, report) = sync_delta(
            &mut stream,
            opts,
            None,
            None,
            &full(),
            |progress| {
                if progress.phase == Phase::Finishing {
                    let target = opts.root.join("item");
                    let time = fs::metadata(&target).unwrap().modified().unwrap();
                    fs::rename(&target, opts.root.join("previous")).unwrap();
                    fs::write(&target, b"same").unwrap();
                    fs::File::options()
                        .write(true)
                        .open(&target)
                        .unwrap()
                        .set_modified(time)
                        .unwrap();
                }
            },
            &AtomicBool::new(false),
        )?;
        received = Some(report);
        Ok(stats)
    });
    a?;
    b?;
    let report = received.unwrap();
    let versions = report.published_versions;
    let receiver = n2k_sync::ReceiverFiles::open(&p.guest, None)?;
    assert!(!receiver.remove_if_unchanged(
        "item",
        &versions["item"],
        &report.files[0].hash,
        &AtomicBool::new(false),
        #[cfg(windows)]
        |_| panic!("replacement offered for deletion"),
    )?);
    assert_eq!(fs::read(p.guest.root.join("item"))?, b"same");
    Ok(())
}

#[test]
fn a_case_alias_never_becomes_evidence_for_mirrored_deletion() -> Result<()> {
    let mut p = Pair::new()?;
    configure(
        &mut p,
        true,
        Some(OneWay {
            mirror_deletes: true,
            ..LIMITED
        }),
    );
    fs::write(p.host.root.join("Memo"), "source")?;
    fs::write(p.guest.root.join("memo"), "local")?;
    let (a, b) = p.run(plain_delta, plain_delta);
    assert!(a.is_err() && b.is_err());
    assert_eq!(fs::read(p.guest.root.join("memo"))?, b"local");
    Ok(())
}

#[test]
fn a_capacity_change_during_transfer_invalidates_exclusion_evidence() -> Result<()> {
    let mut p = Pair::new()?;
    configure(&mut p, true, Some(LIMITED));
    write(&p.host.root, "old", "old", 600)?;
    write(&p.host.root, "new", "new", 60)?;
    fs::write(p.guest.root.join("old"), "old")?;
    let (a, b) = p.run(
        |mut s, opts| {
            sync_delta(
                &mut s,
                opts,
                None,
                None,
                &full(),
                |progress| {
                    if progress.phase == Phase::Finishing {
                        fs::remove_file(opts.root.join("new")).unwrap();
                    }
                },
                &AtomicBool::new(false),
            )
            .map(|v| v.0)
        },
        plain_delta,
    );
    assert!(a.is_err() && b.is_err());
    assert_eq!(fs::read(p.guest.root.join("old"))?, b"old");
    Ok(())
}

#[test]
fn late_source_creation_invalidates_absence_evidence() -> Result<()> {
    let mut p = Pair::new()?;
    configure(&mut p, true, Some(LIMITED));
    fs::write(p.guest.root.join("note"), "already received")?;
    let (a, b) = p.run(
        |mut s, opts| {
            sync_delta(
                &mut s,
                opts,
                None,
                None,
                &full(),
                |progress| {
                    if progress.phase == Phase::Finishing {
                        fs::write(opts.root.join("note"), "reappeared").unwrap();
                    }
                },
                &AtomicBool::new(false),
            )
            .map(|v| v.0)
        },
        plain_delta,
    );
    assert!(a.is_err() && b.is_err());
    assert_eq!(fs::read(p.guest.root.join("note"))?, b"already received");
    Ok(())
}

fn plain_delta(mut stream: std::net::TcpStream, opts: &Options) -> super::Outcome {
    sync_delta(
        &mut stream,
        opts,
        None,
        None,
        &full(),
        |_| {},
        &AtomicBool::new(false),
    )
    .map(|v| v.0)
}
