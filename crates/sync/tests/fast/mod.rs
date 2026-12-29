//! Small payloads only. Force full inspection when checking wire reductions.
use super::*;
use n2k_sync::{Delta, Duplex, Lane, LaneSetup, Policy, sync_fast};

struct PrimaryOnly;
impl LaneSetup for PrimaryOnly {
    fn open(&mut self, _: &mut dyn Duplex, _: u64) -> Result<Vec<Box<dyn Lane>>> {
        Ok(vec![])
    }
}

fn fast(stream: TcpStream, options: &Options, paths: &[&str]) -> Outcome {
    let mut stream = stream;
    let delta = Delta {
        full: paths.is_empty(),
        paths: paths.iter().map(|p| p.to_string()).collect(),
    };
    let (result, report) = sync_fast(
        &mut stream,
        options,
        None,
        None,
        &delta,
        |_| {},
        &AtomicBool::new(false),
        &mut PrimaryOnly,
    )?;
    for f in report.files {
        let bytes = fs::read(options.root.join(&f.path))?;
        assert_eq!(f.hash, *blake3::hash(&bytes).as_bytes());
        if f.size > MIB as u64 {
            let expected: Vec<_> = bytes
                .chunks(MIB)
                .map(|part| *blake3::hash(part).as_bytes())
                .collect();
            assert_eq!(f.blocks, expected);
        } else {
            assert!(f.blocks.is_empty());
        }
    }
    Ok(result)
}
fn full(stream: TcpStream, options: &Options) -> Outcome {
    fast(stream, options, &[])
}

#[test]
fn new_existing_changed_and_legacy_sessions_share_a_baseline() -> Result<()> {
    let mut pair = Pair::new()?;
    for opts in [&mut pair.host, &mut pair.guest] {
        opts.policy = Some(Policy {
            source_is_host: true,
            exclude_git: false,
            prefer_source: true,
        });
    }
    let src = pair.host.root.join("data");
    let dst = pair.guest.root.join("data");
    let mut contents = vec![3; MIB + 13];
    fs::write(&src, &contents)?;
    fs::write(pair.guest.root.join("reverse"), "hello")?;
    let (a, b) = pair.run(full, full);
    assert_eq!(a?.sent_bytes, contents.len() as u64);
    assert_eq!(b?.sent_bytes, 5);
    assert!(fs::read(&dst)? == contents);
    let (a, b) = pair.run(full, full);
    assert_eq!(a?.sent_bytes, 0);
    assert_eq!(b?.sent_bytes, 0);
    contents[MIB + 2] = 22;
    fs::write(&src, &contents)?;
    let (a, b) = pair.run(|s, o| fast(s, o, &["data"]), |s, o| fast(s, o, &["data"]));
    let sent = a?;
    assert_eq!(sent.sent_bytes, 13);
    assert_eq!(sent.reused_bytes, MIB as u64);
    assert_eq!(b?.conflicts, 0);
    assert!(fs::read(&dst)? == contents);
    fs::write(&dst, "legacy")?;
    let (a, b) = pair.good()?;
    assert_eq!((a.conflicts, b.sent_bytes), (0, 6));
    assert_eq!(fs::read(&src)?, b"legacy");
    fs::write(&dst, "B")?;
    fs::write(&src, "A")?;
    let (a, b) = pair.run(full, full);
    let a = a?;
    assert_eq!(b?.conflicts, 1);
    assert_eq!(fs::read(pair.host.root.join(&a.conflict_paths[0]))?, b"B");
    assert_eq!(fs::read(&dst)?, b"A");
    Ok(())
}

#[test]
fn one_way_never_exports_unapproved_or_receiver_only_files() -> Result<()> {
    let mut pair = Pair::new()?;
    pair.mode(Mode::GuestToHost);
    for opts in [&mut pair.host, &mut pair.guest] {
        opts.policy = Some(Policy {
            source_is_host: false,
            exclude_git: true,
            prefer_source: true,
        });
        opts.gitignore = true;
    }
    fs::write(pair.host.root.join("local"), "private")?;
    fs::write(pair.guest.root.join(".gitignore"), "ignored\n")?;
    fs::write(pair.guest.root.join("ignored"), "private")?;
    fs::write(pair.guest.root.join("copy"), "new")?;
    let (a, b) = pair.run(full, full);
    assert_eq!(a?.sent_files, 0);
    assert_eq!(b?.sent_files, 2);
    assert!(!pair.host.root.join("ignored").exists());
    assert!(!pair.guest.root.join("local").exists());
    assert_eq!(fs::read(pair.host.root.join("copy"))?, b"new");
    Ok(())
}

#[test]
fn competing_creation_stops_deferred_publication() -> Result<()> {
    let pair = Pair::new()?;
    let dst = pair.guest.root.join("new");
    fs::write(pair.host.root.join("new"), b"source")?;
    let (a, b) = pair.run(full, |mut s, o| {
        let created = Cell::new(false);
        sync_fast(
            &mut s,
            o,
            None,
            None,
            &Delta::default(),
            |progress| {
                if progress.phase == Phase::Receiving && !created.replace(true) {
                    fs::write(&dst, b"do not replace").unwrap();
                }
            },
            &AtomicBool::new(false),
            &mut PrimaryOnly,
        )
        .map(|p| p.0)
    });
    assert!(a.is_err() && b.is_err());
    assert_eq!(fs::read(dst)?, b"do not replace");
    expect_clean(&pair.guest.root)
}

#[cfg(windows)]
#[test]
fn replaced_source_identity_aborts_before_new_destination_is_published() -> Result<()> {
    let pair = Pair::new()?;
    let src = pair.host.root.join("data");
    fs::write(&src, b"original")?;
    let time = fs::metadata(&src)?.modified()?;
    let (a, b) = pair.run(
        |mut s, o| {
            sync_fast(
                &mut s,
                o,
                None,
                None,
                &Delta::default(),
                |progress| {
                    if progress.phase == Phase::Comparing {
                        fs::rename(&src, src.with_extension("old")).unwrap();
                        fs::write(&src, b"replaced").unwrap();
                        fs::File::options()
                            .write(true)
                            .open(&src)
                            .unwrap()
                            .set_modified(time)
                            .unwrap();
                    }
                },
                &AtomicBool::new(false),
                &mut PrimaryOnly,
            )
            .map(|p| p.0)
        },
        full,
    );
    assert!(a.is_err() && b.is_err());
    assert!(!pair.guest.root.join("data").exists());
    Ok(())
}
