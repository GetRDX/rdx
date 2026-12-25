#ifndef RDX_PERMISSION_GUIDE_H
#define RDX_PERMISSION_GUIDE_H
#include <stdint.h>

typedef enum {
    RDXPermissionAllowed = 0,
    RDXPermissionMissing = 1,
    RDXPermissionUnknown = 2,
    RDXPermissionUnanswered = 3,
} RDXPermissionStatus;
typedef enum {
    RDXPermissionNoAction = 0,
    RDXPermissionAllow = 1,
    RDXPermissionSettings = 2,
    RDXPermissionCheck = 3,
} RDXPermissionRowAction;
typedef enum {
    RDXPermissionRefresh = 0,
    RDXPermissionScreen = 1,
    RDXPermissionControl = 2,
    RDXPermissionReveal = 3,
    RDXPermissionDismiss = 4,
    RDXPermissionRestart = 5,
    RDXPermissionLocalNetwork = 6,
} RDXPermissionAction;
typedef enum {
    RDXPermissionNoEffect = 0,
    RDXPermissionRequestScreen = 1,
    RDXPermissionRequestAccessibility = 2,
    RDXPermissionRequestEventPosting = 3,
    RDXPermissionOpenScreenSettings = 4,
    RDXPermissionOpenAccessibilitySettings = 5,
    RDXPermissionOpenLocalNetworkSettings = 7,
} RDXPermissionEffect;
typedef struct {
    uint32_t status;
    uint32_t action;
} RDXPermissionRow;
typedef enum {
    RDXPermissionActive = 0,
    RDXPermissionStopping = 1,
    RDXPermissionCleanupUncertain = 2,
    RDXPermissionRestarting = 3,
    RDXPermissionRestartRequired = 4,
    RDXPermissionRestartOffered = 5,
    RDXPermissionRestartFailed = 6,
    RDXPermissionRestartPreparing = 7,
} RDXPermissionPhase;
typedef enum {
    /* Screen Recording, asked for and still missing: its check reads a grant only after a relaunch. */
    RDXPermissionRestartForScreen = 1,
    /* Accessibility, switched on while the host ran: its event-posting check reads it only after a relaunch. */
    RDXPermissionRestartForAccessibility = 2,
    /* Event posting, asked for beside an Accessibility grant: it may have been switched on since, which the host
       reads only after a relaunch. */
    RDXPermissionRestartForEventPosting = 4,
} RDXPermissionRestartFor;
typedef struct {
    RDXPermissionRow screen;
    RDXPermissionRow control;
    uint64_t presentation;
    uint32_t visible;
    uint32_t native_lifetime;
    uint32_t disabled;
    uint32_t phase;
    /* Says how Local Network access stands and gates nothing. */
    RDXPermissionRow local_network;
    /* What a restart would let the host read, named in the restart words: RDXPermissionRestartForScreen
       with one of RDXPermissionRestartForAccessibility and RDXPermissionRestartForEventPosting, either alone, or none. */
    uint32_t restart_for;
} RDXPermissionView;
typedef uint32_t (*rdx_permission_action)(void *context, uint32_t action, RDXPermissionView *view);
typedef uint32_t (*rdx_host_poll)(void *context, RDXPermissionView *view);
typedef struct {
    void *context;
    int32_t (*request)(void *context, uint32_t effect);
    int32_t (*open_settings)(void *context, uint32_t effect);
} RDXPermissionAdapters;
RDXPermissionAdapters rdx_permission_adapters(void);

#ifdef __OBJC__
#import <AppKit/AppKit.h>
@interface RDXPermissionGuide : NSObject <NSWindowDelegate>
@property(nonatomic, readonly) BOOL requestInFlight;
@property(nonatomic, readonly) NSWindow *window;
@property(nonatomic, readonly) NSButton *screenButton;
@property(nonatomic, readonly) NSButton *controlButton;
@property(nonatomic, readonly) NSButton *localNetworkButton;
@property(nonatomic, readonly) NSButton *dismissButton;
@property(nonatomic, readonly) NSButton *refreshButton;
@property(nonatomic, readonly) NSButton *restartButton;
@property(nonatomic, readonly) NSTextField *notice;
@property(nonatomic, readonly) NSTextField *localNetworkStatus;
- (instancetype)initWithContext:(void *)context action:(rdx_permission_action)action
    adapters:(RDXPermissionAdapters)adapters;
- (void)applyView:(RDXPermissionView)view;
- (void)performAction:(uint32_t)action;
- (void)close;
@end
#endif
#endif
