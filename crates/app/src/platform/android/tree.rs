//! Android's picker returns a persisted content URI. The Kotlin provider
//! resolves children through that grant and hands open descriptors to Rust.
use std::{
    fs::File,
    io,
    os::fd::FromRawFd,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, bail, ensure};
use jni::objects::{GlobalRef, JString, JValue};
use n2k_sync::{DocumentStage, DocumentTree};
use serde::Deserialize;

use super::{action, activity, call, device};

pub fn choose_inbox() -> Result<()> {
    action("chooseInbox")
}

pub fn inbox_authorized() -> Result<bool> {
    device(|env, app| Ok(env.call_method(app, "inboxAuthorized", "()Z", &[])?.z()?))
}

/// Create Documents/N2K inside the selected tree, then pin its permission.
/// As for other picker results the caller still releases the temporary hold.
pub fn prepare_inbox(grant: &str) -> Result<()> {
    folder_action("prepareInbox", grant)
}

pub fn inbox_exists(name: &str) -> Result<bool> {
    n2k_sync::validate_file_name(name)?;
    device(|env, app| {
        let name = env.new_string(name)?;
        Ok(env
            .call_method(
                app,
                "inboxExists",
                "(Ljava/lang/String;)Z",
                &[JValue::Object(&name)],
            )?
            .z()?)
    })
}

/// A single file is restricted by Profile.selected directly in Documents/N2K.
/// Only an explicit reuse decision can select an existing subdirectory.
pub fn inbox_uri(child: Option<&str>, reuse: bool) -> Result<String> {
    if let Some(name) = child {
        n2k_sync::validate_file_name(name)?;
    }
    device(|env, app| {
        let name = env.new_string(child.unwrap_or_default())?;
        let uri = env
            .call_method(
                app,
                "inboxUri",
                "(Ljava/lang/String;Z)Ljava/lang/String;",
                &[JValue::Object(&name), JValue::Bool(reuse.into())],
            )?
            .l()?;
        Ok(env.get_string(&JString::from(uri))?.into())
    })
}

pub fn is_legacy_inbox(path: &Path) -> Result<bool> {
    device(|env, app| {
        let path = env.new_string(path.to_str().context("保存先の場所を確認できない")?)?;
        Ok(env
            .call_method(
                app,
                "isLegacyInbox",
                "(Ljava/lang/String;)Z",
                &[JValue::Object(&path)],
            )?
            .z()?)
    })
}

pub fn choose_folder(current: Option<&str>) -> Result<()> {
    activity(|env, app| {
        let current = env.new_string(current.unwrap_or_default())?;
        env.call_method(
            app,
            "chooseFolder",
            "(Ljava/lang/String;)V",
            &[JValue::Object(&current)],
        )?;
        Ok(())
    })
}

fn folder_action(action: &str, value: &str) -> Result<()> {
    device(|env, app| {
        let value = env.new_string(value)?;
        env.call_method(
            app,
            action,
            "(Ljava/lang/String;)V",
            &[JValue::Object(&value)],
        )?;
        Ok(())
    })
}

pub fn finish_folder(uri: &str) -> Result<()> {
    folder_action("finishFolder", uri)
}

pub fn retain_folders(uris: &[&str]) -> Result<()> {
    folder_action("retainFolders", &serde_json::to_string(uris)?)
}

#[derive(Deserialize)]
struct Selection {
    uri: Option<String>,
    error: Option<String>,
}

// None = no result yet, Some(None) = the user dismissed the system picker.
pub fn take_folder_result() -> Result<Option<Option<String>>> {
    device(|env, app| {
        let result = env
            .call_method(app, "takeFolderResult", "()Ljava/lang/String;", &[])?
            .l()?;
        let json: String = env.get_string(&JString::from(result))?.into();
        if json.is_empty() {
            return Ok(None);
        }
        let Selection { uri, error } = serde_json::from_str(&json)?;
        if let Some(message) = error {
            bail!("{message}");
        }
        Ok(Some(uri))
    })
}

fn tree_location(action: &str, uri: &str) -> Result<String> {
    device(|env, app| {
        let tree = env.new_string(uri)?;
        let label = env
            .call_method(
                app,
                action,
                "(Ljava/lang/String;)Ljava/lang/String;",
                &[JValue::Object(&tree)],
            )?
            .l()?;
        Ok(env.get_string(&JString::from(label))?.into())
    })
    .context("同期フォルダーを開けない。保存先とアクセス許可を確認する")
}

pub fn tree_label(uri: &str) -> Result<String> {
    tree_location("folderLabel", uri)
}

/// Compare storage locations only. File I/O still requires the persisted grant.
pub fn tree_path(uri: &str) -> Result<PathBuf> {
    tree_location("treePath", uri).map(PathBuf::from)
}

pub fn open_tree(uri: &str) -> Result<Arc<dyn DocumentTree>> {
    provider(uri, "openTree")
}

/// A transfer in this directory may own a live replacement journal.
/// Registration must never recover or modify it.
pub fn validate_document_file(uri: &str, name: &str) -> Result<()> {
    n2k_sync::validate_document_file(provider(uri, "openTreeForValidation")?, name)
}

fn provider(uri: &str, method: &str) -> Result<Arc<dyn DocumentTree>> {
    let provider = device(|env, app| {
        let tree = env.new_string(uri)?;
        let value = env
            .call_method(
                app,
                method,
                "(Ljava/lang/String;)Lio/n2k/sync/DocumentTree;",
                &[JValue::Object(&tree)],
            )?
            .l()?;
        ensure!(!value.is_null(), "選択したフォルダーを開けない");
        Ok(env.new_global_ref(value)?)
    })?;
    Ok(Arc::new(AndroidTree(provider)))
}

struct AndroidTree(GlobalRef);

fn detached_file(fd: i32) -> Result<File> {
    ensure!(fd >= 0, "ファイルを開けない");
    // The provider called ParcelFileDescriptor.detachFd(), transferring sole ownership.
    Ok(unsafe { File::from_raw_fd(fd) })
}

impl AndroidTree {
    fn children<T: serde::de::DeserializeOwned>(&self, parent: &str, method: &str) -> Result<T> {
        call(&self.0, |env, tree| {
            let path = env.new_string(parent)?;
            let value = env
                .call_method(
                    tree,
                    method,
                    "(Ljava/lang/String;)Ljava/lang/String;",
                    &[JValue::Object(&path)],
                )?
                .l()?;
            let json: String = env.get_string(&JString::from(value))?.into();
            Ok(serde_json::from_str(&json)?)
        })
    }
}

type MetadataEntry = (String, bool, Option<(u64, i64, String)>);

impl DocumentTree for AndroidTree {
    fn entries(&self, parent: &str) -> Result<Vec<(String, bool)>> {
        self.children(parent, "entries")
    }

    fn metadata_entries(&self, parent: &str) -> Result<Vec<MetadataEntry>> {
        self.children(parent, "metadataEntries")
    }

    fn has_gitignore(&self, parent: &str) -> Result<bool> {
        call(&self.0, |env, tree| {
            let path = env.new_string(parent)?;
            Ok(env
                .call_method(
                    tree,
                    "hasGitignore",
                    "(Ljava/lang/String;)Z",
                    &[JValue::Object(&path)],
                )?
                .z()?)
        })
    }

    fn create_dir(&self, path: &str) -> Result<()> {
        call(&self.0, |env, tree| {
            let path = env.new_string(path)?;
            env.call_method(
                tree,
                "createDirectory",
                "(Ljava/lang/String;)V",
                &[JValue::Object(&path)],
            )?;
            Ok(())
        })
    }

    fn open(&self, path: &str) -> Result<File> {
        call(&self.0, |env, tree| {
            let path = env.new_string(path)?;
            let fd = env
                .call_method(
                    tree,
                    "openRead",
                    "(Ljava/lang/String;)I",
                    &[JValue::Object(&path)],
                )?
                .i()?;
            detached_file(fd)
        })
    }

    fn remove_verified(&self, path: &str) -> Result<()> {
        call(&self.0, |env, tree| {
            let path = env.new_string(path)?;
            env.call_method(
                tree,
                "removeVerified",
                "(Ljava/lang/String;)V",
                &[JValue::Object(&path)],
            )?;
            Ok(())
        })
    }

    fn stage(&self, parent: &str) -> Result<Box<dyn DocumentStage>> {
        let mut random = [0_u8; 16];
        getrandom::fill(&mut random).map_err(|e| anyhow::anyhow!("一時名を作成できない {e}"))?;
        let token = format!("{:032x}", u128::from_le_bytes(random));
        let file = call(&self.0, |env, tree| {
            let path = env.new_string(parent)?;
            let id = env.new_string(&token)?;
            let fd = env
                .call_method(
                    tree,
                    "beginWrite",
                    "(Ljava/lang/String;Ljava/lang/String;)I",
                    &[JValue::Object(&path), JValue::Object(&id)],
                )?
                .i()?;
            detached_file(fd)
        })?;
        Ok(Box::new(Stage {
            tree: self.0.clone(),
            token,
            file: Some(file),
        }))
    }
}

struct Stage {
    tree: GlobalRef,
    token: String,
    file: Option<File>,
}

impl DocumentStage for Stage {
    fn file(&mut self) -> &mut File {
        self.file.as_mut().expect("stage not yet published")
    }

    fn persist(mut self: Box<Self>, name: &str, replace: bool) -> Result<()> {
        drop(self.file.take());
        let published = call(&self.tree, |env, tree| {
            let id = env.new_string(&self.token)?;
            let name = env.new_string(name)?;
            Ok(env
                .call_method(
                    tree,
                    "publish",
                    "(Ljava/lang/String;Ljava/lang/String;Z)Z",
                    &[
                        JValue::Object(&id),
                        JValue::Object(&name),
                        JValue::Bool(replace.into()),
                    ],
                )?
                .z()?)
        })?;
        if !published {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists).into());
        }
        self.token.clear();
        Ok(())
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        drop(self.file.take());
        if !self.token.is_empty() {
            let _ = call(&self.tree, |env, tree| {
                let id = env.new_string(&self.token)?;
                env.call_method(
                    tree,
                    "discard",
                    "(Ljava/lang/String;)V",
                    &[JValue::Object(&id)],
                )?;
                Ok(())
            });
        }
    }
}
