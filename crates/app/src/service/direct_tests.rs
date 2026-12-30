use super::*;

fn pc(c: &str, direction: Direction, phone_source: bool) -> Binding {
    Binding {
        peer: c.repeat(64),
        name: format!("PC {c}"),
        mobile: false,
        rules: Default::default(),
        keep_expired: false,
        range_revision: Default::default(),
        via: None,
        peer_root: None,
        remote: c.repeat(32),
        grant: random_hex(16).unwrap(),
        host: false,
        source: Some(phone_source),
        prefer_source: true,
        direction,
        link: Link::Usb,
        address: String::new(),
        port: lan::DEFAULT_PORT,
        usb_key: None,
        remote_features: Some(Features {
            policy: Some(SyncPolicy::default()),
            ..Default::default()
        }),
        excluded: false,
        enabled: true,
        last: Some("first sync".into()),
    }
}

fn phone(pc: &Binding) -> Binding {
    Binding {
        peer: "f".repeat(64),
        name: "Android".into(),
        mobile: true,
        remote: "d".repeat(32),
        host: true,
        source: pc.source.map(|x| !x),
        ..pc.clone()
    }
}

fn offer(to: &Binding, other: &Binding) -> Option<Introduction> {
    let mobile = phone(to);
    Introduction::offer(&mobile.peer, &mobile.remote, to, other)
}

fn target(id: &str, devices: Vec<Binding>) -> Target {
    serde_json::from_value(serde_json::json!({
        "id":id, "devices":devices, "enabled":true,
        "profile":{"root":id, "direction":"Both", "link":"Lan", "address":"", "port":lan::DEFAULT_PORT},
        "scope":{"resolved":id, "directory":true}
    })).unwrap()
}

#[test]
fn restricted_phone_grants_do_not_create_or_bypass_one_way_windows() {
    let mut a = pc("a", Direction::Phone, false);
    let b = pc("b", Direction::Pc, true);
    let mobile = phone(&a);
    let direct = offer(&a, &b).unwrap().accept(&a.peer, &mobile).unwrap();
    let mut t = target(&a.remote, vec![mobile.clone(), direct]);
    a.rules.days = Some(7);
    assert!(offer(&a, &b).is_none() && offer(&b, &a).is_none());
    t.restrict_routes(&mobile.peer, true);
    assert!(t.devices[0].available() && !t.devices[1].available());
    t.restrict_routes(&mobile.peer, false);
    assert!(t.devices[1].available());
    t.restrict_routes(&mobile.peer, true);
    t.devices.remove(0);
    assert!(!t.devices[0].available());
}

#[test]
fn all_four_registration_modes_only_compose_authorized_flows() {
    let modes = [
        (Direction::Both, true),
        (Direction::Both, false),
        (Direction::Phone, false),
        (Direction::Pc, true),
    ];
    for (a_mode, a_source) in modes {
        for (b_mode, b_source) in modes {
            let a = pc("a", a_mode, a_source);
            let b = pc("b", b_mode, b_source);
            let to_b = a_mode != Direction::Pc && b_mode != Direction::Phone;
            let to_a = b_mode != Direction::Pc && a_mode != Direction::Phone;
            let first = offer(&a, &b);
            let second = offer(&b, &a);
            assert_eq!(first.is_some(), to_a || to_b);
            assert_eq!(second.is_some(), first.is_some());
            if let (Some(first), Some(second)) = (first, second) {
                let ab = first.accept(&a.peer, &phone(&a)).unwrap();
                let ba = second.accept(&b.peer, &phone(&b)).unwrap();
                assert_eq!(ab.grant, ba.grant);
                assert_eq!(ab.direction, ba.direction);
                assert_ne!(ab.host, ba.host);
                assert_eq!((ab.sends(), ab.receives()), (to_b, to_a));
                assert_eq!((ba.sends(), ba.receives()), (to_a, to_b));
                assert_eq!((ab.link, ba.link), (Link::Lan, Link::Lan));
                assert!(ab.address.is_empty() && ba.address.is_empty());
                if to_b != to_a {
                    assert_eq!(ab.source, Some(to_b));
                    assert_eq!(ba.source, Some(to_a));
                }
            }
        }
    }
}

#[test]
fn legacy_local_authority_stays_bound_to_the_exact_introducing_registration() {
    let a = pc("a", Direction::Both, false);
    let b = pc("b", Direction::Both, false);
    let mobile = phone(&b);
    let direct = offer(&b, &a).unwrap().accept(&b.peer, &mobile).unwrap();
    let via = direct.via.as_ref().unwrap();
    assert!(via.check_policy && !direct.host);
    let mut item = target(&b.remote, vec![mobile, direct.clone()]);
    assert_eq!(via.introducer(&item), Some(&item.devices[0]));
    assert!(via.has_local_source(&item));
    assert!(item.upstream().is_none());
    item.devices[0].enabled = false;
    assert!(via.introducer(&item).is_some());
    assert!(via.has_local_source(&item));
    item.devices[0].grant = random_hex(16).unwrap();
    assert!(via.introducer(&item).is_none());
    assert!(!via.has_local_source(&item));
    item.devices[0].grant = via.grant.clone();
    item.devices[0].source = Some(false);
    assert!(!via.has_local_source(&item));
    item.devices.remove(0);
    assert!(via.introducer(&item).is_none());
    assert!(!via.has_local_source(&item));
    assert_eq!(item.upstream().unwrap().peer, a.peer);
}

#[test]
fn no_chain_from_paused_unconfirmed_legacy_or_introduced_peers() {
    let a = pc("a", Direction::Both, false);
    let mut b = pc("b", Direction::Both, true);
    assert!(offer(&a, &a).is_none());
    let old = offer(&a, &b).unwrap();
    let introduced = offer(&b, &a).unwrap().accept(&b.peer, &phone(&b)).unwrap();
    assert!(offer(&b, &introduced).is_none());
    b.grant = random_hex(16).unwrap();
    assert_ne!(offer(&a, &b).unwrap().grant, old.grant);
    b.enabled = false;
    assert!(offer(&a, &b).is_none() && offer(&b, &a).is_none());
    b.enabled = true;
    b.last = None;
    assert!(offer(&a, &b).is_none());
    b.last = Some("synced with old app".into());
    b.remote_features = Some(Features::default());
    assert!(offer(&a, &b).is_none());
}

#[test]
fn an_introduction_cannot_expand_a_local_grant_or_change_the_pinned_root() {
    let a = pc("a", Direction::Phone, false);
    let b = pc("b", Direction::Pc, true);
    let introduction = || offer(&a, &b).unwrap();
    let mobile = phone(&a);
    let mut invalid = introduction();
    invalid.grant = mobile.grant.clone();
    assert!(invalid.accept(&a.peer, &mobile).is_err());
    let mut invalid = introduction();
    invalid.direction = Direction::Both;
    assert!(invalid.accept(&a.peer, &mobile).is_err());
    let mut invalid = introduction();
    invalid.remote = "../other".into();
    assert!(invalid.accept(&a.peer, &mobile).is_err());
    let mut invalid = introduction();
    invalid.peer = a.peer.clone();
    assert!(invalid.accept(&a.peer, &mobile).is_err());
    assert!(introduction().accept(&a.peer, &b).is_err());
    let mut fake_phone = mobile;
    fake_phone.mobile = false;
    assert!(introduction().accept(&a.peer, &fake_phone).is_err());
}

#[test]
fn an_introduction_must_not_reuse_a_grant_from_another_item() {
    let a = pc("a", Direction::Both, false);
    let b = pc("b", Direction::Both, true);
    let c = pc("c", Direction::Both, true);
    let mobile = phone(&a);
    let mut direct = offer(&a, &b).unwrap().accept(&a.peer, &mobile).unwrap();
    direct.grant = c.grant.clone();
    let key = (a.remote.clone(), mobile.peer.clone());
    let mut settings: Settings = serde_json::from_value(serde_json::json!({
        "name":"local", "wifi_only":false, "history":[]
    }))
    .unwrap();
    settings.targets.push(target(&key.0, vec![mobile.clone()]));
    settings.targets.push(target(&"e".repeat(32), vec![c]));
    let before = settings.clone();
    let exchange = Exchange {
        roster: vec![direct],
        ..Default::default()
    };
    assert!(exchange.apply(&mut settings, &key, &mobile).is_empty());
    assert_eq!(settings, before);
}

#[test]
fn priority_survives_a_long_poll_but_not_failure_or_expiry() {
    let a = pc("a", Direction::Both, false);
    let b = pc("b", Direction::Both, true);
    let mobile = phone(&a);
    let direct = offer(&a, &b).unwrap().accept(&a.peer, &mobile).unwrap();
    let item = target(&a.remote, vec![mobile.clone(), direct.clone()]);
    let mut priority = Priority::default();
    let now = Instant::now();
    let interval = Duration::from_secs(3600);
    priority.record(&direct, true, now, interval);
    assert!(
        priority
            .recent(&item, &mobile, now + interval)
            .contains(&direct.grant)
    );
    assert!(
        priority
            .recent(&item, &mobile, now + interval + Duration::from_secs(10))
            .is_empty()
    );
    priority.record(&direct, false, now + interval, interval);
    assert!(!priority.direct.contains_key(&direct.grant));
    priority.record(&direct, true, now, Duration::from_secs(30));
    assert_eq!(priority.direct[&direct.grant], now + RECENT);
}
