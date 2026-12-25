//! The thread that tells the interface when the local Tailscale says something changed.
//!
//! It asks the one lookup of the local Tailscale (`discovery::tailscale`) once, when the
//! interface starts, and holds the changes that backend gives. Only a Tailscale asked through
//! its local API gives any (`rdx_session::LocalTailscale::changes`); one asked through its
//! command gives none, and the thread then waits for ever at no cost: the timed pass is the
//! whole mechanism there, as it was before. No poll stands in for a change that does not come.
use super::app::Msg;
use super::effects::panic_text;
use crate::discovery;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc::Sender;
use std::thread;

pub fn spawn(messages: &Sender<Msg>) {
    let messages = messages.clone();
    thread::spawn(move || {
        let failures = messages.clone();
        if let Err(payload) = catch_unwind(AssertUnwindSafe(|| follow(&messages))) {
            let _ = failures.send(Msg::WorkerFailed(panic_text(payload.as_ref())));
        }
    });
}

fn follow(messages: &Sender<Msg>) {
    // Where nothing can be asked there is nothing to follow; the lists say why.
    let Ok(tailscale) = discovery::tailscale() else {
        return;
    };
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    // The subscription is a task on the runtime that asked for it.
    let entered = runtime.enter();
    let changes = tailscale.changes();
    drop(entered);
    runtime.block_on(rdx_devices::updates::forward(changes, || {
        messages.send(Msg::TailnetChanged).is_ok()
    }));
}
