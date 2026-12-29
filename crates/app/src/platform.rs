use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::Deserialize;

#[cfg(target_os = "android")]
mod android;
#[cfg(target_os = "android")]
pub use android::*;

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
