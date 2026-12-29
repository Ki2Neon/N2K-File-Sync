//! Streaming conversion of N2KBASE1/2 snapshots. Use a private temporary
//! file on the same volume so interruption cannot expose a partial history.

use std::{
    fs::{self, File},
    io::{BufReader, BufWriter, ErrorKind, Read, Write},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use tempfile::NamedTempFile;

use super::{Digest, Header, MAX_ENTRIES, Observed, Store, lock_session, wire};

pub(super) const MAGIC: &[u8; 8] = b"N2KBASE1";
const GENERATIONS: &[u8; 8] = b"N2KBASE2";
const SQLITE: &[u8; 8] = b"SQLite f";
const RECORD: usize = 64;

fn prefix(file: &mut File) -> Result<[u8; 8]> {
    let bytes = wire::read(file)?;
    ensure!(
        matches!(&bytes, MAGIC | GENERATIONS | SQLITE),
        "不正な履歴形式"
    );
    Ok(bytes)
}

pub(super) fn prepare(path: &Path) -> Result<bool> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let magic = prefix(&mut file)?;
    if &magic != SQLITE {
        let db = Store::create(path)?;
        let header = import(file, magic, &db)?;
        db.save_header(header)?;
        db.commit(path)?;
    }
    Ok(true)
}

fn import(file: File, magic: [u8; 8], db: &Store) -> Result<Header> {
    let len = usize::try_from(file.metadata()?.len())?;
    let mut input = BufReader::new(file);
    let mut sum = blake3::Hasher::new();
    sum.update(&magic);
    let mut header = Header::default();
    let mut size = magic.len();
    if &magic == GENERATIONS {
        let generation = wire::read(&mut input)?;
        let key = wire::read(&mut input)?;
        let observed = wire::read(&mut input)?;
        sum.update(&generation).update(&key).update(&observed);
        header.generation = u64::from_le_bytes(generation);
        ensure!(header.generation > 0, "同期履歴の世代が不正");
        header.observed = Observed {
            key,
            generation: u64::from_le_bytes(observed),
        };
        size += generation.len() + key.len() + observed.len();
    }
    let bytes = len.checked_sub(size + 32).context("履歴サイズが不正")?;
    ensure!(
        bytes.is_multiple_of(RECORD) && bytes / RECORD <= MAX_ENTRIES,
        "履歴サイズが不正"
    );
    header.entries = bytes / RECORD;
    for _ in 0..header.entries {
        let key: Digest = wire::read(&mut input)?;
        let value: Digest = wire::read(&mut input)?;
        sum.update(&key).update(&value);
        db.import_row(key, value)?;
    }
    let checksum: Digest = wire::read(&mut input)?;
    ensure!(
        sum.finalize().as_bytes() == &checksum && input.read(&mut [0])? == 0,
        "履歴の整合性エラー"
    );
    Ok(header)
}

fn export(path: &Path) -> Result<()> {
    let db = Store::open(path)?;
    let mut file = NamedTempFile::new_in(path.parent().context("履歴フォルダーがない")?)?;
    {
        let mut out = BufWriter::new(file.as_file_mut());
        let mut sum = blake3::Hasher::new();
        let mut write = |bytes: &[u8]| -> Result<()> {
            sum.update(bytes);
            out.write_all(bytes)?;
            Ok(())
        };
        let header = db.header;
        if header.generation == 0 {
            write(MAGIC)?;
        } else {
            write(GENERATIONS)?;
            write(&header.generation.to_le_bytes())?;
            write(&header.observed.key)?;
            write(&header.observed.generation.to_le_bytes())?;
        }
        db.visit(|path, hash| {
            write(&path)?;
            write(&hash)
        })?;
        out.write_all(sum.finalize().as_bytes())?;
        out.flush()?;
    }
    drop(db);
    file.as_file().sync_all()?;
    file.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// Convert the latest common history in `state_dir/sync` for an older app.
///
/// Returns the number of databases converted. Each link is replaced atomically.
/// If interrupted, retry before downgrading. Existing legacy files are skipped.
/// This must run while synchronization is stopped. A new sync can migrate the
/// histories back to SQLite.
pub fn restore_legacy_history(state_dir: &Path) -> Result<usize> {
    let dir = state_dir.join("sync");
    if !dir.try_exists()? {
        return Ok(0);
    }
    let _lock = lock_session(&dir)?;
    let mut files = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "bin")
            && path
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|s| blake3::Hash::from_hex(s).is_ok())
        {
            ensure!(entry.file_type()?.is_file(), "不正な同期履歴ファイル");
            files.push(path);
        }
    }
    let mut count = 0;
    for path in files {
        if &prefix(&mut File::open(&path)?)? == SQLITE {
            export(&path).context("同期履歴を旧形式に変換できない")?;
            count += 1;
        }
    }
    Ok(count)
}
