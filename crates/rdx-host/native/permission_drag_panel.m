#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <CoreGraphics/CoreGraphics.h>
#include <os/log.h>
#import "permission_drag_panel.h"
#import "permission_drag_rules.h"
#import "permission_pane_names.h"

static NSString *const RDXSettingsBundle = @"com.apple.systempreferences";
/* System Settings opens at the pane a moment after it is asked to, so the panel looks for it again. */
static const NSTimeInterval RDXDragReplaceDelay = 1.0;
static const NSTimeInterval RDXDragActivationDelay = 0.4;
/* How long Reopen Settings waits for System Settings to quit before it opens the pane regardless. */
static const NSTimeInterval RDXSettingsQuitWait = 3.0;
static const NSTimeInterval RDXSettingsQuitPoll = 0.1;
static const CGFloat RDXDragPanelWidth = 300;
static const CGFloat RDXDragPanelInset = 16;
static const CGFloat RDXDragIconSize = 64;
/* How far the pointer moves with the button down before the icon starts a drag, so a click is not one. */
static const CGFloat RDXDragThreshold = 4;

static os_log_t rdx_permission_log(void) {
    static os_log_t log;
    static dispatch_once_t once;
    dispatch_once(&once, ^{ log = os_log_create("dev.panicisreal.rdx.host", "permission"); });
    return log;
}

static BOOL serviceWorks(uint32_t service) {
    switch (service) {
        case RDX_DRAG_SERVICE_SCREEN: return CGPreflightScreenCaptureAccess();
        case RDX_DRAG_SERVICE_ACCESSIBILITY: return AXIsProcessTrusted();
        default: return NO;
    }
}

static NSString *serviceName(uint32_t service) {
    if (service == RDX_DRAG_SERVICE_ACCESSIBILITY) return RDXControlPaneName();
    if (@available(macOS 15.0, *)) return @"Screen & System Audio Recording";
    return @"Screen Recording";
}

static NSArray<NSRunningApplication *> *runningSettings(void) {
    return [NSRunningApplication runningApplicationsWithBundleIdentifier:RDXSettingsBundle];
}

/* System Settings' largest on-screen window, in window-list points. Owner names and bounds need no Screen Recording
   access; the owner name is matched only when no running System Settings is found by bundle id. */
static BOOL settingsWindowBounds(CGRect *bounds) {
    NSMutableSet<NSNumber *> *owners = [NSMutableSet set];
    for (NSRunningApplication *app in runningSettings()) [owners addObject:@(app.processIdentifier)];
    CFArrayRef list = CGWindowListCopyWindowInfo(
        kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements, kCGNullWindowID);
    if (list == NULL) return NO;
    NSArray<NSDictionary *> *windows = CFBridgingRelease(list);
    CGFloat bestArea = 0;
    for (NSDictionary *window in windows) {
        NSNumber *owner = window[(__bridge NSString *)kCGWindowOwnerPID];
        BOOL isSettings = owners.count ? [owners containsObject:owner]
            : [window[(__bridge NSString *)kCGWindowOwnerName] isEqual:@"System Settings"];
        if (!isSettings || [window[(__bridge NSString *)kCGWindowLayer] integerValue] != 0) continue;
        CGRect frame;
        NSDictionary *dictionary = window[(__bridge NSString *)kCGWindowBounds];
        if (![dictionary isKindOfClass:NSDictionary.class] ||
            !CGRectMakeWithDictionaryRepresentation((__bridge CFDictionaryRef)dictionary, &frame)) continue;
        CGFloat area = frame.size.width * frame.size.height;
        if (area > bestArea) {
            bestArea = area;
            *bounds = frame;
        }
    }
    return bestArea > 0;
}

static NSScreen *screenFor(NSRect frame) {
    NSScreen *best = nil;
    CGFloat bestArea = 0;
    for (NSScreen *screen in NSScreen.screens) {
        NSRect shared = NSIntersectionRect(screen.frame, frame);
        CGFloat area = shared.size.width * shared.size.height;
        if (area > bestArea) {
            bestArea = area;
            best = screen;
        }
    }
    return best;
}

static rdx_drag_rect dragRect(NSRect rect) {
    return (rdx_drag_rect){rect.origin.x, rect.origin.y, rect.size.width, rect.size.height};
}

/* The host's icon, dragged as the app bundle's URL, which writes every representation Finder's own drag of it would. */
@interface RDXDragIconView : NSImageView <NSDraggingSource>
@property(nonatomic) NSPoint downPoint;
@property(nonatomic) BOOL isPressed;
@end

/* The view a drag in progress came from: AppKit holds the source weakly, and the panel can close mid-drag. */
static RDXDragIconView *activeDragSource;

@implementation RDXDragIconView
- (BOOL)acceptsFirstMouse:(NSEvent *)event { (void)event; return YES; }
- (BOOL)mouseDownCanMoveWindow { return NO; }
- (void)mouseDown:(NSEvent *)event {
    self.downPoint = event.locationInWindow;
    self.isPressed = YES;
}
- (void)mouseUp:(NSEvent *)event {
    (void)event;
    self.isPressed = NO;
}
- (void)mouseDragged:(NSEvent *)event {
    if (!self.isPressed || activeDragSource) return;
    NSPoint point = event.locationInWindow;
    if (hypot(point.x - self.downPoint.x, point.y - self.downPoint.y) < RDXDragThreshold) return;
    self.isPressed = NO;
    NSURL *bundle = [NSURL fileURLWithPath:NSBundle.mainBundle.bundlePath isDirectory:YES];
    NSDraggingItem *dragging = [[NSDraggingItem alloc] initWithPasteboardWriter:bundle];
    [dragging setDraggingFrame:self.bounds contents:self.image];
    activeDragSource = self;
    [self beginDraggingSessionWithItems:@[dragging] event:event source:self];
}
- (NSDragOperation)draggingSession:(NSDraggingSession *)session
    sourceOperationMaskForDraggingContext:(NSDraggingContext)context {
    (void)session;
    (void)context;
    return NSDragOperationCopy | NSDragOperationGeneric;
}
- (void)draggingSession:(NSDraggingSession *)session endedAtPoint:(NSPoint)screenPoint
    operation:(NSDragOperation)operation {
    (void)session;
    (void)screenPoint;
    (void)operation;
    if (activeDragSource == self) activeDragSource = nil;
}
@end

@interface RDXPermissionDragPanel : NSObject <NSWindowDelegate>
@property(nonatomic) uint32_t service;
@property(nonatomic, strong) NSPanel *panel;
@property(nonatomic, strong) NSStackView *art;
@property(nonatomic, strong) NSImageView *arrow;
@property(nonatomic, strong) RDXDragIconView *icon;
@property(nonatomic, strong) NSButton *reopenButton;
@property(nonatomic, strong) NSTimer *placeTimer;
@property(nonatomic, strong) NSTimer *quitTimer;
@property(nonatomic, strong) NSDate *quitDeadline;
@property(nonatomic) BOOL isBesideSettings;
@end

static RDXPermissionDragPanel *sharedPanel;
/* The service whose panel shows when System Settings next becomes the active app, after Allow. */
static uint32_t armedService;
/* The services this process has shown the panel for (and so offered the pane of). */
static bool offeredServices[RDX_DRAG_SERVICE_ACCESSIBILITY + 1];
/* Watches System Settings become active while the panel is shown or armed; removed once neither is. */
static id activationObserver;
static void settingsActivated(void);

static NSTextField *panelLabel(NSString *text, CGFloat size, NSFontWeight weight) {
    NSTextField *label = [NSTextField wrappingLabelWithString:text];
    label.font = [NSFont systemFontOfSize:size weight:weight];
    label.alignment = NSTextAlignmentCenter;
    [label.widthAnchor constraintEqualToConstant:RDXDragPanelWidth - 2 * RDXDragPanelInset].active = YES;
    return label;
}

static NSTextField *detailLabel(NSString *text) {
    NSTextField *label = panelLabel(text, 12, NSFontWeightRegular);
    label.textColor = NSColor.secondaryLabelColor;
    return label;
}

@implementation RDXPermissionDragPanel
- (void)createPanel {
    self.panel = [[NSPanel alloc] initWithContentRect:NSMakeRect(0, 0, RDXDragPanelWidth, 260)
        styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskClosable | NSWindowStyleMaskUtilityWindow |
            NSWindowStyleMaskNonactivatingPanel
        backing:NSBackingStoreBuffered defer:NO];
    self.panel.releasedWhenClosed = NO;
    self.panel.hidesOnDeactivate = NO;
    self.panel.floatingPanel = YES;
    self.panel.level = NSFloatingWindowLevel;
    self.panel.becomesKeyOnlyIfNeeded = YES;
    self.panel.collectionBehavior = NSWindowCollectionBehaviorCanJoinAllSpaces |
        NSWindowCollectionBehaviorFullScreenAuxiliary;
    self.panel.animationBehavior = NSWindowAnimationBehaviorNone;
    self.panel.delegate = self;
    self.icon = [[RDXDragIconView alloc] init];
    /* LaunchServices may not have registered the bundle, or may hold stale duplicates, and then gives a generic icon. */
    self.icon.image = NSApp.applicationIconImage ?: [NSWorkspace.sharedWorkspace iconForFile:NSBundle.mainBundle.bundlePath];
    self.icon.imageScaling = NSImageScaleProportionallyUpOrDown;
    [self.icon.widthAnchor constraintEqualToConstant:RDXDragIconSize].active = YES;
    [self.icon.heightAnchor constraintEqualToConstant:RDXDragIconSize].active = YES;
    self.icon.accessibilityRole = NSAccessibilityImageRole;
    self.icon.accessibilityLabel = @"RDX Host. Drag it into the list in System Settings.";
    self.arrow = [[NSImageView alloc] init];
    self.arrow.symbolConfiguration = [NSImageSymbolConfiguration configurationWithPointSize:28 weight:NSFontWeightSemibold];
    self.arrow.contentTintColor = NSColor.controlAccentColor;
    self.arrow.accessibilityElement = NO;
    self.art = [[NSStackView alloc] init];
    self.art.orientation = NSUserInterfaceLayoutOrientationHorizontal;
    self.art.spacing = 12;
    /* The row is only as wide as the icon and arrow, so the stack centres it. */
    [self.art setHuggingPriority:NSLayoutPriorityRequired forOrientation:NSLayoutConstraintOrientationHorizontal];
    /* The arrow has its image before the panel is measured; place turns it toward System Settings. */
    [self pointTowardSettings:NO];
    NSTextField *title = panelLabel(@"Drag RDX Host into the list", 15, NSFontWeightBold);
    NSTextField *turnOn = detailLabel(@"Then switch it on.");
    NSTextField *notListed = detailLabel(@"Not in the list? Quit System Settings and choose Reopen Settings.");
    self.reopenButton = [NSButton buttonWithTitle:@"Reopen Settings" target:self action:@selector(reopen:)];
    self.reopenButton.cell.accessibilityLabel = @"Reopen System Settings";
    NSButton *close = [NSButton buttonWithTitle:@"Close" target:self action:@selector(dismiss:)];
    close.cell.accessibilityLabel = @"Close drag help";
    close.keyEquivalent = @"\033";
    NSStackView *buttons = [NSStackView stackViewWithViews:@[self.reopenButton, close]];
    buttons.orientation = NSUserInterfaceLayoutOrientationHorizontal;
    NSStackView *stack = [NSStackView stackViewWithViews:@[self.art, title, turnOn, notListed, buttons]];
    stack.orientation = NSUserInterfaceLayoutOrientationVertical;
    stack.alignment = NSLayoutAttributeCenterX;
    stack.spacing = 12;
    [stack setCustomSpacing:6 afterView:title];
    [stack setCustomSpacing:4 afterView:turnOn];
    [stack setCustomSpacing:16 afterView:notListed];
    stack.edgeInsets = NSEdgeInsetsMake(RDXDragPanelInset, RDXDragPanelInset, RDXDragPanelInset, RDXDragPanelInset);
    stack.translatesAutoresizingMaskIntoConstraints = NO;
    [self.panel.contentView addSubview:stack];
    [NSLayoutConstraint activateConstraints:@[
        /* A center-aligned stack does not hold its side insets when measured, so its width is fixed instead:
           without this the panel is only as wide as the labels and their text meets the window's edges. */
        [stack.widthAnchor constraintEqualToConstant:RDXDragPanelWidth],
        [stack.leadingAnchor constraintEqualToAnchor:self.panel.contentView.leadingAnchor],
        [stack.trailingAnchor constraintEqualToAnchor:self.panel.contentView.trailingAnchor],
        [stack.topAnchor constraintEqualToAnchor:self.panel.contentView.topAnchor],
        [stack.bottomAnchor constraintEqualToAnchor:self.panel.contentView.bottomAnchor],
    ]];
    [self.panel setContentSize:stack.fittingSize];
}
- (void)showService:(uint32_t)service {
    if (!self.panel) [self createPanel];
    self.service = service;
    self.panel.title = serviceName(service);
    self.isBesideSettings = NO;
    [self place];
    [self.panel orderFrontRegardless];
    [self placeAfter:RDXDragReplaceDelay];
}
- (void)placeAfter:(NSTimeInterval)delay {
    [self.placeTimer invalidate];
    self.placeTimer = [NSTimer scheduledTimerWithTimeInterval:delay target:self selector:@selector(placeTimerFired:)
        userInfo:nil repeats:NO];
}
- (void)placeTimerFired:(NSTimer *)timer {
    (void)timer;
    self.placeTimer = nil;
    [self place];
}
- (void)place {
    NSScreen *main = NSScreen.screens.firstObject;
    if (!self.panel || !main) return;
    CGRect bounds;
    BOOL isFound = settingsWindowBounds(&bounds);
    rdx_drag_rect settings = {0};
    NSScreen *screen = NSScreen.mainScreen ?: main;
    if (isFound) {
        settings = rdx_drag_flip((rdx_drag_rect){bounds.origin.x, bounds.origin.y, bounds.size.width,
            bounds.size.height}, main.frame.size.height);
        screen = screenFor(NSMakeRect(settings.x, settings.y, settings.width, settings.height)) ?: screen;
    }
    rdx_drag_rect frame;
    NSSize size = self.panel.frame.size;
    rdx_drag_placement placement = rdx_drag_place(isFound ? &settings : NULL, dragRect(screen.visibleFrame),
        size.width, size.height, &frame);
    self.isBesideSettings = placement != RDX_DRAG_PLACED_FALLBACK;
    [self pointTowardSettings:placement == RDX_DRAG_PLACED_LEFT];
    [self.panel setFrameOrigin:NSMakePoint(frame.x, frame.y)];
}
/* The arrow points from the icon toward System Settings, which is on the right when the panel stands on its left. */
- (void)pointTowardSettings:(BOOL)isSettingsRight {
    self.arrow.image = [NSImage imageWithSystemSymbolName:isSettingsRight ? @"arrow.right" : @"arrow.left"
        accessibilityDescription:nil];
    /* Arranged views, not gravity areas: moving them with setViews:inGravity: collapsed the row to nothing. */
    for (NSView *view in self.art.arrangedSubviews) [self.art removeView:view];
    for (NSView *view in isSettingsRight ? @[self.icon, self.arrow] : @[self.arrow, self.icon])
        [self.art addArrangedSubview:view];
}
- (void)reopen:(id)sender {
    (void)sender;
    if (self.quitTimer) return;
    self.reopenButton.enabled = NO;
    for (NSRunningApplication *app in runningSettings()) [app terminate];
    self.quitDeadline = [NSDate dateWithTimeIntervalSinceNow:RDXSettingsQuitWait];
    self.quitTimer = [NSTimer scheduledTimerWithTimeInterval:RDXSettingsQuitPoll target:self
        selector:@selector(checkSettingsQuit:) userInfo:nil repeats:YES];
}
- (void)checkSettingsQuit:(NSTimer *)timer {
    (void)timer;
    BOOL isRunning = NO;
    for (NSRunningApplication *app in runningSettings()) isRunning = isRunning || !app.terminated;
    BOOL isLate = self.quitDeadline.timeIntervalSinceNow <= 0;
    if (isRunning && !isLate) return;
    [self.quitTimer invalidate];
    self.quitTimer = nil;
    self.reopenButton.enabled = YES;
    if (isRunning) os_log(rdx_permission_log(), "permission_settings_reopen quit=timed_out");
    NSURL *pane = [NSURL URLWithString:@(rdx_drag_pane_url(self.service))];
    if (![NSWorkspace.sharedWorkspace openURL:pane])
        os_log(rdx_permission_log(), "permission_settings_reopen open=failed");
    self.isBesideSettings = NO;
    [self placeAfter:RDXDragReplaceDelay];
}
- (void)dismiss:(id)sender {
    (void)sender;
    rdx_permission_drag_panel_close();
}
/* Every close, the title bar's included, goes through rdx_permission_drag_panel_close, which keeps the panel alive
   until it has finished. */
- (BOOL)windowShouldClose:(NSWindow *)sender {
    (void)sender;
    rdx_permission_drag_panel_close();
    return NO;
}
- (void)teardown {
    [self.placeTimer invalidate];
    self.placeTimer = nil;
    [self.quitTimer invalidate];
    self.quitTimer = nil;
    self.panel.delegate = nil;
}
@end

/* The panel for a service with System Settings on one side, laid out but never shown or placed: the layout fixture,
   scripts/native/permission_drag_panel_fixture.m, renders its content to check it. */
NSWindow *rdx_permission_drag_panel_preview(uint32_t service, bool isSettingsRight);
NSWindow *rdx_permission_drag_panel_preview(uint32_t service, bool isSettingsRight) {
    RDXPermissionDragPanel *preview = [[RDXPermissionDragPanel alloc] init];
    [preview createPanel];
    preview.service = service;
    preview.panel.title = serviceName(service);
    [preview pointTowardSettings:isSettingsRight];
    [preview teardown];
    return preview.panel;
}

static bool serviceUsable(uint32_t service) {
    return [NSThread isMainThread] && rdx_drag_pane_url((rdx_drag_service)service) != NULL;
}

static void observeSettings(void) {
    if (activationObserver) return;
    activationObserver = [NSWorkspace.sharedWorkspace.notificationCenter
        addObserverForName:NSWorkspaceDidActivateApplicationNotification object:nil queue:NSOperationQueue.mainQueue
        usingBlock:^(NSNotification *notification) {
            NSRunningApplication *app = notification.userInfo[NSWorkspaceApplicationKey];
            if ([app.bundleIdentifier isEqual:RDXSettingsBundle]) settingsActivated();
        }];
}

static void stopObservingIfIdle(void) {
    if (!activationObserver || sharedPanel || armedService != RDX_DRAG_SERVICE_NONE) return;
    [NSWorkspace.sharedWorkspace.notificationCenter removeObserver:activationObserver];
    activationObserver = nil;
}

static void closePanel(void) {
    RDXPermissionDragPanel *panel = sharedPanel;
    if (!panel) return;
    sharedPanel = nil;
    [panel teardown];
    [panel.panel close];
}

/* An armed panel shows; a shown one not yet beside System Settings looks for it again. */
static void settingsActivated(void) {
    uint32_t armed = armedService;
    if (armed != RDX_DRAG_SERVICE_NONE) {
        rdx_permission_drag_panel_show(armed);
    } else if (sharedPanel && !sharedPanel.isBesideSettings) {
        [sharedPanel placeAfter:RDXDragActivationDelay];
    }
}

void rdx_permission_drag_panel_show(uint32_t service) {
    if (!serviceUsable(service)) return;
    armedService = RDX_DRAG_SERVICE_NONE;
    offeredServices[service] = true;
    if (!sharedPanel) sharedPanel = [[RDXPermissionDragPanel alloc] init];
    [sharedPanel showService:service];
    observeSettings();
}

void rdx_permission_drag_panel_arm(uint32_t service) {
    if (!serviceUsable(service)) return;
    armedService = service;
    observeSettings();
}

bool rdx_permission_drag_panel_has_offered(uint32_t service) {
    return service <= RDX_DRAG_SERVICE_ACCESSIBILITY && offeredServices[service];
}

void rdx_permission_drag_panel_refresh(void) {
    if (![NSThread isMainThread]) return;
    if (armedService != RDX_DRAG_SERVICE_NONE && serviceWorks(armedService)) armedService = RDX_DRAG_SERVICE_NONE;
    if (sharedPanel && serviceWorks(sharedPanel.service)) closePanel();
    stopObservingIfIdle();
}

void rdx_permission_drag_panel_close(void) {
    if (![NSThread isMainThread]) return;
    armedService = RDX_DRAG_SERVICE_NONE;
    closePanel();
    stopObservingIfIdle();
}
