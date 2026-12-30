//! Private state in an OS-provided, trusted parent directory.
//! Inspect opened handles, never a path that is opened again after validation.

use std::{
    fs::{DirBuilder, File},
    io::ErrorKind,
    path::Path,
};

use anyhow::{Context, Result, ensure};
use tempfile::NamedTempFile;

#[cfg(windows)]
mod windows;

/// Keep the directory handle open while accessing an identity or settings.
pub struct StateDir<'a> {
    path: &'a Path,
    _dir: File,
}

impl<'a> StateDir<'a> {
    pub fn open(path: &'a Path) -> Result<Self> {
        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.recursive(true).create(path)?;
        #[cfg(unix)]
        let dir = {
            use rustix::fs::{Mode, OFlags, open};
            File::from(open(
                path,
                OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::RDONLY | OFlags::CLOEXEC,
                Mode::empty(),
            )?)
        };
        #[cfg(windows)]
        let dir = windows::open(path, true, false)?;
        check(&dir, true, false)?;
        Ok(Self { path, _dir: dir })
    }

    fn file(&self, name: &str, lock: bool) -> Result<Option<File>> {
        #[cfg(unix)]
        let opened = {
            use rustix::fs::{Mode, OFlags, openat};
            let flags = if lock {
                OFlags::RDWR | OFlags::CREATE
            } else {
                OFlags::RDONLY
            };
            // A FIFO must not hang the process before the file type is checked.
            openat(
                &self._dir,
                name,
                flags | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
                Mode::RUSR | Mode::WUSR,
            )
            .map(File::from)
            .map_err(std::io::Error::from)
        };
        #[cfg(windows)]
        let opened = windows::open(&self.path.join(name), false, lock);
        let file = match opened {
            Err(e) if !lock && e.kind() == ErrorKind::NotFound => return Ok(None),
            other => other?,
        };
        check(&file, false, lock)?;
        Ok(Some(file))
    }

    pub fn instance_lock(&self) -> Result<File> {
        self.file("instance.lock", true)?
            .context("ロックファイルを開けない")
    }

    pub fn settings(&self) -> Result<Option<File>> {
        self.file("settings.json", false)
            .context("設定ファイルを開けない")
    }

    pub(crate) fn key(&self) -> Result<Option<File>> {
        self.file(super::identity::KEY_FILE, false)
            .context("端末鍵を開けない")
    }

    /// Validate inherited permissions before any secret is written.
    pub fn temporary(&self) -> Result<NamedTempFile> {
        let file = NamedTempFile::new_in(self.path)?;
        check(file.as_file(), false, false)?;
        Ok(file)
    }
}

fn check(handle: &File, directory: bool, _lock: bool) -> Result<()> {
    let metadata = handle.metadata()?;
    ensure!(
        if directory {
            metadata.is_dir()
        } else {
            metadata.is_file()
        },
        "設定の保存場所またはファイルの種類が不正"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            metadata.uid() == rustix::process::geteuid().as_raw(),
            "設定の所有者が異なる"
        );
        if directory {
            ensure!(
                metadata.mode() & 0o022 == 0,
                "設定の保存場所に他のユーザーが書き込める"
            );
        } else {
            ensure!(
                metadata.nlink() == 1,
                "設定ファイルが複数箇所にリンクされている"
            );
            // Pre-upgrade lock files contain no secrets and may be readable.
            let forbidden = if _lock { 0o022 } else { 0o077 };
            ensure!(
                metadata.mode() & forbidden == 0,
                "設定ファイルのアクセス権が広すぎる"
            );
        }
    }
    #[cfg(windows)]
    windows::check(handle, directory)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn linked_files_cannot_become_keys_settings_or_locks() -> Result<()> {
        let root = tempdir()?;
        let path = root.path().join("state");
        let dir = StateDir::open(&path)?;
        let original = root.path().join("original");
        let file = dir.temporary()?;
        file.persist(&original)?;
        // Android's adb shell cannot create hard links in /data/local/tmp.
        #[cfg(not(target_os = "android"))]
        use std::fs::hard_link as link;
        #[cfg(target_os = "android")]
        use std::os::unix::fs::symlink as link;
        link(&original, path.join(crate::identity::KEY_FILE))?;
        link(&original, path.join("settings.json"))?;
        link(&original, path.join("instance.lock"))?;
        assert!(dir.key().is_err());
        assert!(dir.settings().is_err());
        assert!(dir.instance_lock().is_err());
        assert!(fs::read(original)?.is_empty());
        Ok(())
    }

    #[test]
    fn never_follow_redirects_to_another_state_directory() -> Result<()> {
        let root = tempdir()?;
        let path = root.path().join("state");
        let link = root.path().join("alias");
        fs::create_dir(&path)?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&path, &link)?;
        #[cfg(windows)]
        if let Err(e) = std::os::windows::fs::symlink_dir(&path, &link) {
            // Developer mode or SeCreateSymbolicLinkPrivilege is required.
            if e.raw_os_error() == Some(1314) {
                return Ok(());
            }
            return Err(e.into());
        }
        assert!(StateDir::open(&link).is_err());
        assert_eq!(fs::read_dir(path)?.count(), 0);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn reject_writable_directory_and_symlinks_and_exposed_keys() -> Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let root = tempdir()?;
        let path = root.path().join("state");
        let dir = StateDir::open(&path)?;
        let target = root.path().join("target");
        dir.temporary()?.persist(&target)?;
        symlink(&target, path.join("settings.json"))?;
        assert!(dir.settings().is_err());
        let key = path.join(crate::identity::KEY_FILE);
        dir.temporary()?.persist(&key)?;
        fs::set_permissions(&key, fs::Permissions::from_mode(0o640))?;
        assert!(dir.key().is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o770))?;
        assert!(StateDir::open(&path).is_err());
        Ok(())
    }
}
