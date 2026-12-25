#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#include <stdint.h>
#include <stdio.h>

@interface RDXInputApplication : NSApplication
@property(nonatomic, copy) void (^receiveKey)(NSEvent *);
@property(nonatomic) int64_t token;
@end
@implementation RDXInputApplication
- (void)sendEvent:(NSEvent *)event {
    if ((event.type == NSEventTypeKeyDown || event.type == NSEventTypeKeyUp) &&
        event.CGEvent != NULL && CGEventGetIntegerValueField(event.CGEvent, kCGEventSourceUserData) == self.token) {
        if (self.receiveKey) self.receiveKey(event);
        return;
    }
    [super sendEvent:event];
}
@end

@interface RDXInputView : NSView
@end
@implementation RDXInputView
- (BOOL)acceptsFirstResponder { return YES; }
@end

typedef NS_ENUM(NSUInteger, RDXInputPhase) {
    RDXInputAwaitingDown,
    RDXInputAwaitingUp,
    RDXInputReceived,
    RDXInputFailed,
};

@interface RDXInputDelegate : NSObject <NSApplicationDelegate, NSWindowDelegate>
@property(nonatomic) int64_t token;
@property(nonatomic) RDXInputPhase phase;
@property(nonatomic) NSUInteger count;
@property(nonatomic) unsigned short keyCode;
@property(nonatomic) int result;
@property(nonatomic, strong) NSWindow *window;
@property(nonatomic, strong) NSTextField *text;
@property(nonatomic, strong) NSTextField *status;
@end

@implementation RDXInputDelegate
- (void)finish:(int)result {
    self.result = result;
    [NSApp stop:nil];
    [NSApp postEvent:[NSEvent otherEventWithType:NSEventTypeApplicationDefined
        location:NSZeroPoint modifierFlags:0 timestamp:0 windowNumber:0 context:nil
        subtype:0 data1:0 data2:0] atStart:YES];
}
- (void)receive:(NSEvent *)event {
    CGEventRef cgEvent = event.CGEvent;
    if (!cgEvent || CGEventGetIntegerValueField(cgEvent, kCGEventSourceUserData) != self.token) return;
    if (self.phase == RDXInputFailed) return;
    NSString *expected = @"rdx-check";
    BOOL down = event.type == NSEventTypeKeyDown;
    BOOL valid = self.count < expected.length && !event.isARepeat &&
        (event.modifierFlags & NSEventModifierFlagDeviceIndependentFlagsMask) == 0 &&
        (!down || (event.characters.length == 1 &&
        [event.characters characterAtIndex:0] == [expected characterAtIndex:self.count]));
    if (!valid || (down && self.phase != RDXInputAwaitingDown) ||
        (!down && (self.phase != RDXInputAwaitingUp || event.keyCode != self.keyCode))) {
        NSUInteger flags = event.modifierFlags & NSEventModifierFlagDeviceIndependentFlagsMask;
        const char *reason;
        if (self.count >= expected.length) reason = "extra_event";
        else if (event.isARepeat) reason = "repeat";
        else if (flags != 0) reason = "modifiers";
        else if (down && event.characters.length != 1) reason = "character_length";
        else if (down && [event.characters characterAtIndex:0] != [expected characterAtIndex:self.count]) reason = "character_mismatch";
        else if (down) reason = "unexpected_down";
        else if (self.phase != RDXInputAwaitingUp) reason = "unexpected_up";
        else reason = "keycode_mismatch";
        printf("{\"event\":\"failed\",\"reason\":\"%s\",\"down\":%s,\"character_length\":%lu,\"flags\":%lu,\"count\":%lu,\"keycode\":%u}\n",
            reason, down ? "true" : "false", (unsigned long)event.characters.length,
            (unsigned long)flags, (unsigned long)self.count, (unsigned int)event.keyCode);
        fflush(stdout);
        self.phase = RDXInputFailed;
        self.status.stringValue = @"Input check failed. The received sequence did not match.";
        [self finish:1];
        return;
    }
    if (down) {
        self.keyCode = event.keyCode;
        self.phase = RDXInputAwaitingUp;
        self.text.stringValue = [expected substringToIndex:self.count + 1];
        self.status.stringValue = [NSString stringWithFormat:@"Key downs %lu · Key ups %lu", self.count + 1, self.count];
    } else {
        self.count += 1;
        self.phase = self.count == expected.length ? RDXInputReceived : RDXInputAwaitingDown;
        self.status.stringValue = [NSString stringWithFormat:@"Key downs %lu · Key ups %lu", self.count, self.count];
        if (self.phase == RDXInputReceived) {
            puts("{\"event\":\"received\",\"text\":\"rdx-check\",\"downs\":9,\"ups\":9}");
            fflush(stdout);
        }
    }
}
- (void)applicationDidFinishLaunching:(NSNotification *)notification {
    (void)notification;
    self.window = [[NSWindow alloc] initWithContentRect:NSMakeRect(0, 0, 480, 240)
        styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskClosable
        backing:NSBackingStoreBuffered defer:NO];
    self.window.title = @"RDX Input Check";
    self.window.delegate = self;
    self.window.releasedWhenClosed = NO;
    RDXInputView *view = [[RDXInputView alloc] initWithFrame:self.window.contentView.bounds];
    self.window.contentView = view;
    NSTextField *heading = [NSTextField labelWithString:@"Waiting for RDX’s test input"];
    heading.frame = NSMakeRect(24, 190, 432, 24);
    [view addSubview:heading];
    self.text = [NSTextField labelWithString:@""];
    self.text.font = [NSFont monospacedSystemFontOfSize:30 weight:NSFontWeightMedium];
    self.text.frame = NSMakeRect(24, 122, 432, 48);
    [view addSubview:self.text];
    self.status = [NSTextField labelWithString:@"Key downs 0 · Key ups 0"];
    self.status.frame = NSMakeRect(24, 82, 432, 24);
    [view addSubview:self.status];
    NSButton *done = [NSButton buttonWithTitle:@"Done" target:self action:@selector(done:)];
    done.frame = NSMakeRect(356, 24, 100, 32);
    [view addSubview:done];
    __weak RDXInputDelegate *weakSelf = self;
    ((RDXInputApplication *)NSApp).receiveKey = ^(NSEvent *event) { [weakSelf receive:event]; };
    [self.window center];
    [self.window makeKeyAndOrderFront:nil];
    if (![self.window makeFirstResponder:view]) {
        [self finish:1];
        return;
    }
    puts("{\"event\":\"ready\"}");
    fflush(stdout);
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 30 * NSEC_PER_SEC), dispatch_get_main_queue(), ^{
        [weakSelf finish:1];
    });
}
- (void)done:(id)sender {
    (void)sender;
    [self finish:self.phase == RDXInputReceived ? 0 : 1];
}
- (BOOL)windowShouldClose:(NSWindow *)sender {
    (void)sender;
    [self finish:1];
    return YES;
}
- (NSApplicationTerminateReply)applicationShouldTerminate:(NSApplication *)sender {
    (void)sender;
    [self finish:1];
    return NSTerminateCancel;
}
@end

int rdx_input_target_run(int64_t token) {
    @autoreleasepool {
        [RDXInputApplication sharedApplication];
        ((RDXInputApplication *)NSApp).token = token;
        [NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];
        NSMenu *menu = [[NSMenu alloc] initWithTitle:@""];
        NSMenuItem *applicationItem = [[NSMenuItem alloc] initWithTitle:@"" action:nil keyEquivalent:@""];
        NSMenu *applicationMenu = [[NSMenu alloc] initWithTitle:@"RDX Input Check"];
        [applicationMenu addItemWithTitle:@"Quit RDX Input Check" action:@selector(terminate:) keyEquivalent:@"q"];
        applicationItem.submenu = applicationMenu;
        [menu addItem:applicationItem];
        NSApp.mainMenu = menu;
        __attribute__((objc_precise_lifetime)) RDXInputDelegate *delegate = [RDXInputDelegate new];
        delegate.token = token;
        delegate.result = 1;
        NSApp.delegate = delegate;
        [NSApp run];
        return delegate.result;
    }
}
