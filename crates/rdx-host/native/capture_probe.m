#import "capture_probe.h"
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <CoreGraphics/CoreGraphics.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>

typedef NS_ENUM(NSInteger, RDXCapturePhase) {
    RDXCaptureIdle,
    RDXCaptureEnumerating,
    RDXCaptureStarting,
    RDXCaptureReceiving,
    RDXCaptureAwaitingStart,
    RDXCaptureStopping,
    RDXCaptureFinished,
};

@interface RDXCaptureProbe () <SCStreamOutput, SCStreamDelegate>
@property(nonatomic) RDXCapturePhase phase;
@property(nonatomic) RDXCaptureOutcome outcome;
@property(nonatomic) size_t width;
@property(nonatomic) size_t height;
@property(nonatomic) NSTimeInterval startedAt;
@property(nonatomic, strong) SCStream *stream;
@property(nonatomic, strong) RDXCaptureProbe *lifetime;
@property(nonatomic, copy) void (^completion)(RDXCaptureResult);
@property(nonatomic, strong) dispatch_source_t deadline;
@property(nonatomic, strong) dispatch_source_t cleanupDeadline;
@end

@implementation RDXCaptureProbe
- (void)startWithCompletion:(void (^)(RDXCaptureResult))completion {
    NSAssert(NSThread.isMainThread, @"Capture lifecycle requires the main queue");
    if (self.phase != RDXCaptureIdle) return;
    self.lifetime = self;
    self.completion = completion;
    self.startedAt = NSProcessInfo.processInfo.systemUptime;
    self.phase = RDXCaptureEnumerating;
    self.deadline = [self timerAfter:8 handler:^{ [self endWithOutcome:RDXCaptureTimedOut]; }];
    [SCShareableContent getShareableContentExcludingDesktopWindows:NO onScreenWindowsOnly:NO
        completionHandler:^(SCShareableContent *content, NSError *error) {
        dispatch_async(dispatch_get_main_queue(), ^{
            if (self.phase != RDXCaptureEnumerating) return;
            if (error != nil) {
                [self endWithOutcome:RDXCaptureUnavailable];
                return;
            }
            SCDisplay *selected = nil;
            for (SCDisplay *display in content.displays) {
                if (display.displayID == CGMainDisplayID()) {
                    selected = display;
                    break;
                }
            }
            if (selected == nil || selected.width <= 0 || selected.height <= 0) {
                [self endWithOutcome:RDXCaptureUnavailable];
                return;
            }
            SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:selected excludingWindows:@[]];
            SCStreamConfiguration *configuration = [[SCStreamConfiguration alloc] init];
            double scale = MIN(1.0, 640.0 / MAX(selected.width, selected.height));
            configuration.width = MAX(1, (size_t)(selected.width * scale));
            configuration.height = MAX(1, (size_t)(selected.height * scale));
            configuration.minimumFrameInterval = CMTimeMake(1, 5);
            configuration.queueDepth = 3;
            configuration.showsCursor = NO;
            configuration.capturesAudio = NO;
            self.stream = [[SCStream alloc] initWithFilter:filter configuration:configuration delegate:self];
            NSError *outputError = nil;
            if (![self.stream addStreamOutput:self type:SCStreamOutputTypeScreen
                sampleHandlerQueue:dispatch_get_main_queue() error:&outputError]) {
                self.stream = nil;
                [self endWithOutcome:RDXCaptureFailed];
                return;
            }
            self.phase = RDXCaptureStarting;
            [self.stream startCaptureWithCompletionHandler:^(NSError *startError) {
                dispatch_async(dispatch_get_main_queue(), ^{
                    if (startError != nil) {
                        if (self.phase == RDXCaptureStarting) self.outcome = RDXCaptureFailed;
                        [self finishWithCleanup:[self removeOutput]];
                        return;
                    }
                    // A cancelled or timed-out start still owns any stream that starts late.
                    if (self.phase != RDXCaptureStarting) {
                        [self stopStream];
                    } else if (self.width > 0) {
                        self.outcome = RDXCaptureVerified;
                        [self stopStream];
                    } else {
                        self.phase = RDXCaptureReceiving;
                    }
                });
            }];
        });
    }];
}
- (dispatch_source_t)timerAfter:(NSTimeInterval)seconds handler:(dispatch_block_t)handler {
    dispatch_source_t timer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, dispatch_get_main_queue());
    dispatch_source_set_timer(timer, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(seconds * NSEC_PER_SEC)), DISPATCH_TIME_FOREVER, 0);
    dispatch_source_set_event_handler(timer, handler);
    dispatch_resume(timer);
    return timer;
}
- (void)endWithOutcome:(RDXCaptureOutcome)outcome {
    if (self.phase == RDXCaptureFinished || self.phase == RDXCaptureStopping || self.phase == RDXCaptureAwaitingStart) return;
    self.outcome = outcome;
    if (self.phase == RDXCaptureStarting) {
        self.phase = RDXCaptureAwaitingStart;
        [self armCleanupDeadline];
    } else if (self.phase == RDXCaptureReceiving) {
        [self stopStream];
    } else {
        [self finishWithCleanup:YES];
    }
}
- (void)armCleanupDeadline {
    if (self.deadline) dispatch_source_cancel(self.deadline);
    self.deadline = nil;
    if (self.cleanupDeadline) dispatch_source_cancel(self.cleanupDeadline);
    self.cleanupDeadline = [self timerAfter:3 handler:^{ [self finishWithCleanup:NO]; }];
}
- (void)stopStream {
    BOOL alreadyFinished = self.phase == RDXCaptureFinished;
    if (!alreadyFinished) {
        self.phase = RDXCaptureStopping;
        [self armCleanupDeadline];
    }
    [self.stream stopCaptureWithCompletionHandler:^(NSError *error) {
        dispatch_async(dispatch_get_main_queue(), ^{
            BOOL cleanupConfirmed = error == nil && [self removeOutput];
            [self finishWithCleanup:cleanupConfirmed];
        });
    }];
}
- (BOOL)removeOutput {
    NSError *error = nil;
    if (![self.stream removeStreamOutput:self type:SCStreamOutputTypeScreen error:&error]) return NO;
    self.stream = nil;
    return YES;
}
- (void)finishWithCleanup:(BOOL)cleanupConfirmed {
    if (self.deadline) dispatch_source_cancel(self.deadline);
    if (self.cleanupDeadline) dispatch_source_cancel(self.cleanupDeadline);
    self.deadline = nil;
    self.cleanupDeadline = nil;
    if (cleanupConfirmed) self.lifetime = nil;
    if (self.phase == RDXCaptureFinished) return;
    self.phase = RDXCaptureFinished;
    RDXCaptureResult result = {cleanupConfirmed ? self.outcome : RDXCaptureFailed,
        self.width, self.height, NSProcessInfo.processInfo.systemUptime - self.startedAt, cleanupConfirmed};
    void (^completion)(RDXCaptureResult) = self.completion;
    self.completion = nil;
    if (completion) completion(result);
}
- (void)cancel {
    NSAssert(NSThread.isMainThread, @"Capture lifecycle requires the main queue");
    [self endWithOutcome:RDXCaptureCancelled];
}
- (void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer ofType:(SCStreamOutputType)type {
    (void)stream;
    @autoreleasepool {
        if ((self.phase != RDXCaptureStarting && self.phase != RDXCaptureReceiving) || type != SCStreamOutputTypeScreen) return;
        if (!CMSampleBufferIsValid(sampleBuffer) || !CMSampleBufferDataIsReady(sampleBuffer)) return;
        NSArray *attachments = (__bridge NSArray *)CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, false);
        NSDictionary *attachment = attachments.firstObject;
        NSNumber *status = attachment[SCStreamFrameInfoStatus];
        if (status == nil || status.integerValue != SCFrameStatusComplete) return;
        CVPixelBufferRef pixels = CMSampleBufferGetImageBuffer(sampleBuffer);
        if (pixels == NULL || CVPixelBufferGetWidth(pixels) == 0 || CVPixelBufferGetHeight(pixels) == 0) return;
        self.width = CVPixelBufferGetWidth(pixels);
        self.height = CVPixelBufferGetHeight(pixels);
        if (self.phase == RDXCaptureReceiving) {
            self.outcome = RDXCaptureVerified;
            [self stopStream];
        }
    }
}
- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    (void)stream;
    (void)error;
    dispatch_async(dispatch_get_main_queue(), ^{ [self endWithOutcome:RDXCaptureFailed]; });
}
@end
