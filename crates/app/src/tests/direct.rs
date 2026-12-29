//! Independent PC links introduced by a previously paired Android target.
//! Use the real QR/TLS, discovery and scheduler boundaries on loopback.
use super::*;
use crate::service::direct::Exchange;

fn link(e: &Engine, id: &str, peer: &str) -> Option<Binding> {
    e.settings().target(id).unwrap().binding(peer).cloned()
}

fn synced(e: &Engine, id: &str, peer: &str) -> bool {
    link(e, id, peer).is_some_and(|b| b.via.is_some() && b.last.is_some())
}

fn idle(e: &Engine) -> bool {
    e.inner().task.is_none()
}

// Simulate a request arriving after authentication with an older snapshot.
// Match the serialized request to exercise the actual roster response.
fn advertised(phone: &Engine, snapshot: &Target, peer: &str) -> Result<usize> {
    let device = snapshot.binding(peer).unwrap();
    let mut stream = std::io::Cursor::new(Vec::new());
    protocol::send(&mut stream, &serde_json::json!({"Introduce":{"recent":[]}}))?;
    let reply = stream.position();
    stream.set_position(0);
    Exchange::negotiate(
        &mut stream,
        phone,
        snapshot,
        device,
        device.remote_features,
        Default::default(),
    )?;
    stream.set_position(reply);
    protocol::read(&mut stream)
}

fn poll_only(phone: &Engine, id: &str, pc: &Engine) {
    // Simulate just this automatic poll becoming due, with the other PC
    // still on a long timer and no manual requests or filesystem watches.
    phone
        .inner()
        .schedule
        .next
        .remove(&(id.into(), pc.id.clone()));
    phone.publish();
}

#[test]
fn phone_gets_its_copy_but_b_uses_the_live_direct_route_and_falls_back_on_loss() {
    let dir = tempdir().unwrap();
    let a = device(dir.path(), "one", port());
    let b = device(dir.path(), "two", port());
    let phone = device(dir.path(), "phone", port());
    for e in [&a, &b, &phone] {
        e.edit(|s| {
            s.interval = 900;
            Ok(())
        })
        .unwrap();
    }
    let first = add(&a);
    let second = add(&b);
    let shared = qr(&a, &first, &phone, None, Direction::Both);
    qr(&b, &second, &phone, Some(&shared), Direction::Both);
    wait("authenticated direct route", || {
        synced(&a, &first, &b.id) && synced(&b, &second, &a.id)
    });
    let phone_path = phone
        .settings()
        .target(&shared)
        .unwrap()
        .profile
        .root
        .clone();

    // Give Android the first chance to receive. With a live direct route,
    // A should also wake B, before Android would normally relay the change.
    fs::write(a.platform.inbox.join("direct"), "from A").unwrap();
    poll_only(&phone, &shared, &a);
    wait("phone and direct destination up to date", || {
        phone_path.join("direct").exists() && b.platform.inbox.join("direct").exists() && idle(&b)
    });
    assert!(
        b.settings()
            .history
            .iter()
            .any(|e| e.peer == "one" && e.totals.received == 1)
    );
    assert!(
        !b.settings()
            .history
            .iter()
            .any(|e| e.peer == "phone" && e.totals.received > 0)
    );
    // Explicit requests bypass the automatic relay delay. Both mobile
    // grants now have the same baseline as the direct connection.
    phone.request(&shared).unwrap();
    wait("common baseline on the phone", || {
        let data = phone.inner();
        data.schedule.requested.is_empty() && data.task.is_none()
    });

    // The two PCs can cease to communicate while A still has a fresh route
    // hint. Android must not lose the second transfer or wait 15 minutes.
    b.toggle(&second, Some(&a.id), false).unwrap();
    fs::write(a.platform.inbox.join("direct"), "via phone").unwrap();
    poll_only(&phone, &shared, &a);
    wait("fallback to Android", || {
        fs::read_to_string(b.platform.inbox.join("direct")).is_ok_and(|s| s == "via phone")
            && idle(&b)
            && idle(&phone)
    });
    assert!(
        b.settings()
            .history
            .iter()
            .any(|e| e.peer == "phone" && e.totals.received == 1)
    );
    assert_eq!(
        fs::read_to_string(phone_path.join("direct")).unwrap(),
        "via phone"
    );
    stop(phone);

    // B edits the more recent relayed revision. Using the stale direct
    // baseline here would incorrectly turn this single edit into a conflict.
    fs::write(b.platform.inbox.join("direct"), "back on LAN").unwrap();
    b.toggle(&second, Some(&a.id), true).unwrap();
    wait("newer common mobile baseline", || {
        fs::read_to_string(a.platform.inbox.join("direct")).is_ok_and(|s| s == "back on LAN")
            && idle(&a)
            && idle(&b)
    });
    for pc in [&a, &b] {
        assert!(
            pc.settings()
                .history
                .iter()
                .all(|e| e.totals.conflicts == 0)
        );
    }
    stop(a);
    stop(b);
}

#[test]
fn a_stale_phone_cannot_undo_exclusions_received_directly_from_the_source() {
    let dir = tempdir().unwrap();
    let a = device(dir.path(), "source", port());
    let b = device(dir.path(), "destination", port());
    let phone = device(dir.path(), "phone", port());
    let first = add(&a);
    let second = add(&b);
    let shared = qr(&a, &first, &phone, None, Direction::Both);
    qr(&b, &second, &phone, Some(&shared), Direction::Both);
    wait("direct route ready", || {
        synced(&a, &first, &b.id) && synced(&b, &second, &a.id)
    });
    phone.toggle(&shared, Some(&a.id), false).unwrap();
    phone.toggle(&shared, Some(&b.id), false).unwrap();
    wait("phone paused", || idle(&a) && idle(&b) && idle(&phone));
    let mobile = phone
        .settings()
        .target(&shared)
        .unwrap()
        .profile
        .root
        .clone();
    a.set_exclusions(&first, None, Some(true)).unwrap();
    b.request(&second).unwrap();
    wait("new direct policy", || {
        b.settings().target(&second).unwrap().exclude_git && idle(&b)
    });
    assert!(!phone.settings().target(&shared).unwrap().exclude_git);
    fs::create_dir(b.platform.inbox.join(".git")).unwrap();
    fs::write(b.platform.inbox.join(".git/private"), "keep here").unwrap();
    fs::write(mobile.join("mobile"), "after update").unwrap();

    phone.toggle(&shared, Some(&b.id), true).unwrap();
    phone.request(&shared).unwrap();
    wait("stale policy refused before sending files", || {
        b.snapshot()
            .1
            .error(&second, &phone.id)
            .is_some_and(|e| e.contains("除外設定が古い"))
            && idle(&phone)
    });
    assert!(b.settings().target(&second).unwrap().exclude_git);
    assert!(!mobile.join(".git").exists());
    assert!(!b.platform.inbox.join("mobile").exists());

    phone.toggle(&shared, Some(&a.id), true).unwrap();
    phone.request(&shared).unwrap();
    wait("phone catches up with source and destination", || {
        phone.settings().target(&shared).unwrap().exclude_git
            && b.snapshot().1.error(&second, &phone.id).is_none()
            && b.platform.inbox.join("mobile").exists()
    });
    assert!(!mobile.join(".git").exists());
    assert!(!a.platform.inbox.join(".git").exists());
    stop(phone);
    stop(a);
    stop(b);
}

#[test]
fn upgraded_pc_sources_must_agree_without_giving_up_their_own_policies() {
    let dir = tempdir().unwrap();
    let (pa, pb, pp) = (port(), port(), port());
    let a = device(dir.path(), "one", pa);
    let b = device(dir.path(), "two", pb);
    let phone = device(dir.path(), "phone", pp);
    let first = add(&a);
    let second = add(&b);
    let shared = qr(&a, &first, &phone, None, Direction::Both);
    qr(&b, &second, &phone, Some(&shared), Direction::Both);
    let original_source = a.id.clone();
    let mobile = phone.id.clone();
    let saved = [
        (a.platform.state.clone(), true),
        (b.platform.state.clone(), false),
        (phone.platform.state.clone(), false),
    ];
    stop(phone);
    stop(a);
    stop(b);

    // Strip all new features and introductions. In 0.3 both PCs listened
    // for the same phone and only the first PC had enabled .gitignore.
    for (state, gitignore) in saved {
        let path = state.join("settings.json");
        let mut old: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let target = old["targets"][0].as_object_mut().unwrap();
        target.remove("exclude_git");
        target.remove("policy_version");
        target["gitignore"] = gitignore.into();
        let devices = target["devices"].as_array_mut().unwrap();
        devices.retain(|d| d["via"].is_null());
        for device in devices {
            let binding = device.as_object_mut().unwrap();
            for field in ["source", "prefer_source", "peer_root", "via"] {
                binding.remove(field);
            }
            binding["remote_features"] = serde_json::json!({
                "instant":false, "gitignore":binding["peer"] == original_source,
            });
        }
        fs::write(path, serde_json::to_vec(&old).unwrap()).unwrap();
    }

    let a = device(dir.path(), "one", pa);
    let b = device(dir.path(), "two", pb);
    let phone = device(dir.path(), "phone", pp);
    wait("legacy PC sources refuse mismatched filters", || {
        a.snapshot()
            .1
            .error(&first, &b.id)
            .is_some_and(|e| e.contains("除外設定が一致しない"))
            && b.snapshot()
                .1
                .error(&second, &a.id)
                .is_some_and(|e| e.contains("除外設定が一致しない"))
    });
    stop(phone);
    for (pc, item, enabled) in [(&a, &first, true), (&b, &second, false)] {
        let prefs = pc.settings();
        let target = prefs.target(item).unwrap();
        assert_eq!(target.binding(&mobile).unwrap().source, Some(true));
        assert_eq!((target.gitignore, target.exclude_git), (enabled, enabled));
        assert!(target.upstream().is_none());
        pc.toggle(item, Some(&mobile), false).unwrap();
    }
    a.toggle(&first, Some(&b.id), false).unwrap();
    wait("both sources ready to edit", || idle(&a) && idle(&b));
    fs::create_dir(a.platform.inbox.join(".git")).unwrap();
    fs::write(a.platform.inbox.join(".git/private"), "keep private").unwrap();
    fs::write(a.platform.inbox.join("ordinary"), "transfer").unwrap();
    a.set_exclusions(&first, Some(false), None).unwrap();
    b.set_exclusions(&second, None, Some(true)).unwrap();
    let before_a = a.settings().target(&first).unwrap().policy();
    let before_b = b.settings().target(&second).unwrap().policy();
    assert_ne!(before_a.version, before_b.version);
    a.toggle(&first, Some(&b.id), true).unwrap();
    b.request(&second).unwrap();
    wait("matching legacy filters allow direct transfer", || {
        synced(&a, &first, &b.id) && synced(&b, &second, &a.id)
    });
    assert!(b.platform.inbox.join("ordinary").exists());
    assert!(!b.platform.inbox.join(".git").exists());
    for (pc, item, policy) in [(&a, &first, before_a), (&b, &second, before_b)] {
        let prefs = pc.settings();
        let target = prefs.target(item).unwrap();
        assert_eq!(target.policy(), policy);
        assert!(target.upstream().is_none());
    }
    stop(a);
    stop(b);
}

#[test]
fn one_way_sender_cannot_override_the_receivers_remaining_phone_policy() {
    let dir = tempdir().unwrap();
    let a = device(dir.path(), "sender", port());
    let b = device(dir.path(), "receiver", port());
    let phone = device(dir.path(), "phone", port());
    let first = add(&a);
    let second = add(&b);
    let shared = add(&phone);
    qr_roles(&a, &first, &phone, Some(&shared), Direction::Both, false);
    qr_roles(&b, &second, &phone, Some(&shared), Direction::Pc, false);
    wait("one-way direct link", || {
        synced(&a, &first, &b.id) && synced(&b, &second, &a.id)
    });
    let direct = link(&a, &first, &b.id).unwrap();
    assert!(direct.host && direct.sends() && !direct.receives());
    let mobile = phone.id.clone();
    stop(phone);
    wait("PCs idle", || idle(&a) && idle(&b));

    a.remove(&first, Some(&mobile)).unwrap();
    a.set_exclusions(&first, None, Some(true)).unwrap();
    fs::write(a.platform.inbox.join("ordinary"), "pending").unwrap();
    fs::create_dir(a.platform.inbox.join(".git")).unwrap();
    fs::write(a.platform.inbox.join(".git/private"), "secret").unwrap();
    b.request(&second).unwrap();
    wait("receiver still follows Android", || {
        b.snapshot()
            .1
            .error(&second, &a.id)
            .is_some_and(|e| e.contains("除外設定が一致しない"))
            && idle(&a)
            && idle(&b)
    });
    assert!(!b.settings().target(&second).unwrap().exclude_git);
    assert!(!b.platform.inbox.join("ordinary").exists());

    b.remove(&second, Some(&mobile)).unwrap();
    b.request(&second).unwrap();
    wait("receiver follows the sender after unpairing", || {
        b.settings().target(&second).unwrap().exclude_git
            && b.platform.inbox.join("ordinary").exists()
    });
    assert!(!b.platform.inbox.join(".git").exists());
    stop(a);
    stop(b);
}

#[test]
fn two_phone_destinations_check_policy_then_resolve_an_independent_owner() {
    let dir = tempdir().unwrap();
    let a = device(dir.path(), "one", port());
    let b = device(dir.path(), "two", port());
    let phone = device(dir.path(), "phone", port());
    let first = add(&a);
    let second = add(&b);
    let shared = add(&phone);
    qr_roles(&a, &first, &phone, Some(&shared), Direction::Both, false);
    qr_roles(&b, &second, &phone, Some(&shared), Direction::Both, false);
    wait("both introduced destinations", || {
        synced(&a, &first, &b.id) && synced(&b, &second, &a.id)
    });
    let (host, h, guest, g) = if link(&a, &first, &b.id).unwrap().host {
        (&a, &first, &b, &second)
    } else {
        (&b, &second, &a, &first)
    };
    let mobile = phone.id.clone();
    stop(phone);
    assert!(link(host, h, &guest.id).unwrap().via.unwrap().check_policy);
    fs::create_dir(host.platform.inbox.join(".git")).unwrap();
    fs::write(host.platform.inbox.join(".git/private"), "kept on host").unwrap();
    // The phone may have updated only one PC before leaving the LAN.
    guest
        .edit(|s| {
            s.target_mut(g)?.exclude_git = true;
            Ok(())
        })
        .unwrap();
    guest.request(g).unwrap();
    wait("mismatched filters rejected", || {
        guest
            .snapshot()
            .1
            .error(g, &host.id)
            .is_some_and(|e| e.contains("除外設定が一致しない"))
            && idle(host)
            && idle(guest)
    });
    assert!(!guest.platform.inbox.join(".git").exists());

    // Only the connecting PC still uses Android's policy. The listener must
    // inherit it while this is the case, despite the stable TLS roles.
    host.remove(h, Some(&mobile)).unwrap();
    guest.request(g).unwrap();
    wait("remaining upstream takes precedence", || {
        host.settings().target(h).unwrap().exclude_git
            && link(host, h, &guest.id).unwrap().via.unwrap().last_source == Some(false)
            && link(guest, g, &host.id).unwrap().via.unwrap().last_source == Some(true)
    });
    assert!(!guest.platform.inbox.join(".git").exists());
    assert!(host.set_exclusions(h, None, Some(false)).is_err());

    // Removing the last phone registration must not leave both PCs locked
    // out of the settings. The original listener is now the stable owner.
    guest.remove(g, Some(&mobile)).unwrap();
    guest.request(g).unwrap();
    wait("one independent owner", || {
        link(host, h, &guest.id).unwrap().via.unwrap().last_source == Some(true)
            && link(guest, g, &host.id).unwrap().via.unwrap().last_source == Some(false)
    });
    assert!(guest.set_exclusions(g, None, Some(false)).is_err());
    host.set_exclusions(h, None, Some(false)).unwrap();
    guest.request(g).unwrap();
    wait("new owner controls exclusions", || {
        guest.platform.inbox.join(".git/private").exists()
    });
    stop(a);
    stop(b);
}

#[test]
fn introduced_offline_then_restarted_pcs_sync_directly_without_a_phone() {
    let dir = tempdir().unwrap();
    let (pa, pb, pp) = (port(), port(), port());
    let a = device(dir.path(), "alpha", pa);
    let phone = device(dir.path(), "phone", pp);
    let file = a.platform.inbox.join("共有.txt");
    fs::write(&file, "initial").unwrap();
    fs::write(a.platform.inbox.join("unrelated"), "private").unwrap();
    let first = item(&a, &file);
    let shared = qr(&a, &first, &phone, None, Direction::Both);
    let a_key = a.id.clone();
    let phone_key = phone.id.clone();
    let mobile_path = phone
        .settings()
        .target(&shared)
        .unwrap()
        .profile
        .root
        .join("共有.txt");
    stop(a);

    let b = device(dir.path(), "beta", pb);
    let second = add(&b);
    let b_key = b.id.clone();
    let dst = b.platform.inbox.join("共有.txt");
    fs::write(b.platform.inbox.join("local-only"), "private").unwrap();
    qr(&b, &second, &phone, Some(&shared), Direction::Both);
    let via_b = link(&b, &second, &a_key).unwrap();
    assert!(!via_b.host && via_b.address.is_empty() && via_b.last.is_none());
    assert_eq!(via_b.via.as_ref().unwrap().peer, phone_key);
    assert_eq!(via_b.remote, first);
    assert_eq!(fs::read_to_string(&dst).unwrap(), "initial");
    stop(b);
    stop(phone);

    // A and B have never been online together. A now learns about B even
    // though the phone received no new bytes at B's initial enrollment.
    let a = device(dir.path(), "alpha", pa);
    let phone = device(dir.path(), "phone", pp);
    wait("authenticated introduction of B", || {
        link(&a, &first, &b_key).is_some()
    });
    let via_a = link(&a, &first, &b_key).unwrap();
    assert!(via_a.host && via_a.last.is_none());
    assert_eq!(via_a.remote, second);
    assert_eq!(via_a.grant, via_b.grant);
    assert_ne!(via_a.grant, link(&a, &first, &phone.id).unwrap().grant);
    stop(phone);
    stop(a);

    // Only B changed its copy before the first PC-to-PC run. A common
    // authenticated baseline wins over the first-run source preference.
    fs::write(&dst, "edited on B").unwrap();
    let a = device(dir.path(), "alpha", pa);
    let b = device(dir.path(), "beta", pb);
    wait("both direct receipts", || {
        synced(&a, &first, &b.id) && synced(&b, &second, &a.id)
    });
    assert_eq!(fs::read_to_string(&file).unwrap(), "edited on B");
    assert_eq!(fs::read_to_string(&mobile_path).unwrap(), "initial");
    assert!(!a.platform.inbox.join("local-only").exists());
    assert!(!b.platform.inbox.join("unrelated").exists());
    let receipt = a
        .settings()
        .history
        .into_iter()
        .find(|e| e.peer == "beta")
        .unwrap();
    assert_eq!(receipt.profile.link, Link::Lan);
    assert_eq!(receipt.totals.conflicts, 0);
    assert_eq!(receipt.totals.received, 1);
    assert_eq!(link(&b, &second, &a.id).unwrap().address, "127.0.0.1");
    assert!(link(&a, &first, &phone_key).is_some());
    assert!(link(&b, &second, &phone_key).is_some());
    stop(a);
    stop(b);
}

#[test]
fn direction_and_pc_registration_survive_paused_and_unpaired_android() {
    let dir = tempdir().unwrap();
    let (pa, pb) = (port(), port());
    let a = device(dir.path(), "one", pa);
    let b = device(dir.path(), "two", pb);
    let phone = device(dir.path(), "phone", port());
    let first = add(&a);
    let second = add(&b);
    let shared = qr(&a, &first, &phone, None, Direction::Phone);
    qr(&b, &second, &phone, Some(&shared), Direction::Pc);
    wait("composed one-way transfer", || {
        synced(&a, &first, &b.id) && synced(&b, &second, &a.id)
    });
    let direct = link(&a, &first, &b.id).unwrap();
    assert!(direct.sends() && !direct.receives());
    assert_eq!(direct.direction, Direction::Phone);
    assert!(!link(&b, &second, &a.id).unwrap().sends());
    a.toggle(&first, Some(&phone.id), false).unwrap();
    wait("phone ready to introduce B", || idle(&phone));
    let authenticated = phone.settings().target(&shared).unwrap().clone();
    assert_eq!(advertised(&phone, &authenticated, &a.id).unwrap(), 1);
    phone.toggle(&shared, Some(&b.id), false).unwrap();
    assert_eq!(advertised(&phone, &authenticated, &a.id).unwrap(), 0);
    fs::write(b.platform.inbox.join("private"), "never upload").unwrap();
    fs::write(a.platform.inbox.join("file"), "first").unwrap();
    b.request(&second).unwrap();
    wait("PCs despite phone pause", || {
        b.platform.inbox.join("file").exists()
    });
    assert!(!a.platform.inbox.join("private").exists());
    wait("direct endpoints idle", || {
        idle(&a) && idle(&b) && idle(&phone)
    });
    phone.remove(&shared, Some(&b.id)).unwrap();
    assert_eq!(advertised(&phone, &authenticated, &a.id).unwrap(), 0);
    phone.remove(&shared, None).unwrap();
    assert!(advertised(&phone, &authenticated, &a.id).is_err());
    a.remove(&first, Some(&phone.id)).unwrap();
    b.remove(&second, Some(&phone.id)).unwrap();
    stop(phone);
    stop(a);
    stop(b);
    let a = device(dir.path(), "one", pa);
    let b = device(dir.path(), "two", pb);
    assert_eq!(link(&a, &first, &b.id).unwrap().grant, direct.grant);
    assert_eq!(a.settings().target(&first).unwrap().devices.len(), 1);
    assert_eq!(b.settings().target(&second).unwrap().devices.len(), 1);
    fs::write(a.platform.inbox.join("later"), "next").unwrap();
    b.request(&second).unwrap();
    wait("PCs after phone unpair", || {
        b.platform.inbox.join("later").exists()
    });
    assert!(!a.platform.inbox.join("private").exists());
    stop(a);
    stop(b);
}

#[test]
fn removing_a_direct_peer_blocks_reintroduction_but_phone_sync_still_works() {
    let dir = tempdir().unwrap();
    let pa = port();
    let a = device(dir.path(), "one", pa);
    let b = device(dir.path(), "two", port());
    let phone = device(dir.path(), "phone", port());
    let first = add(&a);
    let second = add(&b);
    let shared = qr(&a, &first, &phone, None, Direction::Both);
    qr(&b, &second, &phone, Some(&shared), Direction::Both);
    wait("introduced", || {
        synced(&a, &first, &b.id) && synced(&b, &second, &a.id)
    });
    a.toggle(&first, Some(&b.id), false).unwrap();
    let path = phone
        .settings()
        .target(&shared)
        .unwrap()
        .profile
        .root
        .clone();
    fs::write(path.join("while-paused"), "mobile").unwrap();
    phone.request(&shared).unwrap();
    wait("mobile fallback", || {
        a.platform.inbox.join("while-paused").exists() && idle(&a)
    });
    assert!(!link(&a, &first, &b.id).unwrap().enabled);
    a.remove(&first, Some(&b.id)).unwrap();
    assert!(link(&a, &first, &b.id).is_none());
    stop(a);
    let a = device(dir.path(), "one", pa);
    fs::write(path.join("after-unpair"), "mobile").unwrap();
    phone.request(&shared).unwrap();
    wait("phone can still sync", || {
        a.platform.inbox.join("after-unpair").exists() && idle(&a)
    });
    let settings = Settings::load(&a.platform).unwrap();
    let target = settings.target(&first).unwrap();
    assert!(target.binding(&b.id).is_none() && target.blocked_peers.contains(&b.id));
    assert!(target.binding(&phone.id).unwrap().enabled);
    stop(a);
    stop(b);
    stop(phone);
}
