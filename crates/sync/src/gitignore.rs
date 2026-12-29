//! Each endpoint checks its own rules. First exchange locally eligible names,
//! then a veto for each name. Do this before opening file bodies, so even the
//! first sync with an empty repository on one side cannot resurrect excluded
//! files. Never send rule contents from outside the user's selected scope.

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::{self, BufReader, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
};

use anyhow::{Context, Result, ensure};
use ignore::gitignore::{Gitignore, GitignoreBuilder};

use crate::{
    Digest, Heartbeat, Monitor, Phase, check,
    delta::Scope,
    disk::{Folder, Listing, Root},
    manifest::{Budget, MAX_ENTRIES},
    names, wire,
};

/// Same ordering as the manifest. The value is true for directories.
pub type Paths = BTreeMap<String, bool>;

const MAX_FILE_BYTES: usize = 1024 * 1024;
const MAX_RULE_BYTES: usize = 4 * MAX_FILE_BYTES;
const MAX_RULES: usize = 32_768;
const MAX_FILES: usize = 2_048;

enum Source {
    Ancestor(PathBuf),
    Local(String),
}

impl Source {
    fn open(self, root: &Root) -> Result<Arc<Folder>> {
        match self {
            Self::Ancestor(path) => Ok(Arc::new(Folder::native(&path)?)),
            Self::Local(parent) => root.directory(&parent),
        }
    }
}

#[derive(Default)]
pub struct Checks {
    loaded: Vec<(Source, Digest)>,
    absent: Vec<Source>,
}

impl Checks {
    // A new rule matters only for a directory containing an approved name.
    // Every level is negotiated separately so this includes each ancestor
    // and the local parents of candidates found only on the other peer.
    fn track_missing(&mut self, mine: &Paths, theirs: &Paths) {
        let mut seen: HashSet<&str> = self
            .loaded
            .iter()
            .filter_map(|(source, _)| match source {
                Source::Local(parent) => Some(parent.as_str()),
                Source::Ancestor(_) => None,
            })
            .collect();
        for path in mine.keys().chain(theirs.keys()) {
            let parent = names::split(path).0;
            if seen.insert(parent) && (parent.is_empty() || mine.get(parent) == Some(&true)) {
                self.absent.push(Source::Local(parent.to_owned()));
            }
        }
    }

    // A rule can change or appear while a large tree is being hashed. Recheck
    // before exchanging manifests or writing either destination.
    pub fn verify(
        self,
        root: &Root,
        cancel: &AtomicBool,
        mut heartbeat: impl FnMut() -> Result<()>,
    ) -> Result<()> {
        let mut pulse = Heartbeat::new(&mut heartbeat);
        for source in self.absent {
            check(cancel)?;
            pulse.tick()?;
            ensure!(
                !source.open(root)?.has_gitignore()?,
                "走査中に .gitignore が追加された"
            );
        }
        for (source, digest) in self.loaded {
            check(cancel)?;
            pulse.tick()?;
            let current = read_rules(source.open(root)?.as_ref())?;
            ensure!(
                blake3::hash(current.as_bytes()).as_bytes() == &digest,
                "走査中に .gitignore が変更された"
            );
        }
        Ok(())
    }
}

fn read_rules(folder: &Folder) -> Result<String> {
    let file = folder.read_file(".gitignore")?;
    let size = file.metadata()?.len();
    ensure!(
        size <= MAX_FILE_BYTES as u64,
        ".gitignore が 1 MiB を超えた"
    );
    let mut text = String::new();
    file.take(size + 1)
        .read_to_string(&mut text)
        .context(".gitignore を UTF-8 で読み込めない")?;
    ensure!(
        text.len() as u64 == size,
        "走査中に .gitignore が変更された"
    );

    ensure!(!text.contains('\0'), ".gitignore に不正な文字がある");
    Ok(text)
}

#[derive(Default)]
pub(crate) struct Rules {
    disabled: bool,
    // Relative to the repository root when the selected directory sits
    // inside a native repository. SAF never steps above the granted tree.
    prefix: String,
    by_directory: HashMap<String, Gitignore>,
    bytes: usize,
    rules: usize,
    checks: Checks,
}

fn inside_git(path: &Path) -> bool {
    path.components()
        .any(|c| c.as_os_str().eq_ignore_ascii_case(".git"))
}

// globset treats braces as alternatives. Git treats them as ordinary
// characters. Respect existing escapes so the same line works in both.
fn git_pattern(line: &str) -> Cow<'_, str> {
    if !line.contains(['{', '}']) {
        return Cow::Borrowed(line);
    }
    let mut pattern = String::with_capacity(line.len());
    let mut escaped = false;
    for ch in line.chars() {
        if !escaped && matches!(ch, '{' | '}') {
            pattern.push('\\');
        }
        pattern.push(ch);
        escaped = !escaped && ch == '\\';
    }
    Cow::Owned(pattern)
}

fn repository(path: &Path) -> Result<Option<&Path>> {
    for parent in path.ancestors() {
        match fs::symlink_metadata(parent.join(".git")) {
            // A worktree or submodule can have a .git file instead of a
            // directory. Its contents and any pointed-to files stay private.
            Ok(marker) if marker.is_dir() || marker.is_file() => return Ok(Some(parent)),
            Ok(_) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            // Android's scoped storage can deny even a stat of a parent.
            #[cfg(target_os = "android")]
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => break,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(None)
}

/// Native directories above the selected folder whose .gitignore can affect
/// the next transfer, including directories without a rules file yet. Never
/// call this with a document grant, which has its own access boundary.
pub fn gitignore_ancestors(folder: &Path) -> Result<Vec<PathBuf>> {
    let Some(repo) = repository(folder)? else {
        return Ok(Vec::new());
    };
    Ok(folder
        .ancestors()
        .skip(1)
        .take_while(|p| p.starts_with(repo))
        .map(Path::to_path_buf)
        .collect())
}

impl Rules {
    /// A local comparison key. Ancestor paths and their rules never go over
    /// the wire. Enumeration order may differ across native and SAF scans.
    pub(crate) fn fingerprint(&self, root_only: bool) -> Digest {
        let mut entries = self
            .checks
            .loaded
            .iter()
            .filter(|(source, _)| {
                !root_only || !matches!(source, Source::Local(name) if !name.is_empty())
            })
            .map(|(source, digest)| {
                let (kind, path) = match source {
                    Source::Ancestor(path) => (0_u8, path.as_os_str().as_encoded_bytes()),
                    Source::Local(name) => (1_u8, name.as_bytes()),
                };
                (kind, path, digest)
            })
            .collect::<Vec<_>>();
        entries.sort_unstable();
        let mut hash = blake3::Hasher::new();
        for (kind, path, digest) in entries {
            hash.update(&[kind])
                .update(&(path.len() as u64).to_le_bytes())
                .update(path)
                .update(digest);
        }
        *hash.finalize().as_bytes()
    }

    pub(crate) fn local_files(&self) -> impl Iterator<Item = (&str, Digest)> {
        self.checks
            .loaded
            .iter()
            .filter_map(|(source, digest)| match source {
                Source::Local(path) if !path.is_empty() => Some((path.as_str(), *digest)),
                _ => None,
            })
    }

    /// None means an ancestor rule excludes the entire selection.
    pub(crate) fn at_root(base: &Folder) -> Result<Option<Self>> {
        let mut rules = Self::default();
        if let Some(path) = base.native_path() {
            if inside_git(path) {
                return Ok(None);
            }
            if let Some(repo) = repository(path)? {
                let mut ancestor = repo.to_owned();
                for component in path.strip_prefix(repo)? {
                    let name = component.to_str().context("Git のフォルダー名が不正")?;
                    let folder = Folder::native(&ancestor)?;
                    rules.load(&folder, &folder.listing()?, None)?;
                    if rules.excludes(name, true) {
                        return Ok(None);
                    }
                    rules.prefix = names::join(&rules.prefix, name);
                    ancestor.push(component);
                }
            }
        }
        Ok(Some(rules))
    }

    pub(crate) fn load(
        &mut self,
        folder: &Folder,
        listing: &Listing<'_>,
        parent: Option<&str>,
    ) -> Result<()> {
        if self.disabled {
            return Ok(());
        }
        if !listing.has_rules()? {
            // Native ancestors above the selection aren't in either manifest.
            if parent.is_none() {
                let path = folder.native_path().context("Git の親フォルダーが不明")?;
                self.checks.absent.push(Source::Ancestor(path.to_owned()));
            }
            return Ok(());
        }
        ensure!(
            self.checks.loaded.len() < MAX_FILES,
            ".gitignore のファイル数が上限を超えた"
        );
        let source = match parent {
            Some(path) => Source::Local(path.to_owned()),
            None => Source::Ancestor(
                folder
                    .native_path()
                    .context("Git の親フォルダーが不明")?
                    .to_owned(),
            ),
        };
        let parent = parent.unwrap_or("");
        let text = read_rules(folder)
            .with_context(|| format!("{} を読み込めない", names::join(parent, ".gitignore")))?;
        self.checks
            .loaded
            .push((source, *blake3::hash(text.as_bytes()).as_bytes()));
        self.bytes += text.len();
        ensure!(
            self.bytes <= MAX_RULE_BYTES,
            ".gitignore の合計サイズが上限を超えた"
        );
        let mut builder = GitignoreBuilder::new(".");
        builder.case_insensitive(cfg!(any(windows, target_os = "android")))?;
        for (i, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            self.rules += 1;
            ensure!(self.rules <= MAX_RULES, ".gitignore の設定数が上限を超えた");
            builder
                .add_line(None, &git_pattern(line))
                .with_context(|| {
                    format!(
                        "{} の {} 行目を解釈できない",
                        names::join(parent, ".gitignore"),
                        i + 1
                    )
                })?;
        }
        let matcher = builder.build().context(".gitignore の設定を解釈できない")?;
        if !matcher.is_empty() {
            let scope = if parent.is_empty() {
                self.prefix.clone()
            } else {
                names::join(&self.prefix, parent)
            };
            self.by_directory.insert(scope, matcher);
        }
        Ok(())
    }

    // Call only for children of accepted directories. A negation inside
    // an excluded subtree must not bring the subtree back.
    pub(crate) fn excludes(&self, relative: &str, directory: bool) -> bool {
        if self.disabled {
            return false;
        }
        if names::split(relative).1.eq_ignore_ascii_case(".git") {
            return true;
        }
        if self.by_directory.is_empty() {
            return false;
        }
        let scoped;
        let path = if self.prefix.is_empty() {
            relative
        } else {
            scoped = names::join(&self.prefix, relative);
            &scoped
        };
        let mut parent = names::split(path).0;
        loop {
            if let Some(rules) = self.by_directory.get(parent) {
                let suffix = path[parent.len()..].trim_start_matches('/');
                let matched = rules.matched(suffix, directory);
                if !matched.is_none() {
                    return matched.is_ignore();
                }
            }
            if parent.is_empty() {
                return false;
            }
            parent = names::split(parent).0;
        }
    }
}

/// Enumerate one level at a time. A directory blocked by the *other* peer's
/// rules also stays unopened, even if it contains links or invalid filenames.
#[derive(Default)]
struct Tree {
    paths: Paths,
    budget: Budget,
}

impl Tree {
    fn children(
        &mut self,
        root: &Root,
        parents: &mut Vec<String>,
        rules: &mut Rules,
        monitor: &mut Monitor<'_>,
        mut heartbeat: impl FnMut() -> Result<()>,
    ) -> Result<Paths> {
        let mut pulse = Heartbeat::new(&mut heartbeat);
        let mut paths = Paths::new();
        for parent in parents.drain(..) {
            monitor.at(Phase::Scanning, &parent)?;
            pulse.tick()?;
            let folder = root
                .directory(&parent)
                .with_context(|| format!("フォルダーを開けない {parent}"))?;
            let entries = folder.listing()?;
            rules.load(&folder, &entries, Some(&parent))?;
            entries.visit(|name, directory| {
                check(monitor.cancel)?;
                pulse.tick()?;
                if directory == Some(false) && names::is_stage(&name) {
                    return Ok(());
                }
                let path = names::join(&parent, &name);
                if rules.excludes(&path, directory == Some(true)) {
                    return Ok(());
                }
                let directory = directory
                    .with_context(|| format!("リンクや特殊ファイルは同期できない {name}"))?;
                self.budget.name(&path)?;
                paths.insert(path, directory);
                Ok(())
            })?;
        }
        Ok(paths)
    }

    fn review(
        &mut self,
        r: &mut dyn Read,
        rules: &Rules,
        selected: Option<&str>,
        depth: usize,
        cancel: &AtomicBool,
        scope: Option<&Scope>,
    ) -> Result<(Vec<String>, Vec<u8>)> {
        let count = u32::from_le_bytes(wire::read(r)?) as usize;
        ensure!(count <= MAX_ENTRIES, "ファイル一覧の上限を超えた");
        ensure!(
            selected.is_none() || count <= 1,
            "単一ファイルの選択範囲を超えた"
        );
        let mut replies = Vec::with_capacity(count);
        let mut last = String::new();
        let mut more = Vec::new();
        for _ in 0..count {
            check(cancel)?;
            let path = wire::read_name(r)?;
            self.budget.name(&path)?;
            ensure!(path > last, "同期候補の順序が不正");
            last.clone_from(&path);
            let [kind] = wire::read(r)?;
            ensure!(kind <= 1, "同期候補の種類が不正");
            let directory = kind == 1;
            ensure!(
                selected.is_none_or(|n| n == path && !directory),
                "選択範囲外のファイル {path}"
            );
            ensure!(
                scope.is_none_or(|s| s.permits(&path)),
                "差分の候補範囲外のファイル {path}"
            );
            let parent = names::split(&path).0;
            ensure!(
                path.matches('/').count() == depth
                    && (parent.is_empty() || self.paths.get(parent) == Some(&true)),
                "除外されたフォルダーまたは階層外の項目 {path}"
            );
            let keep = !rules.excludes(&path, directory);
            if keep {
                if directory {
                    more.push(path.clone());
                }
                self.paths.insert(path, directory);
            }
            replies.push(u8::from(keep));
        }
        Ok((more, replies))
    }
}

fn write_paths(w: &mut dyn Write, paths: &Paths, cancel: &AtomicBool) -> Result<()> {
    w.write_all(&u32::try_from(paths.len())?.to_le_bytes())?;
    for (path, dir) in paths {
        check(cancel)?;
        wire::write_name(w, path)?;
        w.write_all(&[u8::from(*dir)])?;
    }
    Ok(())
}

/// Returns None if either endpoint excludes the entire folder or selected file.
pub fn select<S: Read + Write>(
    stream: &mut BufReader<&mut S>,
    host: bool,
    root: &Root,
    selected: Option<&str>,
    filtered: bool,
    mut scope: Option<&mut Scope>,
    monitor: &mut Monitor<'_>,
) -> Result<Option<(Paths, Paths, Checks)>> {
    let mut rules = if filtered {
        Rules::at_root(&root.base)?
    } else {
        Some(Rules {
            disabled: true,
            ..Rules::default()
        })
    };
    let listing = selected.map(|_| root.base.listing()).transpose()?;
    if let (Some(current), Some(name), Some(entries)) = (&mut rules, selected, &listing) {
        current.load(&root.base, entries, Some(""))?;
        if current.excludes(name, false) {
            rules = None;
        }
    }
    let [enabled] = wire::exchange(
        stream,
        host,
        |w| Ok(w.write_all(&[u8::from(rules.is_some())])?),
        wire::read,
    )?;
    ensure!(enabled <= 1, "除外設定が不正");
    let Some(mut rules) = rules.filter(|_| enabled == 1) else {
        return Ok(None);
    };

    let cancel = monitor.cancel;
    let mut mine = Tree::default();
    let mut peer = Tree::default();
    let mut parents = vec![String::new()];
    let mut depth = 0;
    loop {
        let candidates = if let (Some(name), Some(entries)) = (selected, &listing) {
            parents.clear();
            if entries.selected(name)? {
                mine.budget.name(name)?;
                Paths::from([(name.to_owned(), false)])
            } else {
                Paths::new()
            }
        } else if let Some(scope) = scope.as_deref_mut() {
            let candidates =
                scope.children(stream, host, root, &mut parents, &mut rules, monitor)?;
            for name in candidates.keys() {
                mine.budget.name(name)?;
            }
            candidates
        } else {
            mine.children(root, &mut parents, &mut rules, monitor, || {
                wire::scan_status(stream, host, false, cancel)
            })?
        };
        wire::scan_status(stream, host, true, cancel)?;
        let (peer_dirs, replies) = wire::exchange(
            stream,
            host,
            |w| write_paths(w, &candidates, cancel),
            |r| peer.review(r, &rules, selected, depth, cancel, scope.as_deref()),
        )?;
        let mut approvals = vec![0; candidates.len()];
        wire::exchange(
            stream,
            host,
            |w| Ok(w.write_all(&replies)?),
            |r| Ok(r.read_exact(&mut approvals)?),
        )?;
        for ((path, directory), allowed) in candidates.into_iter().zip(approvals) {
            ensure!(allowed <= 1, "ファイルの除外判定が不正");
            if allowed == 1 {
                if directory {
                    parents.push(path.clone());
                }
                mine.paths.insert(path, directory);
            }
        }
        let more = match scope.as_deref_mut() {
            Some(scope) => scope.advance(&mut parents, peer_dirs),
            None => !parents.is_empty() || !peer_dirs.is_empty(),
        };
        if !more {
            if filtered {
                rules.checks.track_missing(&mine.paths, &peer.paths);
            }
            if let Some(scope) = scope {
                scope.remember(&mine.paths, &peer.paths);
            }
            return Ok(Some((mine.paths, peer.paths, rules.checks)));
        }
        depth += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_out_of_scope_candidates_and_descent_below_vetoed_parents() -> Result<()> {
        let cancel = AtomicBool::new(false);
        let rules = Rules::default();
        let mut peer = Tree::default();
        let mut review = |selected: Option<&str>, depth, candidates: &[(&str, u8)]| {
            let mut packet = (candidates.len() as u32).to_le_bytes().to_vec();
            for (name, kind) in candidates {
                wire::write_name(&mut packet, name)?;
                packet.push(*kind);
            }
            peer.review(
                &mut packet.as_slice(),
                &rules,
                selected,
                depth,
                &cancel,
                None,
            )
        };
        let (more, votes) = review(None, 0, &[(".git", 1), ("folder", 1), ("note", 0)])?;
        assert_eq!(more, ["folder"]);
        assert_eq!(votes, [0, 1, 1]);
        for path in [".git/index", "../outside", "note/x", "folder/deeper/x"] {
            assert!(review(None, 1, &[(path, 0)]).is_err());
        }
        assert!(review(Some("one"), 0, &[("other", 0)]).is_err());
        assert!(review(Some("one"), 0, &[("one", 1)]).is_err());
        assert!(review(None, 0, &[("unknown", 2)]).is_err());
        assert!(review(None, 1, &[("folder/a", 0), ("folder/a", 0)]).is_err());
        Ok(())
    }
}
