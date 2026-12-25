//! The core's entry of one sheet, on a thread of its own: it begins the entry, passes the
//! person's keys from a channel, and lets the entry go on that thread once the window lets go
//! of the sheet's [`EntryThread`] (the core ended the sheet, or the window forgot it), never on
//! the main thread and never inside the core's callback. Neither beginning nor any key waits
//! on the main thread.
//!
//! What is typed is held in [`Zeroizing`] buffers until the core's call takes it. Nothing here
//! logs, formats or keeps it.

use super::state::Typing;
use rdx_viewer_core::facade::{DeviceDirectory, PairingEntry};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use zeroize::Zeroizing;

/// What the window passes to the entry.
pub enum Command {
    Key(Zeroizing<String>),
    Paste(Zeroizing<String>),
    Backspace,
    Submit,
    Cancel,
}

impl From<Typing> for Command {
    fn from(typing: Typing) -> Self {
        match typing {
            Typing::Key(text) => Self::Key(text),
            Typing::Paste(text) => Self::Paste(text),
            Typing::Backspace => Self::Backspace,
            Typing::Submit => Self::Submit,
        }
    }
}

/// The window's hold on one entry's thread. Dropping it ends the thread, which lets the entry
/// go there.
pub struct EntryThread {
    generation: u64,
    commands: Sender<Command>,
}

impl EntryThread {
    /// Starts the thread of the entry numbered `generation`, for the row `row_id` of
    /// `directory`. Where the core does not begin it, the thread sends `generation` on
    /// `refused` and ends; where the thread cannot start, the caller is told here.
    pub fn start(
        generation: u64,
        directory: Arc<DeviceDirectory>,
        row_id: String,
        refused: async_channel::Sender<u64>,
    ) -> std::io::Result<Self> {
        let (commands, received) = mpsc::channel();
        std::thread::Builder::new()
            .name("rdx-interface-pairing".into())
            .spawn(move || run(generation, &directory, row_id, &received, &refused))?;
        Ok(Self {
            generation,
            commands,
        })
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Passes `command` to the entry. A thread that has ended (its begin was refused) takes
    /// nothing, and what it would have taken is wiped as it is dropped here.
    pub fn send(&self, command: Command) {
        let _ended_with_its_sheet = self.commands.send(command);
    }
}

fn run(
    generation: u64,
    directory: &Arc<DeviceDirectory>,
    row_id: String,
    received: &Receiver<Command>,
    refused: &async_channel::Sender<u64>,
) {
    let Ok(entry) = PairingEntry::begin(Arc::clone(directory), row_id) else {
        // Closed means the window is gone, and with it the sheet.
        let _ = refused.try_send(generation);
        return;
    };
    while let Ok(command) = received.recv() {
        match command {
            // The core's call takes the buffer itself: no copy of it is left here.
            Command::Key(mut text) => entry.key(std::mem::take(&mut *text)),
            Command::Paste(mut text) => entry.paste(std::mem::take(&mut *text)),
            Command::Backspace => entry.backspace(),
            Command::Submit => entry.submit(),
            Command::Cancel => entry.cancel(),
        }
    }
    // The window let go of the sheet: the entry goes here, on its own thread. Its drop cancels
    // an entry the core has not ended, which the core tells as `Cancelled` to no sheet.
    drop(entry);
}
