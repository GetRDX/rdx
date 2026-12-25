//! A Linux host's system sound (docs/direct.md §23): what the default output plays, recorded
//! from its monitor as 10 ms blocks of 48 kHz stereo, each stamped with its first sample's time
//! on the caller's clock, for a Direct session's sound lane.
//!
//! Capture runs on a thread of its own. It talks to the sound server through `libpulse.so.0`,
//! opened at run time, which PipeWire's pulse server answers as PulseAudio does. A computer
//! without the library, or without a sound server, cannot capture, and says so as it starts.

mod blocks;
#[cfg(target_os = "linux")]
mod pulse;
pub mod virtual_mic;

pub use blocks::{BlockAssembler, BLOCK_SAMPLES};
#[cfg(target_os = "linux")]
pub use pulse::{can_capture, MonitorCapture};
pub use virtual_mic::{
    probe as probe_virtual_mic, reconcile_orphaned_state as reconcile_orphaned_virtual_mic,
    BackendPreference, ClosureMicSource, VirtualMic, VirtualMicAvailability, VirtualMicBackendKind,
    VirtualMicConfig, VirtualMicError, VirtualMicSinkStats, VirtualMicSource,
};

/// Why capture did not open, or stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SoundError {
    /// `libpulse.so.0` could not be opened, or lacks a function capture uses.
    Library,
    /// No sound server answered, or it refused this client.
    Server,
    /// The server refused the recording stream (no default output to record, for one).
    Stream,
    /// The server or the stream failed while capture ran.
    Lost,
    /// The capture thread did not start.
    Thread,
    /// Capture did not open within its limit.
    Timeout,
}

impl std::fmt::Display for SoundError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Library => "the PulseAudio client library (libpulse.so.0) could not be loaded",
            Self::Server => "no sound server answered",
            Self::Stream => "the sound server refused to record its default output",
            Self::Lost => "the sound server or its recording stream failed",
            Self::Thread => "sound capture's thread did not start",
            Self::Timeout => "sound capture did not open in time",
        })
    }
}

impl std::error::Error for SoundError {}

/// Where captured sound goes. Both calls run on the capture thread and must not block.
pub trait SoundSink: Send + 'static {
    /// One block of 10 ms: interleaved 48 kHz stereo, left then right, with its first
    /// sample's time on the capture's clock. Times only increase.
    fn block(&mut self, samples: &[i16; BLOCK_SAMPLES], first_sample_us: i64);
    /// Capture stopped by a fault; nothing follows.
    fn failed(&mut self, error: SoundError);
}
