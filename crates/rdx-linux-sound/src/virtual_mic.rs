//! Linux host virtual microphone (docs/superpowers/specs/2026-12-17-microphone-forwarding-design.md §6.2).
//!
//! Primary backend: runtime `dlopen("libpipewire-0.3.so.0")` (`RTLD_NOW | RTLD_LOCAL`, zero
//! compile-time linking) creating a client-owned `pw_stream` (`PW_DIRECTION_OUTPUT`,
//! `media.class = "Audio/Source"`, `node.virtual = "true"`, without `PW_STREAM_FLAG_AUTOCONNECT`).
//! Because the stream has no sink ports, digital loopback into `@DEFAULT_MONITOR@` is structurally
//! impossible, and PipeWire purges the node automatically on disconnect or `SIGKILL`.
//!
//! Fallback backend (pure PulseAudio without PipeWire): runtime `dlopen("libpulse.so.0")` loading
//! `module-null-sink` (`priority.session=0`) + `module-remap-source` (`master=<sink>.monitor`),
//! with an explicit loopback guard refusing injection if `@DEFAULT_SINK@` resolves to the null
//! sink and startup sweep of orphaned `rdx_mic_*` modules.
//!
//! All platform-independent protocol/POD layout, policy, default-source journal/restore state
//! machine, loopback guard, RT audio gate, and suspended-node drain logic live directly in this
//! module and compile and run tests on every platform (including macOS).

#[cfg(target_os = "linux")]
mod pipewire;
#[cfg(target_os = "linux")]
mod pulse_fallback;

use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};

/// Required virtual microphone sample rate (48 kHz, matching Opus and RDX host audio).
pub const VIRTUAL_MIC_SAMPLE_RATE: u32 = 48_000;
/// Required virtual microphone channel count (mono).
pub const VIRTUAL_MIC_CHANNELS: u8 = 1;
/// PipeWire node name for the RDX virtual microphone.
pub const VIRTUAL_MIC_NODE_NAME: &str = "rdx-virtual-mic";
/// Default human-facing device description shown in Linux mixers and apps.
pub const VIRTUAL_MIC_DESCRIPTION: &str = "RDX Microphone";
/// Prefix used for PulseAudio fallback null sinks (also matched during startup sweep & loopback guard).
pub const PULSE_SINK_PREFIX: &str = "rdx_mic_sink_";
/// Prefix used for PulseAudio fallback remapped sources (matched during startup sweep).
pub const PULSE_SOURCE_PREFIX: &str = "rdx_mic_src_";
/// Runtime-only PipeWire metadata key switched for default source (never `default.configured.audio.source`).
pub const PW_METADATA_DEFAULT_SOURCE_KEY: &str = "default.audio.source";
/// Runtime state filename stored inside `/run/user/<euid>/rdx-<channel>/`.
pub const DEFAULT_SOURCE_STATE_FILE: &str = "virtmic-default.state";
/// Maximum runtime state file size accepted (fail closed above this bound).
const MAX_STATE_FILE_BYTES: usize = 4_096;
/// Current schema version of the Linux runtime default-source state file.
const STATE_SCHEMA_VERSION: u32 = 1;

/// 5 ms linear fade-to-zero ramp length at 48 kHz (240 samples).
pub const FADE_RAMP_SAMPLES: usize = (VIRTUAL_MIC_SAMPLE_RATE as usize) / 200;
/// 10 ms frame count at 48 kHz mono.
pub const FRAME_10MS_SAMPLES: usize = (VIRTUAL_MIC_SAMPLE_RATE as usize) / 100;
/// Threshold without RT `on_process` callbacks before the monitor drains stale queued frames.
pub const SUSPENDED_DRAIN_THRESHOLD_US: i64 = 60_000;
/// Minimum cadence between suspended-node drains.
pub const SUSPENDED_DRAIN_INTERVAL_US: i64 = 20_000;

// ---- PipeWire 0.3 / SPA ABI constants (verified against PipeWire 0.3 / SPA headers) ----

/// `SPA_DIRECTION_OUTPUT` / `PW_DIRECTION_OUTPUT` (client produces audio into the graph).
pub const PW_DIRECTION_OUTPUT: u32 = 1;
/// `PW_STREAM_FLAG_AUTOCONNECT` (must NEVER be set on RDX's virtual microphone).
pub const PW_STREAM_FLAG_AUTOCONNECT: u32 = 1 << 0;
/// `PW_STREAM_FLAG_MAP_BUFFERS` (map shared buffer memory into client address space).
pub const PW_STREAM_FLAG_MAP_BUFFERS: u32 = 1 << 2;
/// `PW_STREAM_FLAG_RT_PROCESS` (run `on_process` on PipeWire's real-time data thread).
pub const PW_STREAM_FLAG_RT_PROCESS: u32 = 1 << 4;
/// Flags passed to `pw_stream_connect` (explicitly excluding `PW_STREAM_FLAG_AUTOCONNECT`).
pub const PW_VIRTUAL_MIC_STREAM_FLAGS: u32 = PW_STREAM_FLAG_MAP_BUFFERS | PW_STREAM_FLAG_RT_PROCESS;

pub const SPA_TYPE_ID: u32 = 3;
pub const SPA_TYPE_INT: u32 = 4;
pub const SPA_TYPE_OBJECT: u32 = 15;
pub const SPA_TYPE_CHOICE: u32 = 19;
/// `SPA_TYPE_OBJECT_Format` (`SPA_TYPE_OBJECT_START (0x40000) + 3` in `<spa/utils/type.h>`).
pub const SPA_TYPE_OBJECT_FORMAT: u32 = 0x0004_0003;

pub const SPA_PARAM_ENUM_FORMAT: u32 = 3;
pub const SPA_PARAM_FORMAT: u32 = 4;

pub const SPA_FORMAT_MEDIA_TYPE: u32 = 1;
pub const SPA_FORMAT_MEDIA_SUBTYPE: u32 = 2;
pub const SPA_FORMAT_AUDIO_FORMAT: u32 = 0x0001_0001;
pub const SPA_FORMAT_AUDIO_RATE: u32 = 0x0001_0003;
pub const SPA_FORMAT_AUDIO_CHANNELS: u32 = 0x0001_0004;

pub const SPA_MEDIA_TYPE_AUDIO: u32 = 1;
pub const SPA_MEDIA_SUBTYPE_RAW: u32 = 1;

pub const SPA_CHOICE_ENUM: u32 = 3;

/// `SPA_AUDIO_FORMAT_S16_LE` (`0x100 + 3`).
pub const SPA_AUDIO_FORMAT_S16_LE: u32 = 0x0103;
/// `SPA_AUDIO_FORMAT_F32_LE` (`0x100 + 27`).
pub const SPA_AUDIO_FORMAT_F32_LE: u32 = 0x011b;

/// Returns `true` if a PipeWire runtime library version string (from `pw_get_library_version()`)
/// is `>= 0.3.50`, where `struct pw_buffer` gained the `requested` field at offset 24.
/// Fails closed (`false`) on empty or unparseable version strings so older PipeWire builds
/// (e.g. 0.3.48 with a 24-byte `pw_buffer`) never suffer an out-of-bounds read.
pub fn pipewire_version_supports_buffer_requested(version: &str) -> bool {
    let mut parts = version.trim().split('.');
    let parse_leading_u32 = |part: &str| -> Option<u32> {
        let len = part.bytes().take_while(u8::is_ascii_digit).count();
        (len > 0).then(|| part[..len].parse::<u32>().ok()).flatten()
    };
    let (Some(major), Some(minor), Some(micro)) = (
        parts.next().and_then(parse_leading_u32),
        parts.next().and_then(parse_leading_u32),
        parts.next().and_then(parse_leading_u32),
    ) else {
        return false;
    };
    (major, minor, micro) >= (0, 3, 50)
}

/// Negotiated PCM sample format on the PipeWire `pw_stream`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipeWireSampleFormat {
    F32Le,
    S16Le,
}

impl PipeWireSampleFormat {
    pub const fn bytes_per_sample(self) -> usize {
        match self {
            Self::F32Le => 4,
            Self::S16Le => 2,
        }
    }

    pub const fn from_spa_id(id: u32) -> Option<Self> {
        match id {
            SPA_AUDIO_FORMAT_F32_LE => Some(Self::F32Le),
            SPA_AUDIO_FORMAT_S16_LE => Some(Self::S16Le),
            _ => None,
        }
    }
}

/// Which Linux virtual microphone backend is available or running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VirtualMicBackendKind {
    PipeWire,
    PulseFallback,
}

/// Read-only, non-prompting availability reported by [`probe`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VirtualMicAvailability {
    Available {
        kind: VirtualMicBackendKind,
        device_name: String,
    },
    BackendUnavailable {
        reason: String,
    },
}

/// Backend selection preference when opening or probing the Linux virtual microphone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BackendPreference {
    /// Prefer native PipeWire (`libpipewire-0.3.so.0`), falling back to PulseAudio (`libpulse.so.0`).
    #[default]
    Auto,
    /// Require native PipeWire only.
    PipeWireOnly,
    /// Require pure-PulseAudio fallback only.
    PulseFallbackOnly,
}

/// Configuration for opening a Linux virtual microphone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VirtualMicConfig {
    /// Must be `48_000`.
    pub sample_rate: u32,
    /// Must be `1` (mono).
    pub channels: u8,
    /// Whether arming switches the runtime default audio source and restores it on close.
    pub auto_switch_default: bool,
    /// Optional explicit runtime directory for crash-safe default-source state persistence.
    /// When `None`, resolves to `/run/user/<euid>/rdx-<channel>` (with `/tmp/rdx-<euid>-<channel>`
    /// fallback if `/run/user/<euid>` is absent or not private to this account).
    pub runtime_dir: Option<PathBuf>,
    /// RDX channel label (`"development"` or `"release"`) used when `runtime_dir` is `None`.
    pub channel: String,
    /// Human-readable device description shown in OS mixers (defaults to `"RDX Microphone"`).
    pub description: String,
    /// Backend selection policy.
    pub preference: BackendPreference,
}

impl Default for VirtualMicConfig {
    fn default() -> Self {
        Self {
            sample_rate: VIRTUAL_MIC_SAMPLE_RATE,
            channels: VIRTUAL_MIC_CHANNELS,
            auto_switch_default: true,
            runtime_dir: None,
            channel: "release".into(),
            description: VIRTUAL_MIC_DESCRIPTION.into(),
            preference: BackendPreference::Auto,
        }
    }
}

impl VirtualMicConfig {
    pub fn validate(&self) -> Result<(), VirtualMicError> {
        if self.sample_rate != VIRTUAL_MIC_SAMPLE_RATE {
            return Err(VirtualMicError::InvalidConfig(
                "virtual microphone requires 48000 Hz sample rate",
            ));
        }
        if self.channels != VIRTUAL_MIC_CHANNELS {
            return Err(VirtualMicError::InvalidConfig(
                "virtual microphone requires 1 channel (mono)",
            ));
        }
        if self.description.is_empty()
            || self.description.len() > 128
            || self.description.bytes().any(|b| b < 0x20 || b == 0x7f)
        {
            return Err(VirtualMicError::InvalidConfig(
                "virtual microphone description must be printable non-empty ASCII/UTF-8",
            ));
        }
        if self.runtime_dir.is_none()
            && (self.channel.is_empty()
                || !self
                    .channel
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
        {
            return Err(VirtualMicError::InvalidConfig(
                "channel name must be non-empty ASCII alphanumeric, '-' or '_'",
            ));
        }
        Ok(())
    }
}

/// Scalars-only sink telemetry (never contains audio samples or user speech).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VirtualMicSinkStats {
    pub frames_written: u64,
    pub underruns: u64,
    pub suspended_drains: u64,
    pub callbacks: u64,
    pub active_readers: u32,
    pub streaming: bool,
    pub default_switched: bool,
}

/// Why opening, probing, or operating the Linux virtual microphone failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VirtualMicError {
    InvalidConfig(&'static str),
    LibraryUnavailable(&'static str),
    ServerUnavailable(&'static str),
    StreamFailed(&'static str),
    /// Pure-PulseAudio fallback refused injection because `@DEFAULT_SINK@` resolved to RDX's null sink.
    LoopbackGuardRefused,
    ThreadFailed,
    Timeout,
    UnsupportedPlatform,
}

impl fmt::Display for VirtualMicError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(msg) => write!(f, "invalid virtual microphone config: {msg}"),
            Self::LibraryUnavailable(msg) => write!(f, "audio client library unavailable: {msg}"),
            Self::ServerUnavailable(msg) => write!(f, "audio server unavailable: {msg}"),
            Self::StreamFailed(msg) => write!(f, "virtual microphone stream failed: {msg}"),
            Self::LoopbackGuardRefused => f.write_str(
                "refused PulseAudio virtual mic injection because default sink resolved to RDX null sink",
            ),
            Self::ThreadFailed => f.write_str("virtual microphone worker thread failed to start"),
            Self::Timeout => f.write_str("virtual microphone did not open within its timeout"),
            Self::UnsupportedPlatform => {
                f.write_str("Linux virtual microphone is only supported on Linux")
            }
        }
    }
}

impl std::error::Error for VirtualMicError {}

/// Real-time audio pull source for the Linux virtual microphone.
///
/// **RT Safety Contract (`PW_STREAM_FLAG_RT_PROCESS`):** [`Self::render_f32`] runs inside
/// PipeWire's real-time audio callback (subject to Linux kernel `RLIMIT_RTTIME`). Implementations
/// MUST be strictly lock-free, allocation-free, syscall-free, and panic-free, outputting exact
/// `0.0f` on underrun or mute.
pub trait VirtualMicSource: Send + 'static {
    /// Fill `out` with 48 kHz mono `f32` samples in `[-1.0, 1.0]` for the monotonic output
    /// timestamp `output_time_us`.
    fn render_f32(&mut self, out: &mut [f32], output_time_us: i64);

    /// Drain stale buffered frames while the PipeWire node is suspended (no app recording and
    /// `on_process` not ticking) so opening an app mid-session never replays stale speech.
    ///
    /// Called exclusively from the non-RT monitor thread with atomic mutual exclusion against
    /// `render_f32`. Default discards one 20 ms window via `render_f32`.
    fn drain_suspended(&mut self, now_us: i64) {
        let mut discard = [0.0f32; FRAME_10MS_SAMPLES * 2];
        self.render_f32(&mut discard, now_us);
    }
}

/// Closure adapter implementing [`VirtualMicSource`] for callers that pass a pull closure
/// (e.g. wrapping `rdx_direct_audio::mic::MicBuffer::render_into`).
pub struct ClosureMicSource<F> {
    render: F,
}

impl<F> ClosureMicSource<F>
where
    F: FnMut(&mut [f32], i64) + Send + 'static,
{
    pub fn new(render: F) -> Self {
        Self { render }
    }
}

impl<F> VirtualMicSource for ClosureMicSource<F>
where
    F: FnMut(&mut [f32], i64) + Send + 'static,
{
    fn render_f32(&mut self, out: &mut [f32], output_time_us: i64) {
        (self.render)(out, output_time_us);
    }
}

// ---- PipeWire SPA POD EnumFormat builder & Format parser (portable, zero-alloc) ----

/// Fixed-size, 8-byte-aligned SPA POD `SPA_PARAM_EnumFormat` object advertising
/// 48 kHz mono raw audio supporting `SPA_AUDIO_FORMAT_F32_LE` (default) and `SPA_AUDIO_FORMAT_S16_LE`.
#[repr(C, align(8))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpaAudioEnumFormatPod {
    words: [u32; 40],
    byte_len: usize,
}

impl SpaAudioEnumFormatPod {
    /// Constructs a strictly 8-byte-aligned `SPA_PARAM_EnumFormat` POD for `sample_rate` and `channels`.
    pub fn build(sample_rate: u32, channels: u8) -> Self {
        let mut words = [0u32; 40];
        let mut idx = 0usize;

        // Reserve space for outer `struct spa_pod { size, type }`.
        let pod_header_idx = idx;
        words[idx] = 0; // patched at end
        words[idx + 1] = SPA_TYPE_OBJECT;
        idx += 2;

        // `struct spa_pod_object_body { type, id }`
        words[idx] = SPA_TYPE_OBJECT_FORMAT;
        words[idx + 1] = SPA_PARAM_ENUM_FORMAT;
        idx += 2;

        // Helper: append an 8-byte-aligned 4-byte scalar property (24 bytes = 6 u32 words).
        let push_scalar = |buf: &mut [u32], pos: &mut usize, key: u32, val_type: u32, val: u32| {
            buf[*pos] = key;
            buf[*pos + 1] = 0; // flags
            buf[*pos + 2] = 4; // value.size
            buf[*pos + 3] = val_type;
            buf[*pos + 4] = val;
            buf[*pos + 5] = 0; // 4-byte tail padding to SPA_POD_ALIGN (8)
            *pos += 6;
        };

        // 1. SPA_FORMAT_mediaType = Id(SPA_MEDIA_TYPE_audio)
        push_scalar(
            &mut words,
            &mut idx,
            SPA_FORMAT_MEDIA_TYPE,
            SPA_TYPE_ID,
            SPA_MEDIA_TYPE_AUDIO,
        );
        // 2. SPA_FORMAT_mediaSubtype = Id(SPA_MEDIA_SUBTYPE_raw)
        push_scalar(
            &mut words,
            &mut idx,
            SPA_FORMAT_MEDIA_SUBTYPE,
            SPA_TYPE_ID,
            SPA_MEDIA_SUBTYPE_RAW,
        );

        // 3. SPA_FORMAT_AUDIO_format = Choice(Enum, Id: default=F32_LE, alts=[F32_LE, S16_LE])
        // `spa_pod_prop`: key(4), flags(4), value.size(4), value.type(4)
        // `spa_pod_choice_body`: choice_type(4), choice_flags(4), child.size(4), child.type(4),
        //                        values: [default, alt0, alt1] (12 bytes), pad(4 bytes)
        // Choice body byte size (unpadded): 8 (choice hdr) + 8 (child pod hdr) + 12 (3 * u32) = 28 bytes.
        words[idx] = SPA_FORMAT_AUDIO_FORMAT;
        words[idx + 1] = 0;
        words[idx + 2] = 28; // choice pod payload size
        words[idx + 3] = SPA_TYPE_CHOICE;
        words[idx + 4] = SPA_CHOICE_ENUM;
        words[idx + 5] = 0; // choice flags
        words[idx + 6] = 4; // child.size (sizeof(u32))
        words[idx + 7] = SPA_TYPE_ID; // child.type
        words[idx + 8] = SPA_AUDIO_FORMAT_F32_LE; // default
        words[idx + 9] = SPA_AUDIO_FORMAT_F32_LE; // alt 1
        words[idx + 10] = SPA_AUDIO_FORMAT_S16_LE; // alt 2
        words[idx + 11] = 0; // 4-byte padding to 8-byte alignment
        idx += 12;

        // 4. SPA_FORMAT_AUDIO_rate = Int(sample_rate)
        push_scalar(
            &mut words,
            &mut idx,
            SPA_FORMAT_AUDIO_RATE,
            SPA_TYPE_INT,
            sample_rate,
        );
        // 5. SPA_FORMAT_AUDIO_channels = Int(channels)
        push_scalar(
            &mut words,
            &mut idx,
            SPA_FORMAT_AUDIO_CHANNELS,
            SPA_TYPE_INT,
            u32::from(channels),
        );

        let total_bytes = idx * 4;
        // `pod.size` excludes the 8-byte `struct spa_pod` header itself.
        words[pod_header_idx] = (total_bytes - 8) as u32;

        Self {
            words,
            byte_len: total_bytes,
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: `self.words` is a contiguous `[u32; 40]` with `self.byte_len <= 160`.
        unsafe { std::slice::from_raw_parts(self.words.as_ptr().cast::<u8>(), self.byte_len) }
    }

    #[cfg(target_os = "linux")]
    pub fn as_pod_ptr(&self) -> *const std::ffi::c_void {
        self.words.as_ptr().cast::<std::ffi::c_void>()
    }
}

/// Parses a `SPA_PARAM_Format` / `SPA_PARAM_EnumFormat` POD byte slice to extract the negotiated
/// [`PipeWireSampleFormat`]. Returns `None` on malformed, truncated, or unsupported PODs.
pub fn parse_negotiated_audio_format(pod: &[u8]) -> Option<PipeWireSampleFormat> {
    let read_u32 = |offset: usize| -> Option<u32> {
        let bytes: [u8; 4] = pod.get(offset..offset + 4)?.try_into().ok()?;
        Some(u32::from_ne_bytes(bytes))
    };

    // Outer `spa_pod` (8 B) + `spa_pod_object_body` (8 B).
    let pod_size = read_u32(0)? as usize;
    let pod_type = read_u32(4)?;
    if pod_type != SPA_TYPE_OBJECT {
        return None;
    }
    let end = 8usize.checked_add(pod_size)?;
    if end > pod.len() || pod_size < 8 {
        return None;
    }
    let obj_type = read_u32(8)?;
    if obj_type != SPA_TYPE_OBJECT_FORMAT {
        return None;
    }

    let mut offset = 16usize;
    while offset + 16 <= end {
        let key = read_u32(offset)?;
        let val_size = read_u32(offset + 8)? as usize;
        let val_type = read_u32(offset + 12)?;
        let val_start = offset + 16;
        let val_end = val_start.checked_add(val_size)?;
        if val_end > end {
            return None;
        }
        if key == SPA_FORMAT_AUDIO_FORMAT {
            if val_type == SPA_TYPE_ID && val_size >= 4 {
                return PipeWireSampleFormat::from_spa_id(read_u32(val_start)?);
            }
            if val_type == SPA_TYPE_CHOICE && val_size >= 20 {
                // `spa_pod_choice_body`: choice_type(4), choice_flags(4), child.size(4),
                // child.type(4), default_val(4).
                let child_type = read_u32(val_start + 12)?;
                if child_type == SPA_TYPE_ID {
                    return PipeWireSampleFormat::from_spa_id(read_u32(val_start + 16)?);
                }
            }
        }
        // Advance to next 8-byte-aligned property.
        let padded = (val_size.checked_add(7)?) & !7;
        offset = val_start.checked_add(padded)?;
    }
    None
}

// ---- PipeWire stream properties & metadata JSON helpers ----

/// Builds the exact PipeWire `pw_stream` property key/value pairs for RDX's virtual microphone.
pub fn pipewire_stream_properties(config: &VirtualMicConfig) -> Vec<(&'static str, String)> {
    vec![
        ("media.type", "Audio".into()),
        ("media.category", "Capture".into()),
        ("media.class", "Audio/Source".into()),
        ("node.name", VIRTUAL_MIC_NODE_NAME.into()),
        ("node.description", config.description.clone()),
        ("node.virtual", "true".into()),
        ("audio.rate", config.sample_rate.to_string()),
        ("audio.channels", config.channels.to_string()),
        ("audio.position", "[ MONO ]".into()),
    ]
}

/// Formats a PipeWire `Spa:String:JSON` metadata value (`{"name":"<node>"}`) for
/// `default.audio.source`. Rejects empty names or names containing control characters.
pub fn format_pw_metadata_node_json(node_name: &str) -> Option<String> {
    if node_name.is_empty()
        || node_name.len() > 256
        || node_name.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return None;
    }
    let mut out = String::with_capacity(node_name.len() + 14);
    out.push_str("{\"name\":\"");
    for ch in node_name.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c => out.push(c),
        }
    }
    out.push_str("\"}");
    Some(out)
}

/// Parses a PipeWire `Spa:String:JSON` metadata value (e.g. `{ "name": "alsa_input..." }`)
/// and extracts the `"name"` string. Returns `None` on invalid or empty JSON.
pub fn parse_pw_metadata_node_json(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut i = skip_ws(bytes, 0);
    if *bytes.get(i)? != b'{' {
        return None;
    }
    i += 1;
    loop {
        i = skip_ws(bytes, i);
        let b = *bytes.get(i)?;
        if b == b'}' {
            return None;
        }
        let (key, next) = parse_json_string(bytes, i)?;
        i = skip_ws(bytes, next);
        if *bytes.get(i)? != b':' {
            return None;
        }
        i = skip_ws(bytes, i + 1);
        if key == "name" {
            let (val, after) = parse_json_string(bytes, i)?;
            let tail = skip_ws(bytes, after);
            // Allow trailing comma/other keys or closing brace.
            let next_b = *bytes.get(tail)?;
            if next_b != b'}' && next_b != b',' {
                return None;
            }
            return (!val.is_empty()).then_some(val);
        }
        // Skip another string value or primitive until `,` or `}`.
        if *bytes.get(i)? == b'"' {
            let (_, after) = parse_json_string(bytes, i)?;
            i = after;
        } else {
            while i < bytes.len() && bytes[i] != b',' && bytes[i] != b'}' {
                i += 1;
            }
        }
        i = skip_ws(bytes, i);
        match *bytes.get(i)? {
            b',' => i += 1,
            b'}' => return None,
            _ => return None,
        }
    }
}

fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn parse_json_string(bytes: &[u8], start: usize) -> Option<(String, usize)> {
    if *bytes.get(start)? != b'"' {
        return None;
    }
    let mut i = start + 1;
    let mut out = String::new();
    while i < bytes.len() {
        match bytes[i] {
            b'"' => return Some((out, i + 1)),
            b'\\' => {
                i += 1;
                let esc = *bytes.get(i)?;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    _ => return None,
                }
                i += 1;
            }
            c if c < 0x20 => return None,
            _ => {
                let s = std::str::from_utf8(&bytes[i..]).ok()?;
                let ch = s.chars().next()?;
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    None
}

// ---- Default-source runtime state file & crash-safe restore policy ----

static STATE_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Persisted under `/run/user/<euid>/rdx-<channel>/virtmic-default.state` so crash recovery and
/// clean close know the prior default source without touching `default.configured.audio.source`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DefaultSourceState {
    pub backend: VirtualMicBackendKind,
    pub previous_default_source: Option<String>,
    pub virtual_source_name: String,
    pub host_pid: u32,
    /// Linux `/proc/<pid>/stat` field 22 (`starttime`, clock ticks since boot) for PID-reuse
    /// detection during orphan reconciliation. Optional for backward compatibility.
    pub host_start_time_ticks: Option<u64>,
}

/// Parsed process identity from Linux `/proc/<pid>/stat`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcStatIdentity {
    pub comm: String,
    pub state: char,
    pub start_time_ticks: u64,
}

/// Parses Linux `/proc/<pid>/stat` (safely handling spaces and parentheses inside `(comm)`).
pub fn parse_proc_stat(raw: &str) -> Option<ProcStatIdentity> {
    let open = raw.find('(')?;
    let close = raw.rfind(')')?;
    if close <= open {
        return None;
    }
    let comm = raw[open + 1..close].to_string();
    let rest = raw.get(close + 1..)?;
    let mut fields = rest.split_ascii_whitespace();
    let state = fields.next()?.chars().next()?;
    // Field 3 is `state` (consumed above); field 22 is `starttime` (18 fields after `state`).
    let start_time_ticks = fields.nth(18)?.parse::<u64>().ok()?;
    Some(ProcStatIdentity {
        comm,
        state,
        start_time_ticks,
    })
}

/// Returns `true` when `stat` represents a live (non-zombie) RDX host matching `expected_start_time_ticks`
/// (when recorded) or an RDX binary `comm` name (for legacy state files / PulseAudio module names).
pub fn is_proc_live_host(stat: &ProcStatIdentity, expected_start_time_ticks: Option<u64>) -> bool {
    if matches!(stat.state, 'Z' | 'X' | 'x') {
        return false;
    }
    match expected_start_time_ticks {
        Some(expected) => stat.start_time_ticks == expected,
        None => stat.comm == "rdx" || stat.comm.starts_with("rdx-"),
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn current_proc_start_time_ticks() -> Option<u64> {
    let raw = fs::read_to_string("/proc/self/stat").ok()?;
    parse_proc_stat(&raw).map(|id| id.start_time_ticks)
}

#[cfg(target_os = "linux")]
pub(crate) fn is_live_linux_host(pid: u32, expected_start_time_ticks: Option<u64>) -> bool {
    use std::os::unix::fs::MetadataExt;
    if pid == 0 {
        return false;
    }
    let proc_dir = PathBuf::from(format!("/proc/{pid}"));
    // SAFETY: `geteuid` is always safe and side-effect-free.
    let euid = unsafe { libc::geteuid() };
    let Ok(meta) = fs::metadata(&proc_dir) else {
        return false;
    };
    if meta.uid() != euid {
        return false;
    }
    let Ok(raw) = fs::read_to_string(proc_dir.join("stat")) else {
        return false;
    };
    parse_proc_stat(&raw).is_some_and(|id| is_proc_live_host(&id, expected_start_time_ticks))
}

#[cfg(target_os = "linux")]
fn is_state_owner_alive(state: &DefaultSourceState) -> bool {
    if state.host_pid == std::process::id() {
        return match (state.host_start_time_ticks, current_proc_start_time_ticks()) {
            (Some(saved), Some(curr)) => saved == curr,
            _ => false,
        };
    }
    is_live_linux_host(state.host_pid, state.host_start_time_ticks)
}

/// Decision produced when restoring the default source on clean close or orphan reconciliation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RestoreDecision {
    /// Current default is still RDX's virtual mic and we have a distinct saved prior source.
    RestoreTo(String),
    /// Current default is still RDX's virtual mic, and there was no prior explicit runtime override
    /// (clear the runtime metadata key so WirePlumber reverts to its automatic/configured mic).
    ClearOverride,
    /// User manually switched default mic mid-session (or current default is already different);
    /// do not overwrite their choice.
    KeepCurrent,
}

/// Pure restore policy: restores ONLY when `current_default == Some(our_source)`.
pub fn decide_default_restore(
    saved_previous: Option<&str>,
    our_source: &str,
    current_default: Option<&str>,
) -> RestoreDecision {
    if current_default != Some(our_source) {
        return RestoreDecision::KeepCurrent;
    }
    match saved_previous.filter(|prev| !prev.is_empty() && *prev != our_source) {
        Some(prev) => RestoreDecision::RestoreTo(prev.to_string()),
        None => RestoreDecision::ClearOverride,
    }
}

impl DefaultSourceState {
    pub fn serialize(&self) -> Result<String, io::Error> {
        if self.virtual_source_name.is_empty()
            || self.virtual_source_name.contains('\n')
            || self.virtual_source_name.contains('\r')
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid virtual source name",
            ));
        }
        if let Some(prev) = &self.previous_default_source {
            if prev.contains('\n') || prev.contains('\r') {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid previous default source name",
                ));
            }
        }
        let backend = match self.backend {
            VirtualMicBackendKind::PipeWire => "pipewire",
            VirtualMicBackendKind::PulseFallback => "pulse",
        };
        let prev = self.previous_default_source.as_deref().unwrap_or("");
        let mut out = format!(
            "schema_version={STATE_SCHEMA_VERSION}\nbackend={backend}\nhost_pid={}\nvirtual_source={}\nprevious_default={prev}\n",
            self.host_pid, self.virtual_source_name
        );
        if let Some(ticks) = self.host_start_time_ticks {
            out.push_str(&format!("host_start_time={ticks}\n"));
        }
        Ok(out)
    }

    pub fn parse(raw: &str) -> Option<Self> {
        if raw.len() > MAX_STATE_FILE_BYTES {
            return None;
        }
        let mut schema_version: Option<u32> = None;
        let mut backend: Option<VirtualMicBackendKind> = None;
        let mut host_pid: Option<u32> = None;
        let mut virtual_source: Option<String> = None;
        let mut previous_default: Option<Option<String>> = None;
        let mut host_start_time_ticks: Option<u64> = None;

        for line in raw.lines() {
            if line.is_empty() {
                continue;
            }
            let (key, value) = line.split_once('=')?;
            match key {
                "schema_version" => schema_version = value.parse::<u32>().ok(),
                "backend" => {
                    backend = match value {
                        "pipewire" => Some(VirtualMicBackendKind::PipeWire),
                        "pulse" => Some(VirtualMicBackendKind::PulseFallback),
                        _ => return None,
                    };
                }
                "host_pid" => host_pid = value.parse::<u32>().ok(),
                "virtual_source" => {
                    if value.is_empty() || value.len() > 256 {
                        return None;
                    }
                    virtual_source = Some(value.to_string());
                }
                "previous_default" => {
                    if value.len() > 256 {
                        return None;
                    }
                    previous_default = Some((!value.is_empty()).then(|| value.to_string()));
                }
                "host_start_time" => {
                    if host_start_time_ticks.is_some() {
                        return None;
                    }
                    host_start_time_ticks = Some(value.parse::<u64>().ok()?);
                }
                _ => return None,
            }
        }

        if schema_version != Some(STATE_SCHEMA_VERSION) {
            return None;
        }
        Some(Self {
            backend: backend?,
            previous_default_source: previous_default?,
            virtual_source_name: virtual_source?,
            host_pid: host_pid?,
            host_start_time_ticks,
        })
    }
}

fn ensure_private_runtime_dir(runtime_dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(runtime_dir) {
        Ok(meta) => {
            if !meta.file_type().is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "runtime directory path is not a regular directory",
                ));
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(runtime_dir)?;
            }
            #[cfg(not(unix))]
            {
                fs::create_dir_all(runtime_dir)?;
            }
        }
        Err(err) => return Err(err),
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = fs::symlink_metadata(runtime_dir)?;
        if !meta.file_type().is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "runtime directory path is not a regular directory",
            ));
        }
        #[cfg(target_os = "linux")]
        {
            // SAFETY: `geteuid` is always safe and side-effect-free.
            let euid = unsafe { libc::geteuid() };
            if meta.uid() != euid {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "runtime directory is not owned by current user",
                ));
            }
        }
        if (meta.mode() & 0o077) != 0 {
            fs::set_permissions(runtime_dir, fs::Permissions::from_mode(0o700))?;
            let after = fs::symlink_metadata(runtime_dir)?;
            if !after.file_type().is_dir() || (after.mode() & 0o077) != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "runtime directory permissions are not private (0700)",
                ));
            }
        }
    }
    Ok(())
}

/// Atomically writes `state` to `<runtime_dir>/virtmic-default.state` with private permissions,
/// rejecting symlinked runtime directories and cleaning up temporary files on error.
pub fn write_default_source_state(
    runtime_dir: &Path,
    state: &DefaultSourceState,
) -> io::Result<PathBuf> {
    let serialized = state.serialize()?;
    ensure_private_runtime_dir(runtime_dir)?;
    let target = runtime_dir.join(DEFAULT_SOURCE_STATE_FILE);
    let seq = STATE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = runtime_dir.join(format!(
        "{DEFAULT_SOURCE_STATE_FILE}.tmp.{}.{seq}",
        std::process::id()
    ));

    let write_res = (|| -> io::Result<()> {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
            #[cfg(target_os = "linux")]
            opts.custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = opts.open(&tmp)?;
        file.write_all(serialized.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, &target)?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(target)
}

/// Reads and parses `<runtime_dir>/virtmic-default.state`, failing closed (`None`) on missing,
/// symlinked, wrong-owner, oversized, or malformed files.
pub fn read_default_source_state(runtime_dir: &Path) -> Option<DefaultSourceState> {
    let dir_meta = fs::symlink_metadata(runtime_dir).ok()?;
    if !dir_meta.file_type().is_dir() {
        return None;
    }
    #[cfg(target_os = "linux")]
    {
        use std::io::Read;
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        // SAFETY: `geteuid` is always safe and side-effect-free.
        let euid = unsafe { libc::geteuid() };
        if dir_meta.uid() != euid {
            return None;
        }
        let path = runtime_dir.join(DEFAULT_SOURCE_STATE_FILE);
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .ok()?;
        let meta = file.metadata().ok()?;
        if !meta.file_type().is_file()
            || meta.uid() != euid
            || meta.len() > MAX_STATE_FILE_BYTES as u64
        {
            return None;
        }
        let mut raw = String::new();
        file.take((MAX_STATE_FILE_BYTES + 1) as u64)
            .read_to_string(&mut raw)
            .ok()?;
        DefaultSourceState::parse(&raw)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let path = runtime_dir.join(DEFAULT_SOURCE_STATE_FILE);
        let meta = fs::symlink_metadata(&path).ok()?;
        if !meta.file_type().is_file() || meta.len() > MAX_STATE_FILE_BYTES as u64 {
            return None;
        }
        let raw = fs::read_to_string(&path).ok()?;
        DefaultSourceState::parse(&raw)
    }
}

/// Removes `<runtime_dir>/virtmic-default.state` if present.
pub fn clear_default_source_state(runtime_dir: &Path) {
    let path = runtime_dir.join(DEFAULT_SOURCE_STATE_FILE);
    let _ = fs::remove_file(path);
}

/// Resolves the runtime state directory for `config` (matching `rdx-control`'s Linux convention:
/// `/run/user/<euid>/rdx-<channel>` when `/run/user/<euid>` is a private 0700 directory owned by
/// this account, falling back to `/tmp/rdx-<euid>-<channel>`).
pub fn resolve_runtime_dir(config: &VirtualMicConfig) -> PathBuf {
    if let Some(dir) = &config.runtime_dir {
        return dir.clone();
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: `geteuid` is always safe and side-effect-free.
        let euid = unsafe { libc::geteuid() };
        let session = PathBuf::from(format!("/run/user/{euid}"));
        if fs::symlink_metadata(&session).is_ok_and(|meta| {
            meta.file_type().is_dir() && meta.uid() == euid && (meta.mode() & 0o077) == 0
        }) {
            return session.join(format!("rdx-{}", config.channel));
        }
        PathBuf::from(format!("/tmp/rdx-{euid}-{}", config.channel))
    }
    #[cfg(not(target_os = "linux"))]
    {
        PathBuf::from(format!("/tmp/rdx-{}", config.channel))
    }
}

// ---- Pure-PulseAudio fallback helpers & loopback guard ----

/// Unique sink and remap-source names for one PulseAudio fallback instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PulseModulePlan {
    pub sink_name: String,
    pub source_name: String,
    pub null_sink_args: String,
    pub remap_source_args: String,
}

impl PulseModulePlan {
    pub fn for_pid(pid: u32, config: &VirtualMicConfig) -> Self {
        let sink_name = format!("{PULSE_SINK_PREFIX}{pid}");
        let source_name = format!("{PULSE_SOURCE_PREFIX}{pid}");
        // Strip quotes/whitespace that could break PulseAudio module key=value parsing.
        let safe_desc: String = config
            .description
            .chars()
            .filter(|&c| c != '"' && c != '\'' && c != '\\' && !c.is_control())
            .collect();
        let desc = if safe_desc.is_empty() {
            VIRTUAL_MIC_DESCRIPTION
        } else {
            &safe_desc
        };
        let null_sink_args = format!(
            "sink_name={sink_name} rate={} channels={} channel_map=mono sink_properties=\"device.description=RDX_Microphone_Sink priority.session=0 node.virtual=true\"",
            config.sample_rate, config.channels
        );
        let remap_source_args = format!(
            "master={sink_name}.monitor source_name={source_name} rate={} channels={} channel_map=mono source_properties=\"device.description=\\\"{desc}\\\" node.virtual=true\"",
            config.sample_rate, config.channels
        );
        Self {
            sink_name,
            source_name,
            null_sink_args,
            remap_source_args,
        }
    }
}

/// Explicit digital-loopback guard for the pure-PulseAudio fallback.
///
/// `rdx-linux-sound`'s capture records `@DEFAULT_MONITOR@` (the monitor of `@DEFAULT_SINK@`).
/// If `@DEFAULT_SINK@` ever resolves to RDX's null sink (or any `rdx_mic_sink_*`), injecting
/// viewer speech into that null sink would loop 100% digitally back into host system audio capture.
pub fn check_pulse_loopback_guard(
    default_sink: Option<&str>,
    our_null_sink: &str,
) -> Result<(), VirtualMicError> {
    let Some(sink) = default_sink else {
        return Ok(());
    };
    let trimmed = sink.trim();
    let monitor_name = format!("{our_null_sink}.monitor");
    if trimmed == our_null_sink || trimmed == monitor_name || trimmed.starts_with(PULSE_SINK_PREFIX)
    {
        return Err(VirtualMicError::LoopbackGuardRefused);
    }
    Ok(())
}

/// Identifies RDX `rdx_mic_*` PulseAudio modules and extracts the owning host PID when present.
///
/// Returns:
/// - `None` if the module is NOT an RDX virtual microphone module (never swept).
/// - `Some(Some(pid))` if it is an RDX module carrying `<pid>` in its sink/source name.
/// - `Some(None)` if it is an RDX module with a missing/malformed PID (treated as stale).
pub fn parse_rdx_pulse_module_pid(module_name: &str, argument: &str) -> Option<Option<u32>> {
    let prefixes: &[&str] = match module_name {
        "module-null-sink" => &[PULSE_SINK_PREFIX],
        "module-remap-source" => &[PULSE_SOURCE_PREFIX, PULSE_SINK_PREFIX],
        _ => return None,
    };
    let mut matched_prefix = false;
    for prefix in prefixes {
        if let Some(idx) = argument.find(prefix) {
            matched_prefix = true;
            let rest = &argument[idx + prefix.len()..];
            let len = rest.bytes().take_while(u8::is_ascii_digit).count();
            if let Ok(pid) = rest[..len].parse::<u32>() {
                if pid > 0 {
                    return Some(Some(pid));
                }
            }
        }
    }
    matched_prefix.then_some(None)
}

/// Returns `true` if a PulseAudio module is an orphaned RDX virtual mic module safe to unload.
/// Live RDX hosts' modules are preserved (never swept while their owning host PID is running).
pub fn should_sweep_rdx_pulse_module<F>(
    module_name: &str,
    argument: &str,
    is_pid_live_host: F,
) -> bool
where
    F: FnOnce(u32) -> bool,
{
    match parse_rdx_pulse_module_pid(module_name, argument) {
        None => false,
        Some(None) => true,
        Some(Some(pid)) => !is_pid_live_host(pid),
    }
}

/// Identifies RDX `rdx_mic_*` PulseAudio modules by module name and argument prefix.
pub fn is_stale_rdx_pulse_module(module_name: &str, argument: &str) -> bool {
    parse_rdx_pulse_module_pid(module_name, argument).is_some()
}

/// Combines PipeWire and PulseAudio open errors in [`BackendPreference::Auto`] mode so concrete
/// PulseAudio fallback failures (especially [`VirtualMicError::LoopbackGuardRefused`]) are never
/// masked by an earlier PipeWire unavailability error.
pub fn combine_auto_open_error(
    pw_err: VirtualMicError,
    pa_err: VirtualMicError,
) -> VirtualMicError {
    match (&pw_err, &pa_err) {
        (
            _,
            VirtualMicError::LoopbackGuardRefused
            | VirtualMicError::StreamFailed(_)
            | VirtualMicError::Timeout
            | VirtualMicError::ThreadFailed
            | VirtualMicError::InvalidConfig(_),
        ) => pa_err,
        (
            VirtualMicError::LibraryUnavailable(_) | VirtualMicError::ServerUnavailable(_),
            VirtualMicError::ServerUnavailable(_),
        ) => pa_err,
        _ => pw_err,
    }
}

// ---- Backend availability selection policy ----

/// Pure probe result classifier: selects PipeWire primary, PulseAudio fallback, or unavailable.
pub fn select_backend_availability(
    preference: BackendPreference,
    pipewire: Result<(), &'static str>,
    pulse: Result<(), &'static str>,
) -> VirtualMicAvailability {
    match preference {
        BackendPreference::Auto => match (pipewire, pulse) {
            (Ok(()), _) => VirtualMicAvailability::Available {
                kind: VirtualMicBackendKind::PipeWire,
                device_name: VIRTUAL_MIC_DESCRIPTION.into(),
            },
            (Err(_), Ok(())) => VirtualMicAvailability::Available {
                kind: VirtualMicBackendKind::PulseFallback,
                device_name: VIRTUAL_MIC_DESCRIPTION.into(),
            },
            (Err(pw_err), Err(pa_err)) => VirtualMicAvailability::BackendUnavailable {
                reason: format!("PipeWire: {pw_err}; PulseAudio: {pa_err}"),
            },
        },
        BackendPreference::PipeWireOnly => match pipewire {
            Ok(()) => VirtualMicAvailability::Available {
                kind: VirtualMicBackendKind::PipeWire,
                device_name: VIRTUAL_MIC_DESCRIPTION.into(),
            },
            Err(reason) => VirtualMicAvailability::BackendUnavailable {
                reason: format!("PipeWire: {reason}"),
            },
        },
        BackendPreference::PulseFallbackOnly => match pulse {
            Ok(()) => VirtualMicAvailability::Available {
                kind: VirtualMicBackendKind::PulseFallback,
                device_name: VIRTUAL_MIC_DESCRIPTION.into(),
            },
            Err(reason) => VirtualMicAvailability::BackendUnavailable {
                reason: format!("PulseAudio: {reason}"),
            },
        },
    }
}

// ---- Lock-free RT audio gate & suspended-node drain tracker (portable) ----

/// Lock-free atomic telemetry and mute/fade gate shared between the RT audio callback, the
/// suspended-node drain monitor, and host control calls.
pub struct RtAudioShared {
    active: AtomicBool,
    streaming: AtomicBool,
    default_switched: AtomicBool,
    last_process_us: AtomicI64,
    frames_written: AtomicU64,
    underruns: AtomicU64,
    suspended_drains: AtomicU64,
    callbacks: AtomicU64,
    active_readers: AtomicU32,
}

impl Default for RtAudioShared {
    fn default() -> Self {
        Self::new()
    }
}

impl RtAudioShared {
    pub fn new() -> Self {
        Self {
            active: AtomicBool::new(false),
            streaming: AtomicBool::new(false),
            default_switched: AtomicBool::new(false),
            last_process_us: AtomicI64::new(0),
            frames_written: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            suspended_drains: AtomicU64::new(0),
            callbacks: AtomicU64::new(0),
            active_readers: AtomicU32::new(0),
        }
    }

    pub fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::Release);
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    pub fn set_streaming(&self, streaming: bool) {
        self.streaming.store(streaming, Ordering::Release);
        self.active_readers
            .store(u32::from(streaming), Ordering::Release);
    }

    pub fn is_streaming(&self) -> bool {
        self.streaming.load(Ordering::Acquire)
    }

    pub fn set_default_switched(&self, switched: bool) {
        self.default_switched.store(switched, Ordering::Release);
    }

    pub fn note_process(&self, now_us: i64, frames: u64) {
        self.last_process_us.store(now_us, Ordering::Release);
        self.callbacks.fetch_add(1, Ordering::Relaxed);
        self.frames_written.fetch_add(frames, Ordering::Relaxed);
    }

    pub fn note_underrun(&self) {
        self.underruns.fetch_add(1, Ordering::Relaxed);
    }

    pub fn note_suspended_drain(&self) {
        self.suspended_drains.fetch_add(1, Ordering::Relaxed);
    }

    pub fn last_process_us(&self) -> i64 {
        self.last_process_us.load(Ordering::Acquire)
    }

    pub fn stats(&self) -> VirtualMicSinkStats {
        VirtualMicSinkStats {
            frames_written: self.frames_written.load(Ordering::Relaxed),
            underruns: self.underruns.load(Ordering::Relaxed),
            suspended_drains: self.suspended_drains.load(Ordering::Relaxed),
            callbacks: self.callbacks.load(Ordering::Relaxed),
            active_readers: self.active_readers.load(Ordering::Relaxed),
            streaming: self.streaming.load(Ordering::Acquire),
            default_switched: self.default_switched.load(Ordering::Acquire),
        }
    }
}

/// Strictly lock-free, allocation-free sample puller and 5 ms mute ramp gate for RT callbacks.
pub struct RtAudioGate {
    was_active: bool,
    fade_remaining: usize,
    last_sample: f32,
}

impl Default for RtAudioGate {
    fn default() -> Self {
        Self::new()
    }
}

impl RtAudioGate {
    pub const fn new() -> Self {
        Self {
            was_active: false,
            fade_remaining: 0,
            last_sample: 0.0,
        }
    }

    /// Returns `true` if muting right now requires emitting a non-zero 5 ms fade-to-zero tail.
    pub const fn has_pending_fade(&self) -> bool {
        (self.was_active && self.last_sample != 0.0) || self.fade_remaining > 0
    }

    /// Pulls `out.len()` mono `f32` samples from `source`, sanitizing non-finite values,
    /// applying a 5 ms (240-sample) linear fade-to-zero on deactivation, and guaranteeing exact
    /// `0.0f` digital zeros while muted. Performs zero heap allocations and zero locks.
    pub fn fill_f32<S: VirtualMicSource + ?Sized>(
        &mut self,
        shared: &RtAudioShared,
        source: &mut S,
        out: &mut [f32],
        output_time_us: i64,
    ) {
        let active = shared.is_active();
        if active {
            self.was_active = true;
            self.fade_remaining = 0;
            source.render_f32(out, output_time_us);
            for sample in out.iter_mut() {
                let clean = sanitize_sample(*sample);
                *sample = clean;
                self.last_sample = clean;
            }
        } else {
            if self.was_active {
                self.was_active = false;
                if self.last_sample != 0.0 {
                    self.fade_remaining = FADE_RAMP_SAMPLES;
                }
            }
            // Pull & discard into `out` first so stale queued frames do not accumulate, then
            // overwrite `out` with the fade tail or exact `0.0f` digital zeros.
            source.render_f32(out, output_time_us);
            for sample in out.iter_mut() {
                if self.fade_remaining > 0 {
                    self.fade_remaining -= 1;
                    let gain = (self.fade_remaining as f32) / (FADE_RAMP_SAMPLES as f32);
                    let v = self.last_sample * gain;
                    *sample = if self.fade_remaining == 0 || !v.is_finite() || v == 0.0 {
                        self.last_sample = 0.0;
                        0.0
                    } else {
                        v
                    };
                } else {
                    *sample = 0.0;
                }
            }
        }
        shared.note_process(output_time_us, out.len() as u64);
    }

    /// Allocation-free `S16_LE` fill variant (used when PipeWire negotiates `S16_LE` or under
    /// PulseAudio fallback). Uses a fixed 512-sample stack scratch buffer.
    pub fn fill_s16<S: VirtualMicSource + ?Sized>(
        &mut self,
        shared: &RtAudioShared,
        source: &mut S,
        out: &mut [i16],
        output_time_us: i64,
    ) {
        let mut scratch = [0.0f32; 512];
        let mut offset = 0usize;
        let active = shared.is_active();
        if active {
            self.was_active = true;
            self.fade_remaining = 0;
        } else if self.was_active {
            self.was_active = false;
            if self.last_sample != 0.0 {
                self.fade_remaining = FADE_RAMP_SAMPLES;
            }
        }
        while offset < out.len() {
            let n = (out.len() - offset).min(scratch.len());
            let chunk_us = output_time_us
                .saturating_add((offset as i64 * 1_000_000) / i64::from(VIRTUAL_MIC_SAMPLE_RATE));
            let slice = &mut scratch[..n];
            source.render_f32(slice, chunk_us);
            for (dst, &raw) in out[offset..offset + n].iter_mut().zip(slice.iter()) {
                let sample = if active {
                    let clean = sanitize_sample(raw);
                    self.last_sample = clean;
                    clean
                } else if self.fade_remaining > 0 {
                    self.fade_remaining -= 1;
                    let gain = (self.fade_remaining as f32) / (FADE_RAMP_SAMPLES as f32);
                    let v = self.last_sample * gain;
                    if self.fade_remaining == 0 || !v.is_finite() || v == 0.0 {
                        self.last_sample = 0.0;
                        0.0
                    } else {
                        v
                    }
                } else {
                    0.0
                };
                *dst = f32_to_i16(sample);
            }
            offset += n;
        }
        shared.note_process(output_time_us, out.len() as u64);
    }
}

#[inline]
fn sanitize_sample(s: f32) -> f32 {
    if !s.is_finite() || s == 0.0 {
        0.0
    } else {
        s.clamp(-1.0, 1.0)
    }
}

#[inline]
pub fn f32_to_i16(sample: f32) -> i16 {
    let clean = sanitize_sample(sample);
    if clean == 0.0 {
        return 0;
    }
    if clean >= 1.0 {
        return i16::MAX;
    }
    if clean <= -1.0 {
        return i16::MIN;
    }
    (clean * 32767.0).round() as i16
}

/// Decides when the lightweight non-RT monitor should drain stale queued frames because the
/// PipeWire node is suspended (no app recording and `on_process` not ticking).
#[derive(Clone, Copy, Debug, Default)]
pub struct SuspendedDrainTracker {
    last_drain_us: i64,
}

impl SuspendedDrainTracker {
    pub const fn new() -> Self {
        Self { last_drain_us: 0 }
    }

    pub fn should_drain(&mut self, shared: &RtAudioShared, now_us: i64) -> bool {
        if self.last_drain_us != 0
            && now_us.saturating_sub(self.last_drain_us) < SUSPENDED_DRAIN_INTERVAL_US
        {
            return false;
        }
        let streaming = shared.is_streaming();
        let last_proc = shared.last_process_us();
        let stalled =
            last_proc == 0 || now_us.saturating_sub(last_proc) >= SUSPENDED_DRAIN_THRESHOLD_US;
        if !streaming || stalled {
            // Advance on a fixed 20 ms grid when woken near cadence so timer sleep overshoot
            // (~20.5 ms) never accumulates drift slower than 50 pps Opus arrival.
            let next_grid = self
                .last_drain_us
                .saturating_add(SUSPENDED_DRAIN_INTERVAL_US);
            if self.last_drain_us != 0
                && now_us.saturating_sub(self.last_drain_us) < SUSPENDED_DRAIN_INTERVAL_US * 2
            {
                self.last_drain_us = next_grid;
            } else {
                self.last_drain_us = now_us;
            }
            true
        } else {
            false
        }
    }
}

// ---- Public Linux VirtualMic entrypoints ----

/// Strictly read-only, non-prompting availability probe for `rdx doctor` and host startup.
///
/// Never spawns a daemon, never creates a virtual device, and never changes default audio devices.
pub fn probe() -> VirtualMicAvailability {
    probe_with(BackendPreference::Auto)
}

/// Strictly read-only, non-prompting probe respecting `preference`.
pub fn probe_with(preference: BackendPreference) -> VirtualMicAvailability {
    #[cfg(target_os = "linux")]
    {
        let pw = match preference {
            BackendPreference::PulseFallbackOnly => Err("skipped by preference"),
            _ => pipewire::probe_pipewire(),
        };
        let pa = match preference {
            BackendPreference::PipeWireOnly => Err("skipped by preference"),
            BackendPreference::Auto if pw.is_ok() => Err("not needed"),
            _ => pulse_fallback::probe_pulse(),
        };
        select_backend_availability(preference, pw, pa)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = preference;
        VirtualMicAvailability::BackendUnavailable {
            reason: "Linux virtual microphone requires Linux".into(),
        }
    }
}

/// Best-effort startup reconciliation for any orphaned default-source state file left behind
/// after a prior crash/`SIGKILL`, plus PulseAudio `rdx_mic_*` stale module sweep where applicable.
pub fn reconcile_orphaned_state(runtime_dir: &Path) {
    #[cfg(target_os = "linux")]
    {
        if let Some(state) = read_default_source_state(runtime_dir) {
            if is_state_owner_alive(&state) {
                return;
            }
            match state.backend {
                VirtualMicBackendKind::PipeWire => {
                    pipewire::reconcile_default_source(&state);
                }
                VirtualMicBackendKind::PulseFallback => {
                    pulse_fallback::reconcile_and_sweep(&state);
                }
            }
            clear_default_source_state(runtime_dir);
        } else {
            // Even without a saved state file, sweep any orphaned `rdx_mic_*` PulseAudio modules
            // whose owning host PID is dead if PulseAudio is running without PipeWire.
            if pipewire::probe_pipewire().is_err() {
                pulse_fallback::sweep_stale_modules_best_effort();
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = runtime_dir;
    }
}

/// An open Linux virtual microphone handle. Opens in muted standby (`0.0f` silence) until
/// [`Self::set_active(true)`] is called. Dropping cleanly ramps to silence, restores the default
/// source if still ours, and destroys the PipeWire stream or PulseAudio modules.
pub struct VirtualMic {
    #[cfg(target_os = "linux")]
    inner: Option<LinuxBackendHandle>,
    #[cfg(not(target_os = "linux"))]
    _not_linux: (),
}

#[cfg(target_os = "linux")]
enum LinuxBackendHandle {
    PipeWire(pipewire::PipeWireMic),
    Pulse(pulse_fallback::PulseFallbackMic),
}

impl VirtualMic {
    /// Opens the Linux virtual microphone in muted standby using `config` and pulling PCM from `source`.
    pub fn open<S: VirtualMicSource>(
        source: S,
        config: VirtualMicConfig,
    ) -> Result<Self, VirtualMicError> {
        config.validate()?;
        #[cfg(target_os = "linux")]
        {
            let boxed: Box<dyn VirtualMicSource> = Box::new(source);
            match config.preference {
                BackendPreference::Auto => match pipewire::PipeWireMic::open(boxed, config) {
                    Ok(pw) => Ok(Self {
                        inner: Some(LinuxBackendHandle::PipeWire(pw)),
                    }),
                    Err((source, config, pw_err)) => {
                        match pulse_fallback::PulseFallbackMic::open(source, config) {
                            Ok(pa) => Ok(Self {
                                inner: Some(LinuxBackendHandle::Pulse(pa)),
                            }),
                            Err(pa_err) => Err(combine_auto_open_error(pw_err, pa_err)),
                        }
                    }
                },
                BackendPreference::PipeWireOnly => pipewire::PipeWireMic::open(boxed, config)
                    .map(|pw| Self {
                        inner: Some(LinuxBackendHandle::PipeWire(pw)),
                    })
                    .map_err(|(_, _, err)| err),
                BackendPreference::PulseFallbackOnly => {
                    pulse_fallback::PulseFallbackMic::open(boxed, config).map(|pa| Self {
                        inner: Some(LinuxBackendHandle::Pulse(pa)),
                    })
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (source, config);
            Err(VirtualMicError::UnsupportedPlatform)
        }
    }

    /// Which backend this open virtual microphone uses.
    pub fn backend_kind(&self) -> VirtualMicBackendKind {
        #[cfg(target_os = "linux")]
        {
            match self.inner.as_ref() {
                Some(LinuxBackendHandle::PipeWire(_)) => VirtualMicBackendKind::PipeWire,
                Some(LinuxBackendHandle::Pulse(_)) => VirtualMicBackendKind::PulseFallback,
                None => VirtualMicBackendKind::PipeWire,
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            VirtualMicBackendKind::PipeWire
        }
    }

    /// Arms or mutes the virtual microphone. On first arm with `auto_switch_default`, saves the
    /// current default source and switches runtime `default.audio.source` to RDX's virtual mic.
    /// Deactivating ramps out over 5 ms to exact `0.0f` zeros while keeping the device published.
    pub fn set_active(&mut self, active: bool) -> Result<(), VirtualMicError> {
        #[cfg(target_os = "linux")]
        {
            match self.inner.as_mut() {
                Some(LinuxBackendHandle::PipeWire(pw)) => pw.set_active(active),
                Some(LinuxBackendHandle::Pulse(pa)) => pa.set_active(active),
                None => Err(VirtualMicError::StreamFailed("virtual microphone closed")),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = active;
            Err(VirtualMicError::UnsupportedPlatform)
        }
    }

    /// Latest scalar sink telemetry (never blocks the RT thread).
    pub fn sink_telemetry(&self) -> VirtualMicSinkStats {
        #[cfg(target_os = "linux")]
        {
            match self.inner.as_ref() {
                Some(LinuxBackendHandle::PipeWire(pw)) => pw.stats(),
                Some(LinuxBackendHandle::Pulse(pa)) => pa.stats(),
                None => VirtualMicSinkStats::default(),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            VirtualMicSinkStats::default()
        }
    }

    /// Bounded teardown: ramps to silence, restores default source only if still ours, and
    /// releases all PipeWire / PulseAudio resources. Also invoked automatically by `Drop`.
    pub fn close(mut self) {
        self.close_inner();
    }

    fn close_inner(&mut self) {
        #[cfg(target_os = "linux")]
        if let Some(handle) = self.inner.take() {
            match handle {
                LinuxBackendHandle::PipeWire(pw) => pw.close(),
                LinuxBackendHandle::Pulse(pa) => pa.close(),
            }
        }
    }
}

impl Drop for VirtualMic {
    fn drop(&mut self) {
        self.close_inner();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rdx-linux-virtmic-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    /// Protects PipeWire SPA POD binary ABI against upstream `<spa/utils/type.h>`,
    /// `<spa/param/param.h>`, `<spa/param/format.h>`, `<spa/pod/pod.h>`, and
    /// `<spa/param/audio/raw.h>` literal wire constants (never self-compared against crate
    /// constants): 8-byte alignment, object header sizing, F32_LE/S16_LE choice enum encoding,
    /// 48 kHz mono fields, and `param_changed` negotiated format parsing.
    #[test]
    fn spa_enum_format_pod_encodes_aligned_audio_choices_and_parses_negotiated_formats() {
        let pod = SpaAudioEnumFormatPod::build(VIRTUAL_MIC_SAMPLE_RATE, VIRTUAL_MIC_CHANNELS);
        let bytes = pod.as_bytes();
        assert_eq!(bytes.len() % 8, 0, "SPA POD must be 8-byte aligned");
        let word = |idx: usize| -> u32 {
            u32::from_ne_bytes(bytes[idx * 4..idx * 4 + 4].try_into().unwrap())
        };
        assert_eq!(word(0) as usize, bytes.len() - 8);
        assert_eq!(word(1), 15, "SPA_TYPE_Object == 15");
        assert_eq!(word(2), 0x0004_0003, "SPA_TYPE_OBJECT_Format == 0x00040003");
        assert_eq!(word(3), 3, "SPA_PARAM_EnumFormat == 3");

        // Property 1: SPA_FORMAT_mediaType (1) = Id(3) SPA_MEDIA_TYPE_audio (1)
        assert_eq!((word(4), word(6), word(7), word(8)), (1, 4, 3, 1));
        // Property 2: SPA_FORMAT_mediaSubtype (2) = Id(3) SPA_MEDIA_SUBTYPE_raw (1)
        assert_eq!((word(10), word(12), word(13), word(14)), (2, 4, 3, 1));
        // Property 3: SPA_FORMAT_AUDIO_format (0x10001) = Choice(19, Enum=3, Id=3): [F32_LE, F32_LE, S16_LE]
        assert_eq!(word(16), 0x0001_0001);
        assert_eq!(word(18), 28);
        assert_eq!(word(19), 19);
        assert_eq!(word(20), 3);
        assert_eq!((word(22), word(23)), (4, 3));
        assert_eq!((word(24), word(25), word(26)), (0x011b, 0x011b, 0x0103));
        // Property 4: SPA_FORMAT_AUDIO_rate (0x10003) = Int(4) 48000
        assert_eq!(
            (word(28), word(30), word(31), word(32)),
            (0x0001_0003, 4, 4, 48_000)
        );
        // Property 5: SPA_FORMAT_AUDIO_channels (0x10004) = Int(4) 1
        assert_eq!(
            (word(34), word(36), word(37), word(38)),
            (0x0001_0004, 4, 4, 1)
        );

        // Default choice in our EnumFormat POD parses back as F32_LE.
        assert_eq!(
            parse_negotiated_audio_format(bytes),
            Some(PipeWireSampleFormat::F32Le)
        );

        // Construct a single-format negotiated SPA_PARAM_Format POD using literal SPA wire values
        // (as PipeWire delivers in `param_changed`) and verify the parser extracts S16Le.
        let s16_words: [u32; 10] = [
            32,          // body (8) + 1 scalar prop (24)
            15,          // SPA_TYPE_Object
            0x0004_0003, // SPA_TYPE_OBJECT_Format
            4,           // SPA_PARAM_Format
            0x0001_0001, // SPA_FORMAT_AUDIO_format
            0,           // flags
            4,           // value.size
            3,           // SPA_TYPE_Id
            0x0103,      // SPA_AUDIO_FORMAT_S16_LE
            0,           // padding
        ];
        let s16_bytes: Vec<u8> = s16_words.iter().flat_map(|w| w.to_ne_bytes()).collect();
        assert_eq!(
            parse_negotiated_audio_format(&s16_bytes),
            Some(PipeWireSampleFormat::S16Le)
        );
        // Truncated or wrong-object-type POD (e.g. bogus 0x0003_0001) fails closed.
        assert_eq!(parse_negotiated_audio_format(&s16_bytes[..12]), None);
        let mut bad_obj = s16_words;
        bad_obj[2] = 0x0003_0001;
        let bad_bytes: Vec<u8> = bad_obj.iter().flat_map(|w| w.to_ne_bytes()).collect();
        assert_eq!(parse_negotiated_audio_format(&bad_bytes), None);
    }

    /// Protects PipeWire virtual source contract: `Audio/Source`, `node.virtual=true`,
    /// `PW_DIRECTION_OUTPUT`, `PW_STREAM_FLAG_RT_PROCESS`, strict absence of `AUTOCONNECT`,
    /// literal PipeWire flag bits, and PipeWire `>= 0.3.50` `pw_buffer.requested` version gating.
    #[test]
    fn pipewire_stream_properties_match_virtual_source_contract_without_autoconnect() {
        let cfg = VirtualMicConfig::default();
        assert!(cfg.validate().is_ok());
        assert_eq!(PW_DIRECTION_OUTPUT, 1);
        assert_eq!(PW_STREAM_FLAG_AUTOCONNECT, 0x01);
        assert_eq!(PW_STREAM_FLAG_MAP_BUFFERS, 0x04);
        assert_eq!(PW_STREAM_FLAG_RT_PROCESS, 0x10);
        assert_eq!(
            PW_VIRTUAL_MIC_STREAM_FLAGS, 0x14,
            "stream flags must be MAP_BUFFERS|RT_PROCESS without AUTOCONNECT"
        );

        // PipeWire 0.3.48 (Ubuntu 22.04) has a 24-byte `pw_buffer`; `requested` arrived in 0.3.50.
        assert!(!pipewire_version_supports_buffer_requested("0.3.48"));
        assert!(!pipewire_version_supports_buffer_requested("0.3.49"));
        assert!(pipewire_version_supports_buffer_requested("0.3.50"));
        assert!(pipewire_version_supports_buffer_requested("0.3.50-rc1"));
        assert!(pipewire_version_supports_buffer_requested("0.4.0"));
        assert!(pipewire_version_supports_buffer_requested("1.0.5"));
        assert!(!pipewire_version_supports_buffer_requested(""));
        assert!(!pipewire_version_supports_buffer_requested("invalid"));

        let props = pipewire_stream_properties(&cfg);
        let find = |k: &str| {
            props
                .iter()
                .find(|(pk, _)| *pk == k)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(find("media.type"), Some("Audio"));
        assert_eq!(find("media.category"), Some("Capture"));
        assert_eq!(find("media.class"), Some("Audio/Source"));
        assert_eq!(find("node.name"), Some("rdx-virtual-mic"));
        assert_eq!(find("node.description"), Some("RDX Microphone"));
        assert_eq!(find("node.virtual"), Some("true"));
        assert_eq!(find("audio.rate"), Some("48000"));
        assert_eq!(find("audio.channels"), Some("1"));
        assert_eq!(PW_METADATA_DEFAULT_SOURCE_KEY, "default.audio.source");
    }

    /// Protects PipeWire metadata JSON, runtime state atomic persistence, fail-closed parse of
    /// corrupt files, and the selective restore invariant (never clobbering manual user switches).
    #[test]
    fn default_source_restore_preserves_manual_user_switch_and_runtime_state_round_trips() {
        let json = format_pw_metadata_node_json("alsa_input.usb-Mic_\"1\"\\0").expect("valid json");
        assert_eq!(
            parse_pw_metadata_node_json(&json).as_deref(),
            Some("alsa_input.usb-Mic_\"1\"\\0")
        );
        assert_eq!(
            parse_pw_metadata_node_json(" { \"name\" : \"rdx-virtual-mic\" } ").as_deref(),
            Some("rdx-virtual-mic")
        );
        assert_eq!(format_pw_metadata_node_json("bad\nname"), None);
        assert_eq!(parse_pw_metadata_node_json("{\"name\":\"\"}"), None);

        // Selective restore policy:
        assert_eq!(
            decide_default_restore(
                Some("alsa_input.headset"),
                "rdx-virtual-mic",
                Some("rdx-virtual-mic")
            ),
            RestoreDecision::RestoreTo("alsa_input.headset".into())
        );
        assert_eq!(
            decide_default_restore(
                Some("alsa_input.headset"),
                "rdx-virtual-mic",
                Some("bluez_input.airpods")
            ),
            RestoreDecision::KeepCurrent
        );
        assert_eq!(
            decide_default_restore(None, "rdx-virtual-mic", Some("rdx-virtual-mic")),
            RestoreDecision::ClearOverride
        );
        // Saved previous equal to our own virtual mic must clear instead of re-selecting dead node.
        assert_eq!(
            decide_default_restore(
                Some("rdx-virtual-mic"),
                "rdx-virtual-mic",
                Some("rdx-virtual-mic")
            ),
            RestoreDecision::ClearOverride
        );

        // Runtime state file atomic save/load + corrupt/oversized/symlink fail-closed rejection:
        let dir = temp_dir("state");
        let saved = DefaultSourceState {
            backend: VirtualMicBackendKind::PipeWire,
            previous_default_source: Some("alsa_input.pci-0000_00_1f.3".into()),
            virtual_source_name: VIRTUAL_MIC_NODE_NAME.into(),
            host_pid: 4242,
            host_start_time_ticks: Some(987_654_321),
        };
        write_default_source_state(&dir, &saved).expect("write state");
        assert_eq!(read_default_source_state(&dir), Some(saved.clone()));

        // Backward compatibility: state file without `host_start_time` still parses with `None`.
        let legacy_raw = "schema_version=1\nbackend=pipewire\nhost_pid=4242\nvirtual_source=rdx-virtual-mic\nprevious_default=alsa_input.pci-0000_00_1f.3\n";
        assert_eq!(
            DefaultSourceState::parse(legacy_raw),
            Some(DefaultSourceState {
                host_start_time_ticks: None,
                ..saved.clone()
            })
        );

        // Symlinked runtime_dir must fail closed on write and read.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link_path = temp_dir("symlink-parent").join("link");
            symlink(&dir, &link_path).expect("create symlink");
            assert!(write_default_source_state(&link_path, &saved).is_err());
            assert_eq!(read_default_source_state(&link_path), None);
            let _ = fs::remove_dir_all(link_path.parent().unwrap());
        }

        // Corrupt schema version or unknown field fails closed.
        fs::write(
            dir.join(DEFAULT_SOURCE_STATE_FILE),
            "schema_version=99\nbackend=pipewire\nhost_pid=1\nvirtual_source=a\nprevious_default=\n",
        )
        .unwrap();
        assert_eq!(read_default_source_state(&dir), None);

        // Oversized file fails closed.
        fs::write(
            dir.join(DEFAULT_SOURCE_STATE_FILE),
            "x".repeat(MAX_STATE_FILE_BYTES + 1),
        )
        .unwrap();
        assert_eq!(read_default_source_state(&dir), None);

        clear_default_source_state(&dir);
        assert!(!dir.join(DEFAULT_SOURCE_STATE_FILE).exists());
        let _ = fs::remove_dir_all(&dir);

        // Linux `/proc/<pid>/stat` parsing (including parens/spaces in comm) & liveness identity:
        let stat_line =
            "4242 (rdx-host (1)) S 1 4242 4242 0 -1 4194304 10 0 0 0 5 2 0 0 20 0 4 0 987654321 100 50";
        let parsed = parse_proc_stat(stat_line).expect("parse /proc/<pid>/stat");
        assert_eq!(parsed.comm, "rdx-host (1)");
        assert_eq!(parsed.state, 'S');
        assert_eq!(parsed.start_time_ticks, 987_654_321);
        assert!(is_proc_live_host(&parsed, Some(987_654_321)));
        assert!(
            !is_proc_live_host(&parsed, Some(111_111)),
            "mismatched start time indicates PID reuse and must not block reconciliation"
        );
        assert!(
            !is_proc_live_host(
                &ProcStatIdentity {
                    state: 'Z',
                    ..parsed.clone()
                },
                Some(987_654_321)
            ),
            "zombie process must be treated as dead"
        );
        // Legacy fallback without recorded start time checks RDX binary comm name.
        assert!(is_proc_live_host(&parsed, None));
        assert!(!is_proc_live_host(
            &ProcStatIdentity {
                comm: "firefox".into(),
                state: 'S',
                start_time_ticks: 987_654_321,
            },
            None
        ));
    }

    /// Protects the PulseAudio digital loopback guard (preventing `@DEFAULT_MONITOR@` capture of
    /// RDX's null sink), `priority.session=0`, and stale module sweep classification.
    #[test]
    fn pulse_loopback_guard_refuses_default_sink_match_and_sweep_identifies_stale_modules() {
        let plan = PulseModulePlan::for_pid(1234, &VirtualMicConfig::default());
        assert_eq!(plan.sink_name, "rdx_mic_sink_1234");
        assert_eq!(plan.source_name, "rdx_mic_src_1234");
        assert!(plan.null_sink_args.contains("priority.session=0"));
        assert!(plan
            .remap_source_args
            .contains("master=rdx_mic_sink_1234.monitor"));

        // Must refuse if default sink is our null sink, its monitor, or any stale rdx_mic_sink_*.
        assert_eq!(
            check_pulse_loopback_guard(Some("rdx_mic_sink_1234"), &plan.sink_name),
            Err(VirtualMicError::LoopbackGuardRefused)
        );
        assert_eq!(
            check_pulse_loopback_guard(Some("rdx_mic_sink_1234.monitor"), &plan.sink_name),
            Err(VirtualMicError::LoopbackGuardRefused)
        );
        assert_eq!(
            check_pulse_loopback_guard(Some("rdx_mic_sink_9999"), &plan.sink_name),
            Err(VirtualMicError::LoopbackGuardRefused)
        );
        assert_eq!(
            check_pulse_loopback_guard(Some("alsa_output.pci-0000_00_1f.3"), &plan.sink_name),
            Ok(())
        );

        // Startup sweep extracts owning PID, preserves live RDX host modules, sweeps dead hosts,
        // and never touches unrelated user modules.
        assert_eq!(
            parse_rdx_pulse_module_pid("module-null-sink", "sink_name=rdx_mic_sink_777 rate=48000"),
            Some(Some(777))
        );
        assert_eq!(
            parse_rdx_pulse_module_pid(
                "module-remap-source",
                "master=rdx_mic_sink_777.monitor source_name=rdx_mic_src_777"
            ),
            Some(Some(777))
        );
        assert!(should_sweep_rdx_pulse_module(
            "module-null-sink",
            "sink_name=rdx_mic_sink_777",
            |pid| pid == 888
        ));
        assert!(
            !should_sweep_rdx_pulse_module(
                "module-null-sink",
                "sink_name=rdx_mic_sink_888",
                |pid| pid == 888
            ),
            "live host's null-sink module must never be swept"
        );
        assert!(
            !should_sweep_rdx_pulse_module(
                "module-remap-source",
                "master=rdx_mic_sink_888.monitor source_name=rdx_mic_src_888",
                |pid| pid == 888
            ),
            "live host's remap-source module must never be swept"
        );
        assert!(!is_stale_rdx_pulse_module(
            "module-null-sink",
            "sink_name=user_obs_sink"
        ));
        assert!(!is_stale_rdx_pulse_module(
            "module-alsa-card",
            "device_id=0"
        ));
    }

    /// Protects PipeWire-first / PulseAudio-fallback / BackendUnavailable selection rules and
    /// ensures `Auto` open preserves concrete PulseAudio fallback errors (like `LoopbackGuardRefused`).
    #[test]
    fn backend_probe_prefers_pipewire_falls_back_to_pulse_and_reports_unavailable() {
        assert_eq!(
            select_backend_availability(BackendPreference::Auto, Ok(()), Ok(())),
            VirtualMicAvailability::Available {
                kind: VirtualMicBackendKind::PipeWire,
                device_name: VIRTUAL_MIC_DESCRIPTION.into(),
            }
        );
        assert_eq!(
            select_backend_availability(BackendPreference::Auto, Err("no socket"), Ok(())),
            VirtualMicAvailability::Available {
                kind: VirtualMicBackendKind::PulseFallback,
                device_name: VIRTUAL_MIC_DESCRIPTION.into(),
            }
        );
        assert!(matches!(
            select_backend_availability(
                BackendPreference::Auto,
                Err("no libpipewire"),
                Err("no libpulse")
            ),
            VirtualMicAvailability::BackendUnavailable { .. }
        ));
        assert!(matches!(
            select_backend_availability(BackendPreference::PipeWireOnly, Err("missing"), Ok(())),
            VirtualMicAvailability::BackendUnavailable { .. }
        ));

        // Auto open error preservation: PulseAudio safety/stream errors must never be swallowed.
        assert_eq!(
            combine_auto_open_error(
                VirtualMicError::LibraryUnavailable("no libpipewire"),
                VirtualMicError::LoopbackGuardRefused,
            ),
            VirtualMicError::LoopbackGuardRefused
        );
        assert_eq!(
            combine_auto_open_error(
                VirtualMicError::ServerUnavailable("no pw"),
                VirtualMicError::StreamFailed("pa load failed"),
            ),
            VirtualMicError::StreamFailed("pa load failed")
        );
        assert_eq!(
            combine_auto_open_error(
                VirtualMicError::StreamFailed("pw stream failed"),
                VirtualMicError::LibraryUnavailable("no libpulse"),
            ),
            VirtualMicError::StreamFailed("pw stream failed")
        );
    }

    /// Protects RT audio gate: 5 ms linear fade-to-zero -> exact `0.0f` digital silence on mute,
    /// NaN/Inf clamping, S16LE conversion bounds, and suspended-node stale-frame drain triggering.
    #[test]
    fn rt_audio_gate_ramps_to_exact_zero_sanitizes_samples_and_tracks_suspended_drain() {
        struct ConstantSource(f32, usize);
        impl VirtualMicSource for ConstantSource {
            fn render_f32(&mut self, out: &mut [f32], _output_time_us: i64) {
                self.1 += out.len();
                out.fill(self.0);
            }
        }

        let shared = RtAudioShared::new();
        let mut gate = RtAudioGate::new();
        let mut source = ConstantSource(0.5, 0);

        // Starts muted: outputs exact 0.0f while still pulling to keep queue drained.
        let mut buf = [1.0f32; 480];
        gate.fill_f32(&shared, &mut source, &mut buf, 100_000);
        assert!(buf.iter().all(|&s| s.to_bits() == 0.0f32.to_bits()));

        // Arm: outputs sanitized signal.
        shared.set_active(true);
        gate.fill_f32(&shared, &mut source, &mut buf, 110_000);
        assert!(buf.iter().all(|&s| (s - 0.5).abs() < 1e-6));

        // Non-finite input is sanitized to 0.0f.
        source.0 = f32::NAN;
        gate.fill_f32(&shared, &mut source, &mut buf, 120_000);
        assert!(buf.iter().all(|&s| s.to_bits() == 0.0f32.to_bits()));

        // Restore non-zero signal, then mute -> 240-sample fade down to exact 0.0f.
        source.0 = 0.8;
        gate.fill_f32(&shared, &mut source, &mut buf, 130_000);
        shared.set_active(false);
        gate.fill_f32(&shared, &mut source, &mut buf, 140_000);
        assert!(buf[0] > 0.7 && buf[0] < 0.8, "fade starts below 0.8");
        assert!(
            buf[120] < buf[0] && buf[120] > 0.0,
            "fade decays monotonically"
        );
        assert!(
            buf[FADE_RAMP_SAMPLES - 1..]
                .iter()
                .all(|&s| s.to_bits() == 0.0f32.to_bits()),
            "post-fade samples must be exact 0.0f digital zeros"
        );

        // S16 conversion edge cases.
        assert_eq!(f32_to_i16(0.0), 0);
        assert_eq!(f32_to_i16(f32::NAN), 0);
        assert_eq!(f32_to_i16(2.5), i16::MAX);
        assert_eq!(f32_to_i16(-2.5), i16::MIN);

        // Suspended-node drain tracker: does NOT fire while streaming and ticking recently,
        // DOES fire once streaming pauses or ticks stall past SUSPENDED_DRAIN_THRESHOLD_US,
        // and keeps a drift-free 20 ms cadence even with small timer wake overshoots.
        let mut tracker = SuspendedDrainTracker::new();
        shared.set_streaming(true);
        let t0 = 140_000 + SUSPENDED_DRAIN_THRESHOLD_US;
        assert!(!tracker.should_drain(&shared, 150_000));
        assert!(tracker.should_drain(&shared, t0));
        // Throttled inside SUSPENDED_DRAIN_INTERVAL_US.
        assert!(!tracker.should_drain(&shared, t0 + 5_000));
        // Even with +500 us timer overshoot, the next 20 ms grid tick still fires on schedule.
        assert!(tracker.should_drain(&shared, t0 + SUSPENDED_DRAIN_INTERVAL_US + 500));
        assert!(tracker.should_drain(&shared, t0 + 2 * SUSPENDED_DRAIN_INTERVAL_US));
        // Also fires when stream moves to paused even with recent process timestamp.
        shared.set_streaming(false);
        assert!(tracker.should_drain(&shared, t0 + 3 * SUSPENDED_DRAIN_INTERVAL_US));
    }
}
