//! Opt-in sign-in registration for this executable, under the current user only.
//! Never modify another installation's command or Windows' startup approval policy.

use std::{env, ffi::OsString, io, os::windows::ffi::OsStrExt, path::Path};

use anyhow::{Context, Result, ensure};
use winreg::{RegValue, types::ToRegValue};

/// Read just this application's Run value. Never create a key or a value.
pub fn enabled() -> Result<bool> {
    configure(None).context("Windows の自動起動設定を確認できない")
}

/// Only called after the user explicitly toggles sign-in startup.
pub fn set_enabled(value: bool) -> Result<()> {
    configure(Some(value))
        .map(|_| ())
        .context("Windows の自動起動設定を変更できない")
}

fn command(exe: &Path) -> Result<OsString> {
    ensure!(
        exe.is_absolute() && !exe.as_os_str().encode_wide().any(|c| c == 0 || c == 34),
        "N2K の実行ファイルの場所が無効"
    );
    let mut command = OsString::from("\"");
    command.push(exe);
    command.push("\" --tray");
    Ok(command)
}

fn configure(request: Option<bool>) -> Result<bool> {
    let cmd = command(&env::current_exe()?)?;
    if request == Some(true) {
        ensure!(
            cmd.encode_wide().count() <= 260,
            "実行ファイルのパスが長すぎる。N2K を短いパスの場所に移す"
        );
    }
    let expected = cmd.to_reg_value();
    #[cfg(any(debug_assertions, test))]
    if let Some(root) = env::var_os("N2K_TEST_DIR") {
        return mock(Path::new(&root), &expected, request);
    }
    #[cfg(test)]
    anyhow::bail!("テスト用の保存先が未指定");
    #[cfg(not(test))]
    registry(&expected, request)
}

fn optional<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn registered(actual: Option<RegValue<'_>>, expected: &RegValue<'_>) -> Result<bool> {
    let Some(value) = actual else {
        return Ok(false);
    };
    // Compare raw REG_SZ data, including its terminator. Do not expand variables,
    // trim arguments, or accept another executable that happens to be named N2K.
    ensure!(
        &value == expected,
        "同名のスタートアップ項目が既にある。既存の登録を確認する"
    );
    Ok(true)
}

#[cfg(not(test))]
fn registry(expected: &RegValue<'_>, request: Option<bool>) -> Result<bool> {
    use winreg::{
        HKCU,
        enums::{KEY_QUERY_VALUE, KEY_SET_VALUE},
        transaction::Transaction,
    };
    const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const NAME: &str = "N2K";

    let Some(enable) = request else {
        let Some(key) = optional(HKCU.open_subkey_with_flags(RUN, KEY_QUERY_VALUE))? else {
            return Ok(false);
        };
        return registered(optional(key.get_raw_value(NAME))?, expected);
    };

    // Keep the ownership check and the update in the same registry transaction.
    // A concurrent edit or a failed write must not lead to an unconditional retry.
    let transaction = Transaction::new()?;
    let access = KEY_QUERY_VALUE | KEY_SET_VALUE;
    let key = if enable {
        HKCU.create_subkey_transacted_with_flags(RUN, &transaction, access)?
            .0
    } else {
        let Some(key) =
            optional(HKCU.open_subkey_transacted_with_flags(RUN, &transaction, access))?
        else {
            return Ok(false);
        };
        key
    };
    if registered(optional(key.get_raw_value(NAME))?, expected)? != enable {
        if enable {
            key.set_raw_value(NAME, expected)?;
        } else {
            key.delete_value(NAME)?;
        }
        drop(key);
        transaction.commit()?;
    }
    Ok(enable)
}

/// A debug instance with N2K_TEST_DIR never opens a real registry handle.
/// Store exactly the bytes of the simulated REG_SZ, including the UTF-16 NUL.
#[cfg(any(debug_assertions, test))]
fn mock(root: &Path, expected: &RegValue<'_>, request: Option<bool>) -> Result<bool> {
    use std::{fs, io::Write};
    ensure!(!root.as_os_str().is_empty(), "テスト用の保存先が空");
    let path = root.join("startup.mock");
    let actual = optional(fs::read(&path))?.map(|bytes| RegValue {
        bytes: bytes.into(),
        vtype: winreg::enums::REG_SZ,
    });
    let active = registered(actual, expected)?;
    match request {
        Some(true) if !active => {
            fs::create_dir_all(root)?;
            let mut file = tempfile::NamedTempFile::new_in(root)?;
            file.write_all(&expected.bytes)?;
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
    fn quoted_absolute_path_with_only_the_tray_argument() -> Result<()> {
        let path = Path::new(r"C:\アプリの保存先\N2K Sync\n2k.exe");
        assert_eq!(
            command(path)?,
            r#""C:\アプリの保存先\N2K Sync\n2k.exe" --tray"#
        );
        assert!(command(Path::new("n2k.exe")).is_err());
        assert!(command(Path::new(r#"C:\invalid"path.exe"#)).is_err());
        Ok(())
    }

    #[test]
    fn opting_in_and_out_changes_only_our_exact_entry() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("run");
        let cmd = command(Path::new(r"C:\N2K\n2k.exe"))?;
        let expected = cmd.to_reg_value();
        let call = |request| mock(&root, &expected, request);
        assert!(!call(None)?);
        assert!(!call(Some(false))?);
        assert!(!root.exists());
        assert!(call(Some(true))?);
        let entry = root.join("startup.mock");
        let other = root.join("other.mock");
        std::fs::write(&other, b"unchanged")?;
        assert!(call(None)?);
        assert!(call(Some(true))?);
        assert_eq!(std::fs::read(&entry)?, expected.bytes.as_ref());
        assert!(!call(Some(false))?);
        assert!(!entry.exists());

        let foreign = command(Path::new(r"C:\Other\n2k.exe"))?;
        let bytes = foreign.to_reg_value().bytes.into_owned();
        std::fs::write(&entry, &bytes)?;
        for request in [None, Some(true), Some(false)] {
            assert!(call(request).is_err());
            assert_eq!(std::fs::read(&entry)?, bytes);
        }
        assert_eq!(std::fs::read(other)?, b"unchanged");
        let binary = RegValue {
            bytes: expected.bytes.clone(),
            vtype: winreg::enums::REG_BINARY,
        };
        assert!(registered(Some(binary), &expected).is_err());
        Ok(())
    }
}
