//! Sparse synchronization. Hints only narrow a scan. Each endpoint still
//! enumerates the parents and reads every selected file from its own storage.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    io::{BufReader, Read, Write},
    sync::atomic::AtomicBool,
    time::SystemTime,
};

use anyhow::{Context, Result, ensure};

use crate::{
    Digest, Heartbeat, Monitor, Phase, check,
    disk::Root,
    gitignore::{Paths, Rules},
    manifest::{Budget, Entry, MAX_ENTRIES, MAX_NAMES, Manifest},
    names,
    plan::Plan,
    transfer::{PublicationLog, Published},
    wire,
};

#[derive(Clone, Debug, Default)]
pub struct Delta {
    pub full: bool,
    /// Relative file or subtree names. A trailing slash requests only
    /// immediate children, with "/" denoting the root's immediate children.
    pub paths: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct IndexedFile {
    pub path: String,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub hash: Digest,
    pub blocks: Vec<Digest>,
}

#[derive(Clone, Debug, Default)]
pub struct DeltaReport {
    /// Every in-scope file was inspected. A sparse one-way comparison can
    /// still report a complete selection via [`Self::complete_window`].
    pub full: bool,
    /// Approved names on either side, including parent directories.
    pub checked: Vec<String>,
    /// Names created or replaced here, including local conflict copies.
    pub received: Vec<String>,
    /// Originals newly created here, excluding replacements, directories,
    /// and conflict copies. Only populated after successful publication.
    pub created_files: Vec<String>,
    /// Identity of each locally created directory that could be identified
    /// at creation. Never infer ownership from an existing directory name.
    pub created_dirs: HashMap<String, [u8; 32]>,
    /// Local identity at publication, never sampled after an entire session.
    /// Missing evidence cannot authorize cleanup, even for a newly created file.
    pub published_versions: HashMap<String, [u8; 32]>,
    /// Complete, Git-approved sender inventory for the negotiated one-way
    /// selection. None on idle, excluded, and ordinary syncs.
    pub source_files: Option<Vec<crate::SourceFile>>,
    /// Approved receiver files absent from the sender's complete inventory.
    /// Files excluded by Git rules or age/size are never classified as absent.
    pub source_absent: Vec<String>,
    /// Git-approved regular files already present on the receiver *before*
    /// publication. A name missing on both sides may just be Git-ignored.
    pub receiver_existing: Option<Vec<String>>,
    /// Git-approved receiver directories outside all selected files' ancestry.
    /// Populated only for a complete age- or capacity-limited selection.
    pub out_of_range_dirs: Vec<String>,
    /// Sender clock used for the age cutoff, never the receiving device clock.
    pub source_time: Option<SystemTime>,
    /// Local file contents after successful publication.
    pub files: Vec<IndexedFile>,
}

impl DeltaReport {
    /// The complete approved selection and cleanup evidence are returned
    /// together, only after the sender's final checks and history commit.
    pub fn complete_window(&self) -> bool {
        self.source_files.is_some()
            && self.receiver_existing.is_some()
            && self.source_time.is_some()
    }

    pub fn new(
        full: bool,
        host: bool,
        plan: &Plan<'_>,
        mine: &Manifest,
        theirs: &Manifest,
        published: PublicationLog,
    ) -> Self {
        let mut contents = BTreeMap::new();
        for (path, entry) in mine {
            if let Entry::File(record) = entry {
                contents.insert(path.as_str(), (record, record.modified));
            }
        }
        let receive = if host { &plan.to_host } else { &plan.to_guest };
        let mut received = receive
            .dirs
            .iter()
            .map(|&s| s.to_owned())
            .collect::<Vec<_>>();
        let mut created_files = Vec::new();
        let mut published_versions = HashMap::new();
        debug_assert_eq!(receive.jobs.len(), published.files.len());
        for (job, Published { modified, version }) in receive.jobs.iter().zip(published.files) {
            received.push(job.target.clone());
            if job.target == job.source {
                if job.to.is_none() {
                    created_files.push(job.target.clone());
                }
                if let Some(version) = version {
                    published_versions.insert(job.target.clone(), version);
                }
            }
            contents.insert(&job.target, (job.from, modified));
            if let (Some(name), Some(old)) = (&job.backup, job.to) {
                received.push(name.clone());
                contents.insert(name, (old, None));
            }
        }
        let files = contents
            .into_iter()
            .map(|(path, (file, modified))| IndexedFile {
                path: path.to_owned(),
                size: file.size,
                modified,
                hash: file
                    .deferred
                    .as_ref()
                    .and_then(|v| v.get())
                    .map_or(file.hash, |h| h.hash),
                blocks: file
                    .deferred
                    .as_ref()
                    .and_then(|v| v.get())
                    .map_or_else(|| file.blocks.clone(), |h| h.blocks.clone()),
            })
            .collect();
        let checked = mine
            .keys()
            .chain(theirs.keys())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .cloned()
            .collect();
        Self {
            full,
            checked,
            received,
            created_files,
            created_dirs: published.created_dirs,
            published_versions,
            files,
            ..Self::default()
        }
    }
}

// A branch is a necessary ancestor, not a request for its other children.
// An entry below a shallow request is included but never traversed on its own.
#[derive(Clone, Copy, Debug, Ord, PartialOrd, Eq, PartialEq)]
#[repr(u8)]
enum Reach {
    Entry = 0,
    Branch = 1,
    Shallow = 2,
    Tree = 3,
}

type Requests = BTreeMap<String, Reach>;

pub(crate) enum Scan {
    Idle,
    Full,
    Partial(Scope),
    Window(crate::WindowBaseline),
}

pub(crate) struct Scope {
    requests: BTreeMap<String, Requests>,
    parents: Requests,
    wanted: Requests,
    remote_budget: Budget,
    pub checked: HashSet<Digest>,
}

impl Scope {
    pub fn negotiate<S: Read + Write>(
        stream: &mut BufReader<&mut S>,
        host: bool,
        delta: &Delta,
        force: bool,
        cancel: &AtomicBool,
    ) -> Result<Scan> {
        let local = if force || delta.full {
            3
        } else if delta.paths.is_empty() {
            0
        } else {
            1 + u8::from(delta.paths.iter().any(|p| p == "/"))
        };
        let remote = wire::exchange(
            stream,
            host,
            |w| Ok(w.write_all(&[b'D', 1, local])?),
            |r| {
                let [tag, version, state] = wire::read(r)?;
                ensure!(
                    tag == b'D' && version == 1 && state <= 3,
                    "差分同期の条件が不正"
                );
                Ok(state)
            },
        )?;
        match local.max(remote) {
            3 => return Ok(Scan::Full),
            0 => return Ok(Scan::Idle),
            _ => {}
        }
        let mut requests = BTreeMap::<String, Requests>::new();
        let mut budget = Budget::default();
        for hint in &delta.paths {
            check(cancel)?;
            if hint == "/" {
                continue;
            }
            let (mut path, mut reach) = match hint.strip_suffix('/') {
                Some(path) => (path, Reach::Shallow),
                None => (hint.as_str(), Reach::Tree),
            };
            names::relative(path)?;
            loop {
                let parent = names::split(path).0;
                let children = requests.entry(parent.to_owned()).or_default();
                if let Some(old) = children.get_mut(path) {
                    *old = (*old).max(reach);
                    break;
                }
                budget.name(path)?;
                children.insert(path.to_owned(), reach);
                if parent.is_empty() {
                    break;
                }
                path = parent;
                reach = Reach::Branch;
            }
        }
        let root = if local == 2 || remote == 2 {
            Reach::Shallow
        } else {
            Reach::Branch
        };
        Ok(Scan::Partial(Self {
            requests,
            parents: BTreeMap::from([(String::new(), root)]),
            wanted: Requests::new(),
            remote_budget: Budget::default(),
            checked: HashSet::new(),
        }))
    }

    fn reach(&self, path: &str) -> Option<Reach> {
        let parent = self.parents.get(names::split(path).0)?;
        if *parent == Reach::Tree {
            return Some(Reach::Tree);
        }
        self.wanted
            .get(&names::key(path))
            .copied()
            .or_else(|| (*parent == Reach::Shallow).then_some(Reach::Entry))
    }

    pub fn permits(&self, path: &str) -> bool {
        self.reach(path).is_some()
    }

    // Exchange one level at a time. An excluded ancestor vetoes descent before
    // its children's hints, names, or hashes can leave the local device.
    fn exchange<S: Read + Write>(
        &mut self,
        stream: &mut BufReader<&mut S>,
        host: bool,
        local: Requests,
        cancel: &AtomicBool,
    ) -> Result<()> {
        let remote = wire::exchange(
            stream,
            host,
            |w| {
                w.write_all(&(local.len() as u32).to_le_bytes())?;
                for (path, reach) in &local {
                    check(cancel)?;
                    wire::write_name(w, path)?;
                    w.write_all(&[*reach as u8])?;
                }
                Ok(())
            },
            |r| {
                let count = u32::from_le_bytes(wire::read(r)?) as usize;
                ensure!(count <= MAX_ENTRIES, "差分候補の上限を超えた");
                let mut remote = Requests::new();
                for _ in 0..count {
                    check(cancel)?;
                    let name = wire::read_name(r)?;
                    self.remote_budget.name(&name)?;
                    ensure!(
                        self.parents.contains_key(names::split(&name).0),
                        "承認範囲外の差分候補"
                    );
                    let reach = match wire::read(r)? {
                        [1] => Reach::Branch,
                        [2] => Reach::Shallow,
                        [3] => Reach::Tree,
                        _ => anyhow::bail!("差分候補の種類が不正"),
                    };
                    ensure!(
                        remote.insert(name, reach).is_none(),
                        "差分候補が重複している"
                    );
                }
                Ok(remote)
            },
        )?;
        self.wanted.clear();
        for (name, reach) in local.into_iter().chain(remote) {
            // Explicit names may now be absent on both sides. Their former
            // baseline must not be assigned to newly created replacements.
            self.checked
                .insert(*blake3::hash(name.as_bytes()).as_bytes());
            self.wanted
                .entry(names::key(&name))
                .and_modify(|old| *old = (*old).max(reach))
                .or_insert(reach);
        }
        Ok(())
    }

    pub fn advance(&mut self, local: &mut Vec<String>, remote: Vec<String>) -> bool {
        let mut next = Requests::new();
        let mut descend = |path: &String| {
            if let Some(reach) = self.reach(path).filter(|r| *r != Reach::Entry) {
                next.insert(path.clone(), reach);
                true
            } else {
                false
            }
        };
        local.retain(&mut descend);
        for path in remote {
            descend(&path);
        }
        self.parents = next;
        !self.parents.is_empty()
    }

    pub fn remember(&mut self, mine: &Paths, theirs: &Paths) {
        for path in mine.keys().chain(theirs.keys()) {
            self.checked
                .insert(*blake3::hash(path.as_bytes()).as_bytes());
        }
    }

    pub fn children<S: Read + Write>(
        &mut self,
        stream: &mut BufReader<&mut S>,
        host: bool,
        root: &Root,
        parents: &mut Vec<String>,
        rules: &mut Rules,
        monitor: &mut Monitor<'_>,
    ) -> Result<Paths> {
        let cancel = monitor.cancel;
        let mut tick = || wire::scan_status(stream, host, false, cancel);
        let mut pulse = Heartbeat::new(&mut tick);
        // Keep a single level of actual names, not open directory handles. Do
        // not open a body until both sides have approved its exact name.
        let mut entries = BTreeMap::new();
        let mut bytes = 0;
        for parent in parents.drain(..) {
            monitor.at(Phase::Scanning, &parent)?;
            pulse.tick()?;
            let folder = root.directory(&parent)?;
            let listing = rules.listing(&folder, &parent)?;
            listing.visit(|name, directory| {
                check(cancel)?;
                pulse.tick()?;
                if directory == Some(false) && names::is_stage(&name) {
                    return Ok(());
                }
                let path = names::join(&parent, &name);
                bytes += path.len();
                ensure!(
                    entries.len() < MAX_ENTRIES && bytes <= MAX_NAMES,
                    "ファイル一覧の上限を超えた"
                );
                entries.insert(path, directory);
                Ok(())
            })?;
        }
        let mut requests = Requests::new();
        for parent in self.parents.keys() {
            if let Some(children) = self.requests.remove(parent) {
                for (path, reach) in children {
                    let excluded = match entries.get(&path) {
                        Some(Some(dir)) => rules.excludes(&path, *dir),
                        _ => rules.excludes(&path, true) || rules.excludes(&path, false),
                    };
                    if !excluded {
                        requests.insert(path, reach);
                    }
                }
            }
        }
        wire::scan_status(stream, host, true, cancel)?;
        self.exchange(stream, host, requests, cancel)?;
        let mut candidates = Paths::new();
        for (path, kind) in entries {
            check(cancel)?;
            if self.permits(&path) && !rules.excludes(&path, kind == Some(true)) {
                let dir =
                    kind.with_context(|| format!("リンクや特殊ファイルは同期できない {path}"))?;
                candidates.insert(path, dir);
            }
        }
        Ok(candidates)
    }
}
