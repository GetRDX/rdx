#import "app.m"
#include <assert.h>

@interface TestInputDelegate : RDXInputDelegate
@end
@implementation TestInputDelegate
- (void)finish:(int)result { self.result = result; }
@end

static NSEvent *key(BOOL down, unichar character, CGKeyCode code) {
    CGEventRef event = CGEventCreateKeyboardEvent(NULL, code, down);
    CGEventSetFlags(event, 0);
    CGEventSetIntegerValueField(event, kCGKeyboardEventAutorepeat, 0);
    CGEventSetIntegerValueField(event, kCGEventSourceUserData, 42);
    CGEventKeyboardSetUnicodeString(event, 1, &character);
    NSEvent *native = [NSEvent eventWithCGEvent:event];
    CFRelease(event);
    return native;
}

int main(void) {
    @autoreleasepool {
        TestInputDelegate *target = [TestInputDelegate new];
        target.token = 42;
        NSString *expected = @"rdx-check";
        for (NSUInteger index = 0; index < expected.length; index++) {
            [target receive:key(YES, [expected characterAtIndex:index], 0)];
            assert(target.phase == RDXInputAwaitingUp);
            [target receive:key(NO, 'a', 0)];
            assert(target.count == index + 1);
        }
        assert(target.phase == RDXInputReceived);
        target = [TestInputDelegate new];
        target.token = 42;
        [target receive:key(YES, 'x', 0)];
        assert(target.phase == RDXInputFailed && target.result == 1);
        target = [TestInputDelegate new];
        target.token = 42;
        [target receive:key(YES, 'r', 0)];
        [target receive:key(NO, 'a', 1)];
        assert(target.phase == RDXInputFailed && target.result == 1);
    }
    return 0;
}
