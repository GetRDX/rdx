#ifndef RDX_VIEWING_NOTICE_H
#define RDX_VIEWING_NOTICE_H

#import <AppKit/AppKit.h>
#include <stdint.h>

/* How many viewers the notice has a line for, in rdx_words::viewing::Viewer::ALL's order:
   a device on the tailnet, a paired LAN device, a browser through Web Connect, a guest that
   sees the screen only, and a guest that may also use the keyboard and mouse. */
enum { RDX_VIEWING_NOTICE_VIEWERS = 5 };
/* No one views the screen: the notice is closed. */
enum { RDXViewingNoticeNone = -1 };

/* The notice RDX Host shows on this Mac's screen while it is viewed through RDX: a small panel
   at the top of the screen, above other windows and on every Space, that the person can
   minimize to a pill and open again, never hide. A viewer that can be disconnected from it
   gets a Disconnect button. Main thread only. */
@interface RDXViewingNotice : NSObject
- (instancetype)initWithDisconnect:(void (^)(void))disconnect;
/* Shows the notice for viewer `viewer` (an index as above), or closes it for
   RDXViewingNoticeNone. A notice that opens again after it was closed opens in full. */
- (void)showViewer:(NSInteger)viewer;
/* Shows the notice for `viewer` with live remote-microphone wording when `micActive` is YES. */
- (void)showViewer:(NSInteger)viewer micActive:(BOOL)micActive;
- (void)close;
/* Whether the notice is on screen, and whether as its pill (for tests). */
@property(nonatomic, readonly) BOOL isShown;
@property(nonatomic, readonly) BOOL isMinimized;
@end

/* The notice's words, from rdx-words (rdx_words::viewing), given before the host's app runs:
   `details` holds RDX_VIEWING_NOTICE_VIEWERS lines and `disconnects` says for each whether the
   notice offers Disconnect. Without them the notice shows nothing. */
void rdx_host_app_set_notice_words(const char *title, const char *pill, const char *minimize,
    const char *disconnect, const char *const *details, const uint8_t *disconnects, uint32_t count);

/* Active-microphone variants of the notice's words (rdx_words::viewing::{TITLE_WITH_MIC,
   PILL_WITH_MIC, detail_with_mic}). `count` must equal RDX_VIEWING_NOTICE_VIEWERS. */
void rdx_host_app_set_notice_mic_words(const char *title_with_mic, const char *pill_with_mic,
    const char *const *details_with_mic, uint32_t count);

/* The window server's number of the notice's window, or 0 while it has none. The window is
   made when the notice is, before any viewer, so a capture that starts later can leave it out
   of the picture: the person at this computer sees the notice, the viewer never does. Any
   thread. */
uint32_t rdx_viewing_notice_window_id(void);

/* The host is about to post a viewer's pointer event. The viewer does not see the notice, so
   its pointer passes through it to what the viewer does see there, until the person at this
   Mac moves the mouse again. Main thread. */
void rdx_viewing_notice_remote_pointer(void);

#endif
