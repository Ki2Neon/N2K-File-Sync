//! N2K's transport-independent, authenticated sync channel.
//!
//! [`establish`] returns a [`PendingSession`] without application I/O. Match
//! a stored fingerprint or complete [`verify_code`] / [`confirm_qr`] before
//! transferring data. The caller sets deadlines and owns the trust store.

use std::{
    io::{self, Read, Write},
    path::Path,
};

use anyhow::{Context, Result, ensure};

mod identity;
mod pairing;
mod registration;
mod routing;
pub mod storage;
mod tls;

#[cfg(target_os = "android")]
pub use identity::android::install_android_keystore;
#[cfg(any(target_os = "linux", target_vendor = "apple"))]
pub use identity::vault::install_identity_store;
#[cfg(target_os = "linux")]
pub use identity::vault::install_password_prompt;

pub use pairing::check_name;
pub use registration::{CODE_LENGTH, confirm_qr, verify_code};
pub use routing::{Enrollment, Incoming};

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

/// Check the TLS identity and agree to continue. Approval alone does not
/// grant access to the byte stream. Only a placeholder name goes on the wire.
/// Use a blocking, ordered transport.
pub fn establish<S: Read + Write>(
    stream: S,
    is_host: bool,
    state_dir: &Path,
    name: &str,
    approve: impl FnOnce(&Peer) -> bool,
) -> Result<PendingSession<S>> {
    establish_with(stream, is_host, state_dir, name, |_| Ok(false), approve)
}

/// Reveal the local name only to an already registered TLS identity. The
/// callback receives its verified fingerprint at the end of the TLS phase.
pub fn establish_with<S: Read + Write>(
    stream: S,
    is_host: bool,
    state_dir: &Path,
    name: &str,
    registered: impl FnOnce(&str) -> Result<bool>,
    approve: impl FnOnce(&Peer) -> bool,
) -> Result<PendingSession<S>> {
    check_name(name)?;
    let local = identity::load(state_dir).context("端末鍵を読み込めなかった")?;
    let local_id = local.id;
    let mut channel =
        tls::Channel::open(stream, is_host, local).context("耐量子 TLS 接続を確立できなかった")?;
    let greeting = if registered(&hex::encode(channel.peer_id))? {
        name
    } else {
        "N2K"
    };
    let peer = pairing::confirm(&mut channel, is_host, local_id, greeting, approve)?;
    Ok(PendingSession {
        peer,
        channel,
        is_host,
        local_id,
        local_name: name.to_owned(),
    })
}

/// Only the registration request or a stored fingerprint can be used here.
///
/// ```compile_fail
/// use std::io::{Read, Write};
/// fn read_before_registration<S: Read + Write>(mut p: n2k_secure::PendingSession<S>) {
///     p.read_exact(&mut [0]).unwrap();
/// }
/// ```
/// ```compile_fail
/// use std::io::{Read, Write};
/// fn write_before_registration<S: Read + Write>(mut p: n2k_secure::PendingSession<S>) {
///     p.write_all(b"private").unwrap();
/// }
/// ```
pub struct PendingSession<S> {
    peer: Peer,
    local_name: String,
    channel: tls::Channel<S>,
    is_host: bool,
    local_id: identity::Id,
}

impl<S> PendingSession<S> {
    pub fn peer(&self) -> &Peer {
        &self.peer
    }

    /// Compare against the full ID from the local registration, never an ID
    /// supplied by the connection itself.
    pub fn authenticate(self, pinned: &str) -> Result<Session<S>> {
        ensure!(self.peer.id == pinned, "登録済みの端末鍵と一致しない");
        Ok(self.authenticated())
    }

    fn authenticated(self) -> Session<S> {
        Session {
            peer: self.peer,
            local_name: self.local_name,
            channel: self.channel,
            is_host: self.is_host,
            finished: false,
        }
    }
}

/// A pinned or successfully enrolled peer. The application must also
/// authorize the exact target, direction and grant before file transfer.
///
/// ```compile_fail
/// fn replace_peer<S>(s: &mut n2k_secure::Session<S>) {
///     s.peer().id.clear();
/// }
/// ```
pub struct Session<S> {
    peer: Peer,
    local_name: String,
    channel: tls::Channel<S>,
    is_host: bool,
    finished: bool,
}

impl<S> Session<S> {
    /// Send this in the authenticated registration offer or acceptance.
    pub fn local_name(&self) -> &str {
        &self.local_name
    }

    pub fn peer(&self) -> &Peer {
        &self.peer
    }
}

impl<S: Read + Write> Session<S> {
    /// Batch bulk USB transfers after authentication. The caller must still
    /// flush at every turn boundary and finish the session on success.
    pub fn enable_usb_batching(&mut self) {
        self.channel.enable_usb_batching();
    }

    /// Call at both ends after a successful sync. Wait for the peer's TLS
    /// close_notify and reject any trailing data or truncated connection.
    /// On error or cancellation drop the stream instead.
    pub fn finish(&mut self) -> io::Result<()> {
        if !self.finished {
            self.channel.close(self.is_host)?;
            self.finished = true;
        }
        Ok(())
    }
}

impl<S: Read + Write> Read for Session<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.finished || buf.is_empty() {
            return Ok(0);
        }
        self.channel.read(buf)
    }
}

impl<S: Read + Write> Write for Session<S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.finished {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        self.channel.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.channel.flush()
    }
}
