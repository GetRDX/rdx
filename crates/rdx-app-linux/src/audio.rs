//! Portable Linux audio rules: PulseAudio/PipeWire source filtering (`.monitor` exclusion),
//! `echo_cancel` auto-bypass detection for Wave 2's in-process software AEC, and graceful
//! runtime `dlopen` error handling for `libpulse.so.0`.
//!
//! Plain Rust (std only) so every invariant compiles and tests on macOS as well as Linux.

use std::collections::HashSet;
use std::ffi::{CStr, CString};
use std::fmt;

/// PulseAudio `PA_INVALID_INDEX` (`(uint32_t)-1`), returned in `pa_source_info.monitor_of_sink`
/// for real capture sources (non-monitor sources).
pub const PA_INVALID_INDEX: u32 = u32::MAX;

/// Wire and capture format expected by `rdx-viewer-core`.
pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const CAPTURE_CHANNELS: u8 = 1;

/// Raw source entry reported by `pa_context_get_source_info_list`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawPulseSource {
    pub name: String,
    pub description: String,
    pub monitor_of_sink: u32,
}

/// Filtered physical/virtual microphone input source suitable for the Microphone popover.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputSource {
    pub id: String,
    pub name: String,
    pub is_echo_cancel: bool,
}

/// Returns `true` when a PulseAudio / PipeWire source is a sink monitor (loopback of speaker
/// output) rather than a real capture source. Monitor sources must never appear in the
/// microphone picker or be captured as voice input.
pub fn is_monitor_source(name: &str, monitor_of_sink: u32) -> bool {
    monitor_of_sink != PA_INVALID_INDEX || name.trim().ends_with(".monitor")
}

/// Detects an existing PipeWire or PulseAudio echo-cancelled source (such as
/// `module-echo-cancel` or `libpipewire-module-echo-cancel`) so in-process software AEC can be
/// bypassed automatically to avoid double-processing.
pub fn is_echo_cancel_source(name: &str, description: &str) -> bool {
    fn has_marker(text: &str) -> bool {
        let lower = text.to_ascii_lowercase();
        lower.contains("echo_cancel")
            || lower.contains("echo-cancel")
            || lower.contains("echocancel")
            || lower.contains("echo cancel")
    }
    has_marker(name) || has_marker(description)
}

/// Filters `.monitor` sink-loopback sources out of `pa_context_get_source_info_list`,
/// deduplicates by PulseAudio source name, annotates `echo_cancel` sources, and returns a
/// stably sorted list for the Microphone popover.
pub fn filter_input_sources(raw: Vec<RawPulseSource>) -> Vec<InputSource> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(raw.len());
    for source in raw {
        let id = source.name.trim().to_owned();
        if id.is_empty()
            || is_monitor_source(&id, source.monitor_of_sink)
            || !seen.insert(id.clone())
        {
            continue;
        }
        let desc = source.description.trim();
        let display_name = if desc.is_empty() {
            id.clone()
        } else {
            desc.to_owned()
        };
        let is_echo_cancel = is_echo_cancel_source(&id, &display_name);
        out.push(InputSource {
            id,
            name: display_name,
            is_echo_cancel,
        });
    }
    out.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    out
}

/// Keeps the selected source id if still present in `sources`, otherwise falls back to `None`
/// (System Default).
pub fn reconcile_selected_source(
    selected: Option<&str>,
    sources: &[InputSource],
) -> Option<String> {
    let id = selected?;
    sources.iter().any(|s| s.id == id).then(|| id.to_owned())
}

/// Concrete AEC flags passed to `ViewerSession::set_mic_software_aec` and
/// `ViewerSession::set_mic_aec_active`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinuxAecDecision {
    pub software_aec: bool,
    pub viewer_aec_active: bool,
}

/// Decides whether to run Wave 2's in-process pure-Rust `AecProcessor` or bypass it in favor of
/// an existing PipeWire/PulseAudio `echo_cancel` source.
///
/// Default on Linux is `software_aec = true, viewer_aec_active = true`; if either the selected
/// source or the resolved active stream source is an `echo_cancel` source, software AEC is
/// automatically bypassed (`software_aec = false, viewer_aec_active = true`) so we never
/// double-process.
pub fn decide_linux_aec(
    selected_source_id: Option<&str>,
    resolved_source_name: Option<&str>,
    sources: &[InputSource],
) -> LinuxAecDecision {
    let matches_catalog = |id: &str| {
        sources
            .iter()
            .find(|s| s.id == id)
            .is_some_and(|s| s.is_echo_cancel)
            || is_echo_cancel_source(id, "")
    };
    let echo_cancel_active = selected_source_id.is_some_and(matches_catalog)
        || resolved_source_name.is_some_and(matches_catalog);
    LinuxAecDecision {
        software_aec: !echo_cancel_active,
        viewer_aec_active: true,
    }
}

/// Enforces single-producer SPSC ownership and monotonic generation isolation across
/// asynchronous microphone capture start/stop and device-switch handoffs.
///
/// At most one capture worker (`active` or `retired`) ever exists at once, so two capture
/// threads can never write concurrently to `rdx-viewer-core`'s SPSC `MicInputPort`, and
/// late worker events carrying an older generation ID are ignored.
pub struct CaptureSlot<T> {
    active: Option<T>,
    retired: Option<T>,
    generation: u64,
    wanted: bool,
}

impl<T> Default for CaptureSlot<T> {
    fn default() -> Self {
        Self {
            active: None,
            retired: None,
            generation: 0,
            wanted: false,
        }
    }
}

impl<T> CaptureSlot<T> {
    pub fn is_active(&self) -> bool {
        self.active.is_some()
    }

    pub fn has_retired(&self) -> bool {
        self.retired.is_some()
    }

    pub fn is_wanted(&self) -> bool {
        self.wanted
    }

    pub fn set_wanted(&mut self, wanted: bool) {
        self.wanted = wanted;
    }

    pub fn is_current(&self, generation: u64) -> bool {
        self.active.is_some() && self.generation == generation
    }

    /// Retires any active capture without overwriting a capture that is already retiring,
    /// advancing the generation ID so stale worker events from the retiring capture are
    /// ignored. Returns `true` if a retired capture still needs polling.
    pub fn stop(&mut self, stop_fn: impl FnOnce(&T)) -> bool {
        self.generation = self.generation.wrapping_add(1);
        if let Some(capture) = self.active.take() {
            stop_fn(&capture);
            debug_assert!(self.retired.is_none());
            self.retired = Some(capture);
        }
        self.retired.is_some()
    }

    /// Takes the retired capture once its worker thread has exited so the caller can drop it
    /// outside any cell borrow.
    pub fn reap_retired(&mut self, is_stopped: impl FnOnce(&T) -> bool) -> Option<T> {
        if self.retired.as_ref().is_some_and(is_stopped) {
            self.retired.take()
        } else {
            None
        }
    }

    /// Reserves the next generation ID to start a new capture when neither an active nor a
    /// retiring capture holds the SPSC port. Returns `None` while a retired worker is still
    /// stopping or a capture is already active.
    pub fn begin_start(&mut self) -> Option<u64> {
        if self.active.is_some() || self.retired.is_some() {
            return None;
        }
        self.generation = self.generation.wrapping_add(1);
        Some(self.generation)
    }

    pub fn finish_start(&mut self, capture: T) {
        debug_assert!(self.active.is_none() && self.retired.is_none());
        self.active = Some(capture);
    }

    pub fn abort_start(&mut self) {
        self.wanted = false;
        self.generation = self.generation.wrapping_add(1);
    }
}

/// Graceful error returned when runtime `dlopen("libpulse.so.0")` fails or a required symbol is
/// missing, allowing the viewer session to degrade cleanly without crashing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PulseLoadError {
    pub library: String,
    pub detail: String,
}

impl fmt::Display for PulseLoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "could not load {}: {}", self.library, self.detail)
    }
}

impl std::error::Error for PulseLoadError {}

/// Portable Unix runtime `dlopen` check so missing-library error paths are unit-tested on both
/// macOS and Linux without linking `libpulse` at compile time.
#[cfg(unix)]
pub fn try_dlopen_library(name: &str) -> Result<*mut std::ffi::c_void, PulseLoadError> {
    use std::ffi::{c_char, c_int, c_void};

    #[cfg(target_os = "macos")]
    const RTLD_FLAGS: c_int = 0x2 | 0x4; // RTLD_NOW | RTLD_LOCAL on Darwin
    #[cfg(not(target_os = "macos"))]
    const RTLD_FLAGS: c_int = 0x2; // RTLD_NOW | RTLD_LOCAL (0) on Linux / POSIX

    extern "C" {
        fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
        fn dlerror() -> *const c_char;
    }

    let c_name = CString::new(name).map_err(|_| PulseLoadError {
        library: name.to_owned(),
        detail: "library name contains interior NUL byte".to_owned(),
    })?;
    // SAFETY: `c_name` is a valid NUL-terminated string; `dlerror` returns a valid thread-local
    // C string or null immediately after a failed `dlopen`.
    let handle = unsafe { dlopen(c_name.as_ptr(), RTLD_FLAGS) };
    if handle.is_null() {
        let err_ptr = unsafe { dlerror() };
        let detail = if err_ptr.is_null() {
            "library unavailable".to_owned()
        } else {
            // SAFETY: `dlerror` returned a non-null NUL-terminated error string.
            unsafe { CStr::from_ptr(err_ptr) }
                .to_string_lossy()
                .into_owned()
        };
        return Err(PulseLoadError {
            library: name.to_owned(),
            detail,
        });
    }
    Ok(handle)
}

/// Closes a handle returned by [`try_dlopen_library`].
///
/// # Safety
///
/// `handle` must be null or a live library handle returned by [`try_dlopen_library`] that has not
/// already been closed and whose loaded symbols are no longer in use.
#[cfg(unix)]
pub unsafe fn close_dlopen_library(handle: *mut std::ffi::c_void) {
    use std::ffi::{c_int, c_void};
    extern "C" {
        fn dlclose(handle: *mut c_void) -> c_int;
    }
    if !handle.is_null() {
        // SAFETY: `handle` was returned by `try_dlopen_library` and is closed once.
        let _ = unsafe { dlclose(handle) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sink monitors (both via `monitor_of_sink != PA_INVALID_INDEX` and `.monitor` name suffix)
    /// are excluded from the microphone list; duplicates/blank names are dropped; `echo_cancel`
    /// sources are detected cleanly.
    #[test]
    fn filter_input_sources_excludes_monitors_and_marks_echo_cancel() {
        let raw = vec![
            RawPulseSource {
                name: "alsa_output.pci-0000_00_1f.3.analog-stereo.monitor".into(),
                description: "Monitor of Built-in Audio Analog Stereo".into(),
                monitor_of_sink: 0,
            },
            RawPulseSource {
                name: "bluez_sink.00_11_22.a2dp_sink.monitor".into(),
                description: "Bluetooth Monitor".into(),
                // Even if a server fails to set monitor_of_sink, `.monitor` suffix still filters.
                monitor_of_sink: PA_INVALID_INDEX,
            },
            RawPulseSource {
                name: "alsa_input.usb-Blue_Yeti-00.mono-fallback".into(),
                description: "USB Studio Mic".into(),
                monitor_of_sink: PA_INVALID_INDEX,
            },
            RawPulseSource {
                name: "alsa_input.usb-Blue_Yeti-00.mono-fallback".into(),
                description: "Duplicate USB Mic".into(),
                monitor_of_sink: PA_INVALID_INDEX,
            },
            RawPulseSource {
                name: "echo_cancel_source".into(),
                description: "Built-in Mic (Echo-Cancel Source)".into(),
                monitor_of_sink: PA_INVALID_INDEX,
            },
            RawPulseSource {
                name: "   ".into(),
                description: "Blank".into(),
                monitor_of_sink: PA_INVALID_INDEX,
            },
            RawPulseSource {
                name: "alsa_input.pci-0000_00_1f.3.analog-stereo".into(),
                description: "   ".into(),
                monitor_of_sink: PA_INVALID_INDEX,
            },
        ];

        let sources = filter_input_sources(raw);
        assert_eq!(
            sources,
            vec![
                InputSource {
                    id: "alsa_input.pci-0000_00_1f.3.analog-stereo".into(),
                    name: "alsa_input.pci-0000_00_1f.3.analog-stereo".into(),
                    is_echo_cancel: false,
                },
                InputSource {
                    id: "echo_cancel_source".into(),
                    name: "Built-in Mic (Echo-Cancel Source)".into(),
                    is_echo_cancel: true,
                },
                InputSource {
                    id: "alsa_input.usb-Blue_Yeti-00.mono-fallback".into(),
                    name: "USB Studio Mic".into(),
                    is_echo_cancel: false,
                },
            ]
        );
        assert_eq!(
            reconcile_selected_source(Some("echo_cancel_source"), &sources),
            Some("echo_cancel_source".into())
        );
        assert_eq!(reconcile_selected_source(Some("unplugged"), &sources), None);
    }

    /// Software AEC is enabled by default on Linux and automatically bypassed whenever the user
    /// selects or resolves a PipeWire/PulseAudio `echo_cancel` source so audio is never
    /// double-processed.
    #[test]
    fn linux_aec_defaults_to_software_and_auto_bypasses_echo_cancel_sources() {
        let sources = vec![
            InputSource {
                id: "alsa_input.usb-mic".into(),
                name: "USB Mic".into(),
                is_echo_cancel: false,
            },
            InputSource {
                id: "pipewire.aec.source".into(),
                name: "Desk Mic (Echo Cancel)".into(),
                is_echo_cancel: true,
            },
        ];

        assert_eq!(
            decide_linux_aec(None, Some("alsa_input.usb-mic"), &sources),
            LinuxAecDecision {
                software_aec: true,
                viewer_aec_active: true,
            }
        );
        assert_eq!(
            decide_linux_aec(Some("alsa_input.usb-mic"), None, &sources),
            LinuxAecDecision {
                software_aec: true,
                viewer_aec_active: true,
            }
        );
        // Selecting an echo-cancel source by catalog entry bypasses software AEC.
        assert_eq!(
            decide_linux_aec(Some("pipewire.aec.source"), None, &sources),
            LinuxAecDecision {
                software_aec: false,
                viewer_aec_active: true,
            }
        );
        // Even if Default resolves to an echo-cancel source (e.g. module-echo-cancel default),
        // software AEC is bypassed.
        assert_eq!(
            decide_linux_aec(None, Some("alsa_input.default.echo-cancel"), &sources),
            LinuxAecDecision {
                software_aec: false,
                viewer_aec_active: true,
            }
        );
    }

    /// Missing `libpulse.so.0` (or malformed library name) returns a structured `PulseLoadError`
    /// gracefully rather than panicking or aborting the viewer.
    #[cfg(unix)]
    #[test]
    fn dlopen_missing_pulse_library_fails_gracefully() {
        let missing = try_dlopen_library("libpulse-rdx-definitely-missing-999.so.0")
            .expect_err("missing library must return Err");
        assert_eq!(missing.library, "libpulse-rdx-definitely-missing-999.so.0");
        assert!(!missing.detail.is_empty());
        assert!(missing
            .to_string()
            .contains("libpulse-rdx-definitely-missing-999.so.0"));

        let nul = try_dlopen_library("libpulse\0.so.0").expect_err("interior NUL rejected");
        assert!(nul.detail.contains("NUL"));
    }

    /// `CaptureSlot` prevents concurrent SPSC capture workers across device switches and rapid
    /// off/on toggles, and drops late worker events from retired capture generations.
    #[test]
    fn capture_slot_serializes_retired_handoff_and_drops_stale_generations() {
        struct FakeCapture {
            id: u32,
            stopped: std::rc::Rc<std::cell::Cell<bool>>,
            finished: std::rc::Rc<std::cell::Cell<bool>>,
        }

        let mut slot = CaptureSlot::<FakeCapture>::default();
        slot.set_wanted(true);
        let gen1 = slot.begin_start().expect("first capture starts");
        let stopped1 = std::rc::Rc::new(std::cell::Cell::new(false));
        let finished1 = std::rc::Rc::new(std::cell::Cell::new(false));
        slot.finish_start(FakeCapture {
            id: 1,
            stopped: std::rc::Rc::clone(&stopped1),
            finished: std::rc::Rc::clone(&finished1),
        });
        assert!(slot.is_current(gen1));

        // Switching devices retires capture 1 and refuses capture 2 until worker 1 finishes.
        assert!(slot.stop(|cap| cap.stopped.set(true)));
        assert!(stopped1.get());
        assert!(!slot.is_current(gen1));
        assert!(slot.has_retired());
        assert_eq!(slot.begin_start(), None);
        assert!(slot.reap_retired(|cap| cap.finished.get()).is_none());

        finished1.set(true);
        let reaped = slot
            .reap_retired(|cap| cap.finished.get())
            .expect("retired worker reaped");
        assert_eq!(reaped.id, 1);

        let gen2 = slot.begin_start().expect("second capture starts");
        assert_ne!(gen1, gen2);
        slot.finish_start(FakeCapture {
            id: 2,
            stopped: std::rc::Rc::new(std::cell::Cell::new(false)),
            finished: std::rc::Rc::new(std::cell::Cell::new(false)),
        });
        assert!(!slot.is_current(gen1));
        assert!(slot.is_current(gen2));
    }
}
