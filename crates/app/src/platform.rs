use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::Deserialize;

/// An incoming-only folder only needs to wake a transfer if its exclusion
/// rules changed. A direct file watch never widens to its siblings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WatchScope {
    Tree,
    File(String),
    Rules,
}

#[cfg(target_os = "android")]
mod android;
#[cfg(target_os = "android")]
pub use android::*;

#[cfg(not(target_os = "android"))]
mod desktop_watch;
#[cfg(not(target_os = "android"))]
pub use desktop_watch::FolderMonitor;

#[cfg(not(target_os = "android"))]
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

pub const MOBILE: bool = cfg!(target_os = "android");

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Platform {
    pub state: PathBuf,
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

#[cfg(not(target_os = "android"))]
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

#[cfg(not(target_os = "android"))]
pub fn tree_label(_: &str) -> Result<String> {
    anyhow::bail!("Android のフォルダーは PC で開けない")
}

pub fn init() -> Result<Platform> {
    let info = info()?;
    std::fs::create_dir_all(&info.state).context("設定の保存場所を作成できない")?;
    if MOBILE {
        // External media may still be mounting at boot. A missing default
        // inbox must not disable unrelated persisted document-tree grants.
        let _ = std::fs::create_dir_all(&info.inbox);
    }
    Ok(info)
}
