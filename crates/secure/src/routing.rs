//! The only unauthenticated application frame is a public invitation handle.
//! A registered device can also enroll another target over a new connection.
use std::io::{Read, Write};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::{PendingSession, Session, pairing::send};

const REQUEST_MAX: usize = 128;
const CONTROL_MAX: usize = 8192;
// Keep the existing TLS and registered-session formats. A new registration
// must agree on the post-proof name exchange before either side starts it.
const PAIR_READY: &[u8; 8] = b"N2K/2 OK";
const UPDATE_REQUIRED: &str =
    "相手の登録方式を確認できない。両方の端末で N2K を更新してから、もう一度登録する。";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum Request {
    PairV2 {
        handle: String,
        can_offer: bool,
    },
    #[serde(skip_serializing)]
    Pair {
        handle: String,
        #[serde(default, rename = "can_offer")]
        _can_offer: bool,
    },
}

fn check_handle(handle: &str) -> Result<()> {
    ensure!(
        handle.len() == 32
            && handle
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "登録用の識別子が不正"
    );
    Ok(())
}

/// The invitation handle has been exchanged. Only one proof can be attempted.
///
/// ```compile_fail
/// use std::io::{Read, Write};
/// fn retry<S: Read + Write>(p: n2k_secure::Enrollment<S>) {
///     let _ = n2k_secure::verify_code(p, "");
///     let _ = n2k_secure::verify_code(p, "");
/// }
/// ```
pub struct Enrollment<S>(pub(super) PendingSession<S>);

pub enum Incoming<S> {
    /// Reject the legacy request without granting access to a session.
    /// The host can display an upgrade hint for the matching invitation.
    LegacyPair { handle: String },
    Pair {
        enrollment: Enrollment<S>,
        handle: String,
        can_offer: bool,
    },
    /// The first length-prefixed control message of a pinned device.
    Registered(Session<S>, Zeroizing<Vec<u8>>),
}

impl<S: Read + Write> PendingSession<S> {
    pub fn request_pairing(mut self, handle: &str, can_offer: bool) -> Result<Enrollment<S>> {
        ensure!(!self.is_host, "接続側から登録を開始する");
        check_handle(handle)?;
        let request = Request::PairV2 {
            handle: handle.to_owned(),
            can_offer,
        };
        let bytes = serde_json::to_vec(&request)?;
        ensure!(bytes.len() <= REQUEST_MAX, "登録情報が大きすぎる");
        self.channel
            .write_all(&(bytes.len() as u32).to_be_bytes())?;
        send(&mut self.channel, &bytes)?;
        let mut ready = [0; PAIR_READY.len()];
        self.channel
            .read_exact(&mut ready)
            .context(UPDATE_REQUIRED)?;
        ensure!(&ready == PAIR_READY, UPDATE_REQUIRED);
        Ok(Enrollment(self))
    }

    /// Pass None for an unregistered peer. No other frame is exposed unless
    /// the TLS identity matches a fingerprint stored by the host.
    pub fn receive(mut self, pinned: Option<&str>) -> Result<Incoming<S>> {
        ensure!(self.is_host, "待ち受け側で登録要求を受信する");
        let mut header = [0; 4];
        self.channel.read_exact(&mut header)?;
        let size = u32::from_be_bytes(header) as usize;
        let limit = if pinned == Some(&self.peer.id) {
            CONTROL_MAX
        } else {
            REQUEST_MAX
        };
        ensure!((1..=limit).contains(&size), "接続情報の長さが不正");
        let mut bytes = Zeroizing::new(vec![0; size]);
        self.channel.read_exact(&mut bytes)?;
        if size <= REQUEST_MAX
            && let Ok(request) = serde_json::from_slice::<Request>(&bytes)
        {
            let (handle, can_offer) = match request {
                Request::Pair { handle, .. } => {
                    check_handle(&handle)?;
                    return Ok(Incoming::LegacyPair { handle });
                }
                Request::PairV2 { handle, can_offer } => (handle, can_offer),
            };
            check_handle(&handle)?;
            send(&mut self.channel, PAIR_READY)?;
            return Ok(Incoming::Pair {
                enrollment: Enrollment(self),
                handle,
                can_offer,
            });
        }
        let session = self.authenticate(pinned.context("未登録の端末からの接続")?)?;
        Ok(Incoming::Registered(session, bytes))
    }
}
