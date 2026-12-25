use crate::facade::{
    QualityAvailability, QualityError, QualityMode, QualitySettings, QualityStatus, SoundPoint,
};
use rdx_guest::{GuestViewport, QualityAudio, QualityRequest, QualityState};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;

const DEBOUNCE: Duration = Duration::from_millis(250);
/// Automatic frame-rate cap on proxied TCP streams so 120 Hz displays do not halve the host
/// sizer's encode budget; lifted (`0`) once media switches onto UDP datagrams.
pub(super) const PROXIED_AUTO_FPS_CAP: u8 = 60;
const SCALE_STEP_PERMILLE: u64 = 50;
const SCALE_MIN_PERMILLE: u64 = 100;
const SCALE_FULL_PERMILLE: u16 = 1000;
const MIN_DISPLAY_RATE: u8 = 30;
const MAX_DISPLAY_RATE: u8 = 240;

/// Scale, in thousandths of the host display's native size, at which a picture aspect-fitted
/// (contained) inside `viewport` is encoded with at least as many pixels as it displays (rounded
/// up to 50 permille steps and clamped to `100..=1000`), matching `page/quality.js::fitScale`
/// applied to the aspect-fitted canvas size.
pub(super) fn fit_scale(native_width: u16, native_height: u16, viewport: GuestViewport) -> u16 {
    if native_width == 0
        || native_height == 0
        || viewport.width == 0
        || viewport.height == 0
        || viewport.dpr_permille == 0
    {
        return SCALE_FULL_PERMILLE;
    }
    let shown_w_milli = u64::from(viewport.width) * u64::from(viewport.dpr_permille);
    let shown_h_milli = u64::from(viewport.height) * u64::from(viewport.dpr_permille);
    let needed = shown_w_milli
        .div_ceil(u64::from(native_width))
        .min(shown_h_milli.div_ceil(u64::from(native_height)));
    let stepped = needed.div_ceil(SCALE_STEP_PERMILLE) * SCALE_STEP_PERMILLE;
    stepped.clamp(SCALE_MIN_PERMILLE, u64::from(SCALE_FULL_PERMILLE)) as u16
}

fn clamp_refresh_hz(hz: u32) -> u8 {
    if hz < u32::from(MIN_DISPLAY_RATE) {
        0
    } else {
        hz.min(u32::from(MAX_DISPLAY_RATE)) as u8
    }
}

fn frame_limit(requested_max_fps: u8, refresh_hz: u8, auto_fps_cap: u8) -> u8 {
    let display = match (refresh_hz, auto_fps_cap) {
        (r, c) if r > 0 && c > 0 => r.min(c),
        (r, 0) => r,
        (0, c) => c,
        _ => 0,
    };
    if display == 0 {
        requested_max_fps
    } else if requested_max_fps == 0 {
        display
    } else {
        requested_max_fps.min(display)
    }
}

pub(super) struct Control {
    state: Mutex<State>,
    pub(super) changed: Notify,
}

struct State {
    status: QualityStatus,
    viewport: Option<GuestViewport>,
    presenter_refresh_hz: u8,
    fitted: u16,
    has_fit: bool,
    auto_fps_cap: u8,
    last_effective: Option<QualityState>,
    due_at: Option<Instant>,
    serial: u16,
    sent: Option<u16>,
    ended: bool,
}

impl State {
    fn effective_refresh_hz(&self) -> u8 {
        let vp_rate = self
            .viewport
            .map_or(0, |vp| clamp_refresh_hz(u32::from(vp.display_rate)));
        if vp_rate > 0 {
            vp_rate
        } else {
            self.presenter_refresh_hz
        }
    }

    fn to_send(&self) -> rdx_input::quality::Settings {
        let mut wire = self.status.requested.shared();
        if self.status.requested.mode == QualityMode::Manual {
            return wire;
        }
        wire.scale_permille = wire.scale_permille.min(self.fitted);
        wire.max_fps = frame_limit(wire.max_fps, self.effective_refresh_hz(), self.auto_fps_cap);
        wire
    }

    fn recompute_fit(&mut self) {
        let native = self
            .status
            .native_width
            .zip(self.status.native_height)
            .and_then(|(w, h)| Some((u16::try_from(w).ok()?, u16::try_from(h).ok()?)));
        if let (Some((nw, nh)), Some(vp)) = (native, self.viewport) {
            self.fitted = fit_scale(nw, nh, vp);
            self.status.fit_permille = Some(self.fitted);
        } else {
            self.fitted = SCALE_FULL_PERMILLE;
            self.status.fit_permille = None;
        }
    }
}

impl Default for Control {
    fn default() -> Self {
        Self {
            state: Mutex::new(State {
                status: QualityStatus::unknown(QualitySettings::from_shared(
                    rdx_input::quality::Settings::guest_default(),
                )),
                viewport: None,
                presenter_refresh_hz: 0,
                fitted: SCALE_FULL_PERMILLE,
                has_fit: false,
                auto_fps_cap: PROXIED_AUTO_FPS_CAP,
                last_effective: None,
                due_at: None,
                serial: 0,
                sent: None,
                ended: false,
            }),
            changed: Notify::new(),
        }
    }
}

impl Control {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn status(&self) -> QualityStatus {
        self.lock().status
    }

    pub(super) fn last_effective(&self) -> Option<QualityState> {
        self.lock().last_effective
    }

    pub(super) fn viewport(&self) -> Option<GuestViewport> {
        self.lock().viewport
    }

    pub(super) fn set(&self, settings: QualitySettings) -> Result<(), QualityError> {
        if !settings.shared().valid() {
            return Err(QualityError::Invalid);
        }
        let mut state = self.lock();
        if state.ended {
            return Err(QualityError::Unavailable);
        }
        if state.status.requested == settings {
            return Ok(());
        }
        let changed = state.status.requested.shared() != settings.shared();
        state.status.requested = settings;
        if changed && state.status.availability == QualityAvailability::Available {
            state.due_at = Some(Instant::now() + DEBOUNCE);
            state.status.pending = true;
        }
        drop(state);
        self.changed.notify_one();
        Ok(())
    }

    fn update_auto_input(&self, mutate: impl FnOnce(&mut State) -> bool) {
        let mut state = self.lock();
        if state.ended {
            return;
        }
        let before = state.to_send();
        if !mutate(&mut state) {
            return;
        }
        if state.to_send() != before && state.status.availability == QualityAvailability::Available
        {
            state.due_at = Some(Instant::now() + DEBOUNCE);
            state.status.pending = true;
            drop(state);
            self.changed.notify_one();
        }
    }

    /// Updates the live viewer viewport; in Automatic mode, schedules a debounced
    /// `QualityRequest` whenever `fitScale` or `display_rate` changes what the host is asked for.
    pub(super) fn set_viewport(&self, viewport: GuestViewport) {
        self.update_auto_input(|state| {
            state.viewport = Some(viewport);
            state.recompute_fit();
            true
        });
    }

    /// Records the presenter-reported display refresh rate (Hz), used as a fallback when the
    /// viewport did not carry a display rate.
    pub(super) fn set_display_refresh_hz(&self, hz: u32) {
        let clamped = clamp_refresh_hz(hz);
        self.update_auto_input(|state| {
            if state.presenter_refresh_hz == clamped {
                return false;
            }
            state.presenter_refresh_hz = clamped;
            true
        });
    }

    /// Caps Automatic mode's frame rate (e.g. `PROXIED_AUTO_FPS_CAP = 60` on proxied TCP; `0`
    /// lifts the cap on UDP datagrams). Manual mode is untouched.
    pub(super) fn cap_auto_fps(&self, limit: u8) {
        self.update_auto_input(|state| {
            if state.auto_fps_cap == limit {
                return false;
            }
            state.auto_fps_cap = limit;
            true
        });
    }

    pub(super) fn offered(&self, offered: bool) {
        let mut state = self.lock();
        state.status.availability = if offered {
            state.due_at = Some(Instant::now());
            state.status.pending = true;
            QualityAvailability::Available
        } else {
            QualityAvailability::HostUnsupported
        };
        drop(state);
        self.changed.notify_one();
    }

    pub(super) fn due_at(&self) -> Option<Instant> {
        self.lock().due_at
    }

    pub(super) fn take_request(&self, now: Instant) -> Option<QualityRequest> {
        let mut state = self.lock();
        if state.due_at.is_none_or(|due| due > now) {
            return None;
        }
        state.due_at = None;
        state.serial = state.serial.wrapping_add(1);
        state.sent = Some(state.serial);
        Some(QualityRequest {
            serial: state.serial,
            settings: state.to_send(),
        })
    }

    pub(super) fn receive(&self, applied: QualityState) -> Option<QualityStatus> {
        let mut state = self.lock();
        if state.due_at.is_some() || state.sent != Some(applied.serial) || state.ended {
            return None;
        }
        let before = state.to_send();
        state.last_effective = Some(applied);
        state.status.pending = false;
        state.status.native_width = Some(u32::from(applied.native_width));
        state.status.native_height = Some(u32::from(applied.native_height));
        state.status.capture_width = Some(u32::from(applied.width));
        state.status.capture_height = Some(u32::from(applied.height));
        state.status.fps_cap = Some(u32::from(applied.fps));
        state.status.target_bitrate_kbps = Some(applied.bitrate_kbps);
        state.status.sound_point = match applied.audio {
            QualityAudio::Unavailable => None,
            QualityAudio::Full => Some(SoundPoint::Full),
            QualityAudio::Reduced => Some(SoundPoint::Reduced),
            QualityAudio::Paused => Some(SoundPoint::Paused),
        };
        state.recompute_fit();
        let after = state.to_send();
        let needs_refit = state.viewport.is_some()
            && state.status.availability == QualityAvailability::Available
            && after.scale_permille != before.scale_permille;
        if applied.native_width > 0 && applied.native_height > 0 && state.viewport.is_some() {
            let immediate = !state.has_fit;
            state.has_fit = true;
            if needs_refit {
                state.due_at = Some(if immediate {
                    Instant::now()
                } else {
                    Instant::now() + DEBOUNCE
                });
                state.status.pending = true;
            }
        }
        let status = state.status;
        drop(state);
        if needs_refit {
            self.changed.notify_one();
        }
        Some(status)
    }

    pub(super) fn end(&self) -> QualityStatus {
        let mut state = self.lock();
        state.ended = true;
        state.due_at = None;
        state.status = QualityStatus::unknown(state.status.requested);
        state.status.availability = QualityAvailability::HostUnsupported;
        state.status
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facade::{QualityFilter, QualityPreset};

    /// Automatic mode enforces `PROXIED_AUTO_FPS_CAP` (60 fps) on proxied streams, lifts it on
    /// datagrams, fits `scale_permille` to mid-session `set_viewport` updates without mutating
    /// `status.requested`, accepts all `QualityFilter` values, and leaves Manual mode untouched.
    #[test]
    fn guest_quality_enforces_proxied_cap_live_viewport_fit_and_filters() {
        let control = Control::default();
        control.offered(true);

        // Initial automatic request on proxied stream carries the 60 fps cap.
        let now = Instant::now();
        let initial = control.take_request(now).expect("initial auto request");
        assert!(!initial.settings.manual);
        assert_eq!(initial.settings.max_fps, PROXIED_AUTO_FPS_CAP);
        assert_eq!(initial.settings.scale_permille, 1000);

        // Host reports 4K native screen; user's viewport is an iPhone at 390x844 @ 2x / 120 Hz.
        // Letterboxed inside 780x1688 px, the 16:9 picture displays at 780x439 px -> 204‰ -> 250‰.
        let _ = control.receive(QualityState {
            serial: initial.serial,
            native_width: 3840,
            native_height: 2160,
            width: 3840,
            height: 2160,
            fps: 60,
            bitrate_kbps: 10_000,
            audio: QualityAudio::Unavailable,
        });
        let phone = GuestViewport::new(390, 844, 2000, 120).unwrap();
        control.set_viewport(phone);
        let due = control.due_at().expect("viewport change queues request");
        let fitted = control.take_request(due).expect("fitted request");
        assert_eq!(fitted.settings.scale_permille, 250);
        // 120 Hz display is still bounded to 60 fps while on proxied stream.
        assert_eq!(fitted.settings.max_fps, PROXIED_AUTO_FPS_CAP);
        // User's requested settings stay untouched (1000 permille, 0 fps limit).
        assert_eq!(control.status().requested.scale_permille, 1000);
        assert_eq!(control.status().requested.max_fps, 0);
        assert_eq!(control.status().fit_permille, Some(250));

        // Switching onto UDP datagrams lifts the 60 fps cap up to the 120 Hz display rate.
        control.cap_auto_fps(0);
        let due = control.due_at().expect("lifting cap queues request");
        let unproxied = control.take_request(due).expect("unproxied request");
        assert_eq!(unproxied.settings.max_fps, 120);

        // All scaling filters are accepted locally without rejecting `Sharp`/`Bilinear`.
        let mut sharp = control.status().requested;
        sharp.filter = QualityFilter::Sharp;
        control.set(sharp).unwrap();
        assert_eq!(control.status().requested.filter, QualityFilter::Sharp);

        // Manual preset (`Native`) bypasses fitScale and proxied FPS cap.
        control.cap_auto_fps(PROXIED_AUTO_FPS_CAP);
        let native = QualitySettings::preset(QualityPreset::Native);
        control.set(native).unwrap();
        let due = control.due_at().expect("manual preset queues request");
        let req = control.take_request(due).expect("manual request");
        assert!(req.settings.manual);
        assert_eq!(req.settings.scale_permille, 1000);
        assert_eq!(req.settings.max_fps, 0);
    }
}
