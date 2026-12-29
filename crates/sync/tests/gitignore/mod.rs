use std::{fs, sync::atomic::AtomicBool, thread};

use anyhow::Result;
use n2k_sync::{Mode, Phase, Summary, sync};

use super::{HalfDuplex, Pair, plain, selected};

// Git is only used as a reference in this test. Neither the application nor
// the library needs a Git installation to match ignore rules.
#[cfg(not(target_os = "android"))]
#[test]
fn patterns_agree_with_git_check_ignore_if_installed() -> Result<()> {
    use std::process::Command;

    let mut pair = Pair::new()?;
    pair.host.gitignore = true;
    let root = &pair.host.root;
    let git = || {
        let mut command = Command::new("git");
        command
            .current_dir(root)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                pair._temp.path().join("empty.gitconfig"),
            );
        command
    };
    let init = match git().args(["init", "--quiet", "--template="]).output() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    assert!(init.status.success(), "{init:?}");
    let names = [
        "secret.txt",
        "private.txt",
        "{secret,private}.txt",
        "#literal",
        "!literal",
        "note.md",
        "notes/ok.tmp",
        "notes/private.tmp",
        "notes/only.h",
        "file.o",
        "bin/copy1.log",
        "build/tmp1.log",
        "build/sub/tmp2.log",
        "build/sub/tmp12.log",
        "cache/save.txt",
        "notes/cache/save.txt",
        "nested/notes/only.h",
    ];
    for name in names {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, name)?;
    }
    fs::write(
        root.join(".gitignore"),
        "{secret,private}.txt\n\\#literal\n\\!literal\n*.tmp\n*.[oa]\nbuild/**/tmp?.log\n/cache/\n!cache/save.txt\n",
    )?;
    fs::write(root.join("notes/.gitignore"), "!ok.tmp\n/only.h\n")?;
    let ignored = git()
        .args(["check-ignore", "--no-index", "--"])
        .args(names)
        .output()?;
    assert!(ignored.status.success(), "{ignored:?}");
    let ignored = String::from_utf8(ignored.stdout)?;
    pair.good()?;
    for name in names {
        assert_eq!(
            pair.guest.root.join(name).exists(),
            !ignored.lines().any(|pattern| pattern == name),
            "{name}"
        );
    }
    Ok(())
}

#[test]
fn one_peer_can_filter_both_trees_on_the_first_sync() -> Result<()> {
    for host_enables in [true, false] {
        let mut pair = Pair::new()?;
        pair.host.gitignore = host_enables;
        pair.guest.gitignore = !host_enables;
        let a = &pair.host.root;
        let b = &pair.guest.root;
        fs::create_dir_all(a.join(".git/objects"))?;
        fs::write(a.join(".git/objects/private"), "local")?;
        fs::write(
            a.join(".gitignore"),
            "\u{feff}*.tmp\r\n/.env\r\ncache/\r\n!cache/keep\r\n",
        )?;
        fs::write(a.join(".env"), "local")?;
        fs::write(a.join("safe.txt"), "hello")?;
        fs::create_dir_all(b.join("cache/secrets"))?;
        fs::write(b.join("cache/secrets/pin"), "123")?;
        fs::write(
            b.join("cache/keep"),
            "no re-inclusion under excluded parent",
        )?;
        fs::write(b.join("local.tmp"), "local")?;
        fs::write(b.join("note.txt"), "world")?;

        let (a_stats, _) = pair.good()?;
        assert_eq!((a_stats.sent_files, a_stats.received_files), (2, 1));
        assert!(!a.join("cache").exists());
        assert!(!a.join("local.tmp").exists());
        assert!(!b.join(".git").exists());
        assert!(!b.join(".env").exists());
        assert_eq!(fs::read(b.join("safe.txt"))?, b"hello");
        assert_eq!(fs::read(a.join("note.txt"))?, b"world");
        assert_eq!(
            fs::read(a.join(".gitignore"))?,
            fs::read(b.join(".gitignore"))?
        );
        assert_eq!(pair.good()?.0.skipped_files, 3);
        assert_eq!(fs::read(a.join(".env"))?, b"local");
        assert_eq!(fs::read(b.join("cache/secrets/pin"))?, b"123");
    }
    Ok(())
}

#[test]
fn nested_patterns_and_submodule_markers() -> Result<()> {
    let mut pair = Pair::new()?;
    pair.host.gitignore = true;
    let a = &pair.host.root;
    let b = &pair.guest.root;
    fs::create_dir_all(a.join("repo/.git"))?;
    fs::create_dir_all(a.join("repo/sub/deep"))?;
    fs::create_dir_all(a.join("repo/empty"))?;
    fs::write(
        a.join("repo/.gitignore"),
        "# comment\n*.raw\n/local\n**/dump-?.[ch]\n\\#hidden\n\\!literal\n/build/\n",
    )?;
    fs::write(a.join("repo/sub/.git"), "gitdir: ../../outside")?;
    fs::write(a.join("repo/sub/.gitignore"), "!publish.raw\n/private\n")?;
    let excluded = [
        "repo/local",
        "repo/#hidden",
        "repo/!literal",
        "repo/dump-a.c",
        "repo/sub/private",
        "repo/sub/deep/dump-0.h",
        "repo/sub/private.raw",
    ];
    let included = [
        "repo/build",
        "repo/sub/local",
        "repo/sub/deep/private",
        "repo/sub/publish.raw",
        "repo/sub/deep/publish.raw",
        "repo/sub/deep/dump-11.c",
    ];
    for name in excluded.into_iter().chain(included) {
        fs::write(a.join(name), name)?;
    }
    pair.good()?;
    for name in excluded.into_iter().chain(["repo/.git", "repo/sub/.git"]) {
        assert!(!b.join(name).exists(), "{name}");
    }
    for name in included {
        assert_eq!(fs::read_to_string(b.join(name))?, name);
    }
    assert!(b.join("repo/empty").is_dir());
    Ok(())
}

#[test]
fn selected_subfolder_uses_repository_ancestors_without_copying_them() -> Result<()> {
    let mut pair = Pair::new()?;
    pair.guest.gitignore = true;
    let repo = pair.host.root.clone();
    pair.host.root.push("source/notes");
    let a = &pair.host.root;
    let b = &pair.guest.root;
    fs::create_dir_all(a)?;
    fs::write(repo.join(".git"), "gitdir: ignored")?;
    fs::write(repo.join(".gitignore"), "/source/notes/key\n*.data\n")?;
    fs::write(repo.join("source/.gitignore"), "/notes/local\n!ok.data\n")?;
    fs::write(a.join(".gitignore"), "!allowed.data\n")?;
    for name in ["key", "local", "secret.data", "ok.data", "allowed.data"] {
        fs::write(a.join(name), name)?;
    }
    pair.good()?;
    for name in ["key", "local", "secret.data", ".git", "source"] {
        assert!(!b.join(name).exists(), "{name}");
    }
    assert_eq!(fs::read(b.join("ok.data"))?, b"ok.data");
    assert_eq!(fs::read(b.join("allowed.data"))?, b"allowed.data");
    assert_eq!(fs::read(b.join(".gitignore"))?, b"!allowed.data\n");
    fs::write(repo.join(".gitignore"), "source/\n!source/notes/\n")?;
    fs::write(a.join("new"), "secret")?;
    fs::write(b.join("local-file"), "secret")?;
    assert_eq!(
        pair.good()?.0,
        Summary {
            excluded: true,
            ..Summary::default()
        }
    );
    assert!(!b.join("new").exists());
    assert!(!a.join("local-file").exists());
    Ok(())
}

#[test]
fn ignored_linked_directory_is_not_exported_or_traversed_on_either_peer() -> Result<()> {
    for local in [true, false] {
        let mut pair = Pair::new()?;
        pair.host.gitignore = true;
        let outside = pair._temp.path().join("outside");
        fs::create_dir(&outside)?;
        fs::write(outside.join("secret"), "must never be read")?;
        fs::create_dir(pair.host.root.join(".git"))?;
        fs::write(pair.host.root.join(".gitignore"), "ignored/\n")?;
        let base = if local {
            &pair.host.root
        } else {
            &pair.guest.root
        };
        let ignored = base.join("ignored");
        fs::create_dir(&ignored)?;
        let link = ignored.join("private");
        #[cfg(windows)]
        junction::create(&outside, &link)?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link)?;
        // Even an invalid rule file inside the ignored subtree stays unopened.
        fs::write(ignored.join(".gitignore"), [0xff])?;
        fs::write(base.join("visible"), "ok")?;
        pair.good()?;
        let destination = if local {
            &pair.guest.root
        } else {
            &pair.host.root
        };
        assert!(!destination.join("ignored").exists());
        assert_eq!(fs::read(destination.join("visible"))?, b"ok");
    }
    Ok(())
}

#[test]
fn repository_directory_ancestors_veto_nested_folders_but_do_not_escape_worktree() -> Result<()> {
    let mut pair = Pair::new()?;
    pair.host.gitignore = true;
    let outside = pair.host.root.clone();
    let repo = outside.join("project");
    pair.host.root = repo.join("sub");
    let a = &pair.host.root;
    let b = &pair.guest.root;
    fs::create_dir_all(repo.join(".git"))?;
    fs::create_dir_all(a)?;
    fs::write(outside.join(".gitignore"), "visible\n")?;
    fs::write(repo.join(".gitignore"), "/sub/private/\n/sub/secret\n")?;
    fs::write(a.join("visible"), "allowed")?;
    fs::write(a.join("secret"), "ignored")?;
    fs::create_dir_all(b.join("private"))?;
    fs::write(b.join("private/data"), "ignored")?;
    pair.good()?;
    assert_eq!(fs::read(b.join("visible"))?, b"allowed");
    assert!(!b.join("secret").exists());
    assert!(!a.join("private").exists());
    assert!(!b.join(".gitignore").exists());
    Ok(())
}

#[test]
fn independent_rules_are_combined_and_refresh_on_each_run() -> Result<()> {
    let mut pair = Pair::new()?;
    pair.host.gitignore = true;
    pair.guest.gitignore = true;
    let a = &pair.host.root;
    let b = &pair.guest.root;
    fs::write(a.join(".gitignore"), "/.gitignore\nprivate-a\n")?;
    fs::write(b.join(".gitignore"), "/.gitignore\nprivate-b\n")?;
    fs::write(a.join("private-b"), "existing a")?;
    fs::write(b.join("private-a"), "existing b")?;
    assert_eq!(pair.good()?.0, Summary::default());
    for (dir, missing) in [(a, "private-a"), (b, "private-b")] {
        assert!(!dir.join(missing).exists());
    }
    fs::write(a.join(".gitignore"), "/.gitignore\n")?;
    assert_eq!(pair.good()?.0.received_files, 1);
    assert_eq!(fs::read(a.join("private-a"))?, b"existing b");
    assert!(!b.join("private-b").exists());
    assert_eq!(fs::read(b.join(".gitignore"))?, b"/.gitignore\nprivate-b\n");
    Ok(())
}

#[test]
fn switching_filters_never_discards_edits_made_while_ignored() -> Result<()> {
    let mut pair = Pair::new()?;
    fs::write(pair.host.root.join(".gitignore"), "local.ini\n")?;
    let a = pair.host.root.join("local.ini");
    let b = pair.guest.root.join("local.ini");
    fs::write(&a, "original")?;
    pair.good()?;
    pair.host.gitignore = true;
    fs::write(&a, "changed on PC")?;
    fs::write(&b, "changed on phone")?;
    assert_eq!(pair.good()?.0.skipped_files, 1);
    assert_eq!(fs::read(&a)?, b"changed on PC");
    assert_eq!(fs::read(&b)?, b"changed on phone");

    pair.host.gitignore = false;
    let copy = pair.good()?.0.conflict_paths.remove(0);
    for root in [&pair.host.root, &pair.guest.root] {
        assert_eq!(fs::read(root.join("local.ini"))?, b"changed on PC");
        assert_eq!(fs::read(root.join(&copy))?, b"changed on phone");
    }
    pair.guest.gitignore = true;
    fs::write(&b, "new local edit")?;
    assert_eq!(pair.good()?.0.received_files, 0);
    assert_eq!(fs::read(&b)?, b"new local edit");
    assert_eq!(fs::read(&a)?, b"changed on PC");
    Ok(())
}

#[test]
fn pinned_file_respects_either_side_and_does_not_widen_the_scope() -> Result<()> {
    let mut pair = Pair::new()?;
    pair.host.gitignore = true;
    let a = &pair.host.root;
    let b = &pair.guest.root;
    fs::write(a.join("one.ini"), "private")?;
    fs::write(a.join("personal.txt"), "not selected")?;
    fs::write(b.join(".gitignore"), "*.ini\n")?;
    let (host, guest) = pair.run(|s, o| selected(s, o, "one.ini"), plain);
    let excluded = Summary {
        excluded: true,
        ..Summary::default()
    };
    assert_eq!(host?, excluded);
    assert_eq!(guest?, excluded);
    assert!(!b.join("one.ini").exists());
    fs::write(b.join(".gitignore"), "private\n")?;
    let (host, guest) = pair.run(plain, |s, o| selected(s, o, "one.ini"));
    assert_eq!(host?.sent_files, 1);
    assert_eq!(guest?.received_files, 1);
    assert_eq!(fs::read(b.join("one.ini"))?, b"private");
    assert!(!a.join(".gitignore").exists());
    assert!(!b.join("personal.txt").exists());
    Ok(())
}

#[test]
fn new_rules_in_an_ancestor_or_the_selection_abort_before_transfer() -> Result<()> {
    for location in ["", "src", "src/lib"] {
        let mut pair = Pair::new()?;
        pair.guest.gitignore = true;
        let repo = pair.host.root.clone();
        fs::create_dir(repo.join(".git"))?;
        pair.host.root.push("src");
        fs::create_dir_all(pair.host.root.join("lib"))?;
        fs::write(pair.host.root.join("lib/secret"), "private")?;
        fs::write(pair.host.root.join("public"), "visible")?;
        let rules = repo.join(location).join(".gitignore");
        let (a, b) = pair.run(
            |mut stream, options| {
                sync(
                    &mut stream,
                    options,
                    |p| {
                        if p.phase == Phase::Comparing {
                            fs::write(&rules, ".gitignore\nsecret\n").unwrap();
                        }
                    },
                    &AtomicBool::new(false),
                )
            },
            plain,
        );
        assert!(a.unwrap_err().to_string().contains(".gitignore"));
        assert!(b.is_err());
        assert_eq!(fs::read_dir(&pair.guest.root)?.count(), 0);
        assert_eq!(pair.good()?.0.sent_files, 1);
        assert_eq!(fs::read(pair.guest.root.join("public"))?, b"visible");
        assert!(!pair.guest.root.join("lib/secret").exists());
    }
    Ok(())
}

#[test]
fn changed_rules_abort_before_writes_and_are_read_on_retry() -> Result<()> {
    let mut pair = Pair::new()?;
    pair.guest.gitignore = true;
    let rules = pair.host.root.join(".gitignore");
    fs::write(&rules, "/.gitignore\npublic\n")?;
    fs::write(pair.host.root.join("secret"), "do not send")?;
    fs::write(pair.host.root.join("public"), "visible")?;
    let (a, b) = pair.run(
        |mut stream, options| {
            sync(
                &mut stream,
                options,
                |p| {
                    if p.phase == Phase::Comparing {
                        // Same length. Checking only the file size would miss this edit.
                        fs::write(&rules, "/.gitignore\nsecret\n").unwrap();
                    }
                },
                &AtomicBool::new(false),
            )
        },
        plain,
    );
    assert!(a.unwrap_err().to_string().contains(".gitignore"));
    assert!(b.is_err());
    assert_eq!(fs::read_dir(&pair.guest.root)?.count(), 0);
    assert_eq!(pair.good()?.0.sent_files, 1);
    assert_eq!(fs::read(pair.guest.root.join("public"))?, b"visible");
    assert!(!pair.guest.root.join("secret").exists());
    Ok(())
}

#[test]
fn refuse_invalid_or_oversized_rules_before_any_write() -> Result<()> {
    let mut pair = Pair::new()?;
    pair.guest.gitignore = true;
    fs::write(pair.host.root.join("secret"), "private")?;
    for invalid in [
        vec![0xff, b'\n'],
        vec![b'*', 0],
        vec![b' '; 1024 * 1024 + 1],
    ] {
        fs::write(pair.host.root.join(".gitignore"), invalid)?;
        let (a, b) = pair.run(plain, plain);
        assert!(a.is_err() && b.is_err());
        assert_eq!(fs::read_dir(&pair.guest.root)?.count(), 0);
    }
    Ok(())
}

#[test]
fn filtered_empty_and_nonempty_half_duplex_transfers() -> Result<()> {
    let mut pair = Pair::new()?;
    pair.mode(Mode::HostToGuest);
    pair.host.gitignore = true;
    fs::write(pair.host.root.join(".gitignore"), "*.tmp\n")?;
    fs::write(pair.host.root.join("hidden.tmp"), "private")?;
    fs::write(pair.host.root.join("hello"), "world")?;
    let (mut a, mut b) = HalfDuplex::pair();
    let cancel = AtomicBool::new(false);
    let (host, guest) = thread::scope(|scope| {
        let sender = scope.spawn(|| sync(&mut a, &pair.host, |_| {}, &cancel));
        let received = sync(&mut b, &pair.guest, |_| {}, &cancel);
        (sender.join().unwrap(), received)
    });
    assert_eq!(host?.sent_files, 2);
    assert_eq!(guest?.received_files, 2);
    assert!(!pair.guest.root.join("hidden.tmp").exists());
    assert_eq!(fs::read(pair.guest.root.join("hello"))?, b"world");
    Ok(())
}
