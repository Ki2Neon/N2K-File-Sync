//! Access to a single user-granted document tree. The URI is an opaque
//! identifier, never a filesystem path or a prefix for constructing child IDs.

use std::{collections::HashSet, fs, io::Seek, sync::Arc};

use anyhow::{Context, Result, ensure};
use cap_fs_ext::MetadataExt;
use cap_std::fs::File;

use crate::{
    Options,
    disk::{Folder, Root},
    manifest::{MAX_ENTRIES, MAX_NAMES},
    names,
};

// Optional (size, modified time in nanoseconds since the epoch, document ID).
// These are local cache hints only. Provider IDs never cross the sync wire.
type MetadataEntry = (String, bool, Option<(u64, i64, String)>);

/// Operations scoped to one document tree. All paths are relative, with
/// slash-separated components and "" for the root directory. Implementations
/// must resolve exact names **inside this grant** and reject links, ambiguous
/// document IDs, partial listings, and unavailable or revoked permissions.
pub trait DocumentTree: Send + Sync {
    /// Return direct children as (display name, is directory). Bound the
    /// provider query itself before allocating very large listings.
    fn entries(&self, parent: &str) -> Result<Vec<(String, bool)>>;
    /// Return an entry for every child, even when metadata is unavailable.
    /// Providers without stable file attributes must leave the hints absent.
    fn metadata_entries(&self, parent: &str) -> Result<Vec<MetadataEntry>> {
        Ok(self
            .entries(parent)?
            .into_iter()
            .map(|(name, directory)| (name, directory, None))
            .collect())
    }
    /// Check the live provider rather than a cached listing. Providers that
    /// cache child IDs must override this with a non-mutating query.
    fn has_gitignore(&self, parent: &str) -> Result<bool> {
        Ok(self
            .entries(parent)?
            .iter()
            .any(|(name, dir)| name == ".gitignore" && !dir))
    }
    /// Create an exact directory. Refuse a collision or an auto-renamed result.
    fn create_dir(&self, path: &str) -> Result<()>;
    /// Local identity of a newly created directory, stable as its children
    /// change. Return None if the provider cannot distinguish a replacement.
    fn directory_identity(&self, _path: &str) -> Result<Option<[u8; 32]>> {
        Ok(None)
    }
    /// Remove only the same, empty directory. The operation itself must
    /// reject nonempty directories, including children added after a listing.
    /// Some(false) invalidates the receipt, None keeps it for a later retry.
    fn remove_empty_directory(&self, _path: &str, _version: &[u8; 32]) -> Result<Option<bool>> {
        Ok(None)
    }
    /// Open a regular, seekable file at offset zero, with accurate metadata.
    fn open(&self, path: &str) -> Result<fs::File>;
    /// Remove the exact regular file checked by the immediately preceding
    /// open, or fail if its identity or version has changed. Never recursive.
    fn remove_verified(&self, _path: &str) -> Result<()> {
        anyhow::bail!("この保存先では安全な削除ができない")
    }
    /// Create a new empty temporary file in the given directory.
    fn stage(&self, parent: &str) -> Result<Box<dyn DocumentStage>>;
}

/// A single unpublished file. Clean it up on drop, including cancellation or
/// a failed publish, without removing a pre-existing destination.
pub trait DocumentStage {
    fn file(&mut self) -> &mut fs::File;
    /// Publish under this single exact filename in the same directory. If
    /// replace is false, return an io::Error of kind AlreadyExists on collision.
    /// Otherwise, replace only the existing file checked by the sync engine.
    fn persist(self: Box<Self>, name: &str, replace: bool) -> Result<()>;
}

impl Root {
    pub fn documents(options: &Options, tree: Arc<dyn DocumentTree>) -> Result<Self> {
        ensure!(!options.peer_id.is_empty(), "相手の識別子が必要");
        let uri = options.root.to_str().context("フォルダーの URI が不正")?;
        ensure!(
            uri.strip_prefix("content://")
                .and_then(|s| s.split_once('/'))
                .is_some_and(|(authority, path)| !authority.is_empty() && !path.is_empty())
                && !uri.chars().any(char::is_control),
            "選択したフォルダーの URI を確認"
        );
        Ok(Self {
            id: blake3::derive_key("io.n2k.sync document tree root v1", uri.as_bytes()),
            selection: None,
            base: Arc::new(Folder::Documents(DocumentFolder::root(tree))),
        })
    }
}

/// Check a destination filename as in [`crate::validate_destination_file`],
/// resolving only the direct child of the granted document tree.
pub fn validate_document_file(tree: Arc<dyn DocumentTree>, name: &str) -> Result<()> {
    Folder::Documents(DocumentFolder::root(tree)).validate_destination(name)
}

pub struct DocumentFolder {
    tree: Arc<dyn DocumentTree>,
    parent: String,
}

impl DocumentFolder {
    fn root(tree: Arc<dyn DocumentTree>) -> Self {
        Self {
            tree,
            parent: String::new(),
        }
    }

    pub fn child(&self, name: &str) -> Self {
        Self {
            tree: self.tree.clone(),
            parent: names::join(&self.parent, name),
        }
    }

    pub fn entries(&self) -> Result<Vec<(String, bool)>> {
        let entries = self.tree.entries(&self.parent)?;
        Self::check_names(entries.iter().map(|(name, _)| name))?;
        Ok(entries)
    }

    pub fn metadata_entries(&self) -> Result<Vec<MetadataEntry>> {
        let entries = self.tree.metadata_entries(&self.parent)?;
        Self::check_names(entries.iter().map(|(name, _, _)| name))?;
        Ok(entries)
    }

    fn check_names<'a>(entries: impl ExactSizeIterator<Item = &'a String>) -> Result<()> {
        ensure!(entries.len() <= MAX_ENTRIES, "ファイル一覧の上限を超えた");
        // Display names are provider data. Reject ambiguities and strings
        // that would form multiple path components before resolving a child.
        let mut names = HashSet::with_capacity(entries.len());
        let mut bytes = 0;
        for name in entries {
            bytes += name.len();
            ensure!(bytes <= MAX_NAMES, "ファイル一覧の上限を超えた");
            ensure!(
                !matches!(name.as_str(), "" | "." | "..") && !name.contains('/'),
                "フォルダー直下の名前が不正 {name:?}"
            );
            ensure!(names.insert(name), "同じ名前の項目が複数ある {name}");
        }
        Ok(())
    }

    pub fn has_gitignore(&self) -> Result<bool> {
        self.tree.has_gitignore(&self.parent)
    }

    pub fn selected(entries: &[(String, bool)], name: &str) -> Result<bool> {
        let key = names::key(name);
        let mut found = false;
        for (entry, dir) in entries {
            if names::key(entry) == key {
                ensure!(
                    !found && entry == name,
                    "同じ名前と解釈される項目がある {name}"
                );
                ensure!(!*dir, "同名のフォルダーがある {name}");
                found = true;
            }
        }
        Ok(found)
    }

    pub fn create_dir(&self, name: &str) -> Result<()> {
        self.tree.create_dir(&names::join(&self.parent, name))
    }

    pub fn directory_identity(&self, name: &str) -> Result<Option<[u8; 32]>> {
        self.tree
            .directory_identity(&names::join(&self.parent, name))
    }

    pub fn remove_empty_directory(&self, name: &str, version: &[u8; 32]) -> Result<Option<bool>> {
        self.tree
            .remove_empty_directory(&names::join(&self.parent, name), version)
    }

    pub fn read_file(&self, name: &str) -> Result<File> {
        let mut file = self.tree.open(&names::join(&self.parent, name))?;
        ensure!(file.stream_position()? == 0, "ファイルの先頭を開けない");
        Ok(File::from_std(file))
    }

    pub fn remove_verified(&self, name: &str) -> Result<()> {
        self.tree.remove_verified(&names::join(&self.parent, name))
    }

    pub fn stage(&self) -> Result<Box<dyn DocumentStage>> {
        let mut stage = self.tree.stage(&self.parent)?;
        let file = stage.file();
        let md = cap_std::fs::Metadata::from_file(file)?;
        ensure!(
            md.is_file() && md.nlink() == 1 && md.len() == 0 && file.stream_position()? == 0,
            "空の一時ファイルが必要"
        );
        Ok(stage)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Provider(Vec<(String, bool)>);

    impl DocumentTree for Provider {
        fn entries(&self, parent: &str) -> Result<Vec<(String, bool)>> {
            assert_eq!(parent, "nested");
            Ok(self.0.clone())
        }

        fn create_dir(&self, _: &str) -> Result<()> {
            unreachable!()
        }

        fn open(&self, _: &str) -> Result<fs::File> {
            unreachable!()
        }

        fn stage(&self, _: &str) -> Result<Box<dyn DocumentStage>> {
            unreachable!()
        }
    }

    #[test]
    fn unsupported_provider_keeps_even_an_empty_directory() -> Result<()> {
        let folder = DocumentFolder::root(Arc::new(Provider(vec![]))).child("nested");
        assert_eq!(folder.directory_identity("child")?, None);
        assert_eq!(folder.remove_empty_directory("child", &[0; 32])?, None);
        Ok(())
    }

    #[test]
    fn missing_attributes_preserve_children_and_listing_checks() {
        let folder = |rows| DocumentFolder {
            tree: Arc::new(Provider(rows)),
            parent: "nested".into(),
        };
        let valid = folder(vec![("notes".into(), true), ("a.md".into(), false)]);
        assert_eq!(
            valid.metadata_entries().unwrap(),
            [("notes".into(), true, None), ("a.md".into(), false, None)]
        );
        for rows in [
            vec![("a.md".into(), true), ("a.md".into(), false)],
            vec![("x/y".into(), false)],
            vec![("..".into(), true)],
        ] {
            let invalid = folder(rows);
            assert!(invalid.entries().is_err());
            assert!(invalid.metadata_entries().is_err());
        }
    }
}
