//! Saving the viewer's choices off the thread that draws, one change after another.
//!
//! The file is read and written by `settings::save` at the moment each change is made, so
//! the thread that does it is one for the whole app: changes from several windows reach the
//! file in the order they were made, and none waits for the disk where a window can see it.
//! The window that made a change is told whether it was saved, so that it can say when it
//! was not.

use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use crate::chrome::settings::{save, SettingsChange};
use crate::window::win::bridge::{Event, Inbox};

type Job = Box<dyn FnOnce() + Send>;

static WRITER: OnceLock<Mutex<Sender<Job>>> = OnceLock::new();

fn writer() -> &'static Mutex<Sender<Job>> {
    WRITER.get_or_init(|| {
        let (sender, receiver) = channel::<Job>();
        let worker = move || {
            for job in receiver {
                job();
            }
        };
        // Without its thread a change is simply not saved, and the window goes on.
        let _ = std::thread::Builder::new()
            .name("rdx-settings".into())
            .spawn(worker);
        Mutex::new(sender)
    })
}

fn run(job: Job) {
    let sender = writer().lock().unwrap_or_else(PoisonError::into_inner);
    let _ = sender.send(job);
}

/// Hands one change to the writer, and tells `window` how it went.
pub fn persist(root: &str, change: SettingsChange, window: Arc<Inbox>) {
    let root = root.to_owned();
    run(Box::new(move || {
        window.push(Event::SettingsSaved {
            is_saved: save(&root, change).is_some(),
        });
    }));
}
