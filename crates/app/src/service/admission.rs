//! Incoming LAN connections have separate budgets for TLS, route selection
//! and authorized traffic. The permit follows a socket handed to a data lane.
use super::*;
use std::{io, net::Ipv4Addr};

const PENDING: usize = 6;
const AUTHORIZED: usize = 6;
pub(super) const PER_IP: usize = 2;
const PHASE_TIMEOUT: Duration = Duration::from_secs(10);
// Eight new handshakes per second per address, with room for a burst of
// registrations, immediate syncs and parallel data lanes.
const TOKEN: Duration = Duration::from_millis(125);
const BURST: Duration = Duration::from_secs(2);
const MAX_SOURCES: usize = 256;

struct Source {
    pending: usize,
    credit: Duration,
    updated: Instant,
}

#[derive(Default)]
struct Counts {
    pending: usize,
    authorized: usize,
    sources: HashMap<Ipv4Addr, Source>,
}

#[derive(Clone, Default)]
pub(super) struct Pool(Arc<Mutex<Counts>>);

impl Pool {
    pub(super) fn admit(&self, ip: Ipv4Addr, now: Instant) -> Option<Arc<Permit>> {
        let mut counts = self.0.lock().unwrap();
        if counts.pending >= PENDING {
            return None;
        }
        counts
            .sources
            .retain(|_, s| s.pending > 0 || now.saturating_duration_since(s.updated) < BURST);
        if counts.sources.len() >= MAX_SOURCES && !counts.sources.contains_key(&ip) {
            return None;
        }
        let source = counts.sources.entry(ip).or_insert(Source {
            pending: 0,
            credit: BURST,
            updated: now,
        });
        if source.pending >= PER_IP {
            return None;
        }
        let credit = source.credit + now.saturating_duration_since(source.updated);
        source.credit = credit.min(BURST).checked_sub(TOKEN)?;
        source.updated = now;
        source.pending += 1;
        counts.pending += 1;
        Some(Arc::new(Permit {
            ip,
            pool: self.clone(),
            phase: Mutex::new(Phase::Tls(now + PHASE_TIMEOUT)),
        }))
    }

    #[cfg(all(test, not(target_os = "android")))]
    pub(super) fn counts(&self) -> (usize, usize) {
        let c = self.0.lock().unwrap();
        (c.pending, c.authorized)
    }
}

#[derive(Clone, Copy)]
enum Phase {
    Tls(Instant),
    Routing(Instant),
    Authorized,
}

pub(super) struct Permit {
    ip: Ipv4Addr,
    pool: Pool,
    phase: Mutex<Phase>,
}

impl Permit {
    fn routing(&self, now: Instant) -> Result<()> {
        let mut phase = self.phase.lock().unwrap();
        ensure!(
            matches!(*phase, Phase::Tls(end) if now < end),
            "TLS 接続期限切れ"
        );
        *phase = Phase::Routing(now + PHASE_TIMEOUT);
        Ok(())
    }

    fn authorize(&self, now: Instant) -> Result<()> {
        let mut phase = self.phase.lock().unwrap();
        ensure!(
            matches!(*phase, Phase::Routing(end) if now < end),
            "接続の承認期限切れ"
        );
        let mut counts = self.pool.0.lock().unwrap();
        ensure!(counts.authorized < AUTHORIZED, "認証済み接続の上限に達した");
        counts.authorized += 1;
        self.release_pending(&mut counts);
        *phase = Phase::Authorized;
        Ok(())
    }

    fn release_pending(&self, counts: &mut Counts) {
        counts.sources.get_mut(&self.ip).unwrap().pending -= 1;
        counts.pending -= 1;
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut counts = self.pool.0.lock().unwrap();
        if matches!(self.phase.get_mut().unwrap(), Phase::Authorized) {
            counts.authorized -= 1;
        } else {
            self.release_pending(&mut counts);
        }
    }
}

impl Control {
    pub(super) fn routing(&self) -> Result<()> {
        self.check()?;
        if let Some(permit) = &self.admission {
            permit.routing(Instant::now())?;
        }
        Ok(())
    }

    pub(super) fn authorize(&self) -> Result<()> {
        self.check()?;
        if let Some(permit) = &self.admission {
            permit.authorize(Instant::now())?;
            self.timeout(10)?;
        }
        Ok(())
    }
}

// Recompute the remaining time before *each* blocking operation. A trickle
// of successful reads must not reset the budget. After authorization the
// transfer controls its own timeouts without taking this lock on every I/O.
pub(super) struct Incoming {
    stream: Socket,
    permit: Arc<Permit>,
    authorized: bool,
}

impl Incoming {
    pub(super) fn new(stream: Socket, permit: Arc<Permit>) -> Self {
        Self {
            stream,
            permit,
            authorized: false,
        }
    }

    fn prepare(&mut self, read: bool) -> io::Result<()> {
        if !self.authorized {
            let deadline = match *self.permit.phase.lock().unwrap() {
                Phase::Tls(end) | Phase::Routing(end) => end,
                Phase::Authorized => {
                    self.authorized = true;
                    return Ok(());
                }
            };
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            if read {
                self.stream.0.set_read_timeout(Some(left))?;
            } else {
                self.stream.0.set_write_timeout(Some(left))?;
            }
        }
        Ok(())
    }
}

impl Read for Incoming {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.prepare(true)?;
        self.stream.read(bytes)
    }
}

impl Write for Incoming {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.prepare(false)?;
        self.stream.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

#[cfg(all(test, not(target_os = "android")))]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn per_source_quota_and_rate_refill_are_independent() {
        let pool = Pool::default();
        let now = Instant::now();
        let ip = Ipv4Addr::LOCALHOST;
        let other = Ipv4Addr::new(127, 0, 0, 2);
        let first = pool.admit(ip, now).unwrap();
        let second = pool.admit(ip, now).unwrap();
        assert!(pool.admit(ip, now).is_none());
        assert!(pool.admit(other, now).is_some());
        drop((first, second));
        for _ in 2..16 {
            assert!(pool.admit(ip, now).is_some());
        }
        assert!(pool.admit(ip, now + TOKEN / 2).is_none());
        assert!(pool.admit(other, now).is_some());
        assert!(pool.admit(ip, now + TOKEN).is_some());
        assert!(pool.admit(ip, now + TOKEN).is_none());
        assert!(pool.admit(other, now + BURST + TOKEN).is_some());
        assert_eq!(pool.0.lock().unwrap().sources.len(), 1);
    }

    #[test]
    fn authorization_releases_both_pending_quotas_and_drop_returns_slots() {
        let now = Instant::now();
        let pool = Pool::default();
        let active = (0..AUTHORIZED)
            .map(|_| {
                let permit = pool.admit(Ipv4Addr::LOCALHOST, now).unwrap();
                permit.routing(now).unwrap();
                permit.authorize(now).unwrap();
                permit
            })
            .collect::<Vec<_>>();
        assert_eq!(pool.counts(), (0, AUTHORIZED));
        let pending = (0..PENDING)
            .map(|i| {
                pool.admit(Ipv4Addr::new(127, 0, 0, (1 + i / 2) as u8), now)
                    .unwrap()
            })
            .collect::<Vec<_>>();
        assert!(pool.admit(Ipv4Addr::new(127, 0, 0, 9), now).is_none());
        pending[0].routing(now).unwrap();
        assert!(pending[0].authorize(now).is_err());
        assert_eq!(pool.counts(), (PENDING, AUTHORIZED));
        drop((active, pending));
        assert_eq!(pool.counts(), (0, 0));
    }

    #[test]
    fn phases_cannot_be_skipped_restarted_or_promoted_after_expiry() {
        let now = Instant::now();
        let pool = Pool::default();
        let permit = pool.admit(Ipv4Addr::LOCALHOST, now).unwrap();
        assert!(permit.authorize(now).is_err());
        assert!(permit.routing(now + PHASE_TIMEOUT).is_err());
        let other = pool.admit(Ipv4Addr::LOCALHOST, now).unwrap();
        let next = now + PHASE_TIMEOUT / 2;
        other.routing(next).unwrap();
        assert!(other.routing(next).is_err());
        assert!(other.authorize(next + PHASE_TIMEOUT).is_err());
    }

    #[test]
    fn authorized_timeout_applies_to_the_handle_that_actually_reads() -> Result<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let mut client = TcpStream::connect(listener.local_addr()?)?;
        let (stream, _) = listener.accept()?;
        let permit = Pool::default()
            .admit(Ipv4Addr::LOCALHOST, Instant::now())
            .unwrap();
        let ctl = Control {
            admission: Some(permit.clone()),
            ..Default::default()
        };
        let mut server = Incoming::new(ctl.attach(stream)?, permit);
        client.write_all(b"AB")?;
        server.read_exact(&mut [0])?;
        ctl.routing()?;
        ctl.authorize()?;
        for secs in [180, 1800, 5] {
            ctl.timeout(secs)?;
            server.prepare(true)?;
            assert_eq!(server.stream.0.read_timeout()?, Some(SECOND * secs as u32));
            assert_eq!(server.stream.0.write_timeout()?, Some(SECOND * secs as u32));
        }
        Ok(())
    }

    #[test]
    fn data_already_buffered_does_not_extend_a_deadline() -> Result<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let mut client = TcpStream::connect(listener.local_addr()?)?;
        let (stream, _) = listener.accept()?;
        let pool = Pool::default();
        let permit = pool.admit(Ipv4Addr::LOCALHOST, Instant::now()).unwrap();
        let mut server = Incoming::new(Control::default().attach(stream)?, permit.clone());
        client.write_all(b"AB")?;
        server.read_exact(&mut [0])?;
        for phase in [Phase::Tls(Instant::now()), Phase::Routing(Instant::now())] {
            *permit.phase.lock().unwrap() = phase;
            assert_eq!(
                server.read(&mut [0]).unwrap_err().kind(),
                io::ErrorKind::TimedOut
            );
            assert_eq!(
                server.write(b"C").unwrap_err().kind(),
                io::ErrorKind::TimedOut
            );
        }
        Ok(())
    }
}
