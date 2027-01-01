use std::{
    fs,
    io::{self, Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    sync::{
        Arc, Barrier,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::Duration,
};

use n2k_secure::{Peer, PendingSession, Session, establish, local_id};
#[cfg(not(any(target_os = "android", target_os = "linux", target_vendor = "apple")))]
use tempfile::tempdir;

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
#[path = "support/keyring.rs"]
mod test_keyring;

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn tempdir() -> io::Result<tempfile::TempDir> {
    n2k_secure::install_identity_store(test_keyring::keyring);
    tempfile::tempdir()
}

#[cfg(target_os = "android")]
#[path = "support/keystore.rs"]
mod test_store;

#[cfg(target_os = "android")]
fn tempdir() -> io::Result<tempfile::TempDir> {
    n2k_secure::install_android_keystore(test_store::transform);
    tempfile::tempdir()
}

#[path = "session/registration.rs"]
mod registration;

fn sockets() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let guest = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (host, _) = listener.accept().unwrap();
    for socket in [&guest, &host] {
        socket.set_nodelay(true).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(8)))
            .unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(8)))
            .unwrap();
    }
    (host, guest)
}

fn connect(
    host_dir: &Path,
    guest_dir: &Path,
    host_approve: impl FnOnce(&Peer) -> bool + Send,
    guest_approve: impl FnOnce(&Peer) -> bool,
) -> (
    anyhow::Result<PendingSession<TcpStream>>,
    anyhow::Result<PendingSession<TcpStream>>,
) {
    let (a, b) = sockets();
    thread::scope(|s| {
        let h = s.spawn(move || establish(a, true, host_dir, "PC", host_approve));
        let guest = establish(b, false, guest_dir, "スマートフォン", guest_approve);
        (h.join().unwrap(), guest)
    })
}

#[test]
fn both_see_same_code_and_can_reconnect_by_pinned_fingerprints() {
    let a = tempdir().unwrap();
    let b = tempdir().unwrap();
    let host_id = local_id(a.path()).unwrap();
    let guest_id = local_id(b.path()).unwrap();
    assert_ne!(host_id, guest_id);
    assert_eq!(host_id.len(), 64);
    let (host, guest) = connect(a.path(), b.path(), |_| true, |_| true);
    let mut host = host.unwrap().authenticate(&guest_id).unwrap();
    let mut guest = guest.unwrap().authenticate(&host_id).unwrap();
    assert_eq!(host.peer().id, guest_id);
    assert_eq!(guest.peer().id, host_id);
    assert_eq!(host.peer().name, "N2K");
    assert_eq!(host.local_name(), "PC");
    assert_eq!(guest.peer().name, "N2K");
    assert_eq!(guest.local_name(), "スマートフォン");
    assert_eq!(host.peer().code, guest.peer().code);
    let groups: Vec<_> = host.peer().code.split(' ').collect();
    assert_eq!(groups.len(), 3);
    assert!(
        groups
            .iter()
            .all(|g| g.len() == 4 && g.bytes().all(|b| b.is_ascii_digit()))
    );
    let old_code = host.peer().code.clone();

    thread::scope(|s| {
        let payload = vec![0xA5; 3 * 1024 * 1024 + 71];
        let h = s.spawn(move || {
            host.write_all(&payload).unwrap();
            host.flush().unwrap();
            let mut reply = [0; 5];
            host.read_exact(&mut reply).unwrap();
            assert_eq!(&reply, b"reply");
            host.finish().unwrap();
            host.finish().unwrap();
            assert_eq!(host.read(&mut reply).unwrap(), 0);
            assert_eq!(
                host.write(&[1]).unwrap_err().kind(),
                io::ErrorKind::BrokenPipe
            );
        });
        let mut received = vec![0; 3 * 1024 * 1024 + 71];
        guest.read_exact(&mut received).unwrap();
        assert!(received.iter().all(|&b| b == 0xA5));
        guest.write_all(b"reply").unwrap();
        guest.finish().unwrap();
        h.join().unwrap();
    });

    let (host, guest) = connect(
        a.path(),
        b.path(),
        |p| p.id == guest_id,
        |p| p.id == host_id,
    );
    let host = host.unwrap();
    let guest = guest.unwrap();
    assert_eq!(host.peer().code, guest.peer().code);
    assert_ne!(host.peer().code, old_code);
}

#[test]
fn either_refusal_blocks_both_sessions() {
    let a = tempdir().unwrap();
    let b = tempdir().unwrap();
    for (host_ok, guest_ok) in [(true, false), (false, true), (false, false)] {
        let (host, guest) = connect(a.path(), b.path(), |_| host_ok, |_| guest_ok);
        assert!(host.is_err());
        assert!(guest.is_err());
    }
}

#[test]
fn another_device_using_the_same_name_cannot_claim_a_trusted_id() {
    let a = tempdir().unwrap();
    let b = tempdir().unwrap();
    let c = tempdir().unwrap();
    let trusted = local_id(b.path()).unwrap();
    let (host, guest) = connect(
        a.path(),
        c.path(),
        |p| {
            assert_eq!(p.name, "N2K");
            p.id == trusted
        },
        |_| true,
    );
    assert!(host.is_err());
    assert!(guest.is_err());
}

#[test]
fn self_pairing_is_rejected_before_approval() {
    let a = tempdir().unwrap();
    let (host, guest) = connect(
        a.path(),
        a.path(),
        |_| panic!("must reject identical device key"),
        |_| panic!("must reject identical device key"),
    );
    assert!(host.is_err());
    assert!(guest.is_err());
}

#[test]
fn concurrent_first_use_persists_exactly_one_identity() {
    let root = tempdir().unwrap();
    let path = root.path().join("new").join("private");
    let barrier = Barrier::new(8);
    thread::scope(|s| {
        let pending: Vec<_> = (0..8)
            .map(|_| {
                s.spawn(|| {
                    barrier.wait();
                    local_id(&path).unwrap()
                })
            })
            .collect();
        let ids: Vec<_> = pending.into_iter().map(|h| h.join().unwrap()).collect();
        assert!(ids.iter().all(|id| id == &ids[0]));
        assert_eq!(ids[0], local_id(&path).unwrap());
    });
    assert_eq!(fs::read_dir(&path).unwrap().count(), 1);
}

#[test]
fn damaged_key_is_not_overwritten_or_silently_regenerated() {
    let dir = tempdir().unwrap();
    local_id(dir.path()).unwrap();
    let key = fs::read_dir(dir.path())
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut bytes = fs::read(&key).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(&key, &bytes).unwrap();
    assert!(local_id(dir.path()).is_err());
    assert_eq!(fs::read(&key).unwrap(), bytes);
    fs::write(&key, b"short").unwrap();
    assert!(local_id(dir.path()).is_err());
    assert_eq!(fs::read(&key).unwrap(), b"short");
}

#[test]
fn missing_close_notify_is_not_success() {
    let a = tempdir().unwrap();
    let b = tempdir().unwrap();
    let (host, guest) = connect(a.path(), b.path(), |_| true, |_| true);
    let mut host = host
        .unwrap()
        .authenticate(&local_id(b.path()).unwrap())
        .unwrap();
    drop(guest.unwrap());
    let err = host.finish().unwrap_err();
    assert!(matches!(
        err.kind(),
        io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
    ));
}

struct Fragmented {
    socket: TcpStream,
    corrupt_next: Arc<AtomicBool>,
}

impl Read for Fragmented {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = buf.len().min(97);
        self.socket.read(&mut buf[..n])
    }
}

impl Write for Fragmented {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut chunk = buf[..buf.len().min(191)].to_vec();
        if chunk.len() > 5 && self.corrupt_next.swap(false, Ordering::SeqCst) {
            chunk[5] ^= 1;
        }
        self.socket.write(&chunk)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}

#[test]
fn fragmented_transport_works_and_tampered_ciphertext_does_not_reach_sync() {
    let a = tempdir().unwrap();
    let b = tempdir().unwrap();
    let guest_id = local_id(b.path()).unwrap();
    let host_id = local_id(a.path()).unwrap();
    let (socket, guest_socket) = sockets();
    let flag = Arc::new(AtomicBool::new(false));
    let stream = Fragmented {
        socket,
        corrupt_next: flag.clone(),
    };
    // TCP can coalesce the approval, the first payload, and the invalid
    // record in one read. Finish checking the good data before injecting
    // the simulated error so the point at which it is reported is stable.
    let (received, ready) = mpsc::channel();
    thread::scope(|s| {
        let h = s.spawn(move || {
            let mut host = establish(stream, true, a.path(), "PC", |_| true)
                .unwrap()
                .authenticate(&guest_id)
                .unwrap();
            host.write_all(b"ok").unwrap();
            host.flush().unwrap();
            ready.recv_timeout(Duration::from_secs(8)).unwrap();
            flag.store(true, Ordering::SeqCst);
            host.write_all(b"modified in transit").unwrap();
            host.flush().unwrap();
            assert!(!flag.load(Ordering::SeqCst));
            let _ = host.read(&mut [0]);
        });
        let mut guest = establish(guest_socket, false, b.path(), "Mobile", |_| true)
            .unwrap()
            .authenticate(&host_id)
            .unwrap();
        let mut ok = [0; 2];
        guest.read_exact(&mut ok).unwrap();
        assert_eq!(&ok, b"ok");
        received.send(()).unwrap();
        assert_eq!(
            guest.read(&mut [0; 32]).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        drop(guest);
        h.join().unwrap();
    });
}

// Model a blocking USB endpoint where a write cannot finish until a matching
// read starts on the other endpoint. A timeout turns a deadlock into a failure.
struct Rendezvous {
    rx: Receiver<(Vec<u8>, Sender<()>)>,
    tx: Sender<(Vec<u8>, Sender<()>)>,
    pending: io::Cursor<Vec<u8>>,
}

impl Rendezvous {
    fn pair() -> (Self, Self) {
        let (a_tx, b_rx) = mpsc::channel();
        let (b_tx, a_rx) = mpsc::channel();
        (
            Self {
                rx: a_rx,
                tx: a_tx,
                pending: io::Cursor::default(),
            },
            Self {
                rx: b_rx,
                tx: b_tx,
                pending: io::Cursor::default(),
            },
        )
    }
}

impl Read for Rendezvous {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pending.position() == self.pending.get_ref().len() as u64 {
            let (packet, ack) = self
                .rx
                .recv_timeout(Duration::from_secs(3))
                .map_err(io::Error::other)?;
            self.pending = io::Cursor::new(packet);
            ack.send(()).map_err(io::Error::other)?;
        }
        self.pending.read(buf)
    }
}

impl Write for Rendezvous {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let (ack, ready) = mpsc::channel();
        self.tx
            .send((buf.to_vec(), ack))
            .map_err(io::Error::other)?;
        ready
            .recv_timeout(Duration::from_secs(3))
            .map_err(io::Error::other)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn pairing_and_shutdown_work_with_blocking_half_duplex_transfers() {
    let a = tempdir().unwrap();
    let b = tempdir().unwrap();
    let guest_id = local_id(b.path()).unwrap();
    let host_id = local_id(a.path()).unwrap();
    for (host_ok, guest_ok) in [(true, true), (false, false), (false, true), (true, false)] {
        let (host, guest) = Rendezvous::pair();
        thread::scope(|s| {
            let host_dir = a.path();
            let guest_id = &guest_id;
            let task = s.spawn(move || {
                let mut session =
                    establish(host, true, host_dir, "PC", |_| host_ok)?.authenticate(guest_id)?;
                session.finish()?;
                anyhow::Ok(())
            });
            let guest_result = establish(guest, false, b.path(), "Phone", |_| guest_ok)
                .and_then(|session| session.authenticate(&host_id))
                .and_then(|mut session| Ok(session.finish()?));
            for result in [task.join().unwrap(), guest_result] {
                if host_ok && guest_ok {
                    result.unwrap();
                } else {
                    let err = result.unwrap_err();
                    assert!(err.to_string().contains("承認しなかった"), "{err:?}");
                }
            }
        });
    }
}
