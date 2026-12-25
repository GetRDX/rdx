//! In-process host status watcher replacing `Request::WatchStatus` subprocess polling.

use super::status::{quick_with_cache, QuickCache};
use rdx_control::app_bridge::{QuickStatus, SignInStartup, WATCH_EVERY_MS, WATCH_FOR_SECS};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

struct Pace {
    every: Duration,
    lasts: Duration,
    looks: Duration,
}

impl Pace {
    fn default_watch() -> Self {
        Self {
            every: Duration::from_millis(WATCH_EVERY_MS),
            lasts: Duration::from_secs(WATCH_FOR_SECS),
            looks: Duration::from_millis(50),
        }
    }
}

/// Live stream of changing [`QuickStatus`] reads driven on an in-process background thread.
pub struct StatusWatch {
    rx: mpsc::Receiver<QuickStatus>,
    stop: Arc<AtomicBool>,
    stopper_taken: bool,
}

impl StatusWatch {
    /// Starts watching host status in-process for up to `WATCH_FOR_SECS` or until stopped.
    pub fn start(sign_in_startup: SignInStartup) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let (tx, rx) = mpsc::channel();
        let _ = std::thread::Builder::new()
            .name("rdx-ops-watch".into())
            .spawn(move || {
                let mut cache = QuickCache::default();
                follow(
                    || quick_with_cache(sign_in_startup, &mut cache),
                    &worker_stop,
                    Pace::default_watch(),
                    &tx,
                );
            });
        Self {
            rx,
            stop,
            stopper_taken: false,
        }
    }

    /// Blocks until the next changed [`QuickStatus`], returning `None` once the watch ends.
    pub fn next_read(&mut self) -> Option<QuickStatus> {
        self.rx.recv().ok()
    }

    /// Returns a handle that stops this watch from another thread while `next_read` is blocked.
    /// Dropping the handle unused also stops the watch.
    pub fn stopper(&mut self) -> Option<WatchStop> {
        if self.stopper_taken {
            return None;
        }
        self.stopper_taken = true;
        Some(WatchStop {
            stop: Arc::clone(&self.stop),
        })
    }
}

impl Drop for StatusWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

/// Stops an active [`StatusWatch`] from another thread without blocking.
pub struct WatchStop {
    stop: Arc<AtomicBool>,
}

impl WatchStop {
    pub fn stop(self) {
        self.stop.store(true, Ordering::Release);
    }
}

impl Drop for WatchStop {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn follow(
    mut read: impl FnMut() -> QuickStatus,
    stop: &AtomicBool,
    pace: Pace,
    tx: &mpsc::Sender<QuickStatus>,
) {
    let ends = Instant::now() + pace.lasts;
    let mut told: Option<QuickStatus> = None;
    loop {
        if stop.load(Ordering::Acquire) {
            return;
        }
        let quick = read();
        if told.as_ref() != Some(&quick) {
            if tx.send(quick.clone()).is_err() {
                return;
            }
            told = Some(quick);
        }
        let next = Instant::now() + pace.every;
        loop {
            if stop.load(Ordering::Acquire) {
                return;
            }
            let now = Instant::now();
            if now >= ends {
                return;
            }
            if now >= next {
                break;
            }
            std::thread::sleep(pace.looks.min(next - now));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_control::app_bridge::{HostState, SettingState};

    fn quick(lan: bool) -> QuickStatus {
        QuickStatus {
            host: HostState::NotRunning,
            host_lines: vec!["No host is running on this computer.".to_owned()],
            lan: SettingState {
                saved: Some(lan),
                lines: Vec::new(),
            },
            audio: None,
            host_mic: None,
            virtual_mic: None,
            media_inside_tailscale: None,
            web: None,
            web_password: None,
            guest_direct_p2p: None,
            elevated: None,
        }
    }

    #[test]
    fn emits_initial_and_only_changed_reads_until_stopped() {
        let stop = AtomicBool::new(false);
        let reads = [true, true, false, false, true];
        let mut idx = 0;
        let (tx, rx) = mpsc::channel();
        follow(
            || {
                let lan = reads[idx];
                idx += 1;
                if idx == reads.len() {
                    stop.store(true, Ordering::Release);
                }
                quick(lan)
            },
            &stop,
            Pace {
                every: Duration::ZERO,
                lasts: Duration::from_secs(60),
                looks: Duration::ZERO,
            },
            &tx,
        );
        drop(tx);
        let emitted: Vec<Option<bool>> = rx.into_iter().map(|q| q.lan.saved).collect();
        assert_eq!(emitted, [Some(true), Some(false), Some(true)]);
        assert_eq!(idx, reads.len());
    }
}
