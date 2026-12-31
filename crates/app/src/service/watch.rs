//! Native notifications are hints to reconcile an existing, approved target.
//! No path from an OS event or network packet ever becomes a sync root.
use super::*;
use crate::platform::{WATCH_INTERVAL as TICK, WatchScope};
use std::{path::PathBuf, sync::mpsc};

type Location = (String, PathBuf, Option<String>, WatchScope);
const QUIET: Duration = Duration::from_millis(280);
const MAX_DELAY: Duration = Duration::from_secs(2);

// Transfers are serialized. A later request can replace a timed-out waiter,
// but cannot be acknowledged by a poll that began before it was issued.
#[derive(Default)]
pub(super) struct Flush(Mutex<Option<mpsc::Sender<bool>>>);

impl Flush {
    fn wait(&self, worker: &thread::Thread, control: &Control) -> Result<()> {
        let (tx, rx) = mpsc::channel();
        self.0.lock().unwrap().replace(tx);
        worker.unpark();
        let deadline = Instant::now() + SECOND * 3;
        loop {
            control.check()?;
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(true) => return Ok(()),
                Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
                _ => bail!("監視中の変更を取得できない"),
            }
        }
    }
}

#[derive(Default)]
struct Pending(HashMap<String, (Instant, Instant)>);

impl Pending {
    fn record(&mut self, id: String, now: Instant) {
        self.0.entry(id).or_insert((now, now)).1 = now;
    }
    fn due(&mut self, now: Instant) -> Vec<String> {
        let mut due = Vec::new();
        self.0.retain(|id, (first, last)| {
            if now.duration_since(*last) >= QUIET || now.duration_since(*first) >= MAX_DELAY {
                due.push(id.clone());
                false
            } else {
                true
            }
        });
        due
    }
}

impl Binding {
    fn watches(&self, instant: bool, filtered: bool) -> bool {
        self.enabled
            && (instant || self.remote_features.is_some_and(|f| f.instant))
            && (self.sends() || filtered || self.remote_features.is_some_and(|f| f.gitignore))
    }
}

fn watch_locations(target: &Target, sends: bool, locations: &mut Vec<Location>) -> Result<()> {
    let (folder, file) = target.folder()?;
    let uri = target.profile.tree_uri.clone();
    let path = if uri.is_some() {
        target.location()?
    } else {
        folder.to_owned()
    };
    let watch = |dir, scope| (target.id.clone(), dir, uri.clone(), scope);
    let scope = match (sends, file) {
        (true, Some(file)) => WatchScope::File(file.to_owned()),
        (true, None) => WatchScope::Tree,
        (false, Some(_)) => WatchScope::File(".gitignore".to_owned()),
        (false, None) => WatchScope::Rules,
    };
    locations.push(watch(path.clone(), scope));
    if target.gitignore
        || target
            .devices
            .iter()
            .any(|b| b.available() && b.remote_features.is_some_and(|f| f.gitignore))
    {
        // A single-file watch otherwise misses the edit that un-ignores that
        // file. Repository-level rules can likewise re-enable a subfolder.
        if sends && file.is_some_and(|name| name != ".gitignore") {
            locations.push(watch(
                path.clone(),
                WatchScope::File(".gitignore".to_owned()),
            ));
        }
        if uri.is_none() {
            for parent in n2k_sync::gitignore_ancestors(&path)? {
                locations.push(watch(parent, WatchScope::File(".gitignore".to_owned())));
            }
        }
    }
    Ok(())
}

impl Inner {
    fn watch_enabled(&self, target: &Target) -> bool {
        self.prefs.resident
            && target.sharing.normal()
            && target.enabled
            && target.devices.iter().any(|b| b.available())
    }

    pub(super) fn mark_changed(&mut self, id: Option<&str>) {
        self.mark_links(id, None, false);
    }

    pub(super) fn mark_links(&mut self, id: Option<&str>, peer: Option<&str>, watched_only: bool) {
        if !self.prefs.resident {
            return;
        }
        for t in self
            .prefs
            .targets
            .iter()
            .filter(|t| t.enabled && id.is_none_or(|s| s == t.id))
        {
            for b in t.devices.iter().filter(|b| {
                b.available()
                    && peer.is_none_or(|p| p == b.peer)
                    && (!watched_only || b.watches(self.prefs.instant, t.gitignore))
            }) {
                let key = (t.id.clone(), b.peer.clone());
                self.schedule.wake(&key, Instant::now());
                self.schedule.dirty.insert(key);
                if self.prefs.usb(b) {
                    self.last_usb_check = None;
                }
            }
        }
    }
}

impl Engine {
    /// Commit already queued hints before a manual sync reads the index.
    /// The quiet period applies only to scheduling automatic connections.
    pub(super) fn flush_watches(&self, control: &Control) -> Result<()> {
        control.check()?;
        if !self.inner().prefs.resident {
            return Ok(());
        }
        let Some(worker) = self.workers[2].get() else {
            // A standalone engine has no native notifications to drain.
            ensure!(
                self.index.monitor_revision.load(Ordering::Acquire) == usize::MAX,
                "変更監視の開始を待機中"
            );
            return Ok(());
        };
        self.watch_flush.wait(worker, control)
    }

    pub(super) fn invalidate_watches(&self) {
        self.watch_revision.fetch_add(1, Ordering::Release);
        // A completion notification can wake this worker before the first
        // successful direct session has published its new LAN address. Do not
        // leave the worker sleeping on an empty route list for a full minute.
        if let Some(worker) = self.workers[2].get() {
            worker.unpark();
        }
    }

    fn watch_issue(&self, message: String) {
        let mut data = self.inner();
        if message != data.status.watch_issue {
            data.status.watch_issue = message;
            self.changes.send_replace(());
        }
    }

    pub(super) fn start_monitor(self: &Arc<Self>) {
        self.index.monitor_revision.store(0, Ordering::Release);
        self.start_patrol();
        // Recover changes made while the application was stopped, even when
        // this endpoint is the listener and the peer uses a long interval.
        self.inner().mark_links(None, None, true);
        let weak = Arc::downgrade(self);
        thread::spawn(move || {
            let mut revision = 0;
            let mut monitor = None;
            let mut retry: Option<Instant> = None;
            let mut pending = Pending::default();
            let mut signals = lan::ChangeClient::default();
            let mut routes = lan::Routes::new();
            let mut wifi = false;
            let mut folders: Vec<Location> = Vec::new();
            while let Some(engine) = weak.upgrade() {
                if engine.stopping() {
                    break;
                }
                engine.workers[2].get_or_init(thread::current);
                let flush = engine.watch_flush.0.lock().unwrap().take();
                let stamp = engine.watch_revision.load(Ordering::Acquire);
                let repair = retry.is_some_and(|t| t <= Instant::now());
                if revision != stamp || repair {
                    revision = stamp;
                    let (targets, connections, wifi_only) = {
                        let data = engine.inner();
                        let targets = data
                            .prefs
                            .targets
                            .iter()
                            .filter(|t| data.watch_enabled(t))
                            .cloned()
                            .collect::<Vec<_>>();
                        let connections = data
                            .prefs
                            .targets
                            .iter()
                            .filter(|t| data.prefs.resident && t.enabled)
                            .flat_map(|t| &t.devices)
                            .filter(|b| {
                                b.available()
                                    && !b.host
                                    && b.address
                                        .parse()
                                        .is_ok_and(|ip| data.prefs.route(b).permits(ip))
                                    && b.remote_features.is_some()
                            })
                            .filter_map(|b| {
                                Some((b.grant.clone(), lan::parse(&b.address, b.port).ok()?))
                            })
                            .collect::<lan::Routes>();
                        (targets, connections, data.prefs.wifi_only)
                    };
                    if connections != routes || wifi_only != wifi {
                        signals.reset();
                        routes = connections;
                        wifi = wifi_only;
                    }
                    let mut locations = Vec::new();
                    let mut error = None;
                    for target in &targets {
                        // A receiving endpoint may also have independent edits.
                        // Only the wake-up policy depends on instant mode.
                        if let Err(e) = watch_locations(target, true, &mut locations) {
                            error = Some(e);
                        }
                    }
                    if locations != folders
                        || retry.is_some()
                        || (monitor.is_none() && !locations.is_empty())
                    {
                        let previous = std::mem::take(&mut folders);
                        pending
                            .0
                            .retain(|id, _| locations.iter().any(|(watch, ..)| id == watch));
                        folders = locations;
                        if folders.is_empty() {
                            monitor = None;
                        } else {
                            if monitor.is_none() {
                                match platform::FolderMonitor::new() {
                                    Ok(watcher) => monitor = Some(watcher),
                                    Err(e) => error = Some(e),
                                }
                            }
                            if let Some(w) = &mut monitor
                                && let Err(e) = w.configure(&folders)
                            {
                                error = Some(e);
                            }
                        }
                        for t in &targets {
                            if repair || !previous.iter().any(|(id, ..)| id == &t.id) {
                                engine.index.invalidate(&t.id);
                            }
                        }
                    }
                    engine
                        .index
                        .monitor_revision
                        .store(revision, Ordering::Release);
                    engine.wake_patrol();
                    retry = error.as_ref().map(|_| Instant::now() + SECOND * 10);
                    engine.watch_issue(
                        error
                            .map(|e| format!("一部の変更を監視できないため定期同期で補う。{e:#}"))
                            .unwrap_or_default(),
                    );
                }

                let mut recorded = true;
                let mut next_poll = None;
                if let Some(watcher) = &mut monitor {
                    next_poll = Some(TICK);
                    match watcher.poll_changes(flush.is_some()) {
                        Ok(mut events) => {
                            next_poll = watcher.poll_interval();
                            events.retain(|(_, p)| {
                                !p.as_deref().is_some_and(n2k_sync::inventory::temporary)
                            });
                            if let Err(e) = engine.index.record(&events) {
                                recorded = false;
                                engine.watch_issue(format!("変更記録を再確認中。{e:#}"));
                                for (id, _) in &events {
                                    engine.index.invalidate(id);
                                }
                            }
                            let now = Instant::now();
                            for (id, _) in events {
                                pending.record(id, now);
                            }
                        }
                        Err(e) if retry.is_none() => {
                            for (id, ..) in &folders {
                                engine.index.invalidate(id);
                                pending.record(id.clone(), Instant::now());
                            }
                            let _ = engine.index.record(
                                &folders
                                    .iter()
                                    .map(|(id, ..)| (id.clone(), None))
                                    .collect::<Vec<_>>(),
                            );
                            engine.watch_issue(format!(
                                "変更の監視を再試行中。定期同期は継続する。{e:#}"
                            ));
                            retry = Some(Instant::now() + SECOND * 10);
                        }
                        Err(_) => {}
                    }
                }
                if let Some(reply) = flush {
                    let _ = reply.send(
                        recorded
                            && retry.is_none()
                            && engine.watch_revision.load(Ordering::Acquire) == revision,
                    );
                }
                let changed = pending.due(Instant::now());
                let grants = match signals.poll(&routes, wifi) {
                    Ok(grants) => grants,
                    Err(_) => {
                        signals.reset();
                        Vec::new()
                    }
                };
                engine.confirmed(&mut signals.confirmed);
                if !changed.is_empty() || !grants.is_empty() {
                    let mut data = engine.inner();
                    for id in changed {
                        data.mark_links(Some(&id), None, true);
                    }
                    if data.prefs.resident {
                        for grant in grants {
                            let key =
                                data.prefs
                                    .targets
                                    .iter()
                                    .filter(|t| t.enabled)
                                    .find_map(|t| {
                                        let b = t.devices.iter().find(|b| {
                                            b.available()
                                                && !b.host
                                                && b.address
                                                    .parse()
                                                    .is_ok_and(|ip| data.prefs.route(b).permits(ip))
                                                && b.grant == grant
                                        })?;
                                        Some((t.id.clone(), b.peer.clone()))
                                    });
                            if let Some(k) = key
                                && data.task.as_ref().is_none_or(|(busy, _)| *busy != k)
                            {
                                data.schedule.wake(&k, Instant::now());
                            }
                        }
                    }
                    engine.publish();
                }
                let nap = if !pending.0.is_empty() || (!routes.is_empty() && monitor.is_some()) {
                    TICK
                } else if !routes.is_empty() {
                    Duration::from_millis(450)
                } else if retry.is_some() {
                    SECOND * 2
                } else {
                    SECOND * 60
                };
                drop(engine);
                thread::park_timeout(next_poll.map_or(nap, |delay| nap.min(delay)));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn manual_drain_requires_a_fresh_successful_poll_and_supports_cancellation() {
        let flush = Flush::default();
        let worker = thread::current();
        thread::scope(|scope| {
            for success in [true, false] {
                let waiting = scope.spawn(|| flush.wait(&worker, &Control::default()));
                let reply = loop {
                    if let Some(reply) = flush.0.lock().unwrap().take() {
                        break reply;
                    }
                    thread::park_timeout(TICK);
                    assert!(!waiting.is_finished());
                };
                assert!(!waiting.is_finished());
                reply.send(success).unwrap();
                assert_eq!(waiting.join().unwrap().is_ok(), success);
            }
        });
        let cancelled = Control::default();
        cancelled.cancel();
        assert!(flush.wait(&worker, &cancelled).is_err());
    }

    #[test]
    fn quiet_period_coalesces_writes_without_starving_a_busy_directory() {
        let mut pending = Pending::default();
        let start = Instant::now();
        pending.record("a".into(), start);
        pending.record("b".into(), start);
        pending.record("a".into(), start + TICK);
        assert!(pending.due(start + TICK).is_empty());
        assert_eq!(pending.due(start + QUIET), ["b"]);
        pending.record("a".into(), start + MAX_DELAY);
        assert_eq!(pending.due(start + MAX_DELAY), ["a"]);
        assert!(pending.due(start + MAX_DELAY + SECOND).is_empty());
    }
}
