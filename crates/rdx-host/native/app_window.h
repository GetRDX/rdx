#ifndef RDX_APP_WINDOW_H
#define RDX_APP_WINDOW_H
/* One application's window in place of the desktop (docs/macos-host.md, "One application's window"): a session that
   settled `app-window` names one application by bundle identifier in its APP_OPEN, and capture then shows only that
   application's window. Every channel builds it: the viewer asks for it only behind the account's plan
   (docs/app-plans.md). The rules it follows are in app_window_rules.h. */
#import <Foundation/Foundation.h>
#import <CoreGraphics/CoreGraphics.h>
#include <sys/types.h>
#include "app_window_rules.h"
#include "desktop_capture.h"

@class SCDisplay, SCShareableContent, SCWindow;

/* Launches the application, or activates it when it runs, and calls done on the main queue with its process, or 0
   when it could not be found or opened. */
void rdx_app_window_open(NSString *bundle, void (^done)(pid_t process_id));
/* The application's first normal window in content: on screen, of the normal layer and at least 64 points per axis;
   nil when it has none yet. */
SCWindow *rdx_app_window_pick(SCShareableContent *content, pid_t process_id);
/* The display holding the middle of frame, else the one with most of it; nil when none has any. */
SCDisplay *rdx_app_window_display(SCShareableContent *content, CGRect frame);
/* The window's frame in global points now, whether it is on screen (not minimised, its application not hidden, on
   the current Space), and its title when title is not NULL (nil when the window list gives none): 1 when read, 0
   when the window no longer exists (closed, or its application quit), -1 when the window list could not be read. A
   window list that does not say it is on screen counts as off screen. Any thread. */
int32_t rdx_app_window_frame(CGWindowID window, CGRect *frame, BOOL *on_screen, NSString **title);
/* What a resize did. SUPERSEDED: a newer resize replaced it before it ran. NO_WINDOW: the window is gone, or
   Accessibility shows none of the application's windows with its frame. REFUSED: Accessibility answered but did not
   let the window be read, moved or sized (no consent, a fixed-size window, a timeout). */
typedef enum {
    RDX_APP_RESIZE_DONE, RDX_APP_RESIZE_SUPERSEDED, RDX_APP_RESIZE_NO_WINDOW, RDX_APP_RESIZE_REFUSED,
} rdx_app_resize_result;
/* Moves and sizes the window to width_pt x height_pt points on `display` (rdx_app_window_for_points) through
   Accessibility, off the main thread, and calls done on the main queue. The window's frame is read by its number just
   before Accessibility's windows are matched against it, and only the latest resize waiting to run runs: each one it
   replaces is done with SUPERSEDED. */
void rdx_app_window_resize(pid_t process_id, CGWindowID window, rdx_app_rect display, uint32_t width_pt,
    uint32_t height_pt, void (^done)(rdx_app_resize_result result));
/* What input maps onto and where it may land, while a capture shows the window. */
typedef struct {
    pid_t process_id;
    CGWindowID window;
    /* The part of the window the picture shows, in global points: viewer points map onto it. */
    rdx_app_rect shown;
    /* The window as the window list gives it now, on the display's usable area, which leaves out the menu bar and a
       shown Dock (rdx_app_window_reach): a pointer event mapped outside it is dropped. Empty until the window's
       frame is read, and while it is off screen or off the display. */
    rdx_app_rect reach;
} rdx_app_window_mapping;
/* While `owner`'s capture shows the window: publish sets the process, window and shown part, and reach_at the
   reach. A publish by another owner replaces what was there and starts with an empty reach; reach_at and withdraw
   act only for the owner that published. Main thread. */
void rdx_app_window_publish(const void *owner, pid_t process_id, CGWindowID window, uint32_t display_id,
    rdx_app_rect shown);
void rdx_app_window_reach_at(const void *owner, rdx_app_rect reach);
void rdx_app_window_withdraw(const void *owner);
/* Whether a window is shown on display_id, with what input maps onto (mapping may be NULL). Main thread. */
BOOL rdx_app_window_target(uint32_t display_id, rdx_app_window_mapping *mapping);
/* Whether a pointer event at point (global points) reaches the window rather than another application's window in
   front of it: no window of another process that is on screen above it, on its own layer or a higher one, not fully
   transparent, contains the point (rdx_app_window_covers). A window across the whole of `display` on a higher layer
   does not count: the Dock and Notification Centre are such windows and say nothing of where their icons are, which
   is why a reach clipped to the display's usable area (rdx_app_window_mapping) keeps the Dock off the window. NO as
   well when the window's layer, the window list or an entry in it cannot be read. Main thread. */
BOOL rdx_app_window_uncovered(CGWindowID window, pid_t process_id, CGPoint point, rdx_app_rect display);
/* Activates the process unless it is the frontmost application already. Main thread. */
void rdx_app_window_front(pid_t process_id);
/* Whether the process no longer runs. Main thread. */
BOOL rdx_app_window_quit(pid_t process_id);
/* `text` in buffer as UTF-8 of at most capacity - 1 bytes, cut at a character's edge, then a NUL; an empty string for
   nil. */
void rdx_app_window_copy_utf8(NSString *text, char *buffer, size_t capacity);
/* The applications this Mac can open for a session, at most `capacity` of them into `apps`: the regular
   applications that run now, by name, then those installed in /Applications, /System/Applications (and their
   Utilities folders) and ~/Applications that do not run, by name; each bundle identifier once. Entries whose
   bundle identifier is missing or longer than 255 bytes are left out. Returns how many it wrote. Any thread; it
   reads the disk, so never on the main thread. */
uint32_t rdx_app_window_list(rdx_desktop_app *apps, uint32_t capacity);
/* The icon of the application of bundle identifier `bundle` as a PNG of edge x edge pixels (1 to 256) in png: its
   length, or 0 when it has none, it could not be drawn or its PNG is longer than capacity. Any thread but the main
   one: it reads the disk. */
uint32_t rdx_app_window_icon(NSString *bundle, uint32_t edge, uint8_t *png, uint32_t capacity);
#endif
