//! Local evidence for an individual published copy. A path in a peer's
//! inventory never authorizes deleting a file.
use super::*;
use crate::{DocumentTree, Mode, check};
use std::{io::Read, sync::atomic::AtomicBool};

pub struct ReceiverFiles(Root);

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
        match &*dir {
            Folder::Documents(folder) => folder.remove_verified(name)?,
            #[cfg(windows)]
            Folder::Native(_) => dispose(&file.into_std())?,
            #[cfg(any(target_os = "android", target_os = "linux"))]
            Folder::Native(folder) => {
                use rustix::fs::{RenameFlags, renameat_with};
                let dir = &folder.dir;
                let held = format!("n2k-recovery-{:032x}.bak", fastrand::u128(..));
                renameat_with(dir, name, dir, held.as_str(), RenameFlags::NOREPLACE)?;
                let remove = || -> Result<()> {
                    ensure!(
                        &identity(&dir.symlink_metadata(&held)?)? == version,
                        "削除前にファイルが変更された"
                    );
                    dir.remove_file(&held)?;
                    Ok(())
                };
                if let Err(e) = remove() {
                    renameat_with(dir, held.as_str(), dir, name, RenameFlags::NOREPLACE)
                        .with_context(|| format!("旧ファイルを復元できない。{held} を確認"))?;
                    return Err(e);
                }
            }
            #[cfg(not(any(windows, target_os = "android", target_os = "linux")))]
            Folder::Native(_) => anyhow::bail!("この保存先では安全な削除ができない"),
        }
        Ok(true)
    }
}
