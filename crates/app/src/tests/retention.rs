use super::*;
use crate::data::SendRules;
use std::time::SystemTime;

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
    for d in [host, guest] {
        if let Some(err) = &d.settings().history[0].error {
            bail!("{err}");
        }
    }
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
    let grant = pc.settings().target(&h)?.devices[0].grant.clone();
    let mut rules = SendRules {
        days: Some(2),
        max_bytes: None,
        mirror_deletes: false,
    };
    pc.set_send_rules(&h, &phone.id, &grant, rules, false)?;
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
    phone.set_send_rules(&g, &pc.id, &grant, rules, true)?;
    rules.max_bytes = Some(1);
    pc.set_send_rules(&h, &phone.id, &grant, rules, false)?;
    manual(&pc, &h, &phone, &g)?;
    assert!(to.join("untouched").exists() && to.join("deleted").exists());
    rules.mirror_deletes = true;
    pc.set_send_rules(&h, &phone.id, &grant, rules, false)?;
    manual(&pc, &h, &phone, &g)?;
    assert!(!to.join("deleted").exists());
    assert!(to.join("untouched").exists());
    phone.set_send_rules(&g, &pc.id, &grant, rules, false)?;
    manual(&pc, &h, &phone, &g)?;
    assert!(!to.join("untouched").exists());
    assert_eq!(fs::read(to.join("local"))?, b"local");
    assert_eq!(fs::read(to.join("edited"))?, b"my edits");
    pc.set_send_rules(&h, &phone.id, &grant, SendRules::default(), false)?;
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
    let grant = pc.settings().target(&h)?.devices[0].grant.clone();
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
    pc.set_send_rules(&h, &phone.id, &grant, rules, false)?;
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
    let grant = a.settings().target(&head)?.devices[0].grant.clone();
    a.set_send_rules(
        &head,
        &phone.id,
        &grant,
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
    let grant = phone.settings().target(&g)?.devices[0].grant.clone();
    let rules = SendRules {
        days: Some(7),
        max_bytes: Some(6),
        mirror_deletes: false,
    };
    phone.set_send_rules(&g, &pc.id, &grant, rules, false)?;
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
    let grant = pc.settings().target(&h)?.devices[0].grant.clone();
    let rules = SendRules {
        max_bytes: Some(8),
        mirror_deletes: true,
        ..Default::default()
    };
    pc.set_send_rules(&h, &phone.id, &grant, rules, false)?;
    manual(&pc, &h, &phone, &g)?;
    phone.set_send_rules(&g, &pc.id, &grant, rules, true)?;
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
