//! The session's sound output on Windows: a thread of its own that plays the session's audio
//! port (`include/rdx_audio_output.h`) on the default output device through WASAPI, in
//! shared mode, and follows that device as it comes, goes and changes by the rule of
//! [`crate::window::sound`].
//!
//! The core receives, buffers and decodes the sound, and keeps the playout delay the person
//! chose (Audio delay); this thread only pulls frames from it. WASAPI is pulled, not called
//! back: the thread waits for the stream's event, asks how much of its buffer the device
//! still holds and fills the rest with `rdx_viewer_audio_render`, which takes no lock,
//! allocates nothing and never waits, at the time the first of those frames reaches the
//! device. Every render runs on this thread, so the port, which the thread owns from its start,
//! is given back only once its last render returned and its stream stopped, as the header's
//! order of shutdown asks. The thread takes no lock while it plays; it tells the window of a
//! change of where its output stands through the window's inbox, which the window passes on
//! to the core.
//!
//! The stream is 48 kHz stereo `f32`, the format of every render: the system's mixer converts
//! it to the device's (`AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM`). A computer without an output
//! device, or one whose device refuses to play, keeps its session: the core counts and drops
//! the sound and the popover says there is no output, while the thread waits for the devices'
//! notices and tries again by itself.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use rdx_viewer_core::audio_port::{
    rdx_viewer_audio_render, rdx_viewer_session_release_audio_port, RDX_AUDIO_CHANNELS,
    RDX_AUDIO_SAMPLE_RATE,
};
use rdx_viewer_core::facade::AudioOutputState;
use rdx_viewer_core::frame_sink::{now_us, RdxViewerSession};
use windows::core::{implement, w, Interface, Result, GUID, HRESULT, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_NOT_FOUND, HANDLE, PROPERTYKEY, WAIT_EVENT, WAIT_OBJECT_0,
};
use windows::Win32::Media::Audio::{
    eConsole, eRender, EDataFlow, ERole, IAudioClient, IAudioClient3, IAudioRenderClient,
    IMMDevice, IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl,
    MMDeviceEnumerator, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE,
    WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW, SetEvent,
    WaitForMultipleObjects, WaitForSingleObject,
};

use super::bridge::{Event, Inbox};
use crate::window::sound::{
    output_time_us_at_rate, DeviceFact, DeviceFollow, NextStep, OutputWord, SAMPLE_RATE, STALL_MS,
};

// The stream's format is the core's render format.
const _: () = assert!(SAMPLE_RATE == RDX_AUDIO_SAMPLE_RATE);
const CHANNELS: u16 = 2;
const _: () = assert!(CHANNELS as u32 == RDX_AUDIO_CHANNELS);
/// `WAVE_FORMAT_IEEE_FLOAT` of `mmreg.h`: samples are 32-bit floats.
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
/// `WAVE_FORMAT_EXTENSIBLE` of `mmreg.h`: format is given by `WAVEFORMATEXTENSIBLE::SubFormat`.
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
/// `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT` (`{00000003-0000-0010-8000-00aa00389b71}`).
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
    GUID::from_u128(0x0000_0003_0000_0010_8000_00aa_0038_9b71);
const EXTENSIBLE_CB_SIZE: u16 =
    (std::mem::size_of::<WAVEFORMATEXTENSIBLE>() - std::mem::size_of::<WAVEFORMATEX>()) as u16;
const _: () = assert!(EXTENSIBLE_CB_SIZE == 22);
const BYTES_PER_FRAME: u16 = CHANNELS * 4;
/// Supported mix-format bounds for zero-allocation low-latency `IAudioClient3` rendering.
const MIN_MIX_RATE: u32 = 8_000;
const MAX_MIX_RATE: u32 = 192_000;
const MAX_MIX_CHANNELS: u16 = 8;

/// The stream's buffer, in units of 100 ns: 20 ms, two of the shared engine's usual periods,
/// so a late wake of this thread does not leave the device without sound.
const BUFFER_HNS: i64 = 200_000;
/// What `play`'s wait gives for the stream's event and for the thread's own.
const READY: WAIT_EVENT = WAIT_OBJECT_0;
const WOKEN: WAIT_EVENT = WAIT_EVENT(WAIT_OBJECT_0.0 + 1);

/// The core's word for where the output stands.
pub fn output_state(word: OutputWord) -> AudioOutputState {
    match word {
        OutputWord::Started => AudioOutputState::Started,
        OutputWord::Stopped => AudioOutputState::Stopped,
        OutputWord::Failed => AudioOutputState::Failed,
    }
}

/// Tracks the active WASAPI render endpoint ID used by [`SoundOutput`] so Windows 11 Tier-1
/// OS/APO AEC (`IAcousticEchoCancellationControl::SetEchoCancellationRenderEndpoint`) can bind
/// to the exact render device playing host audio and rebind whenever the render device changes.
#[derive(Default)]
pub struct ActiveRenderEndpoint {
    inner: Mutex<RenderEndpointState>,
}

#[derive(Default)]
struct RenderEndpointState {
    device_id: Option<String>,
    next_id: u64,
    listeners: Vec<(u64, Arc<dyn Fn() + Send + Sync>)>,
}

/// Unregisters a listener from [`ActiveRenderEndpoint`] on drop.
pub struct RenderSubscription {
    tracker: Arc<ActiveRenderEndpoint>,
    token: u64,
}

impl Drop for RenderSubscription {
    fn drop(&mut self) {
        let mut state = self
            .tracker
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.listeners.retain(|(token, _)| *token != self.token);
    }
}

impl ActiveRenderEndpoint {
    pub fn current_id(&self) -> Option<String> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .device_id
            .clone()
    }

    pub fn set(&self, device_id: Option<String>) {
        let listeners = {
            let mut state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if state.device_id == device_id {
                return;
            }
            state.device_id = device_id;
            state
                .listeners
                .iter()
                .map(|(_, cb)| Arc::clone(cb))
                .collect::<Vec<_>>()
        };
        for cb in listeners {
            cb();
        }
    }

    pub fn subscribe(self: &Arc<Self>, wake: Arc<dyn Fn() + Send + Sync>) -> RenderSubscription {
        let mut state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let token = state.next_id;
        state.next_id = state.next_id.wrapping_add(1);
        state.listeners.push((token, wake));
        RenderSubscription {
            tracker: Arc::clone(self),
            token,
        }
    }
}

/// A session's sound output: its thread plays until the output is stopped or dropped, then
/// stops its stream, gives the port back and ends. Neither waits for the thread.
pub struct SoundOutput {
    signals: Arc<Signals>,
    worker: std::thread::JoinHandle<()>,
}

impl SoundOutput {
    /// Plays `port`, a port of `ViewerSession::audio_port` that the output owns from here on,
    /// telling `inbox` of each change and publishing the opened render endpoint ID to
    /// `render_tracker` for Tier-1 Windows 11 OS/APO AEC reference binding.
    pub fn start_with_render_tracker(
        port: u64,
        inbox: Arc<Inbox>,
        render_tracker: Option<Arc<ActiveRenderEndpoint>>,
    ) -> std::io::Result<SoundOutput> {
        let port = HeldPort(port);
        let signals = Arc::new(Signals::new().map_err(std::io::Error::other)?);
        let theirs = Arc::clone(&signals);
        let worker = std::thread::Builder::new()
            .name("rdx-sound".into())
            .spawn(move || run(port, theirs, &inbox, render_tracker.as_deref()))?;
        Ok(SoundOutput { signals, worker })
    }

    pub fn stop(&self) {
        self.signals.stop();
    }

    pub fn is_stopped(&self) -> bool {
        self.worker.is_finished()
    }
}

impl Drop for SoundOutput {
    fn drop(&mut self) {
        self.signals.stop();
    }
}

/// The session's port as the thread holds it: given back once, when the thread ends, after
/// its last render.
struct HeldPort(u64);

impl Drop for HeldPort {
    fn drop(&mut self) {
        // The port is this output's, retained once and given back here once; an answer that
        // it was unknown changes nothing.
        let _ = rdx_viewer_session_release_audio_port(self.0 as usize as *mut RdxViewerSession);
    }
}

/// An event this module made, closed with the last of its holders.
struct OwnedEvent(HANDLE);

// SAFETY: an event handle may be waited on, set and closed from any thread.
unsafe impl Send for OwnedEvent {}
// SAFETY: as above; nothing but the handle's own calls touch it.
unsafe impl Sync for OwnedEvent {}

impl OwnedEvent {
    /// An auto-reset event, not set.
    fn new() -> Result<OwnedEvent> {
        // SAFETY: an unnamed event with default security.
        unsafe { CreateEventW(None, false, false, PCWSTR::null()) }.map(OwnedEvent)
    }
}

impl Drop for OwnedEvent {
    fn drop(&mut self) {
        // SAFETY: the handle this module made, closed once, with nothing waiting on it.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// What the window and the system's device notices tell the thread. Each sets its flag and
/// then the event the thread waits on.
struct Signals {
    wake: OwnedEvent,
    is_stopping: AtomicBool,
    /// The default output changed.
    is_default_changed: AtomicBool,
    /// A device came, went or changed state.
    is_devices_changed: AtomicBool,
}

/// How a wait between two tries ended.
enum Waited {
    Stopping,
    Changed,
    Over,
}

impl Signals {
    fn new() -> Result<Signals> {
        Ok(Signals {
            wake: OwnedEvent::new()?,
            is_stopping: AtomicBool::new(false),
            is_default_changed: AtomicBool::new(false),
            is_devices_changed: AtomicBool::new(false),
        })
    }

    fn raise(&self, flag: &AtomicBool) {
        flag.store(true, Ordering::Release);
        // SAFETY: the event lives as long as these signals. A set that fails leaves the
        // flag, which the thread reads at its next wake.
        let _ = unsafe { SetEvent(self.wake.0) };
    }

    fn stop(&self) {
        self.raise(&self.is_stopping);
    }

    fn is_stopping(&self) -> bool {
        self.is_stopping.load(Ordering::Acquire)
    }

    /// Forgets the notices so far: what they said is what the next open finds.
    fn forget_changes(&self) {
        self.is_default_changed.store(false, Ordering::Release);
        self.is_devices_changed.store(false, Ordering::Release);
    }

    /// Waits for a notice, a stop or `ms`.
    fn wait(&self, ms: u64) -> Waited {
        let timeout = u32::try_from(ms).unwrap_or(u32::MAX);
        // SAFETY: the event lives as long as these signals. A wait that fails is a wait that
        // is over: the next try opens the default output again.
        let _ = unsafe { WaitForSingleObject(self.wake.0, timeout) };
        let is_default = self.is_default_changed.swap(false, Ordering::AcqRel);
        let is_devices = self.is_devices_changed.swap(false, Ordering::AcqRel);
        if self.is_stopping() {
            Waited::Stopping
        } else if is_default || is_devices {
            Waited::Changed
        } else {
            Waited::Over
        }
    }
}

/// The system's notices of the output devices, which arrive on a thread of its own: each sets
/// a flag and wakes the sound thread, and returns at once.
#[implement(IMMNotificationClient)]
struct Notices {
    signals: Arc<Signals>,
}

impl IMMNotificationClient_Impl for Notices_Impl {
    fn OnDeviceStateChanged(&self, _device: &PCWSTR, _state: DEVICE_STATE) -> Result<()> {
        self.signals.raise(&self.signals.is_devices_changed);
        Ok(())
    }

    fn OnDeviceAdded(&self, _device: &PCWSTR) -> Result<()> {
        self.signals.raise(&self.signals.is_devices_changed);
        Ok(())
    }

    fn OnDeviceRemoved(&self, _device: &PCWSTR) -> Result<()> {
        self.signals.raise(&self.signals.is_devices_changed);
        Ok(())
    }

    /// Only the default output for sound that is not a call, the one the thread opens.
    fn OnDefaultDeviceChanged(&self, flow: EDataFlow, role: ERole, _device: &PCWSTR) -> Result<()> {
        if flow == eRender && role == eConsole {
            self.signals.raise(&self.signals.is_default_changed);
        }
        Ok(())
    }

    fn OnPropertyValueChanged(&self, _device: &PCWSTR, _key: &PROPERTYKEY) -> Result<()> {
        Ok(())
    }
}

/// COM on the sound thread, for its own objects alone, uninitialised as the thread ends.
struct Com;

impl Com {
    fn init() -> Option<Com> {
        // SAFETY: this thread's own COM, which no other code on it uses.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .is_ok()
            .then_some(Com)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        // SAFETY: balances the initialisation above, after every object of it was let go.
        unsafe { CoUninitialize() };
    }
}

/// The multimedia class of this thread, which the system schedules ahead of ordinary work so
/// that the device is not left waiting. A thread the system did not raise plays all the same.
struct Mmcss(HANDLE);

impl Mmcss {
    fn raise() -> Option<Mmcss> {
        let mut index = 0;
        // SAFETY: this thread's own class, with a task name of the system's list.
        unsafe { AvSetMmThreadCharacteristicsW(w!("Audio"), &mut index) }
            .ok()
            .map(Mmcss)
    }
}

impl Drop for Mmcss {
    fn drop(&mut self) {
        // SAFETY: the handle the raise gave this thread, reverted once on it.
        let _ = unsafe { AvRevertMmThreadCharacteristics(self.0) };
    }
}

/// The thread. Its locals go before `port`, so the port is given back after the stream
/// stopped and COM was let go.
fn run(
    port: HeldPort,
    signals: Arc<Signals>,
    inbox: &Inbox,
    render_tracker: Option<&ActiveRenderEndpoint>,
) {
    let tell_failed = || inbox.push(Event::SoundOutput(OutputWord::Failed));
    let Some(_com) = Com::init() else {
        return tell_failed();
    };
    // SAFETY: the system's device enumerator, made on this thread's COM.
    let made: Result<IMMDeviceEnumerator> =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) };
    let Ok(devices) = made else {
        return tell_failed();
    };
    let notices: IMMNotificationClient = Notices {
        signals: Arc::clone(&signals),
    }
    .into();
    // Without notices the thread still finds a device by trying again by itself.
    // SAFETY: the notice object lives until it is unregistered below.
    let is_listening = unsafe { devices.RegisterEndpointNotificationCallback(&notices) }.is_ok();
    let _mmcss = Mmcss::raise();
    follow(port.0, &devices, &signals, inbox, render_tracker);
    if let Some(tracker) = render_tracker {
        tracker.set(None);
    }
    if is_listening {
        // SAFETY: the object registered above.
        let _ = unsafe { devices.UnregisterEndpointNotificationCallback(&notices) };
    }
}

/// Opens the default output, plays it and follows the devices until the output is stopped.
fn follow(
    port: u64,
    devices: &IMMDeviceEnumerator,
    signals: &Signals,
    inbox: &Inbox,
    render_tracker: Option<&ActiveRenderEndpoint>,
) {
    let mut rule = DeviceFollow::default();
    let mut stream: Option<Stream> = None;
    let mut next = NextStep::Open;
    while !signals.is_stopping() {
        let fact = match next {
            NextStep::Open => {
                drop(stream.take());
                if let Some(tracker) = render_tracker {
                    tracker.set(None);
                }
                signals.forget_changes();
                match Stream::open(devices, port) {
                    Ok(opened) => {
                        if let Some(tracker) = render_tracker {
                            tracker.set(opened.device_id.clone());
                        }
                        stream = Some(opened);
                        DeviceFact::Opened
                    }
                    Err(fact) => fact,
                }
            }
            NextStep::Play => {
                let started = Instant::now();
                match stream.as_mut().map(|stream| stream.play(port, signals)) {
                    Some(Played::Stopping) => return,
                    Some(Played::DefaultChanged) => DeviceFact::Changed,
                    Some(Played::Lost) | None => DeviceFact::Lost {
                        played_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    },
                }
            }
            NextStep::Wait { ms } => {
                drop(stream.take());
                if let Some(tracker) = render_tracker {
                    tracker.set(None);
                }
                match signals.wait(ms) {
                    Waited::Stopping => return,
                    Waited::Changed => DeviceFact::Changed,
                    Waited::Over => DeviceFact::WaitOver,
                }
            }
        };
        let (word, step) = rule.on(fact);
        if let Some(word) = word {
            inbox.push(Event::SoundOutput(word));
        }
        next = step;
    }
}

/// How playing ended.
enum Played {
    Stopping,
    DefaultChanged,
    /// The device was removed, failed, or asked for nothing for [`STALL_MS`].
    Lost,
}

/// Validated 32-bit IEEE float shared-mode mix format of the active WASAPI stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MixFormat {
    sample_rate: u32,
    channels: u16,
}

impl MixFormat {
    const NATIVE: Self = Self {
        sample_rate: SAMPLE_RATE,
        channels: CHANNELS,
    };

    fn is_direct(&self) -> bool {
        self.sample_rate == SAMPLE_RATE && self.channels == CHANNELS
    }
}

/// Zero-allocation streaming converter from the core's 48 kHz stereo `f32` render format to any
/// supported 32-bit float shared-mode mix format (e.g., 44.1 kHz, 96 kHz, mono, 5.1/7.1 headsets),
/// letting `IAudioClient3::InitializeSharedAudioStream` stay in low-latency mode without falling
/// back to 20 ms `IAudioClient`.
struct OutputAdapter {
    mix: MixFormat,
    /// Step in 48 kHz source frames per device output frame.
    step: f64,
    /// Fractional offset into `input` relative to frame index 1 (index 0 is 1-frame lookbehind
    /// for 4-tap cubic Hermite interpolation).
    phase: f64,
    /// Interleaved 48 kHz stereo `f32` scratch/history buffer (`[L, R, ...]`).
    input: Vec<f32>,
}

impl OutputAdapter {
    fn new(mix: MixFormat, max_device_frames: u32) -> Self {
        let step = f64::from(SAMPLE_RATE) / f64::from(mix.sample_rate.max(1));
        let max_src_frames = if mix.is_direct() {
            0
        } else {
            ((f64::from(max_device_frames) * step).ceil() as usize).saturating_add(8)
        };
        let mut input = Vec::with_capacity(max_src_frames * usize::from(CHANNELS));
        if mix.sample_rate != SAMPLE_RATE {
            // Seed 1 lookbehind frame + 1 initial frame of silence so cubic interpolation always
            // has valid taps [idx-1, idx, idx+1, idx+2] from the first output frame.
            input.resize(4, 0.0);
        }
        Self {
            mix,
            step,
            phase: 0.0,
            input,
        }
    }

    /// Writes `out_frames` device-format frames into `dst`, pulling 48 kHz stereo frames via
    /// `render(buf, frames)` when needed.
    fn render_into(
        &mut self,
        dst: &mut [f32],
        out_frames: usize,
        mut render: impl FnMut(&mut [f32], u32),
    ) {
        if out_frames == 0 {
            return;
        }
        let ch = usize::from(self.mix.channels);
        debug_assert!(dst.len() >= out_frames * ch);
        if self.mix.sample_rate == SAMPLE_RATE {
            let needed = out_frames * usize::from(CHANNELS);
            if self.input.len() < needed {
                self.input.resize(needed, 0.0);
            }
            render(&mut self.input[..needed], out_frames as u32);
            map_channels(&self.input[..needed], dst, out_frames, ch);
            return;
        }

        // Cubic Hermite needs sample indices [base, base+1, base+2, base+3] where base = floor(pos).
        // At low output rates (<12 kHz, step > 4.0), `consume` exceeds `floor(end_pos) + 4`, so
        // pull at least `consume + 1` frames to preserve the lookbehind tap for the next block.
        let end_pos = self.phase + ((out_frames - 1) as f64) * self.step;
        let next_phase = self.phase + (out_frames as f64) * self.step;
        let consume = next_phase.floor() as usize;
        let need_frames =
            ((end_pos.floor() as usize).saturating_add(4)).max(consume.saturating_add(1));
        let have_frames = self.input.len() / 2;
        if have_frames < need_frames {
            let add_frames = need_frames - have_frames;
            let old_len = self.input.len();
            self.input.resize(old_len + add_frames * 2, 0.0);
            render(&mut self.input[old_len..], add_frames as u32);
        }

        let src = &self.input;
        for frame in 0..out_frames {
            let pos = self.phase + (frame as f64) * self.step;
            let base = pos.floor() as usize;
            let t = (pos - base as f64) as f32;
            let i0 = base * 2;
            let i1 = i0 + 2;
            let i2 = i0 + 4;
            let i3 = i0 + 6;
            let left = cubic_hermite(src[i0], src[i1], src[i2], src[i3], t).clamp(-1.0, 1.0);
            let right = cubic_hermite(src[i0 + 1], src[i1 + 1], src[i2 + 1], src[i3 + 1], t)
                .clamp(-1.0, 1.0);
            write_frame(dst, frame, ch, left, right);
        }

        self.phase = next_phase;
        if consume > 0 {
            let drop_floats = consume * 2;
            let remain = self.input.len().saturating_sub(drop_floats);
            if remain > 0 {
                self.input.copy_within(drop_floats.., 0);
            }
            self.input.truncate(remain);
            self.phase -= consume as f64;
        }
    }
}

#[inline]
fn cubic_hermite(y0: f32, y1: f32, y2: f32, y3: f32, t: f32) -> f32 {
    let c0 = y1;
    let c1 = 0.5 * (y2 - y0);
    let c2 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
    let c3 = 0.5 * (y3 - y0) + 1.5 * (y1 - y2);
    ((c3 * t + c2) * t + c1) * t + c0
}

#[inline]
fn write_frame(dst: &mut [f32], frame: usize, channels: usize, left: f32, right: f32) {
    let base = frame * channels;
    if channels == 1 {
        dst[base] = 0.5 * (left + right);
    } else {
        dst[base] = left;
        dst[base + 1] = right;
        for extra in 2..channels {
            dst[base + extra] = 0.0;
        }
    }
}

fn map_channels(src_stereo: &[f32], dst: &mut [f32], frames: usize, channels: usize) {
    for frame in 0..frames {
        let s = frame * 2;
        write_frame(dst, frame, channels, src_stereo[s], src_stereo[s + 1]);
    }
}

/// One started stream on the default output.
struct Stream {
    client: IAudioClient,
    render: IAudioRenderClient,
    /// Endpoint ID of the opened render device, published to [`ActiveRenderEndpoint`] for Tier-1
    /// Windows 11 OS/APO AEC.
    device_id: Option<String>,
    /// The stream's buffer, in device frames.
    frames: u32,
    /// The stream's latency, in units of 100 ns; 0 where the device does not say.
    latency_hns: i64,
    /// Resampler / channel mapper for `IAudioClient3` non-48 kHz or multichannel endpoints.
    adapter: OutputAdapter,
    /// Set by the system when the device can take more.
    ready: OwnedEvent,
}

/// Where the device is not there, or refused.
fn unopened(error: &windows::core::Error) -> DeviceFact {
    const NOT_FOUND: HRESULT = HRESULT::from_win32(ERROR_NOT_FOUND.0);
    if error.code() == NOT_FOUND {
        DeviceFact::NoDevice
    } else {
        DeviceFact::Refused
    }
}

/// COM task-allocated memory owned by this module, freed on drop.
struct CoTaskMem<T>(*mut T);

impl<T> Drop for CoTaskMem<T> {
    fn drop(&mut self) {
        // SAFETY: pointer allocated by COM (`GetMixFormat`), freed once.
        unsafe { CoTaskMemFree(Some(self.0.cast())) };
    }
}

/// Extracts `MixFormat` when `format` is a supported 32-bit IEEE float format (1..=8 channels,
/// 8..=192 kHz), including 44.1 kHz and multichannel spatial/surround headsets.
///
/// # Safety
/// `format` must point to a valid `WAVEFORMATEX` (and, when `wFormatTag == WAVE_FORMAT_EXTENSIBLE`
/// with `cbSize >= 22`, a valid `WAVEFORMATEXTENSIBLE`).
unsafe fn supported_float_mix_format(format: *const WAVEFORMATEX) -> Option<MixFormat> {
    if format.is_null() {
        return None;
    }
    // SAFETY: caller guarantees `format` points to a readable `WAVEFORMATEX`.
    let base = unsafe { std::ptr::read_unaligned(format) };
    let channels = base.nChannels;
    let sample_rate = base.nSamplesPerSec;
    let bits_per_sample = base.wBitsPerSample;
    let block_align = base.nBlockAlign;
    let format_tag = base.wFormatTag;
    let cb_size = base.cbSize;
    if channels == 0
        || channels > MAX_MIX_CHANNELS
        || !(MIN_MIX_RATE..=MAX_MIX_RATE).contains(&sample_rate)
        || bits_per_sample != 32
        || block_align != channels.saturating_mul(4)
    {
        return None;
    }
    let is_float = match format_tag {
        WAVE_FORMAT_IEEE_FLOAT => true,
        WAVE_FORMAT_EXTENSIBLE if cb_size >= EXTENSIBLE_CB_SIZE => {
            // SAFETY: `wFormatTag == WAVE_FORMAT_EXTENSIBLE` and `cbSize >= 22`, so WASAPI
            // allocated a full `WAVEFORMATEXTENSIBLE`.
            let ext = unsafe { std::ptr::read_unaligned(format.cast::<WAVEFORMATEXTENSIBLE>()) };
            let sub_format = ext.SubFormat;
            // SAFETY: for PCM/float extensible formats `Samples` holds `wValidBitsPerSample`.
            let valid_bits = unsafe { ext.Samples.wValidBitsPerSample };
            sub_format == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT && (valid_bits == 0 || valid_bits == 32)
        }
        _ => false,
    };
    is_float.then_some(MixFormat {
        sample_rate,
        channels,
    })
}

/// Tries to activate and initialize a low-latency shared-mode `IAudioClient` via `IAudioClient3`
/// at the engine's minimum period using the endpoint's native 32-bit float mix format (supporting
/// 48 kHz, 44.1 kHz, high-rate, mono, stereo, and multichannel headsets).
/// Returns `None` (dropping the tried client) so the fallback activates a clean `IAudioClient`.
fn try_initialize_low_latency(device: &IMMDevice) -> Option<(IAudioClient, MixFormat)> {
    // SAFETY: activates the device's audio client, which comes back owned.
    let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }.ok()?;
    let client3 = client.cast::<IAudioClient3>().ok()?;
    // SAFETY: queries the device's mix format; freed by `CoTaskMem` on every path.
    let mix_ptr = unsafe { client3.GetMixFormat() }.ok()?;
    let mix_mem = CoTaskMem(mix_ptr);
    // SAFETY: `mix_mem.0` is the `WAVEFORMATEX` (or `WAVEFORMATEXTENSIBLE`) returned by WASAPI.
    let mix = unsafe { supported_float_mix_format(mix_mem.0) }?;
    let (mut default_period, mut fundamental_period, mut min_period, mut max_period) =
        (0u32, 0u32, 0u32, 0u32);
    // SAFETY: `mix_mem.0` lives for the call and all out pointers are valid stack locals.
    if unsafe {
        client3.GetSharedModeEnginePeriod(
            mix_mem.0,
            &mut default_period,
            &mut fundamental_period,
            &mut min_period,
            &mut max_period,
        )
    }
    .is_err()
        || min_period == 0
    {
        return None;
    }
    // SAFETY: `mix_mem.0` lives for the call; `min_period` is the engine's minimum supported period
    // for that mix format.
    unsafe {
        client3.InitializeSharedAudioStream(
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            min_period,
            mix_mem.0,
            None,
        )
    }
    .ok()?;
    Some((client, mix))
}

impl Stream {
    /// The default output, opened, filled once and started; `NoDevice` or `Refused` when it
    /// cannot be.
    fn open(devices: &IMMDeviceEnumerator, port: u64) -> std::result::Result<Stream, DeviceFact> {
        // SAFETY: the enumerator's own call; the device comes back owned.
        let device = unsafe { devices.GetDefaultAudioEndpoint(eRender, eConsole) }
            .map_err(|error| unopened(&error))?;
        let device_id = unsafe { device.GetId() }.ok().and_then(|pwstr| {
            let _mem = CoTaskMem(pwstr.0);
            // SAFETY: `GetId` returns a NUL-terminated UTF-16 COM task string valid until freed.
            unsafe { pwstr.to_string() }.ok()
        });
        let refused = |_| DeviceFact::Refused;
        // Made before the client, so that on every path the client, dropped first, never
        // outlives the event it was given.
        let ready = OwnedEvent::new().map_err(refused)?;
        let (client, mix) = match try_initialize_low_latency(&device) {
            Some(opened) => opened,
            None => {
                // Activate a fresh client rather than reusing one whose InitializeSharedAudioStream
                // failed, which WASAPI may leave partially initialized.
                // SAFETY: activates the device's audio client, which comes back owned.
                let client: IAudioClient =
                    unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(refused)?;
                let format = WAVEFORMATEX {
                    wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
                    nChannels: CHANNELS,
                    nSamplesPerSec: SAMPLE_RATE,
                    nAvgBytesPerSec: SAMPLE_RATE * u32::from(BYTES_PER_FRAME),
                    nBlockAlign: BYTES_PER_FRAME,
                    wBitsPerSample: 32,
                    cbSize: 0,
                };
                let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
                // SAFETY: a format that lives for the call; shared mode takes the engine's period.
                unsafe {
                    client.Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        flags,
                        BUFFER_HNS,
                        0,
                        &format,
                        None,
                    )
                }
                .map_err(refused)?;
                (client, MixFormat::NATIVE)
            }
        };
        // SAFETY: the event outlives the client: on a failure below the client, made after
        // it, drops first, and the stream drops its client first.
        unsafe { client.SetEventHandle(ready.0) }.map_err(refused)?;
        // SAFETY: plain queries of the initialised client.
        let frames = unsafe { client.GetBufferSize() }.map_err(refused)?;
        // A latency the device does not say adds nothing, as on macOS.
        // SAFETY: as above.
        let latency_hns = unsafe { client.GetStreamLatency() }.unwrap_or(0);
        // SAFETY: the client's render service, which comes back owned.
        let render: IAudioRenderClient = unsafe { client.GetService() }.map_err(refused)?;
        let adapter = OutputAdapter::new(mix, frames);
        let mut stream = Stream {
            client,
            render,
            device_id,
            frames,
            latency_hns,
            adapter,
            ready,
        };
        // The device starts with sound in its buffer, not an empty one.
        stream.fill(port).map_err(refused)?;
        // SAFETY: starts the initialised client.
        unsafe { stream.client.Start() }.map_err(refused)?;
        Ok(stream)
    }

    /// Fills what the device can take until a stop, a change of the default output or a
    /// device that stopped.
    fn play(&mut self, port: u64, signals: &Signals) -> Played {
        let handles = [self.ready.0, signals.wake.0];
        loop {
            // SAFETY: both events live for the call.
            let waited = unsafe { WaitForMultipleObjects(&handles, false, STALL_MS) };
            if signals.is_stopping() {
                return Played::Stopping;
            }
            if signals.is_default_changed.swap(false, Ordering::AcqRel) {
                return Played::DefaultChanged;
            }
            match waited {
                READY => {
                    if self.fill(port).is_err() {
                        return Played::Lost;
                    }
                }
                // A notice of another device wakes the thread with nothing to do.
                WOKEN => {}
                // The device asked for nothing for STALL_MS, or the wait failed.
                _ => return Played::Lost,
            }
        }
    }

    /// Renders as many frames as the device can take now.
    fn fill(&mut self, port: u64) -> Result<()> {
        // SAFETY: plain queries of the started client.
        let queued = unsafe { self.client.GetCurrentPadding() }?;
        let free = self.frames.saturating_sub(queued);
        if free == 0 {
            return Ok(());
        }
        let at = output_time_us_at_rate(
            now_us(),
            queued,
            self.adapter.mix.sample_rate,
            self.latency_hns,
        );
        // SAFETY: `free` frames of the stream's format, which the device does not hold.
        let data = unsafe { self.render.GetBuffer(free) }?;
        if self.adapter.mix.is_direct() {
            // Fast path: 48 kHz stereo float renders directly into WASAPI's buffer.
            // SAFETY: the buffer holds `free` frames of two floats; the port is this thread's
            // and is given back only after the thread's last render.
            unsafe {
                rdx_viewer_audio_render(
                    port as usize as *mut RdxViewerSession,
                    data.cast::<f32>(),
                    free,
                    at,
                )
            };
        } else {
            let out_len = (free as usize) * usize::from(self.adapter.mix.channels);
            // SAFETY: WASAPI handed us `free` writable frames of `mix.channels` 32-bit floats.
            let dst = unsafe { std::slice::from_raw_parts_mut(data.cast::<f32>(), out_len) };
            self.adapter
                .render_into(dst, free as usize, |src_buf, src_frames| {
                    // SAFETY: `src_buf` holds `src_frames` stereo `f32` frames; `port` is live on
                    // this thread.
                    unsafe {
                        rdx_viewer_audio_render(
                            port as usize as *mut RdxViewerSession,
                            src_buf.as_mut_ptr(),
                            src_frames,
                            at,
                        )
                    };
                });
        }
        // SAFETY: gives back the frames taken above, all of them written.
        unsafe { self.render.ReleaseBuffer(free, 0) }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // A client that will not stop is released all the same, and nothing renders into it
        // any more: every render is this thread's.
        // SAFETY: stops the client this stream started.
        let _ = unsafe { self.client.Stop() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Media::Audio::WAVEFORMATEXTENSIBLE_0;

    #[test]
    fn supports_44100_and_multichannel_float_mix_formats() {
        let stereo_44k = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
            nChannels: 2,
            nSamplesPerSec: 44_100,
            nAvgBytesPerSec: 44_100 * 8,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        assert_eq!(
            unsafe { supported_float_mix_format(&stereo_44k) },
            Some(MixFormat {
                sample_rate: 44_100,
                channels: 2
            })
        );

        let surround_48k = WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_EXTENSIBLE,
                nChannels: 6,
                nSamplesPerSec: 48_000,
                nAvgBytesPerSec: 48_000 * 24,
                nBlockAlign: 24,
                wBitsPerSample: 32,
                cbSize: EXTENSIBLE_CB_SIZE,
            },
            Samples: WAVEFORMATEXTENSIBLE_0 {
                wValidBitsPerSample: 32,
            },
            dwChannelMask: 0,
            SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
        };
        assert_eq!(
            unsafe { supported_float_mix_format(&surround_48k.Format) },
            Some(MixFormat {
                sample_rate: 48_000,
                channels: 6
            })
        );

        let pcm16 = WAVEFORMATEX {
            wFormatTag: 1,
            nChannels: 2,
            nSamplesPerSec: 48_000,
            nAvgBytesPerSec: 48_000 * 4,
            nBlockAlign: 4,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        assert_eq!(unsafe { supported_float_mix_format(&pcm16) }, None);
    }

    #[test]
    fn adapter_resamples_48k_to_44100_and_maps_multichannel_without_distortion() {
        let mix = MixFormat {
            sample_rate: 44_100,
            channels: 6,
        };
        let mut adapter = OutputAdapter::new(mix, 441);
        let mut out = vec![0.0f32; 441 * 6];
        let mut produced_src = 0usize;
        // Generate a continuous 480 Hz sine wave on L and -480 Hz (inverted) on R.
        let freq = 480.0f64;
        adapter.render_into(&mut out, 441, |buf, frames| {
            for i in 0..frames as usize {
                let t = (produced_src + i) as f64 / f64::from(SAMPLE_RATE);
                let s = (2.0 * std::f64::consts::PI * freq * t).sin() as f32;
                buf[i * 2] = s;
                buf[i * 2 + 1] = -s;
            }
            produced_src += frames as usize;
        });
        // Skip first 4 startup frames (lookbehind warmup), then verify FL == -FR and silent
        // surround channels across the 10 ms block.
        let mut max_err = 0.0f32;
        for f in 4..441 {
            let base = f * 6;
            let fl = out[base];
            let fr = out[base + 1];
            max_err = max_err.max((fl + fr).abs());
            assert_eq!(&out[base + 2..base + 6], &[0.0, 0.0, 0.0, 0.0]);
        }
        assert!(max_err < 1e-4, "stereo symmetry error too high: {max_err}");

        // Verify sub-12 kHz downsampling (8 kHz, step = 6.0 > 4.0) preserves phase continuity
        // across consecutive blocks without dropping source frames or losing the lookbehind tap.
        let low_mix = MixFormat {
            sample_rate: 8_000,
            channels: 2,
        };
        let mut low = OutputAdapter::new(low_mix, 80);
        let mut produced_low = 0usize;
        let low_freq = 400.0f64;
        let mut combined = Vec::with_capacity(160 * 2);
        let mut block = vec![0.0f32; 80 * 2];
        for _ in 0..2 {
            low.render_into(&mut block, 80, |buf, frames| {
                for i in 0..frames as usize {
                    let t = (produced_low + i) as f64 / f64::from(SAMPLE_RATE);
                    let s = (2.0 * std::f64::consts::PI * low_freq * t).sin() as f32;
                    buf[i * 2] = s;
                    buf[i * 2 + 1] = s;
                }
                produced_low += frames as usize;
            });
            combined.extend_from_slice(&block);
        }
        // Output frame `f` samples source index `6*f - 1` (since `input` is seeded with 2 initial
        // frames, frame 0 at pos 0 reads y1 = index 1; after warmup, sample `f` at 8 kHz matches
        // sin(2*pi*400*(6*f - 1)/48000)). Verify continuity across the block boundary (f = 78..83).
        let mut max_phase_err = 0.0f32;
        for f in 4..160 {
            let expected_t = (f * 6 - 1) as f64 / f64::from(SAMPLE_RATE);
            let expected = (2.0 * std::f64::consts::PI * low_freq * expected_t).sin() as f32;
            max_phase_err = max_phase_err.max((combined[f * 2] - expected).abs());
        }
        assert!(
            max_phase_err < 1e-3,
            "8 kHz resampler dropped frames or lost phase across block boundary: {max_phase_err}"
        );
    }
}
