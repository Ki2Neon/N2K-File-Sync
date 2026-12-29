//! Local, read-only background inspection. Use the same capability roots,
//! file restrictions and Git rules as the transfer engine.
use crate::{
    BLOCK, DocumentTree, Options,
    disk::{Folder, Root},
    gitignore::{Filter, Rules},
    manifest::Budget,
    names,
};
use anyhow::{Context, Result, ensure};
use cap_fs_ext::MetadataExt;
use std::{collections::VecDeque, io::Read, sync::Arc, time::SystemTime};

pub fn temporary(path: &str) -> bool {
    names::is_stage(names::split(path).1)
}

#[derive(Debug)]
pub struct Attribute {
    pub path: String,
    pub directory: bool,
    pub size: Option<u64>,
    pub mtime: Option<i64>,
    pub identity: Option<String>,
}

pub fn nanos(time: SystemTime) -> Option<i64> {
    i64::try_from(time.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_nanos()).ok()
}

pub struct Inventory {
    root: Root,
    rules: Option<Rules>,
    filter: Option<Filter>,
    recursive: bool,
    queue: VecDeque<String>,
    budget: Budget,
}

impl Inventory {
    pub fn open(
        opts: &Options,
        tree: Option<Arc<dyn DocumentTree>>,
        selected: Option<&str>,
    ) -> Result<Self> {
        let mut root = match tree {
            Some(tree) => Root::documents(opts, tree)?,
            None => Root::open(opts)?,
        };
        if let Some(name) = selected {
            root.select_file(name)?;
        }
        let exclude_git = opts.policy.map_or(opts.gitignore, |p| p.exclude_git);
        let filter = (opts.gitignore || exclude_git).then_some(Filter {
            read_rules: opts.gitignore,
            exclude_git,
            source: opts.policy.is_none_or(|p| p.source_is_host == opts.is_host),
            resolution: None,
        });
        let rules = if let Some(filter) = filter {
            Rules::at_root(&root.base, filter)?
        } else {
            None
        };
        let mut queue = VecDeque::new();
        if filter.is_none() || rules.is_some() {
            queue.push_back(String::new());
        }
        Ok(Self {
            root,
            rules,
            filter,
            recursive: true,
            queue,
            budget: Budget::default(),
        })
    }

    pub fn fingerprint(&self) -> Option<[u8; 32]> {
        self.rules.as_ref().map(|rules| rules.fingerprint(false))
    }

    /// Root includes the repository ancestors. Other directories store just
    /// their own rules, so their keys agree between startup and single-folder
    /// passes. A missing key represents an absent rule file.
    pub fn directory_rules(&self) -> impl Iterator<Item = (&str, [u8; 32])> {
        self.rules.iter().flat_map(|rules| {
            std::iter::once(("", rules.fingerprint(true))).chain(rules.local_files())
        })
    }

    /// Reopen one due directory, checking its ancestry with the current grant.
    /// No directory handle or Android cursor is kept across patrol intervals.
    pub fn only_directory(&mut self, parent: &str) -> Result<()> {
        self.recursive = false;
        if parent.is_empty() {
            return Ok(());
        }
        names::relative(parent)?;
        ensure!(self.root.selection.is_none(), "単独ファイルの選択範囲外");
        if self.queue.is_empty() {
            return Ok(());
        }
        self.queue.clear();
        if let Some(rules) = &mut self.rules {
            let mut dir = self.root.base.clone();
            let mut prefix = String::new();
            for name in parent.split('/') {
                rules.load(&dir, &dir.listing()?, Some(&prefix))?;
                prefix = names::join(&prefix, name);
                if rules.excludes(&prefix, true) {
                    return Ok(());
                }
                dir = dir.child(name)?;
            }
        }
        self.queue.push_back(parent.to_owned());
        Ok(())
    }

    /// Emit bounded chunks and yield between directories. Never infer deletion
    /// from a partial walk: only a successful end permits pruning unseen rows.
    pub fn walk(&mut self, mut emit: impl FnMut(&[Attribute]) -> Result<()>) -> Result<()> {
        let mut rows = Vec::with_capacity(512);
        while let Some(parent) = self.queue.pop_front() {
            let folder = self.root.directory(&parent)?;
            // SAF metadata includes the same validated name/type columns.
            // Resolve rules and enumerate children from a single provider query.
            let documents = match &*folder {
                Folder::Documents(d) => {
                    let rows = d.metadata_entries()?;
                    if let Some(rules) = &mut self.rules {
                        let present = rows
                            .iter()
                            .any(|(name, dir, _)| name == ".gitignore" && !dir);
                        rules.load_if_present(&folder, present, Some(&parent))?;
                    }
                    Some(rows)
                }
                Folder::Native(_) => {
                    if let Some(rules) = &mut self.rules {
                        rules.load(&folder, &folder.listing()?, Some(&parent))?;
                    }
                    None
                }
            };
            let mut add = |name: String,
                           directory: Option<bool>,
                           metadata: Option<(u64, i64, String)>|
             -> Result<()> {
                if names::is_stage(&name)
                    || self.root.selection.as_ref().is_some_and(|s| s != &name)
                {
                    return Ok(());
                }
                let path = names::join(&parent, &name);
                if self
                    .rules
                    .as_ref()
                    .is_some_and(|r| r.excludes(&path, directory == Some(true)))
                {
                    return Ok(());
                }
                let directory = directory.context("リンクや特殊ファイルは同期できない")?;
                self.budget.name(&path)?;
                if directory {
                    ensure!(self.root.selection.is_none(), "同名のフォルダーがある");
                    if self.recursive {
                        self.queue.push_back(path.clone());
                    }
                }
                let (size, mtime, identity) = match metadata {
                    Some((s, m, id)) => (Some(s), Some(m), Some(id)),
                    None => (None, None, None),
                };
                rows.push(Attribute {
                    path,
                    directory,
                    size,
                    mtime,
                    identity,
                });
                if rows.len() == 512 {
                    emit(&rows)?;
                    rows.clear();
                }
                Ok(())
            };
            match &*folder {
                Folder::Documents(_) => {
                    for (name, dir, md) in documents.unwrap() {
                        add(name, Some(dir), md)?;
                    }
                }
                Folder::Native(d) => {
                    for item in d.dir.entries()? {
                        let item = item?;
                        let name = item
                            .file_name()
                            .into_string()
                            .map_err(|_| anyhow::anyhow!("UTF-8 以外の名前"))?;
                        if names::is_stage(&name)
                            || self.root.selection.as_ref().is_some_and(|s| s != &name)
                        {
                            continue;
                        }
                        let ty = item.file_type()?;
                        // Avoid touching ignored subtrees, including inaccessible ones.
                        let path = names::join(&parent, &name);
                        if self
                            .rules
                            .as_ref()
                            .is_some_and(|r| r.excludes(&path, ty.is_dir()))
                        {
                            continue;
                        }
                        let md = d.dir.symlink_metadata(&name)?;
                        #[cfg(windows)]
                        {
                            use cap_std::fs::MetadataExt;
                            ensure!(
                                md.file_attributes() & 0x400 == 0,
                                "再解析ポイントは同期できない"
                            );
                        }
                        let kind = (md.is_dir() || md.is_file()).then(|| md.is_dir());
                        let attr = md
                            .modified()
                            .ok()
                            .and_then(|m| nanos(m.into_std()))
                            .map(|m| (md.len(), m, format!("{}:{}", md.dev(), md.ino())));
                        add(name, kind, attr)?;
                    }
                }
            }
        }
        if !rows.is_empty() {
            emit(&rows)?;
        }
        Ok(())
    }

    /// Audit one already indexed file. Recheck ancestor rules and validate the
    /// stored relative path before resolving any component.
    pub fn digest(
        &self,
        path: &str,
        mut yield_io: impl FnMut(usize) -> Result<()>,
    ) -> Result<Option<[u8; 32]>> {
        names::relative(path)?;
        ensure!(
            self.root.selection.as_ref().is_none_or(|name| name == path),
            "選択範囲外のファイル"
        );
        let mut dir = self.root.base.clone();
        let mut parent = String::new();
        let mut components = path.split('/').peekable();
        let mut rules = if let Some(filter) = self.filter {
            Rules::at_root(&dir, filter)?
        } else {
            None
        };
        if self.filter.is_some() && rules.is_none() {
            return Ok(None);
        }
        while let Some(name) = components.next() {
            let child = names::join(&parent, name);
            if let Some(filter) = &mut rules {
                filter.load(&dir, &dir.listing()?, Some(&parent))?;
                if filter.excludes(&child, components.peek().is_some()) {
                    return Ok(None);
                }
            }
            if components.peek().is_some() {
                dir = dir.child(name)?;
                parent = child;
                continue;
            }
            let mut file = dir.read_file(name)?;
            let before = file.metadata()?;
            let mut left = before.len();
            let mut buffer = vec![0; BLOCK.min(left as usize)];
            let mut h = blake3::Hasher::new();
            while left > 0 {
                let n = buffer.len().min(left as usize);
                file.read_exact(&mut buffer[..n])?;
                h.update(&buffer[..n]);
                left -= n as u64;
                yield_io(n)?;
            }
            let after = file.metadata()?;
            ensure!(
                before.len() == after.len() && before.modified().ok() == after.modified().ok(),
                "確認中に変更された"
            );
            return Ok(Some(*h.finalize().as_bytes()));
        }
        Ok(None)
    }
}
