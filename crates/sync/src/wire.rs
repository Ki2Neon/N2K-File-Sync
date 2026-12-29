//! Fixed-size primitives and bounded UTF-8 names. A peer never selects a
//! destination by sending a path in the data phase.

use std::{
    io::{BufReader, BufWriter, Read, Write},
    sync::atomic::AtomicBool,
};

use anyhow::{Result, bail, ensure};

use crate::{
    BUFFER, Digest, Mode, Options, check,
    disk::Root,
    gitignore::Paths,
    manifest::{Budget, Entry, MAX_ENTRIES, Manifest, Record},
    names,
};

const MAGIC: &[u8; 8] = b"N2KFS\x01\r\n";
// Old peers reject unknown modes before scanning. With the bit clear on both
// sides, the entire exchange remains byte-compatible with protocol version 1.
const GITIGNORE: u8 = 0x80;

pub fn read<const N: usize>(r: &mut dyn Read) -> Result<[u8; N]> {
    let mut bytes = [0; N];
    r.read_exact(&mut bytes)?;
    Ok(bytes)
}

pub fn turn<T>(
    stream: &mut impl Write,
    send: impl FnOnce(&mut dyn Write) -> Result<T>,
) -> Result<T> {
    let mut out = BufWriter::with_capacity(BUFFER, stream);
    let result = send(&mut out)?;
    out.flush()?;
    Ok(result)
}

pub fn exchange<S: Read + Write, T>(
    stream: &mut BufReader<&mut S>,
    host: bool,
    send: impl FnOnce(&mut dyn Write) -> Result<()>,
    receive: impl FnOnce(&mut dyn Read) -> Result<T>,
) -> Result<T> {
    if host {
        turn(stream.get_mut(), send)?;
        receive(stream)
    } else {
        let result = receive(stream)?;
        turn(stream.get_mut(), send)?;
        Ok(result)
    }
}

pub fn agree<S: Read + Write>(
    stream: &mut BufReader<&mut S>,
    host: bool,
    token: &[u8],
) -> Result<()> {
    let matched = exchange(
        stream,
        host,
        |w| Ok(w.write_all(token)?),
        |r| {
            let mut data = vec![0u8; token.len()];
            r.read_exact(&mut data)?;
            Ok(data == token)
        },
    )?;
    ensure!(matched, "同期内容の確認に失敗した");
    Ok(())
}

/// A quick scan costs a single status exchange, with no sleep or polling.
/// A slower scanner periodically meets its peer here even if the peer has
/// already finished. Only one endpoint writes at a time, including over USB.
pub fn scan_status<S: Read + Write>(
    stream: &mut BufReader<&mut S>,
    host: bool,
    ready: bool,
    cancel: &AtomicBool,
) -> Result<()> {
    loop {
        check(cancel)?;
        let [status] = exchange(
            stream,
            host,
            |out| Ok(out.write_all(&[u8::from(ready)])?),
            read,
        )?;
        ensure!(status <= 1, "走査状態が不正");
        if !ready || status == 1 {
            return Ok(());
        }
    }
}

pub(super) fn write_name(w: &mut dyn Write, name: &str) -> Result<()> {
    w.write_all(&u16::try_from(name.len())?.to_le_bytes())?;
    w.write_all(name.as_bytes())?;
    Ok(())
}

pub(super) fn read_name(r: &mut dyn Read) -> Result<String> {
    let n = u16::from_le_bytes(read(r)?) as usize;
    ensure!(n <= names::MAX_PATH, "同期パスが長すぎる");
    let mut bytes = vec![0u8; n];
    r.read_exact(&mut bytes)?;
    Ok(String::from_utf8(bytes)?)
}

pub struct Hello {
    pub id: Digest,
    host: bool,
    mode: Mode,
    selection: Option<String>,
    pub gitignore: bool,
}

impl Hello {
    pub fn new(options: &Options, root: &Root) -> Self {
        Self {
            id: root.id,
            host: options.is_host,
            mode: options.mode,
            selection: root.selection.clone(),
            gitignore: options.gitignore,
        }
    }

    pub fn write(&self, w: &mut dyn Write) -> Result<()> {
        w.write_all(MAGIC)?;
        let flags = if self.gitignore { GITIGNORE } else { 0 };
        w.write_all(&[u8::from(self.host), self.mode as u8 | flags])?;
        w.write_all(&self.id)?;
        write_name(w, self.selection.as_deref().unwrap_or(""))
    }

    pub fn read(r: &mut dyn Read) -> Result<Self> {
        ensure!(
            &read::<8>(r)? == MAGIC,
            "相手の同期プロトコルに対応していない"
        );
        let [host, mode] = read(r)?;
        ensure!(host <= 1, "端末の役割が不正");
        let gitignore = mode & GITIGNORE != 0;
        let mode = match mode & !GITIGNORE {
            0 => Mode::Both,
            1 => Mode::HostToGuest,
            2 => Mode::GuestToHost,
            _ => bail!("同期方向が不正"),
        };
        let id = read(r)?;
        let name = read_name(r)?;
        let selection = if name.is_empty() {
            None
        } else {
            names::component(&name)?;
            Some(name)
        };
        Ok(Self {
            id,
            host: host == 1,
            mode,
            selection,
            gitignore,
        })
    }

    pub fn negotiate<'a>(&'a self, other: &'a Self) -> Result<Option<&'a str>> {
        ensure!(self.host != other.host, "両端末が同じ役割になっている");
        ensure!(
            self.mode == other.mode,
            "同期方向が一致しない。両端末で同じ方向を選択"
        );
        if let (Some(a), Some(b)) = (&self.selection, &other.selection) {
            ensure!(
                a == b,
                "ファイル名が一致しない。同名ファイルか受信フォルダーを選択"
            );
        }
        Ok(self.selection.as_deref().or(other.selection.as_deref()))
    }
}

pub fn write_manifest(
    w: &mut dyn Write,
    manifest: &Manifest,
    preapproved: bool,
    cancel: &AtomicBool,
) -> Result<()> {
    w.write_all(&u32::try_from(manifest.len())?.to_le_bytes())?;
    for (name, entry) in manifest {
        check(cancel)?;
        if !preapproved {
            write_name(w, name)?;
        }
        match entry {
            Entry::Dir => w.write_all(&[0])?,
            Entry::File(file) => {
                w.write_all(&[if file.previous.is_some() { 2 } else { 1 }])?;
                w.write_all(&file.size.to_le_bytes())?;
                w.write_all(&file.hash)?;
                if let Some(base) = &file.previous {
                    w.write_all(base)?;
                }
                for chunk in file.blocks.chunks(1024) {
                    check(cancel)?;
                    w.write_all(chunk.as_flattened())?;
                }
            }
        }
    }
    Ok(())
}

pub fn read_manifest(
    r: &mut dyn Read,
    selected: Option<&str>,
    approved: Option<Paths>,
    cancel: &AtomicBool,
) -> Result<Manifest> {
    let count = u32::from_le_bytes(read(r)?) as usize;
    ensure!(count <= MAX_ENTRIES, "ファイル一覧の上限を超えた");
    ensure!(
        selected.is_none() || count <= 1,
        "単一ファイルの選択範囲を超えた"
    );
    let mut files = Manifest::new();
    let mut budget = Budget::default();
    let mut approved = approved.map(Paths::into_iter);
    ensure!(
        approved.as_ref().is_none_or(|paths| paths.len() == count),
        "除外設定とファイル一覧が一致しない"
    );
    for _ in 0..count {
        check(cancel)?;
        // Filtered mode already exchanged the ordered names. Never accept
        // a new path here, even if the sender changes the file count or type.
        let (name, directory) = if let Some(paths) = &mut approved {
            let (name, directory) = paths
                .next()
                .ok_or_else(|| anyhow::anyhow!("同期候補数が不正"))?;
            (name, Some(directory))
        } else {
            (read_name(r)?, None)
        };
        budget.name(&name)?;
        ensure!(
            selected.is_none_or(|s| s == name),
            "選択範囲外のファイル {name}"
        );
        let parent = names::split(&name).0;
        ensure!(
            parent.is_empty() || matches!(files.get(parent), Some(Entry::Dir)),
            "親フォルダーが不正 {name}"
        );
        let [kind] = read(r)?;
        ensure!(
            directory.is_none_or(|d| d == (kind == 0)),
            "同期対象の種類が変更された {name}"
        );
        let entry = match kind {
            0 if selected.is_none() => Entry::Dir,
            1 | 2 => {
                let size = u64::from_le_bytes(read(r)?);
                let count = budget.blocks(size)?;
                let hash = read(r)?;
                let previous = if kind == 2 { Some(read(r)?) } else { None };
                let mut blocks = vec![[0u8; 32]; count];
                for chunk in blocks.chunks_mut(1024) {
                    check(cancel)?;
                    r.read_exact(chunk.as_flattened_mut())?;
                }
                Entry::File(Record {
                    size,
                    hash,
                    previous,
                    blocks,
                    modified: None,
                })
            }
            _ => bail!("ファイルの種類が不正 {name}"),
        };
        ensure!(
            files.insert(name, entry).is_none(),
            "ファイル一覧に重複がある"
        );
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completed_scan_stays_in_step_with_a_busy_peer() -> Result<()> {
        use std::net::{TcpListener, TcpStream};
        use std::time::Duration;

        for ready_is_host in [true, false] {
            let listener = TcpListener::bind(("127.0.0.1", 0))?;
            let mut ready = TcpStream::connect(listener.local_addr()?)?;
            let (mut busy, _) = listener.accept()?;
            for side in [&ready, &busy] {
                side.set_nodelay(true)?;
                side.set_read_timeout(Some(Duration::from_secs(3)))?;
            }
            let cancel = AtomicBool::new(false);
            std::thread::scope(|scope| -> Result<()> {
                let worker = scope.spawn(|| {
                    let mut r = BufReader::new(&mut ready);
                    scan_status(&mut r, ready_is_host, true, &cancel)?;
                    agree(&mut r, ready_is_host, b"next")
                });
                let mut r = BufReader::new(&mut busy);
                for _ in 0..3 {
                    scan_status(&mut r, !ready_is_host, false, &cancel)?;
                }
                scan_status(&mut r, !ready_is_host, true, &cancel)?;
                agree(&mut r, !ready_is_host, b"next")?;
                worker.join().unwrap()
            })?;
        }
        Ok(())
    }

    fn header(count: u32, path: &str, kind: u8) -> Vec<u8> {
        let mut data = count.to_le_bytes().to_vec();
        write_name(&mut data, path).unwrap();
        data.push(kind);
        data
    }

    #[test]
    fn filtering_is_explicit_and_keeps_unfiltered_hello_bytes() -> Result<()> {
        let mut hello = Hello {
            id: [7; 32],
            host: true,
            mode: Mode::GuestToHost,
            selection: None,
            gitignore: false,
        };
        let mut wire = Vec::new();
        hello.write(&mut wire)?;
        let mut original = b"N2KFS\x01\r\n\x01\x02".to_vec();
        original.extend_from_slice(&[7; 32]);
        original.extend_from_slice(&[0; 2]);
        assert_eq!(wire, original);
        hello.gitignore = true;
        wire.clear();
        hello.write(&mut wire)?;
        let enabled = Hello::read(&mut wire.as_slice())?;
        assert!(enabled.gitignore);
        assert_eq!(enabled.mode, Mode::GuestToHost);
        wire[9] |= 0x40;
        assert!(Hello::read(&mut wire.as_slice()).is_err());
        Ok(())
    }

    #[test]
    fn filtered_manifests_cannot_add_paths_or_change_types() -> Result<()> {
        let cancel = AtomicBool::new(false);
        let approved = || Some(Paths::from([("folder".to_owned(), true)]));
        let mut data = 1u32.to_le_bytes().to_vec();
        data.push(0);
        let good = read_manifest(&mut data.as_slice(), None, approved(), &cancel)?;
        assert!(matches!(good.get("folder"), Some(Entry::Dir)));
        data[4] = 1;
        data.extend_from_slice(&[0; 40]);
        assert!(read_manifest(&mut data.as_slice(), None, approved(), &cancel).is_err());
        data[0] = 2;
        assert!(read_manifest(&mut data.as_slice(), None, approved(), &cancel).is_err());
        Ok(())
    }

    #[test]
    fn limits_untrusted_lists_before_allocating_or_writing() {
        let cancel = AtomicBool::new(false);
        let mut over = header(1, "file", 1);
        over.extend_from_slice(&u64::MAX.to_le_bytes());
        let mut duplicate = header(2, "subdir", 0);
        duplicate.extend_from_slice(&header(1, "subdir", 0)[4..]);
        for data in [
            over,
            duplicate,
            header(u32::MAX, "a", 1),
            header(1, "../../escape", 0),
            header(1, "no/parent", 0),
            header(1, "file", 255),
            header(1, "partial", 1),
        ] {
            assert!(read_manifest(&mut data.as_slice(), None, None, &cancel).is_err());
        }
        let data = header(1, "injected", 0);
        assert!(read_manifest(&mut data.as_slice(), Some("only"), None, &cancel).is_err());
        assert!(read_manifest(&mut data.as_slice(), Some("injected"), None, &cancel).is_err());
    }
}
