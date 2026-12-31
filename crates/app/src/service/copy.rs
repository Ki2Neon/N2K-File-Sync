//! Small bounded manifests over the already authenticated session. Negotiate
//! missing files first, stream only those bytes, then acknowledge the manifest.
use super::*;
use n2k_sync::{
    Phase, Progress,
    archive::{self, Archive, Budget, Scan, Source},
};
use protocol::{read, send};

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Default)]
pub(super) struct Size {
    pub entries: u32,
    pub bytes: u64,
}

#[derive(Serialize, Deserialize)]
struct Item {
    path: String,
    file: Option<(u64, [u8; 32])>,
    verify: bool,
}

struct Part {
    item: Item,
    file: Option<(usize, Source)>,
}

#[derive(Default)]
pub(super) struct Batch {
    pub size: Size,
    roots: Vec<Archive>,
    parts: Vec<Part>,
    budget: Budget,
    paths: HashSet<String>,
}

struct Meter<'a> {
    engine: &'a Engine,
    state: Progress,
    last: Instant,
}

impl<'a> Meter<'a> {
    fn new(engine: &'a Engine, phase: Phase, total_bytes: u64, total_files: u64) -> Self {
        let phase = if total_bytes == 0 {
            Phase::Comparing
        } else {
            phase
        };
        let mut m = Self {
            engine,
            state: Progress {
                phase,
                path: String::new(),
                completed_files: 0,
                transferred_bytes: 0,
                total_bytes,
                total_files,
            },
            last: Instant::now(),
        };
        m.report();
        m
    }

    fn report(&mut self) {
        let mut data = self.engine.inner();
        let Inner { prefs, status, .. } = &mut *data;
        if let Some(active) = &mut status.active {
            self.last = Instant::now();
            let peer = prefs
                .target(&active.target)
                .ok()
                .and_then(|t| t.binding(&active.peer))
                .map_or("転送", |b| b.name.as_str());
            active.update(self.state.clone(), peer, self.last);
            self.engine.changes.send_replace(());
        }
    }

    fn add(&mut self, n: u64) {
        self.state.transferred_bytes += n;
        if self.last.elapsed() >= Duration::from_millis(125) {
            self.report();
        }
    }

    fn finish(&mut self) {
        self.state.phase = Phase::Finishing;
        self.report();
    }

    fn complete(&mut self) {
        self.state.completed_files += 1;
        self.add(0);
    }
}

impl Batch {
    fn push(&mut self, path: String, file: Option<(usize, Source)>, verify: bool) -> Result<()> {
        self.budget.name(&path)?;
        ensure!(
            self.paths.insert(archive::key(&path)),
            "重複するファイル名がある"
        );
        let item = Item {
            path,
            verify,
            file: file.as_ref().map(|(_, s)| (s.size, s.digest)),
        };
        self.size.entries += 1;
        self.size.bytes = self
            .size
            .bytes
            .checked_add(item.file.map_or(0, |f| f.0))
            .context("合計容量が大きすぎる")?;
        self.parts.push(Part { item, file });
        Ok(())
    }

    pub fn add(
        &mut self,
        root: Archive,
        prefix: &str,
        control: &Control,
        include: impl Fn(&str, bool) -> bool,
    ) -> Result<()> {
        self.collect(root, prefix, control, include, Scan::Fresh)
    }

    pub fn collect(
        &mut self,
        root: Archive,
        prefix: &str,
        control: &Control,
        include: impl Fn(&str, bool) -> bool,
        mode: Scan<'_>,
    ) -> Result<()> {
        if !prefix.is_empty() {
            self.push(prefix.into(), None, false)?;
        }
        let index = self.roots.len();
        root.scan(&control.stop, mode, include, |name, src| {
            let path = if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix}/{name}")
            };
            let verify = matches!(mode, Scan::Backup{cutoff:Some((now,days)),..}
                if src.as_ref().is_some_and(|s|s.due(now,days)));
            self.push(path, src.map(|s| (index, s)), verify)
        })?;
        self.roots.push(root);
        Ok(())
    }

    pub fn files(&self) -> impl Iterator<Item = (&Archive, &Source, bool)> {
        self.parts.iter().filter_map(|p| {
            p.file
                .as_ref()
                .map(|(i, s)| (&self.roots[*i], s, p.item.verify))
        })
    }

    pub fn send(
        &self,
        engine: &Engine,
        stream: &mut (impl Read + Write),
        control: &Control,
    ) -> Result<(Totals, [u8; 32])> {
        let mut receipt = blake3::Hasher::new();
        for part in &self.parts {
            control.check()?;
            receipt.update(&serde_json::to_vec(&part.item)?);
            send(stream, &part.item)?;
        }
        let mut wanted = vec![0u8; self.parts.len()];
        stream.read_exact(&mut wanted)?;
        let mut totals = Totals::default();
        let mut bytes = 0;
        for (part, want) in self.parts.iter().zip(&wanted) {
            ensure!(
                *want <= 1 && (*want == 0 || part.file.is_some()),
                "不正なファイル要求"
            );
            if let Some((_, s)) = &part.file {
                if *want == 1 {
                    bytes += s.size;
                    totals.sent += 1;
                } else {
                    totals.skipped += 1;
                }
            }
        }
        let mut meter = Meter::new(engine, Phase::Sending, bytes, totals.sent);
        for (part, want) in self.parts.iter().zip(wanted) {
            if want == 1
                && let Some((index, s)) = &part.file
            {
                self.roots[*index].send(s, stream, &control.stop, |n| meter.add(n))?;
                totals.sent_bytes += s.size;
                meter.complete();
            }
        }
        meter.finish();
        let (ack, root): ([u8; 32], [u8; 32]) = read(stream)?;
        ensure!(
            &ack == receipt.finalize().as_bytes(),
            "相手の保存確認が一致しない"
        );
        Ok((totals, root))
    }
}

pub(super) fn receive(
    engine: &Engine,
    stream: &mut (impl Read + Write),
    control: &Control,
    root: &Archive,
    size: Size,
    cache: Option<&archive::DigestCache>,
    allowed: impl Fn(&str, bool) -> bool,
) -> Result<Totals> {
    ensure!(size.entries <= 150_000, "ファイル数が多すぎる");
    let mut budget = Budget::default();
    let mut paths = HashSet::new();
    let mut receipt = blake3::Hasher::new();
    let mut bytes = 0u64;
    let mut parts = Vec::new();
    for _ in 0..size.entries {
        control.check()?;
        let item: Item = read(stream)?;
        budget.name(&item.path)?;
        ensure!(
            paths.insert(archive::key(&item.path)) && allowed(&item.path, item.file.is_none()),
            "受信を許可していない種類または同名のファイル"
        );
        if let Some((n, _)) = item.file {
            bytes = bytes.checked_add(n).context("転送量が不正")?;
            ensure!(bytes <= size.bytes, "申告された容量を超えた");
        }
        receipt.update(&serde_json::to_vec(&item)?);
        parts.push(item);
    }
    ensure!(bytes == size.bytes, "ファイルサイズが一致しない");
    let mut totals = Totals::default();
    let mut dst = root.destination();
    let mut plans = Vec::new();
    let mut wanted = Vec::new();
    for item in parts {
        control.check()?;
        let Some((n, digest)) = item.file else {
            if dst.directory(&item.path)? {
                totals.folders += 1;
            }
            wanted.push(0);
            continue;
        };
        let plan = dst.plan(
            &item.path,
            n,
            digest,
            &control.stop,
            cache.filter(|_| !item.verify),
        )?;
        if plan.present() {
            totals.skipped += 1;
            wanted.push(0);
        } else {
            if plan.alternate() {
                totals.conflicts += 1;
            }
            totals.received_bytes += n;
            wanted.push(1);
        }
        if !plan.present() || item.verify {
            plans.push((plan, item.verify));
        }
    }
    stream.write_all(&wanted)?;
    stream.flush()?;
    let mut meter = Meter::new(
        engine,
        Phase::Receiving,
        totals.received_bytes,
        wanted.iter().filter(|&&w| w == 1).count() as u64,
    );
    for (plan, _) in &plans {
        if plan.present() {
            continue;
        }
        dst.receive(plan, stream, &control.stop, |n| meter.add(n))?;
        meter.complete();
        totals.received += 1;
    }
    meter.finish();
    for (plan, verify) in plans {
        if verify {
            dst.confirm(&plan, &control.stop)?;
        }
    }
    control.check()?;
    send(stream, &(*receipt.finalize().as_bytes(), root.id()))?;
    Ok(totals)
}
