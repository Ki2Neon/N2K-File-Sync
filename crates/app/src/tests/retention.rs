use super::*;
use crate::data::SendRules;
use std::time::SystemTime;

fn set_range(engine: &Engine, id: &str, rules: SendRules, keep: bool) -> Result<()> {
    let prefs = engine.settings();
    let bindings = &prefs.target(id)?.devices;
    assert_eq!(bindings.len(), 1);
    engine.save_sync_range(id, &bindings[0], rules, keep)
}

fn manual(host: &Engine, h: &str, guest: &Engine, g: &str) -> Result<()> {
    let before = guest.settings().history.len();
    host.request(h)?;
    guest.request(g)?;
    wait("both transfers completed", || {
        guest.settings().history.len() > before
            && [host, guest]
                .iter()
                .all(|d| d.inner().task.is_none() && d.snapshot().1.manual.is_empty())
    });
    let failures: Vec<_> = [host, guest]
        .into_iter()
        .filter_map(|d| {
            d.settings().history[0]
                .error
                .as_ref()
                .map(|err| format!("{} {err}", d.platform.device))
        })
        .collect();
    ensure!(failures.is_empty(), "{}", failures.join(" / "));
    Ok(())
}

#[test]
fn one_way_changes_are_independent_and_only_owned_files_can_be_removed() -> Result<()> {
    let root = tempdir()?;
    let pc = device(root.path(), "pc", port());
    let phone = device(root.path(), "phone", port());
    let h = add(&pc);
    let g = add(&phone);
    for d in [&pc, &phone] {
        d.edit(|prefs| {
            prefs.resident = false;
            Ok(())
        })?;
    }
    let from = &pc.platform.inbox;
    let to = &phone.platform.inbox;
    for file in ["before", "edited", "older", "deleted", "untouched"] {
        fs::write(from.join(file), b"original")?;
    }
    fs::write(to.join("before"), b"original")?;
    fs::write(to.join("local"), b"local")?;
    qr(&pc, &h, &phone, Some(&g), Direction::Phone);
    let mut rules = SendRules {
        days: Some(2),
        max_bytes: None,
        mirror_deletes: false,
    };
    set_range(&pc, &h, rules, false)?;
    manual(&pc, &h, &phone, &g)?;
    assert_eq!(phone.settings().target(&g)?.devices[0].rules, rules);
    fs::write(to.join("edited"), b"my edits")?;
    for file in ["before", "edited", "older"] {
        fs::File::options()
            .write(true)
            .open(from.join(file))?
            .set_modified(SystemTime::now() - Duration::from_secs(3 * 86400))?;
    }
    fs::remove_file(from.join("deleted"))?;
    manual(&pc, &h, &phone, &g)?;
    assert!(to.join("before").exists());
    assert_eq!(fs::read(to.join("edited"))?, b"my edits");
    assert!(!to.join("older").exists());
    assert!(to.join("deleted").exists());
    assert!(from.join("older").exists());
    assert_eq!(phone.settings().history[0].totals.deleted, 1);
    assert_eq!(phone.settings().history[0].totals.protected, 1);
    set_range(&phone, &g, rules, true)?;
    rules.max_bytes = Some(1);
    set_range(&pc, &h, rules, false)?;
    manual(&pc, &h, &phone, &g)?;
    assert!(to.join("untouched").exists() && to.join("deleted").exists());
    assert!(pc.settings().target(&h)?.devices[0].keep_expired);
    assert_eq!(phone.settings().target(&g)?.devices[0].rules, rules);
    rules.mirror_deletes = true;
    set_range(&pc, &h, rules, true)?;
    manual(&pc, &h, &phone, &g)?;
    assert!(!to.join("deleted").exists());
    assert!(to.join("untouched").exists());
    set_range(&phone, &g, rules, false)?;
    manual(&pc, &h, &phone, &g)?;
    assert!(!to.join("untouched").exists());
    assert_eq!(fs::read(to.join("local"))?, b"local");
    assert_eq!(fs::read(to.join("edited"))?, b"my edits");
    set_range(&pc, &h, SendRules::default(), false)?;
    manual(&pc, &h, &phone, &g)?;
    assert!(to.join("untouched").exists() && to.join("older").exists());
    stop(pc);
    stop(phone);
    Ok(())
}

#[test]
fn missing_source_still_expires_using_its_original_timestamp() -> Result<()> {
    let dir = tempdir()?;
    let pc = device(dir.path(), "pc", port());
    let phone = device(dir.path(), "phone", port());
    let h = add(&pc);
    let g = add(&phone);
    for d in [&pc, &phone] {
        d.edit(|prefs| {
            prefs.resident = false;
            Ok(())
        })?;
    }
    let old = pc.platform.inbox.join("old");
    let recent = pc.platform.inbox.join("recent");
    let backdated = pc.platform.inbox.join("backdated");
    fs::write(&old, b"old")?;
    fs::write(&recent, b"recent")?;
    fs::write(&backdated, b"same contents")?;
    fs::File::options()
        .write(true)
        .open(&old)?
        .set_modified(SystemTime::now() - Duration::from_secs(10 * 86400))?;
    qr(&pc, &h, &phone, Some(&g), Direction::Phone);
    // No body is transferred for a timestamp-only change. The last
    // synchronized sender time still governs the copy if its source vanishes.
    fs::File::options()
        .write(true)
        .open(&backdated)?
        .set_modified(SystemTime::now() - Duration::from_secs(10 * 86400))?;
    manual(&pc, &h, &phone, &g)?;
    fs::remove_file(backdated)?;
    fs::remove_file(old)?;
    fs::remove_file(recent)?;
    let rules = SendRules {
        days: Some(7),
        ..Default::default()
    };
    set_range(&pc, &h, rules, false)?;
    manual(&pc, &h, &phone, &g)?;
    assert!(!phone.platform.inbox.join("old").exists());
    assert!(!phone.platform.inbox.join("backdated").exists());
    assert_eq!(fs::read(phone.platform.inbox.join("recent"))?, b"recent");
    stop(pc);
    stop(phone);
    Ok(())
}

#[test]
fn a_copy_used_by_another_grant_stays_protected_after_unpairing() -> Result<()> {
    let dir = tempdir()?;
    let a = device(dir.path(), "a", port());
    let b = device(dir.path(), "b", port());
    let phone = device(dir.path(), "phone", port());
    let head = add(&a);
    let other = add(&b);
    let dest = add(&phone);
    for d in [&a, &b, &phone] {
        d.edit(|prefs| {
            prefs.resident = false;
            Ok(())
        })?;
    }
    fs::write(a.platform.inbox.join("shared"), b"shared")?;
    fs::write(b.platform.inbox.join("shared"), b"shared")?;
    qr(&a, &head, &phone, Some(&dest), Direction::Phone);
    // The phone uses its incoming folder as the source of the second link.
    qr(&b, &other, &phone, Some(&dest), Direction::Pc);
    phone.remove(&dest, Some(&b.id))?;
    fs::remove_file(a.platform.inbox.join("shared"))?;
    set_range(
        &a,
        &head,
        SendRules {
            mirror_deletes: true,
            ..Default::default()
        },
        false,
    )?;
    manual(&a, &head, &phone, &dest)?;
    assert_eq!(fs::read(phone.platform.inbox.join("shared"))?, b"shared");
    stop(a);
    stop(b);
    stop(phone);
    Ok(())
}

#[test]
fn reverse_capacity_and_deletions_survive_restart_without_affecting_the_sender() -> Result<()> {
    let root = tempdir()?;
    let hp = port();
    let gp = port();
    let pc = device(root.path(), "pc", hp);
    let phone = device(root.path(), "phone", gp);
    let h = add(&pc);
    let g = add(&phone);
    for d in [&pc, &phone] {
        d.edit(|prefs| {
            prefs.resident = false;
            Ok(())
        })?;
    }
    let to = pc.platform.inbox.clone();
    let from = phone.platform.inbox.clone();
    fs::write(from.join("photo"), b"1234")?;
    qr(&pc, &h, &phone, Some(&g), Direction::Pc);
    let rules = SendRules {
        days: Some(7),
        max_bytes: Some(6),
        mirror_deletes: false,
    };
    set_range(&phone, &g, rules, false)?;
    manual(&pc, &h, &phone, &g)?;
    stop(pc);
    stop(phone);
    let pc = device(root.path(), "pc", hp);
    let phone = device(root.path(), "phone", gp);
    fs::remove_file(from.join("photo"))?;
    manual(&pc, &h, &phone, &g)?;
    assert!(to.join("photo").exists());
    fs::write(from.join("new"), b"5678")?;
    manual(&pc, &h, &phone, &g)?;
    assert!(!to.join("photo").exists());
    assert_eq!(fs::read(to.join("new"))?, b"5678");
    assert_eq!(fs::read(from.join("new"))?, b"5678");
    stop(pc);
    stop(phone);
    Ok(())
}

#[test]
fn reselecting_a_retained_file_reads_it_even_when_its_attributes_match() -> Result<()> {
    let root = tempdir()?;
    let pc = device(root.path(), "pc", port());
    let phone = device(root.path(), "phone", port());
    let h = add(&pc);
    let g = add(&phone);
    for d in [&pc, &phone] {
        d.edit(|prefs| {
            prefs.resident = false;
            Ok(())
        })?;
    }
    let from = &pc.platform.inbox;
    let to = &phone.platform.inbox;
    let stamp = SystemTime::now() - Duration::from_secs(120);
    let write = |name: &str, bytes: &[u8], offset: u64| -> Result<()> {
        let mut f = fs::File::create(from.join(name))?;
        f.write_all(bytes)?;
        f.set_modified(stamp + Duration::from_secs(offset))?;
        Ok(())
    };
    write("anchor", b"keep", 60)?;
    write("older", b"v001", 0)?;
    qr(&pc, &h, &phone, Some(&g), Direction::Phone);
    let rules = SendRules {
        max_bytes: Some(8),
        mirror_deletes: true,
        ..Default::default()
    };
    set_range(&pc, &h, rules, false)?;
    manual(&pc, &h, &phone, &g)?;
    set_range(&phone, &g, rules, true)?;
    manual(&pc, &h, &phone, &g)?;
    write("new", b"more", 30)?;
    manual(&pc, &h, &phone, &g)?;
    assert_eq!(fs::read(to.join("older"))?, b"v001");
    assert!(to.join("new").exists());
    // Same timestamp and length, with notifications disabled. The old shared
    // digest still exists, but "older" was outside the last selected window.
    write("older", b"v002", 0)?;
    fs::remove_file(from.join("new"))?;
    manual(&pc, &h, &phone, &g)?;
    assert_eq!(fs::read(to.join("older"))?, b"v002");
    assert!(!to.join("new").exists());
    let totals = phone.settings().history[0].totals.clone();
    assert_eq!((totals.received, totals.deleted, totals.skipped), (1, 1, 0));
    stop(pc);
    stop(phone);
    Ok(())
}

fn manual_device(root: &Path, name: &str, port: u16) -> Result<Arc<Engine>> {
    let engine = device(root, name, port);
    engine.edit(|prefs| {
        prefs.resident = false;
        Ok(())
    })?;
    Ok(engine)
}

#[test]
fn either_end_can_change_all_four_settings_for_its_grant() -> Result<()> {
    for direction in [Direction::Phone, Direction::Pc] {
        let root = tempdir()?;
        let host = manual_device(root.path(), "host", port())?;
        let guest = manual_device(root.path(), "guest", port())?;
        let h = add(&host);
        let g = add(&guest);
        let (sender, s, receiver, r) = if direction == Direction::Phone {
            (&host, &h, &guest, &g)
        } else {
            (&guest, &g, &host, &h)
        };
        let from = &sender.platform.inbox;
        let to = &receiver.platform.inbox;
        fs::create_dir(from.join("album"))?;
        fs::write(from.join("album/over"), b"large")?;
        fs::write(from.join("gone"), b"a")?;
        qr(&host, &h, &guest, Some(&g), direction);
        let before = sender.settings().target(s)?.devices[0].clone();
        fs::remove_file(from.join("gone"))?;
        let limited = SendRules {
            days: Some(7),
            max_bytes: Some(2),
            mirror_deletes: true,
        };
        set_range(receiver, r, limited, true)?;
        manual(&host, &h, &guest, &g)?;
        for (engine, id) in [(sender, s), (receiver, r)] {
            let settings = Settings::load(&engine.platform)?;
            let b = &settings.target(id)?.devices[0];
            assert_eq!(b.rules, limited);
            assert!(b.keep_expired);
        }
        assert!(!to.join("gone").exists());
        assert_eq!(fs::read(to.join("album/over"))?, b"large");
        // An editor that was opened before the last transfer cannot undo it.
        assert!(
            sender
                .save_sync_range(s, &before, SendRules::default(), false)
                .is_err()
        );
        let next = SendRules {
            days: Some(1),
            max_bytes: Some(3),
            mirror_deletes: false,
        };
        set_range(sender, s, next, false)?;
        manual(&host, &h, &guest, &g)?;
        let destination = receiver.settings().target(r)?.devices[0].clone();
        assert_eq!(destination.rules, next);
        assert!(!destination.keep_expired);
        assert!(!to.join("album").exists());
        assert_eq!(fs::read(from.join("album/over"))?, b"large");
        set_range(receiver, r, SendRules::default(), false)?;
        manual(&host, &h, &guest, &g)?;
        assert_eq!(
            sender.settings().target(s)?.devices[0].rules,
            SendRules::default()
        );
        assert_eq!(fs::read(to.join("album/over"))?, b"large");
        stop(host);
        stop(guest);
    }
    Ok(())
}

#[test]
fn concurrent_range_edits_resolve_per_setting_and_old_peers_fail_closed() -> Result<()> {
    let dir = tempdir()?;
    let pc = manual_device(dir.path(), "pc", port())?;
    let phone = manual_device(dir.path(), "phone", port())?;
    let h = add(&pc);
    let g = add(&phone);
    qr(&pc, &h, &phone, Some(&g), Direction::Phone);
    let from = SendRules {
        days: Some(7),
        mirror_deletes: true,
        ..Default::default()
    };
    let to = SendRules {
        days: Some(14),
        max_bytes: Some(500_000_000),
        ..Default::default()
    };
    // A pre-upgrade registration keeps the original editing roles until
    // the first authenticated exchange advertises shared range support.
    phone.edit(|prefs| {
        let peer = &mut prefs.target_mut(&g)?.devices[0];
        peer.remote_features.as_mut().unwrap().shared_range = None;
        Ok(())
    })?;
    assert!(set_range(&phone, &g, to, true).is_err());
    assert_eq!(
        phone.settings().target(&g)?.devices[0].rules,
        SendRules::default()
    );
    manual(&pc, &h, &phone, &g)?;
    set_range(&pc, &h, from, false)?;
    set_range(&phone, &g, to, true)?;
    let mut pending = phone.settings().target(&g)?.devices[0].clone();
    let old = pc.settings().target(&h)?.features(true).with_rules(from);
    assert!(pending.reconcile_range(Some(old)).is_err());
    assert_eq!(pending.rules, to);
    manual(&pc, &h, &phone, &g)?;
    let expected = SendRules {
        max_bytes: to.max_bytes,
        ..from
    };
    for (engine, id) in [(&pc, &h), (&phone, &g)] {
        let b = engine.settings().target(id)?.devices[0].clone();
        assert_eq!(b.rules, expected);
        assert!(b.keep_expired);
    }
    set_range(
        &phone,
        &g,
        SendRules {
            days: None,
            ..expected
        },
        true,
    )?;
    manual(&pc, &h, &phone, &g)?;
    assert_eq!(pc.settings().target(&h)?.devices[0].rules.days, None);
    stop(pc);
    stop(phone);
    Ok(())
}

#[test]
fn age_limit_prunes_owned_directories_bottom_up_and_retries_nonempty_ones() -> Result<()> {
    let root = tempdir()?;
    let pc = manual_device(root.path(), "pc", port())?;
    let phone = manual_device(root.path(), "phone", port())?;
    let h = add(&pc);
    let g = add(&phone);
    pc.set_gitignore(&h, true)?;
    let from = &pc.platform.inbox;
    let to = &phone.platform.inbox;
    fs::create_dir(to.join("existing"))?;
    for name in [
        "album/deep",
        "existing/deep",
        "local",
        "edited",
        "mixed/old",
    ] {
        let dir = from.join(name);
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("photo"), "old")?;
        fs::File::options()
            .write(true)
            .open(dir.join("photo"))?
            .set_modified(SystemTime::now() - Duration::from_secs(3 * 86400))?;
    }
    fs::write(from.join("mixed/recent"), "new")?;
    fs::create_dir(from.join("empty"))?;
    fs::create_dir(from.join("ignored"))?;
    qr(&pc, &h, &phone, Some(&g), Direction::Phone);
    assert!(to.join("album/deep/photo").is_file());
    assert!(to.join("empty").is_dir() && to.join("ignored").is_dir());
    // The ignored directory is empty. The ignored file is invisible to the
    // transfer plan, but must prevent removal of its parent on disk.
    fs::write(from.join(".gitignore"), ".gitignore\nignored/\n*.local\n")?;
    fs::write(to.join("local/mine.local"), "mine")?;
    fs::write(to.join("edited/photo"), "my edit")?;
    let rules = SendRules {
        days: Some(2),
        ..Default::default()
    };
    set_range(&pc, &h, rules, false)?;
    manual(&pc, &h, &phone, &g)?;
    for name in [
        "album",
        "existing/deep",
        "empty",
        "local/photo",
        "mixed/old",
    ] {
        assert!(!to.join(name).exists(), "{name}");
        assert!(from.join(name).exists(), "{name}");
    }
    assert!(to.join("existing").is_dir() && to.join("ignored").is_dir());
    assert_eq!(fs::read(to.join("local/mine.local"))?, b"mine");
    assert_eq!(fs::read(to.join("edited/photo"))?, b"my edit");
    assert_eq!(fs::read(to.join("mixed/recent"))?, b"new");
    // Four files and five directories. An unrelated empty parent survives.
    assert_eq!(phone.settings().history[0].totals.deleted, 9);
    fs::remove_file(to.join("local/mine.local"))?;
    manual(&pc, &h, &phone, &g)?;
    assert!(!to.join("local").exists());
    assert_eq!(phone.settings().history[0].totals.deleted, 1);
    stop(pc);
    stop(phone);
    Ok(())
}

#[test]
fn retained_directories_survive_restart_until_capacity_cleanup_is_enabled() -> Result<()> {
    let root = tempdir()?;
    let hp = port();
    let gp = port();
    let pc = manual_device(root.path(), "pc", hp)?;
    let phone = manual_device(root.path(), "phone", gp)?;
    let h = add(&pc);
    let g = add(&phone);
    let from = phone.platform.inbox.clone();
    let to = pc.platform.inbox.clone();
    fs::create_dir(from.join("archive"))?;
    fs::write(from.join("archive/photo"), b"1234")?;
    fs::File::options()
        .write(true)
        .open(from.join("archive/photo"))?
        .set_modified(SystemTime::now() - Duration::from_secs(3600))?;
    qr(&pc, &h, &phone, Some(&g), Direction::Pc);
    let rules = SendRules {
        max_bytes: Some(6),
        ..Default::default()
    };
    set_range(&phone, &g, rules, false)?;
    manual(&pc, &h, &phone, &g)?;
    set_range(&pc, &h, rules, true)?;
    fs::write(from.join("recent"), b"5678")?;
    manual(&pc, &h, &phone, &g)?;
    assert_eq!(fs::read(to.join("archive/photo"))?, b"1234");
    assert_eq!(fs::read(to.join("recent"))?, b"5678");
    stop(pc);
    stop(phone);
    let pc = device(root.path(), "pc", hp);
    let phone = device(root.path(), "phone", gp);
    set_range(&pc, &h, rules, false)?;
    manual(&pc, &h, &phone, &g)?;
    assert!(!to.join("archive").exists());
    assert_eq!(pc.settings().history[0].totals.deleted, 2);
    assert_eq!(fs::read(from.join("archive/photo"))?, b"1234");
    assert_eq!(fs::read(to.join("recent"))?, b"5678");
    stop(pc);
    stop(phone);
    Ok(())
}

#[test]
fn another_grant_permanently_protects_a_reused_empty_directory() -> Result<()> {
    let root = tempdir()?;
    let a = manual_device(root.path(), "a", port())?;
    let b = manual_device(root.path(), "b", port())?;
    let phone = manual_device(root.path(), "phone", port())?;
    let h = add(&a);
    let other = add(&b);
    let g = add(&phone);
    fs::create_dir(a.platform.inbox.join("shared"))?;
    fs::create_dir(b.platform.inbox.join("shared"))?;
    qr(&a, &h, &phone, Some(&g), Direction::Phone);
    assert!(phone.platform.inbox.join("shared").is_dir());
    // The second grant compares this directory without transferring bytes.
    qr(&b, &other, &phone, Some(&g), Direction::Pc);
    phone.remove(&g, Some(&b.id))?;
    fs::create_dir(a.platform.inbox.join("exclusive"))?;
    manual(&a, &h, &phone, &g)?;
    assert!(phone.platform.inbox.join("exclusive").is_dir());
    let rules = SendRules {
        days: Some(1),
        ..Default::default()
    };
    set_range(&a, &h, rules, false)?;
    manual(&a, &h, &phone, &g)?;
    assert!(phone.platform.inbox.join("shared").is_dir());
    assert!(!phone.platform.inbox.join("exclusive").exists());
    stop(a);
    stop(b);
    stop(phone);
    Ok(())
}
