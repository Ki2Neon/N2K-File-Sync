//! Prove the invitation on this authenticated TLS connection. The sync layer
//! checks invitation expiry, attempt limits and pins before disclosing data.

use std::io::{Read, Write};

use anyhow::{Context, Result, ensure};
use aws_lc_rs::{hmac, rand};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use zeroize::Zeroizing;

use crate::{Enrollment, Session, identity::Id, pairing::send, tls::Channel};

const CODE: &[u8] = b"EXPERIMENTAL-N2K-v1-code";
const INVITE: &[u8] = b"EXPERIMENTAL-N2K-v1-qr-invite";
const IMAGE: &[u8] = b"EXPERIMENTAL-N2K-v1-qr-image";
const CONFIRM: &[u8] = b"EXPERIMENTAL-N2K-v1-qr-confirm";
const PREFIX: &str = "N2K2:";
// SPAKE2 Ed25519 messages and tagged HMAC-SHA256 proofs have the same
// fixed size. Even mismatched methods will not wait for a longer frame.
const FRAME: usize = 33;

/// Number of uppercase ASCII letters or digits in a PC invitation.
pub const CODE_LENGTH: usize = 8;

/// Verify a single-use, random eight-character PC code (`[A-Z0-9]{8}`) using
/// SPAKE2 with TLS-bound key confirmation. The caller must bound the lifetime
/// and total attempts of each invitation, including across connections.
/// Drop the session on any error. Never use the code as a persistent key.
pub fn verify_code<S: Read + Write>(session: Enrollment<S>, code: &str) -> Result<Session<S>> {
    register(session, |registration| {
        ensure!(
            code.len() == CODE_LENGTH
                && code
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()),
            "コードは半角の英大文字と数字で {CODE_LENGTH} 文字入力する"
        );
        let password = Password::new(code.as_bytes());
        let guest = Identity::new(&registration.ids[1]);
        let host = Identity::new(&registration.ids[0]);
        let (exchange, local) = if registration.is_host {
            Spake2::<Ed25519Group>::start_b(&password, &guest, &host)
        } else {
            Spake2::<Ed25519Group>::start_a(&password, &guest, &host)
        };
        if !registration.is_host {
            send(registration.channel, &local)?;
        }
        let mut remote = [0; FRAME];
        registration.channel.read_exact(&mut remote)?;
        let shared = Zeroizing::new(
            exchange
                .finish(&remote)
                .map_err(|_| anyhow::anyhow!("接続コードを照合できなかった"))?,
        );
        if registration.is_host {
            send(registration.channel, &local)?;
        }
        let key = hmac::Key::new(hmac::HMAC_SHA256, &shared);
        registration
            .prove(&key, CODE, b'C')
            .context("登録コードが一致しないか接続が切れた")
    })
}

/// Confirm two consecutive QR scans. `invitation` is the first QR's random
/// 256-bit secret as 64 lowercase hex digits. The guest must also pin the
/// host's full device ID from that QR before calling this function.
///
/// Only after the first secret is verified, the host calls `show_or_scan`
/// with the second QR's ASCII payload and ignores its return value. The
/// guest passes an empty string and expects the scanned payload in return.
/// Bound both callback and transport timeouts. Drop the session on error.
pub fn confirm_qr<S: Read + Write>(
    session: Enrollment<S>,
    invitation: &str,
    show_or_scan: impl FnOnce(&str) -> Result<String>,
) -> Result<Session<S>> {
    register(session, |registration| {
        let first = decode_hex(invitation)?;
        let key = hmac::Key::new(hmac::HMAC_SHA256, &first[..]);
        registration
            .prove(&key, INVITE, b'1')
            .context("接続用 QR コードを確認できなかった")?;
        let binding = registration.challenge(IMAGE, true)?;
        let second = if registration.is_host {
            let mut secret = Zeroizing::new([0; 32]);
            rand::fill(&mut secret[..])?;
            let input = image_input(binding, &secret);
            let tag = hmac::sign(&key, &input[..]);
            let mut qr = Zeroizing::new([0u8; 134]);
            qr[..5].copy_from_slice(PREFIX.as_bytes());
            hex::encode_to_slice(&secret[..], &mut qr[5..69])?;
            qr[69] = b':';
            hex::encode_to_slice(tag, &mut qr[70..])?;
            let _ignored = Zeroizing::new(show_or_scan(std::str::from_utf8(&qr[..])?)?);
            secret
        } else {
            let qr = Zeroizing::new(show_or_scan("")?);
            let (secret, tag) = qr
                .strip_prefix(PREFIX)
                .and_then(|s| s.split_once(':'))
                .context("確認用 QR コードの形式が不正")?;
            let secret = decode_hex(secret)?;
            let tag = decode_hex(tag)?;
            let input = image_input(binding, &secret);
            hmac::verify(&key, &input[..], &tag[..])
                .context("この接続の確認用 QR コードと一致しない")?;
            secret
        };
        let key = hmac::Key::new(hmac::HMAC_SHA256, &second[..]);
        registration
            .prove(&key, CONFIRM, b'2')
            .context("確認用 QR コードを照合できなかった")
    })
}

fn decode_hex(value: &str) -> Result<Zeroizing<[u8; 32]>> {
    ensure!(
        value.len() == 64
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "QR コードの形式が不正"
    );
    let mut bytes = Zeroizing::new([0; 32]);
    hex::decode_to_slice(value, &mut bytes[..])?;
    Ok(bytes)
}

fn image_input(binding: [u8; 32], secret: &[u8; 32]) -> Zeroizing<[u8; 64]> {
    let mut input = Zeroizing::new([0; 64]);
    input[..32].copy_from_slice(&binding);
    input[32..].copy_from_slice(secret);
    input
}

struct Registration<'a, S> {
    channel: &'a mut Channel<S>,
    is_host: bool,
    ids: [Id; 2],
}

fn register<S: Read + Write>(
    session: Enrollment<S>,
    check: impl FnOnce(&mut Registration<'_, S>) -> Result<()>,
) -> Result<Session<S>> {
    let Enrollment(mut session) = session;
    let ids = if session.is_host {
        [session.local_id, session.channel.peer_id]
    } else {
        [session.channel.peer_id, session.local_id]
    };
    check(&mut Registration {
        channel: &mut session.channel,
        is_host: session.is_host,
        ids,
    })?;
    Ok(session.authenticated())
}

impl<S: Read + Write> Registration<'_, S> {
    fn challenge(&self, label: &[u8], from_host: bool) -> Result<[u8; 32]> {
        let mut context = [0; 65];
        context[..64].copy_from_slice(self.ids.as_flattened());
        context[64] = u8::from(from_host);
        self.channel.export(label, &context)
    }

    fn prove(&mut self, key: &hmac::Key, label: &[u8], phase: u8) -> Result<()> {
        let own = self.challenge(label, self.is_host)?;
        let peer = self.challenge(label, !self.is_host)?;
        let mut local = [phase; FRAME];
        local[1..].copy_from_slice(hmac::sign(key, &own).as_ref());
        // Guest first on every round, including blocking USB transports.
        if !self.is_host {
            send(self.channel, &local)?;
        }
        let mut remote = [0; FRAME];
        self.channel.read_exact(&mut remote)?;
        if remote[0] != phase || hmac::verify(key, &peer, &remote[1..]).is_err() {
            if self.is_host {
                let _ = send(self.channel, &[0; FRAME]);
            }
            anyhow::bail!("相手の接続情報が一致しない");
        }
        if self.is_host {
            send(self.channel, &local)?;
        }
        Ok(())
    }
}
