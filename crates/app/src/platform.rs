use std::path::PathBuf;
#[cfg(not(target_os = "ios"))]
use std::{
    collections::BTreeSet,
    path::{Component, Path},
};

use anyhow::{Context, Result};
use serde::Deserialize;

pub const WATCH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(180);

/// An incoming-only folder only needs to wake a transfer if its exclusion
/// rules changed. A direct file watch never widens to its siblings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WatchScope {
    Tree,
    File(String),
    Rules,
}

// Paths are hints relative to an approved root. A rules-only watch may
// point at a repository ancestor whose paths are outside that root.
#[cfg(not(target_os = "ios"))]
impl WatchScope {
    fn hint(&self, path: &Path) -> Option<String> {
        match self {
            Self::Rules => return None,
            Self::File(name) if name.eq_ignore_ascii_case(".gitignore") => return None,
            _ => {}
        }
        let mut relative = String::new();
        for part in path.components() {
            let Component::Normal(name) = part else {
                return None;
            };
            let name = name.to_str()?;
            if name.contains('\\') {
                return None;
            }
            if !relative.is_empty() {
                relative.push('/');
            }
            relative.push_str(name);
            if relative.len() > 4096 {
                return None;
            }
        }
        (!relative.is_empty()).then_some(relative)
    }
}

// Coalesce repeated writes without retaining an unbounded OS event queue.
// Once detail is lost, later paths cannot narrow the required full scan.
#[cfg(not(target_os = "ios"))]
#[derive(Default)]
struct PendingPaths {
    full: bool,
    bytes: usize,
    paths: BTreeSet<String>,
}

#[cfg(not(target_os = "ios"))]
impl PendingPaths {
    fn record(&mut self, path: Option<String>) {
        if self.full {
            return;
        }
        if let Some(path) = path {
            let size = path.len();
            if self.paths.insert(path) {
                self.bytes += size;
            }
            if self.bytes <= 1024 * 1024 && self.paths.len() <= 4096 {
                return;
            }
        }
        self.paths.clear();
        self.full = true;
    }

    fn emit(self, id: &str, out: &mut Vec<(String, Option<String>)>) {
        if self.full {
            out.push((id.to_owned(), None));
        } else {
            out.extend(self.paths.into_iter().map(|p| (id.to_owned(), Some(p))));
        }
    }
}

#[cfg(all(test, not(target_os = "ios")))]
impl FolderMonitor {
    fn changes(&mut self) -> Result<Vec<(String, Option<String>)>> {
        self.poll_changes(false)
    }

    fn changed(&mut self) -> Result<Vec<String>> {
        let mut seen = BTreeSet::new();
        Ok(self
            .changes()?
            .into_iter()
            .map(|(id, _)| id)
            .filter(|id| seen.insert(id.clone()))
            .collect())
    }
}

#[cfg(target_os = "android")]
mod android;
#[cfg(target_os = "android")]
pub use android::*;

#[cfg(all(test, not(target_os = "ios")))]
#[path = "platform/ios/budget.rs"]
mod ios_budget;

#[cfg(all(test, not(target_os = "ios")))]
#[path = "platform/ios/container.rs"]
mod ios_container;

#[cfg(all(test, not(target_os = "ios")))]
#[path = "platform/ios/watch.rs"]
mod ios_watch;

#[cfg(target_os = "ios")]
mod ios;
#[cfg(target_os = "ios")]
pub use ios::*;

#[cfg(windows)]
mod clipboard;
#[cfg(windows)]
pub(crate) use clipboard::{apply_clip, clip_cache, clip_serial, monitor_clipboard};
#[cfg(windows)]
mod toast;
#[cfg(windows)]
pub(crate) use toast::{notice, show_transfer};
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod desktop;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use desktop::*;
#[cfg(not(any(
    windows,
    target_os = "android",
    target_os = "ios",
    target_os = "linux",
    target_os = "macos"
)))]
mod no_clipboard {
    use super::*;
    pub fn apply_clip(
        _: u64,
        _: &crate::service::clipboard::Data,
        _: &std::sync::atomic::AtomicBool,
    ) -> Result<bool> {
        Ok(false)
    }
    pub fn monitor_clipboard(_: std::sync::Weak<crate::service::Engine>) {}
    pub fn clip_cache(p: &Platform) -> Result<PathBuf> {
        Ok(p.state.join("clipboard"))
    }
    pub fn clip_serial() -> u64 {
        0
    }
    pub fn notice(_: crate::data::NoticeKind, _: &str) {}
}
#[cfg(not(any(
    windows,
    target_os = "android",
    target_os = "ios",
    target_os = "linux",
    target_os = "macos"
)))]
pub(crate) use no_clipboard::*;

#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod desktop_watch;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub use desktop_watch::FolderMonitor;

#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn open_folder(path: &std::path::Path, tree_uri: Option<&str>) -> Result<()> {
    anyhow::ensure!(
        tree_uri.is_none() && path.is_absolute() && path.is_dir(),
        "保存先のフォルダーが見つからない"
    );
    #[cfg(windows)]
    {
        use std::{os::windows::ffi::OsStrExt, ptr::null};
        use windows_sys::Win32::{
            System::Com::{
                COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
            },
            UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
        };
        // Use the registered folder handler, with no command line or shell interpolation.
        let name: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: the UTF-16 buffer is live for the synchronous call. We only
        // release a COM initialization acquired on this thread.
        let code = unsafe {
            let initialized = CoInitializeEx(
                null(),
                (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
            );
            let result = ShellExecuteW(
                std::ptr::null_mut(),
                windows_sys::w!("open"),
                name.as_ptr(),
                null(),
                null(),
                SW_SHOWNORMAL,
            );
            if initialized >= 0 {
                CoUninitialize();
            }
            result as isize
        };
        anyhow::ensure!(code > 32, "フォルダーを開けない（Windows エラー {code}）");
    }
    #[cfg(not(windows))]
    {
        let program = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        let status = std::process::Command::new(program).arg(path).status()?;
        anyhow::ensure!(status.success(), "フォルダーを開けない");
    }
    Ok(())
}

pub const MOBILE: bool = cfg!(any(target_os = "android", target_os = "ios"));

#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn charging() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Platform {
    pub state: PathBuf,
    /// Display location of the default destination. Android opens and
    /// creates this directory only through the user's persisted SAF grant.
    pub inbox: PathBuf,
    pub shared: PathBuf,
    pub device: String,
    pub all_files: bool,
    pub lan: bool,
    pub usb: bool,
    #[serde(default)]
    pub dark: bool,
    #[serde(default)]
    pub resident: bool,
    #[serde(default)]
    pub resident_error: String,
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn info() -> Result<Platform> {
    let state = dirs::data_local_dir()
        .context("アプリ用の保存場所を取得できない")?
        .join("N2K");
    #[cfg(debug_assertions)]
    let state = std::env::var_os("N2K_TEST_DIR")
        .map(PathBuf::from)
        .unwrap_or(state);
    let device = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "PC".to_owned());
    Ok(Platform {
        state,
        inbox: PathBuf::new(),
        shared: PathBuf::new(),
        device,
        all_files: true,
        lan: true,
        usb: false,
        dark: false,
        resident: true,
        resident_error: String::new(),
    })
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn tree_label(_: &str) -> Result<String> {
    anyhow::bail!("Android のフォルダーは PC で開けない")
}

pub fn init() -> Result<Platform> {
    let info = info()?;
    n2k_secure::storage::StateDir::open(&info.state).context("設定の保存場所を開けない")?;
    Ok(info)
}
