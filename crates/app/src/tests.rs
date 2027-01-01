//! Integration tests use separate identities, state roots, actual TLS sockets
//! and the production worker. QR frames enter at the camera callback boundary.
use super::*;
use std::{
    fs,
    net::Ipv4Addr,
    path::{Path, PathBuf},
};
use tempfile::tempdir;

use crate::lan::test_port as port;
#[cfg(windows)]
#[path = "tests/android_clipboard.rs"]
mod android_clipboard;
#[path = "tests/destinations.rs"]
mod destinations;
#[path = "tests/direct.rs"]
mod direct;
#[path = "tests/initial.rs"]
mod initial;
#[path = "tests/new_features.rs"]
mod new_features;
#[path = "tests/retention.rs"]
mod retention;
#[path = "tests/sharing.rs"]
mod sharing;

fn device(dir: &Path, name: &str, port: u16) -> Arc<Engine> {
    let home = dir.join(name);
    let platform = Platform {
        state: home.join("state"),
        inbox: home.join("Sync"),
        shared: home.clone(),
        device: name.into(),
        all_files: true,
        lan: true,
        usb: false,
        dark: false,
        resident: true,
        resident_error: String::new(),
    };
    fs::create_dir_all(&platform.inbox).unwrap();
    fs::create_dir_all(&platform.state).unwrap();
    let e = Engine::new(platform, port).unwrap();
    e.start();
    e
}

fn item(e: &Engine, root: impl Into<PathBuf>) -> String {
    let mut profile = Profile::new(&e.platform);
    profile.root = root.into();
    e.add(profile).unwrap()
}
fn add(e: &Engine) -> String {
    item(e, &e.platform.inbox)
}
fn wait(hint: &str, check: impl Fn() -> bool) {
    wait_with_details(hint, check, String::new);
}

fn wait_for_peers(hint: &str, a: &Engine, b: &Engine, check: impl Fn() -> bool) {
    wait_with_details(hint, check, || {
        let describe = |engine: &Engine| {
            let data = engine.inner();
            format!(
                "{} active={} pending={} waiting={} issue={:?} errors={:?} last error={:?}",
                engine.platform.device,
                data.task.is_some(),
                data.schedule.requested.len(),
                data.status.waiting.len(),
                data.status.issue,
                data.status.errors.values().collect::<Vec<_>>(),
                data.prefs.history.first().and_then(|e| e.error.as_deref()),
            )
        };
        format!("\n{}\n{}", describe(a), describe(b))
    });
}

fn wait_with_details(hint: &str, check: impl Fn() -> bool, details: impl Fn() -> String) {
    // Hosted Windows runners can take longer to flush a three-peer transfer.
    // This changes only the test deadline. Production timeouts stay unchanged.
    let limit = std::env::var("N2K_TEST_WAIT_SECONDS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(18)
        .clamp(1, 120);
    let start = Instant::now();
    while !check() {
        assert!(
            start.elapsed() < Duration::from_secs(limit),
            "timeout: {hint}{}",
            details()
        );
        thread::sleep(Duration::from_millis(35));
    }
}

fn stop(e: Arc<Engine>) {
    e.stopped.store(true, Ordering::Release);
    e.cancel_pair();
    let weak = Arc::downgrade(&e);
    drop(e);
    wait("engine shut down", || weak.strong_count() == 0);
}

fn code(e: &Engine) -> String {
    match e.snapshot().1.pair {
        PairView::Show { value, .. } => value.to_string(),
        _ => panic!("no active invitation"),
    }
}

fn qr(
    host: &Arc<Engine>,
    id: &str,
    guest: &Arc<Engine>,
    destination: Option<&str>,
    mode: Direction,
) -> String {
    let forwarding = destination.is_some_and(|id| {
        guest
            .settings()
            .target(id)
            .unwrap()
            .devices
            .iter()
            .any(|b| b.peer != host.id)
    });
    qr_roles(
        host,
        id,
        guest,
        destination,
        mode,
        mode == Direction::Phone || (mode == Direction::Both && !forwarding),
    )
}

fn scan_qr(
    host: &Arc<Engine>,
    server: PairTarget,
    guest: &Arc<Engine>,
    client: Option<PairTarget>,
) {
    let wants_inbox = client.is_none();
    host.offer_target(server, Method::Qr, None).unwrap();
    scan_invitation(host, guest, client);
    if wants_inbox {
        accept_inbox(guest);
    }
}

fn accept_inbox(guest: &Engine) {
    wait("authenticated destination or reused registration", || {
        matches!(
            guest.snapshot().1.pair,
            PairView::Destination { .. } | PairView::Done(..) | PairView::Failed(_)
        )
    });
    if let PairView::Destination { expires, fixed, .. } = guest.snapshot().1.pair {
        let choice = if fixed.is_some() {
            SaveTo::Fixed
        } else {
            SaveTo::Inbox {}
        };
        guest.choose_destination(expires, choice, false);
    }
}

fn scan_invitation(host: &Arc<Engine>, guest: &Arc<Engine>, client: Option<PairTarget>) {
    let saved_grants = || {
        guest
            .settings()
            .targets
            .iter()
            .filter_map(|t| t.binding(&host.id).map(|b| (t.id.clone(), b.grant.clone())))
            .collect::<Vec<_>>()
    };
    let before = saved_grants();
    let text = code(host);
    let mut invite = pairing::Invite::parse(&text).unwrap();
    assert_eq!(invite.id, host.id);
    invite.endpoints = vec![SocketAddrV4::new(Ipv4Addr::LOCALHOST, host.port)];
    wait("waiting for QR", || {
        lan::probe(invite.endpoints[0], false, &host.id).is_ok()
    });
    guest.scan_target(client).unwrap();
    guest.scanned(format!("{}:127.0.0.1", text.rsplit_once(':').unwrap().0));
    wait("second image", || {
        matches!(host.snapshot().1.pair, PairView::Show { second: true, .. })
    });
    assert_eq!(saved_grants(), before);
    let second = code(host);
    assert!(second.starts_with("N2K2:"));
    guest.scanned(second);
}

fn qr_roles(
    host: &Arc<Engine>,
    id: &str,
    guest: &Arc<Engine>,
    destination: Option<&str>,
    mode: Direction,
    host_source: bool,
) -> String {
    let mut server = PairTarget::existing(host.settings().target(id).unwrap().clone());
    let mut client =
        destination.map(|id| PairTarget::existing(guest.settings().target(id).unwrap().clone()));
    server.source = host_source;
    server.send_only = mode == Direction::Phone;
    if let Some(peer) = &mut client {
        peer.source = !host_source;
        peer.send_only = mode == Direction::Pc;
        if host_source {
            peer.kind = server.kind;
        } else {
            server.kind = peer.kind;
        }
    }
    scan_qr(host, server, guest, client);
    wait("registration", || {
        matches!(guest.snapshot().1.pair, PairView::Done(..))
    });
    let PairView::Done(local, _) = guest.snapshot().1.pair else {
        unreachable!()
    };
    wait_for_peers("initial sync", host, guest, || {
        guest
            .settings()
            .target(&local)
            .unwrap()
            .binding(&host.id)
            .unwrap()
            .last
            .is_some()
    });
    wait_for_peers("both acknowledged", host, guest, || {
        host.settings()
            .target(id)
            .unwrap()
            .binding(&guest.id)
            .unwrap()
            .last
            .is_some()
    });
    local
}

#[test]
fn authenticated_lanes_transfer_both_directions_and_close_with_primary() -> Result<()> {
    let root = tempdir()?;
    let host = device(root.path(), "host", port());
    let guest = device(root.path(), "guest", port());
    let h = add(&host);
    let g = add(&guest);
    let data = |blocks: usize| {
        (0..blocks)
            .flat_map(|i| vec![i as u8; 1024 * 1024])
            .chain([87, 55, 2])
            .collect::<Vec<_>>()
    };
    let a = data(5);
    let b = data(4);
    fs::write(host.platform.inbox.join("a"), &a)?;
    fs::write(guest.platform.inbox.join("b"), &b)?;
    // Exercise the full production connection path with small test files.
    for engine in [&host, &guest] {
        // Without background sync the listener must stay open for the
        // active request, even after the registration offer is consumed.
        engine.edit(|s| {
            s.resident = false;
            Ok(())
        })?;
        engine.lane_test.force.store(3, Ordering::Relaxed);
    }
    qr(&host, &h, &guest, Some(&g), Direction::Both);
    for engine in [&host, &guest] {
        assert_eq!(engine.lane_test.opened.load(Ordering::Relaxed), 3);
        assert!(engine.settings().history[0].error.is_none());
        assert!(engine.lanes.lock().unwrap().is_none());
    }
    assert!(fs::read(guest.platform.inbox.join("a"))? == a);
    assert!(fs::read(host.platform.inbox.join("b"))? == b);
    wait("all auxiliary sessions closed", || {
        host.connections.counts() == (0, 0)
    });

    // Leave one authorized slot for the primary. Further handshakes may
    // start, but no lane can be promoted. Both peers must use one stream.
    let occupied = (0..5)
        .map(|i| {
            let control = Control {
                admission: Some(
                    host.connections
                        .admit(Ipv4Addr::new(127, 0, 1, i), Instant::now())
                        .unwrap(),
                ),
                ..Control::default()
            };
            control.routing().unwrap();
            control.authorize().unwrap();
            control
        })
        .collect::<Vec<_>>();
    fs::write(host.platform.inbox.join("fallback"), b"fallback")?;
    host.request(&h)?;
    guest.request(&g)?;
    wait("fallback to the primary stream", || {
        host.connections.counts() == (0, 5)
            && guest.platform.inbox.join("fallback").is_file()
            && [&host, &guest].iter().all(|e| {
                e.lane_test.opened.load(Ordering::Relaxed) == 0 && e.inner().task.is_none()
            })
    });
    drop(occupied);
    assert_eq!(
        fs::read(guest.platform.inbox.join("fallback"))?,
        b"fallback"
    );
    assert!(host.lanes.lock().unwrap().is_none());
    assert_eq!(host.restore_legacy_history()?, 1);
    assert_eq!(host.restore_legacy_history()?, 0);
    stop(host);
    stop(guest);
    Ok(())
}

#[test]
fn qr_bridge_forwards_changes_after_restart_without_simultaneous_pcs() {
    let root = tempdir().unwrap();
    let pa = port();
    let a = device(root.path(), "alpha", pa);
    let p = device(root.path(), "phone", port());
    let target = add(&a);
    fs::write(a.platform.inbox.join("写真.jpg"), b"1").unwrap();
    let shared = qr(&a, &target, &p, None, Direction::Both);
    let local = p.settings().target(&shared).unwrap().profile.root.clone();
    assert_eq!(fs::read(local.join("写真.jpg")).unwrap(), b"1");
    stop(a);
    let b = device(root.path(), "beta", port());
    let target_b = add(&b);
    fs::write(b.platform.inbox.join("文書.txt"), b"2").unwrap();
    qr(&b, &target_b, &p, Some(&shared), Direction::Both);
    assert_eq!(p.settings().target(&shared).unwrap().devices.len(), 2);
    assert_eq!(fs::read(b.platform.inbox.join("写真.jpg")).unwrap(), b"1");
    assert_eq!(fs::read(local.join("文書.txt")).unwrap(), b"2");
    stop(b);
    stop(p);
    let a = device(root.path(), "alpha", pa);
    let p = device(root.path(), "phone", port());
    wait("received from offline PC", || {
        a.platform.inbox.join("文書.txt").exists()
    });
    assert_eq!(fs::read(a.platform.inbox.join("文書.txt")).unwrap(), b"2");
    wait("independent introduction from the phone", || {
        let prefs = a.settings();
        let t = prefs.target(&target).unwrap();
        t.devices.len() == 2
            && t.devices
                .iter()
                .any(|d| d.via.is_some() && d.remote == target_b)
    });
    assert!(
        a.settings()
            .target(&target)
            .unwrap()
            .binding(&p.id)
            .unwrap()
            .mobile
    );
    assert!(matches!(p.snapshot().1.pair, PairView::None));
    stop(a);
    stop(p);
}

#[test]
fn single_file_stays_limited_on_both_links_and_does_not_export_siblings() {
    let root = tempdir().unwrap();
    let a = device(root.path(), "alpha", port());
    let b = device(root.path(), "beta", port());
    let p = device(root.path(), "phone", port());
    let file = a.platform.inbox.join("研究.md");
    fs::write(&file, b"note").unwrap();
    fs::write(a.platform.inbox.join("out-of-scope"), b"ignore").unwrap();
    let first = item(&a, &file);
    let middle = qr(&a, &first, &p, None, Direction::Both);
    let phone = p.settings().target(&middle).unwrap().clone();
    assert!(!phone.directory());
    assert_eq!(phone.label(), "研究.md");
    assert_eq!(phone.profile.root, p.platform.inbox);
    assert_eq!(phone.profile.selected.as_deref(), Some("研究.md"));
    assert!(!phone.profile.root.join("out-of-scope").exists());
    fs::write(phone.profile.root.join("private.txt"), b"not for beta").unwrap();
    fs::write(b.platform.inbox.join("unrelated"), b"not for phone").unwrap();
    let last = add(&b);
    qr(&b, &last, &p, Some(&middle), Direction::Both);
    assert_eq!(fs::read(b.platform.inbox.join("研究.md")).unwrap(), b"note");
    assert!(!b.platform.inbox.join("private.txt").exists());
    assert!(!phone.profile.root.join("unrelated").exists());
    assert!(!b.settings().target(&last).unwrap().directory());
    stop(a);
    stop(b);
    stop(p);
}

#[test]
fn code_roles_pause_exact_grants_and_automatic_local_discovery() {
    let root = tempdir().unwrap();
    let port = port();
    let host = device(root.path(), "pc1", port);
    let guest = device(root.path(), "pc2", port);
    let id = add(&host);
    let local = add(&guest);
    assert_eq!(add(&guest), local);
    host.offer(&id, Method::Code, Direction::Phone, None)
        .unwrap();
    let password = code(&host);
    assert_eq!(password.len(), 8);
    assert!(password.bytes().all(|b| b.is_ascii_alphanumeric()));
    fs::write(host.platform.inbox.join("sent"), "ok").unwrap();
    fs::write(guest.platform.inbox.join("private"), "local").unwrap();
    assert!(guest.join(&local, password[..4].to_owned()).is_err());
    assert!(guest.join(&local, "ABC DEF12".into()).is_err());
    assert!(guest.join(&local, "ABCDEF123".into()).is_err());
    assert!(guest.inner().pair.is_none());
    let mut grouped = password.to_lowercase();
    grouped.insert(4, ' ');
    guest.join(&local, grouped).unwrap();
    wait("pc enrollment", || {
        guest
            .settings()
            .history
            .first()
            .is_some_and(|e| e.error.is_none())
    });
    assert!(guest.platform.inbox.join("sent").exists());
    assert!(!host.platform.inbox.join("private").exists());
    let device = guest
        .settings()
        .target(&local)
        .unwrap()
        .binding(&host.id)
        .unwrap()
        .clone();
    assert_eq!(device.remote, id);
    host.toggle(&id, Some(&guest.id), false).unwrap();
    fs::write(host.platform.inbox.join("later"), "paused").unwrap();
    assert!(
        guest
            .sync_guest(&(local.clone(), host.id.clone()), &device)
            .is_err()
    );
    assert!(!guest.platform.inbox.join("later").exists());
    host.toggle(&id, Some(&guest.id), true).unwrap();
    guest
        .edit(|s| {
            let b = &mut s.target_mut(&local)?.devices[0];
            b.address = "127.0.0.77".into();
            Ok(())
        })
        .unwrap();
    guest.request(&local).unwrap();
    wait("discovery after address change", || {
        guest.platform.inbox.join("later").exists()
    });
    wait("success recorded", || {
        guest.settings().target(&local).unwrap().devices[0].address == "127.0.0.1"
    });
    // Replace only the local grant. Correct peer and paths cannot authorize a stale grant.
    guest
        .edit(|s| {
            s.target_mut(&local)?.devices[0].grant = random_hex(16)?;
            Ok(())
        })
        .unwrap();
    fs::write(host.platform.inbox.join("blocked"), "private").unwrap();
    assert!(
        guest
            .sync_guest(&(local.clone(), host.id.clone()), &device)
            .is_err()
    );
    assert!(!guest.platform.inbox.join("blocked").exists());
    host.remove(&id, None).unwrap();
    assert!(host.platform.inbox.join("sent").exists());
    assert!(host.settings().targets.is_empty());
    stop(guest);
    stop(host);
}

#[test]
fn unknown_peers_only_see_the_placeholder_while_an_invitation_is_open() -> Result<()> {
    let root = tempdir()?;
    let host = device(root.path(), "private-host", port());
    let guest = device(root.path(), "private-guest", port());
    let id = add(&host);
    host.offer(&id, Method::Qr, Direction::Both, None)?;
    let handle = host
        .inner()
        .pair
        .as_ref()
        .unwrap()
        .offer
        .as_ref()
        .unwrap()
        .handle
        .clone();
    let mut wrong = handle.clone();
    wrong.replace_range(..1, if handle.starts_with('a') { "b" } else { "a" });
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    for (request, expected_legacy) in [
        (serde_json::json!("UsbDone"), false),
        (
            serde_json::json!({"Pair":{"handle":wrong,"can_offer":true}}),
            false,
        ),
        (
            serde_json::json!({"Pair":{"handle":handle,"can_offer":true}}),
            true,
        ),
    ] {
        let stream = TcpStream::connect(listener.local_addr()?)?;
        let (server, _) = listener.accept()?;
        thread::scope(|scope| -> Result<()> {
            let check = scope.spawn(|| {
                let ctl = Control::default();
                let server = ctl.attach(server)?;
                host.incoming(
                    server,
                    Some(SocketAddrV4::new(Ipv4Addr::LOCALHOST, host.port)),
                    &ctl,
                    None,
                )
            });
            let ctl = Control::default();
            let stream = ctl.attach(stream)?;
            let pending = guest.connect_peer(stream, Link::Lan, &host.id, &ctl)?;
            assert_eq!(pending.peer().name, "N2K");
            // Knowing the listener ID does not give the guest a registration.
            let mut session = pending.authenticate(&host.id)?;
            protocol::send(&mut session, &request)?;
            assert!(check.join().unwrap().is_err());
            Ok(())
        })?;
        assert!(host.settings().target(&id)?.devices.is_empty());
        assert!(matches!(
            host.snapshot().1.pair,
            PairView::Show { tries: 0, legacy, second: false, .. } if legacy == expected_legacy
        ));
    }
    stop(guest);
    stop(host);
    Ok(())
}

#[test]
fn invitation_snapshots_share_one_buffer_and_release_it_on_cancel() {
    let root = tempdir().unwrap();
    let host = device(root.path(), "host", port());
    let id = add(&host);
    for method in [Method::Code, Method::Qr] {
        host.offer(&id, method, Direction::Both, None).unwrap();
        let PairView::Show { value, .. } = host.snapshot().1.pair else {
            panic!()
        };
        let (secret, display) = {
            let data = host.inner();
            let t = data.pair.as_ref().unwrap().offer.as_ref().unwrap();
            assert!(Arc::ptr_eq(&t.display.0, &value.0));
            assert_eq!(
                Arc::ptr_eq(&t.display.0, &t.secret.0),
                method == Method::Code
            );
            (Arc::downgrade(&t.secret.0), Arc::downgrade(&t.display.0))
        };
        host.cancel_pair();
        drop(value);
        wait("release invitation", || {
            secret.strong_count() == 0 && display.strong_count() == 0
        });
    }
    stop(host);
}

#[test]
fn bad_code_expires_after_three_tries_without_persisting_a_peer() {
    let root = tempdir().unwrap();
    let p = port();
    let a = device(root.path(), "pc", p);
    let b = device(root.path(), "guest", p);
    let id = add(&a);
    let local = add(&b);
    fs::write(a.platform.inbox.join("private"), "only me").unwrap();
    a.offer(&id, Method::Code, Direction::Both, None).unwrap();
    let mut wrong = code(&a);
    let replacement = if wrong.starts_with('A') { "B" } else { "A" };
    wrong.replace_range(..1, replacement);
    for _ in 0..3 {
        b.join(&local, wrong.clone()).unwrap();
        wait("wrong code rejected", || {
            matches!(b.snapshot().1.pair, PairView::Failed(_))
        });
    }
    wait("attempt limit", || {
        matches!(a.snapshot().1.pair, PairView::Failed(_))
    });
    assert!(a.settings().targets[0].devices.is_empty());
    assert!(b.settings().targets[0].devices.is_empty());
    assert!(!b.platform.inbox.join("private").exists());
    stop(a);
    stop(b);
}

#[test]
fn no_pairing_with_one_qr_cancelled_or_expired_invitations() {
    let root = tempdir().unwrap();
    let a = device(root.path(), "alpha", port());
    let b = device(root.path(), "phone", port());
    let target = add(&a);
    a.offer(&target, Method::Qr, Direction::Both, None).unwrap();
    let first = code(&a);
    let prefix = first.rsplit_once(':').unwrap().0;
    assert!(pairing::Invite::parse(&format!("{prefix}:8.8.8.8")).is_err());
    let first = format!("{prefix}:127.0.0.1");
    wait("qr listener", || {
        lan::probe(SocketAddrV4::new(Ipv4Addr::LOCALHOST, a.port), false, &a.id).is_ok()
    });
    b.scan(None).unwrap();
    b.scanned(first);
    wait("waiting for second QR", || {
        matches!(a.snapshot().1.pair, PairView::Show { second: true, .. })
    });
    b.cancel_pair();
    wait("aborted on both", || a.inner().pair.is_none());
    assert!(b.settings().targets.is_empty() && a.settings().targets[0].devices.is_empty());
    a.offer(&target, Method::Code, Direction::Both, None)
        .unwrap();
    a.inner().pair.as_mut().unwrap().expires = Instant::now();
    a.expire();
    assert!(a.inner().pair.is_none());
    stop(a);
    stop(b);
}

#[test]
fn failed_staging_preserves_grants_and_retry_reuses_the_same_inbox() {
    let root = tempdir().unwrap();
    let host = device(root.path(), "host", port());
    let phone = device(root.path(), "phone", port());
    let id = add(&host);
    let failed_attempt = || {
        host.offer(&id, Method::Qr, Direction::Phone, None).unwrap();
        let first = code(&host);
        wait("qr listener", || {
            lan::probe(
                SocketAddrV4::new(Ipv4Addr::LOCALHOST, host.port),
                false,
                &host.id,
            )
            .is_ok()
        });
        phone.scan(None).unwrap();
        phone.scanned(format!("{}:127.0.0.1", first.rsplit_once(':').unwrap().0));
        wait("QR2", || {
            matches!(host.snapshot().1.pair, PairView::Show { second: true, .. })
        });
        // Fail the host's configuration validation after the receiving phone
        // has prepared its candidate. Neither file may become authoritative.
        let original = std::mem::take(&mut host.inner().prefs.name);
        phone.scanned(code(&host));
        accept_inbox(&phone);
        wait("failure on both", || {
            matches!(host.snapshot().1.pair, PairView::Failed(_))
                && matches!(phone.snapshot().1.pair, PairView::Failed(_))
        });
        host.inner().prefs.name = original;
    };
    failed_attempt();
    assert!(host.settings().target(&id).unwrap().devices.is_empty());
    assert!(phone.settings().targets.is_empty());
    assert_eq!(fs::read_dir(&phone.platform.inbox).unwrap().count(), 0);
    let local = qr(&host, &id, &phone, None, Direction::Both);
    let previous = phone.settings().target(&local).unwrap().devices[0]
        .grant
        .clone();
    failed_attempt();
    for (e, name) in [(&host, &id), (&phone, &local)] {
        let prefs = Settings::load(&e.platform).unwrap();
        let device = &prefs.target(name).unwrap().devices[0];
        assert_eq!(device.grant, previous);
        assert_eq!(device.direction, Direction::Both);
    }
    assert_eq!(qr(&host, &id, &phone, None, Direction::Phone), local);
    assert_eq!(phone.settings().targets.len(), 1);
    assert_eq!(fs::read_dir(&phone.platform.inbox).unwrap().count(), 1);
    stop(phone);
    stop(host);
}

#[test]
fn cannot_revoke_a_target_while_its_provider_is_writing() {
    let root = tempdir().unwrap();
    let e = device(root.path(), "test", port());
    let id = add(&e);
    e.inner().task = Some(((id.clone(), "other".into()), Control::default()));
    assert!(e.remove(&id, None).is_err());
    assert!(e.remove(&id, Some("other")).is_err());
    assert!(Settings::load(&e.platform).unwrap().target(&id).is_ok());
    e.inner().task = None;
    e.remove(&id, None).unwrap();
    assert!(Settings::load(&e.platform).unwrap().targets.is_empty());
    stop(e);
}

#[test]
fn legacy_selections_and_folder_grants_have_distinct_scopes() {
    let root = tempdir().unwrap();
    let d = device(root.path(), "host", port());
    let path = d.platform.state.join("settings.json");
    let profile = Profile::new(&d.platform);
    let old = serde_json::json!({
        "name":"legacy", "wifi_only":false,"last":profile,
        "trusted":[{"id":"old","name":"guest","root":d.platform.inbox,"direction":"Both","scope":profile.scope().unwrap()}],
        "history":[]
    });
    // Create the legacy payload with the same permissions as the settings
    // writer. On Unix, fs::write can otherwise create a world-readable file.
    let mut file = n2k_secure::storage::StateDir::open(&d.platform.state)
        .unwrap()
        .temporary()
        .unwrap();
    serde_json::to_writer(file.as_file_mut(), &old).unwrap();
    file.persist(path).unwrap();
    let settings = Settings::load(&d.platform).unwrap();
    assert!(settings.migrated && settings.resident);
    assert_eq!(settings.theme, crate::data::Theme::Auto);
    assert_eq!(settings.targets.len(), 1);
    assert!(settings.targets[0].devices.is_empty());
    let mut first = profile.clone();
    first.tree_uri = Some("content://io.scope/tree/first".into());
    let mut second = first.clone();
    second.tree_uri = Some("content://io.scope/tree/other".into());
    assert_ne!(first.scope().unwrap(), second.scope().unwrap());
    assert_ne!(first.scope().unwrap(), profile.scope().unwrap());
    stop(d);
}

#[test]
fn no_state_directory_in_sync_and_corrupt_preferences_are_not_reset() {
    let root = tempdir().unwrap();
    let d = device(root.path(), "pc", port());
    let mut profile = Profile::new(&d.platform);
    profile.root = root.path().to_owned();
    assert!(d.add(profile).is_err());
    assert!(Engine::new(d.platform.clone(), d.port).is_err());
    assert!(
        d.edit(|s| {
            s.name = String::new();
            Ok(())
        })
        .is_err()
    );
    assert_eq!(d.settings().name, "pc");
    let config = d.platform.state.join("settings.json");
    fs::write(&config, b"corrupt").unwrap();
    assert!(Settings::load(&d.platform).is_err());
    assert_eq!(fs::read(config).unwrap(), b"corrupt");
    stop(d);
}

#[test]
#[ignore = "local throughput measurement"]
fn benchmark_encrypted_loopback() {
    use std::io::{Seek, SeekFrom};
    let root = tempdir().unwrap();
    let host = device(root.path(), "host", port());
    let phone = device(root.path(), "phone", port());
    let id = add(&host);
    let file = host.platform.inbox.join("large.bin");
    let mut output = fs::File::create(&file).unwrap();
    const MIB: u64 = 1024 * 1024;
    for i in 0..128u8 {
        output.write_all(&vec![i; MIB as usize]).unwrap();
    }
    drop(output);
    let local = qr(&host, &id, &phone, None, Direction::Both);
    let measure = |label: &str| {
        let entry = phone.settings().history[0].clone();
        assert!(entry.error.is_none());
        let t = entry.totals;
        println!(
            "{label}: {} transferred, {} reused, {} ms, {}",
            t.bytes(),
            t.reused,
            entry.duration_ms,
            crate::data::speed(t.bytes(), entry.duration_ms)
        );
        t.bytes()
    };
    let run = || {
        let before = phone.settings().history.len();
        phone.request(&local).unwrap();
        wait("transfer", || phone.settings().history.len() > before);
    };
    assert_eq!(measure("encrypted full"), 128 * MIB);
    run();
    assert_eq!(measure("unchanged"), 0);
    let mut changed = fs::OpenOptions::new().write(true).open(&file).unwrap();
    changed.seek(SeekFrom::Start(65 * MIB + 2)).unwrap();
    changed.write_all(b"!").unwrap();
    drop(changed);
    run();
    assert_eq!(measure("one byte changed"), MIB);
    let received = phone
        .settings()
        .target(&local)
        .unwrap()
        .profile
        .root
        .join("large.bin");
    assert_eq!(fs::read(file).unwrap(), fs::read(received).unwrap());
    stop(host);
    stop(phone);
}
