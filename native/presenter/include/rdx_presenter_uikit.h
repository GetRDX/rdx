/* The UIKit part of the RDX presenter library: the display interface of `rdx_presenter.h`
 * for a view on iOS.
 *
 * It puts the presenter's layer into a view of its own, the host view's top subview when the
 * display is made, sized to the host view and resized with it. That view takes no touches and
 * is hidden from accessibility, so touches, gestures, focus and VoiceOver stay with the views
 * underneath; views the shell adds to the host view later lie above it, and it is never
 * re-raised. Refresh stamps come from a CADisplayLink of the window's screen on the main run
 * loop, stamped with the refresh each callback prepares (`targetTimestamp`) and the screen's
 * nominal period (1 / `maximumFramesPerSecond`); the scale is the screen's `nativeScale`, so a
 * drawable's pixels are the screen's; a screen above 60 Hz counts as variable refresh (Apple's
 * are ProMotion). On such a screen the same link asks, through its preferredFrameRateRange,
 * for the stream's frame rate while frames are drawn and pauses while the stream is still
 * (glass there is the presented time, so no stamp is missed); a fixed-refresh screen's link
 * runs as before. A display-mode change and a move to another screen are followed. When the
 * host view leaves its window the layer hides for good (`rdx_presenter_display_lost`).
 *
 * Layouts are in the host view's points, y down, as on macOS; the shell lays the picture out
 * again whenever the host view's size or safe area changes (rotation included). For an iPhone
 * above 60 Hz the app's Info.plist needs CADisableMinimumFrameDurationOnPhone, or the system
 * holds it to 60 frames a second. Nothing here pauses for the background: a shell ends or
 * suspends its session there, where iOS allows no GPU work. */
#ifndef RDX_PRESENTER_UIKIT_H_
#define RDX_PRESENTER_UIKIT_H_
#include "rdx_presenter.h"
#ifdef __cplusplus
extern "C" {
#endif

/* Fills `out_display` for `host_view`, a UIView that is in a window. The display keeps its
   own state and frees it through `release`, which rdx_presenter_create and
   rdx_presenter_destroy call; a caller that never passes the display to rdx_presenter_create
   calls `out_display->release(out_display->context)` itself. RDX_PRESENTER_INVALID_ARGUMENT
   when the pointer is no view in a window, or off the main thread; nothing is added to the
   view then. Main thread. */
int32_t rdx_presenter_uikit_display(void *host_view, rdx_presenter_display *out_display);

/* The layout that shows a picture of `picture_width` x `picture_height` pixels whole, as
   large as fits inside the host view's safe area (its bounds less `safeAreaInsets`), centred,
   with every edge on a pixel of the window's screen (`nativeScale`): visible, zoom 1, no
   holes, `struct_size` set. Pass it to rdx_presenter_set_layout. RDX_PRESENTER_INVALID_ARGUMENT
   for a pointer that is no view, a zero size or a null `out_layout`, or off the main thread;
   RDX_PRESENTER_INVALID_STATE while the view is in no window or its safe area holds no pixel.
   Main thread. */
int32_t rdx_presenter_uikit_fit_layout(void *host_view, uint32_t picture_width, uint32_t picture_height,
    rdx_presenter_layout *out_layout);

#ifdef __cplusplus
}
#endif
#endif
