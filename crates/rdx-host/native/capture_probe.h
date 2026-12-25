#import <Foundation/Foundation.h>

typedef NS_ENUM(NSInteger, RDXCaptureOutcome) {
    RDXCaptureVerified,
    RDXCaptureUnavailable,
    RDXCaptureFailed,
    RDXCaptureTimedOut,
    RDXCaptureCancelled,
};

typedef struct {
    RDXCaptureOutcome outcome;
    size_t width;
    size_t height;
    NSTimeInterval elapsed;
    BOOL cleanupConfirmed;
} RDXCaptureResult;

@interface RDXCaptureProbe : NSObject
- (void)startWithCompletion:(void (^)(RDXCaptureResult))completion;
- (void)cancel;
@end
