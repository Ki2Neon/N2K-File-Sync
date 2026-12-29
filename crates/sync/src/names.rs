//! The wire uses relative, UTF-8, slash-separated paths on both platforms.

use anyhow::{Result, ensure};
use unicode_normalization::UnicodeNormalization;

pub const MAX_PATH: usize = 4096;
const MAX_COMPONENT: usize = 255;
const MAX_DEPTH: usize = 128;
pub const STAGE_PREFIX: &str = ".n2k-stage-";
pub const STAGE_SUFFIX: &str = ".part";

pub fn is_stage(name: &str) -> bool {
    name.strip_prefix(STAGE_PREFIX)
        .and_then(|s| s.strip_suffix(STAGE_SUFFIX))
        .is_some_and(|id| id.len() == 32 && id.bytes().all(|ch| ch.is_ascii_alphanumeric()))
}

pub fn key(path: &str) -> String {
    path.nfc().flat_map(char::to_uppercase).collect()
}

pub fn component(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= MAX_COMPONENT
            && !name.ends_with([' ', '.'])
            && !name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
            && !name.chars().any(char::is_control)
            && !is_stage(&name.to_ascii_lowercase()),
        "同期できないファイル名 {name:?}"
    );
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    let numbered_device = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|number| {
            matches!(
                number,
                "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        });
    ensure!(
        !numbered_device
            && !matches!(
                stem.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            ),
        "Windows の予約名は同期できない {name:?}"
    );
    Ok(())
}

pub fn relative(path: &str) -> Result<()> {
    ensure!(path.len() <= MAX_PATH, "同期パスが長すぎる");
    for (i, part) in path.split('/').enumerate() {
        ensure!(i < MAX_DEPTH, "フォルダーの階層が深すぎる");
        component(part)?;
    }
    Ok(())
}

pub fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

pub fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}/{name}")
    }
}

pub fn conflict(path: &str, content: &[u8; 32], index: u32) -> Result<String> {
    let (parent, name) = split(path);
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i != 0 && name.len() - i <= 40 => name.split_at(i),
        _ => (name, ""),
    };
    let mut id = blake3::Hasher::new();
    id.update(path.as_bytes()).update(content);
    let hex = id.finalize().to_hex();
    let suffix = if index == 0 {
        String::new()
    } else {
        format!("-{index}")
    };
    let tag = format!(" (n2k-conflict-{}{suffix}){ext}", &hex[..16]);
    let end = stem.floor_char_boundary(MAX_COMPONENT - tag.len());
    let path = join(parent, &format!("{}{tag}", &stem[..end]));
    relative(&path)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_ambiguous_and_escaping_paths() {
        for path in [
            "",
            "/",
            "/tmp",
            "a/",
            "a//b",
            "a/./b",
            "../a",
            "a/../../b",
            "a\\..\\b",
            "C:/tmp",
            "\\\\server\\share",
            "a:b",
            "file.",
            "file ",
            "f\0ile",
            "a\nb",
            "com1.log",
            "Nul",
            "dir/LPT²",
            "con .txt",
            "CONOUT$",
            "tmp/a*",
            ".n2k-stage-0123456789abcdef0123456789abcdef.part",
        ] {
            assert!(relative(path).is_err(), "{path:?}");
        }
        for path in [
            "a/.gitignore",
            "画像/旅行.jpg",
            "dir/💽.txt",
            "console.txt",
            "com10",
        ] {
            relative(path).unwrap();
        }
        assert_eq!(key("Résumé"), key("re\u{301}sume\u{301}"));
        assert!(relative(&"x/".repeat(MAX_DEPTH)).is_err());
        assert!(relative(&"界".repeat(86)).is_err());
    }

    #[test]
    fn preserves_utf8_and_extension_in_long_conflict_names() {
        let file = format!("dir/{}.bin", "猫".repeat(83));
        let generated = conflict(&file, &[5; 32], 0).unwrap();
        assert!(generated.starts_with("dir/猫"));
        assert!(generated.ends_with(").bin"));
        assert!(split(&generated).1.len() <= MAX_COMPONENT);
        assert_ne!(generated, conflict(&file, &[5; 32], 1).unwrap());
    }
}
