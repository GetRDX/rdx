//! The C audio output interface (`include/rdx_audio_output.h`): the device callback's pull
//! of a session's sound, and the port that names the session to it. A guest session's sound
//! (`facade::GuestSession::audio_port`) is named by a port the same way, and holds its sound.
//!
//! A port is a number of its own range, apart from the presenter ports of `frame_sink`, so
//! that a port passed to the wrong interface names no session there. It holds a reference
//! to its session until it is given back, once.
//!
//! The render takes no lock, so it cannot look a port up in a registry behind one. A port
//! names one of [`SLOT_COUNT`] fixed slots by its low bits, and the slot holds the port's
//! number and its session's reference as two atomics: the render finds its slot by
//! arithmetic, checks that the slot holds its number and plays that session. `retain` and the
//! release take the registry's lock, which only they take: they fill and empty slots and
//! count the serials that make every port a number never made before. A port that is not
//! retained, or no longer, names a slot that holds another number or none, and is given
//! silence; so is every presenter port. The header's order of shutdown (stop the device
//! before the release) is what keeps a render from running while its own port is released.

use crate::audio::{Output, Sound};
use crate::facade::ViewerSession;
use crate::frame_sink::RdxViewerSession;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// `RDX_AUDIO_SAMPLE_RATE` of the header: every render is at the lane's own rate.
pub const RDX_AUDIO_SAMPLE_RATE: u32 = rdx_direct_audio::SAMPLE_RATE;
/// `RDX_AUDIO_CHANNELS` of the header, interleaved.
pub const RDX_AUDIO_CHANNELS: u32 = rdx_direct_audio::CHANNELS as u32;

/// Capacity of [`PlaybackRefTap`]'s mono 48 kHz SPSC ring (32,768 samples ≈ 682 ms; power of two).
const PLAYBACK_REF_CAPACITY: usize = 1 << 15;
const PLAYBACK_REF_MASK: usize = PLAYBACK_REF_CAPACITY - 1;
/// Maximum buffered playback reference kept ahead of the software AEC reader (~100 ms, comfortably
/// inside `rdx_direct_audio::AecProcessor`'s 160 ms tail).
const PLAYBACK_REF_MAX_LEAD_SAMPLES: usize = (RDX_AUDIO_SAMPLE_RATE as usize) / 10;

/// Lock-free, allocation-free playback-reference SPSC ring used ONLY when in-core software AEC
/// is active (Windows and Linux viewers without OS/hardware echo cancellation).
///
/// The real-time playback render callback pushes mono-downmixed rendered stereo frames via
/// [`Self::push_stereo_downmix`] without taking any lock or allocating; the non-RT microphone
/// encoder thread pops matching blocks via [`Self::pop_mono`]. On iOS and macOS (hardware VPIO),
/// this tap is never instantiated or activated.
pub struct PlaybackRefTap {
    samples: Box<[AtomicU32]>,
    write: AtomicU64,
    read: AtomicU64,
    drain_requested: AtomicBool,
    overruns: AtomicU64,
    active: AtomicBool,
}

impl PlaybackRefTap {
    pub fn new() -> Self {
        Self {
            samples: (0..PLAYBACK_REF_CAPACITY)
                .map(|_| AtomicU32::new(0))
                .collect(),
            write: AtomicU64::new(0),
            read: AtomicU64::new(0),
            drain_requested: AtomicBool::new(false),
            overruns: AtomicU64::new(0),
            active: AtomicBool::new(false),
        }
    }

    pub fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::Release);
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    /// Real-time playback thread side: downmixes interleaved stereo `f32` (`[L, R, ...]`) into
    /// mono (`0.5 * (L + R)`) and writes into the bounded SPSC ring without locks or allocations.
    pub fn push_stereo_downmix(&self, interleaved_stereo: &[f32]) {
        if !self.active.load(Ordering::Acquire) {
            return;
        }
        let frames = interleaved_stereo.len() / 2;
        if frames == 0 {
            return;
        }
        let write = self.write.load(Ordering::Relaxed);
        let read = self.read.load(Ordering::Acquire);
        let used = write.saturating_sub(read) as usize;
        let free = PLAYBACK_REF_CAPACITY.saturating_sub(used);
        let take = frames.min(free);
        if take < frames {
            self.overruns.fetch_add(1, Ordering::Relaxed);
        }
        for i in 0..take {
            let l = interleaved_stereo[i * 2];
            let r = interleaved_stereo[i * 2 + 1];
            let l = if l.is_finite() {
                l.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            let r = if r.is_finite() {
                r.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            let mono = 0.5 * (l + r);
            let slot = ((write + i as u64) as usize) & PLAYBACK_REF_MASK;
            self.samples[slot].store(mono.to_bits(), Ordering::Relaxed);
        }
        if take > 0 {
            self.write.store(write + take as u64, Ordering::Release);
        }
    }

    /// Non-RT mic encoder thread side: pops up to `out.len()` mono reference samples, keeping
    /// buffered lead bounded inside the AEC tail, and zero-pads any shortfall. Returns the number
    /// of real playback samples copied before zero-padding.
    pub fn pop_mono(&self, out: &mut [f32]) -> usize {
        if self.drain_requested.swap(false, Ordering::AcqRel) {
            let written = self.write.load(Ordering::Acquire);
            self.read.store(written, Ordering::Release);
            out.fill(0.0);
            return 0;
        }
        let mut read = self.read.load(Ordering::Relaxed);
        let written = self.write.load(Ordering::Acquire);
        let mut avail = written.saturating_sub(read) as usize;
        if avail > PLAYBACK_REF_MAX_LEAD_SAMPLES.max(out.len()) {
            let skip = avail - PLAYBACK_REF_MAX_LEAD_SAMPLES.max(out.len());
            read = read.saturating_add(skip as u64);
            avail = written.saturating_sub(read) as usize;
        }
        let count = avail.min(out.len());
        for (i, dst) in out[..count].iter_mut().enumerate() {
            let slot = ((read + i as u64) as usize) & PLAYBACK_REF_MASK;
            *dst = f32::from_bits(self.samples[slot].load(Ordering::Relaxed));
        }
        if count < out.len() {
            out[count..].fill(0.0);
        }
        if count > 0 || read != self.read.load(Ordering::Relaxed) {
            self.read.store(read + count as u64, Ordering::Release);
        }
        count
    }

    /// Requests that the single consumer thread discard stale reference samples on its next read.
    /// Safe to call from any thread without racing SPSC `read`.
    pub fn request_drain(&self) {
        self.drain_requested.store(true, Ordering::Release);
    }

    /// Wait-free O(1) consumer-side reset: discards stale reference samples.
    /// Must ONLY be called by the single consumer thread or when no consumer thread is running.
    pub fn drain_all(&self) {
        self.drain_requested.store(false, Ordering::Release);
        let written = self.write.load(Ordering::Acquire);
        self.read.store(written, Ordering::Release);
    }

    pub fn overruns(&self) -> u64 {
        self.overruns.load(Ordering::Relaxed)
    }
}

impl Default for PlaybackRefTap {
    fn default() -> Self {
        Self::new()
    }
}

// A port is a number of 49 bits or more, passed to C as a pointer: a 32-bit target would cut
// it short, so none builds.
const _: () = assert!(usize::BITS >= 64);

/// Audio ports count up from here; presenter ports count up from 1 and never reach it.
const FIRST_PORT: u64 = 1 << 48;
/// How many audio ports may be retained at once in a process: a session's shell takes one.
const SLOT_COUNT: usize = 64;

// A port's slot is its offset from the first port modulo the slots.
const _: () = assert!(FIRST_PORT.is_multiple_of(SLOT_COUNT as u64));

/// What a port holds a reference to, and plays.
enum Held {
    Session(Arc<ViewerSession>),
    Guest(Arc<Sound>),
}

impl Held {
    fn output(&self) -> &Output {
        match self {
            Self::Session(session) => &session.sound().output,
            Self::Guest(sound) => &sound.output,
        }
    }
}

/// One retained port: its number (0 for none) and what it holds, boxed so that one pointer
/// names it.
struct Slot {
    port: AtomicU64,
    held: AtomicPtr<Held>,
}

static SLOTS: [Slot; SLOT_COUNT] = [const {
    Slot {
        port: AtomicU64::new(0),
        held: AtomicPtr::new(null_mut()),
    }
}; SLOT_COUNT];

/// The serial of the newest port. Held by `retain` and the release only, never the render.
static REGISTRY: Mutex<u64> = Mutex::new(0);

fn registry() -> MutexGuard<'static, u64> {
    REGISTRY.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The slot a port number names, whether or not it holds that port.
fn slot_of(port: u64) -> Option<&'static Slot> {
    let offset = port.checked_sub(FIRST_PORT)?;
    SLOTS.get((offset % SLOT_COUNT as u64) as usize)
}

/// A new port for `session`, holding a reference of its own; 0 when none can be made: every
/// slot is taken. Ports are never made twice, so a released one cannot name a later session.
pub(crate) fn retain(session: &Arc<ViewerSession>) -> u64 {
    retain_held(Held::Session(Arc::clone(session)))
}

/// A new port for a guest session's sound, as [`retain`] makes one for a session.
pub(crate) fn retain_guest(sound: &Arc<Sound>) -> u64 {
    retain_held(Held::Guest(Arc::clone(sound)))
}

fn retain_held(held: Held) -> u64 {
    let mut serial = registry();
    let free = SLOTS
        .iter()
        .enumerate()
        .find(|(_, slot)| slot.port.load(Ordering::Acquire) == 0);
    let Some((at, slot)) = free else {
        return 0;
    };
    let Some(next) = serial.checked_add(1) else {
        return 0;
    };
    let port = next
        .checked_mul(SLOT_COUNT as u64)
        .and_then(|base| base.checked_add(FIRST_PORT + at as u64));
    let Some(port) = port else {
        return 0;
    };
    *serial = next;
    let held = Box::into_raw(Box::new(held));
    // The reference is in place before the number that names it.
    slot.held.store(held, Ordering::Release);
    slot.port.store(port, Ordering::Release);
    port
}

/// What `port` names while it is retained. Two atomic loads and no lock.
fn retained<'a>(port: u64) -> Option<&'a Held> {
    let slot = slot_of(port)?;
    if slot.port.load(Ordering::Acquire) != port {
        return None;
    }
    let held = slot.held.load(Ordering::Acquire);
    // SAFETY: the slot holds `port`, so it holds the box `retain_held` gave it, and the
    // header's contract keeps the port from being released while its render runs.
    unsafe { held.cast_const().as_ref() }
}

/// `rdx_viewer_audio_render` of the header: the device's real-time callback. It takes no
/// lock, allocates and frees nothing and never waits (`crate::audio::Output`).
///
/// # Safety
///
/// `out` is null or points to `frames * 2` writable floats, and `session` is a port that is
/// not released while the call runs.
#[no_mangle]
pub unsafe extern "C" fn rdx_viewer_audio_render(
    session: *mut RdxViewerSession,
    out: *mut f32,
    frames: u32,
    output_time_us: i64,
) -> u32 {
    if out.is_null() {
        return 0;
    }
    let samples = frames as usize * RDX_AUDIO_CHANNELS as usize;
    let port = session as usize as u64;
    let rendered = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the caller's contract: `out` points to `frames * 2` writable floats.
        let out = unsafe { std::slice::from_raw_parts_mut(out, samples) };
        match retained(port) {
            Some(held) => held.output().render(out, output_time_us),
            None => out.fill(0.0),
        }
    }));
    if rendered.is_err() {
        // SAFETY: as above; the slice of the call that panicked is gone.
        unsafe { std::slice::from_raw_parts_mut(out, samples) }.fill(0.0);
    }
    frames
}

/// `rdx_viewer_session_release_audio_port` of the header.
///
/// The port's reference is dropped after the registry is unlocked: it can be the session's
/// last, and a session's end must not run under the lock every port shares.
#[no_mangle]
pub extern "C" fn rdx_viewer_session_release_audio_port(session: *mut RdxViewerSession) -> i32 {
    let released = catch_unwind(AssertUnwindSafe(|| {
        let port = session as usize as u64;
        let taken = {
            let _serial = registry();
            let slot = slot_of(port).filter(|slot| slot.port.load(Ordering::Acquire) == port);
            slot.map(|slot| {
                slot.port.store(0, Ordering::Release);
                slot.held.swap(null_mut(), Ordering::AcqRel)
            })
        };
        let Some(held) = taken.filter(|held| !held.is_null()) else {
            return false;
        };
        // SAFETY: the box `retain_held` made with `Box::into_raw`, taken out of its slot once,
        // under the registry's lock.
        drop(unsafe { Box::from_raw(held) });
        true
    }));
    i32::from(!matches!(released, Ok(true)))
}
