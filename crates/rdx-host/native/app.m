#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <CoreGraphics/CoreGraphics.h>
#include <stdint.h>
#import "permission_drag_panel.h"
#import "permission_drag_rules.h"
#import "permission_guide.h"
#import "permission_pane_names.h"
#if !RDX_RELEASE_HOST
#import "capture_probe.h"
#import "input_probe.h"
extern void *rdx_clipboard_setup_start(void);
extern int32_t rdx_clipboard_setup_poll(void *worker);
extern void rdx_clipboard_setup_cancel(void *worker);
#endif

typedef struct {
    uint8_t screen_capture;
    uint8_t accessibility;
    uint8_t recognized_bundle;
    uint8_t event_posting;
} RDXPermissions;

static BOOL recognizedBundle(void) {
    NSBundle *bundle = NSBundle.mainBundle;
    NSArray<NSString *> *identifiers = @[@"dev.panicisreal.rdx.host.adhoc",
        @"dev.panicisreal.rdx.host.development", @"dev.panicisreal.rdx.host.release"];
    NSString *expectedExecutable = [bundle.bundlePath stringByAppendingPathComponent:@"Contents/MacOS/rdx-host"];
    return [bundle.bundlePath.pathExtension isEqualToString:@"app"] &&
        [identifiers containsObject:bundle.bundleIdentifier ?: @""] &&
        [bundle.executablePath isEqualToString:expectedExecutable];
}

static BOOL stableInstallation(void) {
    NSDictionary<NSString *, NSString *> *names = @{
        @"dev.panicisreal.rdx.host.adhoc": @"RDX Host Ad Hoc.app",
        @"dev.panicisreal.rdx.host.development": @"RDX Host Development.app",
        @"dev.panicisreal.rdx.host.release": @"RDX Host.app",
    };
    NSBundle *bundle = NSBundle.mainBundle;
    NSString *name = names[bundle.bundleIdentifier ?: @""];
    if (!recognizedBundle() || name == nil) return NO;
    NSString *expected = [[NSHomeDirectory() stringByAppendingPathComponent:@"Applications"] stringByAppendingPathComponent:name];
    return [bundle.bundlePath isEqualToString:expected] &&
        [bundle.bundlePath.stringByResolvingSymlinksInPath isEqualToString:expected];
}

int32_t rdx_video_installation_allowed(void) { return stableInstallation() ? 1 : 0; }

int32_t rdx_permissions(RDXPermissions *result) {
    if (result == NULL) return 1;
    @autoreleasepool {
        @try {
            *result = (RDXPermissions){CGPreflightScreenCaptureAccess() ? 1 : 0,
                AXIsProcessTrusted() ? 1 : 0, recognizedBundle() ? 1 : 0, CGPreflightPostEventAccess() ? 1 : 0};
            return 0;
        } @catch (NSException *exception) {
            (void)exception;
            return 1;
        }
    }
}

#if !RDX_RELEASE_HOST
static NSString *sessionCapability(void) {
#if RDX_PUBLIC_SESSION
    return @"Use the matching RDX CLI to host or join. These checks do not start a remote session.";
#else
    return @"This build does not include public remote sessions.";
#endif
}
#endif

static int32_t requestPermission(void *context, uint32_t effect) {
    (void)context;
    if (![NSThread isMainThread] || !stableInstallation()) return 1;
    switch (effect) {
        case RDXPermissionRequestScreen: {
            if (!CGPreflightScreenCaptureAccess()) {
                CGRequestScreenCaptureAccess();
                rdx_permission_drag_panel_arm(rdx_drag_service_for_effect(effect));
            }
            return 0;
        }
        case RDXPermissionRequestAccessibility: {
            if (!AXIsProcessTrusted()) {
                NSDictionary *options = @{(__bridge NSString *)kAXTrustedCheckOptionPrompt: @YES};
                AXIsProcessTrustedWithOptions((__bridge CFDictionaryRef)options);
                rdx_permission_drag_panel_arm(rdx_drag_service_for_effect(effect));
            }
            return 0;
        }
        case RDXPermissionRequestEventPosting:
            if (AXIsProcessTrusted() && !CGPreflightPostEventAccess()) CGRequestPostEventAccess();
            return 0;
        default: return 1;
    }
}

static int32_t openPermissionSettings(void *context, uint32_t effect) {
    (void)context;
    if (![NSThread isMainThread] || !stableInstallation()) return 1;
    NSString *target;
    switch (effect) {
        case RDXPermissionOpenScreenSettings:
        case RDXPermissionOpenAccessibilitySettings:
            target = @(rdx_drag_pane_url(rdx_drag_service_for_effect(effect)));
            break;
        case RDXPermissionOpenLocalNetworkSettings:
            target = @"x-apple.systempreferences:com.apple.preference.security?Privacy_LocalNetwork";
            break;
        default: return 1;
    }
    if (![NSWorkspace.sharedWorkspace openURL:[NSURL URLWithString:target]]) return 1;
    rdx_permission_drag_panel_show(rdx_drag_service_for_effect(effect));
    return 0;
}

RDXPermissionAdapters rdx_permission_adapters(void) {
    return (RDXPermissionAdapters){NULL, requestPermission, openPermissionSettings};
}

#if !RDX_RELEASE_HOST
@interface RDXAppDelegate : NSObject <NSApplicationDelegate, NSWindowDelegate>
@property(nonatomic, strong) NSWindow *window;
@property(nonatomic, strong) NSTextField *screenStatus;
@property(nonatomic, strong) NSTextField *accessibilityStatus;
@property(nonatomic, strong) NSTextField *notice;
@property(nonatomic, strong) NSTextField *captureStatus;
@property(nonatomic, strong) NSButton *captureButton;
@property(nonatomic, strong) RDXCaptureProbe *captureProbe;
@property(nonatomic) BOOL captureBlocked;
@property(nonatomic, strong) RDXInputProbe *inputProbe;
@property(nonatomic, strong) NSButton *inputButton;
@property(nonatomic, strong) NSTextField *inputStatus;
@property(nonatomic) BOOL inputBlocked;
@property(nonatomic) BOOL terminationPending;
@property(nonatomic, strong) NSTextField *clipboardStatus;
@property(nonatomic, strong) NSButton *clipboardButton;
@property(nonatomic) BOOL clipboardRequested;
@property(nonatomic, assign) void *clipboardSetup;
@property(nonatomic, strong) NSTimer *clipboardTimer;
@end

static NSTextField *label(NSString *text, CGFloat size, NSColor *color) {
    NSTextField *field = [NSTextField wrappingLabelWithString:text];
    field.font = [NSFont systemFontOfSize:size];
    field.textColor = color;
    return field;
}

@implementation RDXAppDelegate
- (void)applicationDidFinishLaunching:(NSNotification *)notification {
    (void)notification;
    self.window = [[NSWindow alloc] initWithContentRect:NSMakeRect(0, 0, 580, 680)
        styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskClosable | NSWindowStyleMaskMiniaturizable
        backing:NSBackingStoreBuffered defer:NO];
    self.window.title = @"RDX Host";
    self.window.releasedWhenClosed = NO;
    self.window.delegate = self;
    NSView *content = self.window.contentView;
    NSTextField *title = label(@"Your Mac, with your permission.", 24, NSColor.labelColor);
    title.font = [NSFont systemFontOfSize:24 weight:NSFontWeightSemibold];
    title.frame = NSMakeRect(28, 510, 524, 40);
    [content addSubview:title];
    NSTextField *subtitle = label(@"Review access for this RDX Host installation. Requests happen only when you choose a button.", 13, NSColor.secondaryLabelColor);
    subtitle.frame = NSMakeRect(28, 459, 524, 43);
    [content addSubview:subtitle];
    self.screenStatus = [self addPermission:@"Screen Recording" detail:@"Allows an explicit display capture check." y:394 action:@selector(requestScreen:)];
    self.accessibilityStatus = [self addPermission:RDXControlPaneName() detail:@"Allows keyboard and mouse control." y:322 action:@selector(requestAccessibility:)];
    NSTextField *captureHeading = label(@"Capture check", 15, NSColor.labelColor);
    captureHeading.frame = NSMakeRect(28, 265, 376, 23);
    [content addSubview:captureHeading];
    self.captureStatus = label(@"Not attempted. A frame stays in memory and is discarded.", 11, NSColor.secondaryLabelColor);
    self.captureStatus.frame = NSMakeRect(28, 210, 380, 50);
    [content addSubview:self.captureStatus];
    self.captureButton = [NSButton buttonWithTitle:@"Check capture" target:self action:@selector(checkCapture:)];
    self.captureButton.frame = NSMakeRect(421, 239, 131, 32);
    self.captureButton.enabled = stableInstallation();
    [content addSubview:self.captureButton];
    NSTextField *inputHeading = label(@"Keyboard check", 15, NSColor.labelColor);
    inputHeading.frame = NSMakeRect(28, 153, 376, 23);
    [content addSubview:inputHeading];
    self.inputStatus = label(@"Not attempted. Types only in a separate RDX test window.", 11, NSColor.secondaryLabelColor);
    self.inputStatus.frame = NSMakeRect(28, 98, 380, 50);
    [content addSubview:self.inputStatus];
    self.inputButton = [NSButton buttonWithTitle:@"Check keyboard" target:self action:@selector(checkInput:)];
    self.inputButton.frame = NSMakeRect(421, 127, 131, 32);
    self.inputButton.enabled = stableInstallation();
    [content addSubview:self.inputButton];
    for (NSView *view in content.subviews) {
        NSRect frame = view.frame;
        frame.origin.y += 100;
        view.frame = frame;
    }
    self.clipboardStatus = [self addPermission:@"Clipboard" detail:@"Allows explicit clipboard transfers." y:100 action:@selector(requestClipboard:)];
    self.clipboardButton = (NSButton *)content.subviews.lastObject;
    self.clipboardButton.title = @"Allow clipboard";
    self.notice = label(stableInstallation() ? sessionCapability() : [@"Install RDX Host before requesting access or checking capture. " stringByAppendingString:sessionCapability()], 12, NSColor.secondaryLabelColor);
    self.notice.frame = NSMakeRect(28, 24, 404, 53);
    [content addSubview:self.notice];
    NSButton *refresh = [NSButton buttonWithTitle:@"Refresh" target:self action:@selector(refresh:)];
    refresh.frame = NSMakeRect(450, 33, 100, 32);
    [content addSubview:refresh];
    NSMenu *menu = [[NSMenu alloc] initWithTitle:@""];
    NSMenuItem *application = [[NSMenuItem alloc] initWithTitle:@"RDX Host" action:NULL keyEquivalent:@""];
    [menu addItem:application];
    NSMenu *applicationMenu = [[NSMenu alloc] initWithTitle:@"RDX Host"];
    [applicationMenu addItemWithTitle:@"Quit RDX Host" action:@selector(terminate:) keyEquivalent:@"q"];
    application.submenu = applicationMenu;
    NSApp.mainMenu = menu;
    [self refresh:nil];
    [self.window center];
    [self.window makeKeyAndOrderFront:nil];
    [NSApp activateIgnoringOtherApps:YES];
}
- (NSTextField *)addPermission:(NSString *)name detail:(NSString *)detail y:(CGFloat)y action:(SEL)action {
    NSTextField *heading = label(name, 15, NSColor.labelColor);
    heading.font = [NSFont systemFontOfSize:15 weight:NSFontWeightMedium];
    heading.frame = NSMakeRect(28, y + 29, 376, 23);
    [self.window.contentView addSubview:heading];
    NSTextField *description = label(detail, 11, NSColor.secondaryLabelColor);
    description.frame = NSMakeRect(28, y + 9, 376, 20);
    [self.window.contentView addSubview:description];
    NSTextField *status = label(@"", 11, NSColor.secondaryLabelColor);
    status.frame = NSMakeRect(28, y - 10, 376, 20);
    [self.window.contentView addSubview:status];
    NSButton *request = [NSButton buttonWithTitle:@"Request access" target:self action:action];
    request.frame = NSMakeRect(421, y + 12, 131, 32);
    request.enabled = stableInstallation();
    [self.window.contentView addSubview:request];
    return status;
}
- (void)refreshClipboard {
    if (self.clipboardSetup != NULL) return;
    if (@available(macOS 15.4, *)) {
        switch (NSPasteboard.generalPasteboard.accessBehavior) {
            case NSPasteboardAccessBehaviorAlwaysAllow:
                self.clipboardStatus.stringValue = @"Access allowed. Transfers still require a viewer action.";
                self.clipboardButton.enabled = NO;
                break;
            case NSPasteboardAccessBehaviorAlwaysDeny:
                self.clipboardStatus.stringValue = @"Access denied. Review Clipboard access in System Settings.";
                self.clipboardButton.enabled = NO;
                break;
            default:
                self.clipboardStatus.stringValue = self.clipboardRequested
                    ? @"Request made. Review Clipboard access in System Settings, then refresh."
                    : @"Choose Allow clipboard to request access once.";
                self.clipboardButton.enabled = stableInstallation() && !self.clipboardRequested;
                break;
        }
    } else {
        self.clipboardStatus.stringValue = @"This macOS version has no clipboard access preflight.";
        self.clipboardButton.enabled = NO;
    }
}
- (void)requestClipboard:(id)sender {
    (void)sender;
    if (self.clipboardRequested || ![self requireStableInstallation]) return;
    self.clipboardRequested = YES;
    self.clipboardButton.enabled = NO;
    self.clipboardSetup = rdx_clipboard_setup_start();
    if (self.clipboardSetup == NULL) {
        self.clipboardStatus.stringValue = @"Could not start the clipboard access request.";
        return;
    }
    self.clipboardStatus.stringValue = @"Review the clipboard access request. Waiting up to 30 seconds.";
    self.clipboardTimer = [NSTimer scheduledTimerWithTimeInterval:0.05 target:self
        selector:@selector(pollClipboardSetup:) userInfo:nil repeats:YES];
}
- (void)pollClipboardSetup:(NSTimer *)timer {
    (void)timer;
    int32_t result = rdx_clipboard_setup_poll(self.clipboardSetup);
    if (result == 0) return;
    self.clipboardSetup = NULL;
    [self.clipboardTimer invalidate];
    self.clipboardTimer = nil;
    switch (result) {
        case 1: self.clipboardStatus.stringValue = @"Clipboard access allowed."; break;
        case 2: self.clipboardStatus.stringValue = @"Access denied. Review Clipboard access in System Settings."; break;
        case 3: self.clipboardStatus.stringValue = @"Request made. Review Clipboard access in System Settings, then refresh."; break;
        case 4: self.clipboardStatus.stringValue = @"Clipboard request stopped. Review access in System Settings."; break;
        default: self.clipboardStatus.stringValue = @"Could not complete the clipboard access request."; break;
    }
    [self finishTerminationIfReady];
}
- (void)finishTerminationIfReady {
    if (self.terminationPending && self.captureProbe == nil && self.inputProbe == nil && self.clipboardSetup == NULL)
        [NSApp replyToApplicationShouldTerminate:YES];
}
- (void)refresh:(id)sender {
    [self refreshClipboard];
    (void)sender;
    RDXPermissions permissions = {0};
    if (rdx_permissions(&permissions) != 0) {
        self.screenStatus.stringValue = @"Unable to read permission";
        self.accessibilityStatus.stringValue = @"Unable to read permission";
        return;
    }
    self.screenStatus.stringValue = permissions.screen_capture ? @"Permission granted" : @"Permission not granted";
    self.accessibilityStatus.stringValue = permissions.accessibility && permissions.event_posting ? [RDXControlPaneName() stringByAppendingString:@" and event posting granted"] : [RDXControlPaneName() stringByAppendingString:@" or event posting not granted"];
}
- (void)requestScreen:(id)sender {
    (void)sender;
    if (![self requireStableInstallation]) return;
    CGRequestScreenCaptureAccess();
    self.notice.stringValue = [@"If access changes in System Settings, quit and reopen this app. " stringByAppendingString:sessionCapability()];
    [self refresh:nil];
}
- (void)requestAccessibility:(id)sender {
    (void)sender;
    if (![self requireStableInstallation]) return;
    NSDictionary *options = @{(__bridge NSString *)kAXTrustedCheckOptionPrompt: @YES};
    AXIsProcessTrustedWithOptions((__bridge CFDictionaryRef)options);
    self.notice.stringValue = [@"Review RDX Host in System Settings, then refresh. " stringByAppendingString:sessionCapability()];
    [self refresh:nil];
}
- (BOOL)requireStableInstallation {
    if (stableInstallation()) return YES;
    self.notice.stringValue = [@"Install RDX Host before requesting access or checking capture. " stringByAppendingString:sessionCapability()];
    return NO;
}
- (void)checkCapture:(id)sender {
    (void)sender;
    if (self.captureProbe != nil) {
        self.captureButton.enabled = NO;
        self.captureStatus.stringValue = @"Cancelling capture and waiting for cleanup…";
        [self.captureProbe cancel];
        return;
    }
    if (self.captureBlocked || self.inputProbe != nil || self.inputBlocked || ![self requireStableInstallation]) return;
    self.inputButton.enabled = NO;
    if (!CGPreflightScreenCaptureAccess()) {
        self.inputButton.enabled = !self.inputBlocked;
        self.captureStatus.stringValue = @"Capture not attempted. Request Screen Recording access, then quit and reopen this app if needed.";
        return;
    }
    self.captureStatus.stringValue = @"Checking the main display. No frame is saved or transmitted.";
    self.captureButton.title = @"Cancel check";
    self.captureProbe = [[RDXCaptureProbe alloc] init];
    __weak RDXAppDelegate *weakSelf = self;
    [self.captureProbe startWithCompletion:^(RDXCaptureResult result) {
        RDXAppDelegate *owner = weakSelf;
        if (owner == nil) return;
        owner.captureProbe = nil;
        owner.captureBlocked = !result.cleanupConfirmed;
        owner.captureButton.title = @"Check capture";
        owner.captureButton.enabled = result.cleanupConfirmed;
        owner.inputButton.enabled = result.cleanupConfirmed && !owner.inputBlocked;
        if (!result.cleanupConfirmed) {
            owner.captureStatus.stringValue = @"Capture cleanup is unconfirmed. Quit RDX Host before trying again.";
        } else {
            NSString *outcome;
            switch (result.outcome) {
                case RDXCaptureVerified: outcome = @"Capture verified"; break;
                case RDXCaptureUnavailable: outcome = @"Display capture unavailable"; break;
                case RDXCaptureFailed: outcome = @"Capture failed"; break;
                case RDXCaptureTimedOut: outcome = @"Capture timed out"; break;
                case RDXCaptureCancelled: outcome = @"Capture cancelled"; break;
            }
            owner.captureStatus.stringValue = result.outcome == RDXCaptureVerified
                ? [NSString stringWithFormat:@"%@ · %zu × %zu · %.1f s · stopped. Result applies to this check only.", outcome, result.width, result.height, result.elapsed]
                : [NSString stringWithFormat:@"%@ · %.1f s · cleanup complete. Review access and reopen the app if needed.", outcome, result.elapsed];
        }
        [owner refresh:nil];
        [owner finishTerminationIfReady];
    }];
}
- (void)checkInput:(id)sender {
    (void)sender;
    if (self.inputProbe != nil) {
        self.inputButton.enabled = NO;
        self.inputStatus.stringValue = @"Closing the keyboard test…";
        [self.inputProbe cancel];
        return;
    }
    if (self.inputBlocked || self.captureBlocked || self.captureProbe != nil || ![self requireStableInstallation]) return;
    self.captureButton.enabled = NO;
    self.inputButton.title = @"Cancel check";
    self.inputStatus.stringValue = @"Opening a separate keyboard test window…";
    self.inputProbe = [[RDXInputProbe alloc] init];
    __weak RDXAppDelegate *weakSelf = self;
    [self.inputProbe startWithReceived:^{
        weakSelf.inputStatus.stringValue = @"Test received 9 key presses and releases. Choose Done in the test window to finish.";
    } completion:^(RDXInputResult result) {
        RDXAppDelegate *owner = weakSelf;
        if (owner == nil) return;
        owner.inputProbe = nil;
        owner.inputBlocked = !result.cleanupConfirmed;
        owner.inputButton.title = @"Check keyboard";
        owner.inputButton.enabled = result.cleanupConfirmed;
        owner.captureButton.enabled = result.cleanupConfirmed && !owner.captureBlocked;
        NSString *outcome;
        switch (result.outcome) {
            case RDXInputVerified: outcome = @"Keyboard delivery verified in the test app"; break;
            case RDXInputPermissionMissing: outcome = [NSString stringWithFormat:@"Keyboard check needs %@ and event posting access", RDXControlPaneName()]; break;
            case RDXInputFailed: outcome = @"Keyboard check failed"; break;
            case RDXInputCancelled: outcome = @"Keyboard check cancelled"; break;
            case RDXInputTimedOut: outcome = @"Keyboard check timed out"; break;
        }
        owner.inputStatus.stringValue = result.cleanupConfirmed
            ? [NSString stringWithFormat:@"%@ · %.1f s · test process stopped.", outcome, result.elapsed]
            : @"Test cleanup is unconfirmed. Quit RDX Host before retrying.";
        [owner refresh:nil];
        [owner finishTerminationIfReady];
    }];
}
- (BOOL)windowShouldClose:(NSWindow *)sender {
    (void)sender;
    [NSApp terminate:nil];
    return NO;
}
- (NSApplicationTerminateReply)applicationShouldTerminate:(NSApplication *)sender {
    (void)sender;
    if (self.captureProbe == nil && self.inputProbe == nil && self.clipboardSetup == NULL) return NSTerminateNow;
    self.terminationPending = YES;
    self.captureButton.enabled = NO;
    self.inputButton.enabled = NO;
    self.captureStatus.stringValue = @"Stopping checks before quitting…";
    // Defer cancellation because it can finish synchronously before AppKit starts waiting.
    dispatch_async(dispatch_get_main_queue(), ^{
        [self.captureProbe cancel];
        [self.inputProbe cancel];
        rdx_clipboard_setup_cancel(self.clipboardSetup);
    });
    return NSTerminateLater;
}
- (void)applicationDidBecomeActive:(NSNotification *)notification {
    (void)notification;
    [self refresh:nil];
}
- (BOOL)applicationShouldTerminateAfterLastWindowClosed:(NSApplication *)sender {
    (void)sender;
    return YES;
}
@end

#endif

#if RDX_RELEASE_HOST
/* The release host has no window of its own: it runs as a menu-bar agent that the RDX CLI
   starts, and permission setup happens through the permission guide it opens. */
int32_t rdx_run_app(void) {
    return recognizedBundle() ? 3 : 2;
}
#else
int32_t rdx_run_app(void) {
    @autoreleasepool {
        @try {
            if (!recognizedBundle()) return 2;
            [NSApplication sharedApplication];
            [NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];
            __attribute__((objc_precise_lifetime)) RDXAppDelegate *delegate = [[RDXAppDelegate alloc] init];
            NSApp.delegate = delegate;
            [NSApp run];
            return 0;
        } @catch (NSException *exception) {
            (void)exception;
            return 1;
        }
    }
}
#endif
