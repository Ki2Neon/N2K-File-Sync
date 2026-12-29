use super::*;

fn at(e: &Engine, path: impl Into<PathBuf>) -> Profile {
    let mut profile = Profile::new(&e.platform);
    profile.root = path.into();
    profile
}

/// Run the actual QR exchange with a folder chosen through the receiver flow.
/// The offered filename, if any, is unknown at the time of that selection.
fn register(
    host: &Arc<Engine>,
    id: &str,
    guest: &Arc<Engine>,
    mut selection: PairTarget,
) -> Result<String> {
    selection.source = false;
    host.offer(id, Method::Qr, Direction::Both, None)?;
    let first = code(host);
    wait("waiting for host", || {
        lan::probe(
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, host.port),
            false,
            &host.id,
        )
        .is_ok()
    });
    guest.scan_target(Some(selection), None)?;
    guest.scanned(format!("{}:127.0.0.1", first.rsplit_once(':').unwrap().0));
    wait("second QR", || {
        matches!(host.snapshot().1.pair, PairView::Show { second: true, .. })
    });
    guest.scanned(code(host));
    wait("registration decision", || {
        guest.inner().pair.is_none() && host.inner().pair.is_none()
    });
    match guest.snapshot().1.pair {
        PairView::Done(local, _) => {
            wait("first transfer", || {
                let settings = guest.settings();
                let link = settings.target(&local).unwrap().binding(&host.id).unwrap();
                link.last.is_some()
            });
            Ok(local)
        }
        PairView::Failed(message) => bail!("{message}"),
        _ => panic!("missing registration decision"),
    }
}

#[test]
fn picking_a_directory_never_implicitly_relays_a_previously_received_file() {
    let dir = tempdir().unwrap();
    let a = device(dir.path(), "alpha", port());
    let b = device(dir.path(), "beta", port());
    let phone = device(dir.path(), "phone", port());
    let source = a.platform.inbox.join("note.md");
    fs::write(&source, b"one file").unwrap();
    let first = item(&a, source);
    let dest = add(&phone);
    qr(&a, &first, &phone, Some(&dest), Direction::Both);
    let picked = |kind| phone.prepare(Profile::new(&phone.platform), kind, false);
    let photo = add(&b);
    fs::write(b.platform.inbox.join("photo.jpg"), b"photo").unwrap();
    // Folder enrollment knows its entire scope before authentication.
    // Reject an overlap before opening the camera or sharing any names.
    assert!(
        picked(Kind::Folder)
            .err()
            .unwrap()
            .to_string()
            .contains("重なる")
    );
    let selection = picked(Kind::File).unwrap();
    assert!(selection.item.directory());
    assert_ne!(selection.item.id, dest);
    assert!(
        register(&b, &photo, &phone, selection)
            .unwrap_err()
            .to_string()
            .contains("種類")
    );
    assert!(!b.platform.inbox.join("note.md").exists());
    assert!(!phone.platform.inbox.join("photo.jpg").exists());
    assert!(b.settings().target(&photo).unwrap().directory());
    assert_eq!(phone.settings().targets.len(), 1);
    assert_eq!(phone.settings().target(&dest).unwrap().devices.len(), 1);
    // Re-scan the exact original link. Only this link may reuse its slot.
    assert_eq!(
        register(&a, &first, &phone, picked(Kind::File).unwrap()).unwrap(),
        dest
    );
    assert_eq!(phone.settings().targets.len(), 1);
    stop(a);
    stop(b);
    stop(phone);
}

#[test]
fn independent_files_can_share_a_destination_but_not_the_same_leaf() {
    let dir = tempdir().unwrap();
    let host = device(dir.path(), "pc", port());
    let guest = device(dir.path(), "phone", port());
    let local = &guest.platform.inbox;
    fs::write(local.join("private"), b"never").unwrap();
    let mut ids = Vec::new();
    for (name, filter) in [("a.md", true), ("b.md", false)] {
        let source = host.platform.inbox.join(name);
        fs::write(&source, name).unwrap();
        let id = item(&host, source);
        host.set_gitignore(&id, filter).unwrap();
        let choice = guest
            .prepare(Profile::new(&guest.platform), Kind::File, false)
            .unwrap();
        let result = register(&host, &id, &guest, choice).unwrap();
        ids.push(result);
        assert_eq!(fs::read_to_string(local.join(name)).unwrap(), name);
    }
    let settings = Settings::load(&guest.platform).unwrap();
    assert_eq!(settings.targets.len(), 2);
    assert_ne!(ids[0], ids[1]);
    for (index, id) in ids.iter().enumerate() {
        let target = settings.target(id).unwrap();
        assert_eq!(target.gitignore, index == 0);
        assert_eq!(target.label(), ["a.md", "b.md"][index]);
        assert_eq!(target.profile.root, *local);
    }
    assert!(!host.platform.inbox.join("private").exists());
    assert!(guest.add(at(&guest, local)).is_err());
    assert!(guest.add(at(&guest, local.join("a.md"))).is_err());
    let other = guest.platform.shared.join("elsewhere");
    fs::create_dir(&other).unwrap();
    fs::write(other.join("a.md"), b"another").unwrap();
    let duplicate = item(&guest, other.join("a.md"));
    let old = guest.settings().target(&duplicate).unwrap().clone();
    assert!(guest.relocate(&old, at(&guest, local)).is_err());
    assert_eq!(&old, guest.settings().target(&duplicate).unwrap());
    stop(host);
    stop(guest);
}

#[test]
fn addition_and_relocation_reject_nested_roots_in_either_order() {
    let dir = tempdir().unwrap();
    let e = device(dir.path(), "pc", port());
    let root = &e.platform.inbox;
    let sub = root.join("sub");
    let sibling = e.platform.shared.join("Sync-more");
    fs::create_dir(&sub).unwrap();
    fs::create_dir(&sibling).unwrap();
    let a = add(&e);
    let b = item(&e, &sibling);
    let other = e.settings().target(&b).unwrap().clone();
    assert!(e.add(at(&e, &sub)).is_err());
    assert!(e.relocate(&other, at(&e, &sub)).is_err());
    e.remove(&a, None).unwrap();
    item(&e, &sub);
    assert!(e.add(at(&e, root)).is_err());
    assert!(e.relocate(&other, at(&e, root)).is_err());
    assert_eq!(e.settings().targets.len(), 2);
    stop(e);
}

#[test]
fn legacy_overlaps_load_but_cannot_be_paired_as_nested_routes() {
    let dir = tempdir().unwrap();
    let host = device(dir.path(), "pc", port());
    let guest = device(dir.path(), "phone", port());
    let id = add(&host);
    add(&guest);
    let sub = guest.platform.inbox.join("sub");
    fs::create_dir(&sub).unwrap();
    let overlapping = Target::create(&guest.platform, at(&guest, sub)).unwrap();
    guest
        .edit(|settings| {
            settings.targets.push(overlapping.clone());
            Ok(())
        })
        .unwrap();
    let settings = Settings::load(&guest.platform).unwrap();
    assert_eq!(settings.targets.len(), 2);
    let error = register(&host, &id, &guest, PairTarget::existing(overlapping)).unwrap_err();
    assert!(error.to_string().contains("重なる"));
    assert_eq!(settings, guest.settings());
    assert!(host.settings().target(&id).unwrap().devices.is_empty());
    stop(host);
    stop(guest);
}
