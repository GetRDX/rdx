#import "input_probe.h"
#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <CoreGraphics/CoreGraphics.h>
#import <Security/Security.h>
#include <fcntl.h>
#include <errno.h>
#include <unistd.h>

typedef NS_ENUM(NSInteger, RDXInputPhase) {
    RDXInputIdle, RDXInputAwaitingReady, RDXInputAwaitingReceipt,
    RDXInputAwaitingClose, RDXInputStopping, RDXInputCleanupPending, RDXInputFinished,
};

static NSTimer *inputPollingTimer(id target, SEL selector) {
    NSTimer *timer = [NSTimer timerWithTimeInterval:0.05 target:target selector:selector userInfo:nil repeats:YES];
    [NSRunLoop.mainRunLoop addTimer:timer forMode:NSRunLoopCommonModes];
    [NSRunLoop.mainRunLoop addTimer:timer forMode:NSModalPanelRunLoopMode];
    return timer;
}

@interface RDXInputProbe ()
@property(nonatomic) RDXInputPhase phase;
@property(nonatomic, strong) NSTask *task;
@property(nonatomic, strong) NSPipe *pipe;
@property(nonatomic, strong) NSTimer *timer;
@property(nonatomic, strong) NSMutableData *buffer;
@property(nonatomic, strong) NSArray *events;
@property(nonatomic, copy) void (^received)(void);
@property(nonatomic, copy) void (^completion)(RDXInputResult);
@property(nonatomic) NSTimeInterval started;
@property(nonatomic) NSTimeInterval stopDeadline;
@property(nonatomic) NSUInteger bytesRead;
@property(nonatomic) RDXInputOutcome outcome;
@end

@implementation RDXInputProbe
- (void)startWithReceived:(void (^)(void))received completion:(void (^)(RDXInputResult))completion {
    if (self.phase != RDXInputIdle) return;
    self.started = NSProcessInfo.processInfo.systemUptime;
    self.received = received;
    self.completion = completion;
    self.outcome = RDXInputFailed;
    if (!AXIsProcessTrusted() || !CGPreflightPostEventAccess()) {
        self.outcome = RDXInputPermissionMissing;
        [self finish:YES];
        return;
    }
    NSString *path = [NSBundle.mainBundle.bundlePath stringByAppendingPathComponent:@"Contents/Helpers/RDX Input Target.app/Contents/MacOS/rdx-input-target"];
    if (![path isEqualToString:path.stringByResolvingSymlinksInPath] ||
        ![NSFileManager.defaultManager isExecutableFileAtPath:path]) {
        [self finish:YES];
        return;
    }
    NSBundle *bundle = [NSBundle bundleWithPath:path.stringByDeletingLastPathComponent.stringByDeletingLastPathComponent.stringByDeletingLastPathComponent];
    SecStaticCodeRef code = NULL;
    NSURL *bundleURL = bundle.bundleURL;
    BOOL valid = [bundle.bundleIdentifier isEqualToString:@"dev.panicisreal.rdx.input-target"] &&
        [[bundle objectForInfoDictionaryKey:@"CFBundleExecutable"] isEqualToString:@"rdx-input-target"] &&
        bundleURL != nil && SecStaticCodeCreateWithPath((__bridge CFURLRef)bundleURL, kSecCSDefaultFlags, &code) == errSecSuccess &&
        SecStaticCodeCheckValidity(code, kSecCSStrictValidate, NULL) == errSecSuccess;
    if (code != NULL) CFRelease(code);
    if (!valid) { [self finish:YES]; return; }
    uint64_t random;
    arc4random_buf(&random, sizeof(random));
    int64_t token = (int64_t)(random & INT64_MAX);
    if (token == 0) token = 1;
    NSMutableArray *events = [NSMutableArray array];
    NSString *text = @"rdx-check";
    CGEventSourceRef source = CGEventSourceCreate(kCGEventSourceStatePrivate);
    if (source == NULL) { [self finish:YES]; return; }
    for (NSUInteger index = 0; index < text.length; index++) {
        UniChar character = [text characterAtIndex:index];
        for (NSUInteger up = 0; up < 2; up++) {
            CGEventRef event = CGEventCreateKeyboardEvent(source, 0, up == 0);
            if (event == NULL) { CFRelease(source); [self finish:YES]; return; }
            CGEventSetFlags(event, 0);
            CGEventKeyboardSetUnicodeString(event, 1, &character);
            CGEventSetIntegerValueField(event, kCGEventSourceUserData, token);
            [events addObject:CFBridgingRelease(event)];
        }
    }
    CFRelease(source);
    self.events = events;
    self.buffer = [NSMutableData data];
    self.pipe = [NSPipe pipe];
    self.task = [[NSTask alloc] init];
    self.task.executableURL = [NSURL fileURLWithPath:path];
    self.task.arguments = @[@"--token", [NSString stringWithFormat:@"%lld", (long long)token]];
    self.task.standardOutput = self.pipe;
    self.task.standardError = NSFileHandle.fileHandleWithNullDevice;
    self.task.standardInput = NSFileHandle.fileHandleWithNullDevice;
    int descriptor = self.pipe.fileHandleForReading.fileDescriptor;
    int flags = fcntl(descriptor, F_GETFL);
    if (flags < 0 || fcntl(descriptor, F_SETFL, flags | O_NONBLOCK) < 0) {
        [self finish:YES]; return;
    }
    NSError *error;
    if (![self.task launchAndReturnError:&error]) { [self finish:YES]; return; }
    [self.pipe.fileHandleForWriting closeFile];
    self.phase = RDXInputAwaitingReady;
    self.timer = inputPollingTimer(self, @selector(tick:));
}
- (void)consumeLine:(NSData *)line {
    id message = [NSJSONSerialization JSONObjectWithData:line options:0 error:nil];
    if (![message isKindOfClass:NSDictionary.class]) { [self stop:RDXInputFailed]; return; }
    if (self.phase == RDXInputAwaitingReady && [message isEqual:@{@"event": @"ready"}]) {
        if (!self.task.running || !AXIsProcessTrusted() || !CGPreflightPostEventAccess()) {
            [self stop:RDXInputFailed]; return;
        }
        self.phase = RDXInputAwaitingReceipt;
        // Post prebuilt pairs in one main-thread turn, so cancellation cannot split a pair.
        for (NSUInteger index = 0; index < self.events.count; index += 2) {
            if (!self.task.running) { [self stop:RDXInputFailed]; return; }
            pid_t target = self.task.processIdentifier;
            CGEventPostToPid(target, (__bridge CGEventRef)self.events[index]);
            CGEventPostToPid(target, (__bridge CGEventRef)self.events[index + 1]);
        }
        self.events = nil;
    } else if (self.phase == RDXInputAwaitingReceipt &&
        [message isEqual:@{@"event": @"received", @"text": @"rdx-check", @"downs": @9, @"ups": @9}]) {
        self.phase = RDXInputAwaitingClose;
        if (self.received) self.received();
    } else {
        [self stop:RDXInputFailed];
    }
}
- (void)tick:(NSTimer *)timer {
    (void)timer;
    if (self.phase == RDXInputFinished) return;
    if (self.phase == RDXInputCleanupPending) {
        if (!self.task.running) [self finish:YES];
        return;
    }
    uint8_t bytes[1024];
    ssize_t count;
    while ((count = read(self.pipe.fileHandleForReading.fileDescriptor, bytes, sizeof(bytes))) > 0) {
        self.bytesRead += (NSUInteger)count;
        if (self.bytesRead > 8192) { [self stop:RDXInputFailed]; break; }
        [self.buffer appendBytes:bytes length:(NSUInteger)count];
        while (self.buffer.length > 0) {
            const uint8_t *start = self.buffer.bytes;
            const uint8_t *newline = memchr(start, '\n', self.buffer.length);
            if (newline == NULL) break;
            NSUInteger length = (NSUInteger)(newline - start);
            NSData *line = [self.buffer subdataWithRange:NSMakeRange(0, length)];
            [self.buffer replaceBytesInRange:NSMakeRange(0, length + 1) withBytes:NULL length:0];
            if (self.phase != RDXInputStopping) [self consumeLine:line];
        }
    }
    if (count < 0 && errno != EAGAIN && errno != EWOULDBLOCK && errno != EINTR) [self stop:RDXInputFailed];
    if (!self.task.running) {
        if (self.phase != RDXInputStopping) {
            self.outcome = self.phase == RDXInputAwaitingClose && self.buffer.length == 0 &&
                self.task.terminationReason == NSTaskTerminationReasonExit && self.task.terminationStatus == 0
                ? RDXInputVerified : RDXInputFailed;
        }
        [self finish:YES];
        return;
    }
    NSTimeInterval now = NSProcessInfo.processInfo.systemUptime;
    if (self.phase == RDXInputStopping && now >= self.stopDeadline) [self finish:NO];
    else if (self.phase != RDXInputStopping && now - self.started >= 30) [self stop:RDXInputTimedOut];
}
- (void)stop:(RDXInputOutcome)outcome {
    if (self.phase == RDXInputStopping || self.phase == RDXInputCleanupPending || self.phase == RDXInputFinished) return;
    self.outcome = outcome;
    self.phase = RDXInputStopping;
    self.stopDeadline = NSProcessInfo.processInfo.systemUptime + 5;
    if (self.task.running) [self.task terminate];
}
- (void)cancel { [self stop:RDXInputCancelled]; }
- (void)finish:(BOOL)cleanup {
    if (self.phase == RDXInputFinished) return;
    self.phase = cleanup ? RDXInputFinished : RDXInputCleanupPending;
    if (cleanup) {
        [self.timer invalidate];
        self.timer = nil;
        [self.pipe.fileHandleForReading closeFile];
        [self.pipe.fileHandleForWriting closeFile];
        self.pipe = nil;
        self.task = nil;
    }
    self.events = nil;
    void (^completion)(RDXInputResult) = self.completion;
    self.completion = nil;
    self.received = nil;
    if (completion) completion((RDXInputResult){self.outcome, cleanup, NSProcessInfo.processInfo.systemUptime - self.started});
}
@end
