//! Emulate nusb's transfer queues on the PC and the blocking AOA fd on
//! Android. Only the OS driver boundary is replaced.

use super::*;
#[cfg(any(target_os = "linux", target_vendor = "apple"))]
#[path = "../../../secure/tests/support/keyring.rs"]
mod test_keyring;
use std::{
    collections::VecDeque,
    io::{Read, Write},
    sync::{
        Mutex,
        atomic::Ordering,
        mpsc::{Receiver, RecvTimeoutError, Sender, channel},
    },
};

enum Event {
    Packet(Vec<u8>),
    Sent(usize),
}

struct Pipe {
    pending: VecDeque<Buffer>,
    output: Option<Sender<Vec<u8>>>,
    done: Arc<Mutex<Receiver<Event>>>,
}

impl Queue for Pipe {
    fn buffer(&self) -> Buffer {
        Buffer::new(BUFFER_SIZE)
    }

    fn push(&mut self, buffer: Buffer) {
        if let Some(tx) = &self.output {
            assert!(buffer.len() < BUFFER_SIZE && !buffer.len().is_multiple_of(8));
            tx.send(buffer.to_vec()).unwrap();
        }
        self.pending.push_back(buffer);
        assert!(self.pending.len() <= QUEUE_DEPTH);
    }

    fn wait(&mut self, timeout: Duration) -> Option<Completion> {
        let event = self.done.lock().unwrap().recv_timeout(timeout);
        if matches!(event, Err(RecvTimeoutError::Timeout)) {
            return None;
        }
        let mut buffer = self.pending.pop_front().unwrap();
        let (actual_len, status) = match event {
            Ok(Event::Sent(len)) => (len, Ok(())),
            Ok(Event::Packet(data)) => {
                buffer.clear();
                buffer.extend_from_slice(&data);
                (data.len(), Ok(()))
            }
            Err(_) => (0, Err(TransferError::Disconnected)),
        };
        Some(Completion {
            buffer,
            actual_len,
            status,
        })
    }
}

struct Phone {
    incoming: Arc<Mutex<Receiver<Vec<u8>>>>,
    ack: Sender<Event>,
    outgoing: Sender<Event>,
}

impl Read for Phone {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let packet = self
            .incoming
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(5))
            .map_err(io::Error::other)?;
        let n = out.len().min(packet.len());
        out[..n].copy_from_slice(&packet[..n]);
        // A host OUT completes only when the Android side accepts it.
        self.ack.send(Event::Sent(n)).map_err(io::Error::other)?;
        Ok(n)
    }
}

impl Write for Phone {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        assert!(data.len() < BUFFER_SIZE && !data.len().is_multiple_of(8));
        self.outgoing
            .send(Event::Packet(data.to_vec()))
            .map_err(io::Error::other)?;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn pair(cancel: Arc<AtomicBool>) -> (UsbStream, Phone) {
    cable()(cancel)
}

// Preserve the physical packet queues across opens. The AOA driver permits
// only one open descriptor, so an abandoned reader must fail this test.
fn cable() -> impl Fn(Arc<AtomicBool>) -> (UsbStream, Phone) {
    let (to_phone, incoming) = channel();
    let (outgoing, from_phone) = channel();
    let (ack, writes) = channel();
    let incoming = Arc::new(Mutex::new(incoming));
    let from_phone = Arc::new(Mutex::new(from_phone));
    let writes = Arc::new(Mutex::new(writes));
    move |cancel| {
        assert_eq!(Arc::strong_count(&incoming), 1, "Android fd still open");
        assert_eq!(Arc::strong_count(&from_phone), 1, "bulk IN still open");
        assert_eq!(Arc::strong_count(&writes), 1, "bulk OUT still open");
        let input = Pipe {
            pending: VecDeque::new(),
            output: None,
            done: from_phone.clone(),
        };
        let output = Pipe {
            pending: VecDeque::new(),
            output: Some(to_phone.clone()),
            done: writes.clone(),
        };
        let host = UsbStream::new(Host::new(input, output), cancel);
        let phone = Phone {
            incoming: incoming.clone(),
            ack: ack.clone(),
            outgoing: outgoing.clone(),
        };
        (host, phone)
    }
}

#[test]
fn waiting_changes_only_the_first_nonempty_read_deadline() {
    struct Timed;

    impl Transport for Timed {
        fn receive(&mut self, cancel: &AtomicBool, since: Option<Instant>) -> io::Result<&[u8]> {
            // Model an idle cable for longer than the ordinary 180 s deadline.
            check_wait(cancel, since.map(|start| start - crate::IDLE))?;
            Ok(&[1])
        }

        fn send(&mut self, _: &Packet<'_>, _: &AtomicBool) -> io::Result<()> {
            unreachable!()
        }

        fn drain(&mut self, _: &AtomicBool) -> io::Result<()> {
            Ok(())
        }
    }

    let mut regular = UsbStream::new(Timed, Arc::default());
    assert_eq!(
        regular.read(&mut [0]).unwrap_err().kind(),
        io::ErrorKind::TimedOut
    );
    let mut listener = UsbStream::new(Timed, Arc::default());
    listener.wait_for_peer();
    assert_eq!(listener.read(&mut []).unwrap(), 0);
    assert_eq!(listener.read(&mut [0]).unwrap(), 1);
    listener.wait_for_peer();
    assert_eq!(
        listener.read(&mut [0]).unwrap_err().kind(),
        io::ErrorKind::TimedOut
    );
}

#[test]
fn host_skips_zlp_and_fails_closed_on_short_write() {
    let (mut host, mut phone) = pair(Arc::default());
    phone.outgoing.send(Event::Packet(vec![])).unwrap();
    phone.write_all(b"reply").unwrap();
    let mut response = [0; 5];
    host.read_exact(&mut response[..1]).unwrap();
    host.read_exact(&mut response[1..]).unwrap();
    assert_eq!(&response, b"reply");
    host.write_all(b"data").unwrap();
    phone.ack.send(Event::Sent(3)).unwrap();
    assert_eq!(host.flush().unwrap_err().kind(), io::ErrorKind::WriteZero);
    assert_eq!(
        host.write_all(b"replay").unwrap_err().kind(),
        io::ErrorKind::BrokenPipe
    );
}

#[test]
fn phone_reads_the_next_packet_during_decryption_and_stops_at_the_turn() -> Result<()> {
    let stop = Arc::<AtomicBool>::default();
    let (mut pc, phone) = pair(stop.clone());
    let mut phone = crate::accessory::stream(phone, Arc::default());
    phone.read_ahead_when(Arc::new(AtomicBool::new(true)));
    let data = vec![7; BUFFER_SIZE];
    pc.write_all(&data)?;
    let mut got = vec![0; data.len()];
    phone.read_exact(&mut got[..1])?;
    // The driver acks only packets the accessory worker has accepted. The
    // caller is still consuming the first one, with no second read issued.
    let (done, ack) = channel();
    let host = thread::spawn(move || {
        let _ = done.send(pc.flush());
        pc
    });
    let completed = ack.recv_timeout(Duration::from_secs(3));
    if completed.is_err() {
        stop.store(true, Ordering::Release);
    }
    let mut pc = host.join().unwrap();
    completed??;
    phone.read_exact(&mut got[1..])?;
    assert_eq!(got, data);
    // An exact 16,383-byte tail must not leave an fd read outstanding.
    pc.write_all(&data[1..])?;
    phone.read_exact(&mut got[1..])?;
    pc.flush()?;
    phone.write_all(b"ok")?;
    phone.flush()?;
    let mut reply = [0; 2];
    pc.read_exact(&mut reply)?;
    assert_eq!(&reply, b"ok");
    Ok(())
}

#[test]
fn host_read_and_flush_stop_on_cancel() {
    for writing in [false, true] {
        let cancel = Arc::new(AtomicBool::new(false));
        let (mut pc, phone) = pair(cancel.clone());
        pc.wait_for_peer();
        let (done, result) = channel();
        let task = thread::spawn(move || {
            let result = if writing {
                pc.write_all(b"pending").unwrap();
                pc.flush()
            } else {
                pc.read_exact(&mut [0])
            };
            done.send(result.unwrap_err().kind()).unwrap();
        });
        let wait = Duration::from_secs(3);
        if writing {
            phone.incoming.lock().unwrap().recv_timeout(wait).unwrap();
        }
        cancel.store(true, Ordering::Relaxed);
        assert_eq!(
            result.recv_timeout(wait).unwrap(),
            io::ErrorKind::ConnectionAborted
        );
        task.join().unwrap();
        drop(phone);
    }
}

#[test]
fn secure_session_over_packet_io_with_blocking_host_writes() -> anyhow::Result<()> {
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    n2k_secure::install_identity_store(test_keyring::keyring);
    let (host, phone) = pair(Arc::default());
    let phone = crate::accessory::stream(phone, Arc::default());
    let root = tempfile::tempdir()?;
    let host_dir = root.path().join("host");
    let guest_dir = root.path().join("guest");
    let host_id = n2k_secure::local_id(&host_dir)?;
    let guest_id = n2k_secure::local_id(&guest_dir)?;
    let len = 2 * 1024 * 1024 + 123;
    let (queued, first_packet) = channel();
    let guest = thread::spawn(move || -> anyhow::Result<String> {
        let mut session = n2k_secure::establish(phone, false, &guest_dir, "Android", |peer| {
            peer.id == host_id
        })?
        .authenticate(&host_id)?;
        session.enable_usb_batching();
        // A short write must return while the phone has not yet read the
        // packet. A drain after every TLS write would deadlock this turn.
        first_packet.recv_timeout(Duration::from_secs(5))?;
        let mut data = vec![0; len];
        session.read_exact(&mut data)?;
        data.reverse();
        session.write_all(&data)?;
        session.flush()?;
        session.finish()?;
        Ok(session.peer().code.clone())
    });
    let mut server =
        n2k_secure::establish(host, true, &host_dir, "PC", |peer| peer.id == guest_id)?
            .authenticate(&guest_id)?;
    server.enable_usb_batching();
    let mut sent: Vec<_> = (0..len).map(|i| (i % 251) as u8).collect();
    server.write_all(&sent[..4096])?;
    queued.send(())?;
    server.write_all(&sent[4096..])?;
    server.flush()?;
    let mut echoed = vec![0; len];
    server.read_exact(&mut echoed)?;
    server.finish()?;
    sent.reverse();
    assert!(sent == echoed);
    assert_eq!(guest.join().unwrap()?, server.peer().code);
    Ok(())
}

#[test]
fn encrypted_folder_sync_then_reconnect_on_same_cable_for_one_changed_block() -> Result<()> {
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    n2k_secure::install_identity_store(test_keyring::keyring);
    use n2k_sync::{Mode, Options, Summary};
    use std::{fs, path::Path};

    struct Usb;
    impl n2k_sync::LaneSetup for Usb {
        fn open(
            &mut self,
            _: &mut dyn n2k_sync::Duplex,
            _: u64,
        ) -> Result<Vec<Box<dyn n2k_sync::Lane>>> {
            Ok(vec![])
        }
    }
    fn run(stream: UsbStream, opts: Options, fast: bool) -> Result<(Summary, String)> {
        let name = if opts.is_host { "PC" } else { "Android" };
        let enabled = Arc::<AtomicBool>::default();
        let mut stream = stream;
        if !opts.is_host {
            stream.read_ahead_when(enabled.clone());
        }
        let mut session =
            n2k_secure::establish(stream, opts.is_host, &opts.state_dir, name, |peer| {
                peer.id == opts.peer_id
            })?
            .authenticate(&opts.peer_id)?;
        session.enable_usb_batching();
        let cancel = AtomicBool::new(false);
        let summary = if fast {
            enabled.store(true, Ordering::Release);
            let delta = n2k_sync::Delta {
                full: true,
                paths: vec![],
            };
            n2k_sync::sync_fast(
                &mut session,
                &opts,
                None,
                None,
                &delta,
                |_| {},
                &cancel,
                &mut Usb,
            )?
            .0
        } else {
            n2k_sync::sync(&mut session, &opts, |_| {}, &cancel)?
        };
        session.finish()?;
        Ok((summary, session.peer().code.clone()))
    }

    let reconnect = cable();
    let round = |root: &Path, fast: bool| -> Result<Summary> {
        let (mut pc, phone) = reconnect(Arc::default());
        let mut phone = crate::accessory::stream(phone, Arc::default());
        pc.wait_for_peer();
        phone.wait_for_peer();
        let options = |own: &str, peer: &str| -> Result<Options> {
            Ok(Options {
                root: root.join(own).join("files"),
                state_dir: root.join(own).join("state"),
                peer_id: n2k_secure::local_id(&root.join(peer).join("state"))?,
                is_host: own == "pc",
                mode: Mode::Both,
                gitignore: false,
                policy: Some(n2k_sync::Policy {
                    source_is_host: true,
                    prefer_source: true,
                    exclude_git: false,
                }),
                one_way: None,
                relay: None,
            })
        };
        let host = options("pc", "phone")?;
        let guest = options("phone", "pc")?;
        let guest_thread = thread::spawn(move || run(phone, guest, fast));
        let host_result = run(pc, host, fast);
        let guest_result = guest_thread.join().unwrap();
        let (local, code) = host_result?;
        let (remote, other_code) = guest_result?;
        assert_eq!(code, other_code);
        assert_eq!(local.sent_bytes, remote.received_bytes);
        assert_eq!(local.received_bytes, remote.sent_bytes);
        Ok(local)
    };

    const MIB: usize = 1024 * 1024;
    let root = tempfile::tempdir()?;
    let pc = root.path().join("pc/files");
    let phone = root.path().join("phone/files");
    fs::create_dir_all(pc.join("資料/空"))?;
    fs::create_dir_all(&phone)?;
    let mut big: Vec<u8> = (0..(2 * MIB + 123)).map(|n| (n % 251) as u8).collect();
    fs::write(pc.join("資料/data.bin"), &big)?;
    fs::write(phone.join("メモ.txt"), "hello")?;
    let first = round(root.path(), true)?;
    assert_eq!(first.sent_bytes, big.len() as u64);
    assert_eq!(first.received_bytes, 5);
    assert!(phone.join("資料/空").is_dir());
    assert!(fs::read(phone.join("資料/data.bin"))? == big);
    assert_eq!(fs::read(pc.join("メモ.txt"))?, b"hello");

    big[MIB + 42] ^= 1;
    fs::write(pc.join("資料/data.bin"), &big)?;
    let delta = round(root.path(), true)?;
    assert_eq!(delta.sent_bytes, MIB as u64);
    assert_eq!(delta.received_bytes, 0);
    assert_eq!(delta.reused_bytes, (MIB + 123) as u64);
    assert!(fs::read(phone.join("資料/data.bin"))? == big);
    let again = round(root.path(), false)?;
    assert_eq!(again.sent_bytes + again.received_bytes, 0);
    Ok(())
}
