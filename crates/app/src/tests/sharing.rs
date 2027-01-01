use super::*;

fn registered(root: &Path) -> (Arc<Engine>, Arc<Engine>, String, String) {
    let port = port();
    let host = device(root, "desktop", port);
    let guest = device(root, "client", port);
    let a = add(&host);
    let b = add(&guest);
    host.offer(&a, Method::Code, Direction::Both, None).unwrap();
    guest.join(&b, code(&host)).unwrap();
    wait("both enrolled", || {
        [(&host, &a), (&guest, &b)].iter().all(|(e, id)| {
            e.settings()
                .target(id)
                .unwrap()
                .devices
                .first()
                .is_some_and(|b| b.last.is_some())
        })
    });
    (host, guest, a, b)
}

fn choose_folder(e: &Engine, root: &Path) -> Result<()> {
    fs::create_dir_all(root)?;
    wait("choose folder", || {
        matches!(
            e.snapshot().1.pair,
            PairView::Destination { .. } | PairView::Failed(_)
        )
    });
    if let PairView::Destination { expires, .. } = e.snapshot().1.pair {
        let mut profile = Profile::new(&e.platform);
        profile.root = root.to_path_buf();
        e.choose_destination(expires, SaveTo::Folder { profile }, false);
    }
    Ok(())
}

fn paired(engine: &Engine) -> String {
    wait("approval", || match engine.snapshot().1.pair {
        PairView::Failed(reason) => panic!("{}: {reason}", engine.platform.device),
        PairView::Done(..) => true,
        _ => false,
    });
    let PairView::Done(id, _) = engine.snapshot().1.pair else {
        unreachable!()
    };
    id
}

#[test]
fn new_grant_requires_both_selections_and_preserves_stopped_item() -> Result<()> {
    let temp = tempdir()?;
    let (host, guest, a, b) = registered(temp.path());
    let grant = host.settings().target(&a)?.devices[0].grant.clone();
    host.toggle(&a, None, false)?;
    guest.toggle(&b, None, false)?;
    let folder = temp.path().join("photos");
    fs::create_dir_all(&folder)?;
    let mut profile = Profile::new(&guest.platform);
    profile.root = folder.clone();
    let pending = guest.prepare(profile, Kind::Folder, true)?;
    guest.attach_item(&host.id, Some(pending))?;
    assert_eq!(host.settings().targets.len(), 1);
    assert!(host.attach_item(&"d".repeat(64), None).is_err());
    host.attach_item(&guest.id, None)?;
    choose_folder(&host, &temp.path().join("received"))?;
    let recv = paired(&host);
    let send = paired(&guest);
    let registered = host.settings();
    let received = registered.target(&recv)?;
    assert_ne!(received.devices[0].grant, grant);
    assert_eq!(received.devices[0].remote, send);
    assert_eq!(registered.target(&a)?.devices[0].grant, grant);
    assert!(!registered.target(&a)?.enabled);
    fs::write(folder.join("new"), "current")?;
    fs::write(guest.platform.inbox.join("paused"), "stopped")?;
    guest.request(&send)?;
    wait("independent new grant", || {
        received.profile.root.join("new").exists()
    });
    assert!(!host.platform.inbox.join("paused").exists());
    assert!(guest.request(&b).is_err());
    let port = guest.port;
    stop(guest);
    let guest = device(temp.path(), "client", port);
    assert!(!guest.settings().target(&b)?.enabled);
    assert!(guest.request(&b).is_err());
    assert!(!host.platform.inbox.join("paused").exists());
    guest.toggle(&b, None, true)?;
    host.toggle(&a, None, true)?;
    guest.request(&b)?;
    wait("explicit resume", || {
        host.platform.inbox.join("paused").exists()
    });
    stop(host);
    stop(guest);
    Ok(())
}

fn age(path: &Path, days: u32) -> Result<()> {
    File::options().write(true).open(path)?.set_modified(
        std::time::SystemTime::now() - Duration::from_secs(u64::from(days) * 86400),
    )?;
    Ok(())
}

fn backup_pending(e: &Engine, root: &Path, release: bool) -> Result<PairTarget> {
    let mut p = Profile::new(&e.platform);
    p.root = root.to_path_buf();
    let mut t = e.prepare(
        p,
        if root.is_file() {
            Kind::File
        } else {
            Kind::Folder
        },
        true,
    )?;
    t.item.sharing = Sharing::Backup(30);
    t.item.free_space = release;
    Ok(t)
}

fn backup_pair(
    host: &Arc<Engine>,
    guest: &Arc<Engine>,
    pending: PairTarget,
    dst: &Path,
) -> Result<(String, String)> {
    host.offer_target(pending, Method::Qr, None)?;
    scan_invitation(host, guest, None);
    choose_folder(guest, dst)?;
    let a = paired(host);
    let b = paired(guest);
    wait("backup confirmed", || {
        [(&host, &a), (&guest, &b)].iter().all(|(e, id)| {
            let (prefs, status) = e.snapshot();
            let binding = prefs.target(id).unwrap().devices.last().unwrap();
            if let Some(err) = status.error(id, &binding.peer) {
                panic!("backup error {err}");
            }
            binding.last.is_some()
        })
    });
    Ok((a, b))
}

#[test]
fn backup_keeps_versions_only_releases_verified_expired_regular_files() -> Result<()> {
    let temp = tempdir()?;
    let port = port();
    let a = device(temp.path(), "a", port);
    let b = device(temp.path(), "b", port);
    let src = temp.path().join("source");
    let dst = temp.path().join("destination");
    fs::create_dir_all(src.join("related"))?;
    fs::create_dir_all(&dst)?;
    fs::write(src.join("photo.jpg"), "old image")?;
    fs::write(src.join("related/sound.wav"), "new audio")?;
    fs::write(dst.join("photo.jpg"), "precious image")?;
    fs::write(dst.join("local.txt"), "never send")?;
    age(&src.join("photo.jpg"), 30)?;
    age(&src.join("related/sound.wav"), 29)?;
    let t = backup_pending(&a, &src, true)?;
    let preview = a.preview(&t.item)?;
    assert_eq!((preview.count, preview.bytes), (1, 9));
    let (send, recv) = backup_pair(&a, &b, t, &dst)?;
    assert!(!src.join("photo.jpg").exists());
    assert!(src.join("related/sound.wav").exists());
    assert_eq!(fs::read(dst.join("related/sound.wav"))?, b"new audio");
    assert_eq!(fs::read(dst.join("photo.jpg"))?, b"precious image");
    assert!(!src.join("local.txt").exists());
    assert_eq!(a.settings().history[0].totals.released, 9);
    let versions = || {
        fs::read_dir(&dst)
            .unwrap()
            .flatten()
            .filter(|p| p.file_name().to_string_lossy().contains("n2k-backup"))
            .collect::<Vec<_>>()
    };
    assert_eq!(versions().len(), 1);
    assert_eq!(fs::read(versions()[0].path())?, b"old image");
    fs::write(src.join("photo.jpg"), "old image")?;
    age(&src.join("photo.jpg"), 31)?;
    b.request(&recv)?;
    wait("identical old file confirmed", || {
        !src.join("photo.jpg").exists()
    });
    assert_eq!(versions().len(), 1);
    assert!(a.settings().target(&send)?.devices[0].sends());
    assert!(src.join("related").is_dir());
    stop(a);
    stop(b);
    Ok(())
}

#[test]
fn all_destinations_must_verify_before_source_cleanup() -> Result<()> {
    let temp = tempdir()?;
    let port = port();
    let a = device(temp.path(), "source", port);
    let b = device(temp.path(), "first", port);
    let c = device(temp.path(), "second", port);
    let old = a.platform.inbox.join("photo");
    fs::write(&old, b"archive")?;
    age(&old, 60)?;
    let first = backup_pending(&a, &a.platform.inbox, false)?;
    let (send, first_id) = backup_pair(&a, &b, first, &b.platform.inbox)?;
    assert!(old.exists());
    let second = PairTarget::existing(a.settings().target(&send)?.clone());
    let (_, second_id) = backup_pair(&a, &c, second, &c.platform.inbox)?;
    a.toggle(&send, Some(&b.id), false)?;
    a.set_backup(a.settings().target(&send)?, 30, true)?;
    c.request(&second_id)?;
    wait("paused peer protects source", || {
        a.settings().history.iter().any(|e| e.totals.protected == 1)
    });
    assert!(old.exists());
    fs::remove_file(b.platform.inbox.join("photo"))?;
    a.toggle(&send, Some(&b.id), true)?;
    b.request(&first_id)?;
    wait("missing destination is repaired", || {
        b.platform.inbox.join("photo").exists()
    });
    c.request(&second_id)?;
    wait("all verified", || !old.exists());
    assert_eq!(fs::read(b.platform.inbox.join("photo"))?, b"archive");
    assert_eq!(fs::read(c.platform.inbox.join("photo"))?, b"archive");
    stop(a);
    stop(b);
    stop(c);
    Ok(())
}

#[test]
fn phone_to_pc_single_file_backup_never_includes_siblings() -> Result<()> {
    let temp = tempdir()?;
    let port = port();
    let a = device(temp.path(), "PC", port);
    let b = device(temp.path(), "phone", port);
    let src = b.platform.inbox.join("selected.jpg");
    fs::write(&src, b"photo")?;
    fs::write(b.platform.inbox.join("skip.jpg"), b"skip")?;
    age(&src, 45)?;
    let pending = backup_pending(&b, &src, true)?;
    a.receive_from_phone(None)?;
    scan_invitation(&a, &b, Some(pending));
    choose_folder(&a, &a.platform.inbox)?;
    paired(&a);
    let id = paired(&b);
    let idle = || {
        let state = b.inner();
        state.task.is_none() && state.schedule.manual.is_empty()
    };
    wait("single file cleanup", || !src.exists() && idle());
    b.request(&id)?;
    wait("empty single file inventory", idle);
    assert!(b.snapshot().1.error(&id, &a.id).is_none());
    assert!(!src.exists());
    fs::write(&src, b"next version")?;
    age(&src, 31)?;
    b.request(&id)?;
    wait("single file released again", || !src.exists() && idle());
    let mut versions = fs::read_dir(&a.platform.inbox)?
        .flatten()
        .filter(|p| p.file_name().to_string_lossy().contains("n2k-backup"));
    assert_eq!(fs::read(versions.next().unwrap().path())?, b"next version");
    assert!(versions.next().is_none());
    assert!(b.platform.inbox.join("skip.jpg").exists());
    assert!(!a.platform.inbox.join("skip.jpg").exists());
    assert_eq!(fs::read(a.platform.inbox.join("selected.jpg"))?, b"photo");
    stop(a);
    stop(b);
    Ok(())
}

use clipboard::Data;
use std::time::SystemTime;

fn clip_pair(
    a: &Arc<Engine>,
    b: &Arc<Engine>,
    left: Clipboard,
    right: Clipboard,
) -> Result<(String, String)> {
    let t = a.prepare_clipboard(left)?;
    a.offer_target(t, Method::Qr, None)?;
    scan_invitation(a, b, None);
    wait("clip consent", || {
        matches!(
            b.snapshot().1.pair,
            PairView::Destination { .. } | PairView::Failed(_)
        )
    });
    if let PairView::Destination {
        expires, sharing, ..
    } = b.snapshot().1.pair
    {
        assert!(sharing.is_clipboard());
        b.choose_destination(expires, SaveTo::Clipboard(right), false);
    }
    let first = paired(a);
    let second = paired(b);
    wait("clipboard handshake", || {
        // One side can publish a successful handshake while the other
        // is still recording the negotiated clipboard types.
        a.clip_since() > 0
            && (!right.agreed(left).send || b.clip_since() > 0)
            && a.inner().task.is_none()
            && b.inner().task.is_none()
    });
    Ok((first, second))
}

fn received(e: &Engine, text: &str) -> bool {
    matches!(&e.inner().clips.received,Some(Data::Text(s)) if &**s==text)
}

#[test]
fn clipboard_text_is_connected_only_private_by_default_and_directional() -> Result<()> {
    let temp = tempdir()?;
    let port = port();
    let a = device(temp.path(), "pc", port);
    let b = device(temp.path(), "phone", port);
    b.edit(|prefs| {
        prefs.auto_copy = false;
        prefs.notifications.set(NoticeKind::Excluded, false);
        prefs.notifications.set(NoticeKind::Receipt, false);
        Ok(())
    })?;
    let old = SystemTime::now();
    let (id, other) = clip_pair(&a, &b, Clipboard::default(), Clipboard::default())?;
    a.capture(old, Data::Text("offline paste".to_owned().into()));
    b.capture(SystemTime::now(), Data::Text("山田太郎".to_owned().into()));
    assert!(
        b.inner().status.clip_notice.is_some(),
        "in-app exclusion survives muted OS notices"
    );
    a.capture(SystemTime::now(), Data::Sensitive);
    assert!(
        a.inner().status.clip_notice.is_some(),
        "sensitive flag must be honored"
    );
    assert!(a.inner().clips.received.is_none() && b.inner().clips.received.is_none());
    b.capture(SystemTime::now(), Data::Text("Hello N2K".to_owned().into()));
    wait("text guest to host", || received(&a, "Hello N2K"));
    a.capture(
        SystemTime::now(),
        Data::Text("https://example.com/".to_owned().into()),
    );
    wait("text host to guest", || {
        received(&b, "https://example.com/")
    });
    assert!(
        !String::from_utf8(fs::read(a.platform.state.join("settings.json"))?)?
            .contains("Hello N2K")
    );
    // Muting the OS and selecting manual copy keeps the in-app receipt.
    let receipt = b.snapshot().1.receipt.unwrap();
    assert_eq!(receipt.target, other);
    assert_eq!(receipt.files, 0);
    assert!(!receipt.has_folders);
    assert!(b.current_clip(0));
    assert!(b.retained_clip(0));
    assert!(!b.retained_clip(42));
    assert!(!b.current_clip(42));
    a.set_clipboard(
        &id,
        Clipboard {
            send: false,
            ..Clipboard::default()
        },
    )?;
    assert_eq!(a.clip_since(), 0);
    b.toggle(&other, None, false)?;
    assert_eq!(b.clip_since(), 0);
    assert!(!b.current_clip(0));
    assert!(!b.retained_clip(0));
    assert!(
        b.settings()
            .target(&other)?
            .profile
            .root
            .as_os_str()
            .is_empty()
    );
    stop(a);
    stop(b);
    Ok(())
}

#[test]
fn clipboard_requires_shared_directions_and_matching_folder_contents() -> Result<()> {
    use crate::data::{FILES, FOLDERS, MEDIA, TEXT};
    let photos = Clipboard {
        kinds: FOLDERS | MEDIA,
        ..Clipboard::default()
    };
    let files = Clipboard {
        kinds: FOLDERS | FILES,
        ..photos
    };
    let matched = photos.agreed(files);
    assert!(!matched.send && !matched.receive && matched.kinds == 0);
    let all = Clipboard {
        kinds: 15,
        ..photos
    };
    let text = Clipboard {
        kinds: TEXT,
        send: false,
        ..photos
    };
    let active = all.agreed(text);
    assert!(active.send && !active.receive && active.kinds == TEXT);
    let temp = tempdir()?;
    let port = port();
    let a = device(temp.path(), "pc", port);
    let b = device(temp.path(), "phone", port);
    let (id, other) = clip_pair(&a, &b, all, text)?;
    assert_eq!(a.clip_mask(), TEXT);
    assert_eq!(b.clip_mask(), 0);
    a.set_clipboard(&id, text)?;
    a.request(&id)?;
    wait("new peer preference received", || {
        let state = b.inner();
        let device = &state.prefs.target(&other).unwrap().devices[0];
        text.last_agreement(device)
            .is_some_and(|c| !c.send && !c.receive)
    });
    assert_eq!((a.clip_mask(), b.clip_mask()), (0, 0));
    b.set_clipboard(&other, all)?;
    b.request(&other)?;
    wait("direction reversed by agreement", || {
        b.clip_mask() == TEXT && b.inner().task.is_none()
    });
    b.capture(
        SystemTime::now(),
        Data::Text("new direction".to_owned().into()),
    );
    wait("new clip direction", || received(&a, "new direction"));
    stop(a);
    stop(b);
    Ok(())
}

#[test]
fn clipboard_folder_filters_size_ack_and_cancellation() -> Result<()> {
    let temp = tempdir()?;
    let port = port();
    let a = device(temp.path(), "pc", port);
    let b = device(temp.path(), "phone", port);
    let opts = Clipboard {
        kinds: 15,
        confirm_bytes: 1000,
        ..Clipboard::default()
    };
    let (_, id) = clip_pair(
        &a,
        &b,
        opts,
        Clipboard {
            kinds: 10,
            confirm_bytes: 7,
            ..opts
        },
    )?;
    assert_eq!(
        a.clip_mask(),
        10,
        "only read formats allowed by the recipient"
    );
    let folder = temp.path().join("images");
    fs::create_dir_all(folder.join("sub"))?;
    fs::write(folder.join("excluded.bin"), [0; 1024])?;
    fs::write(folder.join("sub/photo.JpG"), b"picture")?;
    let copy = || a.capture(SystemTime::now(), Data::Paths(vec![folder.clone()], None));
    let approval = || {
        wait("decision on both ends", || {
            a.snapshot().1.approval.is_some() && b.snapshot().1.approval.is_some()
        })
    };
    copy();
    approval();
    let first = b.snapshot().1.approval.unwrap();
    assert_eq!(first.bytes, 7);
    assert_eq!(first.peer, "pc");
    assert!(!first.sending && a.snapshot().1.approval.unwrap().sending);
    b.decide_from_notification(&first.token, false);
    wait("declined", || {
        a.inner().task.is_none() && b.inner().task.is_none()
    });
    assert!(b.inner().clips.received.is_none());
    copy();
    approval();
    b.edit(|p| {
        p.notifications.set(NoticeKind::Approval, false);
        Ok(())
    })?;
    let muted = b.snapshot().1.approval.unwrap();
    b.decide_from_notification(&muted.token, true);
    b.decide(&muted.token, false);
    wait(
        "in-app refusal with confirmation notifications disabled",
        || a.inner().task.is_none() && b.inner().task.is_none(),
    );
    assert!(b.inner().clips.received.is_none());
    b.edit(|p| {
        p.notifications.set(NoticeKind::Approval, true);
        Ok(())
    })?;
    copy();
    approval();
    b.decide_from_notification(&first.token, false);
    let second = a.snapshot().1.approval.unwrap();
    a.decide_from_notification(&second.token, true);
    wait("media only", || b.inner().clips.received.is_some());
    let receipt = b.snapshot().1.receipt.unwrap();
    assert!(receipt.has_folders && receipt.files == 1);
    assert!(b.retained_clip(receipt.serial));
    {
        let data = b.inner();
        let Some(Data::Paths(paths, _)) = &data.clips.received else {
            panic!("no paths")
        };
        assert!(!paths[0].join("excluded.bin").exists());
        assert_eq!(fs::read(paths[0].join("sub/photo.JpG"))?, b"picture");
    }
    assert!(folder.join("sub/photo.JpG").exists());
    copy();
    approval();
    let expired = b.inner().status.approval.as_ref().unwrap().token.clone();
    b.inner().status.approval.as_mut().unwrap().expires = Instant::now();
    b.decide_from_notification(&expired, true);
    wait("timeout rejected", || {
        a.inner().task.is_none() && b.inner().task.is_none()
    });
    copy();
    approval();
    a.capture(SystemTime::now(), Data::Sensitive);
    wait("new copy withdraws previous approval", || {
        a.snapshot().1.approval.is_none() && b.snapshot().1.approval.is_none()
    });
    wait("clip connection renewed", || {
        a.clip_since() > 0 && a.inner().task.is_none() && b.inner().task.is_none()
    });
    copy();
    approval();
    b.toggle(&id, None, false)?;
    wait("prompt cleared on stop", || {
        b.snapshot().1.approval.is_none() && a.snapshot().1.approval.is_none()
    });
    assert!(b.snapshot().1.receipt.is_none());
    assert!(!b.retained_clip(receipt.serial));
    stop(a);
    stop(b);
    Ok(())
}

#[test]
fn clipboard_registered_first_does_not_claim_the_default_inbox() -> Result<()> {
    let root = tempdir()?;
    let port = port();
    let pc = device(root.path(), "pc", port);
    let phone = device(root.path(), "phone", port);
    let (_, clip) = clip_pair(&pc, &phone, Clipboard::default(), Clipboard::default())?;
    assert!(
        !phone
            .settings()
            .target(&clip)?
            .contains_folder(&phone.platform.inbox)?
    );

    let source = add(&pc);
    fs::write(pc.platform.inbox.join("sample.txt"), b"test")?;
    let id = qr(&pc, &source, &phone, None, Direction::Both);
    let prefs = phone.settings();
    let files = prefs.target(&id)?;
    assert!(files.contains_folder(&files.location()?.join("nested"))?);
    assert_eq!(fs::read(files.profile.root.join("sample.txt"))?, b"test");
    assert!(prefs.target(&clip)?.enabled);
    stop(pc);
    stop(phone);
    Ok(())
}

fn incoming(engine: &Engine) -> RegistrationRequest {
    wait("registration notice before selecting the sender", || {
        engine.snapshot().1.registrations().next().is_some()
    });
    engine.snapshot().1.registrations().next().unwrap().clone()
}

#[test]
fn registration_banner_from_guest_requires_review_and_deduplicates() -> Result<()> {
    let temp = tempdir()?;
    let (host, guest, id, _) = registered(temp.path());
    host.edit(|p| {
        p.notifications.set(NoticeKind::Registration, false);
        Ok(())
    })?;
    let folder = temp.path().join("photos");
    fs::create_dir_all(&folder)?;
    let send = || guest.attach_item(&host.id, Some(backup_pending(&guest, &folder, false)?));
    send()?;
    let first = incoming(&host);
    assert_eq!(first.name, guest.settings().name);
    assert_eq!(first.label(), "バックアップ");
    assert_eq!(first.peer(), guest.id);
    assert!(matches!(
        host.snapshot().1.pair,
        PairView::None | PairView::Done(..)
    ));
    assert_eq!(host.settings().targets.len(), 1);
    assert!(guest.snapshot().1.registrations().next().is_none());
    host.dismiss_registration(&first);
    thread::sleep(SECOND + Duration::from_millis(250));
    assert!(host.snapshot().1.registrations().next().is_none());
    assert!(host.review_registration(&first).is_err());
    guest.cancel_pair();
    send()?;
    let second = incoming(&host);
    assert_ne!(first.id(), second.id());
    assert!(host.review_registration(&first).is_err());
    host.review_registration(&second)?;
    assert!(host.snapshot().1.registrations().next().is_none());
    choose_folder(&host, &temp.path().join("received"))?;
    let item = paired(&host);
    paired(&guest);
    assert_ne!(item, id);
    assert!(host.settings().target(&item)?.sharing.is_backup());
    stop(host);
    stop(guest);
    Ok(())
}

#[test]
fn registration_notice_rejects_another_grant_route_or_paused_item() -> Result<()> {
    let temp = tempdir()?;
    let (host, guest, id, _) = registered(temp.path());
    let proposal = serde_json::from_value::<Proposal>(serde_json::json!({
        "kind": "Folder", "id": "b".repeat(32)
    }))?;
    let grant = host.settings().target(&id)?.devices[0].grant.clone();
    let addr = Some(SocketAddrV4::new(Ipv4Addr::LOCALHOST, guest.port));
    let receive = |peer: &str, grant: &str, addr, seconds| {
        host.registration_notice(peer, true, grant, addr, (proposal.clone(), seconds))
    };
    assert!(!receive(&guest.id, &"c".repeat(32), addr, 180));
    assert!(!receive(&"a".repeat(64), &grant, addr, 180));
    assert!(!receive(&guest.id, &grant, None, 180));
    assert!(!receive(&guest.id, &grant, addr, 0));
    assert!(!receive(&guest.id, &grant, addr, 181));
    assert!(host.snapshot().1.registrations().next().is_none());
    assert!(receive(&guest.id, &grant, addr, 1));
    let expired = incoming(&host);
    wait("expired notification removed", || {
        host.inner().status.registrations.is_empty()
    });
    assert!(host.review_registration(&expired).is_err());
    assert!(receive(&guest.id, &grant, addr, 180));
    assert!(receive(&guest.id, &grant, addr, 179));
    assert_eq!(host.snapshot().1.registrations().count(), 1);
    let request = incoming(&host);
    host.toggle(&id, None, false)?;
    assert!(host.snapshot().1.registrations().next().is_none());
    assert!(!receive(&guest.id, &grant, addr, 179));
    assert!(host.review_registration(&request).is_err());
    stop(host);
    stop(guest);
    Ok(())
}

#[test]
fn clipboard_can_use_existing_registration_and_revoke_separately() -> Result<()> {
    let temp = tempdir()?;
    let (a, b, host_id, _) = registered(temp.path());
    let initial = a.settings().target(&host_id)?.devices[0].grant.clone();
    a.attach_item(&b.id, Some(a.prepare_clipboard(Clipboard::default())?))?;
    let request = incoming(&b);
    assert_eq!(request.label(), "クリップボード");
    assert_eq!(request.peer(), a.id);
    assert_eq!(b.settings().targets.len(), 1);
    // The pending clipboard request must not monopolize normal Resume.
    fs::write(a.platform.inbox.join("while-pending"), "file sync")?;
    b.request(&b.settings().targets[0].id)?;
    wait("existing sync continues", || {
        b.platform.inbox.join("while-pending").exists()
    });
    assert_eq!(b.snapshot().1.registrations().count(), 1);
    b.review_registration(&request)?;
    wait("review still needs explicit permission", || {
        matches!(b.snapshot().1.pair, PairView::Destination { .. })
    });
    assert_eq!(b.settings().targets.len(), 1);
    accept_inbox(&b);
    let clip_id = paired(&a);
    paired(&b);
    wait("ready", || a.clip_since() > 0 && a.inner().task.is_none());
    let (prefs, status) = a.snapshot();
    assert_ne!(initial, prefs.target(&clip_id)?.devices[0].grant);
    assert_eq!(
        status.counts(&prefs).to_string(),
        "転送中(0)・接続中(1)・中断中(0)"
    );
    a.remove(&clip_id, None)?;
    assert_eq!(a.clip_since(), 0);
    assert_eq!(a.settings().target(&host_id)?.devices[0].grant, initial);
    a.forget_peer(&b.id)?;
    assert!(a.settings().target(&host_id)?.devices.is_empty());
    stop(a);
    stop(b);
    Ok(())
}

#[test]
fn adding_item_uses_surviving_grant_after_one_sided_revocation() -> Result<()> {
    let temp = tempdir()?;
    let (host, guest, _, _) = registered(temp.path());
    host.attach_item(
        &guest.id,
        Some(host.prepare_clipboard(Clipboard::default())?),
    )?;
    guest.attach_item(&host.id, None)?;
    accept_inbox(&guest);
    paired(&host);
    paired(&guest);
    wait("clipboard idle", || {
        host.clip_since() > 0 && host.inner().task.is_none()
    });
    let prefs = host.settings();
    let retired = prefs
        .targets
        .iter()
        .min_by_key(|t| &t.devices[0].grant)
        .unwrap();
    host.remove(&retired.id, None)?;
    assert_eq!(guest.settings().targets.len(), 2);
    let folder = temp.path().join("extra");
    fs::create_dir_all(&folder)?;
    fs::write(folder.join("album"), "third")?;
    host.attach_item(&guest.id, Some(backup_pending(&host, &folder, false)?))?;
    guest.attach_item(&host.id, None)?;
    let dst = temp.path().join("archived");
    choose_folder(&guest, &dst)?;
    paired(&host);
    paired(&guest);
    wait("remaining common grant", || dst.join("album").exists());
    assert_eq!(fs::read(dst.join("album"))?, b"third");
    assert!(host.settings().target(&retired.id).is_err());
    stop(host);
    stop(guest);
    Ok(())
}

#[test]
fn route_policy_blocks_unlisted_resumes_until_both_peers_allow_lan() -> Result<()> {
    let tmp = tempdir()?;
    let (a, b, local, target) = registered(tmp.path());
    assert_eq!(a.settings().routes.get(&b.id), Some(&RoutePolicy::Auto));
    assert!(
        a.set_route(Some(&b.id), RoutePolicy::Usb).is_err(),
        "PC to PC has no USB role"
    );
    a.set_route(Some(&b.id), RoutePolicy::listed("10.20.1.0/24")?)?;
    // Canceling a previous transfer requests shutdown from its worker.
    wait("old LAN transfer stopped", || {
        a.snapshot().1.active.is_none()
    });
    // A previously permitted ACK can be queued when the route changes.
    let grant = a
        .settings()
        .target(&local)?
        .binding(&b.id)
        .unwrap()
        .grant
        .clone();
    a.confirmed(&mut vec![(grant, Ipv4Addr::LOCALHOST)]);
    assert!(a.snapshot().1.item_online(&local, &b.id).is_none());
    let file = "route-sample";
    fs::write(b.platform.inbox.join(file), b"restricted")?;
    b.request(&target)?;
    wait("denied LAN resume", || {
        let s = b.snapshot().1;
        s.waiting(&target, &a.id) || s.error(&target, &a.id).is_some()
    });
    assert!(!a.platform.inbox.join(file).exists());
    let (p, s) = a.snapshot();
    assert_eq!(s.counts(&p).to_string(), "転送中(0)・接続中(0)・中断中(1)");
    assert!(!p.permits_registration(&b.id, Some(std::net::Ipv4Addr::LOCALHOST)));
    a.set_route(Some(&b.id), RoutePolicy::listed("127.0.0.1")?)?;
    b.set_route(Some(&a.id), RoutePolicy::Lan)?;
    b.request(&target)?;
    wait("authorized LAN transfer", || {
        a.platform.inbox.join(file).exists()
    });
    let saved = Settings::load(&a.platform)?;
    assert_eq!(
        saved.routes.get(&b.id),
        Some(&RoutePolicy::listed("127.0.0.1")?)
    );
    stop(a);
    stop(b);
    Ok(())
}
