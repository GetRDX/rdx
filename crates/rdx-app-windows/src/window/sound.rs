//! What the session window's sound output does as the computer's output devices come, go
//! and change (`docs/native-viewer.md`, "Sound"), without a device: the rule the output
//! thread (`win::sound`) follows, and when a frame it writes reaches the device.
//!
//! The thread opens the default output, renders into it and tells the window each change of
//! where its output stands, which the window passes on to the core as the session's
//! `AudioOutputState`. A computer with no output device is an output that is stopped, never
//! one that failed: the session goes on with its picture and input, the core counts and
//! drops the sound, and the device that appears later is opened. A device that is there and
//! refuses to open is a failed output, tried again by itself. While sound plays, only a
//! change of the default output restarts it; a device that comes or goes beside it changes
//! nothing.

/// The core's `AudioOutputState`, named here because the core builds only on Windows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputWord {
    Started,
    Stopped,
    Failed,
}

/// What the output thread found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceFact {
    /// The default output device opened and started.
    Opened,
    /// The computer has no output device to open.
    NoDevice,
    /// A device is there, and it would not open or start.
    Refused,
    /// The device that played stopped taking sound after `played_ms`: it was removed, or it
    /// failed.
    Lost { played_ms: u64 },
    /// The default output changed, or a device came or went.
    Changed,
    /// The wait for the next try ran out.
    WaitOver,
}

/// What the output thread does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NextStep {
    /// Go on rendering into the device that is open.
    Play,
    /// Let go of what is open and open the default output now.
    Open,
    /// Wait for a notice of the devices, or `ms` at most, then open the default output.
    Wait { ms: u64 },
}

/// How long a computer without a usable output waits between tries, besides the devices'
/// own notices: a device taken by another program for itself sends none when it is let go.
pub const RETRY_MS: u64 = 3000;
/// How long a device that stopped mid-stream is left before it is opened again, so that a
/// device which fails at once is not opened in a loop.
pub const LOST_PAUSE_MS: u64 = 200;
/// A device that has asked for nothing for this long is taken for one that stopped.
pub const STALL_MS: u32 = 2000;
/// How many devices in a row that fail no later than [`STALL_MS`] after they open are opened
/// again after [`LOST_PAUSE_MS`]; the ones after wait [`RETRY_MS`], so a device that opens
/// and fails at once does not say started and stopped several times a second for good.
const QUICK_LOSSES_BEFORE_RETRY: u8 = 3;

/// The rate of every frame the thread writes: the core's `RDX_AUDIO_SAMPLE_RATE`, which the
/// system's mixer converts to the device's.
pub const SAMPLE_RATE: u32 = 48_000;

/// The output thread's rule: what it last told, and whether a device plays.
#[derive(Debug, Default)]
pub struct DeviceFollow {
    told: Option<OutputWord>,
    is_playing: bool,
    /// Devices in a row that failed no later than [`STALL_MS`] after they opened.
    quick_losses: u8,
}

impl DeviceFollow {
    /// What `fact` comes to: the word to tell the window, where it is not the one told last,
    /// and the thread's next step. `Changed` while a device plays is the default output's
    /// change alone; the thread does not pass on the other notices then.
    pub fn on(&mut self, fact: DeviceFact) -> (Option<OutputWord>, NextStep) {
        let was_playing = std::mem::replace(&mut self.is_playing, fact == DeviceFact::Opened);
        let retry = NextStep::Wait { ms: RETRY_MS };
        match fact {
            DeviceFact::Opened => (self.tell(OutputWord::Started), NextStep::Play),
            DeviceFact::NoDevice => (self.tell(OutputWord::Stopped), retry),
            DeviceFact::Refused => (self.tell(OutputWord::Failed), retry),
            DeviceFact::Lost { played_ms } => {
                let pause = self.pause_after_loss(played_ms);
                (self.tell(OutputWord::Stopped), pause)
            }
            DeviceFact::Changed if was_playing => (self.tell(OutputWord::Stopped), NextStep::Open),
            DeviceFact::Changed | DeviceFact::WaitOver => (None, NextStep::Open),
        }
    }

    fn pause_after_loss(&mut self, played_ms: u64) -> NextStep {
        self.quick_losses = if played_ms > u64::from(STALL_MS) {
            0
        } else {
            self.quick_losses.saturating_add(1)
        };
        let ms = if self.quick_losses >= QUICK_LOSSES_BEFORE_RETRY {
            RETRY_MS
        } else {
            LOST_PAUSE_MS
        };
        NextStep::Wait { ms }
    }

    fn tell(&mut self, word: OutputWord) -> Option<OutputWord> {
        (self.told.replace(word) != Some(word)).then_some(word)
    }
}

/// When the first frame written now reaches the device, on the core's clock: after the
/// `queued` frames the device still holds at `sample_rate` Hz and the stream's latency, which
/// WASAPI gives in units of 100 ns.
pub fn output_time_us_at_rate(now_us: i64, queued: u32, sample_rate: u32, latency_hns: i64) -> i64 {
    let rate = i64::from(sample_rate.max(1));
    let held_us = i64::from(queued) * 1_000_000 / rate;
    now_us
        .saturating_add(held_us)
        .saturating_add(latency_hns / 10)
}

/// When the first frame written now reaches the device, on the core's clock: after the
/// `queued` frames the device still holds (at [`SAMPLE_RATE`]) and the stream's latency, which
/// WASAPI gives in units of 100 ns.
#[cfg(test)]
pub fn output_time_us(now_us: i64, queued: u32, latency_hns: i64) -> i64 {
    output_time_us_at_rate(now_us, queued, SAMPLE_RATE, latency_hns)
}
