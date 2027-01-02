//! A session's sound (`docs/superpowers/specs/2026-10-07-direct-audio-design.md`, §6.4 and
//! §7): where it stands, mute and volume, and what the shell says of its output device. The
//! samples themselves go to the device through `include/rdx_audio_output.h`, never through
//! the facade.
//!
//! A session has sound only where it asked for it (`StartOptions::audio`) and the host
//! answered `audio`; every other session is `Unavailable` from start to end, and its port's
//! render plays silence. Mute and volume are this session's alone: the host goes on sending,
//! and nothing of them is saved.

#[cfg(feature = "media")]
use super::session::ViewerSession;
#[cfg(feature = "media")]
use std::sync::Arc;

/// Where a session's sound stands.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioState {
    /// The host did not answer `audio`, the session did not ask for it, or the session
    /// ended.
    Unavailable,
    /// `audio` was settled and nothing plays: the host is silent.
    Idle,
    Playing,
    /// The host's audio setting is off (AUDIO_STATE 1).
    HostOff,
    /// The host's quality policy paused sound for the connection (AUDIO_STATE 2).
    HostPaused,
    /// The shell has no started output, so frames are counted and discarded.
    NoOutput,
    /// The lane stopped for the session; video and input go on.
    Failed {
        reason: AudioFailure,
    },
}

/// Why the lane stopped. The host has no word for stopping a session's sound: its
/// AUDIO_STATE says off or paused, which are states of their own.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioFailure {
    /// Ten frames in one second that the decoder rejected (§4.1), or no decoder could be
    /// made. It lasts for the session.
    Decoder,
    /// The shell's output device failed: it lasts until the shell's next word on its output
    /// (started, or stopped, which is `NoOutput`).
    Output,
}

/// What the shell's output device is doing, as the shell says it.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioOutputState {
    Started,
    Stopped,
    Failed,
}

#[cfg(feature = "media")]
#[cfg_attr(feature = "bindings", uniffi::export)]
impl ViewerSession {
    /// Mute outputs zeros and skips decoding; packets are still counted and the host keeps
    /// sending. A session starts unmuted. Local to this session, never saved.
    pub fn set_muted(&self, muted: bool) {
        self.guarded((), |shared| shared.sound.set_muted(muted));
    }

    /// A linear gain from 0 to 1, applied with a 5 ms ramp; outside that range it is
    /// clamped. A session starts at 1. Local to this session, never saved.
    pub fn set_volume(&self, volume: f32) {
        self.guarded((), |shared| shared.sound.set_volume(volume));
    }

    /// Where the session's sound stands now. [`SessionEvents::on_audio`](super::SessionEvents::on_audio)
    /// gives each change.
    pub fn audio_state(&self) -> AudioState {
        self.guarded(AudioState::Unavailable, |shared| shared.sound.state())
    }

    /// What the shell's output device is doing. Without a started output the core discards
    /// the session's frames after counting them.
    pub fn audio_output(&self, state: AudioOutputState) {
        self.guarded((), |shared| {
            if shared.sound.set_output(state) {
                shared.wake.notify_one();
            }
        });
    }

    /// The session as the number `rdx_viewer_audio_render` takes, since a generated object
    /// gives out no pointer. The number holds a reference of its own and is given back once,
    /// with `rdx_viewer_session_release_audio_port`, after the shell stopped and disposed of
    /// its output unit. 0 when none can be made.
    pub fn audio_port(self: Arc<Self>) -> u64 {
        crate::audio_port::retain(&self)
    }
}
