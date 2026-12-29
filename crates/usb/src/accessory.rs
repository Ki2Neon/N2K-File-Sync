use super::{BUFFER_SIZE, POLL, Packet, Transport, check_cancel, check_wait, transfer_len};
use std::{
    io::{self, Read, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel},
    },
    thread,
    time::Instant,
};

/// Take ownership of the single descriptor detached from UsbManager.openAccessory().
/// Call only after matching the accessory and obtaining Android's permission.
#[cfg(target_os = "android")]
pub fn from_fd(
    fd: std::os::fd::OwnedFd,
    cancel: Arc<AtomicBool>,
) -> anyhow::Result<super::UsbStream> {
    check_cancel(&cancel)?;
    let accessory = Accessory::new(std::fs::File::from(fd), cancel.clone())?;
    Ok(super::UsbStream::new(accessory, cancel))
}

// The kernel's /dev/usb_accessory can block in read or write even after
// poll() reports readiness. Keep its single descriptor on a worker, so the
// caller can cancel or time out without racing a close against a syscall.
// The kernel may retain an already blocked request until USB disconnect.
const QUEUE_DEPTH: usize = 4;
type Buffer = Box<[u8; BUFFER_SIZE]>;

enum Request {
    Read(Buffer),
    Write(Buffer, usize),
}

struct Accessory {
    requests: Option<SyncSender<Request>>,
    replies: Receiver<io::Result<(Buffer, usize)>>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
    spare: Vec<Buffer>,
    last: Option<Buffer>,
}

impl Accessory {
    fn new(
        mut fd: impl Read + Write + Send + 'static,
        cancel: Arc<AtomicBool>,
    ) -> io::Result<Self> {
        let (requests, commands) = sync_channel(QUEUE_DEPTH);
        let (results, replies) = sync_channel(QUEUE_DEPTH);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let worker = thread::Builder::new()
            .name("n2k-aoa".into())
            .spawn(move || {
                while let Ok(command) = commands.recv() {
                    if stopped.load(Ordering::Relaxed) {
                        break;
                    }
                    let answer = run(&mut fd, command, &cancel, &stopped);
                    let failed = answer.is_err();
                    if results.send(answer).is_err() || failed {
                        break;
                    }
                }
            })?;
        Ok(Self {
            requests: Some(requests),
            replies,
            stop,
            worker: Some(worker),
            spare: (0..QUEUE_DEPTH)
                .map(|_| Box::new([0; BUFFER_SIZE]))
                .collect(),
            last: Some(Box::new([0; BUFFER_SIZE])),
        })
    }

    fn submit(&self, command: Request) -> io::Result<()> {
        // There are at most QUEUE_DEPTH writes, or one read and no writes.
        // The queue thus never blocks, even with a stalled USB driver.
        self.requests
            .as_ref()
            .expect("worker attached")
            .try_send(command)
            .map_err(|_| disconnected())
    }

    fn wait(&self, cancel: &AtomicBool, since: Option<Instant>) -> io::Result<(Buffer, usize)> {
        loop {
            check_wait(cancel, since)?;
            match self.replies.recv_timeout(POLL) {
                Ok(reply) => {
                    check_cancel(cancel)?;
                    return reply;
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return Err(disconnected()),
            }
        }
    }
}

fn disconnected() -> io::Error {
    io::Error::new(
        io::ErrorKind::BrokenPipe,
        "USB アクセサリーとの接続が切れた",
    )
}

fn run(
    fd: &mut (impl Read + Write),
    command: Request,
    cancel: &AtomicBool,
    stop: &AtomicBool,
) -> io::Result<(Buffer, usize)> {
    match command {
        Request::Read(mut data) => loop {
            check_cancel(cancel)?;
            check_cancel(stop)?;
            match fd.read(&mut data[..]) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Ok(n) => return Ok((data, n)),
                Err(e) => return Err(e),
            }
        },
        Request::Write(data, len) => {
            let mut pos = 0;
            while pos < len {
                check_cancel(cancel)?;
                check_cancel(stop)?;
                let end = pos + transfer_len(len - pos);
                match fd.write(&data[pos..end]) {
                    Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                    Ok(n) => pos += n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            }
            Ok((data, len))
        }
    }
}

impl Transport for Accessory {
    fn prefetch(&mut self) -> io::Result<()> {
        // UsbStream has already copied the packet and any unread tail.
        // None means this single buffer is now owned by the fd worker.
        let buffer = self.last.take().ok_or_else(disconnected)?;
        self.submit(Request::Read(buffer))
    }

    fn receive(&mut self, cancel: &AtomicBool, since: Option<Instant>) -> io::Result<&[u8]> {
        debug_assert_eq!(self.spare.len(), QUEUE_DEPTH);
        if self.last.is_some() {
            self.prefetch()?;
        }
        let (data, n) = self.wait(cancel, since)?;
        Ok(&self.last.insert(data)[..n])
    }

    fn send(&mut self, data: &Packet<'_>, cancel: &AtomicBool) -> io::Result<()> {
        if self.last.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "USB 受信が完了する前に送信へ切り替わった",
            ));
        }
        let mut buffer = match self.spare.pop() {
            Some(buffer) => buffer,
            None => self.wait(cancel, Some(Instant::now()))?.0,
        };
        let mut pos = 0;
        data.copy_to(|part| {
            buffer[pos..pos + part.len()].copy_from_slice(part);
            pos += part.len();
        });
        self.submit(Request::Write(buffer, data.len))
    }

    fn drain(&mut self, cancel: &AtomicBool) -> io::Result<()> {
        while self.spare.len() < QUEUE_DEPTH {
            self.spare.push(self.wait(cancel, Some(Instant::now()))?.0);
        }
        Ok(())
    }
}

impl Drop for Accessory {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.requests.take();
        if self.last.is_some() && self.spare.len() == QUEUE_DEPTH {
            // The worker is idle. Release the fd before permitting a reconnect.
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }
}

#[cfg(test)]
pub(super) fn stream(
    fd: impl Read + Write + Send + 'static,
    cancel: Arc<AtomicBool>,
) -> super::UsbStream {
    super::UsbStream::new(Accessory::new(fd, cancel.clone()).unwrap(), cancel)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{IDLE, UsbStream};
    use std::{collections::VecDeque, io::IoSlice, sync::mpsc::channel, time::Duration};

    // Like the AOA driver, return one transfer and discard any unread tail.
    // Also exercise Interrupted and partial write handling.
    #[derive(Default)]
    struct Loopback {
        queue: VecDeque<Vec<u8>>,
        reads: usize,
        writes: usize,
    }

    impl Write for Loopback {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            assert!(data.len() < BUFFER_SIZE && !data.len().is_multiple_of(8));
            self.writes += 1;
            if self.writes.is_multiple_of(11) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let n = if self.writes.is_multiple_of(3) {
                data.len().min(371)
            } else {
                data.len()
            };
            self.queue.push_back(data[..n].to_vec());
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Read for Loopback {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            self.reads += 1;
            if self.reads.is_multiple_of(7) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            assert_eq!(out.len(), BUFFER_SIZE);
            let packet = self.queue.pop_front().unwrap_or_default();
            let n = out.len().min(packet.len());
            out[..n].copy_from_slice(&packet[..n]);
            Ok(n)
        }
    }

    #[test]
    fn packet_lengths_terminate_without_an_explicit_zlp() {
        assert_eq!(transfer_len(0), 0);
        for n in (1..=2 * BUFFER_SIZE).chain([usize::MAX]) {
            let sent = transfer_len(n);
            assert!(sent > 0 && sent <= n && sent < BUFFER_SIZE);
            for packet in [8, 16, 32, 64, 512, 1024] {
                assert!(!sent.is_multiple_of(packet));
            }
        }
    }

    #[test]
    fn packets_survive_tiny_reads_short_writes_and_turns() {
        fn assert_stream<T: Read + Write + Send + 'static>() {}
        assert_stream::<UsbStream>();
        let mut conn = stream(Loopback::default(), Arc::default());
        let source: Vec<_> = (0..1_048_583).map(|i| (i % 251) as u8).collect();
        for size in [
            1,
            8,
            64,
            512,
            1024,
            4096,
            16_383,
            16_384,
            16_406,
            source.len(),
        ] {
            let data = &source[..size];
            conn.write_all(data).unwrap();
            assert_eq!(conn.read(&mut []).unwrap(), 0);
            let mut result = vec![0; size];
            for slab in result.chunks_mut(127) {
                conn.read_exact(slab).unwrap();
            }
            assert_eq!(result, data);
        }
        assert_eq!(conn.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn tls_vectors_coalesce_and_stop_at_the_packet_limit() {
        let mut conn = stream(Loopback::default(), Arc::default());
        let bytes = vec![9; 2 * BUFFER_SIZE];
        let parts = [
            IoSlice::new(&[]),
            IoSlice::new(b"abc"),
            IoSlice::new(&bytes),
        ];
        assert_eq!(conn.write_vectored(&[]).unwrap(), 0);
        assert_eq!(conn.write_vectored(&parts).unwrap(), BUFFER_SIZE - 1);
        conn.flush().unwrap();
        let mut result = vec![0; BUFFER_SIZE - 1];
        conn.read_exact(&mut result).unwrap();
        assert_eq!(&result[..3], b"abc");
        assert!(result[3..].iter().all(|b| *b == 9));
        assert_eq!(conn.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn timeout_and_cancellation_are_terminal_errors() {
        let cancel = Arc::new(AtomicBool::new(false));
        assert_eq!(
            check_wait(&cancel, Some(Instant::now() - IDLE))
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        let mut conn = stream(Loopback::default(), cancel.clone());
        conn.write_all(b"pending").unwrap();
        conn.flush().unwrap();
        conn.read_exact(&mut [0]).unwrap();
        cancel.store(true, Ordering::Relaxed);
        assert_eq!(
            conn.read_exact(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::ConnectionAborted
        );
        assert!(conn.write_all(b"more").is_err());
    }

    #[test]
    fn blocked_driver_can_be_cancelled_and_cleaned_up_on_detach() {
        struct Blocked {
            started: std::sync::mpsc::Sender<()>,
            unplugged: Receiver<()>,
            closed: std::sync::mpsc::Sender<()>,
        }
        impl Read for Blocked {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                self.started.send(()).unwrap();
                let _ = self.unplugged.recv();
                Err(io::ErrorKind::NotConnected.into())
            }
        }
        impl Write for Blocked {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Ok(0)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        impl Drop for Blocked {
            fn drop(&mut self) {
                let _ = self.closed.send(());
            }
        }

        let (start, started) = channel();
        let (close, closed) = channel();
        let (unplug, unplugged) = channel();
        let (done, returned) = channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut conn = stream(
            Blocked {
                started: start,
                unplugged,
                closed: close,
            },
            cancel.clone(),
        );
        conn.wait_for_peer();
        let caller = thread::spawn(move || {
            let kind = conn.read_exact(&mut [0]).unwrap_err().kind();
            drop(conn);
            done.send(kind).unwrap();
        });
        let bound = Duration::from_secs(3);
        started.recv_timeout(bound).unwrap();
        cancel.store(true, Ordering::Relaxed);
        assert_eq!(
            returned.recv_timeout(bound).unwrap(),
            io::ErrorKind::ConnectionAborted
        );
        unplug.send(()).unwrap();
        closed.recv_timeout(bound).unwrap();
        caller.join().unwrap();
    }

    #[test]
    fn failed_write_is_reported_at_flush_and_cannot_be_retried() {
        let mut conn = stream(io::Cursor::new([0u8; 2]), Arc::default());
        conn.write_all(b"longer than two").unwrap();
        assert_eq!(conn.flush().unwrap_err().kind(), io::ErrorKind::WriteZero);
        assert_eq!(
            conn.write_all(b"x").unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
    }

    #[cfg(target_os = "android")]
    #[test]
    fn owned_fd_round_trip_and_release() {
        use std::os::unix::net::UnixStream;
        let (phone, mut companion) = UnixStream::pair().unwrap();
        companion
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut phone = from_fd(phone.into(), Arc::default()).unwrap();
        companion.write_all(&[3; BUFFER_SIZE]).unwrap();
        let mut received = [0; BUFFER_SIZE];
        phone.read_exact(&mut received[..5]).unwrap();
        phone.read_exact(&mut received[5..]).unwrap();
        assert_eq!(received, [3; BUFFER_SIZE]);
        phone.write_all(&[7; BUFFER_SIZE]).unwrap();
        phone.flush().unwrap();
        companion.read_exact(&mut received).unwrap();
        assert_eq!(received, [7; BUFFER_SIZE]);
        drop(phone);
        assert_eq!(companion.read(&mut received).unwrap(), 0);
    }
}
