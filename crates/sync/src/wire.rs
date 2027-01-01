//! Fixed-size primitives and bounded UTF-8 names. A peer never selects a
//! destination by sending a path in the data phase.

use std::{
    io::{BufReader, BufWriter, Read, Write},
    sync::atomic::AtomicBool,
};

use anyhow::{Result, bail, ensure};

use crate::{
    BUFFER, Digest, Mode, OneWay, Options, Policy, check,
    disk::Root,
    gitignore::Paths,
    history::Previous,
    manifest::{Budget, Entry, MAX_ENTRIES, Manifest, Record},
    names,
};

const MAGIC: &[u8; 8] = b"N2KFS\x01\r\n";
const POLICY_MAGIC: &[u8; 8] = b"N2KFS\x02\r\n";
const ONE_WAY_MAGIC: &[u8; 8] = b"N2KFS\x03\r\n";
// Policy links negotiate the v2 flags. Legacy links retain the v1 marker and
// original gitignore bit so unsupported peers still stop before scanning.
const GITIGNORE: u8 = 0x80;
const EXCLUDE_GIT: u8 = 0x40;
const HOST_SOURCE: u8 = 0x20;
const PREFER_SOURCE: u8 = 0x10;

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

/// The caller continues on the same stream. The guest can send receipt
/// timestamps immediately after its final ACK, even in the same TLS read.
/// End buffering at the preceding ready barrier, before sending our ACK.
pub fn saved<S: Read + Write>(stream: BufReader<&mut S>, host: bool) -> Result<()> {
    const ACK: &[u8; 5] = b"saved";
    ensure!(
        stream.buffer().is_empty(),
        "同期完了前に予期しないデータを受信した"
    );
    let stream = stream.into_inner();
    let send = |stream: &mut S| -> Result<()> {
        stream.write_all(ACK)?;
        stream.flush()?;
        Ok(())
    };
    if host {
        send(stream)?;
    }
    let received = read::<5>(stream)?;
    if !host {
        send(stream)?;
    }
    ensure!(&received == ACK, "同期内容の確認に失敗した");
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
    policy: Option<Policy>,
    one_way: Option<OneWay>,
}

impl Hello {
    pub fn new(options: &Options, root: &Root) -> Self {
        Self {
            id: root.id,
            host: options.is_host,
            mode: options.mode,
            selection: root.selection.clone(),
            gitignore: options.gitignore,
            policy: options.policy,
            one_way: options.one_way,
        }
    }

    pub fn write(&self, w: &mut dyn Write) -> Result<()> {
        let mut flags = if self.gitignore { GITIGNORE } else { 0 };
        if let Some(policy) = self.policy {
            if let Some(settings) = self.one_way {
                settings.validate()?;
                w.write_all(ONE_WAY_MAGIC)?;
                w.write_all(&settings.days.unwrap_or_default().to_le_bytes())?;
                w.write_all(&settings.max_bytes.unwrap_or_default().to_le_bytes())?;
                w.write_all(&[u8::from(settings.mirror_deletes)])?;
            } else {
                w.write_all(POLICY_MAGIC)?;
            }
            if policy.exclude_git {
                flags |= EXCLUDE_GIT;
            }
            if policy.source_is_host {
                flags |= HOST_SOURCE;
            }
            if policy.prefer_source {
                flags |= PREFER_SOURCE;
            }
        } else {
            ensure!(self.one_way.is_none(), "片方向の同期設定を照合できない");
            w.write_all(MAGIC)?;
        }
        w.write_all(&[u8::from(self.host), self.mode as u8 | flags])?;
        w.write_all(&self.id)?;
        write_name(w, self.selection.as_deref().unwrap_or(""))
    }

    pub fn read(r: &mut dyn Read) -> Result<Self> {
        let magic = read::<8>(r)?;
        ensure!(
            &magic == MAGIC || &magic == POLICY_MAGIC || &magic == ONE_WAY_MAGIC,
            "相手の同期プロトコルに対応していない"
        );
        let one_way = if &magic == ONE_WAY_MAGIC {
            let days = u32::from_le_bytes(read(r)?);
            let max_bytes = u64::from_le_bytes(read(r)?);
            let [mirror] = read(r)?;
            ensure!(mirror <= 1, "削除の同期設定が不正");
            let settings = OneWay {
                days: (days > 0).then_some(days),
                max_bytes: (max_bytes > 0).then_some(max_bytes),
                mirror_deletes: mirror == 1,
            };
            settings.validate()?;
            Some(settings)
        } else {
            None
        };
        let [host, mode] = read(r)?;
        ensure!(host <= 1, "端末の役割が不正");
        let gitignore = mode & GITIGNORE != 0;
        let policy = (&magic != MAGIC).then_some(Policy {
            source_is_host: mode & HOST_SOURCE != 0,
            exclude_git: mode & EXCLUDE_GIT != 0,
            prefer_source: mode & PREFER_SOURCE != 0,
        });
        let flags = if policy.is_some() {
            GITIGNORE | EXCLUDE_GIT | HOST_SOURCE | PREFER_SOURCE
        } else {
            GITIGNORE
        };
        let mode = match mode & !flags {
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
            policy,
            one_way,
        })
    }

    pub fn negotiate<'a>(&'a self, other: &'a Self) -> Result<Option<&'a str>> {
        ensure!(self.host != other.host, "両端末が同じ役割になっている");
        ensure!(
            self.policy == other.policy
                && self.one_way == other.one_way
                && (self.policy.is_none() || self.gitignore == other.gitignore),
            "同期元または同期設定が一致しない"
        );
        ensure!(
            self.mode == other.mode,
            "同期方向が一致しない。両端末で同じ方向を選択"
        );
        if let Some(policy) = self.policy {
            ensure!(
                self.mode == Mode::Both
                    || policy.source_is_host == (self.mode == Mode::HostToGuest),
                "同期元と送信側が一致しない"
            );
        }
        ensure!(
            self.one_way.is_none()
                || (self.mode != Mode::Both
                    && self.selection.is_none()
                    && other.selection.is_none()),
            "片方向のフォルダー同期でのみ利用できる設定がある"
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

/// Both links must be new to apply the initial priority. A relay comparison
/// additionally requires matching freshness states and exact relay scope.
pub fn history<S: Read + Write>(
    stream: &mut BufReader<&mut S>,
    host: bool,
    new: bool,
    relay: Option<Digest>,
) -> Result<(bool, bool)> {
    let mut state = [0u8; 34];
    state[0] = u8::from(new);
    if let Some(scope) = relay {
        state[1] = 1;
        state[2..].copy_from_slice(&scope);
    }
    let other = exchange(stream, host, |w| Ok(w.write_all(&state)?), read::<34>)?;
    ensure!(other[0] <= 1 && other[1] <= 1, "同期履歴の状態が不正");
    Ok((new && other[0] == 1, relay.is_some() && state == other))
}

impl Previous {
    /// The low bit retains the v1 format. The second bit is only legal
    /// after a successful relay-history negotiation.
    pub fn flags(self) -> u8 {
        u8::from(self.direct.is_some()) | (u8::from(self.relay.is_some()) << 1)
    }

    pub fn write(self, w: &mut dyn Write) -> Result<()> {
        if let Some(hash) = self.direct {
            w.write_all(&hash)?;
        }
        if let Some(hash) = self.relay {
            w.write_all(&hash)?;
        }
        Ok(())
    }

    pub fn read(r: &mut dyn Read, flags: u8, relay: bool) -> Result<Self> {
        ensure!(flags <= if relay { 3 } else { 1 }, "同期履歴の指定が不正");
        Ok(Self {
            direct: (flags & 1 != 0).then(|| read(r)).transpose()?,
            relay: (flags & 2 != 0).then(|| read(r)).transpose()?,
        })
    }
}

pub fn write_manifest(
    w: &mut dyn Write,
    manifest: &Manifest,
    preapproved: bool,
    header_only: bool,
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
                let deferred = u8::from(file.deferred.is_some()) << 2;
                w.write_all(&[1 + file.previous.flags() + deferred])?;
                w.write_all(&file.size.to_le_bytes())?;
                if header_only {
                    file.previous.write(w)?;
                    continue;
                }
                w.write_all(&file.hash)?;
                file.previous.write(w)?;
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
    relay: bool,
    header_only: bool,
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
            1..=8 if header_only || kind <= 4 => {
                let size = u64::from_le_bytes(read(r)?);
                let count = budget.blocks(size)?;
                let hash = if header_only { [0; 32] } else { read(r)? };
                let previous = Previous::read(r, (kind - 1) & 3, relay)?;
                let mut blocks = vec![[0u8; 32]; if header_only { 0 } else { count }];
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
                    identity: None,
                    deferred: (kind > 4).then(std::sync::OnceLock::new),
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

/// Fast sync v1. All lists are in the approved BTree order. Counts and
/// lengths are derived from the bounded headers, never from a data frame.
pub fn digests<S: Read + Write>(
    stream: &mut BufReader<&mut S>,
    host: bool,
    mine: &Manifest,
    peer: &mut Manifest,
    cancel: &AtomicBool,
) -> Result<()> {
    exchange(
        stream,
        host,
        |w| {
            for entry in mine.values() {
                check(cancel)?;
                if let Entry::File(file) = entry
                    && file.deferred.is_none()
                {
                    w.write_all(&file.hash)?;
                }
            }
            Ok(())
        },
        |r| {
            for entry in peer.values_mut() {
                check(cancel)?;
                if let Entry::File(file) = entry
                    && file.deferred.is_none()
                {
                    file.hash = read(r)?;
                }
            }
            Ok(())
        },
    )?;
    // Equal content already has local block hashes. For a missing destination
    // also supply the index if the source could not defer its read.
    let needs = |path: &str, file: &Record, other: &Manifest| {
        file.size > crate::BLOCK as u64
            && file.deferred.is_none()
            && !matches!(other.get(path), Some(Entry::File(f)) if f.hash == file.hash)
    };
    let outgoing: Vec<_> = mine
        .iter()
        .filter_map(|(path, entry)| match entry {
            Entry::File(f) if needs(path, f, peer) => Some(f),
            _ => None,
        })
        .collect();
    let incoming: Vec<_> = peer
        .iter_mut()
        .filter_map(|(path, entry)| match entry {
            Entry::File(f) if needs(path, f, mine) => Some(f),
            _ => None,
        })
        .collect();
    if outgoing.is_empty() && incoming.is_empty() {
        return Ok(());
    }
    exchange(
        stream,
        host,
        |w| {
            for f in outgoing {
                for chunk in f.blocks.chunks(1024) {
                    check(cancel)?;
                    w.write_all(chunk.as_flattened())?;
                }
            }
            Ok(())
        },
        |r| {
            for f in incoming {
                f.blocks
                    .resize(f.size.div_ceil(crate::BLOCK as u64) as usize, [0; 32]);
                for chunk in f.blocks.chunks_mut(1024) {
                    check(cancel)?;
                    r.read_exact(chunk.as_flattened_mut())?;
                }
            }
            Ok(())
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn final_ack_leaves_coalesced_receipt_times_for_the_caller() -> Result<()> {
        struct Session {
            incoming: &'static [u8],
            sent: Vec<u8>,
            first: usize,
        }
        impl Read for Session {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let limit = std::mem::replace(&mut self.first, usize::MAX).min(buf.len());
                self.incoming.read(&mut buf[..limit])
            }
        }
        impl Write for Session {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.sent.write(bytes)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        for first in [usize::MAX, 1, 2, 3, 4, 5] {
            let mut session = Session {
                incoming: b"saved12345678",
                sent: vec![],
                first,
            };
            saved(BufReader::new(&mut session), true)?;
            assert_eq!(session.sent, b"saved");
            assert_eq!(session.incoming, b"12345678");
        }
        Ok(())
    }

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
    fn matching_whole_hashes_skip_both_block_lists() -> Result<()> {
        let cancel = AtomicBool::new(false);
        let mut bytes = header(1, "same", 1);
        bytes.extend((crate::BLOCK as u64 + 1).to_le_bytes());
        let mut peer = read_manifest(&mut bytes.as_slice(), None, None, false, true, &cancel)?;
        bytes.extend([7; 32]);
        bytes.extend([8; 64]);
        let mine = read_manifest(&mut bytes.as_slice(), None, None, false, false, &cancel)?;
        // Host writes its digest, then reads the peer's from the next 32 bytes.
        let mut stream = std::io::Cursor::new([[0; 32], [7; 32]].concat());
        digests(
            &mut BufReader::new(&mut stream),
            true,
            &mine,
            &mut peer,
            &cancel,
        )?;
        assert_eq!(stream.into_inner(), [7; 64]);
        assert!(
            matches!(&peer["same"], Entry::File(f) if f.hash == [7; 32] && f.blocks.is_empty())
        );
        Ok(())
    }

    #[test]
    fn filtering_is_explicit_and_keeps_unfiltered_hello_bytes() -> Result<()> {
        let mut hello = Hello {
            id: [7; 32],
            host: true,
            mode: Mode::GuestToHost,
            selection: None,
            gitignore: false,
            policy: None,
            one_way: None,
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
    fn relay_history_requires_agreement_and_cannot_override_a_different_shared_base() -> Result<()>
    {
        let both = Previous {
            direct: Some([5; 32]),
            relay: Some([7; 32]),
        };
        let mut bytes = Vec::new();
        both.write(&mut bytes)?;
        assert!(Previous::read(&mut bytes.as_slice(), both.flags(), false).is_err());
        assert!(Previous::read(&mut bytes.as_slice(), 4, true).is_err());
        assert!(Previous::read(&mut &bytes[..63], both.flags(), true).is_err());
        let remote = Previous::read(&mut bytes.as_slice(), both.flags(), true)?;
        assert_eq!(remote.common(both), both.relay);
        assert_eq!(
            remote.common(Previous {
                relay: Some([8; 32]),
                ..both
            }),
            both.direct
        );
        assert_eq!(
            remote.common(Previous {
                direct: None,
                relay: Some([8; 32])
            }),
            None
        );
        Ok(())
    }

    #[test]
    fn filtered_manifests_cannot_add_paths_or_change_types() -> Result<()> {
        let cancel = AtomicBool::new(false);
        let approved = || Some(Paths::from([("folder".to_owned(), true)]));
        let mut data = 1u32.to_le_bytes().to_vec();
        data.push(0);
        let good = read_manifest(
            &mut data.as_slice(),
            None,
            approved(),
            false,
            false,
            &cancel,
        )?;
        assert!(matches!(good.get("folder"), Some(Entry::Dir)));
        data[4] = 1;
        data.extend_from_slice(&[0; 40]);
        assert!(
            read_manifest(
                &mut data.as_slice(),
                None,
                approved(),
                false,
                false,
                &cancel
            )
            .is_err()
        );
        data[0] = 2;
        assert!(
            read_manifest(
                &mut data.as_slice(),
                None,
                approved(),
                false,
                false,
                &cancel
            )
            .is_err()
        );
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
            assert!(
                read_manifest(&mut data.as_slice(), None, None, false, false, &cancel).is_err()
            );
        }
        let data = header(1, "injected", 0);
        assert!(
            read_manifest(
                &mut data.as_slice(),
                Some("only"),
                None,
                false,
                false,
                &cancel
            )
            .is_err()
        );
        assert!(
            read_manifest(
                &mut data.as_slice(),
                Some("injected"),
                None,
                false,
                false,
                &cancel
            )
            .is_err()
        );
    }
}
