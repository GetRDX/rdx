#import <Foundation/Foundation.h>

typedef NS_ENUM(NSInteger, RDXInputOutcome) {
    RDXInputVerified, RDXInputPermissionMissing, RDXInputFailed,
    RDXInputTimedOut, RDXInputCancelled,
};
typedef struct {
    RDXInputOutcome outcome;
    BOOL cleanupConfirmed;
    NSTimeInterval elapsed;
} RDXInputResult;

@interface RDXInputProbe : NSObject
- (void)startWithReceived:(void (^)(void))received completion:(void (^)(RDXInputResult))completion;
- (void)cancel;
@end
