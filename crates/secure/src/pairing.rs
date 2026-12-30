//! Compare a fresh, mutually contributed short authentication string.

use std::io::{Read, Write};

use anyhow::{Context, Result, ensure};
use aws_lc_rs::rand;

use crate::{Peer, identity::Id, tls::Channel};

// RFC 5705 section 4 reserves this label prefix for private applications.
const COMMIT: &[u8] = b"EXPERIMENTAL-N2K-v1-guest-commitment";
const COMPARE: &[u8] = b"EXPERIMENTAL-N2K-v1-display-code";
const MAX_NAME: usize = 128;
const NONCE: usize = 32;

/// Validate a display name, including a name learned after registration.
pub fn check_name(name: &str) -> Result<()> {
    ensure!(
        !name.trim().is_empty()
            && name.len() <= MAX_NAME
            && !name.chars().any(|c| c.is_control()
                || matches!(c,
                '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' |
                '\u{2066}'..='\u{2069}' | '\u{feff}')),
        "端末名は制御文字を含まない 1〜128 バイトの文字列にする"
    );
    Ok(())
}

fn hello(name: &str) -> Result<Vec<u8>> {
    check_name(name)?;
    let mut bytes = vec![0; NONCE];
    rand::fill(&mut bytes)?;
    bytes.push(name.len() as u8);
    bytes.extend_from_slice(name.as_bytes());
    Ok(bytes)
}

fn receive_hello(stream: &mut impl Read) -> Result<Vec<u8>> {
    let mut bytes = vec![0; NONCE + 1];
    stream.read_exact(&mut bytes)?;
    let len = usize::from(bytes[NONCE]);
    ensure!((1..=MAX_NAME).contains(&len), "相手の端末名の長さが不正");
    bytes.resize(NONCE + 1 + len, 0);
    stream.read_exact(&mut bytes[NONCE + 1..])?;
    check_name(std::str::from_utf8(&bytes[NONCE + 1..])?)?;
    Ok(bytes)
}

pub(super) fn send(stream: &mut impl Write, bytes: &[u8]) -> Result<()> {
    stream.write_all(bytes)?;
    stream.flush()?;
    Ok(())
}

fn expect_ok(stream: &mut impl Read) -> Result<()> {
    let mut flag = [0];
    stream
        .read_exact(&mut flag)
        .context("相手の承認前に接続が終了した")?;
    ensure!(flag == [1], "相手が接続を承認しなかった");
    Ok(())
}

fn display_code(bytes: [u8; 8]) -> String {
    let n = u64::from_be_bytes(bytes) % 1_000_000_000_000;
    format!(
        "{:04} {:04} {:04}",
        n / 100_000_000,
        n / 10_000 % 10_000,
        n % 10_000
    )
}

pub(super) fn confirm<S: Read + Write>(
    channel: &mut Channel<S>,
    is_host: bool,
    local_id: Id,
    name: &str,
    approve: impl FnOnce(&Peer) -> bool,
) -> Result<Peer> {
    let local = hello(name)?;
    let ids = if is_host {
        [local_id, channel.peer_id]
    } else {
        [channel.peer_id, local_id]
    };
    let ids = ids.as_flattened();
    // Each side commits to its random contribution before seeing the other's.
    // Distinct TLS exporter labels bind both values to this connection.
    let remote = if is_host {
        let mut commitment = [0; 32];
        channel.read_exact(&mut commitment)?;
        send(channel, &local)?;
        let guest = receive_hello(channel)?;
        let expected = channel.export::<32>(COMMIT, &[ids, &guest].concat())?;
        ensure!(expected == commitment, "端末の照合情報が一致しない");
        send(channel, &[1])?;
        guest
    } else {
        let commitment = channel.export::<32>(COMMIT, &[ids, &local].concat())?;
        send(channel, &commitment)?;
        let host = receive_hello(channel)?;
        send(channel, &local)?;
        expect_ok(channel)?;
        host
    };
    let context = if is_host {
        [ids, &local, &remote].concat()
    } else {
        [ids, &remote, &local].concat()
    };
    let peer = Peer {
        id: hex::encode(channel.peer_id),
        name: std::str::from_utf8(&remote[NONCE + 1..])?.to_owned(),
        code: display_code(channel.export(COMPARE, &context)?),
    };

    let approved = approve(&peer);
    // A host-side USB OUT transfer may not complete until Android reads it.
    // Always let the guest speak first, including when both screens decline.
    if is_host {
        expect_ok(channel)?;
    }
    send(channel, &[u8::from(approved)])?;
    ensure!(approved, "接続を承認しなかった");
    if !is_host {
        expect_ok(channel)?;
    }
    Ok(peer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity;
    use std::{
        net::{TcpListener, TcpStream},
        thread,
        time::Duration,
    };
    use tempfile::tempdir;

    #[test]
    fn limit_names_by_utf8_bytes_and_reject_display_control_characters() {
        let name = format!("{}12", "あ".repeat(42));
        let packet = hello(&name).unwrap();
        assert_eq!(receive_hello(&mut packet.as_slice()).unwrap(), packet);
        assert!(hello(&(name + "3")).is_err());
        for name in ["", "　", "pc\nok", "a\0b", "pc\u{202e}ok", "a\u{2067}b"] {
            assert!(hello(name).is_err());
        }
        for suffix in [&[0u8][..], &[255], &[2, b'a'], &[1, 255], &[1, 0]] {
            let packet = [&[0; NONCE][..], suffix].concat();
            assert!(receive_hello(&mut packet.as_slice()).is_err());
        }
        assert_eq!(display_code([0; 8]), "0000 0000 0000");
        assert_eq!(
            display_code(1_000_000_000_001u64.to_be_bytes()),
            "0000 0000 0001"
        );
    }

    #[test]
    fn changed_contribution_rejected_before_confirmation() {
        let root = tempdir().unwrap();
        let a = identity::load(&root.path().join("a")).unwrap();
        let b = identity::load(&root.path().join("b")).unwrap();
        let ids = [a.id, b.id];
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let outgoing = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let incoming = listener.accept().unwrap().0;
        for socket in [&incoming, &outgoing] {
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
        }
        let host = thread::spawn(move || {
            let mut host = Channel::open(incoming, true, a).unwrap();
            confirm(&mut host, true, ids[0], "host", |_| {
                panic!("unexpected prompt")
            })
        });
        let mut guest = Channel::open(outgoing, false, b).unwrap();
        let mut guest_hello = hello("guest").unwrap();
        let commitment = guest
            .export::<32>(COMMIT, &[ids.as_flattened(), &guest_hello].concat())
            .unwrap();
        send(&mut guest, &commitment).unwrap();
        receive_hello(&mut guest).unwrap();
        guest_hello[0] ^= 1;
        send(&mut guest, &guest_hello).unwrap();
        let error = host.join().unwrap().unwrap_err();
        assert!(error.to_string().contains("一致しない"));
    }
}
