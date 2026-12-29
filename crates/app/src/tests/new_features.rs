use super::*;

fn instant(e: &Engine, enabled: bool) {
    e.edit(|s| {
        s.interval = 900;
        s.instant = enabled;
        Ok(())
    })
    .unwrap();
}

fn settled(e: &Engine, id: &str) -> bool {
    let data = e.inner();
    data.task.is_none()
        && !data.schedule.dirty.iter().any(|(t, _)| t == id)
        && !data.schedule.requested.keys().any(|(t, _)| t == id)
}

#[test]
fn instant_updates_both_directions_without_waiting_for_a_fifteen_minute_tick() {
    let dir = tempdir().unwrap();
    let a = device(dir.path(), "host", port());
    let b = device(dir.path(), "phone", port());
    instant(&a, true);
    instant(&b, false);
    let src = a.platform.inbox.clone();
    let dst = b.platform.shared.join("自分の保存先");
    fs::create_dir(&dst).unwrap();
    let source = add(&a);
    let receive = item(&b, &dst);
    qr(&a, &source, &b, Some(&receive), Direction::Both);
    assert!(!b.settings().instant);
    assert!(
        b.settings().target(&receive).unwrap().devices[0]
            .remote_features
            .unwrap()
            .instant
    );
    let first = Instant::now();
    fs::create_dir_all(src.join("notes")).unwrap();
    for rev in 0..20 {
        fs::write(src.join("notes/editor.md"), rev.to_string()).unwrap();
    }
    wait("instant host to phone", || {
        fs::read_to_string(dst.join("notes/editor.md")).is_ok_and(|s| s == "19")
    });
    let host_time = first.elapsed();
    assert!(host_time < SECOND * 5, "host: {host_time:?}");
    let second = Instant::now();
    fs::write(dst.join("phone.txt"), b"phone").unwrap();
    wait("instant phone to host", || src.join("phone.txt").is_file());
    let phone_time = second.elapsed();
    assert!(phone_time < SECOND * 5, "guest: {phone_time:?}");
    eprintln!("instant host->phone {host_time:?}, phone->host {phone_time:?}");
    wait("settled", || settled(&a, &source) && settled(&b, &receive));
    a.toggle(&source, None, false).unwrap();
    fs::write(src.join("paused"), b"paused").unwrap();
    thread::sleep(SECOND);
    assert!(!dst.join("paused").exists());
    assert!(!a.inner().schedule.dirty.iter().any(|(t, _)| t == &source));
    let resume = Instant::now();
    a.toggle(&source, None, true).unwrap();
    wait("host resume with changes", || dst.join("paused").exists());
    assert!(
        resume.elapsed() < SECOND * 5,
        "resume: {:?}",
        resume.elapsed()
    );
    assert!(Settings::load(&a.platform).unwrap().instant);
    stop(a);
    stop(b);
}

#[test]
fn source_controls_independent_exclusions_per_target_on_each_connection() {
    let dir = tempdir().unwrap();
    let host = device(dir.path(), "host", port());
    let phone = device(dir.path(), "phone", port());
    instant(&host, false);
    instant(&phone, false);
    let src = &host.platform.inbox;
    let dst = &phone.platform.inbox;
    fs::create_dir(src.join(".git")).unwrap();
    fs::write(src.join(".git/HEAD"), "ref: refs/heads/main").unwrap();
    fs::write(src.join(".gitignore"), "*.local\n").unwrap();
    fs::write(src.join("ignore.local"), "left").unwrap();
    fs::write(src.join("keep.txt"), "keep").unwrap();
    fs::write(dst.join("phone.local"), "right").unwrap();
    let h = add(&host);
    let p = add(&phone);
    let elsewhere = dir.path().join("separate");
    fs::create_dir(&elsewhere).unwrap();
    let other = item(&host, &elsewhere);
    host.set_gitignore(&h, true).unwrap();
    phone.set_exclusions(&p, None, Some(true)).unwrap();
    assert!(!host.settings().target(&other).unwrap().gitignore);
    qr(&host, &h, &phone, Some(&p), Direction::Both);
    assert!(dst.join(".git/HEAD").exists() && !dst.join("ignore.local").exists());
    assert!(dst.join("keep.txt").exists() && !src.join("phone.local").exists());
    let settings = Settings::load(&phone.platform).unwrap();
    let saved = settings.target(&p).unwrap();
    assert!(saved.gitignore && !saved.exclude_git);
    assert_eq!(saved.upstream().unwrap().peer, host.id);
    assert!(phone.set_exclusions(&p, Some(false), Some(true)).is_err());
    wait("settled before filter change", || {
        settled(&host, &h) && settled(&phone, &p)
    });
    host.set_exclusions(&h, Some(false), Some(true)).unwrap();
    wait("remote settings and newly allowed files", || {
        let settings = phone.settings();
        let target = settings.target(&p).unwrap();
        !target.gitignore
            && target.exclude_git
            && dst.join("ignore.local").exists()
            && src.join("phone.local").exists()
            && settled(&host, &h)
            && settled(&phone, &p)
    });
    fs::write(src.join(".git/HEAD"), "changed").unwrap();
    fs::write(src.join("marker"), "ok").unwrap();
    phone.request(&p).unwrap();
    wait("second run", || {
        dst.join("marker").exists() && settled(&host, &h) && settled(&phone, &p)
    });
    assert_eq!(
        fs::read(dst.join(".git/HEAD")).unwrap(),
        b"ref: refs/heads/main"
    );
    host.set_exclusions(&h, None, Some(false)).unwrap();
    wait("include git again", || {
        fs::read(dst.join(".git/HEAD")).is_ok_and(|x| x == b"changed")
    });
    assert!(!host.settings().target(&other).unwrap().exclude_git);
    stop(host);
    stop(phone);
}

#[test]
fn confirmed_destination_change_keeps_grant_and_single_file_scope_and_old_contents() {
    let dir = tempdir().unwrap();
    let host = device(dir.path(), "host", port());
    let phone = device(dir.path(), "phone", port());
    fs::write(host.platform.inbox.join("only.txt"), b"one").unwrap();
    fs::write(host.platform.inbox.join("other.txt"), b"never").unwrap();
    let id = item(&host, host.platform.inbox.join("only.txt"));
    let old = add(&phone);
    qr(&host, &id, &phone, Some(&old), Direction::Both);
    let before = phone.settings().target(&old).unwrap().clone();
    let mut next = Profile::new(&phone.platform);
    next.root = phone.platform.shared.join("受信先");
    fs::create_dir(&next.root).unwrap();
    fs::write(next.root.join("private.txt"), "not public").unwrap();
    phone.relocate(&before, next.clone()).unwrap();
    wait("initial fetch in new location", || {
        next.root.join("only.txt").exists()
    });
    let now = Settings::load(&phone.platform)
        .unwrap()
        .target(&old)
        .unwrap()
        .clone();
    assert_eq!(now.devices[0].grant, before.devices[0].grant);
    assert_eq!(now.profile.selected.as_deref(), Some("only.txt"));
    assert_eq!(
        now.folder().unwrap(),
        (next.root.as_path(), Some("only.txt"))
    );
    assert!(phone.platform.inbox.join("only.txt").exists());
    assert!(!next.root.join("other.txt").exists());
    assert!(!host.platform.inbox.join("private.txt").exists());
    assert!(
        phone
            .relocate(&before, Profile::new(&phone.platform))
            .is_err()
    );
    stop(host);
    stop(phone);
}

#[test]
fn cannot_change_filter_or_destination_during_transfer_or_merge_two_destinations() {
    let root = tempdir().unwrap();
    let d = device(root.path(), "pc", port());
    let id = add(&d);
    let target = d.settings().target(&id).unwrap().clone();
    let mut p = Profile::new(&d.platform);
    p.root = root.path().join("duplicate");
    fs::create_dir(&p.root).unwrap();
    d.inner().task = Some(((id.clone(), "partner".into()), Control::default()));
    assert!(d.relocate(&target, p.clone()).is_err());
    assert!(d.set_gitignore(&id, true).is_err());
    d.inner().task = None;
    item(&d, p.root.clone());
    assert!(d.relocate(&target, p).is_err());
    assert_eq!(&target, d.settings().target(&id).unwrap());
    stop(d);
}

#[test]
fn new_targets_and_changes_to_existing_filters_commit_only_after_pairing() {
    let dir = tempdir().unwrap();
    let host = device(dir.path(), "host", port());
    let guest = device(dir.path(), "phone", port());
    let mut new_host = host
        .prepare(Profile::new(&host.platform), Kind::Folder, true)
        .unwrap();
    let new_guest = guest
        .prepare(Profile::new(&guest.platform), Kind::Folder, false)
        .unwrap();
    new_host.item.gitignore = true;
    let first_id = new_host.item.id.clone();
    let second_id = new_guest.item.id.clone();
    host.offer_target(new_host.clone(), Method::Qr, None)
        .unwrap();
    guest.scan_target(Some(new_guest.clone()), None).unwrap();
    host.cancel_pair();
    guest.cancel_pair();
    assert!(host.settings().targets.is_empty() && guest.settings().targets.is_empty());

    let src = &host.platform.inbox;
    let dst = &guest.platform.inbox;
    fs::write(src.join(".gitignore"), "*.secret\n").unwrap();
    fs::write(src.join("one.secret"), "stay").unwrap();
    fs::write(src.join("two.txt"), "copy").unwrap();
    host.offer_target(new_host, Method::Qr, None).unwrap();
    let text = code(&host);
    wait("server", || {
        lan::probe(
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, host.port),
            false,
            &host.id,
        )
        .is_ok()
    });
    guest.scan_target(Some(new_guest), None).unwrap();
    guest.scanned(format!("{}:127.0.0.1", text.rsplit_once(':').unwrap().0));
    wait("second frame", || {
        matches!(host.snapshot().1.pair, PairView::Show { second: true, .. })
    });
    assert!(host.settings().targets.is_empty() && guest.settings().targets.is_empty());
    guest.scanned(code(&host));
    wait("both committed", || {
        dst.join("two.txt").exists() && settled(&host, &first_id) && settled(&guest, &second_id)
    });
    assert!(!dst.join("one.secret").exists());
    assert!(guest.settings().target(&second_id).unwrap().gitignore);
    let mut candidate = host
        .prepare(Profile::new(&host.platform), Kind::Folder, true)
        .unwrap();
    assert_eq!(candidate.item.id, first_id);
    assert!(candidate.item.gitignore);
    candidate.item.gitignore = false;
    host.offer_target(candidate, Method::Qr, None).unwrap();
    host.cancel_pair();
    assert!(host.settings().target(&first_id).unwrap().gitignore);
    let known = guest
        .prepare(Profile::new(&guest.platform), Kind::Folder, false)
        .unwrap();
    assert!(known.item.gitignore);
    stop(host);
    stop(guest);
}

#[test]
fn instant_single_file_follows_both_repository_and_neighbor_rule_changes() {
    let dir = tempdir().unwrap();
    let host = device(dir.path(), "host", port());
    let guest = device(dir.path(), "phone", port());
    instant(&host, true);
    instant(&guest, false);
    let repo = &host.platform.inbox;
    fs::create_dir(repo.join(".git")).unwrap();
    let child = repo.join("lib");
    fs::create_dir(&child).unwrap();
    let file = child.join("private.txt");
    fs::write(&file, "first").unwrap();
    fs::write(repo.join(".gitignore"), "/lib/\n").unwrap();
    let a = item(&host, &file);
    let b = add(&guest);
    host.set_gitignore(&a, true).unwrap();
    qr(&host, &a, &guest, Some(&b), Direction::Both);
    let excluded = || {
        host.settings().target(&a).unwrap().devices[0].excluded
            && guest.settings().target(&b).unwrap().devices[0].excluded
    };
    let dst = guest.platform.inbox.join("private.txt");
    assert!(excluded() && !dst.exists());
    assert!(guest.settings().history[0].totals.excluded);
    fs::write(repo.join(".gitignore"), "/other/\n").unwrap();
    wait("inherited exclusion lifted", || {
        fs::read(&dst).is_ok_and(|x| x == b"first") && !excluded()
    });
    fs::write(child.join(".gitignore"), "private.txt\n").unwrap();
    wait("sibling rules reloaded", excluded);
    fs::write(&file, "second").unwrap();
    thread::sleep(SECOND);
    assert_eq!(fs::read(&dst).unwrap(), b"first");
    fs::remove_file(child.join(".gitignore")).unwrap();
    wait("local exclusion lifted", || {
        fs::read(&dst).is_ok_and(|x| x == b"second") && !excluded()
    });
    assert!(!guest.platform.inbox.join(".gitignore").exists());
    stop(host);
    stop(guest);
}

#[test]
fn one_way_instant_sync_rechecks_newly_allowed_files_on_both_sides() {
    let dir = tempdir().unwrap();
    let host = device(dir.path(), "host", port());
    let guest = device(dir.path(), "phone", port());
    instant(&host, true);
    instant(&guest, false);
    let src = host.platform.inbox.join("docs");
    let dst = guest.platform.inbox.join("docs");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();
    fs::write(src.join(".gitignore"), "*.local\n").unwrap();
    fs::write(src.join("x.local"), "allowed later").unwrap();
    fs::write(dst.join("private"), "never send").unwrap();
    let a = add(&host);
    let b = add(&guest);
    host.set_gitignore(&a, true).unwrap();
    qr(&host, &a, &guest, Some(&b), Direction::Phone);
    assert!(dst.join(".gitignore").exists());
    assert!(!dst.join("x.local").exists());
    wait("initial rules applied", || {
        settled(&host, &a) && settled(&guest, &b)
    });
    let now = Instant::now();
    fs::write(src.join(".gitignore"), "/.gitignore\n").unwrap();
    // The sender stopped excluding x.local. The stale receiver rule must
    // not veto the transfer, even though the new rule excludes itself.
    wait("sender rule lifted", || dst.join("x.local").exists());
    assert_eq!(fs::read(dst.join(".gitignore")).unwrap(), b"*.local\n");
    assert!(now.elapsed() < SECOND * 6);
    assert!(!src.join("private").exists());
    stop(host);
    stop(guest);
}

#[test]
fn incoming_rule_update_triggers_one_way_reconciliation() {
    let dir = tempdir().unwrap();
    let host = device(dir.path(), "host", port());
    let guest = device(dir.path(), "phone", port());
    instant(&host, false);
    instant(&guest, true);
    let src = &guest.platform.inbox;
    let dst = &host.platform.inbox;
    fs::write(src.join(".gitignore"), "*.local\n").unwrap();
    fs::write(src.join("x.local"), "newly permitted").unwrap();
    let a = add(&host);
    let b = add(&guest);
    guest.set_gitignore(&b, true).unwrap();
    qr(&host, &a, &guest, Some(&b), Direction::Pc);
    assert!(!dst.join("x.local").exists());
    wait("initial rules applied", || {
        settled(&host, &a) && settled(&guest, &b)
    });
    let now = Instant::now();
    fs::write(src.join(".gitignore"), "").unwrap();
    wait("incoming rule applied", || dst.join("x.local").exists());
    assert!(now.elapsed() < SECOND * 5);
    assert_eq!(fs::read(dst.join("x.local")).unwrap(), b"newly permitted");
    stop(host);
    stop(guest);
}
