use std::{fs, sync::atomic::AtomicBool, thread};

use anyhow::Result;
use n2k_sync::{Mode, Policy, Relay, sync};

use super::{Fault, HalfDuplex, Link, Pair, expect_clean, expect_excluded, plain, selected};

const DEFAULT: Policy = Policy {
    source_is_host: true,
    exclude_git: false,
    prefer_source: true,
};

impl Pair {
    pub(super) fn policy(&mut self, policy: Policy, gitignore: bool) {
        for endpoint in [&mut self.host, &mut self.guest] {
            endpoint.policy = Some(policy);
            endpoint.gitignore = gitignore;
        }
    }
}

#[test]
fn initial_priority_is_relative_to_source_then_normal_history_takes_over() -> Result<()> {
    for source_is_host in [false, true] {
        for prefer_source in [false, true] {
            let mut pair = Pair::new()?;
            pair.policy(
                Policy {
                    source_is_host,
                    prefer_source,
                    ..DEFAULT
                },
                false,
            );
            let a = pair.host.root.join("memo.txt");
            let b = pair.guest.root.join("memo.txt");
            fs::write(&a, "host")?;
            fs::write(&b, "guest")?;
            fs::write(pair.host.root.join("only-a"), "on A")?;
            fs::write(pair.guest.root.join("only-b"), "on B")?;
            let (first, _) = pair.good()?;
            assert_eq!(first.conflicts, 1);
            let (winner, backup) = if source_is_host == prefer_source {
                ("host", "guest")
            } else {
                ("guest", "host")
            };
            for root in [&pair.host.root, &pair.guest.root] {
                assert_eq!(fs::read_to_string(root.join("memo.txt"))?, winner);
                assert_eq!(
                    fs::read_to_string(root.join(&first.conflict_paths[0]))?,
                    backup
                );
                assert_eq!(fs::read(root.join("only-a"))?, b"on A");
                assert_eq!(fs::read(root.join("only-b"))?, b"on B");
            }
            fs::write(&a, "host changed")?;
            assert_eq!(pair.good()?.0.conflicts, 0);
            assert_eq!(fs::read(&b)?, b"host changed");
            fs::write(&b, "guest changed")?;
            assert_eq!(pair.good()?.0.conflicts, 0);
            assert_eq!(fs::read(&a)?, b"guest changed");
            fs::write(&a, "host again")?;
            fs::write(&b, "guest again")?;
            let conflict = pair.good()?.0;
            assert_eq!(conflict.conflicts, 1);
            for root in [&pair.host.root, &pair.guest.root] {
                assert_eq!(fs::read(root.join("memo.txt"))?, b"host again");
                assert_eq!(
                    fs::read(root.join(&conflict.conflict_paths[0]))?,
                    b"guest again"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn empty_or_one_sided_prior_history_does_not_reapply_initial_priority() -> Result<()> {
    for lost_history in [true, false] {
        let mut pair = Pair::new()?;
        pair.policy(
            Policy {
                prefer_source: false,
                ..DEFAULT
            },
            false,
        );
        pair.good()?;
        if lost_history {
            pair.host.state_dir.push("new");
        }
        fs::write(pair.host.root.join("new"), "host")?;
        fs::write(pair.guest.root.join("new"), "guest")?;
        assert_eq!(pair.good()?.0.conflicts, 1);
        assert_eq!(fs::read(pair.guest.root.join("new"))?, b"host");
    }
    Ok(())
}

#[test]
fn pinned_first_conflict_preserves_host_prior_to_replacement() -> Result<()> {
    let mut pair = Pair::new()?;
    pair.policy(
        Policy {
            prefer_source: false,
            ..DEFAULT
        },
        false,
    );
    let pinned = |s, o: &n2k_sync::Options| selected(s, o, "memo.txt");
    fs::write(pair.host.root.join("memo.txt"), "host")?;
    fs::write(pair.guest.root.join("memo.txt"), "guest")?;
    fs::write(pair.host.root.join("sibling"), "private")?;
    let (host, guest) = pair.run(pinned, pinned);
    let host = host?;
    assert_eq!(host.conflict_paths, guest?.conflict_paths);
    assert_eq!(host.conflicts, 1);
    for root in [&pair.host.root, &pair.guest.root] {
        assert_eq!(fs::read(root.join("memo.txt"))?, b"guest");
        assert_eq!(fs::read(root.join(&host.conflict_paths[0]))?, b"host");
    }
    assert!(!pair.guest.root.join("sibling").exists());
    Ok(())
}

#[test]
fn policy_disagreements_abort_before_transfer() -> Result<()> {
    for mismatch in 0..5 {
        let mut pair = Pair::new()?;
        pair.policy(DEFAULT, false);
        let policy = pair.guest.policy.as_mut().unwrap();
        match mismatch {
            0 => pair.guest.policy = None,
            1 => policy.source_is_host = false,
            2 => policy.prefer_source = false,
            3 => policy.exclude_git = true,
            _ => pair.guest.gitignore = true,
        }
        fs::write(pair.host.root.join("note"), "private")?;
        let (host, guest) = pair.run(plain, plain);
        for result in [host, guest] {
            assert!(result.unwrap_err().to_string().contains("同期設定"));
        }
        assert!(!pair.guest.root.join("note").exists());
    }
    let mut pair = Pair::new()?;
    pair.policy(DEFAULT, true);
    pair.mode(Mode::GuestToHost);
    let (host, guest) = pair.run(plain, plain);
    for result in [host, guest] {
        assert!(result.unwrap_err().to_string().contains("送信側"));
    }
    Ok(())
}

#[test]
fn reverse_priority_survives_a_broken_first_batch_and_retries_over_half_duplex() -> Result<()> {
    let mut pair = Pair::new()?;
    pair.policy(
        Policy {
            prefer_source: false,
            ..DEFAULT
        },
        true,
    );
    let a = &pair.host.root;
    let b = &pair.guest.root;
    let payload = vec![31; 512 * 1024];
    fs::write(a.join("note"), &payload)?;
    fs::write(b.join("note"), "winner")?;
    fs::write(a.join(".gitignore"), "note.invalid\n")?;
    fs::write(b.join(".gitignore"), "private\n")?;
    fs::write(a.join("private"), "local")?;
    let cancel = AtomicBool::new(false);
    let (host, guest) = pair.run(
        |s, opts| {
            let mut link = Link::new(s, Fault::Disconnect);
            let result = sync(&mut link, opts, |_| {}, &cancel);
            assert!(link.failed);
            result
        },
        plain,
    );
    assert!(host.is_err() && guest.is_err());
    assert_eq!(fs::read(a.join("note"))?, payload);
    assert_eq!(fs::read(b.join("note"))?, b"winner");
    expect_clean(a)?;
    expect_clean(b)?;
    let (mut sender, mut receiver) = HalfDuplex::pair();
    let (host, guest) = thread::scope(|scope| {
        let worker = scope.spawn(|| sync(&mut sender, &pair.host, |_| {}, &cancel));
        let guest = sync(&mut receiver, &pair.guest, |_| {}, &cancel);
        (worker.join().unwrap(), guest)
    });
    let host = host?;
    assert_eq!(host.conflict_paths, guest?.conflict_paths);
    assert_eq!(host.conflicts, 2);
    for root in [a, b] {
        assert_eq!(fs::read(root.join("note"))?, b"winner");
        assert_eq!(fs::read(root.join(&host.conflict_paths[1]))?, payload);
        assert_eq!(fs::read(root.join(".gitignore"))?, b"private\n");
    }
    assert!(!b.join("private").exists());
    Ok(())
}

#[test]
fn git_markers_and_ignore_patterns_are_independent() -> Result<()> {
    for exclude_git in [false, true] {
        for gitignore in [false, true] {
            let mut pair = Pair::new()?;
            pair.policy(
                Policy {
                    exclude_git,
                    ..DEFAULT
                },
                gitignore,
            );
            let a = &pair.host.root;
            let b = &pair.guest.root;
            fs::create_dir_all(a.join(".git/objects"))?;
            fs::write(a.join(".git/objects/file"), "index")?;
            fs::create_dir(a.join("nested"))?;
            fs::write(a.join("nested/.git"), "gitdir: ../elsewhere")?;
            fs::write(a.join("test.tmp"), "scratch")?;
            fs::write(
                a.join(".gitignore"),
                if gitignore {
                    b"*.tmp\n".as_slice()
                } else {
                    &[0xff]
                },
            )?;
            fs::write(a.join("kept"), "ok")?;
            fs::create_dir(b.join("relay"))?;
            fs::write(b.join("relay/.git"), "gitdir: ../../private")?;
            pair.good()?;
            assert_eq!(b.join(".git/objects/file").exists(), !exclude_git);
            assert_eq!(b.join("nested/.git").exists(), !exclude_git);
            assert_eq!(a.join("relay/.git").exists(), !exclude_git);
            assert_eq!(b.join("test.tmp").exists(), !gitignore);
            assert_eq!(fs::read(b.join("kept"))?, b"ok");
        }
    }
    Ok(())
}

#[test]
fn winning_rules_apply_to_both_trees_before_the_first_transfer_and_after_edits() -> Result<()> {
    for source_is_host in [true, false] {
        for prefer_source in [true, false] {
            let mut pair = Pair::new()?;
            pair.policy(
                Policy {
                    source_is_host,
                    prefer_source,
                    ..DEFAULT
                },
                true,
            );
            let a = &pair.host.root;
            let b = &pair.guest.root;
            fs::write(a.join(".gitignore"), "*.host\n")?;
            fs::write(b.join(".gitignore"), "*.guest\n")?;
            for (root, side) in [(a, "a"), (b, "b")] {
                for ext in ["host", "guest"] {
                    let name = format!("{side}.{ext}");
                    fs::write(root.join(&name), &name)?;
                }
            }
            let first = pair.good()?.0;
            assert_eq!(first.conflicts, 1);
            let (ignored, allowed) = if source_is_host == prefer_source {
                ("host", "guest")
            } else {
                ("guest", "host")
            };
            for (root, other) in [(a, "b"), (b, "a")] {
                assert_eq!(
                    fs::read_to_string(root.join(".gitignore"))?,
                    format!("*.{ignored}\n")
                );
                assert_eq!(
                    fs::read_to_string(root.join(&first.conflict_paths[0]))?,
                    format!("*.{allowed}\n")
                );
                assert!(!root.join(format!("{other}.{ignored}")).exists());
                assert!(root.join(format!("{other}.{allowed}")).is_file());
            }
            // The changed side wins immediately, even if the local old rule
            // would have blocked the same files in the first exchange.
            fs::write(b.join(".gitignore"), "now-private\n")?;
            fs::write(a.join("now-private"), "keep local")?;
            assert_eq!(pair.good()?.0.conflicts, 0);
            assert!(a.join(format!("b.{ignored}")).is_file());
            assert!(b.join(format!("a.{ignored}")).is_file());
            assert!(!b.join("now-private").exists());
            fs::write(a.join(".gitignore"), "draft-a\n")?;
            fs::write(b.join(".gitignore"), "draft-b\n")?;
            fs::write(a.join("draft-b"), "allowed")?;
            fs::write(b.join("draft-a"), "excluded")?;
            assert_eq!(pair.good()?.0.conflicts, 1);
            assert_eq!(fs::read(b.join(".gitignore"))?, b"draft-a\n");
            assert!(!a.join("draft-a").exists());
            assert_eq!(fs::read(b.join("draft-b"))?, b"allowed");
        }
    }
    Ok(())
}

#[test]
fn opposite_tree_child_negations_override_parent_rules_without_descending_into_ignored_folders()
-> Result<()> {
    for parent_on_host in [false, true] {
        let mut pair = Pair::new()?;
        pair.policy(DEFAULT, true);
        let (parent, child) = if parent_on_host {
            (&pair.host.root, &pair.guest.root)
        } else {
            (&pair.guest.root, &pair.host.root)
        };
        fs::write(parent.join(".gitignore"), "*.tmp\nskip/\n")?;
        fs::create_dir_all(parent.join("nested/sub"))?;
        fs::create_dir_all(child.join("nested/skip"))?;
        fs::write(
            child.join("nested/.gitignore"),
            "!allowed-*.tmp\n*.private\n",
        )?;
        fs::write(child.join("nested/skip/.gitignore"), [0xff])?;
        fs::write(parent.join("nested/allowed-a.tmp"), "approved")?;
        fs::write(child.join("nested/allowed-b.tmp"), "approved")?;
        fs::write(child.join("nested/hidden.tmp"), "hidden")?;
        fs::write(parent.join("nested/hidden.private"), "hidden")?;
        fs::write(parent.join("nested/sub/hidden.tmp"), "hidden")?;
        pair.good()?;
        assert!(parent.join("nested/allowed-b.tmp").exists());
        assert!(child.join("nested/allowed-a.tmp").exists());
        assert!(!parent.join("nested/hidden.tmp").exists());
        assert!(!child.join("nested/hidden.private").exists());
        assert!(!child.join("nested/sub/hidden.tmp").exists());
        assert!(!parent.join("nested/skip").exists());
    }
    Ok(())
}

#[test]
fn only_source_ancestors_and_siblings_outside_selection_can_control_rules() -> Result<()> {
    for source_is_host in [true, false] {
        let mut pair = Pair::new()?;
        pair.policy(
            Policy {
                source_is_host,
                ..DEFAULT
            },
            true,
        );
        for opts in [&mut pair.host, &mut pair.guest] {
            fs::create_dir(opts.root.join(".git"))?;
            fs::write(
                opts.root.join(".gitignore"),
                if source_is_host == opts.is_host {
                    b"outside.tmp\n*.secret\n".as_slice()
                } else {
                    &[0xff]
                },
            )?;
            opts.root.push("subfolder");
            fs::create_dir(&opts.root)?;
        }
        let (a, b) = if source_is_host {
            (&pair.host.root, &pair.guest.root)
        } else {
            (&pair.guest.root, &pair.host.root)
        };
        fs::write(b.join(".gitignore"), "!visible.secret\n")?;
        fs::write(a.join("visible.secret"), "ok")?;
        fs::write(b.join("outside.tmp"), "private")?;
        pair.good()?;
        assert!(!a.join("outside.tmp").exists());
        assert_eq!(fs::read(b.join("visible.secret"))?, b"ok");
        fs::write(a.join(".gitignore"), "excluded.txt\n")?;
        fs::write(b.join(".gitignore"), [0xff])?;
        for name in ["excluded.txt", "selected.txt"] {
            fs::write(a.join(name), "selected")?;
            let (host, guest) = pair.run(|s, o| selected(s, o, name), |s, o| selected(s, o, name));
            assert_eq!(host?.excluded, name == "excluded.txt");
            assert_eq!(guest?.excluded, name == "excluded.txt");
        }
        assert!(!b.join("excluded.txt").exists());
        assert_eq!(fs::read(b.join("selected.txt"))?, b"selected");
        assert_eq!(fs::read(b.join(".gitignore"))?, [0xff]);
    }
    Ok(())
}

#[test]
fn one_way_uses_sender_rules_and_preserves_receiver_changes_locally() -> Result<()> {
    for source_is_host in [false, true] {
        let mut pair = Pair::new()?;
        pair.policy(
            Policy {
                source_is_host,
                prefer_source: false,
                ..DEFAULT
            },
            true,
        );
        pair.mode(if source_is_host {
            Mode::HostToGuest
        } else {
            Mode::GuestToHost
        });
        let (a, b) = if source_is_host {
            (&pair.host.root, &pair.guest.root)
        } else {
            (&pair.guest.root, &pair.host.root)
        };
        fs::write(a.join(".gitignore"), "private\n")?;
        fs::write(b.join(".gitignore"), [0xff])?;
        fs::write(a.join("private"), "hidden")?;
        fs::write(a.join("memo"), "sender")?;
        fs::write(b.join("memo"), "recipient")?;
        fs::write(b.join("extra"), "recipient only")?;
        let result = pair.good()?.0;
        assert_eq!(result.conflicts, 2);
        assert_eq!(fs::read(b.join("memo"))?, b"sender");
        assert_eq!(fs::read(b.join(".gitignore"))?, b"private\n");
        assert!(!b.join("private").exists());
        assert!(!a.join("extra").exists());
        for name in &result.conflict_paths {
            assert!(!a.join(name).exists());
            assert!(b.join(name).is_file());
        }
        assert_eq!(fs::read(b.join(&result.conflict_paths[0]))?, [0xff]);
        assert_eq!(fs::read(b.join(&result.conflict_paths[1]))?, b"recipient");
    }
    Ok(())
}

#[test]
fn git_pattern_can_explicitly_exclude_metadata_but_not_undo_the_exclusion_switch() -> Result<()> {
    for exclude_git in [true, false] {
        let mut pair = Pair::new()?;
        pair.policy(
            Policy {
                exclude_git,
                ..DEFAULT
            },
            true,
        );
        fs::create_dir(pair.host.root.join(".git"))?;
        fs::write(pair.host.root.join(".git/config"), "private")?;
        fs::write(
            pair.host.root.join(".gitignore"),
            if exclude_git { "!.git/\n" } else { ".git/\n" },
        )?;
        pair.good()?;
        assert!(!pair.guest.root.join(".git").exists());
    }
    Ok(())
}

#[test]
fn excluding_git_blocks_selected_subtrees_and_single_markers() -> Result<()> {
    for marker in [false, true] {
        let mut pair = Pair::new()?;
        pair.policy(
            Policy {
                exclude_git: true,
                ..DEFAULT
            },
            false,
        );
        pair.host.root.push(".git");
        if marker {
            fs::write(&pair.host.root, "gitdir: /private")?;
        } else {
            fs::create_dir_all(&pair.host.root)?;
            fs::write(pair.host.root.join("config"), "local")?;
        }
        expect_excluded(&pair.good()?.0);
        assert!(fs::read_dir(&pair.guest.root)?.next().is_none());
    }
    Ok(())
}

fn direct_pair(a: &Pair, b: &Pair, a_relay: [u8; 32], b_relay: [u8; 32]) -> Result<Pair> {
    let mut direct = Pair::new()?;
    direct.host = a.host.clone();
    direct.guest = b.host.clone();
    direct.guest.is_host = false;
    direct.policy(DEFAULT, false);
    for (endpoint, direct_key, peer_root) in [
        (&mut direct.host, "pc-b:direct", a_relay),
        (&mut direct.guest, "pc-a:direct", b_relay),
    ] {
        endpoint.relay = Some(Relay {
            item_id: "mobile:shared-item".into(),
            peer_id: std::mem::replace(&mut endpoint.peer_id, direct_key.into()),
            peer_root,
        });
    }
    Ok(direct)
}

pub(super) fn linked_pcs() -> Result<(Pair, Pair, Pair)> {
    let mut a = Pair::new()?;
    a.host.peer_id = "mobile:grant-a".into();
    a.guest.peer_id = "pc-a:grant-a".into();
    let mut b = Pair::new()?;
    b.host.peer_id = "mobile:grant-b".into();
    b.guest = a.guest.clone();
    b.guest.peer_id = "pc-b:grant-b".into();
    a.policy(DEFAULT, true);
    b.policy(DEFAULT, true);
    fs::write(a.host.root.join("note"), "base")?;
    fs::write(a.host.root.join("other"), "base")?;
    fs::write(a.host.root.join(".gitignore"), "initial.tmp\n")?;
    let a_root = a.good()?.0.peer_root;
    let b_root = b.good()?.0.peer_root;
    assert_eq!(a_root, b_root);
    let mut direct = direct_pair(&a, &b, a_root, b_root)?;
    direct.policy(DEFAULT, true);
    Ok((a, b, direct))
}

#[test]
fn returning_to_direct_uses_newer_shared_relay_versions_per_file_and_rule() -> Result<()> {
    let (a, b, direct) = linked_pcs()?;
    let left = &a.host.root;
    let right = &b.host.root;
    direct.good()?;
    fs::write(left.join("note"), "through phone")?;
    fs::write(left.join(".gitignore"), "bridge.tmp\n")?;
    a.good()?;
    b.good()?;
    // This file has differing relay baselines. Its direct one is still valid.
    fs::write(left.join("other"), "new on A")?;
    a.good()?;
    fs::write(right.join("note"), "new on B")?;
    fs::write(right.join(".gitignore"), "private.tmp\n")?;
    fs::write(left.join("bridge.tmp"), "newly unignored")?;
    fs::write(left.join("private.tmp"), "private")?;
    assert_eq!(direct.good()?.0.conflicts, 0);
    assert_eq!(fs::read(left.join("note"))?, b"new on B");
    assert_eq!(fs::read(right.join("other"))?, b"new on A");
    assert_eq!(fs::read(left.join(".gitignore"))?, b"private.tmp\n");
    assert_eq!(fs::read(right.join("bridge.tmp"))?, b"newly unignored");
    assert!(!right.join("private.tmp").exists());
    // With no further relay sync, the most recent direct result wins.
    fs::write(right.join("note"), "next on B")?;
    assert_eq!(direct.good()?.0.conflicts, 0);
    assert_eq!(fs::read(left.join("note"))?, b"next on B");
    Ok(())
}

#[test]
fn matching_stale_phone_hashes_need_a_new_successful_sync_on_both_pcs() -> Result<()> {
    for confirmations in 0..=2 {
        let (a, b, direct) = linked_pcs()?;
        let left = a.host.root.join("note");
        let right = b.host.root.join("note");
        fs::write(&left, "direct baseline")?;
        direct.good()?;
        assert_eq!(fs::read(&right)?, b"direct baseline");
        // The same older hash still exists on both phone links. A new
        // confirmation is meaningful even when it transfers zero bytes.
        fs::write(&left, "base")?;
        if confirmations >= 1 {
            assert_eq!(a.good()?.0.sent_files, 0);
        }
        if confirmations == 2 {
            fs::write(&right, "base")?;
            assert_eq!(b.good()?.0.sent_files, 0);
            fs::write(&right, "after reconfirming")?;
        }
        assert_eq!(direct.good()?.0.conflicts, 0);
        let expected = if confirmations == 2 {
            "after reconfirming"
        } else {
            "base"
        };
        assert_eq!(fs::read_to_string(&left)?, expected);
        assert_eq!(fs::read_to_string(&right)?, expected);
    }
    Ok(())
}

#[test]
fn unrelated_relay_evidence_cannot_authorize_a_one_sided_update() -> Result<()> {
    for mismatch in ["item", "device", "root", "grant", "missing"] {
        let (a, b, mut direct) = linked_pcs()?;
        let evidence = direct.guest.relay.as_mut().unwrap();
        match mismatch {
            "item" => evidence.item_id = "mobile:different-item".into(),
            "device" => evidence.item_id = "other-device:shared-item".into(),
            "root" => evidence.peer_root[0] ^= 1,
            "grant" => evidence.peer_id = "mobile:different-grant".into(),
            _ => direct.guest.relay = None,
        }
        fs::write(b.host.root.join("note"), "other version")?;
        let result = direct.good()?.0;
        assert_eq!(result.conflicts, 1, "{mismatch}");
        for root in [&a.host.root, &b.host.root] {
            assert_eq!(fs::read(root.join("note"))?, b"base");
            assert_eq!(
                fs::read(root.join(&result.conflict_paths[0]))?,
                b"other version"
            );
        }
    }
    Ok(())
}

#[test]
fn upgrading_a_legacy_link_preserves_the_baseline_and_counts_empty_syncs() -> Result<()> {
    let mut pair = Pair::new()?;
    let path = pair.host.root.join("memo");
    fs::write(&path, "original")?;
    pair.good()?;
    let history = fs::read_dir(pair.host.state_dir.join("sync"))?
        .filter_map(|f| f.ok().map(|e| e.path()))
        .find(|p| p.extension().is_some_and(|ext| ext == "bin"))
        .unwrap();
    assert!(fs::read(&history)?.starts_with(b"SQLite format 3\0"));
    assert_eq!(n2k_sync::restore_legacy_history(&pair.host.state_dir)?, 1);
    assert!(fs::read(&history)?.starts_with(b"N2KBASE1"));
    pair.policy(DEFAULT, false);
    fs::write(pair.guest.root.join("memo"), "update")?;
    assert_eq!(pair.good()?.0.conflicts, 0);
    assert_eq!(fs::read(path)?, b"update");
    assert_eq!(n2k_sync::restore_legacy_history(&pair.host.state_dir)?, 1);
    assert!(fs::read(&history)?.starts_with(b"N2KBASE2"));
    pair.good()?;
    assert_eq!(n2k_sync::restore_legacy_history(&pair.host.state_dir)?, 1);
    assert_eq!(
        u64::from_le_bytes(fs::read(&history)?[8..16].try_into()?),
        2
    );
    Ok(())
}

#[test]
fn first_direct_sync_reuses_only_matching_relay_history_and_keeps_it_separate() -> Result<()> {
    let mut a = Pair::new()?;
    let mut b = Pair::new()?;
    a.host.peer_id = "mobile:grant-a".into();
    b.host.peer_id = "mobile:grant-b".into();
    b.guest = a.guest.clone();
    b.guest.peer_id = "pc-b:grant-b".into();
    a.policy(DEFAULT, false);
    b.policy(DEFAULT, false);
    let left = a.host.root.join("note");
    let right = b.host.root.join("note");
    fs::write(&left, "base")?;
    let a_relay = a.good()?.0.peer_root;
    let b_relay = b.good()?.0.peer_root;
    assert_eq!(a_relay, b_relay);
    assert_eq!(fs::read(&right)?, b"base");

    fs::write(&right, "via direct")?;
    let direct = direct_pair(&a, &b, a_relay, b_relay)?;
    let (first, _) = direct.good()?;
    assert_eq!((first.received_files, first.conflicts), (1, 0));
    assert_eq!(fs::read(&left)?, b"via direct");
    assert_eq!(fs::read(a.guest.root.join("note"))?, b"base");

    fs::write(&left, "next direct")?;
    let (next, _) = direct.good()?;
    assert_eq!((next.sent_files, next.conflicts), (1, 0));
    assert_eq!(fs::read(&right)?, b"next direct");
    let (relay, _) = a.good()?;
    assert_eq!((relay.sent_files, relay.conflicts), (1, 0));
    assert_eq!(fs::read(a.guest.root.join("note"))?, b"next direct");
    Ok(())
}

#[test]
fn relay_lookup_requires_the_saved_root_and_grant_and_rejects_corruption() -> Result<()> {
    let mut a = Pair::new()?;
    a.policy(DEFAULT, false);
    a.host.peer_id = "mobile:grant-a".into();
    fs::write(a.host.root.join("note"), "original")?;
    let root = a.good()?.0.peer_root;
    for file in fs::read_dir(a.host.state_dir.join("sync"))? {
        let path = file?.path();
        if path.extension().is_some_and(|ext| ext == "bin") {
            fs::write(path, "damaged")?;
        }
    }
    for case in ["matching", "other-root", "other-grant"] {
        let b = Pair::new()?;
        let mut direct = direct_pair(&a, &b, root, root)?;
        let relay = direct.host.relay.as_mut().unwrap();
        match case {
            "other-root" => relay.peer_root[0] ^= 1,
            "other-grant" => relay.peer_id = "mobile:other-grant".into(),
            _ => {
                let (host, guest) = direct.run(plain, plain);
                assert!(host.unwrap_err().to_string().contains("中継先との同期履歴"));
                assert!(guest.is_err());
                assert!(!b.host.root.join("note").exists());
                continue;
            }
        }
        assert_eq!(direct.good()?.0.sent_files, 1);
        assert_eq!(fs::read(b.host.root.join("note"))?, b"original");
    }
    Ok(())
}
