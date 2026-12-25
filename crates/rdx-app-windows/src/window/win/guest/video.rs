//! The presenter's frame sink as a guest session is given it: the presenter's own functions,
//! each called as the core calls it, with the window told what [`VideoWatch`] makes of the
//! attempts and of the presenter's decodes and presents.
//!
//! The Windows presenter keeps the frame it showed last on its visual when an attempt ends,
//! where the macOS presenter hides its layer, so the window follows the attempts itself to
//! know when the video is the picture: the session ends an attempt when a JPEG picture
//! follows it. Nothing here changes what the core or the presenter is given or told: every
//! sink call goes to the presenter with its own sink pointer, and every report to the core
//! with the core's context, first.
//!
//! Threads. The sink's functions come from the session's connection thread, one at a time,
//! as `rdx_frame_sink.h` says; the reports from the presenter's threads. Both only forward,
//! take the watch's lock to note, and post to the window after letting it go.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use rdx_viewer_core::frame_sink::{now_us, RdxFrame, RdxFrameReports, RdxFrameSink};

use super::mailbox::Mailbox;
use crate::window::guest::{VideoView, VideoWatch};

/// The core's reports, as the attach gave them: functions and the context they take, valid
/// until `rdx_viewer_session_detach_frame_sink` returns.
struct CoreReports(RdxFrameReports);

// SAFETY: the header makes every report callable from any thread, and this only reads it.
unsafe impl Send for CoreReports {}
// SAFETY: as above; nothing in it is ever written after the attach.
unsafe impl Sync for CoreReports {}

/// The presenter's sink with the window's watch around it, at an address that does not
/// change, which both the sink and the reports name and the presenter's and the session's
/// threads read through. It is only ever reached through that address, never through a
/// `Box` that moves: [`OwnedWatch`] holds it.
pub struct Watch {
    presenter: RdxFrameSink,
    core: OnceLock<CoreReports>,
    /// What the presenter is given to report to: these functions, with this watch.
    reports: RdxFrameReports,
    watch: Mutex<VideoWatch>,
    mailbox: Arc<Mailbox>,
}

/// The window's hold on its [`Watch`]: the allocation's address, made by `Box::into_raw` and
/// freed by `Box::from_raw` as this is dropped, which the window does only after the sink is
/// detached and the presenter closed and destroyed. Moving it moves the address alone.
pub struct OwnedWatch(NonNull<Watch>);

impl OwnedWatch {
    /// What `rdx_viewer_session_attach_frame_sink` takes: the presenter's decoders, and
    /// functions of this watch that call the presenter's, named by the watch's address.
    pub fn sink(&self) -> RdxFrameSink {
        let presenter = &self.watch().presenter;
        RdxFrameSink {
            struct_size: size_of::<RdxFrameSink>() as u32,
            sink: self.0.as_ptr().cast(),
            frame: Some(frame),
            sample: presenter.sample.map(|_| sample as _),
            attached: Some(attached),
            attempt_began: Some(attempt_began),
            attempt_presenting: presenter
                .attempt_presenting
                .map(|_| attempt_presenting as _),
            attempt_ended: Some(attempt_ended),
            set_filter: presenter.set_filter.map(|_| set_filter as _),
            decoders: presenter.decoders,
        }
    }

    /// What the window shows of the video at `now_ms` on [`clock_ms`]'s clock, and when it
    /// is to ask again: the time the bound after the attempt's first decode passes, while the
    /// video waits for it. Window thread.
    pub fn view_at(&self, now_ms: u64) -> (VideoView, Option<u64>) {
        let mut video = self.watch().locked();
        video.tick(now_ms);
        (video.view(), video.due_ms())
    }

    fn watch(&self) -> &Watch {
        // SAFETY: the address is of a live watch until this is dropped, and only shared
        // references are ever made of it.
        unsafe { self.0.as_ref() }
    }
}

impl Drop for OwnedWatch {
    fn drop(&mut self) {
        // SAFETY: the address `Box::into_raw` gave in `Watch::around`, freed once, here, after
        // the sink was detached and the presenter destroyed, past which nothing names it.
        drop(unsafe { Box::from_raw(self.0.as_ptr()) });
    }
}

impl Watch {
    /// The watch around `presenter`, which tells the window through `mailbox`.
    pub fn around(presenter: RdxFrameSink, mailbox: Arc<Mailbox>) -> OwnedWatch {
        let watch = Box::new(Watch {
            presenter,
            core: OnceLock::new(),
            reports: RdxFrameReports {
                struct_size: size_of::<RdxFrameReports>() as u32,
                context: std::ptr::null_mut(),
                decoded: Some(decoded),
                presented: Some(presented),
                decode_failed: Some(decode_failed),
                decode_stalled: Some(decode_stalled),
                request_keyframe: Some(request_keyframe),
                display_refresh_hz: Some(display_refresh_hz),
            },
            watch: Mutex::default(),
            mailbox,
        });
        let address = Box::into_raw(watch);
        // SAFETY: the allocation just made, which nothing else names yet; the reports name
        // it by the same address the sink does.
        unsafe { (*address).reports.context = address.cast() };
        // SAFETY: `Box::into_raw` never gives a null address.
        OwnedWatch(unsafe { NonNull::new_unchecked(address) })
    }

    fn locked(&self) -> std::sync::MutexGuard<'_, VideoWatch> {
        self.watch.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Notes something in the watch, and tells the window when what it shows changed, with
    /// the lock let go.
    fn note(&self, change: impl FnOnce(&mut VideoWatch) -> bool) {
        let is_changed = change(&mut self.locked());
        if is_changed {
            self.mailbox.changed();
        }
    }

    fn core(&self) -> Option<&RdxFrameReports> {
        self.core.get().map(|reports| &reports.0)
    }
}

/// The clock the watch's times are on: the core's, in milliseconds. Any thread.
pub fn clock_ms() -> u64 {
    u64::try_from(now_us() / 1000).unwrap_or(0)
}

/// The watch a sink or report pointer names.
///
/// # Safety
///
/// `pointer` is the address of a live [`Watch`]: the sink and the reports name the watch
/// they were made by, which the window frees only after the detach and the presenter's
/// destroy, past which neither is called.
unsafe fn watch<'a>(pointer: *mut c_void) -> &'a Watch {
    // SAFETY: as the function's contract says.
    unsafe { &*pointer.cast::<Watch>() }
}

unsafe extern "C" fn frame(sink: *mut c_void, frame: *const RdxFrame) {
    // SAFETY: the sink is this watch's (`watch`).
    let watch = unsafe { watch(sink) };
    if let Some(give) = watch.presenter.frame {
        // SAFETY: the presenter's own function and sink, with the frame the core gave, valid
        // for this call.
        unsafe { give(watch.presenter.sink, frame) };
    }
}

unsafe extern "C" fn sample(
    sink: *mut c_void,
    frame_id: u32,
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    luma: *mut f64,
) -> i32 {
    // SAFETY: the sink is this watch's (`watch`).
    let watch = unsafe { watch(sink) };
    match watch.presenter.sample {
        // SAFETY: the presenter's own function and sink, with the core's arguments.
        Some(sample) => unsafe { sample(watch.presenter.sink, frame_id, x0, y0, x1, y1, luma) },
        None => 1,
    }
}

unsafe extern "C" fn attached(sink: *mut c_void, reports: *const RdxFrameReports) {
    // SAFETY: the sink is this watch's (`watch`).
    let watch = unsafe { watch(sink) };
    // SAFETY: the core's reports, readable for as long as the sink stays attached.
    if let Some(core) = unsafe { reports.as_ref() } {
        let _ = watch.core.set(CoreReports(RdxFrameReports {
            struct_size: core.struct_size,
            context: core.context,
            decoded: core.decoded,
            presented: core.presented,
            decode_failed: core.decode_failed,
            decode_stalled: core.decode_stalled,
            request_keyframe: core.request_keyframe,
            display_refresh_hz: core.display_refresh_hz,
        }));
    }
    if let Some(attach) = watch.presenter.attached {
        // SAFETY: the presenter's own function and sink; the reports live in this watch,
        // which outlives the presenter.
        unsafe { attach(watch.presenter.sink, &watch.reports) };
    }
}

unsafe extern "C" fn attempt_began(sink: *mut c_void, attempt: u32) {
    // SAFETY: the sink is this watch's (`watch`).
    let watch = unsafe { watch(sink) };
    // The presenter ends the reports of the attempt before inside its own call, so a decode
    // or a present noted after it returns is of this attempt.
    if let Some(began) = watch.presenter.attempt_began {
        // SAFETY: the presenter's own function and sink.
        unsafe { began(watch.presenter.sink, attempt) };
    }
    watch.note(|video| {
        video.began(attempt);
        false
    });
}

unsafe extern "C" fn attempt_presenting(sink: *mut c_void, attempt: u32) {
    // SAFETY: the sink is this watch's (`watch`).
    let watch = unsafe { watch(sink) };
    if let Some(presenting) = watch.presenter.attempt_presenting {
        // SAFETY: the presenter's own function and sink.
        unsafe { presenting(watch.presenter.sink, attempt) };
    }
}

unsafe extern "C" fn attempt_ended(sink: *mut c_void, attempt: u32, reason: u32) {
    // SAFETY: the sink is this watch's (`watch`).
    let watch = unsafe { watch(sink) };
    // Noted first, so that a decode of this attempt that is still reported shows nothing.
    watch.note(VideoWatch::ended);
    if let Some(ended) = watch.presenter.attempt_ended {
        // SAFETY: the presenter's own function and sink.
        unsafe { ended(watch.presenter.sink, attempt, reason) };
    }
}

unsafe extern "C" fn set_filter(sink: *mut c_void, filter: u32) {
    // SAFETY: the sink is this watch's (`watch`).
    let watch = unsafe { watch(sink) };
    if let Some(set) = watch.presenter.set_filter {
        // SAFETY: the presenter's own function and sink.
        unsafe { set(watch.presenter.sink, filter) };
    }
}

unsafe extern "C" fn decoded(
    context: *mut c_void,
    frame_id: u32,
    decoded_us: i64,
    hidden: i32,
    width: u32,
    height: u32,
) {
    // SAFETY: the reports' context is this watch's (`watch`).
    let watch = unsafe { watch(context) };
    if let Some(core) = watch.core() {
        if let Some(report) = core.decoded {
            // SAFETY: the core's own report and context, valid until the detach.
            unsafe { report(core.context, frame_id, decoded_us, hidden, width, height) };
        }
    }
    watch.note(|video| video.decoded(width, height, clock_ms()));
}

unsafe extern "C" fn presented(
    context: *mut c_void,
    frame_id: u32,
    presented_us: i64,
    glass_us: i64,
) {
    // SAFETY: the reports' context is this watch's (`watch`).
    let watch = unsafe { watch(context) };
    if let Some(core) = watch.core() {
        if let Some(report) = core.presented {
            // SAFETY: the core's own report and context, valid until the detach.
            unsafe { report(core.context, frame_id, presented_us, glass_us) };
        }
    }
    watch.note(VideoWatch::presented);
}

unsafe extern "C" fn decode_failed(context: *mut c_void, frame_id: u32) {
    // SAFETY: the reports' context is this watch's (`watch`).
    let watch = unsafe { watch(context) };
    if let Some(core) = watch.core() {
        if let Some(report) = core.decode_failed {
            // SAFETY: the core's own report and context, valid until the detach.
            unsafe { report(core.context, frame_id) };
        }
    }
}

unsafe extern "C" fn decode_stalled(context: *mut c_void) {
    // SAFETY: the reports' context is this watch's (`watch`).
    let watch = unsafe { watch(context) };
    if let Some(core) = watch.core() {
        if let Some(report) = core.decode_stalled {
            // SAFETY: the core's own report and context, valid until the detach.
            unsafe { report(core.context) };
        }
    }
}

unsafe extern "C" fn request_keyframe(context: *mut c_void, frame_id: u32, reason: u32) {
    // SAFETY: the reports' context is this watch's (`watch`).
    let watch = unsafe { watch(context) };
    if let Some(core) = watch.core() {
        if let Some(report) = core.request_keyframe {
            // SAFETY: the core's own report and context, valid until the detach.
            unsafe { report(core.context, frame_id, reason) };
        }
    }
}

unsafe extern "C" fn display_refresh_hz(context: *mut c_void, hz: u32) {
    // SAFETY: the reports' context is this watch's (`watch`).
    let watch = unsafe { watch(context) };
    if let Some(core) = watch.core() {
        if let Some(report) = core.display_refresh_hz {
            // SAFETY: the core's own report and context, valid until the detach.
            unsafe { report(core.context, hz) };
        }
    }
}

#[cfg(test)]
mod tests {
    //! The watch between a stand-in presenter and no core, with a mailbox of no window: the
    //! order of the sink's calls and the watch's notes needs neither a desktop nor a session.

    use std::ptr::null;
    use std::sync::atomic::{AtomicPtr, Ordering};

    use super::*;

    /// What the stand-in presenter keeps: the reports the watch gave it.
    #[derive(Default)]
    struct Stand {
        reports: AtomicPtr<RdxFrameReports>,
    }

    unsafe extern "C" fn stand_attached(sink: *mut c_void, reports: *const RdxFrameReports) {
        // SAFETY: the sink is the test's stand-in, alive for the test.
        let stand = unsafe { &*sink.cast::<Stand>() };
        stand.reports.store(reports.cast_mut(), Ordering::SeqCst);
    }

    /// As the presenter does, it reports inside its begin the last frame of the attempt
    /// before, which it was still drawing.
    unsafe extern "C" fn stand_began(sink: *mut c_void, _attempt: u32) {
        // SAFETY: the sink is the test's stand-in, alive for the test.
        report_frame(unsafe { &*sink.cast::<Stand>() });
    }

    /// A frame decoded and presented, reported as the presenter's threads report it.
    fn report_frame(stand: &Stand) {
        let reports = stand.reports.load(Ordering::SeqCst);
        // SAFETY: the watch's own reports, which live as long as the watch.
        let reports = unsafe { reports.as_ref() }.expect("attached");
        let decoded = reports.decoded.expect("a decoded report");
        let presented = reports.presented.expect("a presented report");
        // SAFETY: the watch's report functions with the watch's context.
        unsafe {
            decoded(reports.context, 1, 0, 0, 1920, 1080);
            presented(reports.context, 1, 0, 0);
        }
    }

    /// A frame the presenter reports inside its begin is of the attempt before: the watch
    /// notes the new attempt only once the presenter's begin returned, so that frame does not
    /// make the new attempt's video the picture, and the next one does.
    #[test]
    fn an_attempt_is_noted_only_after_the_presenters_begin_returned() {
        let stand = Stand::default();
        let presenter = RdxFrameSink {
            struct_size: size_of::<RdxFrameSink>() as u32,
            sink: std::ptr::from_ref(&stand).cast_mut().cast(),
            frame: None,
            sample: None,
            attached: Some(stand_attached),
            attempt_began: Some(stand_began),
            attempt_presenting: None,
            attempt_ended: None,
            set_filter: None,
            decoders: 0,
        };
        let watch = Watch::around(presenter, Arc::new(Mailbox::default()));
        let sink = watch.sink();
        let attached = sink.attached.expect("an attached function");
        let began = sink.attempt_began.expect("a begin function");
        // SAFETY: the watch's own sink functions with its sink; no core reports are given.
        unsafe {
            attached(sink.sink, null());
            began(sink.sink, 1);
        }
        assert!(
            // Read at a time before any bound after a decode passes: only a present counts.
            !watch.view_at(0).0.is_shown,
            "the frame reported inside the begin"
        );
        report_frame(&stand);
        assert!(watch.view_at(0).0.is_shown, "a frame of the attempt");
    }
}
