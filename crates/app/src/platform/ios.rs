//! iOS uses the same authenticated scheduler as Android. UIKit only handles
//! gestures, scoped URLs, PhotoKit resources, and process lifecycle events.
use super::Platform;
use crate::{
    data::{NoticeKind, Profile, Settings},
    service,
};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    ffi::{CStr, CString, c_char},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

mod budget;
mod clipboard;
mod container;
pub(crate) use clipboard::*;
mod photos;
pub(crate) use photos::{PHOTOS, open_tree, photo_batch, photo_state, tree_label};
mod watch;
pub use watch::FolderMonitor;

unsafe extern "C" {
    fn n2k_ios_call(request: *const c_char) -> *mut c_char;
    fn n2k_ios_free(reply: *mut c_char);
}

// JSON strings cross the ABI by copy. The native side returns a fresh buffer
// even for an error, and never retains the request pointer after returning.
fn call(request: Value) -> Result<Value> {
    let request = CString::new(serde_json::to_vec(&request)?)?;
    let reply = unsafe { n2k_ios_call(request.as_ptr()) };
    ensure!(!reply.is_null(), "iOS から応答がない");
    let result = unsafe { serde_json::from_slice::<Value>(CStr::from_ptr(reply).to_bytes()) };
    unsafe { n2k_ios_free(reply) };
    let value = result?;
    if let Some(message) = value["error"].as_str() {
        bail!("{message}")
    }
    Ok(value)
}

pub fn install() {
    let _ = call(json!({"op":"install"}));
}

pub fn configure(resident: bool) {
    let _ = call(json!({"op":"configure","resident":resident}));
}

pub fn info() -> Result<Platform> {
    let mut info: Platform = serde_json::from_value(call(json!({"op":"info"}))?)?;
    ensure!(
        info.state.is_absolute() && info.inbox.is_absolute(),
        "iOS の保存先が不正"
    );
    // Foundation may return /var instead of /private/var. SQLite opens the
    // history database with NOFOLLOW, including its parent directories.
    info.state = info.state.canonicalize()?;
    std::fs::create_dir_all(&info.inbox)?;
    ensure!(
        info.inbox.symlink_metadata()?.is_dir(),
        "受信用フォルダーにリンクは使えない"
    );
    Ok(info)
}

pub fn charging() -> bool {
    call(json!({"op":"power"}))
        .ok()
        .is_some_and(|v| v["charging"] == true)
}

pub fn scan_start() -> Result<()> {
    call(json!({"op":"scan","step":1}))?;
    Ok(())
}

pub fn scan_state(step: i32, text: &str) -> Result<()> {
    call(json!({"op":"scan","step":step,"message":text}))?;
    Ok(())
}

pub fn notifications() {
    let _ = call(json!({"op":"notifications"}));
}

pub(crate) fn notice(kind: NoticeKind, message: &str) {
    let _ = call(json!({"op":"notice","id":format!("{kind:?}"),"message":message}));
}

pub fn open_folder(path: &Path, uri: Option<&str>) -> Result<()> {
    call(json!({"op":"open","path":path,"photos":uri==Some(PHOTOS)}))?;
    Ok(())
}

#[derive(Deserialize)]
pub struct Selection {
    pub path: PathBuf,
    pub bookmark: Option<String>,
}

type Picker = tokio::sync::oneshot::Sender<Result<Option<Selection>>>;
static PICKER: Mutex<Option<Picker>> = Mutex::new(None);

pub async fn pick(file: bool, photos: bool) -> Result<Option<Selection>> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    {
        let mut picker = PICKER.lock().unwrap();
        ensure!(picker.is_none(), "選択画面が開いている");
        *picker = Some(tx);
    }
    if let Err(e) = call(json!({"op":"pick","file":file,"photos":photos})) {
        PICKER.lock().unwrap().take();
        return Err(e);
    }
    rx.await.context("選択画面を閉じた")?
}

/// A stale or renamed security-scoped URL must not grant access to whatever
/// later occupies its former path. Check the resolved target before every run.
pub(crate) fn check_access(profile: &Profile, p: &Platform) -> Result<()> {
    if let Some(bookmark) = &profile.bookmark {
        call(json!({"op":"access","path":profile.root,"bookmark":bookmark}))?;
    } else {
        ensure!(
            profile
                .root
                .canonicalize()?
                .starts_with(p.shared.canonicalize()?),
            "「ファイル」で保存先を指定し直す"
        );
    }
    Ok(())
}

pub(crate) fn restore(settings: &mut Settings, p: &Platform) -> Result<()> {
    // iOS can move the app container at update time. Only remap a previously
    // recorded internal Documents root. External roots require their bookmark.
    let documents = p.shared.canonicalize()?;
    for t in &mut settings.targets {
        if t.sharing.is_clipboard() || t.profile.tree_uri.is_some() {
            continue;
        }
        if t.profile.bookmark.is_some() {
            // Revoked roots are checked again on access. Do not prevent startup
            // or silently fall back to another, less restricted destination.
            let _ = check_access(&t.profile, p);
        } else if let Some(root) =
            container::relocated_path(&t.profile.root, &t.scope.resolved, &documents)
            && root.canonicalize().is_ok_and(|path| path == root)
            && root.symlink_metadata().is_ok_and(|md| {
                if t.scope.directory {
                    md.is_dir()
                } else {
                    md.is_file()
                }
            })
        {
            t.scope.resolved = root.clone();
            t.profile.root = root;
        }
    }
    Ok(())
}

static ACTIVE: AtomicBool = AtomicBool::new(false);
static SUSPENDED: AtomicBool = AtomicBool::new(false);

pub(crate) fn suspended() -> bool {
    SUSPENDED.load(Ordering::Acquire)
}
pub(crate) fn foreground() -> bool {
    ACTIVE.load(Ordering::Acquire)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn n2k_ios_event(raw: *const c_char) {
    if raw.is_null() {
        return;
    }
    let Ok(event) = serde_json::from_slice::<Value>(unsafe { CStr::from_ptr(raw).to_bytes() })
    else {
        return;
    };
    match event["op"].as_str() {
        Some("picked") => {
            if let Some(tx) = PICKER.lock().unwrap().take() {
                let choice = if let Some(error) = event["error"].as_str() {
                    Err(anyhow::anyhow!("{error}"))
                } else {
                    serde_json::from_value(event["selection"].clone()).map_err(Into::into)
                };
                let _ = tx.send(choice);
            }
        }
        Some("scanned") => {
            if let Ok(engine) = service::engine() {
                engine.scanned(event["text"].as_str().unwrap_or_default().to_owned());
            }
        }
        Some("active") => {
            ACTIVE.store(event["value"] == true, Ordering::Release);
            if ACTIVE.load(Ordering::Acquire) {
                SUSPENDED.store(false, Ordering::Release);
                std::thread::spawn(|| {
                    if let Ok(e) = service::engine() {
                        e.wake()
                    }
                });
            }
        }
        Some("expired") => {
            if !foreground() {
                SUSPENDED.store(true, Ordering::Release);
                std::thread::spawn(|| {
                    if let Ok(engine) = service::engine() {
                        engine.suspend_ios();
                    }
                });
            }
        }
        Some("background") => {
            SUSPENDED.store(false, Ordering::Release);
            std::thread::spawn(move || {
                let mut success = false;
                if let Ok(engine) = service::engine() {
                    if !engine.settings().resident {
                        success = true;
                    } else {
                        engine.wake();
                        for n in 0..100 {
                            std::thread::sleep(Duration::from_secs(1));
                            if suspended() {
                                break;
                            }
                            if !engine.settings().resident
                                || foreground()
                                || (n >= 10 && engine.snapshot().1.active.is_none())
                            {
                                success = true;
                                break;
                            }
                        }
                    }
                }
                let _ = call(json!({"op":"finished","task":event["task"],"success":success}));
            });
        }
        _ => {}
    }
}
