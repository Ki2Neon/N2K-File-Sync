//! N2K's transport-independent, authenticated sync channel.
//!
//! Only [`establish`] can create a [`Session`]. The caller is responsible for
//! transport timeouts and a private state directory. Authenticate new devices
//! by comparing both screens, [`verify_code`] or [`confirm_qr`]. Pin the full
//! [`Peer::id`] for subsequent connections.

use std::{
    io::{self, Read, Write},
    path::Path,
};

use anyhow::{Context, Result};

mod identity;
mod pairing;
mod registration;
mod tls;

pub use registration::{confirm_qr, verify_code};

/// Identity verified by mutual TLS. The device name is chosen by the peer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Peer {
    /// Lowercase hex SHA-256 of the peer's ML-DSA-65 SubjectPublicKeyInfo.
    pub id: String,
    pub name: String,
    /// Fresh per connection. Compare **all** digits on both devices.
    pub code: String,
}

/// Return the device key fingerprint, creating the key on first use.
pub fn local_id(state_dir: &Path) -> Result<String> {
    Ok(hex::encode(identity::load(state_dir)?.id))
}

/// Encrypt, authenticate and require both parties' approval before returning.
///
/// The host acts as TLS server. `stream` must provide blocking, ordered bytes.
/// A rejected or broken connection consumes the stream and yields no session.
/// If the callback admits an unknown peer for enrollment, exchange only public
/// routing information until [`verify_code`] or [`confirm_qr`] succeeds.
pub fn establish<S: Read + Write>(
    stream: S,
    is_host: bool,
    state_dir: &Path,
    name: &str,
    approve: impl FnOnce(&Peer) -> bool,
) -> Result<Session<S>> {
    pairing::check_name(name)?;
    let local = identity::load(state_dir).context("端末鍵を読み込めなかった")?;
    let local_id = local.id;
    let mut channel =
        tls::Channel::open(stream, is_host, local).context("耐量子 TLS 接続を確立できなかった")?;
    let peer = pairing::confirm(&mut channel, is_host, local_id, name, approve)?;
    Ok(Session {
        peer,
        channel,
        is_host,
        local_id,
        state: State::Open,
    })
}

/// A stream usable only after authentication and approval.
pub struct Session<S> {
    pub peer: Peer,
    channel: tls::Channel<S>,
    is_host: bool,
    local_id: identity::Id,
    state: State,
}

#[derive(PartialEq)]
enum State {
    Open,
    Registered,
    Rejected,
    Finished,
}

impl<S: Read + Write> Session<S> {
    /// Batch bulk USB transfers after authentication. The caller must still
    /// flush at every turn boundary and finish the session on success.
    pub fn enable_usb_batching(&mut self) {
        self.channel.enable_usb_batching();
    }

    fn check_access(&self) -> io::Result<()> {
        if self.state == State::Rejected {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }

    /// Call at both ends after a successful sync. Wait for the peer's TLS
    /// close_notify and reject any trailing data or truncated connection.
    /// On error or cancellation drop the stream instead.
    pub fn finish(&mut self) -> io::Result<()> {
        self.check_access()?;
        if self.state != State::Finished {
            self.channel.close(self.is_host)?;
            self.state = State::Finished;
        }
        Ok(())
    }
}

impl<S: Read + Write> Read for Session<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.check_access()?;
        if self.state == State::Finished || buf.is_empty() {
            return Ok(0);
        }
        self.channel.read(buf)
    }
}

impl<S: Read + Write> Write for Session<S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.check_access()?;
        if self.state == State::Finished {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        self.channel.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.check_access()?;
        self.channel.flush()
    }
}
