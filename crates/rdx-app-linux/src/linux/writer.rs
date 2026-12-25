//! The thread the settings files are read and written on.

use std::sync::mpsc::{channel, Sender};
use std::sync::{Mutex, OnceLock, PoisonError};

/// The settings files are read and written one change after another on one thread for the
/// whole app, so that a read never overtakes a change made before it.
type WriterJob = Box<dyn FnOnce() + Send>;

fn writer() -> &'static Mutex<Sender<WriterJob>> {
    static WRITER: OnceLock<Mutex<Sender<WriterJob>>> = OnceLock::new();
    WRITER.get_or_init(|| {
        let (send, receive) = channel::<WriterJob>();
        // Without its thread a change is simply not saved, and the window goes on.
        let _ = std::thread::Builder::new()
            .name("rdx-settings".into())
            .spawn(move || {
                for job in receive {
                    job();
                }
            });
        Mutex::new(send)
    })
}

pub(super) fn on_writer(job: impl FnOnce() + Send + 'static) {
    let _ = writer()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .send(Box::new(job));
}
