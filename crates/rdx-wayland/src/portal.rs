//! XDG ScreenCast + RemoteDesktop Portal (`zbus`) and PipeWire (`libpipewire-0.3.so.0`) fallback
//! for Wayland compositors without wlroots capture/virtual-input protocols (GNOME, KDE).
//!
//! Portal DBus path formatting, RDX-to-Portal evdev input mapping, PipeWire SPA video format
//! negotiation/parsing, and the wlroots-to-portal fallback policy are plain Rust and tested
//! everywhere; the DBus session client and dynamic `libpipewire-0.3.so.0` stream compile on Linux
//! only.

use crate::keys;
use crate::pixels::{to_bgra, ShmFormat};
use crate::WaylandError;
use rdx_input::{Button, PhysicalKey};

pub const PORTAL_BUS_NAME: &str = "org.freedesktop.portal.Desktop";
pub const PORTAL_OBJECT_PATH: &str = "/org/freedesktop/portal/desktop";
pub const REMOTE_DESKTOP_IFACE: &str = "org.freedesktop.portal.RemoteDesktop";
pub const SCREEN_CAST_IFACE: &str = "org.freedesktop.portal.ScreenCast";
pub const REQUEST_IFACE: &str = "org.freedesktop.portal.Request";
pub const SESSION_IFACE: &str = "org.freedesktop.portal.Session";

/// `org.freedesktop.portal.RemoteDesktop` device bitmask values.
pub const DEVICE_KEYBOARD: u32 = 1;
pub const DEVICE_POINTER: u32 = 2;
pub const DEVICE_KEYBOARD_AND_POINTER: u32 = DEVICE_KEYBOARD | DEVICE_POINTER;

/// `org.freedesktop.portal.ScreenCast` source and cursor mode values.
pub const SOURCE_MONITOR: u32 = 1;
pub const CURSOR_MODE_HIDDEN: u32 = 1;
pub const CURSOR_MODE_EMBEDDED: u32 = 2;
pub const CURSOR_MODE_METADATA: u32 = 4;

/// `org.freedesktop.portal.RemoteDesktop.NotifyPointerAxisDiscrete` axis values.
pub const PORTAL_AXIS_VERTICAL: u32 = 0;
pub const PORTAL_AXIS_HORIZONTAL: u32 = 1;

// PipeWire SPA POD, video format, buffer, and stream state constants (`<spa/utils/type.h>`,
// `<spa/param/video/raw.h>`, `<spa/param/buffers.h>`, `<spa/buffer/buffer.h>`, `<pipewire/stream.h>`).
pub const SPA_PARAM_ENUM_FORMAT: u32 = 3;
pub const SPA_PARAM_FORMAT: u32 = 4;
pub const SPA_PARAM_BUFFERS: u32 = 5;
pub const SPA_TYPE_ID: u32 = 3;
pub const SPA_TYPE_INT: u32 = 4;
pub const SPA_TYPE_LONG: u32 = 5;
pub const SPA_TYPE_RECTANGLE: u32 = 10;
pub const SPA_TYPE_FRACTION: u32 = 11;
pub const SPA_TYPE_OBJECT: u32 = 15;
pub const SPA_TYPE_CHOICE: u32 = 19;
pub const SPA_OBJECT_FORMAT: u32 = 0x40003;
pub const SPA_OBJECT_PARAM_BUFFERS: u32 = 0x40004;
pub const SPA_MEDIA_TYPE_VIDEO: u32 = 2;
pub const SPA_MEDIA_SUBTYPE_RAW: u32 = 1;
pub const SPA_FORMAT_MEDIA_TYPE: u32 = 1;
pub const SPA_FORMAT_MEDIA_SUBTYPE: u32 = 2;
pub const SPA_FORMAT_VIDEO_FORMAT: u32 = 0x20001;
pub const SPA_FORMAT_VIDEO_MODIFIER: u32 = 0x20002;
pub const SPA_FORMAT_VIDEO_SIZE: u32 = 0x20003;
pub const SPA_FORMAT_VIDEO_FRAMERATE: u32 = 0x20004;
pub const SPA_PARAM_BUFFERS_BUFFERS: u32 = 1;
pub const SPA_PARAM_BUFFERS_DATA_TYPE: u32 = 6;
/// `<spa/pod/pod.h>`: `SPA_POD_PROP_FLAG_MANDATORY = (1u << 3)`.
pub const SPA_POD_PROP_FLAG_MANDATORY: u32 = 1 << 3;
pub const SPA_CHOICE_NONE: u32 = 0;
pub const SPA_CHOICE_RANGE: u32 = 1;
pub const SPA_CHOICE_ENUM: u32 = 3;
pub const SPA_CHOICE_FLAGS: u32 = 4;

pub const SPA_VIDEO_FORMAT_RGBX: u32 = 7;
pub const SPA_VIDEO_FORMAT_BGRX: u32 = 8;
pub const SPA_VIDEO_FORMAT_RGBA: u32 = 11;
pub const SPA_VIDEO_FORMAT_BGRA: u32 = 12;

pub const SPA_DATA_MEM_PTR: u32 = 1;
pub const SPA_DATA_MEM_FD: u32 = 2;
pub const SPA_DATA_DMA_BUF: u32 = 3;

/// `<spa/buffer/buffer.h>`: `SPA_CHUNK_FLAG_CORRUPTED`.
pub const SPA_CHUNK_FLAG_CORRUPTED: i32 = 1 << 0;

/// `<pipewire/stream.h>`: `enum pw_stream_state`.
pub const PW_STREAM_STATE_ERROR: i32 = -1;
pub const PW_STREAM_STATE_UNCONNECTED: i32 = 0;
pub const PW_STREAM_STATE_CONNECTING: i32 = 1;
pub const PW_STREAM_STATE_PAUSED: i32 = 2;
pub const PW_STREAM_STATE_STREAMING: i32 = 3;

/// Sanitizes a DBus connection's unique name (`:1.42`) into the portal path component (`1_42`).
pub fn sender_token(unique_name: &str) -> Result<String, WaylandError> {
    let trimmed = unique_name.strip_prefix(':').unwrap_or(unique_name);
    if trimmed.is_empty() {
        return Err(WaylandError::Protocol);
    }
    let sanitized: String = trimmed
        .chars()
        .map(|ch| if ch == '.' { '_' } else { ch })
        .collect();
    if !is_valid_path_token(&sanitized) {
        return Err(WaylandError::Protocol);
    }
    Ok(sanitized)
}

fn is_valid_path_token(token: &str) -> bool {
    !token.is_empty()
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// Predictable `org.freedesktop.portal.Request` object path for `unique_name` and `handle_token`.
pub fn request_object_path(unique_name: &str, handle_token: &str) -> Result<String, WaylandError> {
    if !is_valid_path_token(handle_token) {
        return Err(WaylandError::Protocol);
    }
    let sender = sender_token(unique_name)?;
    Ok(format!(
        "/org/freedesktop/portal/desktop/request/{sender}/{handle_token}"
    ))
}

/// Predictable `org.freedesktop.portal.Session` object path for `unique_name` and `session_token`.
pub fn session_object_path(unique_name: &str, session_token: &str) -> Result<String, WaylandError> {
    if !is_valid_path_token(session_token) {
        return Err(WaylandError::Protocol);
    }
    let sender = sender_token(unique_name)?;
    Ok(format!(
        "/org/freedesktop/portal/desktop/session/{sender}/{session_token}"
    ))
}

/// One translated RemoteDesktop portal input call.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PortalInputEvent {
    PointerMotionAbsolute { stream: u32, x: f64, y: f64 },
    PointerMotion { dx: f64, dy: f64 },
    PointerButton { button: i32, state: u32 },
    PointerAxisDiscrete { axis: u32, steps: i32 },
    KeyboardKeycode { keycode: i32, state: u32 },
}

/// Scales normalized wire coordinates (`0..=65535`) into pixel coordinates on a stream of
/// `width` x `height`.
pub fn scale_pointer_position(x: u16, y: u16, width: u32, height: u32) -> (f64, f64) {
    if width == 0 || height == 0 {
        return (0.0, 0.0);
    }
    let px = (f64::from(x) / 65535.0) * f64::from(width);
    let py = (f64::from(y) / 65535.0) * f64::from(height);
    (px, py)
}

/// Chooses the coordinate space for `RemoteDesktop.NotifyPointerMotionAbsolute`: the Portal's
/// logical stream `size` (accounting for HiDPI/fractional display scaling on GNOME/KDE) when
/// present and non-zero, falling back to the negotiated PipeWire buffer dimensions otherwise.
pub fn pointer_space_dimensions(
    portal_logical_size: Option<(u32, u32)>,
    pipewire_dimensions: (u32, u32),
) -> (u32, u32) {
    match portal_logical_size {
        Some((w, h)) if w > 0 && h > 0 => (w, h),
        _ => pipewire_dimensions,
    }
}

/// Maps an RDX mouse button edge to `NotifyPointerButton` arguments (`BTN_LEFT`/`RIGHT`/`MIDDLE`).
pub fn map_button(button: Button, down: bool) -> PortalInputEvent {
    PortalInputEvent::PointerButton {
        button: keys::button_code(button) as i32,
        state: u32::from(down),
    }
}

/// Maps an RDX HID physical key edge to `NotifyKeyboardKeycode` arguments (Linux evdev keycode).
pub fn map_key(key: PhysicalKey, down: bool) -> Option<PortalInputEvent> {
    let evdev = keys::key_code(key)?;
    Some(PortalInputEvent::KeyboardKeycode {
        keycode: evdev as i32,
        state: u32::from(down),
    })
}

/// Maps an RDX wheel packet to `NotifyPointerAxisDiscrete` calls, preserving sub-step remainders.
pub fn map_wheel(
    remainder: &mut [i32; 2],
    horizontal: i16,
    vertical: i16,
) -> Vec<PortalInputEvent> {
    let h_steps = keys::scroll_steps(&mut remainder[0], horizontal);
    let v_steps = keys::scroll_steps(&mut remainder[1], vertical);
    let mut events = Vec::new();
    if v_steps != 0 {
        events.push(PortalInputEvent::PointerAxisDiscrete {
            axis: PORTAL_AXIS_VERTICAL,
            steps: v_steps,
        });
    }
    if h_steps != 0 {
        events.push(PortalInputEvent::PointerAxisDiscrete {
            axis: PORTAL_AXIS_HORIZONTAL,
            steps: h_steps,
        });
    }
    events
}

/// Negotiated raw video format from PipeWire `SPA_PARAM_Format`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpaVideoFormat {
    pub format: ShmFormat,
    pub width: u32,
    pub height: u32,
    pub framerate_num: u32,
    pub framerate_den: u32,
    /// Negotiated `SPA_FORMAT_VIDEO_modifier` DRM modifier, or `None` when omitted (SHM/unspecified).
    pub modifier: Option<u64>,
}

/// Whether a PipeWire DMA-BUF plane with `modifier` is safe to CPU-`mmap` as linear rows:
/// only `DRM_FORMAT_MOD_LINEAR` (`0`), `DRM_FORMAT_MOD_INVALID`, or omitted (`None`).
pub const fn can_cpu_mmap_dmabuf(modifier: Option<u64>) -> bool {
    match modifier {
        None => true,
        Some(modifier) => crate::dmabuf::is_mappable_modifier(modifier),
    }
}

/// Whether a PipeWire `spa_chunk` carries valid frame pixel data (non-empty and uncorrupted).
pub const fn is_valid_video_chunk(chunk_size: u32, chunk_flags: i32) -> bool {
    chunk_size > 0 && (chunk_flags & SPA_CHUNK_FLAG_CORRUPTED) == 0
}

/// Tracks PipeWire stream lifecycle transitions for buffer negotiation and disconnect detection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PwStreamState {
    pub ever_connected: bool,
    pub buffers_negotiated: bool,
    pub streaming: bool,
    pub failed: bool,
}

impl PwStreamState {
    /// Applies a PipeWire `state_changed(old, new)` callback. Returns `true` when streaming
    /// readiness or failure state changed.
    pub fn on_state_changed(&mut self, old: i32, new: i32) -> bool {
        let was_ready = self.is_ready_for_damage();
        let was_failed = self.failed;
        if old > PW_STREAM_STATE_UNCONNECTED || new > PW_STREAM_STATE_UNCONNECTED {
            self.ever_connected = true;
        }
        match new.cmp(&PW_STREAM_STATE_UNCONNECTED) {
            std::cmp::Ordering::Less => {
                self.streaming = false;
                self.buffers_negotiated = false;
                self.failed = true;
            }
            std::cmp::Ordering::Equal => {
                self.streaming = false;
                self.buffers_negotiated = false;
                if self.ever_connected {
                    self.failed = true;
                }
            }
            std::cmp::Ordering::Greater => {
                self.streaming = new == PW_STREAM_STATE_STREAMING;
            }
        }
        self.is_ready_for_damage() != was_ready || self.failed != was_failed
    }

    /// Records whether `SPA_PARAM_Buffers` negotiation succeeded (`true`) or was cleared/failed.
    pub fn on_buffers_negotiated(&mut self, negotiated: bool, fatal: bool) {
        self.buffers_negotiated = negotiated;
        if fatal {
            self.streaming = false;
            self.failed = true;
        }
    }

    /// Whether the stream completed buffer negotiation, is actively streaming, and has not failed.
    pub fn is_ready_for_damage(&self) -> bool {
        self.buffers_negotiated && self.streaming && !self.failed
    }
}

impl SpaVideoFormat {
    /// Effective refresh rate in whole Hz clamped to `30..=120`, falling back to `60` Hz when
    /// PipeWire reports no positive framerate.
    pub fn refresh_hz(&self) -> u32 {
        if self.framerate_num == 0 || self.framerate_den == 0 {
            return 60;
        }
        let rounded = (u64::from(self.framerate_num)
            .saturating_add(u64::from(self.framerate_den) / 2))
            / u64::from(self.framerate_den);
        (rounded as u32).clamp(30, 120)
    }
}

/// Maps a PipeWire `spa_video_format` enum value to [`ShmFormat`] for BGRA conversion.
pub fn spa_video_format_to_shm(spa_format: u32) -> Option<ShmFormat> {
    match spa_format {
        SPA_VIDEO_FORMAT_BGRX | SPA_VIDEO_FORMAT_BGRA => Some(ShmFormat::Xrgb8888),
        SPA_VIDEO_FORMAT_RGBX | SPA_VIDEO_FORMAT_RGBA => Some(ShmFormat::Xbgr8888),
        _ => None,
    }
}

/// Validates a PipeWire `spa_chunk.stride` for a 32-bit packed row of `width` pixels.
///
/// PipeWire may report `0` when rows are tightly packed; negative or sub-row strides are refused.
pub fn effective_stride(chunk_stride: i32, width: u32) -> Option<u32> {
    if chunk_stride < 0 || width == 0 {
        return None;
    }
    let min_row = width.checked_mul(4)?;
    if chunk_stride == 0 {
        Some(min_row)
    } else {
        let stride = chunk_stride as u32;
        (stride >= min_row).then_some(stride)
    }
}

/// Converts a single PipeWire video buffer plane slice into packed opaque BGRA pixels.
pub fn extract_pipewire_frame(
    format: SpaVideoFormat,
    data: &[u8],
    chunk_offset: u32,
    chunk_size: u32,
    chunk_stride: i32,
) -> Result<Vec<u8>, WaylandError> {
    if chunk_size == 0 {
        return Err(WaylandError::Format);
    }
    let stride = effective_stride(chunk_stride, format.width).ok_or(WaylandError::Format)?;
    let start = chunk_offset as usize;
    let end = start
        .checked_add(chunk_size as usize)
        .ok_or(WaylandError::Format)?;
    if end > data.len() || start >= end {
        return Err(WaylandError::Format);
    }
    to_bgra(
        format.format,
        &data[start..end],
        format.width,
        format.height,
        stride,
        false,
    )
}

fn pad8(len: usize) -> usize {
    (len + 7) & !7
}

fn push_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn push_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn push_pad8(out: &mut Vec<u8>) {
    while !out.len().is_multiple_of(8) {
        out.push(0);
    }
}

fn build_video_enum_format_pod_inner(linear_modifier: bool) -> Vec<u8> {
    let mut body = Vec::with_capacity(288);
    push_u32(&mut body, SPA_OBJECT_FORMAT);
    push_u32(&mut body, SPA_PARAM_ENUM_FORMAT);

    // Property: mediaType = video
    push_u32(&mut body, SPA_FORMAT_MEDIA_TYPE);
    push_u32(&mut body, 0);
    push_u32(&mut body, 4);
    push_u32(&mut body, SPA_TYPE_ID);
    push_u32(&mut body, SPA_MEDIA_TYPE_VIDEO);
    push_pad8(&mut body);

    // Property: mediaSubtype = raw
    push_u32(&mut body, SPA_FORMAT_MEDIA_SUBTYPE);
    push_u32(&mut body, 0);
    push_u32(&mut body, 4);
    push_u32(&mut body, SPA_TYPE_ID);
    push_u32(&mut body, SPA_MEDIA_SUBTYPE_RAW);
    push_pad8(&mut body);

    // Property: video.format = Enum(default=BGRx, BGRx, BGRA, RGBx, RGBA)
    let formats = [
        SPA_VIDEO_FORMAT_BGRX,
        SPA_VIDEO_FORMAT_BGRX,
        SPA_VIDEO_FORMAT_BGRA,
        SPA_VIDEO_FORMAT_RGBX,
        SPA_VIDEO_FORMAT_RGBA,
    ];
    push_u32(&mut body, SPA_FORMAT_VIDEO_FORMAT);
    push_u32(&mut body, 0);
    let fmt_choice_size = 16 + formats.len() as u32 * 4;
    push_u32(&mut body, fmt_choice_size);
    push_u32(&mut body, SPA_TYPE_CHOICE);
    push_u32(&mut body, SPA_CHOICE_ENUM);
    push_u32(&mut body, 0);
    push_u32(&mut body, 4);
    push_u32(&mut body, SPA_TYPE_ID);
    for fmt in formats {
        push_u32(&mut body, fmt);
    }
    push_pad8(&mut body);

    if linear_modifier {
        // Property: video.modifier = DRM_FORMAT_MOD_LINEAR (0), mandatory for linear DMA-BUF.
        // Compositors that only support tiled GPU modifiers skip this pod and fall through to
        // `build_video_enum_format_shm_pod()` (which omits the modifier property for SHM).
        push_u32(&mut body, SPA_FORMAT_VIDEO_MODIFIER);
        push_u32(&mut body, SPA_POD_PROP_FLAG_MANDATORY);
        push_u32(&mut body, 8);
        push_u32(&mut body, SPA_TYPE_LONG);
        push_u64(&mut body, crate::dmabuf::DRM_FORMAT_MOD_LINEAR);
        push_pad8(&mut body);
    }

    // Property: video.size = Range(default=1920x1080, min=1x1, max=8192x8192)
    push_u32(&mut body, SPA_FORMAT_VIDEO_SIZE);
    push_u32(&mut body, 0);
    push_u32(&mut body, 16 + 3 * 8);
    push_u32(&mut body, SPA_TYPE_CHOICE);
    push_u32(&mut body, SPA_CHOICE_RANGE);
    push_u32(&mut body, 0);
    push_u32(&mut body, 8);
    push_u32(&mut body, SPA_TYPE_RECTANGLE);
    for (w, h) in [(1920u32, 1080u32), (1, 1), (8192, 8192)] {
        push_u32(&mut body, w);
        push_u32(&mut body, h);
    }
    push_pad8(&mut body);

    // Property: video.framerate = Range(default=60/1, min=0/1, max=120/1)
    push_u32(&mut body, SPA_FORMAT_VIDEO_FRAMERATE);
    push_u32(&mut body, 0);
    push_u32(&mut body, 16 + 3 * 8);
    push_u32(&mut body, SPA_TYPE_CHOICE);
    push_u32(&mut body, SPA_CHOICE_RANGE);
    push_u32(&mut body, 0);
    push_u32(&mut body, 8);
    push_u32(&mut body, SPA_TYPE_FRACTION);
    for (num, den) in [(60u32, 1u32), (0, 1), (120, 1)] {
        push_u32(&mut body, num);
        push_u32(&mut body, den);
    }
    push_pad8(&mut body);

    let mut pod = Vec::with_capacity(8 + body.len());
    push_u32(&mut pod, body.len() as u32);
    push_u32(&mut pod, SPA_TYPE_OBJECT);
    pod.extend_from_slice(&body);
    push_pad8(&mut pod);
    pod
}

/// Builds an 8-byte-aligned PipeWire `SPA_OBJECT_Format` (`SPA_PARAM_EnumFormat`) POD advertising
/// raw BGRA/BGRx/RGBA/RGBx capture with `DRM_FORMAT_MOD_LINEAR` (`0`) so CPU-mappable linear
/// DMA-BUFs are negotiated instead of GPU-tiled buffers.
pub fn build_video_enum_format_pod() -> Vec<u8> {
    build_video_enum_format_pod_inner(true)
}

/// Builds an 8-byte-aligned PipeWire `SPA_OBJECT_Format` (`SPA_PARAM_EnumFormat`) POD without
/// `SPA_FORMAT_VIDEO_modifier`, used as a fallback offer for `SPA_DATA_MemFd`/`SPA_DATA_MemPtr`
/// SHM capture when the compositor does not support linear DMA-BUF modifiers.
pub fn build_video_enum_format_shm_pod() -> Vec<u8> {
    build_video_enum_format_pod_inner(false)
}

/// Builds an 8-byte-aligned PipeWire `SPA_OBJECT_ParamBuffers` (`SPA_PARAM_Buffers`) POD
/// completing buffer pool negotiation after `SPA_PARAM_Format` arrives.
pub fn build_buffers_param_pod(allow_dmabuf: bool) -> Vec<u8> {
    let mut body = Vec::with_capacity(128);
    push_u32(&mut body, SPA_OBJECT_PARAM_BUFFERS);
    push_u32(&mut body, SPA_PARAM_BUFFERS);

    // Property: buffers = Range(default=8, min=1, max=32)
    push_u32(&mut body, SPA_PARAM_BUFFERS_BUFFERS);
    push_u32(&mut body, 0);
    push_u32(&mut body, 16 + 3 * 4);
    push_u32(&mut body, SPA_TYPE_CHOICE);
    push_u32(&mut body, SPA_CHOICE_RANGE);
    push_u32(&mut body, 0);
    push_u32(&mut body, 4);
    push_u32(&mut body, SPA_TYPE_INT);
    for count in [8u32, 1, 32] {
        push_u32(&mut body, count);
    }
    push_pad8(&mut body);

    // Property: dataType = Flags((1 << MemFd) | (1 << MemPtr) [| (1 << DmaBuf)])
    let mut data_types: u32 = (1 << SPA_DATA_MEM_FD) | (1 << SPA_DATA_MEM_PTR);
    if allow_dmabuf {
        data_types |= 1 << SPA_DATA_DMA_BUF;
    }
    push_u32(&mut body, SPA_PARAM_BUFFERS_DATA_TYPE);
    push_u32(&mut body, 0);
    push_u32(&mut body, 16 + 2 * 4);
    push_u32(&mut body, SPA_TYPE_CHOICE);
    push_u32(&mut body, SPA_CHOICE_FLAGS);
    push_u32(&mut body, 0);
    push_u32(&mut body, 4);
    push_u32(&mut body, SPA_TYPE_INT);
    push_u32(&mut body, data_types);
    push_u32(&mut body, data_types);
    push_pad8(&mut body);

    let mut pod = Vec::with_capacity(8 + body.len());
    push_u32(&mut pod, body.len() as u32);
    push_u32(&mut pod, SPA_TYPE_OBJECT);
    pod.extend_from_slice(&body);
    push_pad8(&mut pod);
    pod
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice: [u8; 4] = bytes.get(offset..offset + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(slice))
}

fn read_u64_le(bytes: &[u8], offset: usize) -> Option<u64> {
    let slice: [u8; 8] = bytes.get(offset..offset + 8)?.try_into().ok()?;
    Some(u64::from_le_bytes(slice))
}

fn read_pod_u32(pod_type: u32, payload: &[u8], expected_type: u32) -> Option<u32> {
    if pod_type == expected_type {
        return read_u32_le(payload, 0);
    }
    if pod_type == SPA_TYPE_CHOICE && payload.len() >= 20 {
        let child_size = read_u32_le(payload, 8)?;
        let child_type = read_u32_le(payload, 12)?;
        if child_type == expected_type && child_size >= 4 {
            return read_u32_le(payload, 16);
        }
    }
    None
}

fn read_pod_u64(pod_type: u32, payload: &[u8], expected_type: u32) -> Option<u64> {
    if pod_type == expected_type {
        return read_u64_le(payload, 0);
    }
    if pod_type == SPA_TYPE_CHOICE && payload.len() >= 24 {
        let child_size = read_u32_le(payload, 8)?;
        let child_type = read_u32_le(payload, 12)?;
        if child_type == expected_type && child_size >= 8 {
            return read_u64_le(payload, 16);
        }
    }
    None
}

fn read_pod_pair_u32(pod_type: u32, payload: &[u8], expected_type: u32) -> Option<(u32, u32)> {
    if pod_type == expected_type {
        return Some((read_u32_le(payload, 0)?, read_u32_le(payload, 4)?));
    }
    if pod_type == SPA_TYPE_CHOICE && payload.len() >= 24 {
        let child_size = read_u32_le(payload, 8)?;
        let child_type = read_u32_le(payload, 12)?;
        if child_type == expected_type && child_size >= 8 {
            return Some((read_u32_le(payload, 16)?, read_u32_le(payload, 20)?));
        }
    }
    None
}

/// Parses a PipeWire `SPA_OBJECT_Format` POD into a [`SpaVideoFormat`].
pub fn parse_spa_format_pod(bytes: &[u8]) -> Option<SpaVideoFormat> {
    if bytes.len() < 16 {
        return None;
    }
    let body_size = read_u32_le(bytes, 0)? as usize;
    let pod_type = read_u32_le(bytes, 4)?;
    if pod_type != SPA_TYPE_OBJECT || body_size < 8 || 8 + body_size > bytes.len() {
        return None;
    }
    let object_type = read_u32_le(bytes, 8)?;
    if object_type != SPA_OBJECT_FORMAT {
        return None;
    }

    let mut media_type: Option<u32> = None;
    let mut media_subtype: Option<u32> = None;
    let mut video_format: Option<ShmFormat> = None;
    let mut modifier: Option<u64> = None;
    let mut size: Option<(u32, u32)> = None;
    let mut framerate: (u32, u32) = (60, 1);

    let end = 8 + body_size;
    let mut cursor = 16usize;
    while cursor + 16 <= end {
        let key = read_u32_le(bytes, cursor)?;
        let val_size = read_u32_le(bytes, cursor + 8)? as usize;
        let val_type = read_u32_le(bytes, cursor + 12)?;
        let payload_start = cursor + 16;
        let payload_end = payload_start.checked_add(val_size)?;
        if payload_end > end {
            return None;
        }
        let payload = &bytes[payload_start..payload_end];
        match key {
            SPA_FORMAT_MEDIA_TYPE => {
                media_type = read_pod_u32(val_type, payload, SPA_TYPE_ID);
            }
            SPA_FORMAT_MEDIA_SUBTYPE => {
                media_subtype = read_pod_u32(val_type, payload, SPA_TYPE_ID);
            }
            SPA_FORMAT_VIDEO_FORMAT => {
                if let Some(raw_fmt) = read_pod_u32(val_type, payload, SPA_TYPE_ID) {
                    video_format = spa_video_format_to_shm(raw_fmt);
                }
            }
            SPA_FORMAT_VIDEO_MODIFIER => {
                modifier = Some(read_pod_u64(val_type, payload, SPA_TYPE_LONG)?);
            }
            SPA_FORMAT_VIDEO_SIZE => {
                size = read_pod_pair_u32(val_type, payload, SPA_TYPE_RECTANGLE);
            }
            SPA_FORMAT_VIDEO_FRAMERATE => {
                if let Some(frac) = read_pod_pair_u32(val_type, payload, SPA_TYPE_FRACTION) {
                    framerate = frac;
                }
            }
            _ => {}
        }
        cursor = payload_start.checked_add(pad8(val_size))?;
    }

    if let Some(mt) = media_type {
        if mt != SPA_MEDIA_TYPE_VIDEO {
            return None;
        }
    }
    if let Some(st) = media_subtype {
        if st != SPA_MEDIA_SUBTYPE_RAW {
            return None;
        }
    }
    let format = video_format?;
    let (width, height) = size?;
    if width == 0 || height == 0 {
        return None;
    }
    Some(SpaVideoFormat {
        format,
        width,
        height,
        framerate_num: framerate.0,
        framerate_den: framerate.1,
        modifier,
    })
}

/// Whether a wlroots startup failure should fall back to XDG Portal + PipeWire.
pub fn should_fallback_to_portal(error: WaylandError) -> bool {
    matches!(
        error,
        WaylandError::NoScreencopy | WaylandError::NoVirtualInput
    )
}

/// Selected Wayland desktop backend after probing wlroots and optional portal fallback.
#[derive(Debug, PartialEq, Eq)]
pub enum BackendSelection<W, P> {
    Wlroots(W),
    Portal(P),
}

/// Selects wlroots first; falls back to the XDG Portal + PipeWire backend only when the
/// compositor lacks wlroots screencopy or virtual input protocols. If the portal fallback also
/// fails, returns the original wlroots capability error so the host reports
/// `wayland_compositor_unsupported` only when both paths are unavailable.
pub fn resolve_backend<W, P>(
    wlroots: Result<W, WaylandError>,
    portal: impl FnOnce() -> Result<P, WaylandError>,
) -> Result<BackendSelection<W, P>, WaylandError> {
    match wlroots {
        Ok(client) => Ok(BackendSelection::Wlroots(client)),
        Err(error) if should_fallback_to_portal(error) => match portal() {
            Ok(backend) => Ok(BackendSelection::Portal(backend)),
            Err(_) => Err(error),
        },
        Err(error) => Err(error),
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use crate::client::Frame;
    use crate::dmabuf::{
        dma_buf_sync, DMA_BUF_SYNC_END, DMA_BUF_SYNC_READ, DMA_BUF_SYNC_START,
        DRM_FORMAT_MOD_LINEAR,
    };
    use futures_util::{FutureExt, StreamExt};
    use std::collections::HashMap;
    use std::ffi::{c_char, c_int, c_void};
    use std::os::fd::{AsRawFd, IntoRawFd, OwnedFd, RawFd};
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use zbus::message::Type as MessageType;
    use zbus::zvariant::{OwnedFd as ZbusOwnedFd, OwnedObjectPath, OwnedValue, Value};
    use zbus::{Connection, MatchRule, MessageStream};

    const PORTAL_CALL_TIMEOUT: Duration = Duration::from_secs(5);
    const PORTAL_START_TIMEOUT: Duration = Duration::from_secs(30);
    const PORTAL_INPUT_TIMEOUT: Duration = Duration::from_secs(2);
    const SESSION_POLL_IDLE_INTERVAL: Duration = Duration::from_millis(50);
    const SESSION_POLL_ACTIVE_INTERVAL: Duration = Duration::from_millis(200);
    const SESSION_POLL_WAIT: Duration = Duration::from_millis(1);
    const MAX_SPA_POD_BYTES: usize = 64 * 1024;
    const MAX_PW_FRAME_BYTES: usize = 256 * 1024 * 1024;
    const MAX_CONSECUTIVE_READ_FAILURES: u32 = 8;
    const MAX_POST_FALLBACK_DMABUF_ERRORS: u32 = 8;

    const PW_VERSION_STREAM_EVENTS: u32 = 2;
    const PW_DIRECTION_INPUT: u32 = 0;
    const PW_STREAM_FLAG_AUTOCONNECT: u32 = 1 << 0;
    const PW_STREAM_FLAG_MAP_BUFFERS: u32 = 1 << 2;

    #[repr(C)]
    struct PwThreadLoopRaw {
        _opaque: [u8; 0],
    }
    #[repr(C)]
    struct PwLoopRaw {
        _opaque: [u8; 0],
    }
    #[repr(C)]
    struct PwContextRaw {
        _opaque: [u8; 0],
    }
    #[repr(C)]
    struct PwCoreRaw {
        _opaque: [u8; 0],
    }
    #[repr(C)]
    struct PwStreamRaw {
        _opaque: [u8; 0],
    }
    #[repr(C)]
    struct PwPropertiesRaw {
        _opaque: [u8; 0],
    }

    #[repr(C)]
    struct SpaList {
        next: *mut SpaList,
        prev: *mut SpaList,
    }

    #[repr(C)]
    struct SpaCallbacks {
        funcs: *const c_void,
        data: *mut c_void,
    }

    #[repr(C)]
    struct SpaHook {
        link: SpaList,
        cb: SpaCallbacks,
        removed: Option<unsafe extern "C" fn(*mut SpaHook)>,
        priv_data: *mut c_void,
    }

    impl Default for SpaHook {
        fn default() -> Self {
            Self {
                link: SpaList {
                    next: std::ptr::null_mut(),
                    prev: std::ptr::null_mut(),
                },
                cb: SpaCallbacks {
                    funcs: std::ptr::null(),
                    data: std::ptr::null_mut(),
                },
                removed: None,
                priv_data: std::ptr::null_mut(),
            }
        }
    }

    #[repr(C)]
    struct SpaPodHeader {
        size: u32,
        pod_type: u32,
    }

    #[repr(C)]
    struct SpaChunk {
        offset: u32,
        size: u32,
        stride: i32,
        flags: i32,
    }

    #[repr(C)]
    struct SpaData {
        data_type: u32,
        flags: u32,
        fd: i64,
        mapoffset: u32,
        maxsize: u32,
        data: *mut c_void,
        chunk: *mut SpaChunk,
    }

    #[repr(C)]
    struct SpaMeta {
        meta_type: u32,
        size: u32,
        data: *mut c_void,
    }

    #[repr(C)]
    struct SpaBuffer {
        n_metas: u32,
        n_datas: u32,
        metas: *mut SpaMeta,
        datas: *mut SpaData,
    }

    #[repr(C)]
    struct PwBuffer {
        buffer: *mut SpaBuffer,
        user_data: *mut c_void,
        size: u64,
        requested: u64,
        time: u64,
    }

    #[repr(C)]
    struct PwStreamEvents {
        version: u32,
        destroy: Option<unsafe extern "C" fn(*mut c_void)>,
        state_changed: Option<unsafe extern "C" fn(*mut c_void, c_int, c_int, *const c_char)>,
        control_info: Option<unsafe extern "C" fn(*mut c_void, u32, *const c_void)>,
        io_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *mut c_void, u32)>,
        param_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *const SpaPodHeader)>,
        add_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut PwBuffer)>,
        remove_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut PwBuffer)>,
        process: Option<unsafe extern "C" fn(*mut c_void)>,
        drained: Option<unsafe extern "C" fn(*mut c_void)>,
        command: Option<unsafe extern "C" fn(*mut c_void, *const c_void)>,
        trigger_done: Option<unsafe extern "C" fn(*mut c_void)>,
    }

    type FnPwInit = unsafe extern "C" fn(*mut c_int, *mut *mut *mut c_char);
    type FnPwThreadLoopNew =
        unsafe extern "C" fn(*const c_char, *const c_void) -> *mut PwThreadLoopRaw;
    type FnPwThreadLoopStart = unsafe extern "C" fn(*mut PwThreadLoopRaw) -> c_int;
    type FnPwThreadLoopStop = unsafe extern "C" fn(*mut PwThreadLoopRaw);
    type FnPwThreadLoopDestroy = unsafe extern "C" fn(*mut PwThreadLoopRaw);
    type FnPwThreadLoopLock = unsafe extern "C" fn(*mut PwThreadLoopRaw);
    type FnPwThreadLoopUnlock = unsafe extern "C" fn(*mut PwThreadLoopRaw);
    type FnPwThreadLoopGetLoop = unsafe extern "C" fn(*mut PwThreadLoopRaw) -> *mut PwLoopRaw;
    type FnPwContextNew =
        unsafe extern "C" fn(*mut PwLoopRaw, *mut PwPropertiesRaw, usize) -> *mut PwContextRaw;
    type FnPwContextConnectFd = unsafe extern "C" fn(
        *mut PwContextRaw,
        c_int,
        *mut PwPropertiesRaw,
        usize,
    ) -> *mut PwCoreRaw;
    type FnPwContextDestroy = unsafe extern "C" fn(*mut PwContextRaw);
    type FnPwCoreDisconnect = unsafe extern "C" fn(*mut PwCoreRaw) -> c_int;
    type FnPwStreamNew = unsafe extern "C" fn(
        *mut PwCoreRaw,
        *const c_char,
        *mut PwPropertiesRaw,
    ) -> *mut PwStreamRaw;
    type FnPwStreamAddListener =
        unsafe extern "C" fn(*mut PwStreamRaw, *mut SpaHook, *const PwStreamEvents, *mut c_void);
    type FnPwStreamConnect = unsafe extern "C" fn(
        *mut PwStreamRaw,
        u32,
        u32,
        u32,
        *mut *const SpaPodHeader,
        u32,
    ) -> c_int;
    type FnPwStreamUpdateParams =
        unsafe extern "C" fn(*mut PwStreamRaw, *mut *const SpaPodHeader, u32) -> c_int;
    type FnPwStreamDequeueBuffer = unsafe extern "C" fn(*mut PwStreamRaw) -> *mut PwBuffer;
    type FnPwStreamQueueBuffer = unsafe extern "C" fn(*mut PwStreamRaw, *mut PwBuffer) -> c_int;
    type FnPwStreamDestroy = unsafe extern "C" fn(*mut PwStreamRaw);
    type FnPwPropertiesNew = unsafe extern "C" fn(*const c_char, ...) -> *mut PwPropertiesRaw;

    struct PwLib {
        _handle: *mut c_void,
        init: FnPwInit,
        thread_loop_new: FnPwThreadLoopNew,
        thread_loop_start: FnPwThreadLoopStart,
        thread_loop_stop: FnPwThreadLoopStop,
        thread_loop_destroy: FnPwThreadLoopDestroy,
        thread_loop_lock: FnPwThreadLoopLock,
        thread_loop_unlock: FnPwThreadLoopUnlock,
        thread_loop_get_loop: FnPwThreadLoopGetLoop,
        context_new: FnPwContextNew,
        context_connect_fd: FnPwContextConnectFd,
        context_destroy: FnPwContextDestroy,
        core_disconnect: FnPwCoreDisconnect,
        stream_new: FnPwStreamNew,
        stream_add_listener: FnPwStreamAddListener,
        stream_connect: FnPwStreamConnect,
        stream_update_params: FnPwStreamUpdateParams,
        stream_dequeue_buffer: FnPwStreamDequeueBuffer,
        stream_queue_buffer: FnPwStreamQueueBuffer,
        stream_destroy: FnPwStreamDestroy,
        properties_new: FnPwPropertiesNew,
    }

    unsafe impl Send for PwLib {}
    unsafe impl Sync for PwLib {}

    unsafe fn load_symbol<T>(handle: *mut c_void, name: *const c_char) -> Option<T> {
        const { assert!(std::mem::size_of::<T>() == std::mem::size_of::<*mut c_void>()) };
        let ptr = unsafe { libc::dlsym(handle, name) };
        if ptr.is_null() {
            return None;
        }
        Some(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&ptr) })
    }

    // `libpipewire-0.3.so.0` initializes process-global state via `pw_init`; cache once and never `dlclose`.
    static PW_LIB: std::sync::OnceLock<Option<PwLib>> = std::sync::OnceLock::new();

    impl PwLib {
        fn get() -> Option<&'static Self> {
            PW_LIB.get_or_init(Self::load).as_ref()
        }

        fn load() -> Option<Self> {
            let handle = unsafe {
                libc::dlopen(
                    c"libpipewire-0.3.so.0".as_ptr(),
                    libc::RTLD_LAZY | libc::RTLD_LOCAL,
                )
            };
            if handle.is_null() {
                return None;
            }
            let loaded = unsafe {
                (|| -> Option<Self> {
                    Some(Self {
                        _handle: handle,
                        init: load_symbol(handle, c"pw_init".as_ptr())?,
                        thread_loop_new: load_symbol(handle, c"pw_thread_loop_new".as_ptr())?,
                        thread_loop_start: load_symbol(handle, c"pw_thread_loop_start".as_ptr())?,
                        thread_loop_stop: load_symbol(handle, c"pw_thread_loop_stop".as_ptr())?,
                        thread_loop_destroy: load_symbol(
                            handle,
                            c"pw_thread_loop_destroy".as_ptr(),
                        )?,
                        thread_loop_lock: load_symbol(handle, c"pw_thread_loop_lock".as_ptr())?,
                        thread_loop_unlock: load_symbol(handle, c"pw_thread_loop_unlock".as_ptr())?,
                        thread_loop_get_loop: load_symbol(
                            handle,
                            c"pw_thread_loop_get_loop".as_ptr(),
                        )?,
                        context_new: load_symbol(handle, c"pw_context_new".as_ptr())?,
                        context_connect_fd: load_symbol(handle, c"pw_context_connect_fd".as_ptr())?,
                        context_destroy: load_symbol(handle, c"pw_context_destroy".as_ptr())?,
                        core_disconnect: load_symbol(handle, c"pw_core_disconnect".as_ptr())?,
                        stream_new: load_symbol(handle, c"pw_stream_new".as_ptr())?,
                        stream_add_listener: load_symbol(
                            handle,
                            c"pw_stream_add_listener".as_ptr(),
                        )?,
                        stream_connect: load_symbol(handle, c"pw_stream_connect".as_ptr())?,
                        stream_update_params: load_symbol(
                            handle,
                            c"pw_stream_update_params".as_ptr(),
                        )?,
                        stream_dequeue_buffer: load_symbol(
                            handle,
                            c"pw_stream_dequeue_buffer".as_ptr(),
                        )?,
                        stream_queue_buffer: load_symbol(
                            handle,
                            c"pw_stream_queue_buffer".as_ptr(),
                        )?,
                        stream_destroy: load_symbol(handle, c"pw_stream_destroy".as_ptr())?,
                        properties_new: load_symbol(handle, c"pw_properties_new".as_ptr())?,
                    })
                })()
            };
            if let Some(lib) = &loaded {
                unsafe {
                    (lib.init)(std::ptr::null_mut(), std::ptr::null_mut());
                }
            }
            loaded
        }
    }

    fn align_pod(bytes: &[u8]) -> Vec<u64> {
        let mut aligned = vec![0u64; bytes.len().div_ceil(8)];
        if !bytes.is_empty() {
            // SAFETY: `aligned` has `>= bytes.len()` writable bytes and does not overlap `bytes`.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    bytes.as_ptr(),
                    aligned.as_mut_ptr().cast::<u8>(),
                    bytes.len(),
                );
            }
        }
        aligned
    }

    struct PipeWireShared {
        format: Mutex<Option<SpaVideoFormat>>,
        latest_frame: Mutex<Option<Frame>>,
        lifecycle: Mutex<PwStreamState>,
        refresh_hz: AtomicU32,
        ready_for_damage: AtomicBool,
        failed: AtomicBool,
        dmabuf_disabled: AtomicBool,
        dmabuf_fallback_requested: AtomicBool,
        consecutive_failures: AtomicU32,
        wake: Arc<OwnedFd>,
    }

    impl PipeWireShared {
        fn sync_lifecycle(&self, state: PwStreamState) {
            if state.failed {
                self.failed.store(true, Ordering::Release);
            }
            let ready = state.is_ready_for_damage() && !self.failed.load(Ordering::Acquire);
            self.ready_for_damage.store(ready, Ordering::Release);
        }

        fn mark_failed(&self) {
            self.failed.store(true, Ordering::Release);
            self.ready_for_damage.store(false, Ordering::Release);
            wake_desktop(&self.wake);
        }
    }

    struct PipeWireCallbackState {
        lib: &'static PwLib,
        stream: *mut PwStreamRaw,
        shared: Arc<PipeWireShared>,
        hook: SpaHook,
        events: PwStreamEvents,
    }

    fn wake_desktop(fd: &OwnedFd) {
        let value = 1_u64.to_ne_bytes();
        let _ = unsafe { libc::write(fd.as_raw_fd(), value.as_ptr().cast(), value.len()) };
    }

    unsafe extern "C" fn on_stream_state_changed(
        user_data: *mut c_void,
        old: c_int,
        state: c_int,
        _error: *const c_char,
    ) {
        if user_data.is_null() {
            return;
        }
        let cb = unsafe { &*(user_data as *const PipeWireCallbackState) };
        let changed = if let Ok(mut lifecycle) = cb.shared.lifecycle.lock() {
            let changed = lifecycle.on_state_changed(old, state);
            cb.shared.sync_lifecycle(*lifecycle);
            changed
        } else {
            cb.shared.mark_failed();
            true
        };
        if changed {
            wake_desktop(&cb.shared.wake);
        }
    }

    unsafe extern "C" fn on_stream_param_changed(
        user_data: *mut c_void,
        id: u32,
        param: *const SpaPodHeader,
    ) {
        if user_data.is_null() || id != SPA_PARAM_FORMAT {
            return;
        }
        let cb = unsafe { &*(user_data as *const PipeWireCallbackState) };
        if param.is_null() {
            if let Ok(mut lifecycle) = cb.shared.lifecycle.lock() {
                lifecycle.on_buffers_negotiated(false, false);
                cb.shared.sync_lifecycle(*lifecycle);
            }
            wake_desktop(&cb.shared.wake);
            return;
        }
        if cb.stream.is_null() {
            return;
        }
        let header = unsafe { &*param };
        let total = 8usize.saturating_add(header.size as usize);
        if total > MAX_SPA_POD_BYTES {
            return;
        }
        let bytes = unsafe { std::slice::from_raw_parts(param as *const u8, total) };
        let Some(format) = parse_spa_format_pod(bytes) else {
            return;
        };
        cb.shared
            .refresh_hz
            .store(format.refresh_hz(), Ordering::Release);
        if let Ok(mut guard) = cb.shared.format.lock() {
            *guard = Some(format);
        }
        // Only advertise SPA_DATA_DmaBuf when we explicitly negotiated DRM_FORMAT_MOD_LINEAR and
        // haven't fallen back to SHM; otherwise negotiate MemFd/MemPtr so Mutter/KWin deliver
        // CPU-readable linear buffers instead of tiled GPU DMA-BUFs.
        let allow_dmabuf = !cb.shared.dmabuf_disabled.load(Ordering::Acquire)
            && format.modifier == Some(DRM_FORMAT_MOD_LINEAR);
        let buffers_pod = align_pod(&build_buffers_param_pod(allow_dmabuf));
        let mut param_ptr = buffers_pod.as_ptr().cast::<SpaPodHeader>();
        let rc = unsafe { (cb.lib.stream_update_params)(cb.stream, &mut param_ptr, 1) };
        let negotiated = rc >= 0;
        if let Ok(mut lifecycle) = cb.shared.lifecycle.lock() {
            lifecycle.on_buffers_negotiated(negotiated, !negotiated);
            cb.shared.sync_lifecycle(*lifecycle);
        } else {
            cb.shared.mark_failed();
        }
        wake_desktop(&cb.shared.wake);
    }

    enum ReadPlane {
        Frame(Vec<u8>),
        /// Empty or corrupted chunk (e.g. cursor/metadata-only PipeWire buffer): skip cleanly.
        Skip,
        /// DMA-BUF carries a non-linear modifier or failed `mmap`/`DMA_BUF_IOCTL_SYNC`: switch to SHM.
        DmabufUnmappable,
        /// Non-DMA-BUF plane failed to map or decode.
        Failed,
    }

    fn read_plane_bgra(plane: &SpaData, chunk: &SpaChunk, format: SpaVideoFormat) -> ReadPlane {
        if !is_valid_video_chunk(chunk.size, chunk.flags) {
            return ReadPlane::Skip;
        }
        let maxsize = plane.maxsize as usize;
        if maxsize == 0 || maxsize > MAX_PW_FRAME_BYTES {
            return ReadPlane::Failed;
        }
        let fd = i32::try_from(plane.fd).ok().filter(|&fd| fd >= 0);

        match plane.data_type {
            SPA_DATA_DMA_BUF => {
                if !can_cpu_mmap_dmabuf(format.modifier) {
                    return ReadPlane::DmabufUnmappable;
                }
                let Some(fd) = fd else {
                    return ReadPlane::DmabufUnmappable;
                };
                if !plane.data.is_null() {
                    if dma_buf_sync(fd, DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ).is_err() {
                        return ReadPlane::DmabufUnmappable;
                    }
                    let slice =
                        unsafe { std::slice::from_raw_parts(plane.data as *const u8, maxsize) };
                    let bgra = extract_pipewire_frame(
                        format,
                        slice,
                        chunk.offset,
                        chunk.size,
                        chunk.stride,
                    );
                    let _ = dma_buf_sync(fd, DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ);
                    match bgra {
                        Ok(pixels) => ReadPlane::Frame(pixels),
                        Err(_) => ReadPlane::Failed,
                    }
                } else {
                    read_mmap_plane(fd, plane.mapoffset, maxsize, chunk, format, true)
                }
            }
            SPA_DATA_MEM_FD if plane.data.is_null() => {
                let Some(fd) = fd else {
                    return ReadPlane::Failed;
                };
                read_mmap_plane(fd, plane.mapoffset, maxsize, chunk, format, false)
            }
            SPA_DATA_MEM_PTR | SPA_DATA_MEM_FD => {
                if plane.data.is_null() {
                    return ReadPlane::Failed;
                }
                let slice = unsafe { std::slice::from_raw_parts(plane.data as *const u8, maxsize) };
                match extract_pipewire_frame(format, slice, chunk.offset, chunk.size, chunk.stride)
                {
                    Ok(pixels) => ReadPlane::Frame(pixels),
                    Err(_) => ReadPlane::Failed,
                }
            }
            _ => ReadPlane::Failed,
        }
    }

    fn read_mmap_plane(
        fd: RawFd,
        mapoffset: u32,
        maxsize: usize,
        chunk: &SpaChunk,
        format: SpaVideoFormat,
        is_dmabuf: bool,
    ) -> ReadPlane {
        let map_err = if is_dmabuf {
            ReadPlane::DmabufUnmappable
        } else {
            ReadPlane::Failed
        };
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        let Some(page_size) = usize::try_from(page_size).ok().filter(|&p| p > 0) else {
            return ReadPlane::Failed;
        };
        let raw_offset = mapoffset as usize;
        let aligned_offset = raw_offset & !(page_size - 1);
        let delta = raw_offset - aligned_offset;
        let Some(map_len) = delta.checked_add(maxsize) else {
            return ReadPlane::Failed;
        };
        if map_len == 0 || map_len > MAX_PW_FRAME_BYTES + page_size {
            return ReadPlane::Failed;
        }

        if is_dmabuf && dma_buf_sync(fd, DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ).is_err() {
            return map_err;
        }
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                map_len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd,
                aligned_offset as libc::off_t,
            )
        };
        if ptr == libc::MAP_FAILED {
            if is_dmabuf {
                let _ = dma_buf_sync(fd, DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ);
            }
            return map_err;
        }
        let mapped = unsafe { std::slice::from_raw_parts((ptr as *const u8).add(delta), maxsize) };
        let bgra = extract_pipewire_frame(format, mapped, chunk.offset, chunk.size, chunk.stride);
        unsafe {
            libc::munmap(ptr, map_len);
        }
        if is_dmabuf {
            let _ = dma_buf_sync(fd, DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ);
        }
        match bgra {
            Ok(pixels) => ReadPlane::Frame(pixels),
            Err(_) => ReadPlane::Failed,
        }
    }

    unsafe extern "C" fn on_stream_process(user_data: *mut c_void) {
        if user_data.is_null() {
            return;
        }
        let cb = unsafe { &*(user_data as *const PipeWireCallbackState) };
        if cb.stream.is_null() {
            return;
        }
        let pw_buf = unsafe { (cb.lib.stream_dequeue_buffer)(cb.stream) };
        if pw_buf.is_null() {
            return;
        }
        let format = cb.shared.format.lock().ok().and_then(|guard| *guard);
        if let Some(format) = format {
            let spa_buf = unsafe { (*pw_buf).buffer };
            if !spa_buf.is_null()
                && unsafe { (*spa_buf).n_datas > 0 && !(*spa_buf).datas.is_null() }
            {
                let plane = unsafe { &*(*spa_buf).datas };
                if !plane.chunk.is_null() {
                    let chunk = unsafe { &*plane.chunk };
                    match read_plane_bgra(plane, chunk, format) {
                        ReadPlane::Frame(bgra) => {
                            cb.shared.consecutive_failures.store(0, Ordering::Release);
                            if let Ok(mut latest) = cb.shared.latest_frame.lock() {
                                *latest = Some(Frame {
                                    width: format.width,
                                    height: format.height,
                                    bgra,
                                    dmabuf: None,
                                    damage: Vec::new(),
                                    damaged: true,
                                });
                            }
                            wake_desktop(&cb.shared.wake);
                        }
                        ReadPlane::Skip => {}
                        ReadPlane::DmabufUnmappable => {
                            if !cb.shared.dmabuf_disabled.load(Ordering::Acquire) {
                                cb.shared
                                    .dmabuf_fallback_requested
                                    .store(true, Ordering::Release);
                                wake_desktop(&cb.shared.wake);
                            } else {
                                let fails = cb
                                    .shared
                                    .consecutive_failures
                                    .fetch_add(1, Ordering::AcqRel)
                                    .saturating_add(1);
                                if fails >= MAX_POST_FALLBACK_DMABUF_ERRORS {
                                    cb.shared.mark_failed();
                                }
                            }
                        }
                        ReadPlane::Failed => {
                            let fails = cb
                                .shared
                                .consecutive_failures
                                .fetch_add(1, Ordering::AcqRel)
                                .saturating_add(1);
                            if fails >= MAX_CONSECUTIVE_READ_FAILURES {
                                cb.shared.mark_failed();
                            }
                        }
                    }
                }
            }
        }
        unsafe {
            (cb.lib.stream_queue_buffer)(cb.stream, pw_buf);
        }
    }

    struct PipeWireCapture {
        lib: &'static PwLib,
        thread_loop: *mut PwThreadLoopRaw,
        context: *mut PwContextRaw,
        core: *mut PwCoreRaw,
        stream: *mut PwStreamRaw,
        cb_state: *mut PipeWireCallbackState,
        shared: Arc<PipeWireShared>,
    }

    impl PipeWireCapture {
        fn start(pw_fd: OwnedFd, node_id: u32, wake: Arc<OwnedFd>) -> Result<Self, WaylandError> {
            let lib = PwLib::get().ok_or(WaylandError::NoScreencopy)?;
            let thread_loop =
                unsafe { (lib.thread_loop_new)(c"rdx-pipewire".as_ptr(), std::ptr::null()) };
            if thread_loop.is_null() {
                return Err(WaylandError::CaptureFailed);
            }
            let pw_loop = unsafe { (lib.thread_loop_get_loop)(thread_loop) };
            let context = unsafe { (lib.context_new)(pw_loop, std::ptr::null_mut(), 0) };
            if context.is_null() {
                unsafe {
                    (lib.thread_loop_destroy)(thread_loop);
                }
                return Err(WaylandError::CaptureFailed);
            }
            // `pw_context_connect_fd` takes ownership of `raw_pw_fd` and closes it even on error.
            let raw_pw_fd = pw_fd.into_raw_fd();
            let core =
                unsafe { (lib.context_connect_fd)(context, raw_pw_fd, std::ptr::null_mut(), 0) };
            if core.is_null() {
                unsafe {
                    (lib.context_destroy)(context);
                    (lib.thread_loop_destroy)(thread_loop);
                }
                return Err(WaylandError::CaptureFailed);
            }

            let props = unsafe {
                (lib.properties_new)(
                    c"media.type".as_ptr(),
                    c"Video".as_ptr(),
                    c"media.category".as_ptr(),
                    c"Capture".as_ptr(),
                    c"media.role".as_ptr(),
                    c"Screen".as_ptr(),
                    std::ptr::null::<c_char>(),
                )
            };
            let stream = unsafe { (lib.stream_new)(core, c"rdx-portal-capture".as_ptr(), props) };
            if stream.is_null() {
                unsafe {
                    (lib.core_disconnect)(core);
                    (lib.context_destroy)(context);
                    (lib.thread_loop_destroy)(thread_loop);
                }
                return Err(WaylandError::CaptureFailed);
            }

            let shared = Arc::new(PipeWireShared {
                format: Mutex::new(None),
                latest_frame: Mutex::new(None),
                lifecycle: Mutex::new(PwStreamState::default()),
                refresh_hz: AtomicU32::new(60),
                ready_for_damage: AtomicBool::new(false),
                failed: AtomicBool::new(false),
                dmabuf_disabled: AtomicBool::new(false),
                dmabuf_fallback_requested: AtomicBool::new(false),
                consecutive_failures: AtomicU32::new(0),
                wake,
            });
            let cb_state = Box::into_raw(Box::new(PipeWireCallbackState {
                lib,
                stream,
                shared: Arc::clone(&shared),
                hook: SpaHook::default(),
                events: PwStreamEvents {
                    version: PW_VERSION_STREAM_EVENTS,
                    destroy: None,
                    state_changed: Some(on_stream_state_changed),
                    control_info: None,
                    io_changed: None,
                    param_changed: Some(on_stream_param_changed),
                    add_buffer: None,
                    remove_buffer: None,
                    process: Some(on_stream_process),
                    drained: None,
                    command: None,
                    trigger_done: None,
                },
            }));

            // Offer linear DMA-BUF first, then plain SHM (no modifier) so compositors without
            // DRM_FORMAT_MOD_LINEAR automatically negotiate MemFd/MemPtr instead of tiled buffers.
            let linear_pod = align_pod(&build_video_enum_format_pod());
            let shm_pod = align_pod(&build_video_enum_format_shm_pod());
            let mut param_ptrs = [
                linear_pod.as_ptr().cast::<SpaPodHeader>(),
                shm_pod.as_ptr().cast::<SpaPodHeader>(),
            ];
            unsafe {
                (lib.thread_loop_lock)(thread_loop);
                (lib.stream_add_listener)(
                    stream,
                    &mut (*cb_state).hook,
                    &(*cb_state).events,
                    cb_state.cast(),
                );
                let connected = (lib.stream_connect)(
                    stream,
                    PW_DIRECTION_INPUT,
                    node_id,
                    PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS,
                    param_ptrs.as_mut_ptr(),
                    param_ptrs.len() as u32,
                );
                (lib.thread_loop_unlock)(thread_loop);
                if connected < 0 || (lib.thread_loop_start)(thread_loop) < 0 {
                    (lib.stream_destroy)(stream);
                    (lib.core_disconnect)(core);
                    (lib.context_destroy)(context);
                    (lib.thread_loop_destroy)(thread_loop);
                    drop(Box::from_raw(cb_state));
                    return Err(WaylandError::CaptureFailed);
                }
            }

            Ok(Self {
                lib,
                thread_loop,
                context,
                core,
                stream,
                cb_state,
                shared,
            })
        }

        /// Renegotiates `SPA_PARAM_EnumFormat` to SHM-only (`MemFd`/`MemPtr`) on the PipeWire main
        /// loop when `on_stream_process` observed an unmappable DMA-BUF.
        fn maybe_fallback_to_shm(&self) -> Result<(), WaylandError> {
            if !self
                .shared
                .dmabuf_fallback_requested
                .swap(false, Ordering::AcqRel)
            {
                return Ok(());
            }
            self.shared.dmabuf_disabled.store(true, Ordering::Release);
            self.shared.consecutive_failures.store(0, Ordering::Release);
            let shm_pod = align_pod(&build_video_enum_format_shm_pod());
            let mut param_ptr = shm_pod.as_ptr().cast::<SpaPodHeader>();
            let rc = unsafe {
                (self.lib.thread_loop_lock)(self.thread_loop);
                if let Ok(mut lifecycle) = self.shared.lifecycle.lock() {
                    lifecycle.on_buffers_negotiated(false, false);
                    self.shared.sync_lifecycle(*lifecycle);
                }
                let rc = (self.lib.stream_update_params)(self.stream, &mut param_ptr, 1);
                (self.lib.thread_loop_unlock)(self.thread_loop);
                rc
            };
            if rc < 0 {
                self.shared.mark_failed();
                return Err(WaylandError::CaptureFailed);
            }
            Ok(())
        }

        fn dimensions(&self) -> (u32, u32) {
            self.shared
                .format
                .lock()
                .ok()
                .and_then(|guard| guard.map(|fmt| (fmt.width, fmt.height)))
                .unwrap_or((0, 0))
        }

        fn refresh_hz(&self) -> u32 {
            self.shared.refresh_hz.load(Ordering::Acquire)
        }

        fn is_ready_for_damage(&self) -> bool {
            self.shared.ready_for_damage.load(Ordering::Acquire)
        }

        fn has_failed(&self) -> bool {
            self.shared.failed.load(Ordering::Acquire)
        }

        fn has_frame(&self) -> bool {
            self.shared
                .latest_frame
                .lock()
                .is_ok_and(|slot| slot.is_some())
        }

        fn take_frame(&self) -> Option<Frame> {
            self.shared.latest_frame.lock().ok()?.take()
        }
    }

    impl Drop for PipeWireCapture {
        fn drop(&mut self) {
            unsafe {
                (self.lib.thread_loop_stop)(self.thread_loop);
                (self.lib.stream_destroy)(self.stream);
                (self.lib.core_disconnect)(self.core);
                (self.lib.context_destroy)(self.context);
                (self.lib.thread_loop_destroy)(self.thread_loop);
                drop(Box::from_raw(self.cb_state));
            }
        }
    }

    fn extract_string(value: &OwnedValue) -> Option<String> {
        match &**value {
            Value::Str(s) => Some(s.as_str().to_owned()),
            Value::ObjectPath(path) => Some(path.as_str().to_owned()),
            _ => None,
        }
    }

    fn extract_stream_info(
        results: &HashMap<String, OwnedValue>,
    ) -> Result<(u32, Option<(u32, u32)>), WaylandError> {
        let streams_val = results.get("streams").ok_or(WaylandError::NoOutput)?;
        let Value::Array(streams) = &**streams_val else {
            return Err(WaylandError::Protocol);
        };
        let first = streams.iter().next().ok_or(WaylandError::NoOutput)?;
        let Value::Structure(entry) = first else {
            return Err(WaylandError::Protocol);
        };
        let fields = entry.fields();
        let Some(Value::U32(node_id)) = fields.first() else {
            return Err(WaylandError::Protocol);
        };
        let size = match fields.get(1) {
            Some(Value::Dict(props)) => props.iter().find_map(|(k, v)| {
                let Value::Str(key) = k else {
                    return None;
                };
                if key.as_str() != "size" {
                    return None;
                }
                let inner = match v {
                    Value::Value(boxed) => boxed.as_ref(),
                    other => other,
                };
                let Value::Structure(dims) = inner else {
                    return None;
                };
                match dims.fields() {
                    [Value::I32(w), Value::I32(h)] if *w > 0 && *h > 0 => {
                        Some((*w as u32, *h as u32))
                    }
                    _ => None,
                }
            }),
            _ => None,
        };
        Ok((*node_id, size))
    }

    /// XDG Desktop Portal (RemoteDesktop + ScreenCast) session paired with PipeWire capture.
    pub(crate) struct PortalBackend {
        capture: PipeWireCapture,
        closed_stream: MessageStream,
        connection: Connection,
        runtime: tokio::runtime::Runtime,
        session_path: OwnedObjectPath,
        session_closed: bool,
        last_session_poll: Instant,
        node_id: u32,
        /// Logical stream size reported by `RemoteDesktop.Start` (for HiDPI pointer scaling).
        logical_size: Option<(u32, u32)>,
        wheel_remainder: [i32; 2],
        capturing: bool,
        input_open: bool,
    }

    impl PortalBackend {
        /// Opens a RemoteDesktop + ScreenCast Portal session over DBus and attaches PipeWire
        /// capture to the granted monitor stream.
        pub(crate) fn connect(wake: Arc<OwnedFd>) -> Result<Self, WaylandError> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| WaylandError::Protocol)?;
            let opened = runtime.block_on(open_portal_session())?;
            let capture = PipeWireCapture::start(opened.pw_fd, opened.node_id, wake)?;
            Ok(Self {
                capture,
                closed_stream: opened.closed_stream,
                connection: opened.connection,
                runtime,
                session_path: opened.session_path,
                session_closed: false,
                last_session_poll: Instant::now(),
                node_id: opened.node_id,
                logical_size: opened.logical_size,
                wheel_remainder: [0; 2],
                capturing: false,
                input_open: false,
            })
        }

        fn is_failed(&self) -> bool {
            self.session_closed || self.capture.has_failed()
        }

        fn poll_session_closed(&mut self, wait: Duration) -> bool {
            if self.session_closed {
                return true;
            }
            let runtime = &self.runtime;
            let closed_stream = &mut self.closed_stream;
            let closed = runtime.block_on(async {
                if wait.is_zero() {
                    closed_stream.next().now_or_never().is_some()
                } else {
                    tokio::time::timeout(wait, closed_stream.next())
                        .await
                        .is_ok()
                }
            });
            if closed {
                self.session_closed = true;
            }
            self.session_closed
        }

        pub(crate) fn output_refresh_hz(&self) -> u32 {
            self.capture.refresh_hz()
        }

        pub(crate) fn request_frame(&mut self, _with_cursor: bool) -> Result<(), WaylandError> {
            if self.is_failed() {
                return Err(WaylandError::CaptureFailed);
            }
            self.capturing = true;
            Ok(())
        }

        pub(crate) fn is_capturing(&self) -> bool {
            self.capturing
        }

        pub(crate) fn is_waiting_for_damage(&self) -> bool {
            self.capturing && !self.is_failed() && self.capture.is_ready_for_damage()
        }

        pub(crate) fn cancel_frame(&mut self) {
            self.capturing = false;
        }

        pub(crate) fn reset_damage(&mut self) {}

        pub(crate) fn dispatch_with_wake(
            &mut self,
            limit: Duration,
            wake_fd: Option<RawFd>,
        ) -> Result<(), WaylandError> {
            self.capture.maybe_fallback_to_shm()?;
            if self.is_failed() {
                return Err(WaylandError::CaptureFailed);
            }
            let frame_ready = self.capturing && self.capture.has_frame();
            let poll_interval = if frame_ready {
                SESSION_POLL_ACTIVE_INTERVAL
            } else {
                SESSION_POLL_IDLE_INTERVAL
            };
            let mut remaining_limit = limit;
            if self.last_session_poll.elapsed() >= poll_interval {
                let dbus_wait = limit.min(SESSION_POLL_WAIT);
                let started = Instant::now();
                let closed = self.poll_session_closed(dbus_wait);
                if !dbus_wait.is_zero() {
                    self.last_session_poll = Instant::now();
                    remaining_limit = remaining_limit.saturating_sub(started.elapsed());
                }
                if closed {
                    return Err(WaylandError::CaptureFailed);
                }
            } else if self.poll_session_closed(Duration::ZERO) {
                return Err(WaylandError::CaptureFailed);
            }
            if frame_ready {
                return Ok(());
            }
            if let Some(fd) = wake_fd {
                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let millis = if remaining_limit.is_zero() {
                    0
                } else {
                    remaining_limit
                        .as_micros()
                        .div_ceil(1000)
                        .min(i32::MAX as u128) as i32
                };
                unsafe {
                    libc::poll(&mut pfd, 1, millis);
                }
            }
            self.capture.maybe_fallback_to_shm()?;
            if self.is_failed() {
                return Err(WaylandError::CaptureFailed);
            }
            Ok(())
        }

        pub(crate) fn take_frame_with_origin(
            &mut self,
        ) -> Result<Option<(Frame, bool)>, WaylandError> {
            if self.is_failed() {
                return Err(WaylandError::CaptureFailed);
            }
            if !self.capturing {
                return Ok(None);
            }
            let Some(frame) = self.capture.take_frame() else {
                return Ok(None);
            };
            self.capturing = false;
            Ok(Some((frame, true)))
        }

        pub(crate) fn open_input(&mut self) -> Result<(), WaylandError> {
            self.input_open = true;
            Ok(())
        }

        pub(crate) fn close_input(&mut self) {
            self.input_open = false;
            self.wheel_remainder = [0; 2];
        }

        pub(crate) fn set_prefer_dmabuf(&mut self, _prefer: bool) {}

        fn call_remote_desktop<B>(&self, method: &str, body: &B) -> Result<(), WaylandError>
        where
            B: serde::ser::Serialize + zbus::zvariant::DynamicType,
        {
            if !self.input_open {
                return Err(WaylandError::NoVirtualInput);
            }
            if self.session_closed {
                return Err(WaylandError::CaptureFailed);
            }
            self.runtime
                .block_on(tokio::time::timeout(
                    PORTAL_INPUT_TIMEOUT,
                    self.connection.call_method(
                        Some(PORTAL_BUS_NAME),
                        PORTAL_OBJECT_PATH,
                        Some(REMOTE_DESKTOP_IFACE),
                        method,
                        body,
                    ),
                ))
                .map_err(|_| WaylandError::Timeout)?
                .map_err(|_| WaylandError::Protocol)?;
            Ok(())
        }

        pub(crate) fn move_to(&mut self, x: u16, y: u16) -> Result<(), WaylandError> {
            let (width, height) =
                pointer_space_dimensions(self.logical_size, self.capture.dimensions());
            let (px, py) = scale_pointer_position(x, y, width, height);
            let options: HashMap<&str, Value<'_>> = HashMap::new();
            self.call_remote_desktop(
                "NotifyPointerMotionAbsolute",
                &(&self.session_path, &options, self.node_id, px, py),
            )
        }

        #[allow(dead_code)]
        pub(crate) fn move_relative(&mut self, dx: f64, dy: f64) -> Result<(), WaylandError> {
            let options: HashMap<&str, Value<'_>> = HashMap::new();
            self.call_remote_desktop(
                "NotifyPointerMotion",
                &(&self.session_path, &options, dx, dy),
            )
        }

        pub(crate) fn button(&mut self, code: u32, down: bool) -> Result<(), WaylandError> {
            let options: HashMap<&str, Value<'_>> = HashMap::new();
            self.call_remote_desktop(
                "NotifyPointerButton",
                &(&self.session_path, &options, code as i32, u32::from(down)),
            )
        }

        pub(crate) fn wheel(&mut self, horizontal: i16, vertical: i16) -> Result<(), WaylandError> {
            let events = map_wheel(&mut self.wheel_remainder, horizontal, vertical);
            let options: HashMap<&str, Value<'_>> = HashMap::new();
            for event in events {
                if let PortalInputEvent::PointerAxisDiscrete { axis, steps } = event {
                    self.call_remote_desktop(
                        "NotifyPointerAxisDiscrete",
                        &(&self.session_path, &options, axis, steps),
                    )?;
                }
            }
            Ok(())
        }

        pub(crate) fn key(&mut self, code: u32, down: bool) -> Result<(), WaylandError> {
            let options: HashMap<&str, Value<'_>> = HashMap::new();
            self.call_remote_desktop(
                "NotifyKeyboardKeycode",
                &(&self.session_path, &options, code as i32, u32::from(down)),
            )
        }
    }

    impl Drop for PortalBackend {
        fn drop(&mut self) {
            if !self.session_closed {
                let _ = self.runtime.block_on(tokio::time::timeout(
                    Duration::from_millis(500),
                    self.connection.call_method(
                        Some(PORTAL_BUS_NAME),
                        self.session_path.as_str(),
                        Some(SESSION_IFACE),
                        "Close",
                        &(),
                    ),
                ));
            }
        }
    }

    async fn call_portal_request<B>(
        connection: &Connection,
        interface: &str,
        method: &str,
        handle_token: &str,
        body: &B,
        timeout: Duration,
    ) -> Result<HashMap<String, OwnedValue>, WaylandError>
    where
        B: serde::ser::Serialize + zbus::zvariant::DynamicType,
    {
        let unique = connection
            .unique_name()
            .ok_or(WaylandError::Protocol)?
            .as_str();
        let req_path = request_object_path(unique, handle_token)?;
        let rule = MatchRule::builder()
            .msg_type(MessageType::Signal)
            .sender(PORTAL_BUS_NAME)
            .map_err(|_| WaylandError::Protocol)?
            .interface(REQUEST_IFACE)
            .map_err(|_| WaylandError::Protocol)?
            .member("Response")
            .map_err(|_| WaylandError::Protocol)?
            .path(req_path.as_str())
            .map_err(|_| WaylandError::Protocol)?
            .build();
        let mut stream = MessageStream::for_match_rule(rule, connection, Some(8))
            .await
            .map_err(|_| WaylandError::Protocol)?;

        tokio::time::timeout(
            PORTAL_CALL_TIMEOUT,
            connection.call_method(
                Some(PORTAL_BUS_NAME),
                PORTAL_OBJECT_PATH,
                Some(interface),
                method,
                body,
            ),
        )
        .await
        .map_err(|_| WaylandError::Timeout)?
        .map_err(|_| WaylandError::NoScreencopy)?;

        let msg = tokio::time::timeout(timeout, async {
            while let Some(next) = stream.next().await {
                if let Ok(message) = next {
                    return Ok(message);
                }
            }
            Err(WaylandError::Protocol)
        })
        .await
        .map_err(|_| WaylandError::Timeout)??;

        let (code, results): (u32, HashMap<String, OwnedValue>) = msg
            .body()
            .deserialize()
            .map_err(|_| WaylandError::Protocol)?;
        if code != 0 {
            return Err(WaylandError::CaptureFailed);
        }
        Ok(results)
    }

    fn random_token(prefix: &str) -> String {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let mut bytes = [0u8; 8];
        let _ = unsafe { libc::getrandom(bytes.as_mut_ptr().cast(), bytes.len(), 0) };
        let value = u64::from_ne_bytes(bytes);
        format!("{prefix}_{value:016x}_{seq}")
    }

    struct OpenedPortalSession {
        connection: Connection,
        session_path: OwnedObjectPath,
        closed_stream: MessageStream,
        node_id: u32,
        logical_size: Option<(u32, u32)>,
        pw_fd: OwnedFd,
    }

    async fn open_portal_session() -> Result<OpenedPortalSession, WaylandError> {
        let connection = tokio::time::timeout(PORTAL_CALL_TIMEOUT, Connection::session())
            .await
            .map_err(|_| WaylandError::Timeout)?
            .map_err(|_| WaylandError::NoScreencopy)?;

        // 1. RemoteDesktop.CreateSession
        let create_token = random_token("rdx_create");
        let session_token = random_token("rdx_session");
        let mut create_opts: HashMap<&str, Value<'_>> = HashMap::new();
        create_opts.insert("handle_token", Value::from(create_token.as_str()));
        create_opts.insert("session_handle_token", Value::from(session_token.as_str()));
        let created = call_portal_request(
            &connection,
            REMOTE_DESKTOP_IFACE,
            "CreateSession",
            &create_token,
            &(create_opts,),
            PORTAL_CALL_TIMEOUT,
        )
        .await?;
        let session_str = created
            .get("session_handle")
            .and_then(extract_string)
            .ok_or(WaylandError::Protocol)?;
        let session_path =
            OwnedObjectPath::try_from(session_str).map_err(|_| WaylandError::Protocol)?;

        // Subscribe to `org.freedesktop.portal.Session::Closed` immediately after session creation
        // so user "Stop Sharing" or compositor revocation is never missed.
        let closed_rule = MatchRule::builder()
            .msg_type(MessageType::Signal)
            .sender(PORTAL_BUS_NAME)
            .map_err(|_| WaylandError::Protocol)?
            .interface(SESSION_IFACE)
            .map_err(|_| WaylandError::Protocol)?
            .member("Closed")
            .map_err(|_| WaylandError::Protocol)?
            .path(session_path.as_str())
            .map_err(|_| WaylandError::Protocol)?
            .build();
        let closed_stream = MessageStream::for_match_rule(closed_rule, &connection, Some(4))
            .await
            .map_err(|_| WaylandError::Protocol)?;

        // 2. RemoteDesktop.SelectDevices (keyboard + pointer)
        let dev_token = random_token("rdx_dev");
        let mut dev_opts: HashMap<&str, Value<'_>> = HashMap::new();
        dev_opts.insert("handle_token", Value::from(dev_token.as_str()));
        dev_opts.insert("types", Value::from(DEVICE_KEYBOARD_AND_POINTER));
        call_portal_request(
            &connection,
            REMOTE_DESKTOP_IFACE,
            "SelectDevices",
            &dev_token,
            &(&session_path, dev_opts),
            PORTAL_CALL_TIMEOUT,
        )
        .await?;

        // 3. ScreenCast.SelectSources (monitor, embedded cursor with metadata fallback)
        let mut selected = false;
        for cursor_mode in [CURSOR_MODE_EMBEDDED, CURSOR_MODE_METADATA] {
            let src_token = random_token("rdx_src");
            let mut src_opts: HashMap<&str, Value<'_>> = HashMap::new();
            src_opts.insert("handle_token", Value::from(src_token.as_str()));
            src_opts.insert("types", Value::from(SOURCE_MONITOR));
            src_opts.insert("multiple", Value::from(false));
            src_opts.insert("cursor_mode", Value::from(cursor_mode));
            if call_portal_request(
                &connection,
                SCREEN_CAST_IFACE,
                "SelectSources",
                &src_token,
                &(&session_path, src_opts),
                PORTAL_CALL_TIMEOUT,
            )
            .await
            .is_ok()
            {
                selected = true;
                break;
            }
        }
        if !selected {
            return Err(WaylandError::NoScreencopy);
        }

        // 4. RemoteDesktop.Start
        let start_token = random_token("rdx_start");
        let mut start_opts: HashMap<&str, Value<'_>> = HashMap::new();
        start_opts.insert("handle_token", Value::from(start_token.as_str()));
        let started = call_portal_request(
            &connection,
            REMOTE_DESKTOP_IFACE,
            "Start",
            &start_token,
            &(&session_path, "", start_opts),
            PORTAL_START_TIMEOUT,
        )
        .await?;
        let (node_id, initial_size) = extract_stream_info(&started)?;

        // 5. ScreenCast.OpenPipeWireRemote
        let empty_opts: HashMap<&str, Value<'_>> = HashMap::new();
        let reply = tokio::time::timeout(
            PORTAL_CALL_TIMEOUT,
            connection.call_method(
                Some(PORTAL_BUS_NAME),
                PORTAL_OBJECT_PATH,
                Some(SCREEN_CAST_IFACE),
                "OpenPipeWireRemote",
                &(&session_path, empty_opts),
            ),
        )
        .await
        .map_err(|_| WaylandError::Timeout)?
        .map_err(|_| WaylandError::CaptureFailed)?;
        let zbus_fd: ZbusOwnedFd = reply
            .body()
            .deserialize()
            .map_err(|_| WaylandError::Protocol)?;
        let pw_fd: OwnedFd = zbus_fd.into();

        Ok(OpenedPortalSession {
            connection,
            session_path,
            closed_stream,
            node_id,
            logical_size: initial_size,
            pw_fd,
        })
    }
}

#[cfg(target_os = "linux")]
pub(crate) use linux::PortalBackend;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portal_request_and_session_paths_sanitize_dbus_unique_names_and_reject_invalid_tokens() {
        assert_eq!(sender_token(":1.42").unwrap(), "1_42");
        assert_eq!(
            request_object_path(":1.42", "rdx_start_1").unwrap(),
            "/org/freedesktop/portal/desktop/request/1_42/rdx_start_1"
        );
        assert_eq!(
            session_object_path(":1.42", "rdx_session_7").unwrap(),
            "/org/freedesktop/portal/desktop/session/1_42/rdx_session_7"
        );
        assert_eq!(sender_token(""), Err(WaylandError::Protocol));
        assert_eq!(
            request_object_path(":1.42", "bad/slash"),
            Err(WaylandError::Protocol)
        );
        assert_eq!(
            session_object_path(":1.42", ""),
            Err(WaylandError::Protocol)
        );
    }

    #[test]
    fn rdx_input_maps_to_portal_evdev_buttons_keys_scaled_pointer_and_discrete_wheel() {
        assert_eq!(
            map_button(Button::Primary, true),
            PortalInputEvent::PointerButton {
                button: 0x110,
                state: 1,
            }
        );
        assert_eq!(
            map_button(Button::Secondary, false),
            PortalInputEvent::PointerButton {
                button: 0x111,
                state: 0,
            }
        );
        assert_eq!(
            map_button(Button::Middle, true),
            PortalInputEvent::PointerButton {
                button: 0x112,
                state: 1,
            }
        );
        assert_eq!(
            map_button(Button::Back, true),
            PortalInputEvent::PointerButton {
                button: 0x113,
                state: 1,
            }
        );
        assert_eq!(
            map_button(Button::Forward, false),
            PortalInputEvent::PointerButton {
                button: 0x114,
                state: 0,
            }
        );

        let key_a = PhysicalKey::new(0x04).unwrap();
        assert_eq!(
            map_key(key_a, true),
            Some(PortalInputEvent::KeyboardKeycode {
                keycode: 30,
                state: 1,
            })
        );
        assert_eq!(
            map_key(key_a, false),
            Some(PortalInputEvent::KeyboardKeycode {
                keycode: 30,
                state: 0,
            })
        );

        let (px, py) = scale_pointer_position(65535, 0, 1920, 1080);
        assert!((px - 1920.0).abs() < 1e-6);
        assert!((py - 0.0).abs() < 1e-6);
        assert_eq!(scale_pointer_position(32768, 32768, 0, 1080), (0.0, 0.0));

        let mut remainder = [0i32; 2];
        assert!(map_wheel(&mut remainder, 20, -20).is_empty());
        assert_eq!(
            map_wheel(&mut remainder, 20, -20),
            vec![
                PortalInputEvent::PointerAxisDiscrete {
                    axis: PORTAL_AXIS_VERTICAL,
                    steps: -1,
                },
                PortalInputEvent::PointerAxisDiscrete {
                    axis: PORTAL_AXIS_HORIZONTAL,
                    steps: 1,
                },
            ]
        );
    }

    #[test]
    fn pipewire_spa_format_pod_roundtrips_and_extracts_bgra_and_rgba_frames() {
        let pod = build_video_enum_format_pod();
        let parsed = parse_spa_format_pod(&pod).expect("enum format pod must parse");
        assert_eq!(parsed.format, ShmFormat::Xrgb8888);
        assert_eq!(parsed.width, 1920);
        assert_eq!(parsed.height, 1080);
        assert_eq!(parsed.refresh_hz(), 60);
        assert_eq!(parsed.modifier, Some(crate::dmabuf::DRM_FORMAT_MOD_LINEAR));
        // Verify the modifier property carries SPA_POD_PROP_FLAG_MANDATORY (1 << 3), not READONLY (1 << 0).
        let mut cursor = 16usize;
        let mut modifier_flags = None;
        while cursor + 16 <= pod.len() {
            let key = read_u32_le(&pod, cursor).unwrap();
            let flags = read_u32_le(&pod, cursor + 4).unwrap();
            let val_size = read_u32_le(&pod, cursor + 8).unwrap() as usize;
            if key == SPA_FORMAT_VIDEO_MODIFIER {
                modifier_flags = Some(flags);
            }
            cursor = cursor + 16 + pad8(val_size);
        }
        assert_eq!(modifier_flags, Some(1 << 3));

        let shm_pod = build_video_enum_format_shm_pod();
        let parsed_shm = parse_spa_format_pod(&shm_pod).expect("shm enum format pod must parse");
        assert_eq!(parsed_shm.modifier, None);
        assert_eq!(parsed_shm.width, 1920);
        assert_eq!(parsed_shm.height, 1080);

        // Construct a single-choice Format POD with RGBA 2x1 @ 120/1 fps and tiled DRM modifier.
        let tiled_modifier = 0x0100_0000_0000_0002_u64;
        let mut body = Vec::new();
        push_u32(&mut body, SPA_OBJECT_FORMAT);
        push_u32(&mut body, SPA_PARAM_FORMAT);
        push_u32(&mut body, SPA_FORMAT_VIDEO_FORMAT);
        push_u32(&mut body, 0);
        push_u32(&mut body, 4);
        push_u32(&mut body, SPA_TYPE_ID);
        push_u32(&mut body, SPA_VIDEO_FORMAT_RGBA);
        push_pad8(&mut body);
        push_u32(&mut body, SPA_FORMAT_VIDEO_MODIFIER);
        push_u32(&mut body, 0);
        push_u32(&mut body, 8);
        push_u32(&mut body, SPA_TYPE_LONG);
        push_u64(&mut body, tiled_modifier);
        push_pad8(&mut body);
        push_u32(&mut body, SPA_FORMAT_VIDEO_SIZE);
        push_u32(&mut body, 0);
        push_u32(&mut body, 8);
        push_u32(&mut body, SPA_TYPE_RECTANGLE);
        push_u32(&mut body, 2);
        push_u32(&mut body, 1);
        push_u32(&mut body, SPA_FORMAT_VIDEO_FRAMERATE);
        push_u32(&mut body, 0);
        push_u32(&mut body, 8);
        push_u32(&mut body, SPA_TYPE_FRACTION);
        push_u32(&mut body, 120);
        push_u32(&mut body, 1);

        let mut single = Vec::new();
        push_u32(&mut single, body.len() as u32);
        push_u32(&mut single, SPA_TYPE_OBJECT);
        single.extend_from_slice(&body);
        let fmt = parse_spa_format_pod(&single).expect("RGBA 2x1 format must parse");
        assert_eq!(fmt.format, ShmFormat::Xbgr8888);
        assert_eq!(fmt.width, 2);
        assert_eq!(fmt.height, 1);
        assert_eq!(fmt.refresh_hz(), 120);
        assert_eq!(fmt.modifier, Some(tiled_modifier));
        assert!(!can_cpu_mmap_dmabuf(fmt.modifier));
        assert!(can_cpu_mmap_dmabuf(Some(
            crate::dmabuf::DRM_FORMAT_MOD_LINEAR
        )));
        assert!(can_cpu_mmap_dmabuf(Some(
            crate::dmabuf::DRM_FORMAT_MOD_INVALID
        )));
        assert!(can_cpu_mmap_dmabuf(None));

        // 4-byte leading offset + 2 RGBA pixels with 0 stride (tightly packed).
        let raw = [0u8, 0, 0, 0, 10, 20, 30, 0, 40, 50, 60, 128];
        let bgra = extract_pipewire_frame(fmt, &raw, 4, 8, 0).unwrap();
        assert_eq!(bgra, [30, 20, 10, 255, 60, 50, 40, 255]);

        // Empty (cursor/metadata-only) chunks must be rejected rather than reading stale `maxsize`.
        assert_eq!(
            extract_pipewire_frame(fmt, &raw, 4, 0, 0),
            Err(WaylandError::Format)
        );
        assert!(!is_valid_video_chunk(0, 0));
        assert!(!is_valid_video_chunk(8, SPA_CHUNK_FLAG_CORRUPTED));
        assert!(is_valid_video_chunk(8, 0));

        // Negative or sub-row stride is rejected.
        assert_eq!(effective_stride(-4, 2), None);
        assert_eq!(effective_stride(4, 2), None);
        assert_eq!(effective_stride(0, 2), Some(8));
        assert_eq!(effective_stride(12, 2), Some(12));
    }

    #[test]
    fn pipewire_buffers_param_pod_encodes_range_and_data_type_flags() {
        for allow_dmabuf in [false, true] {
            let pod = build_buffers_param_pod(allow_dmabuf);
            assert!(pod.len().is_multiple_of(8));
            let body_size = read_u32_le(&pod, 0).unwrap() as usize;
            assert_eq!(read_u32_le(&pod, 4), Some(SPA_TYPE_OBJECT));
            assert_eq!(8 + body_size, pod.len());
            assert_eq!(read_u32_le(&pod, 8), Some(SPA_OBJECT_PARAM_BUFFERS));
            assert_eq!(read_u32_le(&pod, 12), Some(SPA_PARAM_BUFFERS));

            let mut saw_buffers = false;
            let mut saw_data_type = false;
            let end = 8 + body_size;
            let mut cursor = 16usize;
            while cursor + 16 <= end {
                let key = read_u32_le(&pod, cursor).unwrap();
                let val_size = read_u32_le(&pod, cursor + 8).unwrap() as usize;
                let val_type = read_u32_le(&pod, cursor + 12).unwrap();
                let payload_start = cursor + 16;
                let payload = &pod[payload_start..payload_start + val_size];
                match key {
                    SPA_PARAM_BUFFERS_BUFFERS => {
                        assert_eq!(val_type, SPA_TYPE_CHOICE);
                        assert_eq!(read_u32_le(payload, 0), Some(SPA_CHOICE_RANGE));
                        assert_eq!(read_u32_le(payload, 8), Some(4));
                        assert_eq!(read_u32_le(payload, 12), Some(SPA_TYPE_INT));
                        assert_eq!(read_u32_le(payload, 16), Some(8));
                        assert_eq!(read_u32_le(payload, 20), Some(1));
                        assert_eq!(read_u32_le(payload, 24), Some(32));
                        saw_buffers = true;
                    }
                    SPA_PARAM_BUFFERS_DATA_TYPE => {
                        assert_eq!(val_type, SPA_TYPE_CHOICE);
                        assert_eq!(read_u32_le(payload, 0), Some(SPA_CHOICE_FLAGS));
                        assert_eq!(read_u32_le(payload, 8), Some(4));
                        assert_eq!(read_u32_le(payload, 12), Some(SPA_TYPE_INT));
                        let expected = (1 << SPA_DATA_MEM_FD)
                            | (1 << SPA_DATA_MEM_PTR)
                            | if allow_dmabuf {
                                1 << SPA_DATA_DMA_BUF
                            } else {
                                0
                            };
                        // Both default and allowed-flags entries must carry the mask for spa_pod_filter.
                        assert_eq!(read_u32_le(payload, 16), Some(expected));
                        assert_eq!(read_u32_le(payload, 20), Some(expected));
                        saw_data_type = true;
                    }
                    _ => {}
                }
                cursor = payload_start + pad8(val_size);
            }
            assert!(saw_buffers && saw_data_type);
        }
    }

    #[test]
    fn pipewire_stream_lifecycle_gates_damage_wait_and_detects_disconnect() {
        let mut state = PwStreamState::default();
        assert!(!state.is_ready_for_damage());
        assert!(!state.failed);

        // Initial UNCONNECTED before ever connecting is not a failure.
        state.on_state_changed(PW_STREAM_STATE_UNCONNECTED, PW_STREAM_STATE_UNCONNECTED);
        assert!(!state.failed);
        assert!(!state.is_ready_for_damage());

        // Connecting & paused before buffer negotiation finishes: must not wait indefinitely.
        state.on_state_changed(PW_STREAM_STATE_UNCONNECTED, PW_STREAM_STATE_CONNECTING);
        state.on_state_changed(PW_STREAM_STATE_CONNECTING, PW_STREAM_STATE_PAUSED);
        assert!(!state.is_ready_for_damage());

        // Negotiating buffers while still PAUSED is not yet streaming.
        state.on_buffers_negotiated(true, false);
        assert!(!state.is_ready_for_damage());

        // Entering STREAMING after buffers negotiated enables damage waiting.
        assert!(state.on_state_changed(PW_STREAM_STATE_PAUSED, PW_STREAM_STATE_STREAMING));
        assert!(state.is_ready_for_damage());
        assert!(!state.failed);

        // User clicks "Stop Sharing" -> STREAMING -> UNCONNECTED marks terminal failure.
        assert!(state.on_state_changed(PW_STREAM_STATE_STREAMING, PW_STREAM_STATE_UNCONNECTED));
        assert!(state.failed);
        assert!(!state.is_ready_for_damage());

        // Failed `pw_stream_update_params` marks fatal failure and disables damage wait.
        let mut failed_neg = PwStreamState::default();
        failed_neg.on_state_changed(PW_STREAM_STATE_UNCONNECTED, PW_STREAM_STATE_PAUSED);
        failed_neg.on_buffers_negotiated(false, true);
        assert!(failed_neg.failed);
        assert!(!failed_neg.is_ready_for_damage());
    }

    #[test]
    fn portal_pointer_space_prefers_logical_size_over_physical_pipewire_buffer() {
        // 200%-scaled 4K monitor: Portal reports logical 1920x1080, PipeWire delivers 3840x2160.
        let (w, h) = pointer_space_dimensions(Some((1920, 1080)), (3840, 2160));
        assert_eq!((w, h), (1920, 1080));
        let (px, py) = scale_pointer_position(65535, 65535, w, h);
        assert!((px - 1920.0).abs() < 1e-6);
        assert!((py - 1080.0).abs() < 1e-6);

        // Fallback to PipeWire buffer dimensions when Portal omits `size` or reports zero.
        assert_eq!(pointer_space_dimensions(None, (3840, 2160)), (3840, 2160));
        assert_eq!(
            pointer_space_dimensions(Some((0, 1080)), (2560, 1440)),
            (2560, 1440)
        );
    }

    #[test]
    fn backend_selection_falls_back_to_portal_only_when_wlroots_lacks_protocols() {
        let mut portal_called = false;
        let selected: Result<BackendSelection<&str, &str>, WaylandError> =
            resolve_backend(Ok("wlroots"), || {
                portal_called = true;
                Ok("portal")
            });
        assert_eq!(selected, Ok(BackendSelection::Wlroots("wlroots")));
        assert!(!portal_called);

        // GNOME/KDE lack wlr-screencopy or virtual input -> portal fallback succeeds.
        for err in [WaylandError::NoScreencopy, WaylandError::NoVirtualInput] {
            let selected = resolve_backend::<&str, &str>(Err(err), || Ok("portal"));
            assert_eq!(selected, Ok(BackendSelection::Portal("portal")));

            // When both wlroots and portal fail, preserve the compositor-unsupported error.
            let both_failed =
                resolve_backend::<&str, &str>(Err(err), || Err(WaylandError::CaptureFailed));
            assert_eq!(both_failed, Err(err));
        }

        // Non-capability errors (e.g. NoCompositor, Timeout) do not trigger portal fallback.
        let mut called = false;
        let err = resolve_backend::<&str, &str>(Err(WaylandError::NoCompositor), || {
            called = true;
            Ok("portal")
        });
        assert_eq!(err, Err(WaylandError::NoCompositor));
        assert!(!called);
    }
}
