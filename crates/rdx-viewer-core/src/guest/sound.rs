//! A guest's sound: the host's Opus packets (tag 11) played through the sound of an owner's
//! session (`crate::audio`), the Direct audio buffer and decoder with their bounds, which the
//! shell's output pulls through an audio port as an owner's session's (`crate::audio_port`).
//!
//! The guest listens (tag 12, once a session) only once its host offered sound and its shell
//! asked to play it ([`GuestSound::listen`]): a shell that plays none never has the host send
//! any. From then on its state is the owner's ([`audio::state_of`]): no output until the shell
//! starts one, idle, playing while packets come, or failed. A host has no AUDIO_STATE here; its
//! PAUSE flag drains the buffer as an owner's does.
//!
//! A failure ends the sound alone, never the session: ten frames the decoder refused within a
//! second, or no decoder that could be made, as the owner's lane stops (§4.1), and the session's
//! video and pointer go on. A packet of more Opus than the buffer's frame holds (400 bytes; the
//! wire allows 1275) is not queued, and the buffer takes its place for a lost frame; it is heard
//! all the same: its arrival and flags are noted, it counts as a frame the decoder refused, its
//! RESET goes with the next packet queued, and its PAUSE drains the buffer as a host that
//! stopped does.
//!
//! Threads. The facade's calls take the session's [`audio::Sound`] as an owner's do, and wake
//! the connection; the connection's thread makes and drops every buffer, feeds each packet and
//! decides the state the shell is told, as an owner's session thread does.

use crate::audio::{self, Facts, Played, Rejects};
use crate::clock;
use crate::facade::{AudioOutputState, AudioState, GuestSoundEvents};
use rdx_direct_audio::body::PRIMARY_MAX_LEN;
use rdx_direct_audio::queue::queue;
use rdx_direct_audio::{AudioBody, BodyPoint, Buffer, Decoder, Flags, PlayoutTarget, Producer};
use rdx_input::audio::HostAudioState;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;

/// How often the connection looks at the sound while it listens: the buffers the render gave
/// back, the rule of ten refusals and the state, as an owner's session samples.
const SAMPLE: Duration = Duration::from_millis(250);
/// The one stream a guest's sound has, in `audio::Sound`'s count of attempts; 0 is none.
const STREAM: u32 = 1;

/// What the facade and the connection share of a guest's sound.
pub(crate) struct GuestSound {
    sound: Arc<audio::Sound>,
    /// Where the shell is told of the sound, once it asked to play it.
    events: Mutex<Option<Arc<dyn GuestSoundEvents>>>,
    /// Whether the active network is metered/cellular (`PlayoutTarget::cellular`).
    metered: AtomicBool,
    /// Woken when the shell asks to play, changes metered mode, or says what its output does.
    wake: Notify,
}

impl GuestSound {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            sound: Arc::new(audio::Sound::new()),
            events: Mutex::new(None),
            metered: AtomicBool::new(false),
            wake: Notify::new(),
        })
    }

    // ---- the facade -----------------------------------------------------------------

    /// The shell plays the sound and is told of it through `events`. The first call counts.
    pub(crate) fn listen(&self, events: Arc<dyn GuestSoundEvents>) {
        let mut held = self.events.lock().unwrap_or_else(PoisonError::into_inner);
        if held.is_none() {
            *held = Some(events);
            self.wake.notify_one();
        }
    }

    pub(crate) fn set_muted(&self, muted: bool) {
        self.sound.set_muted(muted);
    }

    pub(crate) fn audio_output(&self, state: AudioOutputState) {
        if self.sound.set_output(state) {
            self.wake.notify_one();
        }
    }

    pub(crate) fn set_metered(&self, metered: bool) {
        if self.metered.swap(metered, Ordering::AcqRel) != metered {
            self.wake.notify_one();
        }
    }

    fn is_metered(&self) -> bool {
        self.metered.load(Ordering::Acquire)
    }

    /// A port of the sound for `rdx_viewer_audio_render`, or 0.
    pub(crate) fn port(&self) -> u64 {
        crate::audio_port::retain_guest(&self.sound)
    }

    /// Enables or disables the playback-reference tap for optional in-core software AEC.
    pub(crate) fn set_software_aec_ref(
        &self,
        enabled: bool,
    ) -> Option<Arc<crate::audio_port::PlaybackRefTap>> {
        self.sound.output.set_software_aec_ref(enabled)
    }

    // ---- the session's threads -------------------------------------------------------

    fn events(&self) -> Option<Arc<dyn GuestSoundEvents>> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Tells the shell `state` when it differs from the last it was told.
    fn tell(&self, state: AudioState) {
        if !self.sound.set_state(state) {
            return;
        }
        if let Some(events) = self.events() {
            // A shell that panics over a state loses that state, never the session.
            let _ = catch_unwind(AssertUnwindSafe(|| events.on_guest_sound(state)));
        }
    }

    /// The session is over: nothing more is queued, and the sound is unavailable again, which
    /// the shell is told before the session's end.
    pub(super) fn end(&self) {
        drop(self.sound.feed(0, None));
        self.tell(AudioState::Unavailable);
    }
}

/// The connection's side of the sound.
pub(super) struct Lane {
    shared: Arc<GuestSound>,
    is_offered: bool,
    is_listening: bool,
    /// The sound stopped for the session.
    is_failed: bool,
    /// The shell's word on its output that the lane last went by.
    output: AudioOutputState,
    /// Whether the current buffer was made with `PlayoutTarget::cellular`.
    is_metered: bool,
    /// Buffers made: the serial of the newest.
    made: u64,
    /// The frames refused: by the decoders of the dropped buffers, and the packets too large to
    /// be queued.
    rejected: u64,
    rejects: Rejects,
    /// A packet too large to be queued said RESET: the next one queued says it.
    is_reset_owed: bool,
    /// A packet too large to be queued said PAUSE: the buffers drain as after one, until the
    /// next packet.
    is_drained: bool,
    began: Instant,
    next_sample: Option<Instant>,
}

impl Lane {
    pub(super) fn new(shared: Arc<GuestSound>) -> Self {
        Self {
            shared,
            is_offered: false,
            is_listening: false,
            is_failed: false,
            output: AudioOutputState::Stopped,
            is_metered: false,
            made: 0,
            rejected: 0,
            rejects: Rejects::default(),
            is_reset_owed: false,
            is_drained: false,
            began: Instant::now(),
            next_sample: None,
        }
    }

    /// Wakes when the shell asked to play, or said what its output does.
    pub(super) async fn woken(&self) {
        self.shared.wake.notified().await;
    }

    /// The host offered sound.
    pub(super) fn offered(&mut self) {
        self.is_offered = true;
    }

    /// Whether the guest is to say now that it listens: its host offered sound and its shell
    /// asked to play it, and it has not said so.
    pub(super) fn is_due_to_listen(&self) -> bool {
        self.is_offered && !self.is_listening && self.shared.events().is_some()
    }

    /// The guest said it listens at `now`: the host's packets are noted from here on.
    pub(super) fn listened(&mut self, now: Instant) {
        self.is_listening = true;
        self.next_sample = Some(now + SAMPLE);
        // The shell may have started its output before the guest listened, which `due` let be.
        self.output = self.shared.sound.output_state();
        self.is_metered = self.shared.is_metered();
        self.feed();
        self.tell();
    }

    /// What the facade's calls left: a new word on the output or metered status.
    pub(super) fn due(&mut self) {
        if !self.is_listening {
            return;
        }
        self.let_go(self.shared.sound.output.collect());
        let output = self.shared.sound.output_state();
        let is_metered = self.shared.is_metered();
        if output != self.output || is_metered != self.is_metered {
            self.output = output;
            self.is_metered = is_metered;
            self.feed();
        }
        self.tell();
    }

    /// A packet of the host's, arriving now.
    pub(super) fn heard(&mut self, sound: &rdx_guest::Sound) {
        let arrival_us = clock::now_us();
        let flags = Flags {
            reset: sound.reset || self.is_reset_owed,
            pause: sound.pause,
            point: BodyPoint::Full,
        };
        let is_queued = sound.opus.len() <= PRIMARY_MAX_LEN;
        if is_queued {
            let body = AudioBody {
                seq: sound.seq,
                capture_us: i64::try_from(sound.capture_us).unwrap_or(i64::MAX),
                flags,
                primary: &sound.opus,
                redundant: &[],
            };
            self.shared.sound.hear(STREAM, arrival_us, &body);
        } else {
            self.shared.sound.note(STREAM, arrival_us, flags);
            self.rejected += 1;
        }
        self.is_reset_owed = !is_queued && flags.reset;
        let is_drained = !is_queued && flags.pause;
        if is_drained != self.is_drained {
            self.is_drained = is_drained;
            self.shared.sound.set_host_sending(!is_drained);
        }
        self.tell();
    }

    /// When the lane is next to sample, while it listens.
    pub(super) fn sample_at(&self) -> Option<Instant> {
        self.next_sample
    }

    /// The lane's sample at `now`: the buffers the render gave back are dropped, and the rule
    /// of ten refusals a second is read.
    pub(super) fn sample(&mut self, now: Instant) {
        if !self.is_listening {
            return;
        }
        self.next_sample = Some(now + SAMPLE);
        self.let_go(self.shared.sound.output.collect());
        let live = self.shared.sound.live_stats();
        let rejected = self.rejected + live.iter().map(|stats| stats.rejected).sum::<u64>();
        let since = now.saturating_duration_since(self.began);
        if !self.is_failed && self.rejects.note(since, rejected) {
            self.is_failed = true;
            self.feed();
        }
        self.tell();
    }

    /// Hands the queue of a fresh buffer to the packets while the shell's output is started
    /// and the sound has not failed; no queue otherwise, and the packets are still noted.
    fn feed(&mut self) {
        let is_fed = !self.is_failed && self.output == AudioOutputState::Started;
        let producer = if is_fed { self.make_buffer() } else { None };
        let stream = if self.is_listening { STREAM } else { 0 };
        // Its buffer is the render's to let go of, and comes back by `collect`.
        drop(self.shared.sound.feed(stream, producer));
    }

    /// A buffer for the render, made with the Direct audio buffer's own bounds, and its queue.
    fn make_buffer(&mut self) -> Option<Producer> {
        let Ok(decoder) = Decoder::new() else {
            self.is_failed = true;
            return None;
        };
        let (producer, consumer) = queue();
        let target = if self.is_metered {
            PlayoutTarget::cellular()
        } else {
            PlayoutTarget::default()
        };
        let buffer = Buffer::new(consumer, decoder, target);
        self.made += 1;
        let serial = self.made;
        self.shared.sound.adopt(serial, buffer.control());
        let played = Box::new(Played { serial, buffer });
        let let_go = self.shared.sound.output.publish(played);
        self.let_go(let_go.into_iter().flatten());
        Some(producer)
    }

    /// Drops buffers the render is done with, here and never on its callback.
    fn let_go(&mut self, buffers: impl IntoIterator<Item = Box<Played>>) {
        for played in buffers {
            self.rejected += played.buffer.stats().rejected;
            self.shared.sound.forget(played.serial);
            drop(played);
        }
    }

    /// Decides the state and tells the shell of a change.
    fn tell(&self) {
        let heard = self.shared.sound.heard();
        let state = audio::state_of(Facts {
            is_settled: self.is_listening,
            is_failed: self.is_failed,
            output: self.output,
            host: HostAudioState::Sending,
            is_sounding: audio::is_sounding(&heard, clock::now_us()),
        });
        self.shared.tell(state);
    }
}
