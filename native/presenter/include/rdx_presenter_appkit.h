/* The AppKit part of the RDX presenter library: the display interface of `rdx_presenter.h`
 * for a macOS window.
 *
 * It puts the presenter's layer into a view of its own above the window's content view's
 * other views (hit-test transparent, never first responder, hidden from accessibility),
 * keeps that view above views added later, turns display sync off on the Metal layer,
 * stamps refreshes from a CVDisplayLink on the window's display, follows the window to
 * another display and reports variable refresh from NSScreen. From macOS 14 it also asks a
 * variable-refresh display, through a CADisplayLink's preferredFrameRateRange, for the
 * stream's frame rate while frames are drawn, and stops asking while the stream is still. */
#ifndef RDX_PRESENTER_APPKIT_H_
#define RDX_PRESENTER_APPKIT_H_
#include "rdx_presenter.h"
#ifdef __cplusplus
extern "C" {
#endif

/* Fills `out_display` for `content_view`, an NSView that is in a window (a window's content
   view). The display keeps its own state and frees it through `release`, which
   rdx_presenter_create and rdx_presenter_destroy call; a caller that never passes the
   display to rdx_presenter_create calls `out_display->release(out_display->context)`
   itself. RDX_PRESENTER_INVALID_ARGUMENT when the pointer is no view in a window.
   Main thread. */
int32_t rdx_presenter_appkit_display(void *content_view, rdx_presenter_display *out_display);

#ifdef __cplusplus
}
#endif
#endif
