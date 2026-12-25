#import "viewing_notice.h"
#include <stdatomic.h>
#include <unistd.h>

static _Atomic uint32_t rdxNoticeWindow;

/* Whether `event` was posted by this process: a viewer's input, which RDX Host injects. The
   person at this Mac's own mouse comes from the system. */
static BOOL postedByHost(NSEvent *event) {
    CGEventRef native = event.CGEvent;
    return native && CGEventGetIntegerValueField(native, kCGEventSourceUnixProcessID) == getpid();
}

static BOOL isPointerEvent(NSEvent *event) {
    switch (event.type) {
        case NSEventTypeLeftMouseDown: case NSEventTypeLeftMouseUp:
        case NSEventTypeRightMouseDown: case NSEventTypeRightMouseUp:
        case NSEventTypeOtherMouseDown: case NSEventTypeOtherMouseUp:
        case NSEventTypeMouseMoved: case NSEventTypeLeftMouseDragged:
        case NSEventTypeRightMouseDragged: case NSEventTypeOtherMouseDragged:
        case NSEventTypeScrollWheel: case NSEventTypeMouseEntered: case NSEventTypeMouseExited:
            return YES;
        default:
            return NO;
    }
}

uint32_t rdx_viewing_notice_window_id(void) {
    return atomic_load(&rdxNoticeWindow);
}

static NSString *rdxNoticeTitle;
static NSString *rdxNoticePill;
static NSString *rdxNoticeMinimize;
static NSString *rdxNoticeDisconnect;
static NSString *rdxNoticeDetails[RDX_VIEWING_NOTICE_VIEWERS];
static BOOL rdxNoticeDisconnects[RDX_VIEWING_NOTICE_VIEWERS];
static NSString *rdxNoticeTitleWithMic;
static NSString *rdxNoticePillWithMic;
static NSString *rdxNoticeDetailsWithMic[RDX_VIEWING_NOTICE_VIEWERS];

void rdx_host_app_set_notice_words(const char *title, const char *pill, const char *minimize,
    const char *disconnect, const char *const *details, const uint8_t *disconnects, uint32_t count) {
    if (![NSThread isMainThread] || !title || !pill || !minimize || !disconnect || !details
        || !disconnects || count != RDX_VIEWING_NOTICE_VIEWERS) return;
    NSString *read[RDX_VIEWING_NOTICE_VIEWERS];
    for (uint32_t index = 0; index < count; index++) {
        read[index] = details[index] ? [NSString stringWithUTF8String:details[index]] : nil;
        if (!read[index]) return;
    }
    NSString *t = [NSString stringWithUTF8String:title];
    NSString *p = [NSString stringWithUTF8String:pill];
    NSString *m = [NSString stringWithUTF8String:minimize];
    NSString *d = [NSString stringWithUTF8String:disconnect];
    if (!t || !p || !m || !d) return;
    rdxNoticeTitle = t;
    rdxNoticePill = p;
    rdxNoticeMinimize = m;
    rdxNoticeDisconnect = d;
    for (uint32_t index = 0; index < count; index++) {
        rdxNoticeDetails[index] = read[index];
        rdxNoticeDisconnects[index] = disconnects[index] != 0;
    }
}

void rdx_host_app_set_notice_mic_words(const char *title_with_mic, const char *pill_with_mic,
    const char *const *details_with_mic, uint32_t count) {
    if (![NSThread isMainThread] || !title_with_mic || !pill_with_mic || !details_with_mic
        || count != RDX_VIEWING_NOTICE_VIEWERS) return;
    NSString *read[RDX_VIEWING_NOTICE_VIEWERS];
    for (uint32_t index = 0; index < count; index++) {
        read[index] = details_with_mic[index]
            ? [NSString stringWithUTF8String:details_with_mic[index]] : nil;
        if (!read[index]) return;
    }
    NSString *t = [NSString stringWithUTF8String:title_with_mic];
    NSString *p = [NSString stringWithUTF8String:pill_with_mic];
    if (!t || !p) return;
    rdxNoticeTitleWithMic = t;
    rdxNoticePillWithMic = p;
    for (uint32_t index = 0; index < count; index++) {
        rdxNoticeDetailsWithMic[index] = read[index];
    }
}

/* RDX orange, the one colour the notice carries: the square mark that says the screen is
   viewed (the apps' Grid status mark). */
static NSImage *viewingDot(void) {
    return [NSImage imageWithSize:NSMakeSize(8, 8) flipped:NO drawingHandler:^BOOL(NSRect rect) {
        [[NSColor colorWithSRGBRed:194.0 / 255.0 green:65.0 / 255.0 blue:12.0 / 255.0 alpha:1] setFill];
        NSRectFill(rect);
        return YES;
    }];
}

/* A panel that never takes the person's focus from the app they are in. */
@interface RDXViewingPanel : NSPanel
@end

@implementation RDXViewingPanel
/* A viewer cannot see the notice, so its clicks never press Minimize or Disconnect, even when
   one reaches the panel before the panel lets the pointer through. */
- (void)sendEvent:(NSEvent *)event {
    if (isPointerEvent(event) && postedByHost(event)) return;
    [super sendEvent:event];
}
- (BOOL)canBecomeKeyWindow {
    return NO;
}
- (BOOL)canBecomeMainWindow {
    return NO;
}
@end

@interface RDXViewingNotice ()
@property(nonatomic, copy) void (^disconnect)(void);
@property(nonatomic, strong) RDXViewingPanel *panel;
@property(nonatomic, strong) NSView *full;
@property(nonatomic, strong) NSView *pill;
@property(nonatomic, strong) NSTextField *titleLabel;
@property(nonatomic, strong) NSTextField *detail;
@property(nonatomic, strong) NSButton *pillButton;
@property(nonatomic, strong) NSButton *disconnectButton;
@property(nonatomic) NSInteger viewer;
@property(nonatomic) BOOL micActive;
@property(nonatomic) BOOL built;
@property(nonatomic, strong) id localMonitor;
@property(nonatomic, strong) id globalMonitor;
@property(nonatomic, readwrite) BOOL isMinimized;
@end

static __weak RDXViewingNotice *rdxNotice;

void rdx_viewing_notice_remote_pointer(void) {
    if (![NSThread isMainThread]) return;
    RDXViewingPanel *panel = rdxNotice.panel;
    if (panel && !panel.ignoresMouseEvents) panel.ignoresMouseEvents = YES;
}

@implementation RDXViewingNotice
- (instancetype)initWithDisconnect:(void (^)(void))disconnect {
    if ((self = [super init])) {
        _disconnect = [disconnect copy];
        _viewer = RDXViewingNoticeNone;
        [self makePanel];
        [self followThePersonsMouse];
        rdxNotice = self;
    }
    return self;
}

- (void)dealloc {
    if (_localMonitor) [NSEvent removeMonitor:_localMonitor];
    if (_globalMonitor) [NSEvent removeMonitor:_globalMonitor];
}

/* The person at this Mac moving the mouse makes the notice take clicks again; a viewer's
   pointer made it let them through (rdx_viewing_notice_remote_pointer). */
- (void)followThePersonsMouse {
    NSEventMask moves = NSEventMaskMouseMoved | NSEventMaskLeftMouseDragged |
        NSEventMaskRightMouseDragged | NSEventMaskOtherMouseDragged;
    __weak RDXViewingNotice *weakSelf = self;
    void (^follow)(NSEvent *) = ^(NSEvent *event) {
        RDXViewingPanel *panel = weakSelf.panel;
        if (panel && panel.ignoresMouseEvents && !postedByHost(event)) panel.ignoresMouseEvents = NO;
    };
    self.globalMonitor = [NSEvent addGlobalMonitorForEventsMatchingMask:moves handler:follow];
    self.localMonitor = [NSEvent addLocalMonitorForEventsMatchingMask:moves handler:^NSEvent *(NSEvent *event) {
        follow(event);
        return event;
    }];
}

- (BOOL)isShown {
    return self.panel.isVisible;
}

/* The panel and its window exist from the start, never shown until a viewer comes, so the
   capture that a session starts already knows which window to leave out. */
- (void)makePanel {
    RDXViewingPanel *panel = [[RDXViewingPanel alloc] initWithContentRect:NSMakeRect(0, 0, 400, 60)
        styleMask:NSWindowStyleMaskBorderless | NSWindowStyleMaskNonactivatingPanel
        backing:NSBackingStoreBuffered defer:NO];
    /* Also kept out of the older window-list captures; ScreenCaptureKit is told by number. */
    panel.sharingType = NSWindowSharingNone;
    self.panel = panel;
    if (panel.windowNumber > 0) atomic_store(&rdxNoticeWindow, (uint32_t)panel.windowNumber);
}

- (void)build {
    RDXViewingPanel *panel = self.panel;
    /* floatingPanel sets the floating level, so the status level comes after it. */
    panel.floatingPanel = YES;
    panel.level = NSStatusWindowLevel;
    panel.hidesOnDeactivate = NO;
    panel.becomesKeyOnlyIfNeeded = YES;
    panel.releasedWhenClosed = NO;
    panel.opaque = NO;
    panel.backgroundColor = NSColor.clearColor;
    panel.hasShadow = YES;
    panel.collectionBehavior = NSWindowCollectionBehaviorCanJoinAllSpaces |
        NSWindowCollectionBehaviorFullScreenAuxiliary | NSWindowCollectionBehaviorStationary |
        NSWindowCollectionBehaviorIgnoresCycle;
    panel.accessibilityLabel = rdxNoticeTitle;
    NSVisualEffectView *glass = [[NSVisualEffectView alloc] initWithFrame:panel.contentView.bounds];
    glass.material = NSVisualEffectMaterialHUDWindow;
    glass.blendingMode = NSVisualEffectBlendingModeBehindWindow;
    glass.state = NSVisualEffectStateActive;
    glass.wantsLayer = YES;
    glass.layer.cornerRadius = 12;
    glass.layer.masksToBounds = YES;
    panel.contentView = glass;

    NSImageView *dot = [NSImageView imageViewWithImage:viewingDot()];
    self.titleLabel = [NSTextField labelWithString:rdxNoticeTitle];
    self.titleLabel.font = [NSFont systemFontOfSize:13 weight:NSFontWeightMedium];
    self.detail = [NSTextField labelWithString:@""];
    self.detail.font = [NSFont systemFontOfSize:11];
    self.detail.textColor = NSColor.secondaryLabelColor;
    NSStackView *lines = [NSStackView stackViewWithViews:@[self.titleLabel, self.detail]];
    lines.orientation = NSUserInterfaceLayoutOrientationVertical;
    lines.alignment = NSLayoutAttributeLeading;
    lines.spacing = 2;
    self.disconnectButton = [NSButton buttonWithTitle:rdxNoticeDisconnect target:self action:@selector(disconnectViewer:)];
    self.disconnectButton.controlSize = NSControlSizeSmall;
    NSButton *minimize = [NSButton buttonWithTitle:rdxNoticeMinimize target:self action:@selector(minimize:)];
    minimize.controlSize = NSControlSizeSmall;
    NSStackView *full = [NSStackView stackViewWithViews:@[dot, lines, self.disconnectButton, minimize]];
    full.orientation = NSUserInterfaceLayoutOrientationHorizontal;
    full.alignment = NSLayoutAttributeCenterY;
    full.spacing = 12;
    [full setCustomSpacing:16 afterView:lines];
    [full setCustomSpacing:8 afterView:self.disconnectButton];
    full.edgeInsets = NSEdgeInsetsMake(12, 16, 12, 12);
    self.full = full;

    self.pillButton = [NSButton buttonWithTitle:rdxNoticePill image:viewingDot() target:self action:@selector(expand:)];
    self.pillButton.bordered = NO;
    self.pillButton.imagePosition = NSImageLeading;
    self.pillButton.imageHugsTitle = YES;
    self.pillButton.font = [NSFont systemFontOfSize:11 weight:NSFontWeightMedium];
    self.pillButton.toolTip = rdxNoticeTitle;
    NSStackView *pillStack = [NSStackView stackViewWithViews:@[self.pillButton]];
    pillStack.edgeInsets = NSEdgeInsetsMake(4, 12, 4, 12);
    self.pill = pillStack;
    self.built = YES;
}

- (void)place:(NSView *)content {
    NSView *glass = self.panel.contentView;
    for (NSView *view in glass.subviews.copy) [view removeFromSuperview];
    /* Sized before it is placed, so the panel already has its size when the edges are pinned. */
    NSSize size = content.fittingSize;
    glass.layer.cornerRadius = content == self.pill ? size.height / 2 : 12;
    /* At the top of the screen that holds the menu bar, under the menu bar, centred. */
    NSScreen *screen = NSScreen.screens.firstObject ?: NSScreen.mainScreen;
    NSRect visible = screen.visibleFrame;
    NSRect frame = NSMakeRect(round(NSMidX(visible) - size.width / 2), NSMaxY(visible) - size.height - 8,
        size.width, size.height);
    [self.panel setFrame:frame display:NO];
    content.translatesAutoresizingMaskIntoConstraints = NO;
    [glass addSubview:content];
    [NSLayoutConstraint activateConstraints:@[
        [content.leadingAnchor constraintEqualToAnchor:glass.leadingAnchor],
        [content.trailingAnchor constraintEqualToAnchor:glass.trailingAnchor],
        [content.topAnchor constraintEqualToAnchor:glass.topAnchor],
        [content.bottomAnchor constraintEqualToAnchor:glass.bottomAnchor],
    ]];
    [self.panel display];
}

- (void)layout {
    BOOL useMic = self.micActive && rdxNoticeTitleWithMic && rdxNoticePillWithMic
        && rdxNoticeDetailsWithMic[self.viewer];
    NSString *title = useMic ? rdxNoticeTitleWithMic : rdxNoticeTitle;
    NSString *pill = useMic ? rdxNoticePillWithMic : rdxNoticePill;
    NSString *detail = useMic ? rdxNoticeDetailsWithMic[self.viewer] : rdxNoticeDetails[self.viewer];
    self.panel.accessibilityLabel = title;
    self.pillButton.title = pill;
    self.pillButton.toolTip = title;
    self.titleLabel.stringValue = title;
    self.detail.stringValue = detail;
    if (self.isMinimized) {
        [self place:self.pill];
    } else {
        self.disconnectButton.hidden = !rdxNoticeDisconnects[self.viewer];
        [self place:self.full];
    }
}

- (void)showViewer:(NSInteger)viewer {
    [self showViewer:viewer micActive:NO];
}

- (void)showViewer:(NSInteger)viewer micActive:(BOOL)micActive {
    if (viewer < 0 || viewer >= RDX_VIEWING_NOTICE_VIEWERS || !rdxNoticeTitle) {
        [self close];
        return;
    }
    if (viewer == self.viewer && micActive == self.micActive && self.panel.isVisible) return;
    BOOL opening = self.viewer == RDXViewingNoticeNone;
    self.viewer = viewer;
    self.micActive = micActive;
    if (!self.built) [self build];
    if (opening) self.isMinimized = NO;
    [self layout];
    [self.panel orderFrontRegardless];
}

- (void)close {
    self.viewer = RDXViewingNoticeNone;
    self.micActive = NO;
    self.isMinimized = NO;
    [self.panel orderOut:nil];
}

- (void)minimize:(id)sender {
    (void)sender;
    self.isMinimized = YES;
    [self layout];
}

- (void)expand:(id)sender {
    (void)sender;
    self.isMinimized = NO;
    [self layout];
}

- (void)disconnectViewer:(id)sender {
    (void)sender;
    if (self.viewer != RDXViewingNoticeNone && rdxNoticeDisconnects[self.viewer] && self.disconnect) self.disconnect();
}
@end
