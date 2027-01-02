//! The Windows side of Direct media's two platform seams (the Windows Direct host design, §3):
//! the Media Foundation encoder of `rdx-win-desktop` that Desktop Duplication feeds, and the
//! environment variables and log a Windows host reads and writes in place of macOS's user
//! defaults and `os_log`.
//!
//! On Windows the capture worker hands the encoder each duplication texture itself, on the GPU
//! (§4.3), so nothing here submits pixels: a Windows host has no `DirectCapture::sample`. The
//! session's host is told of the encoder instead ([`EncoderHost`]), attaches it to capture and
//! sets its output size, and learns of each frame the controller accepts.

use super::{
    DirectCapture, Encoder, Fault, MAX_EXPECTED_FPS, MAX_QP, START_BITRATE_BPS, START_EXPECTED_FPS,
};
use rdx_direct_media::host::{EncodedFrameMeta, FrameSink};
use rdx_direct_media::{CodecSet, VideoCodec};
use rdx_host::media_primitives::sender_wait::SenderWake;
use rdx_win_desktop::direct_encoder::{
    self as native, Admission, Backend, Codec, EncoderSettings, DEFAULT_RATE_CONTROL,
};
pub(crate) use rdx_win_desktop::direct_encoder::{EncoderError, EncoderStats};
use std::ffi::OsStr;
use std::sync::{atomic::Ordering, Arc, Weak};

/// The environment variable that turns Direct media off on a Windows host (`"0"`).
const PREFERENCE_VARIABLE: &str = "RDX_DIRECT_MEDIA";

/// The environment variable that has a development host encode with Microsoft's software H.264
/// encoder although it has a hardware one (`"software"`), to try the software path.
const ENCODER_VARIABLE: &str = "RDX_DIRECT_MEDIA_ENCODER";

/// The most frames a second a session on the software encoder encodes, and the longest edge of
/// its picture: guesses at what a CPU keeps up with, not measured (docs/direct.md §8.6).
pub(crate) const SOFTWARE_MAX_FPS: u32 = 30;
pub(crate) const SOFTWARE_MAX_LONG_EDGE: u32 = 1920;

/// What the host log says once of a fault preference that does not parse. It never repeats
/// the value, which is free text.
pub(crate) const FAULT_NOTE: &str = "direct media: RDX_DIRECT_MEDIA_FAULT is not \
    <encoder_fail|encoder_stall|starve|access_lost>:<ms>; ignored";

/// What a session's Direct encoder needs of the host that captures for it: the Windows host's
/// session state. Every method returns at once and may be called from any thread, the
/// encoder's own included.
pub(crate) trait EncoderHost: Send + Sync {
    /// Hands `encoder` every later duplication frame, at the output size the session's viewer
    /// asks for, which is set before the first frame reaches it. None detaches the encoder.
    fn attach(&self, encoder: Option<Arc<native::DirectEncoder>>);
    /// The controller accepted an encoded frame of `width` x `height`, of a picture captured
    /// at `capture_us` on the host clock.
    fn accepted(&self, is_key: bool, width: u32, height: u32, capture_us: i64);
    /// Development fault injection only: the next frame starves the transform session.
    fn inject_starve(&self);
    /// Development fault injection only: the next acquire is taken as ACCESS_LOST.
    fn inject_access_lost(&self);
}

/// The encoder's codec for the wire's, or `None` for HEVC 4:4:4 which is selected via
/// [`native::DirectEncoder::set_codec_hevc444`].
fn encoder_codec(codec: VideoCodec) -> Option<Codec> {
    match codec {
        VideoCodec::H264 => Some(Codec::H264),
        VideoCodec::Hevc => Some(Codec::Hevc),
        VideoCodec::Av1 => Some(Codec::Av1),
        VideoCodec::Hevc444 => None,
    }
}

fn wire_codec(codec: Codec) -> VideoCodec {
    match codec {
        Codec::H264 => VideoCodec::H264,
        Codec::Hevc => VideoCodec::Hevc,
        Codec::Av1 => VideoCodec::Av1,
    }
}

/// The codecs the host answers with (docs/direct.md §3.4), which its encoder produces: on
/// hardware those the adapter driving the primary display encodes (including HEVC 4:4:4 when
/// Direct NVENC reports `NV_ENC_CAPS_SUPPORT_YUV444_ENCODE`); on the software encoder H.264 alone.
pub(crate) fn encoder_codecs() -> CodecSet {
    let backend = encoder_backend();
    let mut codecs: Vec<VideoCodec> = offered_codecs(backend, native::DirectEncoder::codecs)
        .into_iter()
        .map(wire_codec)
        .collect();
    if backend == Some(Backend::Hardware) && native::DirectEncoder::hevc444_available() {
        codecs.push(VideoCodec::Hevc444);
    }
    CodecSet::of(&codecs)
}

/// The codecs an encoder of `backend` produces, of those the hardware encoder codes; none
/// without an encoder.
fn offered_codecs(backend: Option<Backend>, hardware: impl FnOnce() -> Vec<Codec>) -> Vec<Codec> {
    match backend {
        Some(Backend::Hardware) => hardware(),
        Some(Backend::Software) => vec![Codec::H264],
        None => Vec::new(),
    }
}

/// Whether a host of `channel` with `preference` as its `RDX_DIRECT_MEDIA_ENCODER` encodes with
/// the software encoder whatever hardware it has: only the development channel, and only for
/// the value `software`.
pub(crate) fn software_forced(channel: &str, preference: Option<&OsStr>) -> bool {
    channel == "development" && preference == Some(OsStr::new("software"))
}

/// Whether a development host forces Media Foundation transforms instead of Direct NVENC for A/B
/// testing: only the development channel, and only for the value `mft`.
pub(crate) fn mft_forced(channel: &str, preference: Option<&OsStr>) -> bool {
    channel == "development" && preference == Some(OsStr::new("mft"))
}

/// Whether this host is told to encode with the software encoder ([`software_forced`]): its
/// own channel and its own `RDX_DIRECT_MEDIA_ENCODER`.
fn software_forced_here() -> bool {
    software_forced(
        rdx_control::CHANNEL,
        std::env::var_os(ENCODER_VARIABLE).as_deref(),
    )
}

fn mft_forced_here() -> bool {
    mft_forced(
        rdx_control::CHANNEL,
        std::env::var_os(ENCODER_VARIABLE).as_deref(),
    )
}

/// The encoder a host's Direct sessions use: the hardware transforms wherever a hardware H.264
/// encoder is found, the software encoder only where none is (or where it is forced), and none
/// where the software encoder is missing too. A host forced to software that lacks it has none.
pub(crate) fn choose_backend(
    is_forced: bool,
    has_hardware: impl FnOnce() -> bool,
    has_software: impl FnOnce() -> bool,
) -> Option<Backend> {
    if !is_forced && has_hardware() {
        return Some(Backend::Hardware);
    }
    has_software().then_some(Backend::Software)
}

/// The encoder this host's Direct sessions use ([`choose_backend`]), chosen once per process.
pub(crate) fn encoder_backend() -> Option<Backend> {
    static CHOSEN: std::sync::OnceLock<Option<Backend>> = std::sync::OnceLock::new();
    *CHOSEN.get_or_init(|| {
        if mft_forced_here() {
            native::DirectEncoder::set_force_mft(true);
        }
        let is_forced = software_forced_here();
        let chosen = choose_backend(
            is_forced,
            native::DirectEncoder::available,
            native::DirectEncoder::software_available,
        );
        if is_forced && chosen.is_none() {
            log_note(
                "direct media: RDX_DIRECT_MEDIA_ENCODER is software, and the software H.264 \
                 encoder is not available here; this host serves no Direct session",
            );
        }
        chosen
    })
}

/// The frame-rate cap an encoder of `backend` is given for the quality policy's `max_fps` (0
/// for none): within the wire's highest, and on the software encoder within
/// [`SOFTWARE_MAX_FPS`], which is its cap when the policy sets none.
fn encoder_max_fps(backend: Backend, max_fps: u32) -> u32 {
    match (backend, max_fps) {
        (Backend::Hardware, _) => max_fps.min(MAX_EXPECTED_FPS),
        (Backend::Software, 0) => SOFTWARE_MAX_FPS,
        (Backend::Software, _) => max_fps.min(SOFTWARE_MAX_FPS),
    }
}

/// A frame rate (capture's sampling rate, or the encoder's hint) held within what an encoder
/// of `backend` encodes: [`SOFTWARE_MAX_FPS`] on the software encoder. 0, unknown, stays 0.
pub(crate) fn bounded_rate(backend: Option<Backend>, rate: u32) -> u32 {
    match backend {
        Some(Backend::Software) => rate.min(SOFTWARE_MAX_FPS),
        Some(Backend::Hardware) | None => rate,
    }
}

/// The longest edge of the picture an encoder of `backend` is given, None for no bound beyond
/// the capture size rules': [`SOFTWARE_MAX_LONG_EDGE`] on the software encoder.
pub(crate) fn long_edge_ceiling(backend: Option<Backend>) -> Option<u32> {
    (backend == Some(Backend::Software)).then_some(SOFTWARE_MAX_LONG_EDGE)
}

/// What the host log says of the encoder a session uses: the software encoder, or the hardware
/// one of the primary adapter's PCI vendor (a number, never a device's name).
fn encoder_note(backend: Backend, vendor: u32, is_nvenc: bool) -> String {
    match backend {
        Backend::Hardware if is_nvenc => format!(
            "direct media: this session encodes with Direct NVENC on PCI vendor 0x{vendor:04x}"
        ),
        Backend::Hardware => format!(
            "direct media: this session encodes with the hardware encoder of PCI vendor \
             0x{vendor:04x}"
        ),
        Backend::Software => {
            "direct media: this session encodes with Microsoft's software H.264 encoder".to_owned()
        }
    }
}

/// A session's Direct encoder: the Media Foundation encoder, attached to the capture of the
/// host that made it for as long as this lives.
pub(crate) struct DirectEncoder {
    native: Arc<native::DirectEncoder>,
    host: Arc<dyn EncoderHost>,
    backend: Backend,
}

impl DirectEncoder {
    /// Whether this host has an encoder for its Direct sessions ([`encoder_backend`]): a
    /// hardware H.264 encoder on the adapter driving the primary display, or else Microsoft's
    /// software H.264 encoder.
    pub(crate) fn available() -> bool {
        encoder_backend().is_some()
    }

    pub(crate) fn stats(&self) -> EncoderStats {
        self.native.stats()
    }
}

impl Drop for DirectEncoder {
    /// Capture stops handing the encoder frames. The capture worker may still hold it for one
    /// frame; the native encoder goes with the last holder.
    fn drop(&mut self) {
        self.host.attach(None);
    }
}

impl Encoder for DirectEncoder {
    fn kick(&self) {
        self.native.kick();
    }
    fn set_running(&self, running: bool) {
        self.native.set_running(running);
    }
    fn set_codec(&self, codec: VideoCodec) -> bool {
        match encoder_codec(codec) {
            Some(native_codec) => self.native.set_codec(native_codec).is_ok(),
            None => self.native.set_codec_hevc444().is_ok(),
        }
    }
    fn refresh(&self, force_key: bool) -> bool {
        self.native.refresh(force_key) == Admission::Accepted
    }
    fn invalidate_after(&self, acked_capture_us: i64) {
        if self.native.invalidate_after(acked_capture_us) == 0 {
            let _ = self.native.refresh(true);
        }
    }
    fn set_rate(&self, bitrate_bps: u32, expected_fps: u32, max_qp: u8) {
        let expected_fps = bounded_rate(Some(self.backend), expected_fps);
        self.native.set_rate(bitrate_bps, expected_fps, max_qp);
    }
    /// The quality policy's cap; its "none" lifts the cap, and capture's sampling rate, the
    /// output's refresh up to 240, bounds encodes again (§4.4). On the software encoder the cap
    /// is never above, nor "none" more than, [`SOFTWARE_MAX_FPS`], and capture, which samples
    /// no faster than the encoder's cap, follows it.
    fn set_max_fps(&self, max_fps: u32) {
        // Held within the encoder's range, 0 ..= 240, so it cannot be refused.
        let _ = self
            .native
            .set_max_fps(encoder_max_fps(self.backend, max_fps));
    }
    fn inject_stall(&self) {
        self.native.inject_stall();
    }
}

impl DirectCapture {
    /// The Windows host's session state, which attaches the encoder this capture's session
    /// makes. Set once, before the session's Direct media starts; a capture without one
    /// starts no encoder.
    pub(crate) fn set_encoder_host(&self, host: Weak<dyn EncoderHost>) -> bool {
        self.host.set(host).is_ok()
    }

    fn encoder_host(&self) -> Option<Arc<dyn EncoderHost>> {
        self.host.get()?.upgrade()
    }

    /// The encoder output a frame captured at `capture_us` while running: the newest capture
    /// re-arms the refresh schedule, as a submitted sample does on macOS. Returns whether the
    /// media worker needs a wake for that.
    fn captured(&self, capture_us: i64) -> bool {
        if !self.running.load(Ordering::Acquire) {
            return false;
        }
        self.captured_us.fetch_max(capture_us, Ordering::AcqRel) < capture_us
    }

    pub(crate) fn inject_starve(&self) {
        if let Some(host) = self.encoder_host() {
            host.inject_starve();
        }
    }

    pub(crate) fn inject_access_lost(&self) {
        if let Some(host) = self.encoder_host() {
            host.inject_access_lost();
        }
    }
}

/// Makes the Direct encoder of the host's backend ([`encoder_backend`]), gated by the
/// controller's admission through `sink`, installs it for the session and has the host attach
/// it to capture, and says in the host log which encoder the session uses. A capture whose host
/// is gone, or was never set, starts none, and a host without an encoder makes none. A Media
/// Foundation encoder has no companion session and is never asked for CAVLC. On the software
/// encoder the frame-rate cap is [`SOFTWARE_MAX_FPS`] from the first frame.
pub(crate) fn start_encoder(
    sink: FrameSink,
    capture: &Arc<DirectCapture>,
    wake: SenderWake,
    _companion: bool,
    _cavlc: bool,
) -> Result<Arc<DirectEncoder>, EncoderError> {
    let backend = encoder_backend().ok_or(EncoderError::Unavailable)?;
    let host = capture.encoder_host().ok_or(EncoderError::Unavailable)?;
    let native = new_encoder(sink, capture, Arc::downgrade(&host), wake, backend)?;
    // Held within the encoder's range, 0 ..= 240, so it cannot be refused.
    let _ = native.set_max_fps(encoder_max_fps(backend, 0));
    let native = Arc::new(native);
    let encoder = Arc::new(DirectEncoder {
        native: Arc::clone(&native),
        host: Arc::clone(&host),
        backend,
    });
    capture.install(encoder.clone());
    host.attach(Some(native));
    log_note(&encoder_note(
        backend,
        native::DirectEncoder::hardware_vendor(),
        encoder.native.is_nvenc(),
    ));
    Ok(encoder)
}

fn new_encoder(
    sink: FrameSink,
    capture: &Arc<DirectCapture>,
    host: Weak<dyn EncoderHost>,
    wake: SenderWake,
    backend: Backend,
) -> Result<native::DirectEncoder, EncoderError> {
    let output_sink = sink.clone();
    let output_capture = Arc::clone(capture);
    let output_wake = wake.clone();
    let failure_capture = Arc::clone(capture);
    native::DirectEncoder::new(
        EncoderSettings {
            bitrate_bps: START_BITRATE_BPS,
            expected_fps: bounded_rate(Some(backend), START_EXPECTED_FPS),
            max_qp: MAX_QP,
            rate_control: DEFAULT_RATE_CONTROL,
            // The attempt's codec is set when it starts capture (`Encoder::set_codec`).
            codec: Codec::H264,
            backend,
        },
        Box::new(move |output| {
            let encoded_bytes = output.data.len() as u64;
            let is_accepted = output_sink.submit_slice(
                output.data,
                EncodedFrameMeta {
                    codec: if output.is_hevc444 {
                        VideoCodec::Hevc444
                    } else {
                        wire_codec(output.codec)
                    },
                    key: output.key,
                    recovery: output.recovery,
                    capture_us: output.capture_us,
                    encoded_us: output.encoded_us,
                    width: output.width,
                    height: output.height,
                },
            );
            if is_accepted {
                output_capture.accepted(rdx_direct_media::now_us(), encoded_bytes);
                if let Some(host) = host.upgrade() {
                    host.accepted(output.key, output.width, output.height, output.capture_us);
                }
            }
            if output_capture.captured(output.capture_us) {
                output_wake.wake();
            }
        }),
        Box::new(move |_status| {
            failure_capture.encoder_failed();
            wake.wake();
        }),
        Box::new(move || sink.ready()),
    )
}

/// A Media Foundation encoder has no idle companion session (docs/direct.md §8.1 is the
/// VideoToolbox one's).
pub(crate) fn companion_preference() -> bool {
    false
}

/// A Media Foundation encoder is never asked for CAVLC (docs/direct.md §8.1 is the
/// VideoToolbox one's).
pub(crate) fn cavlc_preference() -> bool {
    false
}

/// Direct NVENC applies a new quantiser cap live via `nvEncReconfigureEncoder` with zero
/// keyframes and zero session reopens. Media Foundation transforms keep the cap they were opened
/// with, so on MFT or software a new cap waits for the next size change or requested key frame.
pub(crate) fn applies_max_qp_at_once(encoder: &DirectEncoder) -> bool {
    encoder.native.is_nvenc()
}

/// A Media Foundation encoder opens no companion session.
pub(crate) fn had_companion(_stats: &EncoderStats) -> bool {
    false
}

/// A Media Foundation encoder is never asked for CAVLC.
pub(crate) fn had_cavlc(_stats: &EncoderStats) -> bool {
    false
}

/// A Media Foundation encoder takes its frames as GPU textures, not as NV12 from capture.
pub(crate) fn had_nv12(_stats: &EncoderStats) -> bool {
    false
}

/// Media workers carry every frame and input packet, so they run above normal priority, as
/// the Direct endpoint's own thread does (`rdx-direct-media`'s `net.rs`). A failure keeps the
/// default priority and costs only latency.
pub(crate) fn prefer_interactive_scheduling() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
    };
    // SAFETY: changes only the calling thread's own priority, through its pseudo handle.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
}

/// Writes a fixed Direct media note (text and counts, never an address) to the host's
/// standard error: the terminal of a host started in the foreground, and whatever standard
/// handles the launcher of a detached or sign-in host passed on, often none. The numbers that
/// must survive go to the latency file (§4.11).
pub(crate) fn log_note(note: &str) {
    eprintln!("{note}");
}

/// The development preference (§4.1): `RDX_DIRECT_MEDIA` is not `"0"`. Only a development host
/// reads it (`direct_answers`).
pub(crate) fn development_preference() -> bool {
    preferred(std::env::var_os(PREFERENCE_VARIABLE).as_deref())
}

/// Whether `preference`, the value of `RDX_DIRECT_MEDIA`, leaves Direct media on: any value
/// but `"0"`, and none.
pub(crate) fn preferred(preference: Option<&OsStr>) -> bool {
    preference.is_none_or(|value| value != "0")
}

/// Whether this host was built with the code of a session without a WebRTC peer (§4.1): only
/// one with `windows-direct-session`, on any channel. A release host built with it serves such
/// sessions as the release switch says (`direct_answers`; on), answers a request only while it
/// holds its identity (`answers_direct_now`), and reads none of the development variables
/// (fault, forced software encoder, `RDX_DIRECT_MEDIA`).
pub(crate) fn builds_direct_sessions() -> bool {
    cfg!(feature = "windows-direct-session")
}

/// The `RDX_DIRECT_MEDIA_FAULT` environment variable of a development host: None when unset or
/// empty, Err with the value when it does not parse (the caller logs that once). Any other host
/// reads none ([`development_fault_value`]).
pub(crate) fn fault_preference() -> Option<Result<Fault, String>> {
    let value = development_fault_value()?;
    if value.is_empty() {
        return None;
    }
    Some(super::parse_fault(&value).ok_or(value))
}

/// The value of `RDX_DIRECT_MEDIA_FAULT`, read on the development channel only: fault injection
/// is a development tool, and a release host takes none from its environment (the release
/// review's L1).
pub(crate) fn development_fault_value() -> Option<String> {
    fault_value_on(rdx_control::CHANNEL, || {
        std::env::var(rdx_win_desktop::direct::FAULT_VARIABLE).ok()
    })
}

fn fault_value_on(channel: &str, read: impl FnOnce() -> Option<String>) -> Option<String> {
    if channel == "development" {
        read()
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direct_media::{parse_fault, FaultKind, Refresher};
    use std::sync::atomic::{AtomicBool, AtomicU32};

    const MS: i64 = 1_000;

    /// Stands in for the hardware encoder, which a test cannot have in session 0: it answers
    /// a refresh as the native one answers a started encode (`Admission::Accepted`) or a busy
    /// one.
    #[derive(Default)]
    struct FakeEncoder {
        busy: AtomicBool,
        refreshes: AtomicU32,
    }

    impl Encoder for FakeEncoder {
        fn kick(&self) {}
        fn set_running(&self, _running: bool) {}
        fn set_codec(&self, codec: VideoCodec) -> bool {
            codec == VideoCodec::H264
        }
        fn refresh(&self, _force_key: bool) -> bool {
            let is_started = !self.busy.load(Ordering::Acquire);
            self.refreshes
                .fetch_add(u32::from(is_started), Ordering::AcqRel);
            is_started
        }
        fn set_rate(&self, _bitrate_bps: u32, _expected_fps: u32, _max_qp: u8) {}
        fn set_max_fps(&self, _max_fps: u32) {}
        fn inject_stall(&self) {}
    }

    /// The heartbeats a Windows session reports (`dm_heartbeats`) are the refreshes its
    /// encoder started after the refresh schedule ended, one a second without an accepted
    /// frame while presenting. Windows has no `sample`: the encoder's own output
    /// (`DirectCapture::captured`) is what re-arms the schedule.
    #[test]
    fn a_windows_session_counts_the_heartbeats_its_encoder_started() {
        let capture = DirectCapture::default();
        let encoder = Arc::new(FakeEncoder::default());
        capture.install(encoder.clone());
        let mut refresher = Refresher::default();
        assert!(!capture.captured(1_000 * MS), "stopped: nothing re-arms");
        refresher.tick(1_000 * MS, true, &capture);
        assert_eq!(refresher.deadline(true), None, "stopped: nothing scheduled");
        capture.set_running(true);
        assert!(capture.captured(1_000 * MS));
        capture.accepted(1_000 * MS, 40_000);
        refresher.tick(1_000 * MS, true, &capture);
        assert_eq!(refresher.deadline(true), Some(1_100 * MS));
        refresher.tick(1_100 * MS, true, &capture);
        assert_eq!(encoder.refreshes.load(Ordering::Acquire), 1);
        assert_eq!(
            refresher.heartbeats(),
            0,
            "a scheduled refresh is no heartbeat"
        );
        refresher.tick(6_100 * MS, true, &capture);
        assert_eq!(refresher.heartbeats(), 1);
        encoder.busy.store(true, Ordering::Release);
        refresher.tick(7_100 * MS, true, &capture);
        assert_eq!(
            refresher.heartbeats(),
            1,
            "a skipped heartbeat is not counted"
        );
        assert_eq!(
            refresher.deadline(true),
            Some(7_300 * MS),
            "and is retried at the next tick"
        );
        encoder.busy.store(false, Ordering::Release);
        refresher.tick(7_300 * MS, false, &capture);
        assert_eq!(refresher.heartbeats(), 1, "no heartbeat unless presenting");
        refresher.tick(7_400 * MS, true, &capture);
        assert_eq!(refresher.heartbeats(), 2);
        // With the schedule ended, the encoder's next output alone re-arms it: the attempt's start
        // arming above would pass without `captured`.
        assert!(capture.captured(8_000 * MS));
        assert!(
            !capture.captured(8_000 * MS),
            "an output seen already re-arms nothing"
        );
        refresher.tick(8_000 * MS, false, &capture);
        assert_eq!(refresher.deadline(false), Some(8_100 * MS));
    }

    /// The software encoder is forced only on purpose and only in a development build: the
    /// value `software` exactly, on the development channel.
    #[test]
    fn only_a_development_host_told_software_forces_the_software_encoder() {
        assert!(software_forced("development", Some(OsStr::new("software"))));
        assert!(!software_forced("development", None));
        assert!(!software_forced("development", Some(OsStr::new(""))));
        assert!(!software_forced(
            "development",
            Some(OsStr::new("hardware"))
        ));
        assert!(!software_forced(
            "development",
            Some(OsStr::new("Software"))
        ));
        assert!(!software_forced("release", Some(OsStr::new("software"))));
        assert!(mft_forced("development", Some(OsStr::new("mft"))));
        assert!(!mft_forced("development", None));
        assert!(!mft_forced("development", Some(OsStr::new("MFT"))));
        assert!(!mft_forced("release", Some(OsStr::new("mft"))));
    }

    /// Hardware stays preferred: the software encoder serves only where no hardware H.264
    /// encoder is found, or where a development build forces it; a forced host without it has
    /// none rather than the hardware encoder its tester asked it not to use.
    #[test]
    fn the_software_encoder_serves_only_where_no_hardware_one_is_found_or_it_is_forced() {
        let cases = [
            // (forced, hardware, software): chosen
            ((false, true, true), Some(Backend::Hardware)),
            ((false, true, false), Some(Backend::Hardware)),
            ((false, false, true), Some(Backend::Software)),
            ((false, false, false), None),
            ((true, true, true), Some(Backend::Software)),
            ((true, false, true), Some(Backend::Software)),
            ((true, true, false), None),
        ];
        for ((is_forced, hardware, software), chosen) in cases {
            assert_eq!(
                choose_backend(is_forced, || hardware, || software),
                chosen,
                "forced {is_forced}, hardware {hardware}, software {software}"
            );
        }
    }

    /// docs/direct.md §3.4: a host answers only with codecs its encoder produces; on the
    /// software encoder that is H.264 alone, whatever the hardware encoder codes
    /// (`offered_codecs`), and a host without an encoder offers none.
    #[test]
    fn a_host_on_the_software_encoder_offers_h264_alone() {
        let hardware = || vec![Codec::H264, Codec::Hevc, Codec::Av1];
        assert_eq!(
            offered_codecs(Some(Backend::Software), hardware),
            [Codec::H264]
        );
        assert_eq!(
            offered_codecs(Some(Backend::Hardware), hardware),
            [Codec::H264, Codec::Hevc, Codec::Av1]
        );
        assert_eq!(offered_codecs(None, hardware), []);
    }

    /// docs/direct.md §3.4: whatever codec the host answers with, the controller may choose and
    /// set on the encoder; one it answers with and then refuses to set would end the attempt.
    #[test]
    fn every_codec_the_encoder_codes_can_be_set_by_its_wire_codec() {
        for codec in [Codec::H264, Codec::Hevc, Codec::Av1] {
            assert_eq!(encoder_codec(wire_codec(codec)), Some(codec), "{codec:?}");
        }
        assert_eq!(encoder_codec(VideoCodec::Hevc444), None);
    }

    /// A session on the software encoder is held to SOFTWARE_MAX_FPS: a cap of the quality
    /// policy below it holds, one above it or none is the ceiling, and capture's rate and the
    /// encoder's hint are held to it; on hardware only the wire's highest bounds the cap.
    #[test]
    fn the_software_encoder_is_held_to_its_frame_rate_ceiling_none_included() {
        assert_eq!(encoder_max_fps(Backend::Software, 0), SOFTWARE_MAX_FPS);
        assert_eq!(encoder_max_fps(Backend::Software, 120), SOFTWARE_MAX_FPS);
        assert_eq!(encoder_max_fps(Backend::Software, 24), 24);
        assert_eq!(encoder_max_fps(Backend::Hardware, 0), 0);
        assert_eq!(encoder_max_fps(Backend::Hardware, 300), MAX_EXPECTED_FPS);
        assert_eq!(bounded_rate(Some(Backend::Software), 120), SOFTWARE_MAX_FPS);
        assert_eq!(bounded_rate(Some(Backend::Software), 24), 24);
        assert_eq!(
            bounded_rate(Some(Backend::Software), 0),
            0,
            "unknown stays unknown"
        );
        assert_eq!(bounded_rate(Some(Backend::Hardware), 120), 120);
    }

    /// The release review's L1: only a development host reads the fault from its environment;
    /// a release host, and one built for no channel, never asks.
    #[test]
    fn only_a_development_host_reads_its_fault_from_the_environment() {
        let value = || Some("encoder_fail:5".to_owned());
        assert_eq!(
            fault_value_on("development", value).as_deref(),
            Some("encoder_fail:5")
        );
        for channel in ["release", ""] {
            assert_eq!(
                fault_value_on(channel, || panic!("a {channel:?} host read its fault")),
                None
            );
        }
    }

    /// Marks the run of this test binary that the release-channel test below starts.
    const VARIABLES_CHILD: &str = "RDX_WINDOWS_DEVELOPMENT_VARIABLES_CHILD";

    /// The release review's L1 and M1, and the forced software encoder (docs/direct.md §8.6),
    /// as this build reads its own environment. With every development variable set to a value
    /// a development host acts on (a fault, `RDX_DIRECT_MEDIA_ENCODER=software`,
    /// `RDX_DIRECT_MEDIA=0`), a host built for any channel but development takes no fault, is
    /// not forced onto the software encoder, and serves version 2 sessions as the release switch says (on: wherever it has an encoder, the
    /// `0` notwithstanding; that it answers a request only while it holds its identity is
    /// `answers_direct_now`'s, tested apart). A development host acts on each. The variables are set only in a run of their own, this test alone in this binary,
    /// so that no other test reads them. Its release run is `remote_check.py --machine windows
    /// --channel release`.
    #[test]
    fn a_release_host_honours_no_development_variable() {
        if std::env::var_os(VARIABLES_CHILD).is_some() {
            the_development_variables_as_this_build_reads_them();
            return;
        }
        let path = concat!(
            module_path!(),
            "::a_release_host_honours_no_development_variable"
        );
        // libtest names a test without its crate.
        let (_crate, name) = path.split_once("::").unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--test-threads=1"])
            .env(VARIABLES_CHILD, "1")
            .env(rdx_win_desktop::direct::FAULT_VARIABLE, "encoder_fail:5")
            .env(ENCODER_VARIABLE, "software")
            .env(PREFERENCE_VARIABLE, "0")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stdout}{stderr}");
        assert!(stdout.contains("1 passed"), "the run ran no test: {stdout}");
    }

    fn the_development_variables_as_this_build_reads_them() {
        let is_development = rdx_control::CHANNEL == "development";
        let fault = Fault {
            kind: FaultKind::EncoderFail,
            after_us: 5 * MS,
        };
        assert_eq!(fault_preference(), is_development.then_some(Ok(fault)));
        assert_eq!(software_forced_here(), is_development);
        let switch = !is_development && crate::direct_media::RELEASE_SERVES_DIRECT_SESSIONS;
        assert_eq!(
            crate::direct_media::serves_direct_sessions(),
            cfg!(feature = "windows-direct-session") && switch && DirectEncoder::available()
        );
    }

    #[test]
    fn only_the_value_0_turns_the_development_preference_off() {
        assert!(preferred(None));
        assert!(preferred(Some(OsStr::new("1"))));
        assert!(preferred(Some(OsStr::new(""))));
        assert!(!preferred(Some(OsStr::new("0"))));
    }

    /// A host built without `windows-direct-session` never answers `direct`, whatever its
    /// environment says.
    #[cfg(not(feature = "windows-direct-session"))]
    #[test]
    fn a_host_built_without_the_feature_never_serves_direct_sessions() {
        assert!(!crate::direct_media::serves_direct_sessions());
    }

    /// docs/direct.md §3.9: a Windows host answers `bind_failed` when the port is taken and
    /// never falls back to an ephemeral port, which no firewall rule names.
    #[test]
    fn a_windows_host_never_falls_back_to_an_ephemeral_port() {
        let capture = Arc::new(DirectCapture::default());
        let config = super::super::host_config(&capture, SenderWake::default(), None, false);
        assert!(!config.ephemeral_fallback);
        assert_eq!(config.preferred_port, rdx_control::PUBLIC_PORT);
    }

    #[test]
    fn a_windows_host_parses_its_own_fault_kinds() {
        let kinds = [
            ("encoder_fail:5", FaultKind::EncoderFail),
            ("encoder_stall:5", FaultKind::EncoderStall),
            ("starve:5", FaultKind::Starve),
            ("access_lost:5", FaultKind::AccessLost),
        ];
        for (value, kind) in kinds {
            let fault = parse_fault(value).unwrap();
            assert_eq!((fault.kind, fault.after_us), (kind, 5_000), "{value}");
        }
        assert_eq!(parse_fault("starve"), None);
        assert_eq!(parse_fault("access_lost:x"), None);
        assert_eq!(parse_fault("starving:5"), None);
    }
}
