//! Additional data streams use the same listener and pinned peer as the
//! primary connection. Only that authenticated connection can offer tickets
//! or commit the lane count, and only before the first payload byte.
use super::*;
use n2k_secure::Session;
use n2k_sync::{Duplex, Lane, LaneSetup};
use protocol::{Hello, read, send};
use std::sync::mpsc::{self, RecvTimeoutError};

const MIB: u64 = 1024 * 1024;
const MAX_EXTRA: usize = 3;
type Stream = Box<dyn Lane>;

fn extra_count(bytes: u64, mobile: bool, cores: usize) -> usize {
    if bytes < 64 * MIB {
        0
    } else if bytes >= 256 * MIB && !mobile && cores >= 8 {
        MAX_EXTRA
    } else {
        1
    }
}

// Only the primary transfer owns the registration window. Each ticket is
// specific to one slot and can only be consumed once in that window.
pub(super) struct Pending {
    peer: String,
    tickets: Vec<Option<String>>,
    control: Control,
    ready: mpsc::SyncSender<(usize, Stream)>,
}

impl Pending {
    fn claim(&mut self, peer: &str, ticket: &str) -> Result<usize> {
        ensure!(self.peer == peer, "追加接続の端末が異なる");
        let index = self
            .tickets
            .iter()
            .position(|t| t.as_deref() == Some(ticket))
            .context("追加接続の識別子が不正")?;
        self.tickets[index] = None;
        Ok(index)
    }
}

impl Control {
    fn primary(&self) -> Result<TcpStream> {
        Ok(self
            .socket
            .lock()
            .unwrap()
            .as_ref()
            .context("LAN 接続が終了した")?
            .try_clone()?)
    }

    // Use weak handles so a failed negotiation cannot keep sockets alive.
    // Checking cancellation inside the same lock closes the registration race.
    fn track_lane(&self, socket: TcpStream) -> Result<Arc<TcpStream>> {
        let main = self.primary()?;
        ensure!(
            socket.local_addr()?.ip() == main.local_addr()?.ip()
                && socket.peer_addr()?.ip() == main.peer_addr()?.ip(),
            "追加接続のネットワークが異なる"
        );
        let socket = Arc::new(socket);
        let mut all = self.lanes.lock().unwrap();
        self.check()?;
        all.push(Arc::downgrade(&socket));
        Ok(socket)
    }
}

struct Auxiliary<S> {
    session: Session<S>,
    control: Control,
    _socket: Arc<TcpStream>,
}

impl<S: Read + Write> Read for Auxiliary<S> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.session.read(buf)
    }
}

impl<S: Read + Write> Write for Auxiliary<S> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.session.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.session.flush()
    }
}

impl<S: Read + Write + Send> Lane for Auxiliary<S> {
    fn aborter(&self) -> Result<Box<dyn Fn() + Send + Sync>> {
        let control = self.control.clone();
        Ok(Box::new(move || control.shutdown()))
    }

    fn finish(&mut self) -> Result<()> {
        self.session.finish()?;
        Ok(())
    }
}

impl Engine {
    pub(super) fn accept_lane<S: Read + Write + Send + 'static>(
        &self,
        session: Session<S>,
        addr: SocketAddrV4,
        connection: &Control,
        ticket: &str,
    ) -> Result<()> {
        let socket = connection.primary()?;
        ensure!(
            socket.peer_addr()? == std::net::SocketAddr::V4(addr),
            "追加接続先が異なる"
        );
        let mut pending = self.lanes.lock().unwrap();
        let pending = pending.as_mut().context("追加接続の受付は終了した")?;
        let slot = pending.claim(&session.peer().id, ticket)?;
        let socket = pending.control.track_lane(socket)?;
        connection.authorize()?;
        connection.timeout(1800)?;
        let lane = Auxiliary {
            session,
            control: pending.control.clone(),
            _socket: socket,
        };
        pending
            .ready
            .try_send((slot, Box::new(lane)))
            .map_err(|_| anyhow::anyhow!("追加接続を受け付けられない"))
    }
}

pub(super) struct Setup<'a> {
    pub engine: &'a Engine,
    pub device: &'a Binding,
    pub addr: Option<SocketAddrV4>,
    pub control: &'a Control,
}

impl Setup<'_> {
    // A ticket is meaningful only during the exact authorized transfer
    // which issued it. Recheck after dials too, before committing payload.
    fn check_transfer(&self, addr: SocketAddrV4) -> Result<()> {
        self.control.check()?;
        let data = self.engine.inner();
        let (key, _) = data
            .task
            .as_ref()
            .filter(|(key, owner)| key.1 == self.device.peer && owner.same(self.control))
            .context("追加接続の同期が終了した")?;
        let target = data.prefs.target(&key.0)?;
        ensure!(
            (data.prefs.resident || data.schedule.requested.contains_key(key))
                && target.enabled
                && data.prefs.route(self.device).permits(*addr.ip())
                && self.device.enabled
                && target.binding(&key.1) == Some(self.device),
            "追加接続の同期設定が変わった"
        );
        drop(data);
        ensure!(
            self.device.via.is_none() || lan::on_link(*addr.ip()),
            "直接接続する PC は同じ LAN に接続する"
        );
        Ok(())
    }

    fn host(&self, primary: &mut dyn Duplex, limit: usize) -> Result<Vec<Stream>> {
        let tickets = (0..limit)
            .map(|_| random_hex(32))
            .collect::<Result<Vec<_>>>()
            .unwrap_or_default();
        let (tx, rx) = mpsc::sync_channel(MAX_EXTRA);
        *self.engine.lanes.lock().unwrap() = Some(Pending {
            peer: self.device.peer.clone(),
            tickets: tickets.iter().cloned().map(Some).collect(),
            control: self.control.clone(),
            ready: tx,
        });
        if let Some(listener) = self.engine.workers[0].get() {
            listener.unpark();
        }
        let result = (|| -> Result<Vec<Stream>> {
            send(primary, &tickets)?;
            let count = read::<_, usize>(primary)?;
            ensure!(count <= tickets.len(), "追加接続数が上限を超えた");
            let mut accepted: Vec<Option<Stream>> = (0..count).map(|_| None).collect();
            // The last ticket on a secondary socket can arrive after the
            // guest's count on the primary. Never wait out a sync timeout.
            let end = Instant::now() + SECOND * 2;
            let mut received = 0;
            while received < count && Instant::now() < end {
                self.control.check()?;
                match rx.recv_timeout(Duration::from_millis(50)) {
                    Ok((i, lane)) if i < count => {
                        accepted[i] = Some(lane);
                        received += 1;
                    }
                    Ok(_) | Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {}
                }
            }
            Ok(accepted
                .into_iter()
                .collect::<Option<_>>()
                .unwrap_or_default())
        })();
        self.engine.lanes.lock().unwrap().take();
        let lanes = result?;
        self.control.check()?;
        send(primary, &lanes.len())?;
        Ok(lanes)
    }

    fn dial(&self, addr: SocketAddrV4, ticket: String) -> Result<Stream> {
        self.control.check()?;
        // No discovery or advertised alternate addresses for these sockets.
        ensure!(
            self.control.primary()?.peer_addr()? == std::net::SocketAddr::V4(addr),
            "主接続と追加接続の宛先が異なる"
        );
        let wifi = self.engine.inner().prefs.wifi_only;
        let socket = lan::connect(addr, wifi)?;
        socket.set_nodelay(true)?;
        socket.set_read_timeout(Some(SECOND * 4))?;
        socket.set_write_timeout(Some(SECOND * 4))?;
        let handle = self.control.track_lane(socket)?;
        let mut session = self
            .engine
            .connect_peer(
                Socket(handle.clone()),
                Link::Lan,
                &self.device.peer,
                self.control,
            )?
            .authenticate(&self.device.peer)?;
        send(&mut session, &Hello::Lane { ticket })?;
        handle.set_read_timeout(Some(SECOND * 1800))?;
        handle.set_write_timeout(Some(SECOND * 1800))?;
        Ok(Box::new(Auxiliary {
            session,
            control: self.control.clone(),
            _socket: handle,
        }))
    }

    fn guest(
        &self,
        primary: &mut dyn Duplex,
        addr: SocketAddrV4,
        limit: usize,
    ) -> Result<Vec<Stream>> {
        let mut tickets = read::<_, Vec<String>>(primary)?;
        ensure!(
            tickets.len() <= MAX_EXTRA && tickets.iter().all(|t| t.len() == 64),
            "追加接続の指定が不正"
        );
        // Drop all extras on a failed dial. Both ends still have the same
        // primary byte stream, with no file data in flight.
        // Keep ticket order while respecting the listener's per-IP limit.
        tickets.truncate(limit);
        let mut lanes = thread::scope(|scope| -> Result<Vec<Stream>> {
            let mut opened = Vec::new();
            for batch in tickets.chunks_mut(admission::PER_IP) {
                if let [single] = batch {
                    opened.push(self.dial(addr, std::mem::take(single))?);
                    continue;
                }
                let mut dials = Vec::new();
                for ticket in batch {
                    let ticket = std::mem::take(ticket);
                    dials.push(
                        thread::Builder::new()
                            .name("n2k-lan-connect".into())
                            .spawn_scoped(scope, move || self.dial(addr, ticket))?,
                    );
                }
                for dial in dials {
                    opened.push(
                        dial.join()
                            .map_err(|_| anyhow::anyhow!("追加接続のワーカーが停止した"))??,
                    );
                }
            }
            Ok(opened)
        })
        .unwrap_or_default();
        self.control.check()?;
        send(primary, &lanes.len())?;
        let count = read::<_, usize>(primary)?;
        ensure!(count == 0 || count == lanes.len(), "追加接続数が一致しない");
        lanes.truncate(count);
        Ok(lanes)
    }
}

impl LaneSetup for Setup<'_> {
    fn open(&mut self, primary: &mut dyn Duplex, bytes: u64) -> Result<Vec<Stream>> {
        let Some(addr) = self.addr else {
            return Ok(Vec::new());
        };
        let limit = extra_count(
            bytes,
            cfg!(target_os = "android") || self.device.mobile,
            thread::available_parallelism().map_or(1, usize::from),
        );
        #[cfg(all(test, not(target_os = "android")))]
        let limit = limit.max(self.engine.lane_test.force.load(Ordering::Relaxed));
        // The total payload is part of the agreed plan on both sides.
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.check_transfer(addr)?;
        self.control.timeout(30)?;
        let result = if self.device.host {
            self.host(primary, limit)
        } else {
            self.guest(primary, addr, limit)
        };
        self.control.timeout(1800)?;
        self.check_transfer(addr)?;
        #[cfg(all(test, not(target_os = "android")))]
        if let Ok(lanes) = &result {
            self.engine
                .lane_test
                .opened
                .store(lanes.len(), Ordering::Relaxed);
        }
        result
    }
}

#[cfg(all(test, not(target_os = "android")))]
#[derive(Default)]
pub(super) struct TestConfig {
    pub force: AtomicUsize,
    pub opened: AtomicUsize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lane_thresholds_use_transfer_bytes_and_each_devices_cpu_limit() {
        assert_eq!(extra_count(64 * MIB - 1, false, 16), 0);
        assert_eq!(extra_count(64 * MIB, false, 16), 1);
        assert_eq!(extra_count(256 * MIB - 1, false, 16), 1);
        assert_eq!(extra_count(256 * MIB, false, 8), 3);
        assert_eq!(extra_count(256 * MIB, false, 7), 1);
        assert_eq!(extra_count(256 * MIB, true, 16), 1);
    }

    #[test]
    fn extra_ticket_is_bound_to_one_authenticated_peer_and_one_slot() {
        let mut pending = Pending {
            peer: "trusted".into(),
            tickets: vec![Some("first".into()), Some("second".into())],
            control: Control::default(),
            ready: mpsc::sync_channel(2).0,
        };
        assert!(pending.claim("other", "first").is_err());
        assert!(pending.claim("trusted", "expired").is_err());
        assert_eq!(pending.claim("trusted", "second").unwrap(), 1);
        assert!(pending.claim("trusted", "second").is_err());
        assert_eq!(pending.claim("trusted", "first").unwrap(), 0);
    }

    #[test]
    fn cancellation_interrupts_primary_and_all_registered_lanes() -> Result<()> {
        use std::net::TcpListener;
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let control = Control::default();
        let mut peers = Vec::new();
        let mut handles = Vec::new();
        for i in 0..=MAX_EXTRA {
            let socket = TcpStream::connect(listener.local_addr()?)?;
            let (peer, _) = listener.accept()?;
            peer.set_read_timeout(Some(SECOND))?;
            peers.push(peer);
            if i == 0 {
                control.attach(socket)?;
            } else {
                handles.push(control.track_lane(socket)?);
            }
        }
        control.cancel();
        assert!(control.check().is_err());
        for mut peer in peers {
            match peer.read(&mut [0]) {
                Ok(0) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                    ) => {}
                result => panic!("socket left open after cancellation: {result:?}"),
            }
        }
        Ok(())
    }
}
