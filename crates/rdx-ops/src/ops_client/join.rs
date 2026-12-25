//! In-process viewer join (`OpsClient::join`) streaming [`JoinEvent`]s on an in-process channel
//! with an [`AtomicBool`] cancel flag and zero CLI subprocess hop.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

use rdx_control::app_bridge::{AppId, JoinEvent, JoinFailure, JoinTarget};
use rdx_control::client_owner::wire::{self, OPEN_DISPLAYS};
use rdx_words::app_bridge as words;

use crate::installed_viewer::{failed_as, join_typed, JoinFront};

/// Active in-process join stream. Dropping it cancels any join still in progress.
pub struct JoinStream {
    rx: mpsc::Receiver<JoinEvent>,
    stop: Arc<AtomicBool>,
    stopper_taken: bool,
    is_over: bool,
}

impl JoinStream {
    /// Blocks until the next [`JoinEvent`]; returns `None` once the join has ended.
    pub fn next_event(&mut self) -> Option<JoinEvent> {
        if self.is_over {
            return None;
        }
        let event = self.rx.recv().ok()?;
        if matches!(event, JoinEvent::HandedOver | JoinEvent::Failed { .. }) {
            self.is_over = true;
        }
        Some(event)
    }

    /// Returns a non-blocking cancellation handle for another thread. Dropping it unused cancels
    /// the join too.
    pub fn stopper(&mut self) -> Option<JoinStop> {
        if self.stopper_taken {
            return None;
        }
        self.stopper_taken = true;
        Some(JoinStop {
            stop: Arc::clone(&self.stop),
        })
    }
}

impl Drop for JoinStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

/// Non-blocking handle that cancels an active [`JoinStream`] from another thread.
pub struct JoinStop {
    stop: Arc<AtomicBool>,
}

impl JoinStop {
    pub fn stop(self) {
        self.stop.store(true, Ordering::Release);
    }
}

impl Drop for JoinStop {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

/// Starts joining `target` (on `display` or streaming `app`) in-process on a background thread.
/// Refuses an out-of-range display or a request naming both a display and an app.
pub fn start(
    target: &JoinTarget,
    display: Option<u8>,
    app: Option<&AppId>,
) -> Result<JoinStream, String> {
    let is_no_display = display.is_some_and(|display| !OPEN_DISPLAYS.contains(&display));
    let is_app_on_display = display.is_some() && app.is_some();
    if is_no_display || is_app_on_display {
        return Err(words::UNREADABLE_REQUEST.to_owned());
    }

    let stop = Arc::new(AtomicBool::new(false));
    let worker_stop = Arc::clone(&stop);
    let (tx, rx) = mpsc::channel();
    let target = target.clone();
    let app = app.cloned();
    std::thread::Builder::new()
        .name("rdx-ops-join".into())
        .spawn(move || {
            if tx.send(JoinEvent::Preparing).is_err() {
                return;
            }
            let mut front = InProcessFront {
                stop: &worker_stop,
                tx: &tx,
            };
            let ended = join_typed(&target, display, app.as_ref(), &mut front);
            let last = match ended {
                Ok(()) => JoinEvent::HandedOver,
                Err(kind) => JoinEvent::Failed { kind },
            };
            let _ = tx.send(last);
        })
        .map_err(|_| words::CLI_FAILED.to_owned())?;

    Ok(JoinStream {
        rx,
        stop,
        stopper_taken: false,
        is_over: false,
    })
}

struct InProcessFront<'a> {
    stop: &'a AtomicBool,
    tx: &'a mpsc::Sender<JoinEvent>,
}

impl JoinFront for InProcessFront<'_> {
    fn check(&mut self) -> io::Result<()> {
        if self.stop.load(Ordering::Acquire) {
            return Err(failed_as(
                io::ErrorKind::Interrupted,
                JoinFailure::Canceled,
                "The app closed the join.",
            ));
        }
        Ok(())
    }

    fn begin_code(&mut self) -> io::Result<()> {
        Err(failed_as(
            io::ErrorKind::InvalidData,
            JoinFailure::NeedsPairing,
            "The host asks for a pairing code, which in-app join does not prompt for.",
        ))
    }

    fn poll_code(&mut self) -> io::Result<Option<wire::PairingCode>> {
        Err(failed_as(
            io::ErrorKind::InvalidData,
            JoinFailure::Other,
            "No pairing code prompt is active.",
        ))
    }

    fn end_code(&mut self) {}

    fn launching(&mut self) -> io::Result<()> {
        self.tx
            .send(JoinEvent::Launching)
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_control::app_bridge::TailscaleDevice;

    #[test]
    fn rejects_invalid_display_and_display_plus_app_before_spawning() {
        let target = JoinTarget::Tailscale {
            device: TailscaleDevice::try_from("studio".to_owned()).unwrap(),
        };
        let app = AppId::try_from("com.example.App".to_owned()).unwrap();
        assert_eq!(
            start(&target, Some(0), None).err().as_deref(),
            Some(words::UNREADABLE_REQUEST)
        );
        assert_eq!(
            start(&target, Some(1), Some(&app)).err().as_deref(),
            Some(words::UNREADABLE_REQUEST)
        );
    }
}
