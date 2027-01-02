//! The thread that tells the interface when the local Tailscale says something changed.
//!
//! It asks the one lookup of the local Tailscale (`discovery::tailscale`) once, when the
//! interface starts, and holds the changes that backend gives. Only a Tailscale asked through
//! its local API gives any (`rdx_session::LocalTailscale::changes`); one asked through its
//! command gives none, and the thread then waits for ever at no cost: the timed pass is the
//! whole mechanism there, as it was before. No poll stands in for a change that does not come.
use super::app::Msg;
use super::effects::panic_text;
use rdx_session::{LocalTailscale, TailscaleSource};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

const REDISCOVER_INTERVAL: Duration = Duration::from_secs(5);
const CLI_UPGRADE_INTERVAL: Duration = Duration::from_secs(15);

pub fn spawn(messages: &Sender<Msg>) {
    let messages = messages.clone();
    thread::spawn(move || {
        let failures = messages.clone();
        if let Err(payload) = catch_unwind(AssertUnwindSafe(|| follow(&messages))) {
            let _ = failures.send(Msg::WorkerFailed(panic_text(payload.as_ref())));
        }
    });
}

fn lookup_with_source() -> Option<(TailscaleSource, Arc<dyn LocalTailscale>)> {
    let found = rdx_session::find_local_tailscale().ok()?;
    Some((found.source(), found.into_local()))
}

fn follow(messages: &Sender<Msg>) {
    follow_with(
        messages,
        lookup_with_source,
        REDISCOVER_INTERVAL,
        CLI_UPGRADE_INTERVAL,
        &|| false,
    );
}

fn follow_with(
    messages: &Sender<Msg>,
    mut lookup: impl FnMut() -> Option<(TailscaleSource, Arc<dyn LocalTailscale>)>,
    rediscover_interval: Duration,
    cli_upgrade_interval: Duration,
    stop: &dyn Fn() -> bool,
) {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    let mut was_missing = false;
    while !stop() {
        let Some((source, tailscale)) = lookup() else {
            was_missing = true;
            thread::sleep(rediscover_interval);
            continue;
        };
        if was_missing {
            was_missing = false;
            if messages.send(Msg::TailnetChanged).is_err() {
                return;
            }
        }
        if source == TailscaleSource::Cli {
            thread::sleep(cli_upgrade_interval);
            continue;
        }
        let entered = runtime.enter();
        let changes = tailscale.changes();
        drop(entered);
        runtime.block_on(rdx_devices::updates::forward(changes, || {
            !stop() && messages.send(Msg::TailnetChanged).is_ok()
        }));
        if stop() || messages.send(Msg::TailnetChanged).is_err() {
            return;
        }
        thread::sleep(rediscover_interval);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_session::{Answer, Changes, NoAnswer, Peers, Proto, Subject};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;

    struct DummyTailscale {
        rx: std::sync::Mutex<Option<tokio::sync::mpsc::Receiver<()>>>,
    }

    impl LocalTailscale for DummyTailscale {
        fn status(&self, _: Peers) -> rdx_session::Asked<'_, Answer> {
            Box::pin(std::future::ready(Err(NoAnswer::DaemonUnavailable)))
        }
        fn whois(&self, _: Proto, _: Subject) -> rdx_session::Asked<'_, Answer> {
            Box::pin(std::future::ready(Err(NoAnswer::DaemonUnavailable)))
        }
        fn changes(&self) -> Changes {
            match self.rx.lock().unwrap().take() {
                Some(rx) => Changes::new(rx),
                None => Changes::none(),
            }
        }
    }

    #[test]
    fn rediscovers_tailscale_after_startup_failure_and_forwards_changes() {
        let (msg_tx, msg_rx) = mpsc::channel();
        let (bus_tx, bus_rx) = tokio::sync::mpsc::channel(1);
        let calls = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let calls_worker = Arc::clone(&calls);
        let stop_worker = Arc::clone(&stop);
        let rx_slot = Arc::new(std::sync::Mutex::new(Some(bus_rx)));
        let handle = thread::spawn(move || {
            follow_with(
                &msg_tx,
                move || {
                    let n = calls_worker.fetch_add(1, Ordering::SeqCst);
                    if n < 2 {
                        return None;
                    }
                    let rx = rx_slot.lock().unwrap().take();
                    Some((
                        TailscaleSource::Api,
                        Arc::new(DummyTailscale {
                            rx: std::sync::Mutex::new(rx),
                        }),
                    ))
                },
                Duration::from_millis(5),
                Duration::from_millis(5),
                &move || stop_worker.load(Ordering::Acquire),
            );
        });
        assert!(matches!(
            msg_rx.recv_timeout(Duration::from_secs(2)),
            Ok(Msg::TailnetChanged)
        ));
        assert!(calls.load(Ordering::SeqCst) >= 3);
        bus_tx.blocking_send(()).unwrap();
        assert!(matches!(
            msg_rx.recv_timeout(Duration::from_secs(2)),
            Ok(Msg::TailnetChanged)
        ));
        stop.store(true, Ordering::Release);
        drop(msg_rx);
        let _ = bus_tx.try_send(());
        let _ = handle.join();
    }
}
