//! One transfer at a time. Both directions contribute to the same byte
//! total, but a change in direction starts a fresh speed measurement.
use super::{Arc, Duration, Engine, Instant, SECOND, thread};
use crate::data::bytes;
use n2k_sync::{Phase, Progress};
use std::collections::VecDeque;

const WINDOW: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub struct Active {
    pub target: String,
    pub label: String,
    pub progress: Option<Progress>,
    samples: VecDeque<(Instant, u64)>,
}

pub struct Transfer {
    pub percent: u8,
    pub amount: String,
    pub estimate: String,
}

fn phase_label(phase: Phase) -> &'static str {
    match phase {
        Phase::Scanning => "確認中",
        Phase::Comparing => "比較中",
        Phase::Sending => "送信中",
        Phase::Receiving => "受信中",
        Phase::Finishing => "完了処理中",
    }
}

fn remaining(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds}秒"),
        60..3600 => format!("{}分{}秒", seconds / 60, seconds % 60),
        _ => {
            let minutes = seconds.div_ceil(60);
            format!("{}時間{}分", minutes / 60, minutes % 60)
        }
    }
}

impl Active {
    pub(super) fn new(target: String, peer: &str) -> Self {
        Self {
            target,
            label: format!("{peer} と照合中"),
            progress: None,
            samples: VecDeque::new(),
        }
    }

    pub(super) fn update(&mut self, progress: Progress, peer: &str, now: Instant) {
        let phase = progress.phase;
        if self.progress.as_ref().is_none_or(|p| p.phase != phase) {
            self.samples.clear();
            self.label = format!("{peer} · {}", phase_label(phase));
        }
        if matches!(phase, Phase::Sending | Phase::Receiving) && progress.total_bytes > 0 {
            while self
                .samples
                .front()
                .is_some_and(|(t, _)| now.duration_since(*t) >= WINDOW)
            {
                self.samples.pop_front();
            }
            self.samples.push_back((now, progress.transferred_bytes));
        }
        self.progress = Some(progress);
    }

    fn estimate(&self, now: Instant, p: &Progress) -> Option<String> {
        // Read the clock even when blocked in I/O and no new reports arrive.
        let &(start, initial) = self
            .samples
            .iter()
            .find(|(t, _)| now.duration_since(*t) < WINDOW)?;
        let elapsed = now.duration_since(start).as_secs_f64();
        let delta = p.transferred_bytes.saturating_sub(initial);
        if delta == 0 || elapsed < 0.25 {
            return None;
        }
        let rate = delta as f64 / elapsed;
        let left = p.total_bytes.saturating_sub(p.transferred_bytes);
        let seconds = (left as f64 / rate).ceil() as u64;
        Some(format!(
            "{}/s · 残り約{}",
            bytes(rate.ceil() as u64),
            remaining(seconds)
        ))
    }

    pub fn transfer(&self) -> Option<Transfer> {
        self.transfer_at(Instant::now())
    }

    fn transfer_at(&self, now: Instant) -> Option<Transfer> {
        let p = self.progress.as_ref()?;
        if p.total_bytes == 0 || !matches!(p.phase, Phase::Sending | Phase::Receiving) {
            return None;
        }
        let percent = ((p.transferred_bytes as u128 * 100) / p.total_bytes as u128).min(100) as u8;
        Some(Transfer {
            percent,
            amount: format!("{} / {}", bytes(p.transferred_bytes), bytes(p.total_bytes)),
            estimate: self
                .estimate(now, p)
                .unwrap_or_else(|| "速度 — · 残り —".into()),
        })
    }

    // Keep filenames, paths and device names off the lock screen.
    #[cfg(any(target_os = "android", test))]
    fn notification(&self, now: Instant) -> (String, String, i32) {
        let phase = self
            .progress
            .as_ref()
            .map_or("照合中", |p| phase_label(p.phase));
        if let Some(t) = self.transfer_at(now) {
            (
                format!("{phase}  {}%  {}", t.percent, t.amount),
                t.estimate,
                t.percent.into(),
            )
        } else {
            (phase.to_owned(), "同期中".into(), -1)
        }
    }
}

impl Engine {
    /// publish() wakes this worker on start/end. No WebView or Activity is
    /// required. Skip short, unchanged automatic checks to avoid flashing.
    pub(super) fn start_progress(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        thread::spawn(move || {
            let mut next = None;
            #[cfg(target_os = "android")]
            let mut visible = false;
            while let Some(engine) = weak.upgrade() {
                if engine.stopping() {
                    break;
                }
                engine.workers[3].get_or_init(thread::current);
                let (active, manual) = {
                    let state = engine.inner();
                    let active = state.status.active.clone();
                    // Keep one foreground service across the connection wait
                    // and all pairs of a manual batch, even without a WebView.
                    let manual = cfg!(target_os = "android")
                        && !state.prefs.resident
                        && (active.is_some() || !state.schedule.requested.is_empty());
                    (active, manual)
                };
                if manual || active.is_some() {
                    let now = Instant::now();
                    let deadline = next.get_or_insert(if manual { now } else { now + SECOND });
                    if now >= *deadline {
                        *deadline = now + SECOND;
                        if active.as_ref().is_some_and(|job| !job.samples.is_empty()) {
                            engine.changes.send_replace(());
                        }
                        #[cfg(target_os = "android")]
                        {
                            let (title, text, percent) = active.as_ref().map_or_else(
                                || ("同期中".into(), "相手の端末への接続待ち".into(), -1),
                                |job| job.notification(now),
                            );
                            let _ = crate::platform::transfer_progress(&title, &text, percent);
                            visible = true;
                        }
                    }
                    drop(engine);
                    thread::park_timeout(deadline.saturating_duration_since(Instant::now()));
                } else {
                    next = None;
                    drop(engine);
                    #[cfg(target_os = "android")]
                    if visible {
                        let _ = crate::platform::transfer_progress("", "", -1);
                        visible = false;
                    }
                    thread::park();
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(phase: Phase, sent: u64, total: u64) -> Progress {
        Progress {
            phase,
            path: "sensitive.txt".into(),
            total_files: 2,
            completed_files: 0,
            transferred_bytes: sent,
            total_bytes: total,
        }
    }

    #[test]
    fn speed_resets_on_direction_change_and_expiry() {
        let mut job = Active::new("private".into(), "peer");
        let now = Instant::now();
        job.update(event(Phase::Scanning, 0, 0), "peer", now);
        assert!(job.transfer_at(now).is_none());
        job.update(event(Phase::Sending, 0, 8192), "peer", now + SECOND);
        assert_eq!(
            job.transfer_at(now + SECOND).unwrap().estimate,
            "速度 — · 残り —"
        );
        job.update(event(Phase::Sending, 2048, 8192), "peer", now + SECOND * 2);
        assert_eq!(
            job.notification(now + SECOND * 2),
            (
                "送信中  25%  2.0 KiB / 8.0 KiB".into(),
                "2.0 KiB/s · 残り約3秒".into(),
                25
            )
        );
        job.update(
            event(Phase::Receiving, 4096, 8192),
            "peer",
            now + SECOND * 3,
        );
        assert_eq!(job.notification(now + SECOND * 3).1, "速度 — · 残り —");
        job.update(
            event(Phase::Receiving, 5120, 8192),
            "peer",
            now + SECOND * 4,
        );
        assert_eq!(
            job.notification(now + SECOND * 4).1,
            "1.0 KiB/s · 残り約3秒"
        );
        assert_eq!(job.notification(now + SECOND * 9).1, "速度 — · 残り —");
        job.update(
            event(Phase::Finishing, 8192, 8192),
            "peer",
            now + SECOND * 10,
        );
        assert_eq!(job.notification(now + SECOND * 10).2, -1);
        assert!(job.samples.is_empty());
    }

    #[test]
    fn sliding_window_ignores_older_bytes_and_handles_large_or_empty_totals() {
        let mut job = Active::new("private".into(), "peer");
        let now = Instant::now();
        job.update(event(Phase::Receiving, 0, 0), "peer", now);
        assert!(job.transfer_at(now).is_none());
        for (second, done) in [(1, 0), (2, 2048), (6, 4096)] {
            job.update(
                event(Phase::Receiving, done, 4097),
                "peer",
                now + SECOND * second,
            );
        }
        assert_eq!(job.notification(now + SECOND * 6).1, "512 B/s · 残り約1秒");
        job.update(
            event(Phase::Sending, u64::MAX - 1, u64::MAX),
            "peer",
            now + SECOND * 7,
        );
        assert_eq!(job.notification(now + SECOND * 7).2, 99);
        assert_eq!(remaining(65), "1分5秒");
        assert_eq!(remaining(3601), "1時間1分");
    }
}
