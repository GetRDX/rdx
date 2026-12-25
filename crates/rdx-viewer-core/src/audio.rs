//! A session's sound on the viewer (`docs/superpowers/specs/2026-10-07-direct-audio-design.md`,
//! §6 and §7), as the session's three kinds of thread share it:
//!
//! - The endpoint's receive thread runs the AUDIO callback ([`Sound::listener`]): it parses
//!   the body, notes when it arrived and what its flags say, and puts its frames into the
//!   queue of the attempt's buffer. It takes one lock, [`Fed`]'s, which the session's thread
//!   holds only to read those notes or to hand a queue over; nothing is dropped under it.
//! - The output device's real-time callback renders ([`Output::render`]): it takes no lock,
//!   allocates and frees nothing and never waits. Buffers reach it, and leave it, through
//!   two atomic pointers; the session's thread makes each buffer and drops each one it gets
//!   back. The last ones (the one playing and one still waiting for the render) go with the
//!   session itself, which its last reference drops: the facade's object or the audio port,
//!   so possibly on the shell's thread in `rdx_viewer_session_release_audio_port`, which is
//!   called once the device stopped, and never on the render's thread, which holds none.
//! - The session's thread (`run::audio_lane`) makes a fresh buffer and queue for each
//!   attempt and for each start of the shell's output, decides what the session's sound is
//!   doing ([`state_of`]) and fills the numbers.
//!
//! Samples exist in the queue's frames, the buffer and the device's own buffer, and nowhere
//! else: nothing here logs, journals or keeps a sample or an Opus byte (§8, "Never stored").
//!
//! The decoder is the reference libopus, built with `OPUS_HARDENING`: an internal check of
//! libopus that fails aborts the process. What reaches it was authenticated by the attempt's
//! AEAD as coming from the host the session admitted, and was checked against the body table
//! before it was queued.

use crate::facade::{AudioFailure, AudioOutputState, AudioState, SoundPoint};
use rdx_devices::settings::AudioDelay;
use rdx_direct_audio::{
    decode_body_negotiated, AudioBody, AudioCodec, BodyPoint, Buffer, BufferStats, Control, Flags,
    PlayoutTarget, Producer,
};
use rdx_direct_media::viewer::AudioCallback;
use rdx_input::audio::HostAudioState;
use std::cell::UnsafeCell;
use std::collections::VecDeque;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// Sound is said to play while its newest packet is this recent and not a PAUSE.
const PLAYING_FOR_US: i64 = 1_000_000;
/// The decoder's refusals that stop the lane, within [`REJECT_WINDOW`] (§4.1).
const REJECTS_TO_FAIL: u64 = 10;
const REJECT_WINDOW: Duration = Duration::from_secs(1);

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One buffer as it travels to the render and back: its serial names it to the session's
/// thread, which keeps its numbers.
pub(crate) struct Played {
    pub serial: u64,
    pub buffer: Buffer,
}

// The render's buffer moves between threads.
const _: () = {
    const fn sends<T: Send>() {}
    sends::<Played>()
};

/// The render's side: the buffer it plays, and the two slots buffers come and go by.
///
/// `incoming` holds the newest buffer the session's thread made, until the render takes it;
/// `outgoing` holds the one the render stopped playing, until the session's thread takes it
/// to drop it. The render takes a new buffer only when `outgoing` is empty, so it never has
/// to drop one itself.
pub(crate) struct Output {
    /// A render is running: a second at the same time (two ports of one session) is given
    /// silence. It stays set after a render that panicked, so a buffer left half-way is not
    /// touched again.
    is_rendering: AtomicBool,
    playing: UnsafeCell<Option<Box<Played>>>,
    incoming: AtomicPtr<Played>,
    outgoing: AtomicPtr<Played>,
    /// The audio probe's ring (`development` builds): each call's output is copied into it
    /// for the probe's own thread to analyze. Set once; the render only loads it.
    #[cfg(feature = "development")]
    tap: std::sync::OnceLock<Arc<crate::probe::audio::Tap>>,
    /// Software AEC playback-reference tap (Windows/Linux fallback when OS/hardware AEC is
    /// absent). Only allocated and active while software AEC is explicitly enabled; zero
    /// allocation and one atomic load on iOS/macOS where hardware VPIO runs AEC.
    aec_ref_active: AtomicBool,
    aec_ref: std::sync::OnceLock<Arc<crate::audio_port::PlaybackRefTap>>,
}

// SAFETY: `playing` is read and written only by the thread that set `is_rendering` from
// false to true (acquired), until it stores false again (released), so no two threads touch
// it at once. A pointer in `incoming` or `outgoing` is owned by the slot: it is put there
// whole (`Box::into_raw`, released) and taken out by a swap (acquired) by exactly one
// thread, which then owns it. Only the render puts a pointer into `outgoing`, and only after
// it found the slot empty; the session's thread only empties it. `Played` is `Send`.
unsafe impl Sync for Output {}

impl Output {
    fn new() -> Self {
        Self {
            is_rendering: AtomicBool::new(false),
            playing: UnsafeCell::new(None),
            incoming: AtomicPtr::new(null_mut()),
            outgoing: AtomicPtr::new(null_mut()),
            #[cfg(feature = "development")]
            tap: std::sync::OnceLock::new(),
            aec_ref_active: AtomicBool::new(false),
            aec_ref: std::sync::OnceLock::new(),
        }
    }

    /// Enables or disables the mono playback-reference tap used by in-core software AEC.
    /// Lazily allocates the SPSC ring off the RT thread only when first enabled.
    pub(crate) fn set_software_aec_ref(
        &self,
        enabled: bool,
    ) -> Option<Arc<crate::audio_port::PlaybackRefTap>> {
        if enabled {
            let tap = self
                .aec_ref
                .get_or_init(|| Arc::new(crate::audio_port::PlaybackRefTap::new()));
            tap.set_active(true);
            self.aec_ref_active.store(true, Ordering::Release);
            Some(Arc::clone(tap))
        } else {
            self.aec_ref_active.store(false, Ordering::Release);
            if let Some(tap) = self.aec_ref.get() {
                tap.set_active(false);
            }
            None
        }
    }

    /// The audio probe's ring: from the next call on, each call's output is copied into
    /// it. False when one is in place already.
    #[cfg(feature = "development")]
    pub(crate) fn install_tap(&self, tap: Arc<crate::probe::audio::Tap>) -> bool {
        self.tap.set(tap).is_ok()
    }

    /// The device's call: fills all of `out` from the buffer playing, silence without one.
    pub(crate) fn render(&self, out: &mut [f32], output_time_us: i64) {
        if self.is_rendering.swap(true, Ordering::Acquire) {
            out.fill(0.0);
            return;
        }
        // SAFETY: `is_rendering` was false and this thread set it: see `Output`.
        let playing = unsafe { &mut *self.playing.get() };
        self.take_incoming(playing);
        match playing {
            Some(played) => {
                rdx_direct_audio::render(&mut played.buffer, out, output_time_us);
            }
            None => out.fill(0.0),
        }
        #[cfg(feature = "development")]
        if let Some(tap) = self.tap.get() {
            tap.push(out);
        }
        if self.aec_ref_active.load(Ordering::Acquire) {
            if let Some(tap) = self.aec_ref.get() {
                tap.push_stereo_downmix(out);
            }
        }
        self.is_rendering.store(false, Ordering::Release);
    }

    /// Plays the newest buffer from this call on, when one waits and the one it replaces
    /// can be handed back.
    fn take_incoming(&self, playing: &mut Option<Box<Played>>) {
        if !self.outgoing.load(Ordering::Acquire).is_null() {
            return;
        }
        let incoming = self.incoming.swap(null_mut(), Ordering::AcqRel);
        if incoming.is_null() {
            return;
        }
        // SAFETY: put there by `publish` with `Box::into_raw` and swapped out here, once.
        let incoming = unsafe { Box::from_raw(incoming) };
        if let Some(replaced) = playing.replace(incoming) {
            self.outgoing
                .store(Box::into_raw(replaced), Ordering::Release);
        }
    }

    /// The session's thread: `played` is the render's next buffer. Gives back what is to be
    /// dropped: the buffer the render stopped playing, and one that waited and was never
    /// played.
    pub(crate) fn publish(&self, played: Box<Played>) -> [Option<Box<Played>>; 2] {
        let stopped = self.collect();
        let waited = self.incoming.swap(Box::into_raw(played), Ordering::AcqRel);
        // SAFETY: put there by an earlier `publish` and swapped out here, once.
        let waited = (!waited.is_null()).then(|| unsafe { Box::from_raw(waited) });
        [stopped, waited]
    }

    /// The session's thread: the buffer the render stopped playing, to be dropped.
    pub(crate) fn collect(&self) -> Option<Box<Played>> {
        let stopped = self.outgoing.swap(null_mut(), Ordering::AcqRel);
        // SAFETY: put there by `take_incoming` with `Box::into_raw` and swapped out here.
        (!stopped.is_null()).then(|| unsafe { Box::from_raw(stopped) })
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        for slot in [&mut self.incoming, &mut self.outgoing] {
            let held = std::mem::replace(slot.get_mut(), null_mut());
            if !held.is_null() {
                // SAFETY: a pointer of `Box::into_raw` the slot owned; nothing else is left.
                drop(unsafe { Box::from_raw(held) });
            }
        }
    }
}

/// What the receive thread notes of the attempt that takes the session's sound.
#[derive(Default)]
struct Fed {
    /// The attempt whose AUDIO is noted and queued; 0 for none.
    attempt: u32,
    /// The queue of that attempt's buffer, while the shell's output is started.
    producer: Option<Producer>,
    newest_us: Option<i64>,
    is_paused: bool,
    point: Option<BodyPoint>,
    /// Frames the full queue did not take, since the session started.
    refused: u64,
}

impl Fed {
    fn heard(&mut self, attempt: u32, arrival_us: i64, body: &AudioBody<'_>, codec: AudioCodec) {
        if !self.noted(attempt, arrival_us, body.flags) {
            return;
        }
        let Some(producer) = &mut self.producer else {
            return;
        };
        // After a stall (a device switch leaves 336 ms between calls) the 320 ms queue is
        // full: those frames are lost frames, counted and never a fault.
        if producer
            .push_body_with_codec(body, codec, arrival_us)
            .is_err()
        {
            self.refused += 1;
        }
    }

    /// Notes when a packet of `attempt` arrived and what its flags say. False for a packet of
    /// another attempt, which is not noted.
    fn noted(&mut self, attempt: u32, arrival_us: i64, flags: Flags) -> bool {
        if attempt != self.attempt {
            return false;
        }
        self.newest_us = Some(arrival_us);
        self.is_paused = flags.pause;
        self.point = Some(flags.point);
        true
    }
}

/// What the receive thread has noted, as the session's thread reads it.
#[derive(Clone, Copy)]
pub(crate) struct Heard {
    pub newest_us: Option<i64>,
    pub is_paused: bool,
    pub point: Option<BodyPoint>,
    pub refused: u64,
}

/// What the facade and the session's thread share: the shell's choices and words, and the
/// state the session's thread decided.
struct Cell {
    is_muted: bool,
    volume: f32,
    /// The host's newest AUDIO_STATE says it sends.
    is_host_sending: bool,
    output: AudioOutputState,
    state: AudioState,
    /// The buffers not yet dropped, by serial, oldest first: mute, volume and the host's word
    /// reach each.
    live: Vec<(u64, Control)>,
}

/// A session's sound, in its `Shared`.
pub(crate) struct Sound {
    pub(crate) output: Output,
    fed: Arc<Mutex<Fed>>,
    allow_20ms: Arc<AtomicBool>,
    cell: Mutex<Cell>,
}

impl Sound {
    pub(crate) fn new() -> Self {
        Self {
            output: Output::new(),
            fed: Arc::default(),
            allow_20ms: Arc::new(AtomicBool::new(false)),
            cell: Mutex::new(Cell {
                is_muted: false,
                volume: 1.0,
                is_host_sending: true,
                output: AudioOutputState::Stopped,
                state: AudioState::Unavailable,
                live: Vec::new(),
            }),
        }
    }

    /// Enables or disables negotiated 20 ms low-data Opus bodies (`CODEC_OPUS_20MS`) on the
    /// Direct v2 AUDIO receive callback.
    pub(crate) fn set_allow_20ms(&self, allow: bool) {
        self.allow_20ms.store(allow, Ordering::Release);
    }

    // ---- the facade -----------------------------------------------------------------

    pub(crate) fn set_muted(&self, muted: bool) {
        let mut cell = locked(&self.cell);
        cell.is_muted = muted;
        cell.live
            .iter()
            .for_each(|(_, control)| control.set_muted(muted));
    }

    /// 0 to 1, the nearest end outside it, and 0 for not a number (as the buffer takes it).
    pub(crate) fn set_volume(&self, volume: f32) {
        let volume = if volume.is_nan() {
            0.0
        } else {
            volume.clamp(0.0, 1.0)
        };
        let mut cell = locked(&self.cell);
        cell.volume = volume;
        let live = cell.live.iter();
        live.for_each(|(_, control)| control.set_volume(volume));
    }

    /// The shell's word on its output. True when it changed, for the session's thread.
    pub(crate) fn set_output(&self, output: AudioOutputState) -> bool {
        let mut cell = locked(&self.cell);
        std::mem::replace(&mut cell.output, output) != output
    }

    pub(crate) fn state(&self) -> AudioState {
        locked(&self.cell).state
    }

    // ---- the session's thread -------------------------------------------------------

    pub(crate) fn output_state(&self) -> AudioOutputState {
        locked(&self.cell).output
    }

    /// The state the session's thread decided. True when it changed.
    pub(crate) fn set_state(&self, state: AudioState) -> bool {
        let mut cell = locked(&self.cell);
        std::mem::replace(&mut cell.state, state) != state
    }

    /// The host's AUDIO_STATE: while it says off or paused, a buffer that runs dry drains as
    /// after PAUSE, without an underrun (§5.5, §6.1).
    pub(crate) fn set_host_sending(&self, is_sending: bool) {
        let mut cell = locked(&self.cell);
        cell.is_host_sending = is_sending;
        cell.live
            .iter()
            .for_each(|(_, control)| control.set_host_sending(is_sending));
    }

    /// A new buffer's handle: it takes the session's mute and volume, and the host's word,
    /// before it plays.
    pub(crate) fn adopt(&self, serial: u64, control: Control) {
        let mut cell = locked(&self.cell);
        control.set_muted(cell.is_muted);
        control.set_volume(cell.volume);
        control.set_host_sending(cell.is_host_sending);
        cell.live.push((serial, control));
    }

    /// The buffer `serial` is dropped. Its handle is let go of after the lock.
    pub(crate) fn forget(&self, serial: u64) {
        let gone = {
            let mut cell = locked(&self.cell);
            let at = cell.live.iter().position(|(live, _)| *live == serial);
            at.map(|at| cell.live.remove(at))
        };
        drop(gone);
    }

    /// The numbers of each buffer not yet dropped, oldest first.
    pub(crate) fn live_stats(&self) -> Vec<BufferStats> {
        let cell = locked(&self.cell);
        cell.live
            .iter()
            .map(|(_, control)| control.stats())
            .collect()
    }

    /// The AUDIO callback of attempt `attempt`'s endpoint, which runs on its receive thread
    /// from ACTIVE until the endpoint is dropped. It answers whether the body keeps the
    /// table; an Opus frame in it that the decoder refuses is the buffer's lost frame.
    pub(crate) fn listener(&self, attempt: u32) -> AudioCallback {
        let fed = Arc::clone(&self.fed);
        let allow_20ms = Arc::clone(&self.allow_20ms);
        Box::new(move |arrival_us, bytes| {
            let Ok((body, codec)) =
                decode_body_negotiated(bytes, allow_20ms.load(Ordering::Acquire))
            else {
                return false;
            };
            locked(&fed).heard(attempt, arrival_us, &body, codec);
            true
        })
    }

    /// A body of `attempt` that arrived at `arrival_us` by another way than an endpoint's
    /// AUDIO (a guest link's sound packet), noted and queued as the callback does one.
    pub(crate) fn hear(&self, attempt: u32, arrival_us: i64, body: &AudioBody<'_>) {
        locked(&self.fed).heard(attempt, arrival_us, body, AudioCodec::Opus10ms);
    }

    /// A packet of `attempt` that arrived at `arrival_us` with `flags` and is not queued (a
    /// guest link's packet larger than the buffer's frame): noted as one that is.
    pub(crate) fn note(&self, attempt: u32, arrival_us: i64, flags: Flags) {
        locked(&self.fed).noted(attempt, arrival_us, flags);
    }

    /// AUDIO of `attempt` is noted from here on, and queued in `producer`'s buffer when
    /// there is one. Gives back the queue it replaced, to be dropped once the lock is let go.
    pub(crate) fn feed(&self, attempt: u32, producer: Option<Producer>) -> Option<Producer> {
        let mut fed = locked(&self.fed);
        fed.attempt = attempt;
        std::mem::replace(&mut fed.producer, producer)
    }

    pub(crate) fn heard(&self) -> Heard {
        let fed = locked(&self.fed);
        Heard {
            newest_us: fed.newest_us,
            is_paused: fed.is_paused,
            point: fed.point,
            refused: fed.refused,
        }
    }
}

/// What the state of a session's sound is decided from.
#[derive(Clone, Copy)]
pub(crate) struct Facts {
    pub is_settled: bool,
    /// The decoder refused ten frames in a second, or no decoder could be made.
    pub is_failed: bool,
    pub output: AudioOutputState,
    pub host: HostAudioState,
    /// The newest packet is recent and no PAUSE.
    pub is_sounding: bool,
}

/// Where the session's sound stands, the first that holds of: no `audio` settled; the
/// lane's own failure; the output's failure, while that is the shell's newest word; the
/// host's AUDIO_STATE; no started output; sound arriving.
pub(crate) fn state_of(facts: Facts) -> AudioState {
    if !facts.is_settled {
        return AudioState::Unavailable;
    }
    if facts.is_failed {
        let reason = AudioFailure::Decoder;
        return AudioState::Failed { reason };
    }
    if facts.output == AudioOutputState::Failed {
        let reason = AudioFailure::Output;
        return AudioState::Failed { reason };
    }
    match facts.host {
        HostAudioState::Off => return AudioState::HostOff,
        HostAudioState::Paused => return AudioState::HostPaused,
        HostAudioState::Sending => {}
    }
    if facts.output != AudioOutputState::Started {
        return AudioState::NoOutput;
    }
    match facts.is_sounding {
        true => AudioState::Playing,
        false => AudioState::Idle,
    }
}

/// Whether the newest packet, heard at `newest_us`, says sound is arriving at `now_us`.
pub(crate) fn is_sounding(heard: &Heard, now_us: i64) -> bool {
    let is_recent = heard
        .newest_us
        .is_some_and(|at| now_us.saturating_sub(at) < PLAYING_FOR_US);
    is_recent && !heard.is_paused
}

/// A state as the log and the journal say it.
pub(crate) fn word(state: AudioState) -> &'static str {
    match state {
        AudioState::Unavailable => "unavailable",
        AudioState::Idle => "idle",
        AudioState::Playing => "playing",
        AudioState::HostOff => "host_off",
        AudioState::HostPaused => "host_paused",
        AudioState::NoOutput => "no_output",
        AudioState::Failed {
            reason: AudioFailure::Decoder,
        } => "failed_decoder",
        AudioState::Failed {
            reason: AudioFailure::Output,
        } => "failed_output",
    }
}

/// The point bits of a packet as the statistics say them.
pub(crate) fn point_of(point: BodyPoint) -> SoundPoint {
    match point {
        BodyPoint::Full => SoundPoint::Full,
        BodyPoint::Reduced => SoundPoint::Reduced,
    }
}

/// `more`'s counts added to `total`'s.
pub(crate) fn add(total: &mut BufferStats, more: &BufferStats) {
    total.received += more.received;
    total.lost += more.lost;
    total.recovered += more.recovered;
    total.late += more.late;
    total.concealed_ms += more.concealed_ms;
    total.underruns += more.underruns;
    total.slips += more.slips;
    total.dropped += more.dropped;
    total.rejected += more.rejected;
}

/// The rule of §4.1: ten frames the decoder refused within a second stop the lane. It reads
/// the session's count of refusals at each sample, so a second is one of at most a second
/// between two samples.
#[derive(Default)]
pub(crate) struct Rejects {
    seen: VecDeque<(Duration, u64)>,
}

impl Rejects {
    /// The count at `now`. True once ten or more were refused within a second.
    pub(crate) fn note(&mut self, now: Duration, total: u64) -> bool {
        self.seen.push_back((now, total));
        while let Some(&(at, _)) = self.seen.front() {
            if now.saturating_sub(at) <= REJECT_WINDOW {
                break;
            }
            self.seen.pop_front();
        }
        let base = self.seen.front().map_or(total, |&(_, count)| count);
        total.saturating_sub(base) >= REJECTS_TO_FAIL
    }
}

/// The playout buffer's target for the audio delay `delay`. Every preset is one the buffer
/// keeps; one it refused would play at the spec's numbers rather than not at all.
pub(crate) fn playout_target(delay: AudioDelay) -> PlayoutTarget {
    let ms = delay.target_ms();
    PlayoutTarget::new(ms.target_min, ms.target_start, ms.target_max, ms.queue_max)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: Duration = Duration::from_millis(250);

    fn played(serial: u64) -> Box<Played> {
        let (_, consumer) = rdx_direct_audio::queue::queue();
        let decoder = rdx_direct_audio::Decoder::new().unwrap();
        let buffer = Buffer::new(consumer, decoder, PlayoutTarget::default());
        Box::new(Played { serial, buffer })
    }

    /// Each audio delay is a target the buffer keeps, so none falls back to the default
    /// unseen, and Balanced is the buffer's own numbers, as it had before there was a choice.
    #[test]
    fn every_audio_delay_is_a_target_the_buffer_keeps_and_balanced_is_its_own() {
        for delay in AudioDelay::ALL {
            let ms = delay.target_ms();
            let made =
                PlayoutTarget::new(ms.target_min, ms.target_start, ms.target_max, ms.queue_max);
            assert_eq!(made, Some(playout_target(delay)), "{delay:?}");
        }
        assert_eq!(
            playout_target(AudioDelay::Balanced),
            PlayoutTarget::default()
        );
    }

    fn serial(played: Option<Box<Played>>) -> Option<u64> {
        played.map(|played| played.serial)
    }

    /// The handoff between the session's thread and the render, on one thread: a buffer
    /// that waited and was never played is handed back by the next publish; the render
    /// plays the newest from its next call and hands back the one it replaced; and while
    /// the one it handed back was not yet collected, it keeps playing what it plays rather
    /// than hand back a second, so each buffer comes back exactly once.
    #[test]
    fn each_buffer_the_render_is_given_comes_back_to_the_session_once() {
        let output = Output::new();
        let mut out = [0.0f32; 960];
        let back = |[stopped, waited]: [Option<Box<Played>>; 2]| (serial(stopped), serial(waited));
        assert_eq!(back(output.publish(played(1))), (None, None));
        assert_eq!(back(output.publish(played(2))), (None, Some(1)), "1 waited");
        output.render(&mut out, 0);
        assert_eq!(serial(output.collect()), None, "2 replaced nothing");
        assert_eq!(back(output.publish(played(3))), (None, None));
        output.render(&mut out, 0);
        // 3 plays and 2 waits to be collected. A publish whose collect ran just before
        // that render left 4 to wait behind it.
        output
            .incoming
            .store(Box::into_raw(played(4)), Ordering::Release);
        output.render(&mut out, 0);
        assert_eq!(serial(output.collect()), Some(2), "3 was kept playing");
        output.render(&mut out, 0);
        assert_eq!(serial(output.collect()), Some(3));
        assert_eq!(serial(output.collect()), None);
    }

    /// The audio probe's ring (`development` builds) gets a copy of each call's output as
    /// the device receives it, from the call after it was installed; only one is installed.
    #[cfg(feature = "development")]
    #[test]
    fn the_render_copies_each_calls_output_into_the_probes_ring_once_one_is_installed() {
        use crate::probe::audio::Tap;
        let output = Output::new();
        let mut out = [1.0f32; 960];
        output.render(&mut out, 0);
        let tap = Arc::new(Tap::new());
        assert!(output.install_tap(tap.clone()));
        assert!(
            !output.install_tap(Arc::new(Tap::new())),
            "a second ring is refused"
        );
        assert_eq!(tap.pop(&mut [0.0; 8]), 0, "nothing from before it");
        let mut out = [1.0f32; 960];
        output.render(&mut out, 0);
        output.render(&mut out, 0);
        let mut copied = [9.0f32; 2000];
        assert_eq!(tap.pop(&mut copied), 1920);
        assert!(copied[..1920].iter().all(|&sample| sample == 0.0));
        assert_eq!(copied[1920], 9.0);
    }

    /// Ten refusals within a second stop the lane; nine a second, for as long as it goes
    /// on, do not.
    #[test]
    fn ten_refusals_within_a_second_stop_the_lane_and_nine_a_second_do_not() {
        let mut rejects = Rejects::default();
        let mut total = 0;
        for sample in 0..40u32 {
            // Nine a second: three in each of three samples of every four.
            total += u64::from(sample % 4 != 0) * 3;
            assert!(!rejects.note(SAMPLE * sample, total), "sample {sample}");
        }
        let mut rejects = Rejects::default();
        assert!(!rejects.note(Duration::ZERO, 0));
        assert!(!rejects.note(SAMPLE, 6));
        assert!(rejects.note(SAMPLE * 2, 10));
    }

    /// The order of the states: the lane's own failure before the output's, the output's
    /// before the host's word, the host's word before a missing output.
    #[test]
    fn the_first_state_that_holds_is_the_sounds() {
        let facts = Facts {
            is_settled: true,
            is_failed: true,
            output: AudioOutputState::Failed,
            host: HostAudioState::Off,
            is_sounding: true,
        };
        let failed = |reason| AudioState::Failed { reason };
        assert_eq!(state_of(facts), failed(AudioFailure::Decoder));
        let facts = Facts {
            is_failed: false,
            ..facts
        };
        assert_eq!(state_of(facts), failed(AudioFailure::Output));
        let facts = Facts {
            output: AudioOutputState::Stopped,
            ..facts
        };
        assert_eq!(state_of(facts), AudioState::HostOff);
        let facts = Facts {
            host: HostAudioState::Sending,
            ..facts
        };
        assert_eq!(state_of(facts), AudioState::NoOutput);
        let unsettled = Facts {
            is_settled: false,
            is_failed: true,
            ..facts
        };
        assert_eq!(state_of(unsettled), AudioState::Unavailable);
    }

    /// Negotiated 20 ms low-data AUDIO bodies are rejected until `set_allow_20ms(true)` is set,
    /// then accepted and queued with `AudioCodec::Opus20ms`.
    #[test]
    fn listener_gates_20ms_audio_bodies_on_negotiation_flag() {
        let sound = Sound::new();
        let (producer, mut consumer) = rdx_direct_audio::queue::queue();
        let _ = sound.feed(1, Some(producer));
        let mut listener = sound.listener(1);

        let body = AudioBody {
            seq: 0,
            capture_us: 20_000,
            flags: Flags {
                reset: true,
                pause: false,
                point: BodyPoint::Reduced,
            },
            primary: &[0xf8, 0x01, 0x02],
            redundant: &[],
        };
        let mut wire = [0u8; rdx_direct_audio::body::BODY_MAX_LEN];
        let len = rdx_direct_audio::encode_body_with_codec(&body, AudioCodec::Opus20ms, &mut wire)
            .unwrap();

        assert!(
            !listener(25_000, &wire[..len]),
            "unnegotiated 20 ms body must be refused"
        );
        assert!(consumer.pop().is_none());

        sound.set_allow_20ms(true);
        assert!(
            listener(25_000, &wire[..len]),
            "negotiated 20 ms body must be accepted"
        );
        let queued = consumer.pop().expect("queued 20 ms frame");
        assert_eq!(queued.codec, AudioCodec::Opus20ms);
        assert_eq!(queued.seq, 0);
    }
}
