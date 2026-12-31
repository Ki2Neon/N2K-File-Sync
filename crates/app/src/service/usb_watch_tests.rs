//! Physical AOA is replaced only at the byte-stream boundary. Both endpoints
//! use the app's device keys, TLS, resume validation, manifest and file code.
use super::*;
use phone::{available, batch, choose};
use std::{fs, net::TcpListener, path::Path};
use tempfile::tempdir;

fn node(dir: &Path, name: &str) -> Arc<Engine> {
    let home = dir.join(name);
    let platform = Platform {
        state: home.join("state"),
        inbox: home.join("Sync"),
        shared: home.clone(),
        device: name.into(),
        all_files: true,
        lan: true,
        usb: true,
        dark: false,
        resident: true,
        resident_error: String::new(),
    };
    fs::create_dir_all(&platform.state).unwrap();
    fs::create_dir_all(&platform.inbox).unwrap();
    Engine::new(platform, lan::test_port()).unwrap()
}

fn pair(dir: &Path) -> (Arc<Engine>, Arc<Engine>) {
    let host = node(dir, "PC");
    let phone = node(dir, "phone");
    // Deliberately enable instant mode only on the PC. Two targets share a
    // peer; the wrong one must not be scanned just because the cable matches.
    host.inner().prefs.instant = true;
    for name in ["notes", "photos"] {
        let add = |e: &Engine| {
            let mut profile = Profile::new(&e.platform);
            profile.root.push(name);
            fs::create_dir(&profile.root).unwrap();
            e.add(profile).unwrap()
        };
        let a = add(&host);
        let b = add(&phone);
        let grant = random_hex(16).unwrap();
        let bind = |e: &Engine, other: &Engine, local: &str, remote: &str, host: bool| {
            let remote_features = other.settings().target(remote).unwrap().features(!host);
            let mut data = e.inner();
            data.prefs.target_mut(local).unwrap().devices.push(Binding {
                peer: other.id.clone(),
                name: other.platform.device.clone(),
                mobile: host,
                rules: Default::default(),
                keep_expired: false,
                range_revision: Default::default(),
                via: None,
                peer_root: None,
                source: Some(host),
                prefer_source: true,
                remote: remote.to_owned(),
                grant: grant.clone(),
                remote_features: Some(remote_features),
                host,
                direction: Direction::Both,
                link: Link::Usb,
                address: String::new(),
                port: lan::DEFAULT_PORT,
                usb_key: None,
                enabled: true,
                excluded: false,
                last: None,
            });
            data.schedule.next.insert(
                (local.into(), other.id.clone()),
                Instant::now() + SECOND * 900,
            );
        };
        bind(&host, &phone, &a, &b, true);
        bind(&phone, &host, &b, &a, false);
    }
    (host, phone)
}

fn exchange(host: &Engine, phone: &Engine, selected: Option<&Key>, during: impl FnOnce()) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (server, _) = listener.accept().unwrap();
    thread::scope(|scope| {
        let a = scope.spawn(move || {
            let control = Control::default();
            let server = control.attach(server).unwrap();
            host.incoming(server, None, &control, selected)
        });
        let b = scope.spawn(move || {
            let control = Control::default();
            let client = control.attach(client).unwrap();
            phone.watch_phone(client, &control)
        });
        during();
        a.join().unwrap().unwrap();
        b.join().unwrap().unwrap();
    });
}

#[test]
fn pc_change_during_idle_query_reuses_tls_and_only_scans_the_affected_item() {
    let dir = tempdir().unwrap();
    let (host, phone) = pair(dir.path());
    let other = host.platform.inbox.join("photos/unrelated");
    fs::write(other, b"not due").unwrap();
    let id = host.settings().targets[0].id.clone();
    exchange(&host, &phone, None, || {
        let now = Instant::now();
        while phone.inner().schedule.usb_watch.peer.is_none() {
            assert!(now.elapsed() < SECOND * 4);
            thread::sleep(Duration::from_millis(10));
        }
        thread::sleep(Duration::from_millis(650));
        assert!(host.settings().history.is_empty() && phone.settings().history.is_empty());
        assert!(!phone.platform.inbox.join("photos/unrelated").exists());
        fs::write(host.platform.inbox.join("notes/today"), b"change").unwrap();
        host.inner().mark_changed(Some(&id));
    });
    assert_eq!(
        fs::read(phone.platform.inbox.join("notes/today")).unwrap(),
        b"change"
    );
    assert!(!phone.platform.inbox.join("photos/unrelated").exists());
    assert_eq!(host.settings().history.len(), 1);
    assert!(host.inner().schedule.dirty.is_empty());
}

#[test]
fn manual_usb_choice_and_queued_phone_edit_resume_the_right_binding() {
    let dir = tempdir().unwrap();
    let (host, phone) = pair(dir.path());
    let item = host.settings().targets[1].id.clone();
    let notes = phone.settings().targets[0].id.clone();
    fs::write(phone.platform.inbox.join("notes/a"), b"phone").unwrap();
    fs::write(host.platform.inbox.join("photos/b"), b"pc").unwrap();
    phone.inner().mark_changed(Some(&notes));
    host.inner().prefs.resident = false;
    host.request(&item).unwrap();
    exchange(&host, &phone, Some(&(item, phone.id.clone())), || {});
    assert_eq!(
        fs::read(phone.platform.inbox.join("photos/b")).unwrap(),
        b"pc"
    );
    assert!(!host.platform.inbox.join("notes/a").exists());
    assert!(host.inner().schedule.requested.is_empty());
    host.inner().prefs.resident = true;
    exchange(&host, &phone, None, || {});
    assert_eq!(
        fs::read(host.platform.inbox.join("notes/a")).unwrap(),
        b"phone"
    );
}

#[test]
fn another_transfer_closes_the_idle_wait_without_consuming_a_change() {
    let dir = tempdir().unwrap();
    let (host, phone) = pair(dir.path());
    host.inner().mark_changed(None);
    host.inner().task = Some((("another".into(), "peer".into()), Control::default()));
    exchange(&host, &phone, None, || {});
    assert_eq!(host.inner().schedule.dirty.len(), 2);
    assert!(phone.settings().history.is_empty());
    assert!(host.settings().history.is_empty());
}

#[test]
fn a_hot_directory_cannot_starve_a_second_change_or_a_manual_usb_request() {
    let dir = tempdir().unwrap();
    let (host, phone) = pair(dir.path());
    let now = Instant::now();
    host.inner().mark_changed(None);
    let mut data = phone.inner();
    let (sent, _) = batch(&mut data, &host.id);
    let a = (data.prefs.targets[0].id.clone(), host.id.clone());
    let b = (data.prefs.targets[1].id.clone(), host.id.clone());
    data.schedule.next.insert(a.clone(), now + SECOND * 900);
    data.schedule.next.insert(b.clone(), now + SECOND * 600);
    let changed = notices(&host.inner(), &phone.id, &sent, None);
    assert_eq!(choose(&mut data, &host.id, &sent, &changed, now), Some(b));
    let first = host.settings().targets[0].id.clone();
    host.request(&first).unwrap();
    let manual = notices(&host.inner(), &phone.id, &sent, None);
    assert_eq!(choose(&mut data, &host.id, &sent, &manual, now), Some(a));
}

#[test]
fn periodic_mode_idles_without_scanning_and_detects_a_new_pc_setting() {
    let dir = tempdir().unwrap();
    let (host, phone) = pair(dir.path());
    host.inner().prefs.instant = false;
    {
        let mut data = phone.inner();
        for t in &mut data.prefs.targets {
            t.devices[0].remote_features = Some(Features::default());
        }
        assert!(!batch(&mut data, &host.id).1);
    }
    let source = host.platform.inbox.join("notes/new");
    let received = phone.platform.inbox.join("notes/new");
    fs::write(source, b"pending").unwrap();
    exchange(&host, &phone, None, || {});
    assert!(!received.exists());
    assert!(host.settings().history.is_empty() && phone.settings().history.is_empty());
    {
        let data = phone.inner();
        let at = data.last_usb_check.unwrap();
        assert!(!available(&data, at + SECOND * 5));
        assert!(available(&data, at + SECOND * 6));
    }
    host.edit(|s| {
        s.instant = true;
        Ok(())
    })
    .unwrap();
    exchange(&host, &phone, None, || {});
    assert_eq!(fs::read(received).unwrap(), b"pending");
    let mut data = phone.inner();
    assert!(batch(&mut data, &host.id).1);
    let at = data.last_usb_check.unwrap();
    assert!(available(&data, at + SECOND));
}

#[test]
fn notification_cannot_bypass_resume_or_change_its_authorized_direction() {
    let dir = tempdir().unwrap();
    let (host, phone) = pair(dir.path());
    host.inner().mark_changed(None);
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (server, _) = listener.accept().unwrap();
    thread::scope(|scope| {
        let result = scope.spawn(|| {
            let control = Control::default();
            let server = control.attach(server).unwrap();
            host.incoming(server, None, &control, None)
        });
        let ctl = Control::default();
        let client = ctl.attach(client).unwrap();
        let mut session = phone
            .connect_peer(client, Link::Usb, &host.id, &ctl)
            .unwrap()
            .authenticate(&host.id)
            .unwrap();
        let target = &phone.settings().targets[0];
        let b = &target.devices[0];
        send(
            &mut session,
            &Hello::UsbWatch {
                grants: vec![b.grant.clone()],
            },
        )
        .unwrap();
        assert_eq!(
            read::<_, Notice>(&mut session).unwrap().grants,
            std::slice::from_ref(&b.grant)
        );
        send(
            &mut session,
            &Hello::Resume {
                host: b.remote.clone(),
                guest: target.id.clone(),
                grant: b.grant.clone(),
                direction: Direction::Phone,
                features: Some(Features::default()),
                registrations: true,
            },
        )
        .unwrap();
        assert!(matches!(read(&mut session).unwrap(), Reply::Unavailable));
        assert!(result.join().unwrap().is_err());
    });
    assert!(host.settings().history.is_empty());
    assert_eq!(host.inner().schedule.dirty.len(), 2);
}

#[test]
fn ignores_legacy_stale_paused_unrelated_or_unrequested_bindings() {
    let dir = tempdir().unwrap();
    let (host, phone) = pair(dir.path());
    let now = Instant::now();
    let mut data = phone.inner();
    assert!(available(&data, now));
    assert!(batch(&mut data, "wrong-peer").0.is_empty());
    data.prefs.targets[0].devices[0].remote_features = None;
    data.prefs.targets[1].enabled = false;
    assert!(!available(&data, now));
    assert!(batch(&mut data, &host.id).0.is_empty());
    data.prefs.instant = true;
    assert!(!available(&data, now));
    data.prefs.targets[1].enabled = true;
    let (grants, immediate) = batch(&mut data, &host.id);
    assert!(immediate);
    assert_eq!(grants.len(), 1);
    let mut pc = host.inner();
    pc.mark_changed(None);
    let ready = notices(&pc, &phone.id, &grants, None);
    assert_eq!(ready.grants, grants);
    assert!(notices(&pc, "wrong-peer", &grants, None).grants.is_empty());
    pc.prefs.targets[1].devices[0].enabled = false;
    assert!(notices(&pc, &phone.id, &grants, None).grants.is_empty());
    assert!(choose(&mut data, &host.id, &[], &ready, now).is_none());
    data.prefs.targets[1].devices[0].grant = random_hex(16).unwrap();
    assert!(choose(&mut data, &host.id, &grants, &ready, now).is_none());
    data.prefs.targets[1].devices[0].grant = grants[0].clone();
    data.prefs.resident = false;
    assert!(choose(&mut data, &host.id, &grants, &ready, now).is_none());
    data.prefs.resident = true;
    data.schedule.usb_watch.peer = Some("different".into());
    data.last_usb_check = Some(now - SECOND * 2);
    assert!(!available(&data, now));
    data.last_usb_check = None; // Android's cable-change event
    assert!(available(&data, now));
    data.schedule.next.clear();
    assert!(!available(&data, now)); // normal sync takes priority
}

#[test]
fn query_frames_rotate_within_the_control_bound_and_busy_watchdogs_spare_transfers() {
    let dir = tempdir().unwrap();
    let (host, phone) = pair(dir.path());
    let mut data = phone.inner();
    let original = data.prefs.targets[0].clone();
    for _ in 0..BATCH {
        let mut added = original.clone();
        added.id = random_hex(16).unwrap();
        added.devices[0].grant = random_hex(16).unwrap();
        data.prefs.targets.push(added);
    }
    let (first, _) = batch(&mut data, &host.id);
    assert_eq!(first.len(), BATCH);
    let mut buf = vec![];
    send(
        &mut buf,
        &Hello::UsbWatch {
            grants: first.clone(),
        },
    )
    .unwrap();
    assert!(buf.len() < CONTROL_MAX);
    let (later, _) = batch(&mut data, &host.id);
    assert!(!first.contains(&later[0]) && !first.contains(&later[1]));
    let ctl = Control::default();
    let now = Instant::now();
    data.schedule.usb_watch.active = Some((ctl.clone(), now));
    data.task = Some(((original.id, host.id.clone()), ctl.clone()));
    assert!(!available(&data, now));
    assert!(ctl.check().is_ok());
    data.task = None;
    assert!(!available(&data, now));
    assert!(ctl.check().is_err());
}

#[test]
fn usb_watch_reports_a_pending_registration_without_exchanging_files() {
    let dir = tempfile::tempdir().unwrap();
    let (host, phone) = pair(dir.path());
    host.attach_item(
        &phone.id,
        Some(host.prepare_clipboard(Clipboard::default()).unwrap()),
    )
    .unwrap();
    exchange(&host, &phone, None, || {});
    let (_, status) = phone.snapshot();
    let notice = status.registrations().next().expect("USB registration");
    assert_eq!(notice.peer(), host.id);
    assert_eq!(notice.label(), "クリップボード");
    assert_eq!(phone.settings().targets.len(), 2);
    assert!(phone.settings().history.is_empty());
    assert!(matches!(status.pair, PairView::None));
    host.cancel_pair();
    exchange(&host, &phone, None, || {});
    assert!(phone.snapshot().1.registrations().next().is_none());
    assert!(phone.review_registration(notice).is_err());
}
