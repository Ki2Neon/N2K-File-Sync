//! Byte stream for N2K's Android Open Accessory (AOA) link.
//! The caller is responsible for peer authentication and encryption.

#![forbid(unsafe_code)]

use std::{
    io::{self, IoSlice, Read, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[cfg(any(target_os = "android", test))]
mod accessory;
#[cfg(not(target_os = "android"))]
mod host;

#[cfg(target_os = "android")]
pub use accessory::from_fd;
#[cfg(not(target_os = "android"))]
pub use host::{DeviceInfo, devices, open, open_auto, open_identified};

// The Android gadget driver can discard the tail of a short application
// read. Both peers always receive an entire USB transfer, even if rustls
// currently wants just a few bytes of the next record.
const BUFFER_SIZE: usize = 16 * 1024;
// PC -> Android, fast sync v1. This is still a short USB transfer. Only
// use its full length if the current TLS write has at least one more byte.
const CONTINUATION: usize = BUFFER_SIZE - 1;
const POLL: Duration = Duration::from_millis(100);
const IDLE: Duration = Duration::from_secs(180);

// End every write with a short USB packet. Otherwise a smaller-than-buffer
// write aligned to wMaxPacketSize can block the reader waiting for a ZLP.
// Every USB bulk wMaxPacketSize is a multiple of 8 (8 through 1024 bytes).
fn transfer_len(available: usize) -> usize {
    let n = available.min(BUFFER_SIZE - 1);
    if n > 0 && n.is_multiple_of(8) {
        n - 1
    } else {
        n
    }
}

fn check_cancel(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        // Interrupted would cause read_exact or write_all to retry indefinitely.
        return Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "USB 通信を中止した",
        ));
    }
    Ok(())
}

fn check_wait(cancel: &AtomicBool, since: Option<Instant>) -> io::Result<()> {
    check_cancel(cancel)?;
    if since.is_some_and(|start| start.elapsed() >= IDLE) {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "USB の応答がない。両端の状態を確認し、ケーブルを接続し直して再試行",
        ));
    }
    Ok(())
}

// rustls writes several records at once. Gather a full USB transfer directly
// into the backend's reusable buffer instead of emitting a tiny tail transfer
// for each record whose wire length just exceeds 16 KiB.
struct Packet<'a> {
    parts: &'a [IoSlice<'a>],
    len: usize,
}

impl<'a> Packet<'a> {
    fn new(parts: &'a [IoSlice<'a>]) -> Self {
        let mut available: usize = 0;
        for part in parts {
            available = available.saturating_add(part.len());
            if available >= BUFFER_SIZE {
                break;
            }
        }
        // Split an exact final 16,383-byte tail as 16,382 + 1. Legacy
        // peers see the same ciphertext and do not rely on packet sizes.
        let len = if available == CONTINUATION {
            CONTINUATION - 1
        } else {
            transfer_len(available)
        };
        Self { parts, len }
    }

    fn copy_to(&self, mut append: impl FnMut(&[u8])) {
        let mut remaining = self.len;
        for part in self.parts {
            let n = remaining.min(part.len());
            append(&part[..n]);
            remaining -= n;
            if remaining == 0 {
                break;
            }
        }
    }
}

trait Transport: Send {
    fn receive(&mut self, cancel: &AtomicBool, since: Option<Instant>) -> io::Result<&[u8]>;
    #[cfg(any(target_os = "android", test))]
    fn prefetch(&mut self) -> io::Result<()> {
        Ok(())
    }
    fn send(&mut self, data: &Packet<'_>, cancel: &AtomicBool) -> io::Result<()>;
    fn drain(&mut self, cancel: &AtomicBool) -> io::Result<()>;
}

#[derive(PartialEq)]
enum ReadState {
    Initial,
    WaitingForPeer,
    Connected,
}

/// A blocking, cancellable stream for one TLS connection.
///
/// Flush at the end of each turn and before dropping the stream. On an
/// error discard it and start a fresh connection with a new cancellation flag.
pub struct UsbStream {
    io: Box<dyn Transport>,
    cancel: Arc<AtomicBool>,
    remaining: Vec<u8>,
    pos: usize,
    failed: bool,
    read_state: ReadState,
    first_reply: Duration,
    #[cfg(any(target_os = "android", test))]
    read_ahead: Option<Arc<AtomicBool>>,
}

impl UsbStream {
    fn new(io: impl Transport + 'static, cancel: Arc<AtomicBool>) -> Self {
        Self {
            io: Box::new(io),
            cancel,
            remaining: Vec::new(),
            pos: 0,
            failed: false,
            read_state: ReadState::Initial,
            first_reply: IDLE,
            #[cfg(any(target_os = "android", test))]
            read_ahead: None,
        }
    }

    /// On the accessory side only. Set the signal after both authenticated
    /// peers negotiate fast sync v1 and use complete TLS writes. An earlier
    /// PC may end a turn at any length, so never speculate during pairing.
    #[cfg(any(target_os = "android", test))]
    pub fn read_ahead_when(&mut self, enabled: Arc<AtomicBool>) {
        self.read_ahead = Some(enabled);
    }

    /// Bound only the first read of a client handshake when LAN fallback
    /// is possible. Human confirmation and data transfers retain normal timeouts.
    pub fn first_response_timeout(&mut self, limit: Duration) {
        self.first_reply = limit.min(IDLE);
    }

    /// Allow an idle, attached peer to initiate a session at any time.
    /// Call before the first read. Only the first non-empty receive can
    /// wait indefinitely. Cancellation remains active on both platforms.
    pub fn wait_for_peer(&mut self) {
        if self.read_state == ReadState::Initial {
            self.read_state = ReadState::WaitingForPeer;
        }
    }

    fn check(&self) -> io::Result<()> {
        if self.failed {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "USB 接続をやり直す必要がある",
            ));
        }
        check_cancel(&self.cancel)
    }
}

impl Read for UsbStream {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        self.flush()?;
        if self.pos < self.remaining.len() {
            let n = out.len().min(self.remaining.len() - self.pos);
            out[..n].copy_from_slice(&self.remaining[self.pos..self.pos + n]);
            self.pos += n;
            return Ok(n);
        }
        let since = match self.read_state {
            ReadState::Initial => Some(
                Instant::now()
                    .checked_sub(IDLE - self.first_reply)
                    .unwrap_or_else(Instant::now),
            ),
            ReadState::WaitingForPeer => None,
            ReadState::Connected => Some(Instant::now()),
        };
        self.read_state = ReadState::Connected;
        let packet = self
            .io
            .receive(&self.cancel, since)
            .inspect_err(|_| self.failed = true)?;
        let n = out.len().min(packet.len());
        out[..n].copy_from_slice(&packet[..n]);
        self.remaining.clear();
        self.remaining.extend_from_slice(&packet[n..]);
        self.pos = 0;
        #[cfg(any(target_os = "android", test))]
        if packet.len() == CONTINUATION
            && self
                .read_ahead
                .as_ref()
                .is_some_and(|v| v.load(Ordering::Acquire))
        {
            self.io.prefetch().inspect_err(|_| self.failed = true)?;
        }
        Ok(n)
    }
}

impl Write for UsbStream {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        self.write_vectored(&[IoSlice::new(input)])
    }

    fn write_vectored(&mut self, input: &[IoSlice<'_>]) -> io::Result<usize> {
        self.check()?;
        let data = Packet::new(input);
        if data.len == 0 {
            return Ok(0);
        }
        self.io
            .send(&data, &self.cancel)
            .inspect_err(|_| self.failed = true)?;
        Ok(data.len)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.check()?;
        self.io
            .drain(&self.cancel)
            .inspect_err(|_| self.failed = true)
    }
}
