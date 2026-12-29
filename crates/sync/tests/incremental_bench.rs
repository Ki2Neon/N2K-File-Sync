//! Windows loopback benchmark for the two sync protocols. Run with
//! cargo test --release -p n2k-sync --test incremental_bench -- --ignored --nocapture
//!
//! Each endpoint has 100,000 logical documents. Unchanged documents share a
//! read-only backing file to keep setup independent of NTFS directory costs.
//! Opens, hashing, TCP I/O, history commits and received files are real. This
//! measures the sync core, excluding TLS, discovery, indexing and Android IPC.
#![cfg(windows)]

use anyhow::{Result, bail, ensure};
use n2k_sync::{Delta, DocumentStage, DocumentTree, Mode, Options, sync_delta, sync_documents};
use std::{
    collections::HashSet,
    env, fs,
    io::{self, Read, Seek, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{self, Command},
    sync::{Arc, Mutex, atomic::AtomicBool},
    thread,
    time::{Duration, Instant},
};
use tempfile::NamedTempFile;

const DIRS: usize = 100;
const PER_DIR: usize = 1_000;
const SIZE: usize = 4_096;

#[derive(Default)]
struct Reads {
    previous: Option<fs::File>,
    opens: u64,
    bodies: u64,
    bytes: u64,
}

impl Reads {
    // try_clone shares the file position. Each endpoint accesses one body at
    // a time and these single-block files have no seek/reuse passes. A final
    // metadata-only reopen in verify_existing has an offset of zero.
    fn finish(&mut self) -> Result<()> {
        if let Some(mut file) = self.previous.take() {
            let n = file.stream_position()?;
            ensure!(n == 0 || n == SIZE as u64);
            self.bodies += u64::from(n != 0);
            self.bytes += n;
        }
        Ok(())
    }
}

struct Tree {
    base: PathBuf,
    edits: HashSet<String>,
    reads: Mutex<Reads>,
}

impl DocumentTree for Tree {
    fn entries(&self, parent: &str) -> Result<Vec<(String, bool)>> {
        if parent.is_empty() {
            Ok((0..DIRS).map(|i| (format!("d{i:02}"), true)).collect())
        } else {
            Ok((0..PER_DIR).map(|i| (format!("f{i:03}"), false)).collect())
        }
    }

    fn has_gitignore(&self, _: &str) -> Result<bool> {
        Ok(false)
    }

    fn create_dir(&self, _: &str) -> Result<()> {
        bail!("all benchmark directories must already exist")
    }

    fn open(&self, path: &str) -> Result<fs::File> {
        let file = fs::File::open(self.base.join(if self.edits.contains(path) {
            "edited"
        } else {
            "original"
        }))?;
        let mut reads = self.reads.lock().unwrap();
        reads.finish()?;
        reads.opens += 1;
        reads.previous = Some(file.try_clone()?);
        Ok(file)
    }

    fn stage(&self, parent: &str) -> Result<Box<dyn DocumentStage>> {
        Ok(Box::new(Stage(
            NamedTempFile::new_in(self.base.join("received"))?,
            parent.to_owned(),
        )))
    }
}

struct Stage(NamedTempFile, String);

impl DocumentStage for Stage {
    fn file(&mut self) -> &mut fs::File {
        self.0.as_file_mut()
    }

    fn persist(self: Box<Self>, name: &str, replace: bool) -> Result<()> {
        ensure!(replace);
        let to = self.0.path().with_file_name(format!("{}-{name}", self.1));
        self.0.persist_noclobber(to).map_err(|e| e.error)?;
        Ok(())
    }
}

struct Wire(TcpStream, u64);

impl Read for Wire {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for Wire {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.0.write(buf)?;
        self.1 += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

fn peak_working_set() -> Result<u64> {
    let query = format!("(Get-Process -Id {}).PeakWorkingSet64", process::id());
    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &query])
        .output()?;
    ensure!(output.status.success(), "could not read peak working set");
    Ok(std::str::from_utf8(&output.stdout)?.trim().parse()?)
}

fn trial(root: &Path, sparse: bool, count: usize, warmup: bool) -> Result<()> {
    // Spread a batch across all directories instead of testing a single hot folder.
    let paths: Vec<_> = (0..count)
        .map(|i| format!("d{:02}/f{:03}", i % DIRS, i / DIRS))
        .collect();
    let side = |host: bool| -> Result<_> {
        let id = if host { "host" } else { "guest" };
        let base = root.join(id);
        fs::create_dir_all(base.join("received"))?;
        fs::write(base.join("original"), [1; SIZE])?;
        fs::write(base.join("edited"), [2; SIZE])?;
        let opts = Options {
            root: format!("content://benchmark/tree/{id}").into(),
            state_dir: base.join("state"),
            peer_id: if host { "guest" } else { "host" }.into(),
            is_host: host,
            mode: Mode::Both,
            gitignore: false,
            policy: Some(n2k_sync::Policy {
                source_is_host: true,
                exclude_git: false,
                prefer_source: true,
            }),
            one_way: None,
            relay: None,
        };
        let delta = Delta {
            full: false,
            paths: if host { paths.clone() } else { Vec::new() },
        };
        let tree = Arc::new(Tree {
            base,
            edits: delta.paths.iter().cloned().collect(),
            reads: Mutex::default(),
        });
        Ok((opts, tree, delta))
    };
    let left = side(true)?;
    let right = side(false)?;
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let guest = TcpStream::connect(listener.local_addr()?)?;
    let host = listener.accept()?.0;
    for socket in [&host, &guest] {
        socket.set_nodelay(true)?;
        socket.set_read_timeout(Some(Duration::from_secs(180)))?;
        socket.set_write_timeout(Some(Duration::from_secs(180)))?;
    }
    let run = |socket, (opts, tree, delta): (Options, Arc<Tree>, Delta)| -> Result<_> {
        let mut wire = Wire(socket, 0);
        let cancel = AtomicBool::new(false);
        let stats = if sparse {
            let (stats, report) = sync_delta(
                &mut wire,
                &opts,
                Some(tree.clone()),
                None,
                &delta,
                |_| {},
                &cancel,
            )?;
            ensure!(!report.full && report.files.len() == count);
            stats
        } else {
            sync_documents(&mut wire, &opts, tree.clone(), |_| {}, &cancel)?
        };
        ensure!(stats.conflicts == 0);
        ensure!(stats.sent_files == if opts.is_host { count as u64 } else { 0 });
        ensure!(stats.received_files == if opts.is_host { 0 } else { count as u64 });
        let mut reads = tree.reads.lock().unwrap();
        reads.finish()?;
        Ok((wire.1, reads.opens, reads.bodies, reads.bytes))
    };
    let start = Instant::now();
    let (a, b) = thread::scope(|scope| {
        let other = scope.spawn(move || run(host, left));
        let b = run(guest, right);
        (other.join().unwrap(), b)
    });
    let elapsed = start.elapsed();
    let (a, b) = (a?, b?);
    let bodies = a.2 + b.2;
    let bytes = a.3 + b.3;
    let scanned = if sparse { count } else { DIRS * PER_DIR };
    ensure!(bodies == 2 * (scanned + count) as u64 && bytes == bodies * SIZE as u64);
    if !warmup {
        let peak = peak_working_set()?;
        println!(
            "protocol={} edits={count} opens={} body_reads={bodies} body_bytes={bytes} tcp_bytes={} ms={:.2} peak_ws_bytes={peak}",
            if sparse { "delta" } else { "full" },
            a.1 + b.1,
            a.0 + b.0,
            elapsed.as_secs_f64() * 1000.0,
        );
    }
    let output = root.join("guest/received");
    ensure!(fs::read_dir(&output)?.count() == count);
    for path in paths {
        ensure!(fs::read(output.join(path.replace('/', "-")))? == [2; SIZE]);
    }
    Ok(())
}

#[test]
#[ignore = "100,000 logical documents per endpoint, Windows loopback"]
fn compare_incremental() -> Result<()> {
    if let Some(seed) = env::var_os("N2K_BENCH_SEED") {
        let root = tempfile::tempdir()?;
        for id in ["host", "guest"] {
            let folder = format!("{id}/state/sync");
            let destination = root.path().join(&folder);
            fs::create_dir_all(&destination)?;
            for file in fs::read_dir(Path::new(&seed).join(folder))? {
                let file = file?;
                if file.path().extension().is_some_and(|e| e == "bin") {
                    fs::copy(file.path(), destination.join(file.file_name()))?;
                }
            }
        }
        return trial(
            root.path(),
            env::var("N2K_BENCH_MODE")? == "delta",
            env::var("N2K_BENCH_EDITS")?.parse()?,
            false,
        );
    }
    // Build one identical initial history. A fresh process for each trial
    // isolates the Windows high-water mark from setup and earlier trials.
    let seed = tempfile::tempdir()?;
    trial(seed.path(), false, 0, true)?;
    for edits in [0, 1, 1_000] {
        for mode in ["full", "delta"] {
            let status = Command::new(env::current_exe()?)
                .args(["--ignored", "--nocapture", "--exact", "compare_incremental"])
                .env("N2K_BENCH_SEED", seed.path())
                .env("N2K_BENCH_MODE", mode)
                .env("N2K_BENCH_EDITS", edits.to_string())
                .status()?;
            ensure!(status.success(), "failed {mode} trial with {edits} edits");
        }
    }
    Ok(())
}
