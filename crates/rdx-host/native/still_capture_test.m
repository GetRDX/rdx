#import "still_capture.m"
#include <stdio.h>

/* What a still reads on the main thread and what it answers for ScreenCaptureKit's errors. Nothing here takes a
   picture or needs the Screen Recording grant: CoreGraphics names displays without it. */

static int failures = 0;

static void check(BOOL holds, const char *what) {
    if (holds) return;
    fprintf(stderr, "failed: %s\n", what);
    failures++;
}

/* The main display's key, as the display switch holds it; NO where this Mac shows no display. */
static BOOL main_display_key(uint8_t key[16]) {
    CFUUIDRef uuid = CGDisplayCreateUUIDFromDisplayID(CGMainDisplayID());
    if (!uuid) return NO;
    CFUUIDBytes bytes = CFUUIDGetUUIDBytes(uuid);
    CFRelease(uuid);
    memcpy(key, &bytes, sizeof(bytes));
    return YES;
}

/* Off the main thread nothing is read of displays or of the grant, and nothing is written. */
static void check_off_the_main_thread(const uint8_t key[16]) {
    __block int32_t found = -1, allowed = -1;
    __block rdx_still_display display = {7, 7, 7};
    dispatch_semaphore_t done = dispatch_semaphore_create(0);
    dispatch_async(dispatch_get_global_queue(QOS_CLASS_DEFAULT, 0), ^{
        found = rdx_still_find_display(key, &display);
        allowed = rdx_still_allowed();
        dispatch_semaphore_signal(done);
    });
    dispatch_semaphore_wait(done, DISPATCH_TIME_FOREVER);
    check(found == 0, "a display found off the main thread");
    check(display.display_id == 7 && display.width == 7 && display.height == 7, "a display written off the main thread");
    check(allowed == 0, "the grant read off the main thread");
}

/* On the main thread a key is found as the display it names, at the pixels capture reads for it. */
static void check_on_the_main_thread(const uint8_t key[16]) {
    const uint8_t nobody[16] = {0};
    rdx_still_display display = {7, 7, 7};
    check(rdx_still_find_display(nobody, &display) == 0, "a key no display has was found");
    check(display.display_id == 7, "a key no display has wrote a display");
    check(rdx_still_find_display(key, &display) == 1, "the main display was not found");
    uint32_t width = 0, height = 0;
    check(rdx_desktop_display_pixels(CGMainDisplayID(), &width, &height) == 1, "the main display's pixels");
    check(display.display_id == CGMainDisplayID() && display.width == width && display.height == height,
        "the main display found with other pixels");
}

static NSError *capture_error(NSString *domain, NSInteger code) {
    return [NSError errorWithDomain:domain code:code userInfo:nil];
}

/* Only ScreenCaptureKit's word that there is nothing to capture is not_shown; any other error is a failure. */
static void check_content_errors(void) {
    NSInteger nothing[] = {SCStreamErrorNoDisplayList, SCStreamErrorNoWindowList, SCStreamErrorNoCaptureSource};
    for (size_t index = 0; index < sizeof(nothing) / sizeof(nothing[0]); index++) {
        check(rdx_still_content_failure(capture_error(SCStreamErrorDomain, nothing[index])) == RDX_STILL_NOT_SHOWN,
            "nothing to capture was not not_shown");
    }
    NSInteger failed[] = {SCStreamErrorInternalError, SCStreamErrorUserDeclined, SCStreamErrorFailedToStart,
        SCStreamErrorInvalidParameter};
    for (size_t index = 0; index < sizeof(failed) / sizeof(failed[0]); index++) {
        check(rdx_still_content_failure(capture_error(SCStreamErrorDomain, failed[index])) == RDX_STILL_FAILED,
            "an error of ScreenCaptureKit was not a failure");
    }
    check(rdx_still_content_failure(capture_error(NSCocoaErrorDomain, SCStreamErrorNoCaptureSource)) ==
        RDX_STILL_FAILED, "another domain's code was read as ScreenCaptureKit's");
    check(rdx_still_content_failure(nil) == RDX_STILL_FAILED, "no content without an error was not a failure");
}

int main(void) {
    @autoreleasepool {
        uint8_t key[16] = {0};
        BOOL hasDisplay = main_display_key(key);
        check_off_the_main_thread(key);
        if (hasDisplay) {
            check_on_the_main_thread(key);
        } else {
            printf("{\"still_display_skipped\":\"no display\"}\n");
        }
        check_content_errors();
    }
    if (failures != 0) return 1;
    printf("still capture checks passed\n");
    return 0;
}
