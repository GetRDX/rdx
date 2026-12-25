#import <AppKit/AppKit.h>
#import "../../crates/rdx-host/native/capture_probe.m"
#include <assert.h>
#include <stdio.h>
#include <unistd.h>
@interface ProbeDelegate : NSObject <NSApplicationDelegate>
@property(nonatomic, strong) RDXCaptureProbe *probe;
@property(nonatomic) BOOL completed;
@end
@implementation ProbeDelegate
- (void)applicationDidFinishLaunching:(NSNotification *)note {
    (void)note;
    [NSTimer scheduledTimerWithTimeInterval:0.05 repeats:NO block:^(NSTimer *timer) { (void)timer; [NSApp terminate:nil]; }];
}
- (NSApplicationTerminateReply)applicationShouldTerminate:(NSApplication *)sender {
    (void)sender;
    puts("should_terminate_later"); fflush(stdout);
    self.probe = [RDXCaptureProbe new];
    self.probe.phase = RDXCaptureStarting;
    self.probe.startedAt = NSProcessInfo.processInfo.systemUptime;
    __weak ProbeDelegate *weakSelf = self;
    self.probe.completion = ^(RDXCaptureResult result) {
        assert(!result.cleanupConfirmed);
        assert(result.outcome == RDXCaptureFailed);
        weakSelf.completed = YES;
        printf("cleanup_completion cleanup_confirmed=%d\n", result.cleanupConfirmed); fflush(stdout);
        [NSApp replyToApplicationShouldTerminate:YES];
    };
    dispatch_async(dispatch_get_main_queue(), ^{
        puts("deferred_cancel"); fflush(stdout);
        [self.probe cancel];
    });
    return NSTerminateLater;
}
- (void)applicationWillTerminate:(NSNotification *)note { (void)note; assert(self.completed); puts("will_terminate"); fflush(stdout); }
@end
int main(void) {
    @autoreleasepool {
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 4500000000), dispatch_get_global_queue(QOS_CLASS_DEFAULT, 0), ^{
            puts("watchdog_timeout"); fflush(stdout); _exit(2);
        });
        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyProhibited];
        __attribute__((objc_precise_lifetime)) ProbeDelegate *delegate = [ProbeDelegate new];
        NSApp.delegate = delegate;
        [NSApp run];
    }
    return 0;
}
