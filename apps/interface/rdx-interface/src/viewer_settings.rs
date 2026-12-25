//! The viewer's settings as the Settings page edits them: the files of the native RDX viewer
//! the interface starts for a session (the same ones `rdx viewer` and `rdx quality` write). The
//! interface is their editor, not their owner, and draws the shared sheet
//! ([`rdx_app_chrome::settings_sheet::SettingsSheet`]) through [`crate::settings::viewer`].
//!
//! Nothing here runs on the main thread but the sheet's own bookkeeping. One writer thread, made
//! the first time the page is shown, finds the settings folder (none under `RDX_STATE_DIR`),
//! then makes the reads and the saves one after another in the order they were asked, each
//! answer sent back on a channel to a task on the main thread that hands it to the sheet: the
//! first read builds the sheet, later ones are handed to it, and a save that was not saved asks
//! for a read, so the page shows what the files hold. The files are read again each time the
//! page is shown, as the macOS app's Settings reads them as it appears. Another thread asks the
//! trusted `rdx` once, within ten seconds, which codecs this computer decodes; until it answers
//! the codec menu offers H.264 alone. Both threads end with their work: the writer when the
//! controller goes and its queue closes.
//!
//! A press carries what it was drawn against ([`Press`]), and the controller makes it only where
//! the sheet's row still draws that. The controller tells its observers (the page, which takes
//! away a standing arm) only when what it draws changed.

mod slot;

use crate::faults::Faults;
use crate::settings::viewer::{Press, Shown};
use gpui::{Context, Task};
use rdx_app_chrome::settings::{
    default_quality, name_sharing, save, save_default_quality, save_name_sharing, saved,
};
use rdx_app_chrome::settings_sheet::{Edit, Saved};
use slot::{Read, Slot};
use std::sync::Arc;

/// What the writer is asked.
#[derive(Clone, Copy, Debug)]
enum Write {
    Load,
    Save(Edit),
}

/// What the threads tell the main thread.
enum Told {
    /// Whether the settings folder was found.
    Folder(bool),
    Read(Read),
    Saved(Saved),
    Codecs(Result<rdx_control::app_bridge::Answer, rdx_control::app_bridge::Fault>),
}

/// How the writer saves: to the files, or, under the `viewer-settings-save-failed` fault, not
/// at all, each save answered as not saved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Saving {
    Files,
    Refused,
}

pub struct ViewerSettingsEditor {
    faults: Faults,
    slot: Slot,
    /// The writer's queue, from the first time the page is shown.
    writes: Option<async_channel::Sender<Write>>,
    /// Hands what the threads tell to the sheet, for the controller's life.
    _listen: Option<Task<()>>,
}

impl ViewerSettingsEditor {
    pub fn new(faults: Faults) -> Self {
        Self {
            faults,
            slot: Slot::default(),
            writes: None,
            _listen: None,
        }
    }

    /// What the page draws of the viewer's settings now.
    pub fn shown(&self) -> Shown {
        self.slot.shown()
    }

    /// The Settings page was shown: the first time, the writer and the ask for the codecs
    /// start; every time, the files are read again.
    pub fn page_shown(&mut self, cx: &mut Context<Self>) {
        if self.writes.is_none() {
            self.start(cx);
        }
        self.queue(Write::Load);
    }

    /// A control of the viewer's rows was used: the change is shown at once and saved off the
    /// main thread, where the row still draws what the press was drawn against; else it is
    /// dropped and the page drawn again.
    pub fn press(&mut self, press: &Press, cx: &mut Context<Self>) {
        if let Some(edit) = self.slot.press(press)
            && !self.queue(Write::Save(edit))
        {
            // Nothing will save it: it is answered as not saved, which the page says.
            self.answered(Told::Saved(not_saved(edit)));
        }
        cx.notify();
    }

    /// Hands `write` to the writer; false where there is none to take it.
    fn queue(&self, write: Write) -> bool {
        self.writes
            .as_ref()
            .is_some_and(|writes| writes.try_send(write).is_ok())
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        let (writes, queued) = async_channel::unbounded::<Write>();
        let (tell, told) = async_channel::unbounded::<Told>();
        let saving = if self.faults.is_viewer_settings_save_failed() {
            Saving::Refused
        } else {
            Saving::Files
        };
        let has_no_folder = self.faults.is_viewer_settings_none();
        let writer_tell = tell.clone();
        let writer = std::thread::Builder::new()
            .name("rdx-interface-viewer-settings".into())
            .spawn(move || {
                let root = if has_no_folder { None } else { settings_root() };
                serve(root, saving, &queued, |told| {
                    writer_tell.send_blocking(told).is_ok()
                });
            });
        if let Err(error) = writer {
            eprintln!("The viewer settings are not read: {error}");
            self.slot.found(false);
            return;
        }
        self.writes = Some(writes);
        let faults = self.faults;
        let codecs = std::thread::Builder::new()
            .name("rdx-interface-codecs".into())
            .spawn(move || {
                // Closed only as the controller goes.
                let _ = tell.send_blocking(Told::Codecs(crate::hub::ask_codecs(faults)));
            });
        if let Err(error) = codecs {
            eprintln!("The codecs this computer decodes are not asked: {error}");
        }
        self._listen = Some(cx.spawn(async move |editor, cx| {
            while let Ok(told) = told.recv().await {
                let applied = editor.update(cx, |editor, cx| {
                    if editor.answered(told) {
                        cx.notify();
                    }
                });
                if applied.is_err() {
                    break;
                }
            }
        }));
    }

    /// Hands what a thread told to the sheet. True where what the page draws changed.
    fn answered(&mut self, told: Told) -> bool {
        let before = self.slot.shown();
        match told {
            Told::Folder(is_found) => self.slot.found(is_found),
            Told::Read(read) => self.slot.read(read),
            Told::Saved(answer) => {
                if self.slot.saved(answer) {
                    self.queue(Write::Load);
                }
            }
            Told::Codecs(answer) => self.slot.answered(answer),
        }
        self.slot.shown() != before
    }
}

/// The channel's settings folder, which `rdx viewer` and `rdx quality` write too; None under
/// `RDX_STATE_DIR`, or where the platform's services could not be had. Off the main thread.
fn settings_root() -> Option<String> {
    match rdx_app::platform(Arc::new(crate::directory::StderrLog)) {
        Ok(services) => services.settings_root(),
        Err(error) => {
            eprintln!("The viewer settings folder could not be found: {error}");
            None
        }
    }
}

/// Says whether the folder was found, then makes each write `queued` brings, in turn, until its
/// sender is gone or nobody takes what it tells.
fn serve(
    root: Option<String>,
    saving: Saving,
    queued: &async_channel::Receiver<Write>,
    mut tell: impl FnMut(Told) -> bool,
) {
    if !tell(Told::Folder(root.is_some())) {
        return;
    }
    let Some(root) = root else {
        return;
    };
    while let Ok(write) = queued.recv_blocking() {
        if !tell(step(&root, saving, write)) {
            return;
        }
    }
}

/// Makes one write in the folder `root`.
fn step(root: &str, saving: Saving, write: Write) -> Told {
    let edit = match write {
        Write::Load => {
            return Told::Read(Read {
                settings: saved(Some(root.to_owned())),
                quality: default_quality(root),
                name_sharing: name_sharing(root),
            });
        }
        Write::Save(edit) => edit,
    };
    if saving == Saving::Refused {
        return Told::Saved(not_saved(edit));
    }
    Told::Saved(match edit {
        Edit::Viewer(change) => Saved::Viewer(save(root, change)),
        Edit::DefaultQuality(quality) => Saved::DefaultQuality(save_default_quality(root, quality)),
        Edit::NameSharing(is_on) => Saved::NameSharing(save_name_sharing(is_on)),
    })
}

/// The answer of a save of `edit` that was not made.
fn not_saved(edit: Edit) -> Saved {
    match edit {
        Edit::Viewer(_) => Saved::Viewer(None),
        Edit::DefaultQuality(_) => Saved::DefaultQuality(None),
        Edit::NameSharing(_) => Saved::NameSharing(None),
    }
}

#[cfg(test)]
mod tests;
