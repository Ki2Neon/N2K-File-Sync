use super::*;
use n2k_sync::IndexedFile;
use std::fs;

fn fixture(dir: &Path) -> Result<(Platform, Target)> {
    let info = Platform {
        state: dir.join("state"),
        inbox: dir.join("work"),
        shared: dir.to_owned(),
        device: "test".into(),
        all_files: true,
        lan: true,
        usb: false,
        dark: false,
        resident: true,
        resident_error: String::new(),
    };
    fs::create_dir_all(&info.state)?;
    fs::create_dir_all(&info.inbox)?;
    let mut t = Target::create(&info, Profile::new(&info))?;
    t.devices.push(Binding {
        peer: "one".into(),
        name: "one".into(),
        mobile: false,
        rules: Default::default(),
        keep_expired: false,
        range_revision: Default::default(),
        via: None,
        peer_root: None,
        source: Some(true),
        prefer_source: true,
        remote: "other".into(),
        grant: "grant1".into(),
        host: true,
        direction: Direction::Both,
        link: Link::Lan,
        address: "127.0.0.1".into(),
        port: 38765,
        usb_key: None,
        remote_features: Some(t.features(true)),
        excluded: false,
        enabled: true,
        last: Some("done".into()),
    });
    Ok((info, t))
}

fn details(p: &Platform, path: &str) -> Result<DeltaReport> {
    let source = p.inbox.join(path);
    let bytes = fs::read(&source)?;
    Ok(DeltaReport {
        files: vec![IndexedFile {
            path: path.to_owned(),
            size: bytes.len() as u64,
            modified: Some(source.metadata()?.modified()?),
            hash: *blake3::hash(&bytes).as_bytes(),
            blocks: vec![],
        }],
        ..Default::default()
    })
}

fn done(db: &Index, t: &Target, which: usize) -> Result<Delta> {
    let ticket = db.begin(t, &t.devices[which], false, None, false)?;
    let delta = ticket.delta.clone();
    db.finish(ticket, t, &DeltaReport::default(), false)?;
    Ok(delta)
}

#[test]
fn a_window_expires_without_events_and_never_skips_an_edited_setting() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (p, mut t) = fixture(dir.path())?;
    let index = Index::open(&p.state)?;
    t.devices[0].direction = Direction::Phone;
    t.devices[0].rules.days = Some(7);
    let b = &t.devices[0];
    assert!(done(&index, &t, 0)?.full);
    let source_time = SystemTime::now();
    let report = DeltaReport {
        full: true,
        source_time: Some(source_time),
        source_files: Some(vec![n2k_sync::SourceFile {
            path: "a".into(),
            size: 1,
            modified: source_time - Duration::from_secs(7 * 86400 - 60),
            selected: true,
        }]),
        ..Default::default()
    };
    let options = inventory_options(&t, &p);
    let control = Control::default();
    let update = |started| {
        index.reconcile_copies(Reconcile {
            target: &t,
            device: b,
            options: &options,
            report: &report,
            started,
            source_times: HashMap::new(),
            peer_root: [1; 32],
            control: &control,
            counts: &mut (0, 0),
        })
    };
    update(Instant::now())?;
    assert!(!done(&index, &t, 0)?.full);
    update(Instant::now() - Duration::from_secs(90))?;
    assert!(done(&index, &t, 0)?.full);
    update(Instant::now())?;
    t.devices[0].rules.days = Some(8);
    assert!(done(&index, &t, 0)?.full);
    t.devices[0].rules.days = None;
    assert!(done(&index, &t, 0)?.full);
    Ok(())
}

#[test]
fn old_inventory_and_other_roots_never_grant_directory_deletion() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (p, mut t) = fixture(dir.path())?;
    t.devices[0].direction = Direction::Pc;
    t.devices[0].source = Some(false);
    t.devices[0].rules.days = Some(1);
    let b = &t.devices[0];
    let old = p.inbox.join("old");
    fs::create_dir(&old)?;
    let index = Index::open(&p.state)?;
    index.walk(&t, &p, |_| Ok(()))?;
    index
        .db
        .lock()
        .unwrap()
        .execute("DROP TABLE directory_copies", [])?;
    drop(index);

    // Upgrading an index with a known directory cannot prove its origin.
    let index = Index::open(&p.state)?;
    let options = inventory_options(&t, &p);
    let report = DeltaReport {
        full: true,
        source_time: Some(SystemTime::now()),
        source_files: Some(vec![]),
        out_of_range_dirs: vec!["old".into()],
        ..Default::default()
    };
    let check = || -> Result<()> {
        let mut counts = (0, 0);
        index.reconcile_copies(Reconcile {
            target: &t,
            device: b,
            options: &options,
            report: &report,
            peer_root: [1; 32],
            started: Instant::now(),
            source_times: HashMap::new(),
            control: &Control::default(),
            counts: &mut counts,
        })?;
        assert_eq!(counts, (0, 0));
        assert!(old.is_dir());
        assert!(
            !index
                .db
                .lock()
                .unwrap()
                .prepare("SELECT 1 FROM directory_copies")?
                .exists([])?
        );
        Ok(())
    };
    check()?;
    index.db.lock().unwrap().execute(
        "INSERT INTO directory_copies(id,grant_id,peer_root,path,version) VALUES(?,?,?,'old',?)",
        params![t.id, b.grant, [2u8; 32], [3u8; 32]],
    )?;
    check()
}

#[test]
fn switching_git_exclusion_or_source_reconciles_before_idle_sync() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (p, mut t) = fixture(dir.path())?;
    t.gitignore = true;
    fs::create_dir(p.inbox.join(".git"))?;
    fs::write(p.inbox.join(".git/config"), b"settings")?;
    let db = Index::open(&p.state)?;
    let check = |target: &Target, source_is_host| -> Result<bool> {
        let policy = n2k_sync::Policy {
            source_is_host,
            exclude_git: target.exclude_git,
            prefer_source: true,
        };
        let ticket = db.begin(target, &target.devices[0], true, Some(policy), false)?;
        let full = ticket.delta.full;
        db.finish(ticket, target, &DeltaReport::default(), false)?;
        Ok(full)
    };
    let indexed = || -> Result<bool> {
        Ok(db
            .db
            .lock()
            .unwrap()
            .prepare("SELECT 1 FROM entries WHERE path='.git/config'")?
            .exists([])?)
    };
    db.walk(&t, &p, |_| Ok(()))?;
    assert!(indexed()? && check(&t, true)?);
    assert!(!check(&t, true)?);
    t.exclude_git = true;
    db.walk(&t, &p, |_| Ok(()))?;
    assert!(!indexed()? && check(&t, true)?);
    assert!(!check(&t, true)?);
    assert!(check(&t, false)?);
    assert!(!check(&t, false)?);
    Ok(())
}

#[test]
fn missed_events_and_stopped_edits_only_queue_changed_names() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (p, t) = fixture(dir.path())?;
    fs::create_dir(p.inbox.join("sub"))?;
    fs::write(p.inbox.join("stable"), "untouched")?;
    fs::write(p.inbox.join("sub/gone"), "removed while stopped")?;
    fs::write(p.inbox.join("sub/note"), "before")?;
    let index = Index::open(&p.state)?;
    assert!(index.walk(&t, &p, |_| Ok(()))?);
    assert!(done(&index, &t, 0)?.full);
    assert!(!index.walk(&t, &p, |_| Ok(()))?);
    assert!(done(&index, &t, 0)?.paths.is_empty());
    drop(index);
    fs::remove_file(p.inbox.join("sub/gone"))?;
    fs::write(p.inbox.join("sub/note"), "new")?;
    fs::write(p.inbox.join("sub/add"), "created")?;
    let index = Index::open(&p.state)?;
    assert!(index.walk(&t, &p, |_| Ok(()))?);
    let mut delta = done(&index, &t, 0)?;
    delta.paths.sort();
    assert!(!delta.full);
    assert_eq!(delta.paths, ["sub/add", "sub/gone", "sub/note"]);
    fs::write(p.inbox.join("sub/note"), "notification lost")?;
    index
        .db
        .lock()
        .unwrap()
        .execute("UPDATE folders SET due=0 WHERE path='sub'", [])?;
    assert!(index.attributes(&t, &p, || Ok(()))?);
    assert_eq!(done(&index, &t, 0)?.paths, ["sub/note"]);
    assert!(!index.attributes(&t, &p, || Ok(()))?);
    assert!(done(&index, &t, 0)?.paths.is_empty());
    Ok(())
}

#[test]
fn persisted_audit_finds_identical_length_and_time_and_yields() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (p, t) = fixture(dir.path())?;
    let f = p.inbox.join("kept");
    fs::write(&f, b"aaaa")?;
    let index = Index::open(&p.state)?;
    index.walk(&t, &p, |_| Ok(()))?;
    let ticket = index.begin(&t, &t.devices[0], false, None, false)?;
    index.finish(ticket, &t, &details(&p, "kept")?, false)?;
    let modified = f.metadata()?.modified()?;
    fs::write(&f, b"bbbb")?;
    File::options()
        .write(true)
        .open(f)?
        .set_modified(modified)?;
    assert!(!index.walk(&t, &p, |_| Ok(()))?);
    index
        .db
        .lock()
        .unwrap()
        .execute("UPDATE entries SET due=0", [])?;
    drop(index);
    let index = Index::open(&p.state)?;
    let mut bytes = 0;
    assert!(index.audit(&t, &p, |n| {
        bytes += n;
        Ok(())
    })?);
    assert_eq!(bytes, 4);
    assert_eq!(done(&index, &t, 0)?.paths, ["kept"]);
    assert!(!index.audit(&t, &p, |_| panic!("already checked"))?);
    Ok(())
}

#[test]
fn generation_is_durable_per_binding_including_edits_during_transfer() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (p, mut t) = fixture(dir.path())?;
    t.devices.push(Binding {
        peer: "two".into(),
        grant: "grant2".into(),
        ..t.devices[0].clone()
    });
    let index = Index::open(&p.state)?;
    index.walk(&t, &p, |_| Ok(()))?;
    assert!(done(&index, &t, 0)?.full && done(&index, &t, 1)?.full);
    let hint = (t.id.clone(), Some("a".into()));
    index.record(std::slice::from_ref(&hint))?;
    let ticket = index.begin(&t, &t.devices[0], false, None, false)?;
    assert_eq!(ticket.delta.paths, ["a"]);
    index.record(&[hint])?;
    index.finish(ticket, &t, &DeltaReport::default(), false)?;
    assert_eq!(done(&index, &t, 0)?.paths, ["a"]);
    assert!(done(&index, &t, 0)?.paths.is_empty());
    drop(index);
    let index = Index::open(&p.state)?;
    assert_eq!(done(&index, &t, 1)?.paths, ["a"]);
    fs::write(p.inbox.join("missed"), b"new")?;
    let ticket = index.begin(&t, &t.devices[0], false, None, true)?;
    assert!(ticket.delta.full);
    index.finish(ticket, &t, &details(&p, "missed")?, false)?;
    assert_eq!(done(&index, &t, 1)?.paths, ["missed"]);
    index.record(&[(t.id.clone(), None)])?;
    assert!(done(&index, &t, 0)?.full);
    Ok(())
}

#[test]
fn interrupted_session_and_corrupt_cache_require_full_and_keep_state() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (p, t) = fixture(dir.path())?;
    let db = Index::open(&p.state)?;
    done(&db, &t, 0)?;
    assert!(!db.begin(&t, &t.devices[0], false, None, false)?.delta.full);
    drop(db);
    let db = Index::open(&p.state)?;
    assert!(done(&db, &t, 0)?.full);
    assert!(!done(&db, &t, 0)?.full);
    drop(db);
    fs::write(p.state.join("inventory.sqlite3"), b"damaged")?;
    fs::write(p.state.join("settings.json"), b"unrelated")?;
    let recovered = Index::open(&p.state)?;
    assert!(done(&recovered, &t, 0)?.full);
    assert_eq!(fs::read(p.state.join("settings.json"))?, b"unrelated");
    Ok(())
}

#[test]
fn incomplete_listing_never_means_deleted_and_rules_invalidate_scope() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (p, mut t) = fixture(dir.path())?;
    t.gitignore = true;
    fs::write(p.inbox.join("keep"), "ok")?;
    fs::write(p.inbox.join(".gitignore"), "*.local\n")?;
    fs::write(p.inbox.join("hide.local"), "secret")?;
    let db = Index::open(&p.state)?;
    db.walk(&t, &p, |_| Ok(()))?;
    done(&db, &t, 0)?;
    assert!(
        !db.db
            .lock()
            .unwrap()
            .prepare("SELECT 1 FROM entries WHERE path='hide.local'")?
            .exists([])?
    );
    fs::remove_file(p.inbox.join("keep"))?;
    assert!(db.walk(&t, &p, |_| bail!("abort")).is_err());
    assert!(done(&db, &t, 0)?.paths.is_empty());
    fs::write(p.inbox.join(".gitignore"), "")?;
    db.walk(&t, &p, |_| Ok(()))?;
    assert!(done(&db, &t, 0)?.full);
    Ok(())
}

#[test]
fn first_patrol_detects_new_permissions_even_when_the_rule_itself_is_ignored() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (p, mut t) = fixture(dir.path())?;
    t.gitignore = true;
    fs::create_dir(p.inbox.join("sub"))?;
    let file = p.inbox.join("sub/.gitignore");
    fs::write(&file, ".gitignore\nprivate\n")?;
    let db = Index::open(&p.state)?;
    db.walk(&t, &p, |_| Ok(()))?;
    done(&db, &t, 0)?;
    // The previously excluded file exists only on the peer, so no local
    // attribute changes can give away the updated rule.
    fs::write(&file, ".gitignore\n")?;
    db.db
        .lock()
        .unwrap()
        .execute("UPDATE folders SET due=0", [])?;
    assert!(db.due(&t.id)?);
    assert!(db.attributes(&t, &p, || Ok(()))?);
    let delta = done(&db, &t, 0)?;
    assert!(!delta.full);
    assert_eq!(delta.paths, ["sub"]);
    assert!(!db.due(&t.id)?);
    Ok(())
}

#[test]
fn receipt_without_local_notifications_survives_restart_without_rehashing() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (p, t) = fixture(dir.path())?;
    let db = Index::open(&p.state)?;
    db.walk(&t, &p, |_| Ok(()))?;
    let ticket = db.begin(&t, &t.devices[0], false, None, false)?;
    fs::create_dir(p.inbox.join("incoming"))?;
    fs::write(p.inbox.join("incoming/file"), "delivered")?;
    let mut report = details(&p, "incoming/file")?;
    report.received = vec!["incoming".into(), "incoming/file".into()];
    db.finish(ticket, &t, &report, false)?;
    drop(db);
    let db = Index::open(&p.state)?;
    assert!(!db.walk(&t, &p, |_| Ok(()))?);
    let delta = done(&db, &t, 0)?;
    assert!(!delta.full && delta.paths.is_empty());
    Ok(())
}
