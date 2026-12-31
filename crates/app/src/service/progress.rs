//! One transfer at a time. Both directions contribute to the same byte
//! total, but a change in direction starts a fresh speed measurement.
use super::{Arc, Duration, Engine, Instant, SECOND, thread};
use crate::data::NoticeKind;
use crate::data::bytes;
use n2k_sync::{Phase, Progress};
use std::collections::VecDeque;

const WINDOW: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub struct Active {
    pub peer: String,
    pub link: super::Link,
    pub started: Instant,
    pub initiated: bool,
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
            peer: String::new(),
            link: super::Link::Lan,
            started: Instant::now(),
            initiated: false,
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
    pub fn elapsed(&self) -> String {
        format!("経過 {}", remaining(self.started.elapsed().as_secs()))
    }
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
    /// The WebView may be closed. Coalesce progress at one second but
    /// publish changes of connection state immediately while idle.
    pub(super) fn start_progress(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        thread::spawn(move || {
            let mut next = Instant::now();
            let mut last_registration = None;
            #[cfg(target_os = "android")]
            let mut last = None;
            #[cfg(target_os = "android")]
            let mut receipt = None;
            #[cfg(windows)]
            let mut visible = false;
            #[cfg(windows)]
            let mut last_settings = crate::data::Notifications::default();
            while let Some(engine) = weak.upgrade() {
                if engine.stopping() {
                    break;
                }
                engine.workers[3].get_or_init(thread::current);
                let (
                    active,
                    manual,
                    resident,
                    counts,
                    clipboard,
                    notices,
                    current_receipt,
                    registration,
                ) = {
                    let state = engine.inner();
                    let clipboard = state.prefs.targets.iter().any(|t| {
                        t.enabled
                            && t.sharing.is_clipboard()
                            && t.devices.iter().any(|b| b.available())
                    });
                    (
                        state.status.active.clone(),
                        !state.schedule.requested.is_empty(),
                        state.prefs.resident,
                        state.status.counts(&state.prefs).to_string(),
                        clipboard,
                        state.prefs.notifications,
                        state.status.receipt.as_ref().map(|r| r.serial),
                        state
                            .status
                            .registrations()
                            .next()
                            .filter(|_| state.prefs.notifications.enabled(NoticeKind::Registration))
                            .map(|r| {
                                let count = state.status.registrations().count();
                                let mut text = format!("{} から{}の登録依頼", r.name, r.label());
                                if count > 1 {
                                    text.push_str(&format!("（ほか {} 件）", count - 1));
                                }
                                (r.peer().to_owned(), r.id().to_owned(), text)
                            }),
                    )
                };
                if registration != last_registration {
                    let message = registration
                        .as_ref()
                        .map_or("", |(_, _, text)| text.as_str());
                    crate::platform::notice(NoticeKind::Registration, message);
                    last_registration = registration;
                }
                #[cfg(target_os = "android")]
                if current_receipt != receipt {
                    if let Some(old) = receipt {
                        crate::platform::withdraw_clip(old);
                    }
                    receipt = current_receipt;
                }
                #[cfg(not(target_os = "android"))]
                let _ = current_receipt;
                let now = Instant::now();
                #[cfg(windows)]
                if last_settings != notices {
                    // Keep WinRT calls on this worker, away from WebView2's
                    // single-threaded apartment. Also refresh a visible bar.
                    for kind in NoticeKind::ALL {
                        if last_settings.enabled(kind) && !notices.enabled(kind) {
                            crate::platform::notice(kind, "");
                        }
                    }
                    last_settings = notices;
                    next = now;
                }
                let busy = active.is_some() || manual;
                if !busy || now >= next {
                    if active.is_some() {
                        engine.changes.send_replace(());
                    }
                    next = if busy { now + SECOND } else { now };
                    let (detail, percent, live) = if let Some(job) = active {
                        let (title, text, p) = job.notification(now);
                        (
                            if p < 0 {
                                format!("{title} · {}", job.elapsed())
                            } else {
                                format!("{title}\n{text} · {}", job.elapsed())
                            },
                            p,
                            job.initiated && (0..100).contains(&p),
                        )
                    } else if manual {
                        ("接続待ち".into(), -1, false)
                    } else {
                        ("自動同期を待機中".into(), -2, false)
                    };
                    #[cfg(target_os = "android")]
                    {
                        let title = if resident || busy {
                            counts
                        } else {
                            String::new()
                        };
                        let current = (title, detail, percent, live, clipboard, notices);
                        if last.as_ref() != Some(&current) {
                            let _ = crate::platform::transfer_progress(
                                &current.0, &current.1, percent, live, clipboard,
                            );
                            last = Some(current);
                        }
                    }
                    #[cfg(not(target_os = "android"))]
                    let _ = (resident, live, clipboard);
                    #[cfg(windows)]
                    {
                        let show = percent >= 0 && notices.enabled(NoticeKind::Transfer);
                        if show || visible {
                            let title = if notices.enabled(NoticeKind::Connections) {
                                &counts
                            } else {
                                "N2K"
                            };
                            crate::platform::show_transfer(
                                title,
                                &detail,
                                if show { percent } else { -1 },
                                visible,
                            );
                            visible = show;
                        }
                    }
                    #[cfg(not(any(windows, target_os = "android")))]
                    let _ = (detail, percent, counts, notices);
                }
                drop(engine);
                if busy {
                    thread::park_timeout(next.saturating_duration_since(Instant::now()));
                } else {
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
