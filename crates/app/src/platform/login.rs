//! Per-user login entries. Only an exact entry created for this executable
//! may be disabled. No shell, login item replacement or system-wide changes.
use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};

pub fn enabled() -> Result<bool> {
    configure(None).context("ログイン時の起動設定を確認できない")
}

pub fn set_enabled(value: bool) -> Result<()> {
    configure(Some(value))
        .map(|_| ())
        .context("ログイン時の起動設定を変更できない")
}

#[cfg(any(test, target_os = "linux"))]
fn desktop_entry(exe: &str) -> String {
    // Desktop Entry string escaping precedes Exec quoting and field codes.
    let mut arg = String::new();
    for c in exe.chars() {
        match c {
            '\\' => arg.push_str(r"\\\\"),
            '$' | '"' | '\x60' => {
                arg.push_str(r"\\");
                arg.push(c);
            }
            '%' => arg.push_str("%%"),
            _ => arg.push(c),
        }
    }
    format!("[Desktop Entry]\nType=Application\nName=N2K\nExec=\"{arg}\" --tray\nTerminal=false\n")
}

#[cfg(any(test, target_os = "macos"))]
fn launch_agent(exe: &str) -> String {
    let arg = exe
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>Label</key><string>io.n2k.sync</string>
<key>ProgramArguments</key><array><string>{arg}</string><string>--tray</string></array>
<key>RunAtLoad</key><true/>
<key>LimitLoadToSessionType</key><string>Aqua</string>
</dict></plist>
"#
    )
}

fn entry() -> Result<(PathBuf, String)> {
    let exe = env::current_exe()?;
    #[cfg(target_os = "linux")]
    let exe = match (env::var_os("APPIMAGE"), env::var_os("APPDIR")) {
        (Some(image), Some(mount))
            if Path::new(&mount).is_absolute() && exe.starts_with(&mount) =>
        {
            let image = PathBuf::from(image);
            ensure!(
                image.is_absolute() && image.is_file(),
                "AppImage の場所を確認できない"
            );
            image
        }
        _ => exe,
    };
    let name = exe.to_str().context("実行ファイルのパスが UTF-8 でない")?;
    ensure!(
        exe.is_absolute() && !name.chars().any(char::is_control),
        "実行ファイルのパスが無効"
    );
    #[cfg(target_os = "linux")]
    let (path, contents) = (
        dirs::config_dir()
            .context("設定の保存場所を取得できない")?
            .join("autostart/io.n2k.sync.desktop"),
        desktop_entry(name),
    );
    #[cfg(target_os = "macos")]
    let (path, contents) = {
        ensure!(
            !name.contains("/AppTranslocation/") && !name.starts_with("/Volumes/"),
            "N2K をアプリケーションフォルダーに移動してから設定する"
        );
        (
            dirs::home_dir()
                .context("ホームフォルダーを取得できない")?
                .join("Library/LaunchAgents/io.n2k.sync.plist"),
            launch_agent(name),
        )
    };
    Ok((path, contents))
}

fn configure(request: Option<bool>) -> Result<bool> {
    let (path, contents) = entry()?;
    #[cfg(any(debug_assertions, test))]
    if let Some(root) = env::var_os("N2K_TEST_DIR") {
        ensure!(!root.is_empty(), "テスト用の保存先が空");
        return update(
            &Path::new(&root).join("startup.mock"),
            contents.as_bytes(),
            request,
        );
    }
    #[cfg(test)]
    {
        let _ = path;
        anyhow::bail!("テスト用の保存先が未指定")
    }
    #[cfg(not(test))]
    update(&path, contents.as_bytes(), request)
}

fn update(path: &Path, expected: &[u8], request: Option<bool>) -> Result<bool> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let active = match fs::symlink_metadata(path) {
        Ok(md) => {
            ensure!(
                md.is_file()
                    && md.nlink() == 1
                    && md.len() == expected.len() as u64
                    && fs::read(path)? == expected,
                "別の起動項目がある。元の場所で自動起動をオフにする"
            );
            true
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    match request {
        Some(true) if !active => {
            let dir = path.parent().context("起動項目の場所が無効")?;
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
            let mut file = tempfile::NamedTempFile::new_in(dir)?;
            file.write_all(expected)?;
            file.as_file().sync_all()?;
            file.persist_noclobber(path)?;
            Ok(true)
        }
        Some(false) if active => {
            fs::remove_file(path)?;
            Ok(false)
        }
        _ => Ok(active),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_arguments_are_one_literal_path_and_one_flag() {
        assert!(desktop_entry("/a b/$HOME/%f").contains(r#"Exec="/a b/\\$HOME/%%f" --tray"#));
        assert!(
            launch_agent("/a&b/<x>")
                .contains("<string>/a&amp;b/&lt;x&gt;</string><string>--tray</string>")
        );
    }

    #[test]
    fn only_remove_our_own_login_item() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("autostart/entry");
        assert!(!update(&path, b"mine", None)?);
        assert!(update(&path, b"mine", Some(true))?);
        assert!(update(&path, b"mine", None)?);
        assert!(update(&path, b"other", Some(false)).is_err());
        assert_eq!(fs::read(&path)?, b"mine");
        assert!(!update(&path, b"mine", Some(false))?);
        std::os::unix::fs::symlink(temp.path().join("foreign"), &path)?;
        assert!(update(&path, b"mine", Some(true)).is_err());
        Ok(())
    }
}
