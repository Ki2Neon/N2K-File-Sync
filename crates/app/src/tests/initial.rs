//! Initial choices are tested at the QR callback boundary, before either
//! target has been persisted. Both sides run the production TLS workers.
use super::*;

fn folder(engine: &Engine, source: bool) -> PairTarget {
    engine
        .prepare(Profile::new(&engine.platform), Kind::Folder, source)
        .unwrap()
}

fn registered(device: &Engine, peer: &Engine) -> Target {
    wait_for_peers("automatic first transfer", device, peer, || {
        if let PairView::Failed(error) = device.snapshot().1.pair {
            panic!("{} failed to pair: {error}", device.platform.device);
        }
        device
            .settings()
            .targets
            .iter()
            .any(|t| t.binding(&peer.id).is_some_and(|d| d.last.is_some()))
    });
    let prefs = Settings::load(&device.platform).unwrap();
    assert_eq!(prefs.targets.len(), 1);
    prefs.targets.into_iter().next().unwrap()
}

fn pending_destination(receiver: &Engine) -> (Instant, Kind, String, crate::data::SendRules) {
    wait("destination after authentication", || {
        match receiver.snapshot().1.pair {
            PairView::Destination { .. } => true,
            PairView::Failed(reason) => panic!("pairing failed: {reason}"),
            _ => false,
        }
    });
    let PairView::Destination {
        expires,
        kind,
        label,
        rules,
        fixed,
        ..
    } = receiver.snapshot().1.pair
    else {
        unreachable!()
    };
    assert!(fixed.is_none());
    (expires, kind, label, rules)
}

#[test]
fn receiving_only_asks_for_a_folder_after_authentication_on_all_routes() {
    for (method, mobile_source) in [
        (Method::Qr, false),
        (Method::Qr, true),
        (Method::Code, false),
    ] {
        for kind in [Kind::File, Kind::Folder] {
            let dir = tempdir().unwrap();
            let shared_port = port();
            let desktop = device(dir.path(), "pc", shared_port);
            let other = device(
                dir.path(),
                "other",
                if method == Method::Code {
                    shared_port
                } else {
                    port()
                },
            );
            let (sender, receiver) = if mobile_source {
                (&other, &desktop)
            } else {
                (&desktop, &other)
            };
            let name = "文書.txt";
            fs::write(sender.platform.inbox.join(name), b"shared").unwrap();
            fs::write(receiver.platform.inbox.join("private"), b"private").unwrap();
            let mut profile = Profile::new(&sender.platform);
            if kind == Kind::File {
                profile.root.push(name);
                fs::write(sender.platform.inbox.join("neighbor"), b"private").unwrap();
            }
            let mut source = sender.prepare(profile, kind, true).unwrap();
            let label = source.item.label();
            if kind == Kind::Folder {
                source.send_only = true;
                source.rules.days = Some(7);
                source.rules.max_bytes = Some(1_000_000);
            }
            let expected = source.rules;
            if mobile_source {
                desktop.receive_from_phone(None).unwrap();
                scan_invitation(&desktop, &other, Some(source));
            } else {
                desktop.offer_target(source, method, None).unwrap();
                if method == Method::Qr {
                    scan_invitation(&desktop, &other, None);
                } else {
                    other.join_target(None, code(&desktop)).unwrap();
                }
            }
            let (expires, detected, shown, rules) = pending_destination(receiver);
            assert_eq!((detected, shown, rules), (kind, label, expected));
            assert!(matches!(
                receiver.snapshot().1.pair,
                PairView::Destination { peer, .. } if peer == sender.settings().name
            ));
            assert!(sender.settings().targets.is_empty() && receiver.settings().targets.is_empty());
            assert!(!receiver.platform.inbox.join(name).exists());
            let choice = SaveTo::Folder {
                profile: Profile::new(&receiver.platform),
            };
            receiver.choose_destination(expires, choice, true);
            let sent = registered(sender, receiver);
            let received = registered(receiver, sender);
            assert_eq!(sent.devices[0].name, receiver.settings().name);
            assert_eq!(received.devices[0].name, sender.settings().name);
            assert_eq!(sent.devices[0].host, !mobile_source);
            assert_eq!(received.devices[0].host, mobile_source);
            assert_eq!(sent.devices[0].source, Some(true));
            assert_eq!(received.devices[0].source, Some(false));
            assert_eq!(sent.devices[0].rules, expected);
            assert_eq!(received.devices[0].rules, expected);
            assert_eq!(received.devices[0].keep_expired, expected.limited());
            assert_eq!(sent.devices[0].keep_expired, expected.limited());
            assert_eq!(received.directory(), kind == Kind::Folder);
            assert_eq!(
                fs::read(receiver.platform.inbox.join(name)).unwrap(),
                b"shared"
            );
            assert!(!sender.platform.inbox.join("private").exists());
            assert!(!receiver.platform.inbox.join("neighbor").exists());
            if mobile_source {
                // Same authenticated device and target reuse the existing
                // destination and its local retention choice without a picker.
                let mut source = PairTarget::existing(sent);
                source.send_only = expected.active();
                source.rules = expected;
                desktop.receive_from_phone(None).unwrap();
                scan_invitation(&desktop, &other, Some(source));
                wait("rescan without duplicate", || {
                    matches!(desktop.snapshot().1.pair, PairView::Done(..))
                });
                let updated = registered(&desktop, &other);
                assert_eq!(updated.id, received.id);
                assert_eq!(updated.devices[0].keep_expired, expected.limited());
            }
            stop(desktop);
            stop(other);
        }
    }
}

#[test]
fn late_picker_result_cannot_approve_another_invite() {
    let dir = tempdir().unwrap();
    let pc = device(dir.path(), "desktop", port());
    let phone = device(dir.path(), "mobile", port());
    let invite = || {
        pc.offer_target(folder(&pc, true), Method::Qr, None)
            .unwrap();
        scan_invitation(&pc, &phone, None);
        pending_destination(&phone).0
    };
    let previous = invite();
    phone.cancel_pair();
    wait("cancelled during picker", || pc.inner().pair.is_none());
    let current = invite();
    assert_ne!(previous, current);
    phone.choose_destination(previous, SaveTo::Inbox {}, false);
    assert!(matches!(
        phone.snapshot().1.pair,
        PairView::Destination { .. }
    ));
    phone.inner().pair.as_mut().unwrap().expires = Instant::now();
    phone.expire();
    phone.choose_destination(current, SaveTo::Inbox {}, false);
    wait("expired picker disconnected", || pc.inner().pair.is_none());
    assert!(pc.settings().targets.is_empty() && phone.settings().targets.is_empty());
    assert_eq!(fs::read_dir(&phone.platform.inbox).unwrap().count(), 0);
    stop(pc);
    stop(phone);
}

#[test]
fn phone_selects_the_initial_winner_and_filters_before_scanning_the_qr() {
    for (one_way, prefer_phone) in [(false, true), (false, false), (true, false)] {
        let dir = tempdir().unwrap();
        let pc = device(dir.path(), "desktop", port());
        let phone = device(dir.path(), "mobile", port());
        let p = &phone.platform.inbox;
        let d = &pc.platform.inbox;
        for (root, content, rules) in [(p, "mobile", "local.bin\n"), (d, "desktop", "remote.bin\n")]
        {
            fs::write(root.join("doc.txt"), content).unwrap();
            fs::write(root.join(".gitignore"), rules).unwrap();
        }
        fs::write(p.join("local.bin"), "one").unwrap();
        fs::write(p.join("remote.bin"), "two").unwrap();
        fs::create_dir(p.join(".git")).unwrap();
        fs::write(p.join(".git/HEAD"), "ref").unwrap();
        fs::write(d.join("on-pc"), "pc-only").unwrap();
        let mut sender = folder(&phone, true);
        sender.item.gitignore = true;
        sender.prefer_source = prefer_phone;
        sender.send_only = one_way;
        let mut receiver = folder(&pc, false);
        receiver.item.exclude_git = true;
        scan_qr(&pc, receiver, &phone, Some(sender));
        let desktop = registered(&pc, &phone);
        let mobile = registered(&phone, &pc);
        let phone_wins = one_way || prefer_phone;
        let (winner, loser) = if phone_wins {
            ("mobile", "desktop")
        } else {
            ("desktop", "mobile")
        };
        for (root, target) in [(d, &desktop), (p, &mobile)] {
            assert!(target.gitignore && !target.exclude_git);
            assert_eq!(target.devices[0].prefer_source, phone_wins);
            assert_eq!(
                target.devices[0].direction,
                if one_way {
                    Direction::Pc
                } else {
                    Direction::Both
                }
            );
            assert_eq!(fs::read_to_string(root.join("doc.txt")).unwrap(), winner);
            let backup = fs::read_dir(root).unwrap().flatten().any(|entry| {
                entry.file_name().to_string_lossy().contains("n2k-conflict")
                    && fs::read_to_string(entry.path()).is_ok_and(|text| text == loser)
            });
            assert_eq!(backup, !one_way || root == d);
        }
        assert_eq!(desktop.upstream().unwrap().peer, phone.id);
        assert!(mobile.upstream().is_none());
        assert!(
            pc.set_exclusions(&desktop.id, Some(false), Some(true))
                .is_err()
        );
        assert_eq!(desktop.policy(), mobile.policy());
        assert_eq!(d.join("local.bin").exists(), !phone_wins);
        assert_eq!(d.join("remote.bin").exists(), phone_wins);
        assert!(d.join(".git/HEAD").exists());
        assert_eq!(p.join("on-pc").exists(), !one_way);
        stop(pc);
        stop(phone);
    }
}

#[test]
fn unpaired_legacy_items_keep_their_git_exclusion_until_the_user_changes_it() {
    let dir = tempdir().unwrap();
    let pc = device(dir.path(), "desktop", port());
    let item = add(&pc);
    let mut old = serde_json::to_value(pc.settings()).unwrap();
    let t = old["targets"][0].as_object_mut().unwrap();
    t.remove("policy_version");
    t.remove("exclude_git");
    t["gitignore"] = true.into();
    let state = pc.platform.state.clone();
    stop(pc);
    fs::write(
        state.join("settings.json"),
        serde_json::to_vec(&old).unwrap(),
    )
    .unwrap();
    let pc = device(dir.path(), "desktop", port());
    assert!(pc.settings().target(&item).unwrap().exclude_git);
    pc.set_exclusions(&item, None, Some(false)).unwrap();
    let prefs = Settings::load(&pc.platform).unwrap();
    let restored = prefs.target(&item).unwrap();
    assert!(restored.gitignore && !restored.exclude_git);
    stop(pc);
}

#[test]
fn scanning_again_cannot_roll_back_a_policy_already_seen_over_another_route() {
    let dir = tempdir().unwrap();
    let pc = device(dir.path(), "desktop", port());
    let phone = device(dir.path(), "phone", port());
    let id = add(&pc);
    let other = qr(&pc, &id, &phone, None, Direction::Both);
    let sender = pc.settings().target(&id).unwrap().clone();
    let mut newer = sender.clone();
    newer.exclude_git = true;
    newer.revise_policy().unwrap();
    phone
        .edit(|prefs| {
            prefs
                .target_mut(&other)?
                .set_policy(newer.gitignore, newer.policy());
            Ok(())
        })
        .unwrap();
    let approved = phone.settings().target(&other).unwrap().clone();
    scan_qr(&pc, PairTarget::existing(sender.clone()), &phone, None);
    wait("stale registration refused", || {
        matches!(phone.snapshot().1.pair, PairView::Failed(ref msg) if msg.contains("除外設定が古い"))
            && pc.inner().pair.is_none()
    });
    assert_eq!(pc.settings().targets, vec![sender]);
    assert_eq!(phone.settings().targets, vec![approved]);
    stop(pc);
    stop(phone);
}

#[test]
fn old_wire_stops_before_transfer_and_upgraded_grants_resume_without_pairing_again() {
    let dir = tempdir().unwrap();
    let listener = port();
    let pc = device(dir.path(), "desktop", listener);
    let phone = device(dir.path(), "phone", port());
    let id = add(&pc);
    let other = qr(&pc, &id, &phone, None, Direction::Both);
    let recipient = phone
        .settings()
        .target(&other)
        .unwrap()
        .profile
        .root
        .clone();
    let saved = pc.settings().target(&id).unwrap().devices[0].clone();
    let desktop = pc.platform.clone();
    let mobile = phone.platform.clone();
    stop(phone);
    stop(pc);
    // Version 0.3 stored the destination's preference and the last remote
    // feature flags, with no explicit owner or independent .git switch.
    for (platform, local) in [(&desktop, false), (&mobile, true)] {
        let path = platform.state.join("settings.json");
        let mut old: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let target = old["targets"][0].as_object_mut().unwrap();
        target.remove("exclude_git");
        target.remove("policy_version");
        target["gitignore"] = local.into();
        let b = target["devices"][0].as_object_mut().unwrap();
        for field in ["source", "prefer_source", "peer_root", "via"] {
            b.remove(field);
        }
        b["remote_features"] = serde_json::json!({"instant": false, "gitignore": !local});
        fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();
    }
    fs::create_dir(desktop.inbox.join(".git")).unwrap();
    fs::write(desktop.inbox.join(".git/private"), "git").unwrap();
    fs::write(desktop.inbox.join(".gitignore"), "*.local\n").unwrap();
    fs::write(desktop.inbox.join("private.local"), "private").unwrap();
    fs::write(desktop.inbox.join("public"), "updated").unwrap();
    let pc = device(dir.path(), "desktop", listener);
    let endpoint = SocketAddrV4::new(Ipv4Addr::LOCALHOST, listener);
    wait("host with a migrated grant", || {
        lan::probe(endpoint, false, &pc.id).is_ok()
    });
    for features in [
        serde_json::Value::Null,
        serde_json::json!({"gitignore":true,"instant":false}),
    ] {
        let stream = lan::connect(endpoint, false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut session = n2k_secure::establish(stream, false, &mobile.state, "phone", |peer| {
            peer.id == pc.id
        })
        .unwrap()
        .authenticate(&pc.id)
        .unwrap();
        let old = serde_json::json!({"Resume":{
            "host":id, "guest":other, "grant":saved.grant, "direction":"Both", "features":features,
        }});
        protocol::send(&mut session, &old).unwrap();
        assert_eq!(
            protocol::read::<_, serde_json::Value>(&mut session).unwrap(),
            "Unavailable"
        );
        assert!(!recipient.join("public").exists());
        assert!(
            pc.snapshot()
                .1
                .error(&id, &saved.peer)
                .unwrap()
                .contains("更新")
        );
    }
    let phone = device(dir.path(), "phone", port());
    wait("upgrade reuses the grant", || {
        recipient.join("public").is_file() && pc.snapshot().1.error(&id, &phone.id).is_none()
    });
    assert_eq!(fs::read(recipient.join("public")).unwrap(), b"updated");
    assert!(!recipient.join(".git").exists());
    assert!(!recipient.join("private.local").exists());
    for (e, name) in [(&pc, &id), (&phone, &other)] {
        let prefs = e.settings();
        let t = prefs.target(name).unwrap();
        assert!(t.gitignore && t.exclude_git);
        assert_eq!(t.devices[0].grant, saved.grant);
    }
    stop(phone);
    stop(pc);
}

#[test]
fn a_directory_at_the_incoming_filename_never_replaces_a_valid_destination() {
    let dir = tempdir().unwrap();
    let pc = device(dir.path(), "desktop", port());
    let phone = device(dir.path(), "phone", port());
    let file = pc.platform.inbox.join("test.md");
    fs::write(&file, "source").unwrap();
    let bad = phone.platform.shared.join("collision");
    fs::create_dir_all(bad.join("test.md")).unwrap();
    let mut profile = Profile::new(&pc.platform);
    profile.root = file;
    let mut choice = Profile::new(&phone.platform);
    choice.root = bad.clone();
    scan_qr(
        &pc,
        pc.prepare(profile.clone(), Kind::File, true).unwrap(),
        &phone,
        Some(phone.prepare(choice.clone(), Kind::File, false).unwrap()),
    );
    wait("reject the directory before registration", || {
        matches!(phone.snapshot().1.pair, PairView::Failed(_)) && pc.inner().pair.is_none()
    });
    assert!(pc.settings().targets.is_empty() && phone.settings().targets.is_empty());
    scan_qr(
        &pc,
        pc.prepare(profile, Kind::File, true).unwrap(),
        &phone,
        None,
    );
    let old = registered(&phone, &pc);
    registered(&pc, &phone);
    assert!(phone.relocate(&old, choice).is_err());
    assert_eq!(phone.settings().targets, vec![old.clone()]);
    assert_eq!(
        fs::read(old.profile.root.join("test.md")).unwrap(),
        b"source"
    );
    assert!(bad.join("test.md").is_dir());
    stop(pc);
    stop(phone);
}

#[test]
fn receiving_the_same_phone_file_again_never_rebinds_a_different_folder() {
    let dir = tempdir().unwrap();
    let pc = device(dir.path(), "desktop", port());
    let phone = device(dir.path(), "phone", port());
    let file = phone.platform.inbox.join("one.md");
    let other = pc.platform.shared.join("other");
    fs::create_dir(&other).unwrap();
    fs::write(&file, "phone").unwrap();
    fs::write(phone.platform.inbox.join("private"), "keep").unwrap();
    let scan = |dest: &Path| {
        let mut reader = Profile::new(&pc.platform);
        reader.root = dest.into();
        let mut sender = Profile::new(&phone.platform);
        sender.root = file.clone();
        let pending = pc.prepare(reader, Kind::File, false).unwrap();
        let source = phone.prepare(sender, Kind::File, true).unwrap();
        scan_qr(&pc, pending, &phone, Some(source));
        wait("re-registration finished", || {
            pc.inner().pair.is_none() && phone.inner().pair.is_none()
        });
    };
    scan(&pc.platform.inbox);
    let first = registered(&pc, &phone);
    let original = registered(&phone, &pc);
    assert_eq!(first.profile.selected.as_deref(), Some("one.md"));
    assert!(!pc.platform.inbox.join("private").exists());
    scan(&other);
    assert!(matches!(pc.snapshot().1.pair, PairView::Failed(_)));
    assert_eq!(pc.settings().targets, vec![first.clone()]);
    assert_eq!(phone.settings().targets, vec![original.clone()]);
    assert!(!other.join("one.md").exists());
    scan(&pc.platform.inbox);
    let second = registered(&pc, &phone);
    assert_eq!(first.id, second.id);
    assert_ne!(first.devices[0].grant, second.devices[0].grant);
    assert_eq!(original.id, registered(&phone, &pc).id);
    assert!(!pc.platform.inbox.join("private").exists());
    stop(pc);
    stop(phone);
}

#[test]
fn migration_assigns_the_legacy_sender_or_listener_and_preserves_effective_exclusions_once() {
    let dir = tempdir().unwrap();
    let pc = device(dir.path(), "desktop", port());
    let phone = device(dir.path(), "phone", port());
    let file = pc.platform.inbox.join("one.md");
    fs::write(&file, "old").unwrap();
    let id = item(&pc, &file);
    let shared = qr(&pc, &id, &phone, None, Direction::Both);
    let mut old = serde_json::to_value(phone.settings()).unwrap();
    let platform = phone.platform.clone();
    stop(pc);
    stop(phone);
    let snapshot = platform.state.join("settings.json");
    let t = &mut old["targets"][0];
    let target = t.as_object_mut().unwrap();
    target.remove("exclude_git");
    target.remove("policy_version");
    let binding = target["devices"][0].as_object_mut().unwrap();
    binding.remove("source");
    binding.remove("prefer_source");
    binding.remove("via");
    binding.remove("peer_root");
    binding["remote_features"]
        .as_object_mut()
        .unwrap()
        .remove("policy");
    let grant = binding["grant"].clone();
    for host in [false, true] {
        for direction in [Direction::Both, Direction::Phone, Direction::Pc] {
            for (local, peer) in [(true, false), (false, true), (false, false)] {
                let target = &mut old["targets"][0];
                target["gitignore"] = local.into();
                let binding = &mut target["devices"][0];
                binding["host"] = host.into();
                binding["direction"] = serde_json::to_value(direction).unwrap();
                binding["remote_features"]["gitignore"] = peer.into();
                fs::write(&snapshot, serde_json::to_vec(&old).unwrap()).unwrap();
                let mut loaded = Settings::load(&platform).unwrap();
                let t = loaded.target_mut(&shared).unwrap();
                let b = &t.devices[0];
                assert_eq!(
                    b.source,
                    Some(if direction == Direction::Pc {
                        !host
                    } else {
                        host
                    })
                );
                assert!(b.prefer_source);
                assert_eq!(grant, b.grant);
                assert_eq!(t.profile.selected.as_deref(), Some("one.md"));
                assert_eq!(t.gitignore, local || peer);
                assert_eq!(t.exclude_git, local || peer);
                t.gitignore = true;
                t.exclude_git = false;
                loaded.save(&platform.state).unwrap();
                assert_eq!(Settings::load(&platform).unwrap(), loaded);
            }
        }
    }
}

#[test]
fn existing_default_folder_waits_for_the_exact_active_choice_or_cancellation() {
    for choice in [None, Some(false), Some(true)] {
        let dir = tempdir().unwrap();
        let pc = device(dir.path(), "desktop", port());
        let phone = device(dir.path(), "phone", port());
        let name = "資料.v1";
        let existing = phone.platform.inbox.join(name);
        let numbered = phone.platform.inbox.join("資料.v1 (2)");
        let original = pc.platform.shared.join(name);
        fs::create_dir(&existing).unwrap();
        fs::create_dir(&original).unwrap();
        fs::write(existing.join("private"), "pre-existing").unwrap();
        fs::write(original.join("from-pc"), "incoming").unwrap();
        let mut profile = Profile::new(&pc.platform);
        profile.root = original.clone();
        let sender = pc.prepare(profile, Kind::Folder, true).unwrap();
        scan_qr(&pc, sender, &phone, None);
        wait("prompt for existing folder", || {
            matches!(phone.snapshot().1.pair, PairView::ExistingFolder { .. })
        });
        let PairView::ExistingFolder {
            name: label,
            peer,
            expires,
        } = phone.snapshot().1.pair
        else {
            unreachable!()
        };
        assert_eq!(label, name);
        assert_eq!(peer, "desktop");
        phone.choose_existing(expires + Duration::from_secs(1), true);
        assert!(matches!(
            phone.snapshot().1.pair,
            PairView::ExistingFolder { .. }
        ));
        assert!(!numbered.exists() && !existing.join("from-pc").exists());
        assert!(phone.settings().targets.is_empty() && pc.settings().targets.is_empty());
        if let Some(reuse) = choice {
            phone.choose_existing(expires, reuse);
            let target = registered(&phone, &pc);
            registered(&pc, &phone);
            assert_eq!(
                &target.profile.root,
                if reuse { &existing } else { &numbered }
            );
            assert_eq!(
                fs::read(target.profile.root.join("from-pc")).unwrap(),
                b"incoming"
            );
            assert_eq!(original.join("private").exists(), reuse);
            assert_eq!(existing.join("from-pc").exists(), reuse);
        } else {
            phone.cancel_pair();
            phone.choose_existing(expires, true);
            wait("pending connection closed", || pc.inner().pair.is_none());
            assert!(phone.settings().targets.is_empty() && pc.settings().targets.is_empty());
            assert!(!existing.join("from-pc").exists() && !numbered.exists());
            assert!(!original.join("private").exists());
        }
        assert_eq!(fs::read(existing.join("private")).unwrap(), b"pre-existing");
        stop(pc);
        stop(phone);
    }
}

#[test]
fn selecting_two_sources_or_two_destinations_never_registers_or_transfers() {
    for source in [true, false] {
        let dir = tempdir().unwrap();
        let pc = device(dir.path(), "desktop", port());
        let phone = device(dir.path(), "phone", port());
        fs::write(pc.platform.inbox.join("private"), "do not share").unwrap();
        scan_qr(
            &pc,
            folder(&pc, source),
            &phone,
            Some(folder(&phone, source)),
        );
        wait("invalid roles rejected", || {
            matches!(phone.snapshot().1.pair, PairView::Failed(_)) && pc.inner().pair.is_none()
        });
        assert!(phone.settings().targets.is_empty() && pc.settings().targets.is_empty());
        assert!(!phone.platform.inbox.join("private").exists());
        stop(pc);
        stop(phone);
    }
}
