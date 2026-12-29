//! Stripe only the two data batches. Metadata and commit stay on the
//! authenticated primary. One outstanding group bounds memory and makes
//! every direction change a barrier, including R/V checkpoints.
use std::{
    io::{self, BufReader, Read, Write},
    sync::mpsc::{self, Receiver, SyncSender},
    thread,
    time::SystemTime,
};

use crate::{BLOCK, BUFFER, Digest, Monitor, Plan, Root, Summary, transfer};
use anyhow::{Result, ensure};

pub trait Duplex: Read + Write {}
impl<T: Read + Write> Duplex for T {}

/// A separately authenticated connection, bound to this exact transfer.
/// aborter must unblock reads and writes on *all* connections of the group.
pub trait Lane: Duplex + Send {
    fn aborter(&self) -> Result<Box<dyn Fn() + Send + Sync>>;
    fn finish(&mut self) -> Result<()>;
}

/// Called once on both sides after the transfer plan has been agreed.
/// Return additional streams in identical order, or none for one stream.
pub trait LaneSetup {
    fn open(&mut self, primary: &mut dyn Duplex, bytes: u64) -> Result<Vec<Box<dyn Lane>>>;
}

struct Primary<'a, 's, S>(&'a mut BufReader<&'s mut S>);

impl<S: Read> Read for Primary<'_, '_, S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}
impl<S: Write> Write for Primary<'_, '_, S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.get_mut().write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.get_mut().flush()
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn execute<S: Read + Write>(
    stream: &mut BufReader<&mut S>,
    setup: Option<&mut dyn LaneSetup>,
    host: bool,
    root: &Root,
    plan: &Plan<'_>,
    monitor: &mut Monitor<'_>,
    peer_root: Digest,
    published: Option<&mut Vec<Option<SystemTime>>>,
) -> Result<Summary> {
    let lanes = match setup {
        None => vec![],
        Some(setup) => setup.open(
            &mut Primary(stream),
            plan.to_host.bytes + plan.to_guest.bytes,
        )?,
    };
    if lanes.is_empty() {
        return transfer::execute(stream, host, root, plan, monitor, peer_root, published);
    }
    let mut stripe = Stripe::new(Primary(stream), lanes)?;
    let mut framed = BufReader::with_capacity(BUFFER, &mut stripe);
    let result = transfer::execute(&mut framed, host, root, plan, monitor, peer_root, published)?;
    ensure!(framed.buffer().is_empty(), "複数接続の転送に余分なデータ");
    stripe.finish()?;
    Ok(result)
}

// The primary announces a group length. Additional lanes carry one
// numbered slice each. Receivers never read ahead into a later turn.
fn header(sequence: u64, len: usize) -> [u8; 12] {
    let mut bytes = [0; 12];
    bytes[..8].copy_from_slice(&sequence.to_le_bytes());
    bytes[8..].copy_from_slice(&(len as u32).to_le_bytes());
    bytes
}

fn read_header(stream: &mut (impl Read + ?Sized), sequence: u64) -> io::Result<usize> {
    let mut bytes = [0; 12];
    stream.read_exact(&mut bytes)?;
    let len = u32::from_le_bytes(bytes[8..].try_into().unwrap()) as usize;
    if bytes[..8] != sequence.to_le_bytes() || !(1..=BLOCK).contains(&len) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "転送ブロックの番号または長さが不正",
        ));
    }
    Ok(len)
}

enum Operation {
    Send(u64, Vec<u8>),
    Receive(u64, Vec<u8>),
    Finish,
}

fn operate(lane: &mut dyn Lane, op: Operation) -> io::Result<Vec<u8>> {
    match op {
        Operation::Send(seq, data) => {
            lane.write_all(&header(seq, data.len()))?;
            lane.write_all(&data)?;
            lane.flush()?;
            Ok(data)
        }
        Operation::Receive(seq, mut data) => {
            if read_header(lane, seq)? != data.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "追加接続のデータ長が不正",
                ));
            }
            lane.read_exact(&mut data)?;
            Ok(data)
        }
        Operation::Finish => {
            lane.finish().map_err(io::Error::other)?;
            Ok(Vec::new())
        }
    }
}

struct Worker {
    jobs: SyncSender<Operation>,
    results: Receiver<io::Result<Vec<u8>>>,
    buffer: Vec<u8>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Worker {
    fn start(mut lane: Box<dyn Lane>) -> Result<Self> {
        let abort = lane.aborter()?;
        let (jobs, rx) = mpsc::sync_channel(1);
        let (tx, results) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("n2k-tls".into())
            .spawn(move || {
                while let Ok(op) = rx.recv() {
                    let finished = matches!(op, Operation::Finish);
                    let result = operate(&mut *lane, op);
                    let fail = result.is_err();
                    if fail {
                        abort();
                    }
                    if tx.send(result).is_err() || fail || finished {
                        break;
                    }
                }
            })?;
        Ok(Self {
            jobs,
            results,
            thread: Some(thread),
            buffer: Vec::new(),
        })
    }
    fn request(&self, op: Operation) -> io::Result<()> {
        self.jobs
            .send(op)
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))
    }
    fn collect(&mut self) -> io::Result<()> {
        self.buffer = self.results.recv().map_err(io::Error::other)??;
        Ok(())
    }
}

struct Stripe<S> {
    primary: S,
    workers: Vec<Worker>,
    sequence: u64,
    received: Vec<u8>,
    pos: usize,
    failed: bool,
    abort: Option<Box<dyn Fn() + Send + Sync>>,
}

impl<S: Duplex> Stripe<S> {
    fn new(primary: S, lanes: Vec<Box<dyn Lane>>) -> Result<Self> {
        let max = if cfg!(target_os = "android") { 1 } else { 3 };
        ensure!((1..=max).contains(&lanes.len()), "不正な追加接続数");
        let abort = Some(lanes[0].aborter()?);
        let workers = lanes
            .into_iter()
            .map(Worker::start)
            .collect::<Result<_>>()?;
        Ok(Self {
            primary,
            workers,
            sequence: 0,
            received: Vec::with_capacity(BLOCK),
            pos: 0,
            failed: false,
            abort,
        })
    }

    fn width(&self, len: usize) -> usize {
        if len < 32 * 1024 {
            len
        } else {
            len.div_ceil(self.workers.len() + 1)
        }
    }

    fn finish(&mut self) -> Result<()> {
        ensure!(
            self.pos == self.received.len(),
            "複数接続の転送に余分なデータ"
        );
        self.primary.flush()?;
        for w in &self.workers {
            w.request(Operation::Finish)?;
        }
        for w in &mut self.workers {
            w.collect()?;
        }
        self.abort = None;
        Ok(())
    }
}

impl<S> Drop for Stripe<S> {
    fn drop(&mut self) {
        if let Some(abort) = self.abort.take() {
            abort();
        }
        for mut w in self.workers.drain(..) {
            drop(w.jobs);
            drop(w.results);
            if let Some(worker) = w.thread.take() {
                let _ = worker.join();
            }
        }
    }
}

impl<S: Duplex> Stripe<S> {
    // BufWriter retries buffered writes at drop, including after a partial
    // failure. Never enqueue a second job or repeat a frame on a failed lane.
    fn attempt<T>(&mut self, op: impl FnOnce(&mut Self) -> io::Result<T>) -> io::Result<T> {
        if self.failed {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        self.failed = true;
        let result = op(self);
        self.failed = result.is_err();
        if self.failed
            && let Some(abort) = self.abort.take()
        {
            abort();
        }
        result
    }

    fn send_group(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        let data = &data[..data.len().min(BLOCK)];
        let width = self.width(data.len());
        let extra = data.len().div_ceil(width) - 1;
        for (i, (w, chunk)) in self
            .workers
            .iter_mut()
            .zip(data[width..].chunks(width))
            .enumerate()
        {
            let mut buf = std::mem::take(&mut w.buffer);
            buf.clear();
            buf.reserve_exact(chunk.len());
            buf.extend_from_slice(chunk);
            w.request(Operation::Send(self.sequence + i as u64 + 1, buf))?;
        }
        self.primary.write_all(&header(self.sequence, data.len()))?;
        self.primary.write_all(&data[..width])?;
        self.primary.flush()?;
        for w in &mut self.workers[..extra] {
            w.collect()?;
        }
        self.sequence += 1 + extra as u64;
        Ok(data.len())
    }
    fn receive_group(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if self.pos == self.received.len() {
            let len = read_header(&mut self.primary, self.sequence)?;
            let width = self.width(len);
            // Large reads from the transfer pipeline already have their
            // final buffer. Only short reads need a leftover copy.
            let target = if out.len() >= len {
                &mut out[..len]
            } else {
                self.received.resize(len, 0);
                self.pos = 0;
                &mut self.received[..]
            };
            for (i, (w, chunk)) in self
                .workers
                .iter_mut()
                .zip(target[width..].chunks(width))
                .enumerate()
            {
                let mut buf = std::mem::take(&mut w.buffer);
                buf.reserve_exact(chunk.len().saturating_sub(buf.len()));
                buf.resize(chunk.len(), 0);
                w.request(Operation::Receive(self.sequence + i as u64 + 1, buf))?;
            }
            self.primary.read_exact(&mut target[..width])?;
            for (w, chunk) in self
                .workers
                .iter_mut()
                .zip(target[width..].chunks_mut(width))
            {
                w.collect()?;
                chunk.copy_from_slice(&w.buffer);
            }
            self.sequence += len.div_ceil(width) as u64;
            if out.len() >= len {
                return Ok(len);
            }
        }
        let n = out.len().min(self.received.len() - self.pos);
        out[..n].copy_from_slice(&self.received[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}
impl<S: Duplex> Write for Stripe<S> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.attempt(|this| this.send_group(data))
    }
    fn flush(&mut self) -> io::Result<()> {
        self.attempt(|this| this.primary.flush())
    }
}
impl<S: Duplex> Read for Stripe<S> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        self.attempt(|this| this.receive_group(out))
    }
}

#[cfg(test)]
mod tests;
