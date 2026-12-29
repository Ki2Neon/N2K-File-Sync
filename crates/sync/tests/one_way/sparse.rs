use super::*;
use n2k_sync::{WindowBaseline, inventory, sync_windowed};
use std::sync::atomic::{AtomicUsize, Ordering};

const MIRROR: OneWay = OneWay {
    days: None,
    max_bytes: None,
    mirror_deletes: true,
};

fn baseline(report: &DeltaReport) -> WindowBaseline {
    assert!(report.complete_window());
    WindowBaseline {
        selected: report
            .source_files
            .as_ref()
            .unwrap()
            .iter()
            .filter(|f| f.selected)
            .map(|f| {
                (
                    f.path.clone(),
                    (f.size, inventory::nanos(f.modified).unwrap()),
                )
            })
            .collect(),
    }
}

#[derive(Default)]
struct Request<'a> {
    delta: Delta,
    previous: Option<&'a WindowBaseline>,
    reselect: bool,
}

fn previous(old: &WindowBaseline, delta: Delta) -> Request<'_> {
    Request {
        delta,
        previous: Some(old),
        reselect: false,
    }
}

fn compare(pair: &Pair, fast: bool, host: Request<'_>, guest: Request<'_>) -> Result<(Sync, Sync)> {
    let (mut a, mut b) = HalfDuplex::pair();
    let loads = AtomicUsize::new(0);
    let side = |stream: &mut HalfDuplex, opts: &Options, request: Request<'_>| {
        let mut lanes = Primary;
        sync_windowed(
            stream,
            opts,
            None,
            None,
            &request.delta,
            |_| {},
            &AtomicBool::new(false),
            fast.then_some(&mut lanes as &mut dyn LaneSetup),
            request.reselect,
            &|| {
                loads.fetch_add(1, Ordering::Relaxed);
                Ok(request.previous.cloned())
            },
        )
    };
    let forced = host.delta.full || guest.delta.full;
    let (h, g) = thread::scope(|s| {
        let h = s.spawn(move || side(&mut a, &pair.host, host));
        let g = side(&mut b, &pair.guest, guest);
        (h.join().unwrap(), g)
    });
    let (h, g) = (h?, g?);
    assert_eq!(h.1.full, g.1.full);
    assert_eq!(h.1.source_files, g.1.source_files);
    assert_eq!(h.1.source_absent, g.1.source_absent);
    assert_eq!(h.1.receiver_existing, g.1.receiver_existing);
    assert_eq!(h.1.source_time, g.1.source_time);
    if forced || !h.1.complete_window() {
        assert_eq!(loads.into_inner(), 0);
    } else if !h.1.full {
        assert_eq!(loads.into_inner(), 2);
    }
    Ok((h, g))
}

#[test]
fn deadlines_reselect_without_body_reads_and_reentry_rechecks_retained_files() -> Result<()> {
    let mut pair = Pair::new()?;
    configure(&mut pair, true, Some(LIMITED));
    let (src, dst) = (&pair.host.root, &pair.guest.root);
    write(src, "a", "aa", 60)?;
    write(src, "b", "bb", 120)?;
    let (_, (_, initial)) = compare(&pair, true, Request::default(), Request::default())?;
    assert!(initial.full);
    let old = baseline(&initial);
    let same = || previous(&old, Delta::default());
    let (_, (_, idle)) = compare(&pair, true, same(), same())?;
    assert!(!idle.full && !idle.complete_window());
    let due = Request {
        reselect: true,
        ..same()
    };
    let (_, (_, checked)) = compare(&pair, true, same(), due)?;
    assert!(!checked.full && checked.complete_window());
    assert!(checked.files.is_empty() && checked.checked.is_empty());
    assert_eq!(checked.receiver_existing.unwrap(), ["a", "b"]);

    write(src, "new", "cc", 1)?;
    let (_, (_, changed)) = compare(&pair, true, previous(&old, hint("new")), same())?;
    assert_eq!(changed.checked, ["new"]);
    assert_eq!(changed.created_files, ["new"]);
    let old = baseline(&changed);
    assert!(!old.selected.contains_key("b"));
    // An edit while outside the selected prefix may have been acknowledged.
    // Its old common hash alone cannot authorize skipping it on return.
    fs::write(dst.join("b"), "xx")?;
    fs::remove_file(src.join("new"))?;
    let (_, (stats, changed)) = compare(
        &pair,
        false,
        previous(&old, hint("new")),
        previous(&old, Delta::default()),
    )?;
    assert_eq!(changed.checked, ["b"]);
    assert_eq!(changed.source_absent, ["new"]);
    assert_eq!(stats.conflicts, 1);
    assert_eq!(fs::read(dst.join("b"))?, b"bb");
    assert_eq!(fs::read(dst.join(&stats.conflict_paths[0]))?, b"xx");
    Ok(())
}

#[test]
fn both_hint_sets_missing_files_and_sender_stamp_changes_are_included() -> Result<()> {
    let mut pair = Pair::new()?;
    configure(&mut pair, false, Some(MIRROR));
    let (src, dst) = (&pair.guest.root, &pair.host.root);
    fs::create_dir_all(src.join("branch/nested"))?;
    for path in [
        "branch/local",
        "branch/nested/quiet",
        "single",
        "gone",
        "changed",
    ] {
        write(src, path, "a", 60)?;
    }
    for i in 0..10 {
        write(src, &format!("other{i}"), "b", 120)?;
    }
    let (_, (_, initial)) = run(&pair, true, full())?;
    let old = baseline(&initial);
    fs::create_dir(src.join("empty"))?;
    fs::remove_file(dst.join("gone"))?;
    write(src, "changed", "bb", 1)?;
    let (changed, _) = compare(
        &pair,
        false,
        previous(&old, hint("BRANCH/")),
        previous(&old, hint("single")),
    )?;
    assert!(!changed.1.full);
    assert_eq!(
        changed
            .1
            .files
            .iter()
            .map(|f| f.path.as_str())
            .collect::<Vec<_>>(),
        ["branch/local", "changed", "gone", "single"]
    );
    assert_eq!(changed.1.created_files, ["gone"]);
    assert!(dst.join("empty").is_dir());
    assert_eq!(changed.0.conflicts, 0);
    let old = baseline(&changed.1);
    let (h, _) = compare(
        &pair,
        true,
        previous(&old, hint("branch")),
        previous(&old, Delta::default()),
    )?;
    assert_eq!(h.1.files.len(), 2);
    let (h, _) = compare(
        &pair,
        true,
        previous(&old, hint("/")),
        previous(&old, Delta::default()),
    )?;
    assert_eq!(h.1.files.len(), 13);
    let (h, _) = compare(
        &pair,
        true,
        previous(&old, hint("single")),
        Request::default(),
    )?;
    assert!(h.1.full && h.1.complete_window());
    assert_eq!(h.1.files.len(), 15);
    let (h, _) = compare(
        &pair,
        true,
        previous(&old, Delta::default()),
        previous(&old, full()),
    )?;
    assert!(h.1.full && h.1.complete_window());
    assert_eq!(h.1.files.len(), 15);
    Ok(())
}

#[test]
fn an_omitted_file_still_reserves_its_conflict_name() -> Result<()> {
    let mut pair = Pair::new()?;
    configure(&mut pair, true, Some(MIRROR));
    fs::write(pair.host.root.join("file"), "server")?;
    fs::write(pair.guest.root.join("file"), "local")?;
    let (_, (stats, _)) = run(&pair, false, full())?;
    let copy = &stats.conflict_paths[0];
    fs::write(pair.host.root.join(copy), "local")?;
    let (_, (_, initial)) = run(&pair, false, full())?;
    let old = baseline(&initial);
    fs::write(pair.guest.root.join("file"), "local")?;
    let (_, (stats, report)) = compare(
        &pair,
        true,
        previous(&old, Delta::default()),
        previous(&old, hint("file")),
    )?;
    assert_eq!(report.checked, ["file"]);
    assert_eq!(stats.conflicts, 1);
    assert_ne!(&stats.conflict_paths[0], copy);
    assert_eq!(fs::read(pair.guest.root.join(copy))?, b"local");
    Ok(())
}

#[test]
fn late_capacity_change_cannot_authorize_removal_of_a_missing_source_copy() -> Result<()> {
    let mut pair = Pair::new()?;
    configure(&mut pair, true, Some(LIMITED));
    write(&pair.host.root, "current", "abcd", 60)?;
    let (_, (_, initial)) = run(&pair, false, full())?;
    let old = baseline(&initial);
    fs::write(pair.guest.root.join("absent"), "a")?;
    let side = |mut stream: std::net::TcpStream, opts: &Options| {
        sync_windowed(
            &mut stream,
            opts,
            None,
            None,
            &Delta::default(),
            |progress| {
                if opts.is_host && progress.phase == Phase::Finishing {
                    fs::write(opts.root.join("current"), "abc").unwrap();
                }
            },
            &AtomicBool::new(false),
            None,
            true,
            &|| Ok(Some(old.clone())),
        )
        .map(|v| v.0)
    };
    let (host, guest) = pair.run(side, side);
    assert!(host.is_err() && guest.is_err());
    assert_eq!(fs::read(pair.guest.root.join("absent"))?, b"a");
    Ok(())
}

#[test]
fn differing_common_hashes_force_all_selected_files_to_be_checked() -> Result<()> {
    let mut pair = Pair::new()?;
    configure(&mut pair, true, Some(MIRROR));
    fs::write(pair.host.root.join("file"), "before")?;
    run(&pair, true, full())?;
    let history = fs::read_dir(pair.host.state_dir.join("sync"))?
        .flatten()
        .map(|entry| entry.path())
        .find(|p| p.extension().is_some_and(|s| s == "bin"))
        .unwrap();
    let saved = fs::read(&history)?;
    fs::write(pair.host.root.join("file"), "after")?;
    let (_, (_, updated)) = run(&pair, true, full())?;
    fs::write(history, saved)?;
    let old = baseline(&updated);
    let (_, (_, report)) = compare(
        &pair,
        true,
        previous(&old, hint("unrelated")),
        previous(&old, Delta::default()),
    )?;
    assert!(report.full && report.complete_window());
    assert_eq!(report.checked, ["file"]);
    Ok(())
}
