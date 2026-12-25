#import "permission_guide.h"
#import "permission_drag_panel.h"
#import "permission_pane_names.h"

@interface RDXPermissionGuide ()
@property(nonatomic) void *context;
@property(nonatomic) rdx_permission_action action;
@property(nonatomic) RDXPermissionAdapters adapters;
@property(nonatomic) RDXPermissionView view;
@property(nonatomic, readwrite) BOOL requestInFlight;
@property(nonatomic, readwrite, strong) NSWindow *window;
@property(nonatomic, readwrite, strong) NSButton *screenButton;
@property(nonatomic, readwrite, strong) NSButton *controlButton;
@property(nonatomic, readwrite, strong) NSButton *localNetworkButton;
@property(nonatomic, readwrite, strong) NSButton *dismissButton;
@property(nonatomic, readwrite, strong) NSButton *refreshButton;
@property(nonatomic, readwrite, strong) NSButton *restartButton;
@property(nonatomic, readwrite, strong) NSTextField *notice;
@property(nonatomic, readwrite, strong) NSTextField *localNetworkStatus;
@property(nonatomic, strong) NSTextField *heading;
@property(nonatomic, strong) NSTextField *screenStatus;
@property(nonatomic, strong) NSTextField *controlStatus;
@property(nonatomic) uint64_t shownPresentation;
@end

static NSTextField *guideLabel(NSString *text, CGFloat size, NSRect frame) {
    NSTextField *label = [NSTextField wrappingLabelWithString:text];
    label.font = [NSFont systemFontOfSize:size];
    label.frame = frame;
    return label;
}

/* The permissions a restart is for, as the restart words name them; "access" when the host named none. */
static NSString *restartSubject(uint32_t restartFor) {
    BOOL isScreen = (restartFor & RDXPermissionRestartForScreen) != 0;
    BOOL isControl =
        (restartFor & (RDXPermissionRestartForAccessibility | RDXPermissionRestartForEventPosting)) != 0;
    if (isScreen && isControl) return [@"Screen Recording and " stringByAppendingString:RDXControlPaneName()];
    if (isScreen) return @"Screen Recording";
    return isControl ? RDXControlPaneName() : @"access";
}

/* Accessibility switched on while RDX ran is known to be on, and macOS applies it to event posting once RDX
   relaunches. Event posting asked for may or may not have been switched on since. With Screen Recording the words
   are Screen Recording's, which the restart may still need, and add what the restart does for Accessibility. The
   pane is named as this macOS names it (RDXControlPaneName). */
static NSString *restartOfferedNotice(uint32_t restartFor) {
    NSString *pane = RDXControlPaneName();
    if (restartFor == RDXPermissionRestartForAccessibility) {
        return [NSString stringWithFormat:@"%@ is allowed. Restart RDX to apply it to keyboard and mouse control and continue setup.", pane];
    }
    if (restartFor == RDXPermissionRestartForEventPosting) {
        return [NSString stringWithFormat:@"If %@ is already on in System Settings, restart RDX to finish setup.", pane];
    }
    NSString *notice = @"If you enabled Screen Recording in System Settings, restart RDX to check access and continue setup.";
    if (restartFor & RDXPermissionRestartForAccessibility) {
        return [notice stringByAppendingFormat:@" The restart also applies %@.", pane];
    }
    if (restartFor & RDXPermissionRestartForEventPosting) {
        return [notice stringByAppendingFormat:@" The restart also checks %@ again.", pane];
    }
    return notice;
}

static NSString *restartRequiredNotice(uint32_t restartFor) {
    NSString *pane = RDXControlPaneName();
    NSString *last = @"Another guided restart is unavailable for this setup attempt.";
    if (restartFor == RDXPermissionRestartForAccessibility) {
        return [NSString stringWithFormat:@"%@ is allowed. Quit and reopen RDX manually to apply it to keyboard and mouse control. %@", pane, last];
    }
    if (restartFor == RDXPermissionRestartForEventPosting) {
        return [NSString stringWithFormat:@"%@ is still unavailable. If it is already on in System Settings, quit and reopen RDX manually. %@", pane, last];
    }
    NSString *reopen = (restartFor & RDXPermissionRestartForAccessibility)
        ? [NSString stringWithFormat:@"quit and reopen RDX manually, which also applies %@.", pane]
        : (restartFor & RDXPermissionRestartForEventPosting)
            ? [NSString stringWithFormat:@"quit and reopen RDX manually, which also checks %@ again.", pane]
            : @"quit and reopen RDX manually.";
    return [NSString stringWithFormat:@"Screen Recording is still unavailable. Review RDX Host in System Settings. If access is enabled, %@ %@",
        reopen, last];
}

@implementation RDXPermissionGuide
- (instancetype)initWithContext:(void *)context action:(rdx_permission_action)action
    adapters:(RDXPermissionAdapters)adapters {
    self = [super init];
    if (self) {
        _context = context;
        _action = action;
        _adapters = adapters;
    }
    return self;
}
- (void)createWindow {
    self.window = [[NSWindow alloc] initWithContentRect:NSMakeRect(0, 0, 540, 490)
        styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskClosable | NSWindowStyleMaskResizable
        backing:NSBackingStoreBuffered defer:NO];
    self.window.title = @"RDX Host";
    self.window.releasedWhenClosed = NO;
    self.window.animationBehavior = NSWindowAnimationBehaviorNone;
    self.window.delegate = self;
    self.window.contentMinSize = NSMakeSize(500, 490);
    NSTextField *title = guideLabel(@"Allow access to this Mac", 23, NSZeroRect);
    self.heading = title;
    title.font = [NSFont systemFontOfSize:23 weight:NSFontWeightSemibold];
    NSTextField *subtitle = guideLabel(@"Choose each permission to share and control this Mac.", 13, NSZeroRect);
    self.screenButton = [NSButton buttonWithTitle:@"Allow" target:self action:@selector(screen:)];
    self.controlButton = [NSButton buttonWithTitle:@"Allow" target:self action:@selector(control:)];
    self.screenStatus = guideLabel(@"", 12, NSZeroRect);
    self.controlStatus = guideLabel(@"", 12, NSZeroRect);
    NSStackView *screen = [self row:@"Screen Recording" detail:@"Shares your screen with the connected viewer."
        status:self.screenStatus button:self.screenButton];
    NSStackView *control = [self row:RDXControlPaneName() detail:@"Allows keyboard and mouse control."
        status:self.controlStatus button:self.controlButton];
    self.localNetworkButton = [NSButton buttonWithTitle:@"Open Local Network Settings" target:self action:@selector(localNetwork:)];
    self.localNetworkStatus = guideLabel(@"", 12, NSZeroRect);
    NSStackView *localNetwork = [self row:@"Local Network" detail:@"Lets computers on this network find this Mac. Not needed over Tailscale."
        status:self.localNetworkStatus button:self.localNetworkButton];
    self.notice = guideLabel(@"Desktop connections wait for both permissions.", 12, NSZeroRect);
    self.notice.textColor = NSColor.secondaryLabelColor;
    self.dismissButton = [NSButton buttonWithTitle:@"Cancel hosting" target:self action:@selector(dismiss:)];
    self.dismissButton.keyEquivalent = @"\033";
    self.refreshButton = [NSButton buttonWithTitle:@"Check again" target:self action:@selector(refresh:)];
    self.restartButton = [NSButton buttonWithTitle:@"Restart RDX and continue" target:self action:@selector(restart:)];
    NSView *spacer = [[NSView alloc] init];
    NSStackView *buttons = [NSStackView stackViewWithViews:@[self.refreshButton, spacer, self.dismissButton]];
    buttons.orientation = NSUserInterfaceLayoutOrientationHorizontal;
    buttons.distribution = NSStackViewDistributionFill;
    NSStackView *stack = [NSStackView stackViewWithViews:@[title, subtitle, screen, control, localNetwork, self.notice, self.restartButton, buttons]];
    stack.orientation = NSUserInterfaceLayoutOrientationVertical;
    stack.alignment = NSLayoutAttributeLeading;
    stack.spacing = 16;
    stack.translatesAutoresizingMaskIntoConstraints = NO;
    [self.window.contentView addSubview:stack];
    [NSLayoutConstraint activateConstraints:@[
        [stack.leadingAnchor constraintEqualToAnchor:self.window.contentView.leadingAnchor constant:24],
        [stack.trailingAnchor constraintEqualToAnchor:self.window.contentView.trailingAnchor constant:-24],
        [stack.topAnchor constraintEqualToAnchor:self.window.contentView.topAnchor constant:24],
        [stack.bottomAnchor constraintLessThanOrEqualToAnchor:self.window.contentView.bottomAnchor constant:-24],
        [screen.widthAnchor constraintEqualToAnchor:stack.widthAnchor],
        [control.widthAnchor constraintEqualToAnchor:stack.widthAnchor],
        [localNetwork.widthAnchor constraintEqualToAnchor:stack.widthAnchor],
        [self.notice.widthAnchor constraintEqualToAnchor:stack.widthAnchor],
        [buttons.widthAnchor constraintEqualToAnchor:stack.widthAnchor],
    ]];
    self.screenButton.nextKeyView = self.controlButton;
    self.controlButton.nextKeyView = self.localNetworkButton;
    self.localNetworkButton.nextKeyView = self.restartButton;
    self.restartButton.nextKeyView = self.refreshButton;
    self.refreshButton.nextKeyView = self.dismissButton;
    self.dismissButton.nextKeyView = self.screenButton;
    [self.window center];
}
- (NSStackView *)row:(NSString *)title detail:(NSString *)detail status:(NSTextField *)status button:(NSButton *)button {
    NSTextField *heading = guideLabel(title, 15, NSZeroRect);
    heading.font = [NSFont systemFontOfSize:15 weight:NSFontWeightMedium];
    NSTextField *description = guideLabel(detail, 12, NSZeroRect);
    status.textColor = NSColor.secondaryLabelColor;
    NSStackView *labels = [NSStackView stackViewWithViews:@[heading, description, status]];
    labels.orientation = NSUserInterfaceLayoutOrientationVertical;
    labels.alignment = NSLayoutAttributeLeading;
    labels.spacing = 4;
    NSStackView *row = [NSStackView stackViewWithViews:@[labels, button]];
    row.orientation = NSUserInterfaceLayoutOrientationHorizontal;
    row.distribution = NSStackViewDistributionFill;
    row.spacing = 16;
    [labels setContentHuggingPriority:NSLayoutPriorityDefaultLow forOrientation:NSLayoutConstraintOrientationHorizontal];
    [button.widthAnchor constraintEqualToConstant:146].active = YES;
    [button setContentHuggingPriority:NSLayoutPriorityRequired forOrientation:NSLayoutConstraintOrientationHorizontal];
    [description.widthAnchor constraintEqualToAnchor:labels.widthAnchor].active = YES;
    return row;
}
- (void)applyRow:(RDXPermissionRow)row status:(NSTextField *)status button:(NSButton *)button {
    switch (row.status) {
        case RDXPermissionAllowed: status.stringValue = @"Allowed"; break;
        case RDXPermissionMissing: status.stringValue = @"Permission needed"; break;
        default: status.stringValue = @"Unable to check access"; break;
    }
    switch (row.action) {
        case RDXPermissionAllow: button.title = @"Allow"; break;
        case RDXPermissionSettings: button.title = @"Open Settings"; break;
        case RDXPermissionCheck: button.title = @"Check again"; break;
        default: button.title = @"Allowed"; break;
    }
    button.enabled = row.action != RDXPermissionNoAction && !self.view.disabled && !self.requestInFlight;
}
/* Local Network access gates nothing: the row only says how it stands, and its button opens
   System Settings at Local Network, where the person decides. */
- (void)applyLocalNetworkRow:(RDXPermissionRow)row {
    switch (row.status) {
        case RDXPermissionAllowed: self.localNetworkStatus.stringValue = @"Allowed"; break;
        case RDXPermissionMissing: self.localNetworkStatus.stringValue = @"Off in System Settings"; break;
        case RDXPermissionUnanswered: self.localNetworkStatus.stringValue = @"Not answered yet"; break;
        default: self.localNetworkStatus.stringValue = @"Not known yet"; break;
    }
    BOOL isOffered = row.action == RDXPermissionSettings;
    self.localNetworkButton.title = isOffered ? @"Open Local Network Settings" : @"Allowed";
    self.localNetworkButton.enabled = isOffered && !self.view.disabled && !self.requestInFlight;
    self.localNetworkButton.cell.accessibilityLabel = isOffered ? @"Open Local Network Settings" : @"Allowed Local Network";
}
- (void)applyView:(RDXPermissionView)view {
    uint32_t previousPhase = self.view.phase;
    self.view = view;
    if (view.visible && !self.window) [self createWindow];
    /* The drag panel goes with the guide, and once the permission it helps with works. */
    if (view.visible) rdx_permission_drag_panel_refresh(); else rdx_permission_drag_panel_close();
    if (!self.window) return;
    [self applyRow:view.screen status:self.screenStatus button:self.screenButton];
    [self applyRow:view.control status:self.controlStatus button:self.controlButton];
    [self applyLocalNetworkRow:view.local_network];
    self.screenButton.cell.accessibilityLabel = [NSString stringWithFormat:@"%@ Screen Recording", self.screenButton.title];
    self.controlButton.cell.accessibilityLabel = [NSString stringWithFormat:@"%@ %@", self.controlButton.title, RDXControlPaneName()];
    BOOL preparingRestart = view.phase == RDXPermissionRestartPreparing;
    self.dismissButton.title = view.native_lifetime && !preparingRestart ? @"Set up later" : @"Cancel hosting";
    self.dismissButton.enabled = !view.disabled || preparingRestart;
    self.refreshButton.enabled = !view.disabled && !self.requestInFlight;
    self.restartButton.hidden = view.phase != RDXPermissionRestartOffered;
    self.restartButton.enabled = !self.restartButton.hidden && !view.disabled && !self.requestInFlight;
    self.restartButton.cell.accessibilityLabel = @"Restart RDX and continue";
    self.heading.stringValue = view.phase == RDXPermissionCleanupUncertain
        ? @"Host cleanup needs attention" : @"Allow access to this Mac";
    if (view.phase == RDXPermissionCleanupUncertain) {
        self.notice.stringValue = @"Cleanup is not confirmed. Keep RDX Host open and check host status in the terminal. Permission actions are unavailable.";
    } else if (preparingRestart) {
        self.notice.stringValue = @"RDX is preparing to restart. You can cancel hosting while it prepares.";
    } else if (view.phase == RDXPermissionRestarting) {
        self.notice.stringValue = [NSString stringWithFormat:@"RDX is restarting to check %@ again. Permission actions are unavailable.",
            restartSubject(view.restart_for)];
    } else if (view.phase == RDXPermissionRestartFailed) {
        self.notice.stringValue = [NSString stringWithFormat:@"RDX could not prepare a restart. Review %@ in System Settings, then quit and reopen RDX manually.",
            restartSubject(view.restart_for)];
    } else if (view.phase == RDXPermissionRestartRequired) {
        self.notice.stringValue = restartRequiredNotice(view.restart_for);
    } else if (view.phase == RDXPermissionRestartOffered) {
        self.notice.stringValue = restartOfferedNotice(view.restart_for);
    } else if (view.disabled) {
        self.notice.stringValue = @"Hosting is stopping. Permission actions are unavailable.";
    } else if (previousPhase != RDXPermissionActive) {
        self.notice.stringValue = @"Desktop connections wait for both permissions.";
    }
    if (!view.visible) {
        [self.window orderOut:nil];
    } else if (view.presentation != self.shownPresentation) {
        self.shownPresentation = view.presentation;
        NSButton *first = self.screenButton.enabled ? self.screenButton
            : self.controlButton.enabled ? self.controlButton : self.refreshButton;
        self.window.initialFirstResponder = first;
        [self.window makeFirstResponder:first];
        [self.window makeKeyAndOrderFront:nil];
        [NSApp activateIgnoringOtherApps:YES];
    }
}
- (void)performAction:(uint32_t)action {
    if (self.requestInFlight && action != RDXPermissionDismiss) return;
    if (!self.action) return;
    RDXPermissionView view = {0};
    // The Rust callback returns before an adapter can enter a nested AppKit run loop.
    uint32_t effect = self.action(self.context, action, &view);
    if (effect != RDXPermissionNoEffect) self.requestInFlight = YES;
    [self applyView:view];
    if (effect == RDXPermissionNoEffect) return;
    if (self.view.disabled) {
        self.requestInFlight = NO;
        return;
    }
    int32_t result = 1;
    @try {
        if (effect >= RDXPermissionRequestScreen && effect <= RDXPermissionRequestEventPosting) {
            if (self.adapters.request) result = self.adapters.request(self.adapters.context, effect);
        } else if (self.adapters.open_settings) {
            result = self.adapters.open_settings(self.adapters.context, effect);
        }
    } @catch (NSException *exception) {
        (void)exception;
    } @finally {
        self.requestInFlight = NO;
    }
    if (!self.view.disabled) {
        self.notice.stringValue = result != 0 ? @"Could not open the access request or System Settings. Try again in System Settings."
            : effect >= RDXPermissionOpenScreenSettings
                ? @"Review RDX Host in Privacy & Security, then return here."
                : @"Review the macOS request. Desktop connections wait for both permissions.";
    }
    [self performAction:RDXPermissionRefresh];
}
- (void)refresh:(id)sender { (void)sender; [self performAction:RDXPermissionRefresh]; }
- (void)screen:(id)sender { (void)sender; [self performAction:RDXPermissionScreen]; }
- (void)control:(id)sender { (void)sender; [self performAction:RDXPermissionControl]; }
- (void)restart:(id)sender { (void)sender; [self performAction:RDXPermissionRestart]; }
- (void)localNetwork:(id)sender { (void)sender; [self performAction:RDXPermissionLocalNetwork]; }
- (void)dismiss:(id)sender { (void)sender; [self performAction:RDXPermissionDismiss]; }
- (BOOL)windowShouldClose:(NSWindow *)sender {
    (void)sender;
    [self performAction:RDXPermissionDismiss];
    return NO;
}
- (void)close {
    if (self.requestInFlight) return;
    rdx_permission_drag_panel_close();
    self.window.delegate = nil;
    [self.window close];
    self.window = nil;
    self.screenButton = nil;
    self.controlButton = nil;
    self.localNetworkButton = nil;
    self.localNetworkStatus = nil;
    self.refreshButton = nil;
    self.restartButton = nil;
    self.dismissButton = nil;
    self.screenStatus = nil;
    self.controlStatus = nil;
    self.notice = nil;
    self.heading = nil;
}
@end
