//! Viewer-to-host microphone capture on Windows: a dedicated MMCSS (`"Pro Audio"` / `"Capture"`)
//! WASAPI capture thread with two-tier acoustic echo cancellation (Tier 1: Windows 11 OS/APO AEC
//! bound to `sound.rs`'s live render endpoint; Tier 2: pure-Rust software AEC fallback inside
//! `rdx-viewer-core` whenever OS APO AEC is unavailable or inactive).
//!
//! Captured 48 kHz mono `f32` PCM crosses ONLY `rdx_viewer_audio_capture` (lock-free SPSC) and
//! is never logged or written to disk. The retained `mic_port_handle` is released strictly after
//! `IAudioClient::Stop` and stream drop, guaranteeing zero use-after-release.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use rdx_app_chrome::model::MicInputDevice;
use rdx_viewer_core::facade::MicInputError;
use rdx_viewer_core::frame_sink::{now_us, RdxViewerSession};
use rdx_viewer_core::mic_port::{
    rdx_viewer_audio_capture, rdx_viewer_session_release_audio_input_port,
    RDX_AUDIO_INPUT_CHANNELS, RDX_AUDIO_INPUT_SAMPLE_RATE,
};
use windows::core::{implement, w, Interface, Result, BOOL, GUID, HSTRING, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, PROPERTYKEY, RPC_E_CHANGED_MODE, WAIT_EVENT, WAIT_OBJECT_0,
};
use windows::Win32::Media::Audio::{
    eCapture, eCommunications, eConsole, AudioCategory_Communications, AudioClientProperties,
    EDataFlow, ERole, IAcousticEchoCancellationControl, IAudioCaptureClient, IAudioClient,
    IAudioClient2, IAudioEffectsManager, IMMDevice, IMMDeviceEnumerator, IMMNotificationClient,
    IMMNotificationClient_Impl, MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
    AUDCLNT_STREAMOPTIONS_NONE, AUDIO_EFFECT, AUDIO_EFFECT_STATE_ON, DEVICE_STATE,
    DEVICE_STATE_ACTIVE, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW, SetEvent,
    WaitForMultipleObjects,
};

use super::bridge::{debug_line, Event, Inbox};
use super::sound::ActiveRenderEndpoint;
use crate::window::mic::{
    classify_capture_hresult, drain_wasapi_packets, is_aec_effect_on, map_capture_devices,
    select_aec_tier, AecDecision, AecProbe, CaptureAdapter, CaptureError, CaptureMixFormat,
    CaptureSampleEncoding, DrainOutcome, RawCaptureDevice, SilentDenyDetector, WasapiCaptureClient,
    WasapiPacket, AEC_EFFECT_GUID_U128, MIC_CHANNELS, MIC_SAMPLE_RATE,
};

const _: () = assert!(MIC_SAMPLE_RATE == RDX_AUDIO_INPUT_SAMPLE_RATE);
const _: () = assert!(MIC_CHANNELS as u32 == RDX_AUDIO_INPUT_CHANNELS);

const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const KSDATAFORMAT_SUBTYPE_PCM: GUID = GUID::from_u128(0x0000_0001_0000_0010_8000_00aa_0038_9b71);
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
    GUID::from_u128(0x0000_0003_0000_0010_8000_00aa_0038_9b71);
const EXTENSIBLE_CB_SIZE: u16 =
    (std::mem::size_of::<WAVEFORMATEXTENSIBLE>() - std::mem::size_of::<WAVEFORMATEX>()) as u16;
const _: () = assert!(EXTENSIBLE_CB_SIZE == 22);

/// `PKEY_Device_FriendlyName` (`{a45c254e-df1c-4efd-8020-67d146a850e0}`, pid 14), defined inline
/// so we do not add new Win32 crate features to `Cargo.toml`.
const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};
/// Compile-time check that our portable `AEC_EFFECT_GUID_U128` matches the standard Win11 GUID.
const AUDIO_EFFECT_TYPE_ACOUSTIC_ECHO_CANCELLATION: GUID = GUID::from_u128(AEC_EFFECT_GUID_U128);
const _: () =
    assert!(AUDIO_EFFECT_TYPE_ACOUSTIC_ECHO_CANCELLATION.to_u128() == AEC_EFFECT_GUID_U128);

/// Shared-mode capture buffer duration: 40 ms (in 100 ns units) gives plenty of headroom under
/// scheduling jitter while event-driven wakes still deliver every engine period (10 ms).
const CAPTURE_BUFFER_HNS: i64 = 400_000;
/// If the capture endpoint stops firing events for 3 s, treat it as lost / interrupted.
const CAPTURE_STALL_MS: u32 = 3_000;
const READY: WAIT_EVENT = WAIT_OBJECT_0;
const WOKEN: WAIT_EVENT = WAIT_EVENT(WAIT_OBJECT_0.0 + 1);

/// Active WASAPI microphone capture handle. Dropping or calling [`Self::stop`] signals the worker
/// thread non-blockingly; the thread stops its `IAudioClient` and releases the retained C port.
pub struct MicCapture {
    signals: Arc<Signals>,
    worker: std::thread::JoinHandle<()>,
}

impl MicCapture {
    /// Starts microphone capture into `port` (retained from `ViewerSession::mic_port_handle` or
    /// `GuestSession::mic_port_handle`), tagging worker events with `generation`. On spawn failure
    /// the port is released immediately.
    pub fn start(
        generation: u64,
        port: u64,
        selected_device_id: Option<String>,
        render_tracker: Arc<ActiveRenderEndpoint>,
        inbox: Arc<Inbox>,
    ) -> std::io::Result<Self> {
        let port = HeldMicPort(port);
        let signals = Arc::new(Signals::new().map_err(std::io::Error::other)?);
        let theirs = Arc::clone(&signals);
        let worker = std::thread::Builder::new()
            .name("rdx-mic".into())
            .spawn(move || {
                run(
                    generation,
                    port,
                    selected_device_id,
                    render_tracker,
                    theirs,
                    &inbox,
                )
            })?;
        Ok(Self { signals, worker })
    }

    pub fn stop(&self) {
        self.signals.stop();
    }

    pub fn is_stopped(&self) -> bool {
        self.worker.is_finished()
    }
}

impl Drop for MicCapture {
    fn drop(&mut self) {
        self.signals.stop();
    }
}

/// Enumerates active Windows capture endpoints for the Microphone popover. Safe to run on a
/// background thread or an STA/MTA thread.
pub fn enumerate_capture_devices() -> Vec<MicInputDevice> {
    let _com = ComGuard::init();
    // SAFETY: creates the system device enumerator in the thread's COM apartment.
    let Ok(enumerator): Result<IMMDeviceEnumerator> =
        (unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) })
    else {
        return Vec::new();
    };
    enumerate_with(&enumerator)
}

fn enumerate_with(enumerator: &IMMDeviceEnumerator) -> Vec<MicInputDevice> {
    let default_id = unsafe { enumerator.GetDefaultAudioEndpoint(eCapture, eCommunications) }
        .or_else(|_| unsafe { enumerator.GetDefaultAudioEndpoint(eCapture, eConsole) })
        .ok()
        .and_then(|dev| device_id(&dev));

    // SAFETY: enumerates active capture endpoints.
    let Ok(collection) = (unsafe { enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE) })
    else {
        return Vec::new();
    };
    let count = unsafe { collection.GetCount() }.unwrap_or(0);
    let mut raw = Vec::with_capacity(count as usize);
    for idx in 0..count {
        let Ok(dev) = (unsafe { collection.Item(idx) }) else {
            continue;
        };
        let Some(id) = device_id(&dev) else {
            continue;
        };
        let Some(friendly_name) = device_friendly_name(&dev) else {
            continue;
        };
        let is_default = default_id.as_deref() == Some(id.as_str());
        raw.push(RawCaptureDevice {
            id,
            friendly_name,
            is_default,
        });
    }
    map_capture_devices(raw)
}

fn device_id(device: &IMMDevice) -> Option<String> {
    // SAFETY: `GetId` allocates a COM task string freed by `CoTaskMem` below.
    let pwstr = unsafe { device.GetId() }.ok()?;
    let _mem = CoTaskMem(pwstr.0);
    // SAFETY: `pwstr` is a valid NUL-terminated UTF-16 string until `_mem` drops.
    unsafe { pwstr.to_string() }.ok()
}

fn device_friendly_name(device: &IMMDevice) -> Option<String> {
    // SAFETY: opens the read-only property store for this capture endpoint.
    let store = unsafe { device.OpenPropertyStore(STGM_READ) }.ok()?;
    // SAFETY: `PKEY_DEVICE_FRIENDLY_NAME` is valid for the duration of the call.
    let value = unsafe { store.GetValue(&PKEY_DEVICE_FRIENDLY_NAME) }.ok()?;
    if value.is_empty() {
        return None;
    }
    windows::core::BSTR::try_from(&value)
        .ok()
        .map(|s| s.to_string())
}

/// Retained C audio input port, released strictly after the capture stream and COM objects drop.
struct HeldMicPort(u64);

impl Drop for HeldMicPort {
    fn drop(&mut self) {
        let _ =
            rdx_viewer_session_release_audio_input_port(self.0 as usize as *mut RdxViewerSession);
    }
}

struct OwnedEvent(HANDLE);

// SAFETY: Win32 event handles can be waited on, signaled, and closed from any thread.
unsafe impl Send for OwnedEvent {}
// SAFETY: Win32 event handle operations are thread-safe.
unsafe impl Sync for OwnedEvent {}

impl OwnedEvent {
    fn new() -> Result<Self> {
        // SAFETY: unnamed auto-reset event with default security attributes.
        unsafe { CreateEventW(None, false, false, PCWSTR::null()) }.map(Self)
    }
}

impl Drop for OwnedEvent {
    fn drop(&mut self) {
        // SAFETY: handle created by `OwnedEvent::new`, closed once after all waits return.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

struct CoTaskMem<T>(*mut T);

impl<T> Drop for CoTaskMem<T> {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: COM task memory returned by WASAPI / MMDevice, freed once.
            unsafe { CoTaskMemFree(Some(self.0.cast())) };
        }
    }
}

struct ComGuard(bool);

impl ComGuard {
    fn init() -> Option<Self> {
        // SAFETY: initializes COM MTA on this thread; tolerates already-initialized STA/MTA.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Some(Self(true))
        } else if hr == RPC_E_CHANGED_MODE {
            Some(Self(false))
        } else {
            None
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: balances the matching `CoInitializeEx` on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

struct Mmcss(HANDLE);

impl Mmcss {
    fn raise() -> Option<Self> {
        let mut index = 0u32;
        // SAFETY: registers this thread with MMCSS Pro Audio (falling back to Capture).
        unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut index) }
            .or_else(|_| unsafe { AvSetMmThreadCharacteristicsW(w!("Capture"), &mut index) })
            .ok()
            .map(Self)
    }
}

impl Drop for Mmcss {
    fn drop(&mut self) {
        // SAFETY: reverts the MMCSS handle obtained on this thread.
        let _ = unsafe { AvRevertMmThreadCharacteristics(self.0) };
    }
}

struct Signals {
    wake: OwnedEvent,
    is_stopping: AtomicBool,
    is_render_changed: AtomicBool,
    is_devices_changed: AtomicBool,
    is_default_capture_changed: AtomicBool,
}

impl Signals {
    fn new() -> Result<Self> {
        Ok(Self {
            wake: OwnedEvent::new()?,
            is_stopping: AtomicBool::new(false),
            is_render_changed: AtomicBool::new(false),
            is_devices_changed: AtomicBool::new(false),
            is_default_capture_changed: AtomicBool::new(false),
        })
    }

    fn raise(&self, flag: &AtomicBool) {
        flag.store(true, Ordering::Release);
        // SAFETY: `self.wake` outlives every caller holding `Arc<Signals>`.
        let _ = unsafe { SetEvent(self.wake.0) };
    }

    fn stop(&self) {
        self.raise(&self.is_stopping);
    }

    fn is_stopping(&self) -> bool {
        self.is_stopping.load(Ordering::Acquire)
    }
}

#[implement(IMMNotificationClient)]
struct CaptureNotices {
    signals: Arc<Signals>,
}

impl IMMNotificationClient_Impl for CaptureNotices_Impl {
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

    fn OnDefaultDeviceChanged(&self, flow: EDataFlow, role: ERole, _device: &PCWSTR) -> Result<()> {
        if flow == eCapture && (role == eCommunications || role == eConsole) {
            self.signals.raise(&self.signals.is_default_capture_changed);
            self.signals.raise(&self.signals.is_devices_changed);
        }
        Ok(())
    }

    fn OnPropertyValueChanged(&self, _device: &PCWSTR, _key: &PROPERTYKEY) -> Result<()> {
        Ok(())
    }
}

/// Worker thread entry. All local WASAPI / COM objects drop before `port` drops, guaranteeing
/// `rdx_viewer_session_release_audio_input_port` runs strictly after capture stops.
fn run(
    generation: u64,
    port: HeldMicPort,
    selected_device_id: Option<String>,
    render_tracker: Arc<ActiveRenderEndpoint>,
    signals: Arc<Signals>,
    inbox: &Inbox,
) {
    let Some(_com) = ComGuard::init() else {
        inbox.push(Event::MicError(generation, MicInputError::NoInputDevice));
        return;
    };
    let _mmcss = Mmcss::raise();

    // SAFETY: creates the system device enumerator on this thread's COM apartment.
    let Ok(enumerator): Result<IMMDeviceEnumerator> =
        (unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) })
    else {
        inbox.push(Event::MicError(generation, MicInputError::NoInputDevice));
        return;
    };

    let notices: IMMNotificationClient = CaptureNotices {
        signals: Arc::clone(&signals),
    }
    .into();
    // SAFETY: unregistered before this function returns.
    let is_listening = unsafe { enumerator.RegisterEndpointNotificationCallback(&notices) }.is_ok();

    let render_signals = Arc::clone(&signals);
    let _render_sub = render_tracker.subscribe(Arc::new(move || {
        render_signals.raise(&render_signals.is_render_changed);
    }));

    let result = CaptureStream::open(
        &enumerator,
        selected_device_id.as_deref(),
        render_tracker.current_id().as_deref(),
    );
    match result {
        Ok(mut stream) => {
            inbox.push(Event::MicAec(generation, stream.aec_decision));
            capture_loop(
                generation,
                port.0,
                &mut stream,
                &enumerator,
                &render_tracker,
                &signals,
                inbox,
                selected_device_id.is_none(),
            );
            drop(stream);
        }
        Err(CaptureError::PermissionDenied) => {
            inbox.push(Event::MicError(generation, MicInputError::PermissionDenied));
        }
        Err(CaptureError::NoInputDevice) => {
            inbox.push(Event::MicError(generation, MicInputError::NoInputDevice));
        }
        Err(CaptureError::Lost | CaptureError::Failed) => {
            if !signals.is_stopping() {
                inbox.push(Event::MicError(generation, MicInputError::NoInputDevice));
            }
        }
    }

    if is_listening {
        // SAFETY: matches the registration above.
        let _ = unsafe { enumerator.UnregisterEndpointNotificationCallback(&notices) };
    }
}

struct CaptureStream {
    // Derived COM interfaces drop before `client`, and `client` drops before `ready`.
    capture: IAudioCaptureClient,
    aec_control: Option<IAcousticEchoCancellationControl>,
    client: IAudioClient,
    aec_decision: AecDecision,
    adapter: CaptureAdapter,
    silent_deny: SilentDenyDetector,
    ready: OwnedEvent,
}

impl Drop for CaptureStream {
    fn drop(&mut self) {
        // SAFETY: stops the started capture client before releasing COM interfaces and event.
        let _ = unsafe { self.client.Stop() };
    }
}

impl CaptureStream {
    fn open(
        enumerator: &IMMDeviceEnumerator,
        selected_device_id: Option<&str>,
        active_render_id: Option<&str>,
    ) -> std::result::Result<Self, CaptureError> {
        let device = open_capture_device(enumerator, selected_device_id)?;
        // Event created before client so client always drops before the event handle.
        let ready = OwnedEvent::new().map_err(|_| CaptureError::Failed)?;

        // SAFETY: activates `IAudioClient` on the chosen capture endpoint.
        let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
            .map_err(|e| classify_capture_hresult(e.code().0))?;

        // Configure Communications category (NEVER AUDCLNT_STREAMOPTIONS_RAW!) so Windows 11
        // loads its Communications AEC APO when available.
        if let Ok(client2) = client.cast::<IAudioClient2>() {
            let props = AudioClientProperties {
                cbSize: std::mem::size_of::<AudioClientProperties>() as u32,
                bIsOffload: BOOL(0),
                eCategory: AudioCategory_Communications,
                Options: AUDCLNT_STREAMOPTIONS_NONE,
            };
            // SAFETY: `props` lives for the call; failure is non-fatal (falls back to Tier 2 AEC).
            let _ = unsafe { client2.SetClientProperties(&props) };
        }

        // Prefer the endpoint's native mix format (no AUTOCONVERTPCM) so OS/APO AEC remains
        // intact, adapting sample rate / channels / encoding in `CaptureAdapter`.
        let mix = initialize_capture_client(&client)?;

        // SAFETY: `ready` outlives `client` on every exit path.
        unsafe { client.SetEventHandle(ready.0) }
            .map_err(|e| classify_capture_hresult(e.code().0))?;
        let buffer_frames = unsafe { client.GetBufferSize() }.unwrap_or(960);

        // Two-tier AEC probe: attempt Win11 OS/APO AEC bound to `sound.rs`'s live render device,
        // verify active via `IAudioEffectsManager`, else activate Tier 2 pure-Rust software AEC.
        let aec_control: Option<IAcousticEchoCancellationControl> =
            unsafe { client.GetService() }.ok();
        let aec_decision = probe_and_select_aec(&client, aec_control.as_ref(), active_render_id);

        // SAFETY: obtains `IAudioCaptureClient` from the initialized audio client.
        let capture: IAudioCaptureClient =
            unsafe { client.GetService() }.map_err(|e| classify_capture_hresult(e.code().0))?;

        // SAFETY: starts shared-mode event-driven capture.
        unsafe { client.Start() }.map_err(|e| classify_capture_hresult(e.code().0))?;

        Ok(Self {
            capture,
            aec_control,
            client,
            aec_decision,
            adapter: CaptureAdapter::new(mix, buffer_frames),
            silent_deny: SilentDenyDetector::for_sample_rate(mix.sample_rate),
            ready,
        })
    }

    /// Rebinds Tier 1 OS/APO AEC when `sound.rs` switches output devices; returns `Some(decision)`
    /// if the resulting AEC tier changed.
    fn rebind_render_endpoint(&mut self, active_render_id: Option<&str>) -> Option<AecDecision> {
        let next = probe_and_select_aec(&self.client, self.aec_control.as_ref(), active_render_id);
        if next != self.aec_decision {
            self.aec_decision = next;
            Some(next)
        } else {
            None
        }
    }
}

fn open_capture_device(
    enumerator: &IMMDeviceEnumerator,
    selected_device_id: Option<&str>,
) -> std::result::Result<IMMDevice, CaptureError> {
    if let Some(id) = selected_device_id {
        let wide = HSTRING::from(id);
        // SAFETY: `wide` lives for the call.
        match unsafe { enumerator.GetDevice(&wide) } {
            Ok(device) => return Ok(device),
            Err(err) => {
                let classified = classify_capture_hresult(err.code().0);
                if classified == CaptureError::PermissionDenied {
                    return Err(classified);
                }
                // Selected device disappeared; fall back to default communications/console input.
            }
        }
    }
    // SAFETY: queries default communications capture endpoint, falling back to console default.
    unsafe { enumerator.GetDefaultAudioEndpoint(eCapture, eCommunications) }
        .or_else(|_| unsafe { enumerator.GetDefaultAudioEndpoint(eCapture, eConsole) })
        .map_err(|e| classify_capture_hresult(e.code().0))
}

fn initialize_capture_client(
    client: &IAudioClient,
) -> std::result::Result<CaptureMixFormat, CaptureError> {
    // SAFETY: `GetMixFormat` allocates a COM buffer freed by `CoTaskMem`.
    if let Ok(mix_ptr) = unsafe { client.GetMixFormat() } {
        let mix_mem = CoTaskMem(mix_ptr);
        // SAFETY: `mix_mem.0` points to the `WAVEFORMATEX` returned by WASAPI.
        if let Some(parsed) = unsafe { parse_capture_mix_format(mix_mem.0) } {
            // SAFETY: initializes shared-mode event-driven capture in native device format.
            if unsafe {
                client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    CAPTURE_BUFFER_HNS,
                    0,
                    mix_mem.0,
                    None,
                )
            }
            .is_ok()
            {
                return Ok(parsed);
            }
        }
    }

    // Fallback when device mix format is exotic (e.g. 24-bit packed): ask WASAPI to convert to
    // 48 kHz mono IEEE float.
    let format = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
        nChannels: MIC_CHANNELS,
        nSamplesPerSec: MIC_SAMPLE_RATE,
        nAvgBytesPerSec: MIC_SAMPLE_RATE * 4,
        nBlockAlign: 4,
        wBitsPerSample: 32,
        cbSize: 0,
    };
    let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    // SAFETY: `format` lives for the call.
    unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            flags,
            CAPTURE_BUFFER_HNS,
            0,
            &format,
            None,
        )
    }
    .map_err(|e| classify_capture_hresult(e.code().0))?;
    Ok(CaptureMixFormat::NATIVE)
}

/// Parses a WASAPI capture mix format into [`CaptureMixFormat`] when it is 1..=8 channel
/// 8..=192 kHz 32-bit IEEE float or 16-bit signed PCM.
///
/// # Safety
/// `format` must be null or point to a valid `WAVEFORMATEX` (and `WAVEFORMATEXTENSIBLE` when
/// `wFormatTag == WAVE_FORMAT_EXTENSIBLE` with `cbSize >= 22`).
unsafe fn parse_capture_mix_format(format: *const WAVEFORMATEX) -> Option<CaptureMixFormat> {
    if format.is_null() {
        return None;
    }
    // SAFETY: caller guarantees `format` is a readable `WAVEFORMATEX`.
    let base = unsafe { std::ptr::read_unaligned(format) };
    let channels = base.nChannels;
    let sample_rate = base.nSamplesPerSec;
    let bits = base.wBitsPerSample;
    let align = base.nBlockAlign;
    let tag = base.wFormatTag;
    let cb_size = base.cbSize;

    let encoding = match tag {
        WAVE_FORMAT_IEEE_FLOAT if bits == 32 && align == channels.saturating_mul(4) => {
            CaptureSampleEncoding::Float32
        }
        WAVE_FORMAT_PCM if bits == 16 && align == channels.saturating_mul(2) => {
            CaptureSampleEncoding::Int16
        }
        WAVE_FORMAT_EXTENSIBLE if cb_size >= EXTENSIBLE_CB_SIZE => {
            // SAFETY: extensible format with `cbSize >= 22`.
            let ext = unsafe { std::ptr::read_unaligned(format.cast::<WAVEFORMATEXTENSIBLE>()) };
            let sub = ext.SubFormat;
            // SAFETY: PCM/float extensible formats use `wValidBitsPerSample`.
            let valid = unsafe { ext.Samples.wValidBitsPerSample };
            if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
                && bits == 32
                && align == channels.saturating_mul(4)
                && (valid == 0 || valid == 32)
            {
                CaptureSampleEncoding::Float32
            } else if sub == KSDATAFORMAT_SUBTYPE_PCM
                && bits == 16
                && align == channels.saturating_mul(2)
                && (valid == 0 || valid == 16)
            {
                CaptureSampleEncoding::Int16
            } else {
                return None;
            }
        }
        _ => return None,
    };
    let parsed = CaptureMixFormat {
        sample_rate,
        channels,
        encoding,
    };
    parsed.is_valid().then_some(parsed)
}

fn probe_and_select_aec(
    client: &IAudioClient,
    aec_control: Option<&IAcousticEchoCancellationControl>,
    active_render_id: Option<&str>,
) -> AecDecision {
    let has_aec_control = aec_control.is_some();
    let render_endpoint_bound = match (aec_control, active_render_id) {
        (Some(ctrl), Some(render_id)) if !render_id.is_empty() => {
            let wide = HSTRING::from(render_id);
            // SAFETY: `wide` is a live NUL-terminated UTF-16 endpoint ID.
            unsafe { ctrl.SetEchoCancellationRenderEndpoint(&wide) }.is_ok()
        }
        _ => false,
    };
    let effect_active = if has_aec_control && render_endpoint_bound {
        query_os_aec_effect_active(client)
    } else {
        false
    };
    select_aec_tier(AecProbe {
        has_aec_control,
        render_endpoint_bound,
        effect_active,
    })
}

fn query_os_aec_effect_active(client: &IAudioClient) -> bool {
    // SAFETY: queries optional Windows 11 `IAudioEffectsManager` on the initialized capture client.
    let Ok(manager): Result<IAudioEffectsManager> = (unsafe { client.GetService() }) else {
        return false;
    };
    let mut effects_ptr: *mut AUDIO_EFFECT = std::ptr::null_mut();
    let mut count: u32 = 0;
    // SAFETY: out pointers are valid locals; `effects_ptr` is freed via `CoTaskMem` below.
    if unsafe { manager.GetAudioEffects(&mut effects_ptr, &mut count) }.is_err() {
        return false;
    }
    let _mem = CoTaskMem(effects_ptr);
    if effects_ptr.is_null() || count == 0 {
        return false;
    }
    // SAFETY: `GetAudioEffects` returned `count` contiguous `AUDIO_EFFECT` structs.
    let effects = unsafe { std::slice::from_raw_parts(effects_ptr, count as usize) };
    let pairs: Vec<(u128, bool)> = effects
        .iter()
        .map(|eff| (eff.id.to_u128(), eff.state == AUDIO_EFFECT_STATE_ON))
        .collect();
    is_aec_effect_on(&pairs)
}

#[allow(clippy::too_many_arguments)]
fn capture_loop(
    generation: u64,
    port: u64,
    stream: &mut CaptureStream,
    enumerator: &IMMDeviceEnumerator,
    render_tracker: &ActiveRenderEndpoint,
    signals: &Signals,
    inbox: &Inbox,
    follows_default: bool,
) {
    let handles = [stream.ready.0, signals.wake.0];
    loop {
        // SAFETY: both event handles live for the duration of the wait.
        let waited = unsafe { WaitForMultipleObjects(&handles, false, CAPTURE_STALL_MS) };
        if signals.is_stopping() {
            return;
        }
        if signals.is_devices_changed.swap(false, Ordering::AcqRel) {
            inbox.push(Event::MicDevices(enumerate_with(enumerator)));
        }
        if signals
            .is_default_capture_changed
            .swap(false, Ordering::AcqRel)
            && follows_default
        {
            // Default microphone changed while live: interrupt cleanly (privacy invariant: never
            // silently switch onto another microphone without explicit user re-enable).
            inbox.push(Event::MicInterrupted(generation));
            return;
        }
        if signals.is_render_changed.swap(false, Ordering::AcqRel) {
            let render_id = render_tracker.current_id();
            if let Some(decision) = stream.rebind_render_endpoint(render_id.as_deref()) {
                inbox.push(Event::MicAec(generation, decision));
            }
        }
        match waited {
            READY => match drain_packets(port, stream) {
                DrainOutcome::Ok => {}
                DrainOutcome::PermissionDenied => {
                    inbox.push(Event::MicError(generation, MicInputError::PermissionDenied));
                    return;
                }
                DrainOutcome::Lost => {
                    inbox.push(Event::MicInterrupted(generation));
                    return;
                }
            },
            WOKEN => {}
            _ => {
                debug_line("mic", "capture endpoint stalled; turning microphone off");
                inbox.push(Event::MicInterrupted(generation));
                return;
            }
        }
    }
}

struct WinCaptureClient<'a> {
    capture: &'a IAudioCaptureClient,
    frame_bytes: usize,
}

impl WasapiCaptureClient for WinCaptureClient<'_> {
    fn next_packet_size(&mut self) -> std::result::Result<u32, CaptureError> {
        // SAFETY: queries next available packet frame count on the started capture client.
        unsafe { self.capture.GetNextPacketSize() }
            .map_err(|err| classify_capture_hresult(err.code().0))
    }

    fn get_buffer(&mut self) -> std::result::Result<WasapiPacket<'_>, CaptureError> {
        let mut data_ptr: *mut u8 = std::ptr::null_mut();
        let mut frames: u32 = 0;
        let mut flags: u32 = 0;
        // SAFETY: out pointers are valid stack locals; buffer is released before the next call.
        unsafe {
            self.capture
                .GetBuffer(&mut data_ptr, &mut frames, &mut flags, None, None)
        }
        .map_err(|err| classify_capture_hresult(err.code().0))?;
        let is_silent = (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null();
        let raw = if frames == 0 || is_silent {
            &[]
        } else {
            let bytes = (frames as usize).saturating_mul(self.frame_bytes);
            // SAFETY: `frames > 0` and `!is_silent` guarantees `data_ptr` is non-null and holds
            // `frames` readable frames until `ReleaseBuffer` runs after `WasapiPacket` drops.
            unsafe { std::slice::from_raw_parts(data_ptr, bytes) }
        };
        Ok(WasapiPacket {
            frames,
            is_silent,
            raw,
        })
    }

    fn release_buffer(&mut self, frames: u32) -> std::result::Result<(), CaptureError> {
        // SAFETY: matches the `GetBuffer` call above.
        unsafe { self.capture.ReleaseBuffer(frames) }
            .map_err(|err| classify_capture_hresult(err.code().0))
    }
}

fn drain_packets(port: u64, stream: &mut CaptureStream) -> DrainOutcome {
    let mut client = WinCaptureClient {
        capture: &stream.capture,
        frame_bytes: stream.adapter.frame_bytes(),
    };
    drain_wasapi_packets(
        &mut client,
        &mut stream.adapter,
        &mut stream.silent_deny,
        |pcm| {
            let capture_us = now_us();
            // SAFETY: `pcm` is valid 48 kHz mono `f32` and `port` stays retained until after
            // this capture loop ends and `CaptureStream` drops.
            unsafe {
                rdx_viewer_audio_capture(
                    port as usize as *mut RdxViewerSession,
                    pcm.as_ptr(),
                    u32::try_from(pcm.len()).unwrap_or(u32::MAX),
                    capture_us,
                );
            }
        },
    )
}
