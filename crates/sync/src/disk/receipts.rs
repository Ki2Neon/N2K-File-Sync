//! Local evidence for an individual published copy. A path in a peer's
//! inventory never authorizes deleting a file.
use super::*;
use crate::{DocumentTree, Mode, check};
use std::{io::Read, sync::atomic::AtomicBool};

pub struct ReceiverFiles(pub(crate) Root);

// Neither the modification time nor the link count survives changing children.
// Always obtain this metadata from an open handle for the Windows file index.
fn directory_identity(md: &cap_std::fs::Metadata) -> Option<Digest> {
    if !md.is_dir() || md.ino() == 0 {
        return None;
    }
    #[cfg(windows)]
    {
        use cap_std::fs::MetadataExt;
        if md.file_attributes() & 0x400 != 0 {
            return None;
        }
    }
    let mut h = blake3::Hasher::new_derive_key("io.n2k.sync receiver directory v1");
    h.update(&md.dev().to_le_bytes());
    h.update(&md.ino().to_le_bytes());
    if let Ok(created) = md.created() {
        let age = created
            .into_std()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?;
        h.update(&age.as_nanos().to_le_bytes());
    }
    Some(h.finalize().into())
}

pub(super) fn directory_identity_at(dir: &Dir, name: &str) -> Result<Option<Digest>> {
    let child = dir.open_dir_nofollow(name)?;
    Ok(directory_identity(&child.dir_metadata()?))
}

fn directory_error(err: anyhow::Error) -> Result<Option<bool>> {
    use io::ErrorKind;
    let Some(e) = err.downcast_ref::<io::Error>() else {
        return Err(err);
    };
    match e.kind() {
        ErrorKind::NotFound | ErrorKind::NotADirectory => Ok(Some(false)),
        ErrorKind::DirectoryNotEmpty
        | ErrorKind::PermissionDenied
        | ErrorKind::ReadOnlyFilesystem
        | ErrorKind::ResourceBusy
        | ErrorKind::Unsupported => Ok(None),
        #[cfg(windows)]
        // Sharing or lock violation.
        _ if matches!(e.raw_os_error(), Some(32 | 33)) => Ok(None),
        _ => Err(err),
    }
}

fn remove_native_directory(
    dir: &Dir,
    name: &str,
    version: &Digest,
    cancel: &AtomicBool,
    #[cfg(windows)] dispose: impl FnOnce(&fs::File) -> Result<()>,
) -> Result<Option<bool>> {
    #[cfg(windows)]
    let child = {
        // GENERIC_READ | DELETE, FILE_FLAG_BACKUP_SEMANTICS and
        // FILE_FLAG_OPEN_REPARSE_POINT. Never reopen by name to delete.
        let mut options = OpenOptions::new();
        options
            .read(true)
            .access_mode(0x8001_0000)
            .share_mode(1)
            .custom_flags(0x0220_0000)
            .follow(FollowSymlinks::No);
        Dir::from_std_file(dir.open_with(name, &options)?.into_std())
    };
    #[cfg(not(windows))]
    let child = dir.open_dir_nofollow(name)?;
    if directory_identity(&child.dir_metadata()?).as_ref() != Some(version) {
        return Ok(Some(false));
    }
    // The live directory includes ignored, hidden and local-only entries.
    if child.entries()?.next().transpose()?.is_some() {
        return Ok(None);
    }
    check(cancel)?;
    #[cfg(windows)]
    {
        dispose(&child.into_std_file())?;
        Ok(Some(true))
    }
    #[cfg(any(target_os = "android", target_os = "linux", target_vendor = "apple"))]
    {
        use rustix::{
            fs::{RenameFlags, renameat_with},
            io::Errno,
        };
        // rmdir takes a name. Isolate it first, then verify the object again
        // in case the original name was replaced after we opened it.
        let held = format!("n2k-recovery-{:032x}.bak", fastrand::u128(..));
        // On Darwin rustix maps NOREPLACE to renameatx_np(RENAME_EXCL).
        // Use the same exclusion on rollback to preserve a concurrent replacement.
        let rename =
            |from: &str, to: &str| renameat_with(dir, from, dir, to, RenameFlags::NOREPLACE);
        match rename(name, &held) {
            Ok(()) => {}
            #[cfg(target_vendor = "apple")]
            Err(Errno::NOSYS | Errno::INVAL | Errno::OPNOTSUPP) => return Ok(None),
            #[cfg(not(target_vendor = "apple"))]
            Err(Errno::NOSYS | Errno::INVAL | Errno::OPNOTSUPP) => {
                // Android shared storage can reject RENAME_NOREPLACE. Never
                // use an overwriting rename or a recursive provider delete.
                // Hold the original inode, verify its name in the same parent
                // immediately before rmdir, and let the kernel enforce emptiness.
                use rustix::fs::{AtFlags, fstat, statat, unlinkat};
                let held = fstat(&child).map_err(io::Error::from)?;
                check(cancel)?;
                let live = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW).map_err(io::Error::from)?;
                if (held.st_dev, held.st_ino) != (live.st_dev, live.st_ino) {
                    return Ok(Some(false));
                }
                unlinkat(dir, name, AtFlags::REMOVEDIR).map_err(io::Error::from)?;
                return Ok(Some(true));
            }
            Err(e) => return Err(io::Error::from(e).into()),
        }
        let remove = || -> Result<Option<bool>> {
            if directory_identity_at(dir, &held)?.as_ref() != Some(version) {
                return Ok(Some(false));
            }
            check(cancel)?;
            dir.remove_dir(&held)?;
            Ok(Some(true))
        };
        let result = remove();
        if !matches!(result, Ok(Some(true)))
            && let Err(e) = rename(&held, name)
        {
            anyhow::bail!("フォルダーを復元できない。{held} を確認 ({e})");
        }
        result
    }
    #[cfg(not(any(
        windows,
        target_os = "android",
        target_os = "linux",
        target_vendor = "apple"
    )))]
    Ok(None)
}

pub(crate) fn identity(md: &cap_std::fs::Metadata) -> Result<Digest> {
    ensure!(
        md.is_file() && md.nlink() == 1,
        "通常ファイル以外は削除できない"
    );
    #[cfg(windows)]
    {
        use cap_std::fs::MetadataExt;
        ensure!(
            md.file_attributes() & 0x400 == 0,
            "再解析ポイントは削除できない"
        );
    }
    let mut h = blake3::Hasher::new();
    h.update(&md.dev().to_le_bytes());
    h.update(&md.ino().to_le_bytes());
    h.update(&md.len().to_le_bytes());
    let modified = md
        .modified()?
        .into_std()
        .duration_since(std::time::UNIX_EPOCH)?;
    h.update(&modified.as_nanos().to_le_bytes());
    Ok(h.finalize().into())
}

impl ReceiverFiles {
    pub fn open(options: &Options, tree: Option<Arc<dyn DocumentTree>>) -> Result<Self> {
        ensure!(
            matches!(
                (options.mode, options.is_host),
                (Mode::HostToGuest, false) | (Mode::GuestToHost, true)
            ),
            "受信専用のフォルダーが必要"
        );
        let root = match tree {
            Some(tree) => Root::documents(options, tree)?,
            None => Root::open(options)?,
        };
        ensure!(root.selection.is_none(), "フォルダーが必要");
        Ok(Self(root))
    }

    /// Remove one verified empty directory, never the root or its contents.
    /// Some(false) means a stale receipt. None means retain it for a retry.
    pub fn remove_empty_directory(
        &self,
        path: &str,
        version: &Digest,
        cancel: &AtomicBool,
        #[cfg(windows)] dispose: impl FnOnce(&fs::File) -> Result<()>,
    ) -> Result<Option<bool>> {
        check(cancel)?;
        names::relative(path)?;
        let (parent, name) = match self.0.parent(path) {
            Ok(parts) => parts,
            Err(e) => return directory_error(e),
        };
        check(cancel)?;
        match &*parent {
            Folder::Native(folder) => remove_native_directory(
                &folder.dir,
                name,
                version,
                cancel,
                #[cfg(windows)]
                dispose,
            ),
            Folder::Documents(folder) => folder.remove_empty_directory(name, version),
        }
        .or_else(directory_error)
    }

    /// The Android provider resolves and validates the granted parent.
    #[cfg(target_os = "android")]
    pub fn directory_identity_at(parent: &fs::File, name: &str) -> Result<Option<Digest>> {
        names::component(name)?;
        directory_identity_at(&Dir::from_std_file(parent.try_clone()?), name)
    }

    #[cfg(target_os = "android")]
    pub fn remove_empty_directory_at(
        parent: &fs::File,
        name: &str,
        version: &Digest,
    ) -> Result<Option<bool>> {
        names::component(name)?;
        remove_native_directory(
            &Dir::from_std_file(parent.try_clone()?),
            name,
            version,
            &AtomicBool::new(false),
        )
        .or_else(directory_error)
    }

    /// Verify the local receipt, including file contents. On Windows the app
    /// supplies the small OS-specific disposition call for this exact handle.
    pub fn remove_if_unchanged(
        &self,
        path: &str,
        version: &Digest,
        digest: &Digest,
        cancel: &AtomicBool,
        #[cfg(windows)] dispose: impl FnOnce(&fs::File) -> Result<()>,
    ) -> Result<bool> {
        self.remove_checked(
            path,
            version,
            digest,
            cancel,
            || Ok(()),
            #[cfg(windows)]
            dispose,
        )
    }

    pub(crate) fn remove_checked<G>(
        &self,
        path: &str,
        version: &Digest,
        digest: &Digest,
        cancel: &AtomicBool,
        authorize: impl FnOnce() -> Result<G>,
        #[cfg(windows)] dispose: impl FnOnce(&fs::File) -> Result<()>,
    ) -> Result<bool> {
        check(cancel)?;
        names::relative(path)?;
        let (dir, name) = self.0.parent(path)?;
        if names::is_stage(name)
            || name.contains(" (n2k-conflict-")
            || name.starts_with("n2k-recovery-")
        {
            return Ok(false);
        }
        let mut file = match &*dir {
            #[cfg(windows)]
            Folder::Native(folder) => {
                // GENERIC_READ | DELETE, and exclude concurrent writers and
                // renames until the verification and disposition are done.
                let mut options = OpenOptions::new();
                options
                    .read(true)
                    .access_mode(0x8001_0000)
                    .share_mode(1)
                    .follow(FollowSymlinks::No);
                folder.dir.open_with(name, &options)?
            }
            #[cfg(not(windows))]
            Folder::Native(_) => dir.read_file(name)?,
            Folder::Documents(_) => dir.read_file(name)?,
        };
        if &identity(&file.metadata()?)? != version {
            return Ok(false);
        }
        let mut hasher = blake3::Hasher::new();
        let mut buf = vec![0; crate::BUFFER];
        loop {
            check(cancel)?;
            let len = file.read(&mut buf)?;
            if len == 0 {
                break;
            }
            hasher.update(&buf[..len]);
        }
        if hasher.finalize().as_bytes() != digest || &identity(&file.metadata()?)? != version {
            return Ok(false);
        }
        check(cancel)?;
        let _guard = authorize()?;
        match &*dir {
            Folder::Documents(folder) => folder.remove_verified(name)?,
            #[cfg(windows)]
            Folder::Native(_) => dispose(&file.into_std())?,
            #[cfg(any(target_os = "android", target_os = "linux", target_vendor = "apple"))]
            Folder::Native(folder) => {
                use rustix::fs::{RenameFlags, renameat_with};
                let dir = &folder.dir;
                let rename = |from: &str, to: &str| -> Result<()> {
                    #[cfg(target_os = "android")]
                    use rustix::io::Errno;
                    match renameat_with(dir, from, dir, to, RenameFlags::NOREPLACE) {
                        Ok(()) => Ok(()),
                        // Android FUSE may not implement RENAME_NOREPLACE.
                        // Claim a fresh name exactly as for staged writes,
                        // also when restoring a failed removal.
                        #[cfg(target_os = "android")]
                        Err(Errno::NOSYS | Errno::INVAL | Errno::OPNOTSUPP) => {
                            publish_reserved(dir, from, to)
                        }
                        Err(err) => Err(io::Error::from(err).into()),
                    }
                };
                let held = format!("n2k-recovery-{:032x}.bak", fastrand::u128(..));
                rename(name, &held)?;
                let remove = || -> Result<()> {
                    check(cancel)?;
                    ensure!(
                        &identity(&dir.symlink_metadata(&held)?)? == version,
                        "削除前にファイルが変更された"
                    );
                    dir.remove_file(&held)?;
                    Ok(())
                };
                if let Err(e) = remove() {
                    rename(&held, name)
                        .with_context(|| format!("旧ファイルを復元できない。{held} を確認"))?;
                    return Err(e);
                }
            }
            #[cfg(not(any(
                windows,
                target_os = "android",
                target_os = "linux",
                target_vendor = "apple"
            )))]
            Folder::Native(_) => anyhow::bail!("この保存先では安全な削除ができない"),
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receiver(path: &Path) -> Result<ReceiverFiles> {
        Ok(ReceiverFiles(Root {
            base: Arc::new(Folder::native(path)?),
            id: [0; 32],
            selection: None,
        }))
    }

    #[test]
    fn directory_receipt_survives_children_but_never_allows_recursive_removal() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let files = receiver(tmp.path())?;
        let folder = tmp.path().join("album");
        fs::create_dir(&folder)?;
        let id = files.0.base.directory_identity("album")?.unwrap();
        let cancel = AtomicBool::new(false);
        for name in ["hidden", ".gitignore"] {
            let item = folder.join(name);
            fs::write(&item, "local")?;
            assert_eq!(files.0.base.directory_identity("album")?, Some(id));
            assert_eq!(
                files.remove_empty_directory(
                    "album",
                    &id,
                    &cancel,
                    #[cfg(windows)]
                    |_| panic!("nonempty directory offered for deletion"),
                )?,
                None
            );
            assert_eq!(fs::read(&item)?, b"local");
            fs::remove_file(item)?;
        }
        #[cfg(windows)]
        {
            let mut attempted = false;
            let outcome = files.remove_empty_directory("album", &id, &cancel, |handle| {
                attempted = true;
                assert!(handle.metadata()?.is_dir());
                Err(io::Error::from(io::ErrorKind::DirectoryNotEmpty).into())
            })?;
            assert!(attempted && outcome.is_none() && folder.exists());
        }
        #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
        {
            assert_eq!(
                files.remove_empty_directory("album", &id, &cancel)?,
                Some(true)
            );
            assert!(!folder.exists());
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    #[test]
    fn isolated_removal_restores_on_cancellation_and_never_deletes_a_replacement() -> Result<()> {
        use std::sync::atomic::Ordering;
        let tmp = tempfile::tempdir()?;
        let files = receiver(tmp.path())?;
        let name = "photo";
        let path = tmp.path().join(name);
        fs::write(&path, b"received")?;
        let digest = blake3::hash(b"received").into();
        let version = identity(&files.0.base.read_file(name)?.metadata()?)?;
        let cancel = AtomicBool::new(false);
        assert!(
            files
                .remove_checked(name, &version, &digest, &cancel, || {
                    cancel.store(true, Ordering::Relaxed);
                    Ok(())
                })
                .is_err()
        );
        assert_eq!(fs::read(&path)?, b"received");
        cancel.store(false, Ordering::Relaxed);
        let previous = tmp.path().join("previous");
        assert!(
            files
                .remove_checked(name, &version, &digest, &cancel, || {
                    fs::rename(&path, &previous)?;
                    fs::write(&path, b"replacement")?;
                    Ok(())
                })
                .is_err()
        );
        assert_eq!(fs::read(&path)?, b"replacement");
        assert_eq!(fs::read(&previous)?, b"received");
        assert_eq!(fs::read_dir(tmp.path())?.count(), 2);
        assert!(files.remove_if_unchanged("previous", &version, &digest, &cancel)?);
        assert!(!previous.exists());
        Ok(())
    }

    #[test]
    fn directory_receipt_rejects_replacements_links_and_escape() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let files = receiver(tmp.path())?;
        let folder = tmp.path().join("album");
        let previous = tmp.path().join("previous");
        fs::create_dir(&folder)?;
        let id = files.0.base.directory_identity("album")?.unwrap();
        let remove = |name, stop| {
            files.remove_empty_directory(
                name,
                &id,
                &AtomicBool::new(stop),
                #[cfg(windows)]
                |_| panic!("unchecked directory offered for deletion"),
            )
        };
        assert!(remove("", false).is_err());
        assert!(remove("../album", false).is_err());
        assert!(remove("album", true).is_err());
        fs::rename(&folder, &previous)?;
        assert_eq!(remove("album", false)?, Some(false));
        fs::create_dir(&folder)?;
        assert_eq!(remove("album", false)?, Some(false));
        fs::remove_dir(&folder)?;
        #[cfg(windows)]
        junction::create(&previous, &folder)?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&previous, &folder)?;
        assert!(!matches!(remove("album", false), Ok(Some(true))));
        assert!(previous.is_dir() && folder.is_dir());
        Ok(())
    }
}
