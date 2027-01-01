//! Rooted storage access. Native directories resolve each path component
//! through an open handle. Document folders stay within a provider grant.

use std::{fs, io, path::Path, sync::Arc};

use anyhow::{Context, Result, ensure};
use cap_fs_ext::{DirExt, FollowSymlinks, MetadataExt, OpenOptionsFollowExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, File, OpenOptions, OpenOptionsExt},
};

use crate::{Digest, DocumentStage, Options, documents::DocumentFolder, names};

#[derive(Clone)]
pub struct Root {
    pub id: Digest,
    pub selection: Option<String>,
    pub base: Arc<Folder>,
}

mod receipts;
pub use receipts::ReceiverFiles;
pub(crate) use receipts::identity;

/// Conservative collision checks on platforms that commonly fold case and
/// Unicode normalization. Never use a comparison key to actually open a path.
pub fn contains_path(parent: &Path, child: &Path) -> bool {
    #[cfg(any(windows, target_vendor = "apple"))]
    {
        let mut parts = child.components();
        parent.components().all(|p| {
            parts.next().is_some_and(|c| {
                names::key(&p.as_os_str().to_string_lossy())
                    == names::key(&c.as_os_str().to_string_lossy())
            })
        })
    }
    #[cfg(not(any(windows, target_vendor = "apple")))]
    child.starts_with(parent)
}

#[cfg(all(test, any(windows, target_vendor = "apple")))]
#[test]
fn state_path_rejects_folded_and_normalized_aliases() {
    let parent = Path::new("Data/Café/N2K");
    assert!(contains_path(
        parent,
        Path::new("data/Cafe\u{301}/n2k/state")
    ));
    assert!(!contains_path(
        parent,
        Path::new("data/Café/N2K-copy/state")
    ));
}

fn root_metadata(path: &Path) -> Result<fs::Metadata> {
    let md =
        fs::symlink_metadata(path).context("選択したファイルまたはフォルダーが見つからない")?;
    ensure!(
        md.is_dir() || md.is_file(),
        "リンクや特殊ファイルは選択できない"
    );
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            md.file_attributes() & 0x400 == 0,
            "再解析ポイントは選択できない"
        );
    }
    Ok(md)
}

/// Check a single filename in an existing native destination directory before
/// saving the selection. Accept a missing child or an exact, readable regular
/// file. This does not write anything or replace checks at synchronization time.
pub fn validate_destination_file(root: &Path, name: &str) -> Result<()> {
    ensure!(
        root_metadata(root)?.is_dir(),
        "保存先のフォルダーを選択する"
    );
    Folder::native(root)?.validate_destination(name)
}

impl Root {
    pub fn open(options: &Options) -> Result<Self> {
        ensure!(!options.peer_id.is_empty(), "相手の識別子が必要");
        let md = root_metadata(&options.root)?;
        let canonical = options.root.canonicalize()?;
        fs::create_dir_all(&options.state_dir)?;
        let state = options.state_dir.canonicalize()?;
        ensure!(
            !contains_path(&canonical, &state) && !contains_path(&state, &canonical),
            "アプリの管理領域と重なるファイルやフォルダーは同期できない"
        );
        let (path, selection) = if md.is_file() {
            let name = canonical
                .file_name()
                .and_then(|n| n.to_str())
                .context("UTF-8 のファイル名が必要")?;
            names::component(name)?;
            (
                canonical.parent().context("親フォルダーがない")?,
                Some(name.to_owned()),
            )
        } else {
            (canonical.as_path(), None)
        };
        Ok(Self {
            id: *blake3::hash(canonical.as_os_str().as_encoded_bytes()).as_bytes(),
            selection,
            base: Arc::new(Folder::native(path)?),
        })
    }

    /// Apply the saved filename before exchanging roots or scanning either side.
    pub fn select_file(&mut self, name: &str) -> Result<()> {
        names::component(name)?;
        if let Some(existing) = &self.selection {
            ensure!(existing == name, "選択したファイル名が一致しない");
            return Ok(());
        }
        // A folder, and each single-file selection within it, need independent
        // histories. Otherwise switching selections can discard a baseline.
        let mut key = blake3::Hasher::new_derive_key("io.n2k.sync selected child v1");
        key.update(&self.id).update(name.as_bytes());
        self.id = *key.finalize().as_bytes();
        self.selection = Some(name.to_owned());
        Ok(())
    }

    pub fn parent<'a>(&self, path: &'a str) -> Result<(Arc<Folder>, &'a str)> {
        let (parent, name) = names::split(path);
        Ok((self.directory(parent)?, name))
    }

    pub fn directory(&self, parent: &str) -> Result<Arc<Folder>> {
        let mut dir = self.base.clone();
        if !parent.is_empty() {
            for component in parent.split('/') {
                dir = dir.child(component)?;
            }
        }
        Ok(dir)
    }
}

pub enum Folder {
    Native(NativeFolder),
    Documents(DocumentFolder),
}

pub struct NativeFolder {
    pub(crate) dir: Dir,
    // cap-std holds Windows directories without FILE_SHARE_DELETE. Keep the
    // handle alive while persisting a tempfile in this same directory. The
    // canonical path also locates a containing Git repository.
    path: std::path::PathBuf,
}

/// Native entries are streamed. On Android reuse the same provider query
/// to locate .gitignore and enumerate ordinary files in a directory.
pub enum Listing<'a> {
    Native(&'a NativeFolder),
    Documents(Vec<(String, bool)>),
}

impl Listing<'_> {
    pub fn has_rules(&self) -> Result<bool> {
        match self {
            Self::Native(folder) => match folder.dir.symlink_metadata(".gitignore") {
                Ok(md) => Ok(!md.is_dir()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(e.into()),
            },
            Self::Documents(entries) => Ok(entries
                .iter()
                .any(|(name, dir)| name == ".gitignore" && !dir)),
        }
    }

    // None denotes a link or unsupported entry. Only the filter may skip it,
    // before following any component or opening a file.
    pub fn visit(self, mut visit: impl FnMut(String, Option<bool>) -> Result<()>) -> Result<()> {
        match self {
            Self::Native(folder) => {
                for entry in folder.dir.entries()? {
                    let entry = entry?;
                    let name = entry
                        .file_name()
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("UTF-8 以外のファイル名を検出"))?;
                    let ty = entry.file_type()?;
                    visit(name, (ty.is_dir() || ty.is_file()).then(|| ty.is_dir()))?;
                }
            }
            Self::Documents(entries) => {
                for (name, directory) in entries {
                    visit(name, Some(directory))?;
                }
            }
        }
        Ok(())
    }
}

impl Folder {
    pub fn native(path: &Path) -> Result<Self> {
        Ok(Self::Native(NativeFolder {
            dir: Dir::open_ambient_dir(path, ambient_authority())?,
            path: path.to_owned(),
        }))
    }

    pub fn native_path(&self) -> Option<&Path> {
        match self {
            Self::Native(folder) => Some(&folder.path),
            Self::Documents(_) => None,
        }
    }

    pub fn listing(&self) -> Result<Listing<'_>> {
        Ok(match self {
            Self::Native(folder) => Listing::Native(folder),
            Self::Documents(folder) => Listing::Documents(folder.entries()?),
        })
    }

    pub fn validate_destination(&self, name: &str) -> Result<()> {
        names::component(name)?;
        if self.listing()?.selected(name)? {
            // Check the opened file too, e.g. for hard links or a provider
            // entry which disappeared after the listing.
            self.read_file(name)?;
        }
        Ok(())
    }

    /// Check for a newly created rule file without rebuilding the whole listing.
    pub fn has_gitignore(&self) -> Result<bool> {
        match self {
            Self::Native(folder) => Listing::Native(folder).has_rules(),
            Self::Documents(folder) => folder.has_gitignore(),
        }
    }

    pub fn child(&self, name: &str) -> Result<Arc<Self>> {
        let folder = match self {
            Self::Documents(folder) => return Ok(Arc::new(Self::Documents(folder.child(name)))),
            Self::Native(folder) => folder,
        };
        let dir = folder.dir.open_dir_nofollow(name)?;
        #[cfg(windows)]
        {
            use cap_std::fs::MetadataExt;
            ensure!(
                dir.dir_metadata()?.file_attributes() & 0x400 == 0,
                "再解析ポイントは同期できない"
            );
        }
        Ok(Arc::new(Self::Native(NativeFolder {
            dir,
            path: folder.path.join(name),
        })))
    }

    pub fn create_dir(&self, name: &str) -> Result<()> {
        match self {
            Self::Native(folder) => Ok(folder.dir.create_dir(name)?),
            Self::Documents(folder) => folder.create_dir(name),
        }
    }

    pub fn directory_identity(&self, name: &str) -> Result<Option<Digest>> {
        match self {
            Self::Native(folder) => receipts::directory_identity_at(&folder.dir, name),
            Self::Documents(folder) => folder.directory_identity(name),
        }
    }

    pub fn read_file(&self, name: &str) -> Result<File> {
        let file = match self {
            Self::Documents(folder) => folder.read_file(name)?,
            Self::Native(folder) => {
                let mut options = OpenOptions::new();
                options.read(true).follow(FollowSymlinks::No);
                #[cfg(unix)]
                options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
                #[cfg(windows)]
                options.share_mode(0x1 | 0x4); // share read and delete, exclude concurrent writers
                folder.dir.open_with(name, &options)?
            }
        };
        let md = file.metadata()?;
        ensure!(
            md.is_file() && md.nlink() == 1,
            "リンクや特殊ファイルは同期できない"
        );
        #[cfg(windows)]
        {
            use cap_std::fs::MetadataExt;
            ensure!(
                md.file_attributes() & 0x400 == 0,
                "再解析ポイントは同期できない"
            );
        }
        Ok(file)
    }
}

impl Listing<'_> {
    /// Find an exact single name even on a case-insensitive filesystem. Do
    /// not accept an 8.3 alias for a different local file.
    pub fn selected(&self, name: &str) -> Result<bool> {
        let dir = match self {
            Self::Documents(entries) => return DocumentFolder::selected(entries, name),
            Self::Native(folder) => &folder.dir,
        };
        match dir.symlink_metadata(name) {
            Ok(md) => ensure!(md.is_file(), "同名のフォルダーまたはリンクがある {name}"),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        }
        // Android's emulated shared storage may also fold case.
        for entry in dir.entries()? {
            if entry?.file_name() == name {
                return Ok(true);
            }
        }
        anyhow::bail!("ファイル名の大文字・小文字または別名が一致しない {name}");
    }
}

/// A failed write, checksum mismatch, cancellation or disconnect removes the
/// temporary file. Publication always stays on the destination filesystem.
pub enum Stage<'a> {
    Native(NativeStage<'a>),
    Documents(Box<dyn DocumentStage>),
}

impl<'a> Stage<'a> {
    pub fn new(dir: &'a Folder) -> Result<Self> {
        match dir {
            Folder::Native(folder) => Ok(Self::Native(NativeStage::new(folder)?)),
            Folder::Documents(folder) => Ok(Self::Documents(folder.stage()?)),
        }
    }

    pub fn file(&mut self) -> &mut fs::File {
        match self {
            Self::Native(stage) => stage.file(),
            Self::Documents(stage) => stage.file(),
        }
    }

    pub fn persist(self, name: &str, replace: bool) -> Result<()> {
        match self {
            Self::Native(stage) => stage.persist(name, replace),
            Self::Documents(stage) => stage.persist(name, replace),
        }
    }
}

#[cfg(windows)]
pub struct NativeStage<'a> {
    dir: &'a NativeFolder,
    temp: tempfile::NamedTempFile,
}

#[cfg(windows)]
impl<'a> NativeStage<'a> {
    fn new(dir: &'a NativeFolder) -> Result<Self> {
        let temp = tempfile::Builder::new()
            .prefix(names::STAGE_PREFIX)
            .suffix(names::STAGE_SUFFIX)
            .rand_bytes(32)
            .tempfile_in(&dir.path)?;
        Ok(Self { dir, temp })
    }

    pub fn file(&mut self) -> &mut fs::File {
        self.temp.as_file_mut()
    }

    pub fn persist(self, name: &str, replace: bool) -> Result<()> {
        let target = self.dir.path.join(name);
        if replace {
            self.temp.persist(target).map_err(|e| e.error)?;
        } else {
            self.temp.persist_noclobber(target).map_err(|e| e.error)?;
        }
        Ok(())
    }
}

#[cfg(unix)]
pub struct NativeStage<'a> {
    dir: &'a NativeFolder,
    file: fs::File,
    name: String,
}

// Older Android FUSE volumes reject RENAME_NOREPLACE, and SELinux prevents
// linking a staging file into shared storage. Claim the name with O_EXCL and
// keep that handle open across publication. Never replace an unrelated file
// if the name was already taken, removed or changed while reserving it.
#[cfg(target_os = "android")]
fn publish_reserved(dir: &Dir, stage: &str, name: &str) -> Result<()> {
    let mut options = OpenOptions::new();
    options
        .write(true)
        .create_new(true)
        .mode(0o600)
        .follow(FollowSymlinks::No);
    let reservation = dir.open_with(name, &options)?;
    let held = reservation.metadata()?;
    let still_reserved = || {
        dir.symlink_metadata(name).is_ok_and(|current| {
            current.is_file()
                && current.len() == 0
                && current.nlink() == 1
                && held.dev() == current.dev()
                && held.ino() == current.ino()
        })
    };
    ensure!(still_reserved(), "保存先の変更を検出した");
    if let Err(error) = dir.rename(stage, dir, name) {
        if still_reserved() {
            let _ = dir.remove_file(name);
        }
        return Err(error.into());
    }
    Ok(())
}

#[cfg(unix)]
impl<'a> NativeStage<'a> {
    fn new(dir: &'a NativeFolder) -> Result<Self> {
        let name = format!(
            "{}{:032x}{}",
            names::STAGE_PREFIX,
            fastrand::u128(..),
            names::STAGE_SUFFIX
        );
        let mut options = OpenOptions::new();
        options.write(true).create_new(true).mode(0o600);
        let file = dir.dir.open_with(&name, &options)?.into_std();
        Ok(Self { dir, file, name })
    }

    pub fn file(&mut self) -> &mut fs::File {
        &mut self.file
    }

    pub fn persist(mut self, name: &str, replace: bool) -> Result<()> {
        let dir = &self.dir.dir;
        if replace {
            dir.rename(&self.name, dir, name)?;
        } else {
            #[cfg(any(target_os = "android", target_os = "linux"))]
            {
                use rustix::{
                    fs::{RenameFlags, renameat_with},
                    io::Errno,
                };
                match renameat_with(dir, self.name.as_str(), dir, name, RenameFlags::NOREPLACE) {
                    Ok(()) => (),
                    #[cfg(target_os = "android")]
                    Err(Errno::NOSYS | Errno::INVAL | Errno::OPNOTSUPP) => {
                        publish_reserved(dir, &self.name, name)?;
                    }
                    #[cfg(target_os = "linux")]
                    Err(Errno::NOSYS | Errno::INVAL | Errno::OPNOTSUPP) => {
                        dir.hard_link(&self.name, dir, name)?;
                        return Ok(());
                    }
                    Err(err) => return Err(io::Error::from(err).into()),
                }
            }
            #[cfg(not(any(target_os = "android", target_os = "linux")))]
            {
                dir.hard_link(&self.name, dir, name)?;
                return Ok(());
            }
        }
        self.name.clear();
        Ok(())
    }
}

#[cfg(unix)]
impl Drop for NativeStage<'_> {
    fn drop(&mut self) {
        if !self.name.is_empty() {
            let _ = self.dir.dir.remove_file(&self.name);
        }
    }
}

#[cfg(all(test, target_os = "android"))]
#[test]
fn android_publication_reserves_a_free_name_and_cleans_up_failures() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = Dir::open_ambient_dir(tmp.path(), ambient_authority()).unwrap();
    dir.write("stage", b"complete").unwrap();
    dir.write("other", b"local").unwrap();
    assert!(publish_reserved(&dir, "stage", "other").is_err());
    assert_eq!(dir.read("other").unwrap(), b"local");
    assert!(publish_reserved(&dir, "missing", "empty").is_err());
    assert!(!dir.exists("empty"));
    publish_reserved(&dir, "stage", "new").unwrap();
    assert_eq!(dir.read("new").unwrap(), b"complete");
    assert!(!dir.exists("stage"));
}
