//! The window's part of the session's sound, as the macOS app's session window does it: the
//! output opens once the host settled `audio`, the core is told where the output stands, the
//! Sound popover's mute and volume go to the session, and the output stops when the session
//! is over or the window goes. The output's thread (`win::sound`) plays and follows the
//! device; everything here runs on the window's thread.

use std::sync::Arc;

use rdx_viewer_core::facade::{AudioOutputState, AudioState};

use super::Shell;
use crate::chrome::model::{volume_gain, SessionModel};
use crate::window::sound::OutputWord;
use crate::window::win::bridge::debug_line;
use crate::window::win::sound::{output_state, SoundOutput};

impl Shell {
    /// Opens the session's output once the host settled `audio`, once for the session. An
    /// output that cannot start is a failed one, and the session goes on without sound.
    pub(super) fn start_sound_if_settled(&self) {
        let Some(session) = self.session() else {
            return;
        };
        let has_sound = self.chrome.model_snapshot(SessionModel::has_sound);
        if !has_sound || !self.is_live() || self.has_started_sound.get() {
            return;
        }
        self.has_started_sound.set(true);
        let port = Arc::clone(&session).audio_port();
        let started = match port {
            0 => Err(std::io::Error::other("no audio port was free")),
            port => SoundOutput::start_with_render_tracker(
                port,
                Arc::clone(&self.inbox),
                Some(Arc::clone(&self.render_endpoint)),
            ),
        };
        match started {
            // The thread says where its device stands as soon as it opened it or found none.
            Ok(output) => {
                self.sound.replace(Some(output));
            }
            Err(error) => {
                debug_line("audio", &format!("the sound output did not start: {error}"));
                session.audio_output(AudioOutputState::Failed);
            }
        }
        self.audio_changed();
    }

    /// The output's thread said where its device stands: the core hears it while this window
    /// still plays, and not from an output that was already stopped.
    pub(super) fn sound_output_said(&self, word: OutputWord) {
        if self.sound.borrow().is_none() {
            return;
        }
        if let Some(session) = self.session() {
            session.audio_output(output_state(word));
        }
        self.audio_changed();
    }

    /// The core said the session's sound changed: the popover shows the core's state now.
    pub(super) fn audio_changed(&self) {
        let Some(session) = self.session() else {
            return;
        };
        let audio = session.audio_state();
        self.chrome.with_model(|model| model.audio = audio);
    }

    /// Stops the output and tells the core. The output's thread stops its stream and gives
    /// the port back by itself, so nothing here waits for a device.
    pub(super) fn stop_sound(&self) {
        let output = self.sound.borrow_mut().take();
        let Some(output) = output else {
            return;
        };
        drop(output);
        self.render_endpoint.set(None);
        if let Some(session) = self.session() {
            session.audio_output(AudioOutputState::Stopped);
        }
        self.chrome
            .with_model(|model| model.audio = AudioState::Unavailable);
    }

    /// The Sound popover's mute: the session's alone, never saved.
    pub(super) fn set_muted(&self, is_muted: bool) {
        if let Some(session) = self.session() {
            session.set_muted(is_muted);
        }
        self.chrome.with_model(|model| model.is_muted = is_muted);
    }

    /// The Sound popover's volume, in percent: the session's alone, never saved.
    pub(super) fn set_volume(&self, percent: u32) {
        let gain = volume_gain(percent);
        if let Some(session) = self.session() {
            session.set_volume(gain);
        }
        self.chrome.with_model(|model| model.volume = gain);
    }
}
