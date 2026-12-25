#import "input_probe.m"
#include <assert.h>

@interface InputTimerCounter : NSObject
@property(nonatomic) NSUInteger count;
@end
@implementation InputTimerCounter
- (void)tick:(NSTimer *)timer {
    (void)timer;
    self.count += 1;
}
@end

int main(void) {
    @autoreleasepool {
        InputTimerCounter *control = [InputTimerCounter new];
        InputTimerCounter *probe = [InputTimerCounter new];
        NSTimer *defaultTimer = [NSTimer scheduledTimerWithTimeInterval:0.05 target:control
            selector:@selector(tick:) userInfo:nil repeats:YES];
        NSTimer *probeTimer = inputPollingTimer(probe, @selector(tick:));
        NSDate *deadline = [NSDate dateWithTimeIntervalSinceNow:0.3];
        while (deadline.timeIntervalSinceNow > 0) {
            [NSRunLoop.mainRunLoop runMode:NSModalPanelRunLoopMode beforeDate:deadline];
        }
        [defaultTimer invalidate];
        [probeTimer invalidate];
        assert(control.count == 0);
        assert(probe.count > 0);
    }
    return 0;
}
