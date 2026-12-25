#import "app_window.h"
#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#include <math.h>
#include <os/lock.h>
#include <string.h>

/* A window smaller than this, per axis, is not the application's normal window (a palette or a strip). */
static const CGFloat RDX_APP_WINDOW_MIN_EDGE = 64;
/* How long one Accessibility request to the application may take before it counts as refused. */
static const float RDX_APP_WINDOW_AX_TIMEOUT_S = 0.5f;
/* How far, in points, Accessibility's frame of a window may differ from the window list's for the same window. */
static const CGFloat RDX_APP_WINDOW_MATCH_POINTS = 2;

void rdx_app_window_open(NSString *bundle, void (^done)(pid_t process_id)) {
    NSWorkspace *workspace = NSWorkspace.sharedWorkspace;
    NSURL *url = bundle ? [workspace URLForApplicationWithBundleIdentifier:bundle] : nil;
    if (!url) {
        dispatch_async(dispatch_get_main_queue(), ^{ done(0); });
        return;
    }
    NSWorkspaceOpenConfiguration *configuration = [NSWorkspaceOpenConfiguration configuration];
    configuration.activates = YES;
    [workspace openApplicationAtURL:url configuration:configuration
        completionHandler:^(NSRunningApplication *application, NSError *error) {
        pid_t process = !error && application ? application.processIdentifier : 0;
        dispatch_async(dispatch_get_main_queue(), ^{ done(process); });
    }];
}

SCWindow *rdx_app_window_pick(SCShareableContent *content, pid_t process_id) {
    for (SCWindow *window in content.windows) {
        if (window.owningApplication.processID == process_id && window.windowLayer == 0 && window.isOnScreen &&
            window.frame.size.width >= RDX_APP_WINDOW_MIN_EDGE &&
            window.frame.size.height >= RDX_APP_WINDOW_MIN_EDGE) return window;
    }
    return nil;
}

SCDisplay *rdx_app_window_display(SCShareableContent *content, CGRect frame) {
    CGPoint middle = CGPointMake(CGRectGetMidX(frame), CGRectGetMidY(frame));
    SCDisplay *most = nil;
    CGFloat mostArea = 0;
    for (SCDisplay *display in content.displays) {
        CGRect bounds = CGDisplayBounds(display.displayID);
        if (CGRectContainsPoint(bounds, middle)) return display;
        CGRect overlap = CGRectIntersection(bounds, frame);
        CGFloat area = CGRectIsNull(overlap) ? 0 : overlap.size.width * overlap.size.height;
        if (area > mostArea) {
            most = display;
            mostArea = area;
        }
    }
    return most;
}

static BOOL rdx_window_number(CFDictionaryRef info, CFStringRef key, CFNumberType type, void *value) {
    CFNumberRef number = CFDictionaryGetValue(info, key);
    return number && CFGetTypeID(number) == CFNumberGetTypeID() && CFNumberGetValue(number, type, value);
}

static BOOL rdx_window_bounds(CFDictionaryRef info, CGRect *frame) {
    CFDictionaryRef bounds = CFDictionaryGetValue(info, kCGWindowBounds);
    return bounds && CFGetTypeID(bounds) == CFDictionaryGetTypeID() &&
        CGRectMakeWithDictionaryRepresentation(bounds, frame);
}

int32_t rdx_app_window_frame(CGWindowID window, CGRect *frame, BOOL *on_screen, NSString **title) {
    if (!frame || !on_screen) return -1;
    CFArrayRef list = CGWindowListCopyWindowInfo(kCGWindowListOptionIncludingWindow, window);
    if (!list) return -1;
    int32_t found = 0;
    if (CFArrayGetCount(list) > 0) {
        CFDictionaryRef info = CFArrayGetValueAtIndex(list, 0);
        uint32_t listed = 0;
        CGRect read = CGRectNull;
        if (rdx_window_number(info, kCGWindowNumber, kCFNumberSInt32Type, &listed) && listed == window &&
            rdx_window_bounds(info, &read)) {
            CFBooleanRef shown = CFDictionaryGetValue(info, kCGWindowIsOnscreen);
            *frame = read;
            *on_screen = shown && CFGetTypeID(shown) == CFBooleanGetTypeID() && CFBooleanGetValue(shown);
            if (title) {
                CFStringRef name = CFDictionaryGetValue(info, kCGWindowName);
                *title = name && CFGetTypeID(name) == CFStringGetTypeID() ? [(__bridge NSString *)name copy] : nil;
            }
            found = 1;
        } else {
            found = -1;
        }
    }
    CFRelease(list);
    return found;
}

static BOOL rdx_ax_frame(AXUIElementRef window, CGRect *frame) {
    CFTypeRef position = NULL, size = NULL;
    CGPoint origin = CGPointZero;
    CGSize extent = CGSizeZero;
    BOOL read = AXUIElementCopyAttributeValue(window, kAXPositionAttribute, &position) == kAXErrorSuccess &&
        AXUIElementCopyAttributeValue(window, kAXSizeAttribute, &size) == kAXErrorSuccess &&
        CFGetTypeID(position) == AXValueGetTypeID() && CFGetTypeID(size) == AXValueGetTypeID() &&
        AXValueGetValue((AXValueRef)position, kAXValueTypeCGPoint, &origin) &&
        AXValueGetValue((AXValueRef)size, kAXValueTypeCGSize, &extent);
    if (position) CFRelease(position);
    if (size) CFRelease(size);
    if (read) *frame = (CGRect){origin, extent};
    return read;
}

static BOOL rdx_frames_match(CGRect left, CGRect right) {
    return fabs(left.origin.x - right.origin.x) <= RDX_APP_WINDOW_MATCH_POINTS &&
        fabs(left.origin.y - right.origin.y) <= RDX_APP_WINDOW_MATCH_POINTS &&
        fabs(left.size.width - right.size.width) <= RDX_APP_WINDOW_MATCH_POINTS &&
        fabs(left.size.height - right.size.height) <= RDX_APP_WINDOW_MATCH_POINTS;
}

/* The application's Accessibility window with the window list's frame, retained in *found: DONE when there is one,
   NO_WINDOW when Accessibility lists the application's windows and none has it, REFUSED when it did not list them. */
static rdx_app_resize_result rdx_ax_window_at(AXUIElementRef application, CGRect frame, AXUIElementRef *found) {
    CFTypeRef windows = NULL;
    if (AXUIElementCopyAttributeValue(application, kAXWindowsAttribute, &windows) != kAXErrorSuccess || !windows)
        return RDX_APP_RESIZE_REFUSED;
    rdx_app_resize_result result = RDX_APP_RESIZE_REFUSED;
    if (CFGetTypeID(windows) == CFArrayGetTypeID()) {
        CFArrayRef list = (CFArrayRef)windows;
        result = RDX_APP_RESIZE_NO_WINDOW;
        for (CFIndex index = 0; index < CFArrayGetCount(list) && result != RDX_APP_RESIZE_DONE; index++) {
            CFTypeRef element = CFArrayGetValueAtIndex(list, index);
            CGRect read;
            if (element && CFGetTypeID(element) == AXUIElementGetTypeID() &&
                rdx_ax_frame((AXUIElementRef)element, &read) && rdx_frames_match(read, frame)) {
                *found = (AXUIElementRef)CFRetain(element);
                result = RDX_APP_RESIZE_DONE;
            }
        }
    }
    CFRelease(windows);
    return result;
}

static BOOL rdx_ax_set(AXUIElementRef window, CFStringRef attribute, AXValueType type, const void *value) {
    Boolean settable = false;
    if (AXUIElementIsAttributeSettable(window, attribute, &settable) != kAXErrorSuccess || !settable) return NO;
    AXValueRef boxed = AXValueCreate(type, value);
    if (!boxed) return NO;
    AXError error = AXUIElementSetAttributeValue(window, attribute, boxed);
    CFRelease(boxed);
    return error == kAXErrorSuccess;
}

/* Moves first, so a window that grows near a display edge does not grow past it. */
static BOOL rdx_ax_place(AXUIElementRef window, CGRect from, CGRect to) {
    if (!CGPointEqualToPoint(from.origin, to.origin) &&
        !rdx_ax_set(window, kAXPositionAttribute, kAXValueTypeCGPoint, &to.origin)) return NO;
    return CGSizeEqualToSize(from.size, to.size) ||
        rdx_ax_set(window, kAXSizeAttribute, kAXValueTypeCGSize, &to.size);
}

/* One resize, read and run on the resize queue. */
static rdx_app_resize_result rdx_app_window_place(pid_t process_id, CGWindowID window, rdx_app_rect display,
    uint32_t width_pt, uint32_t height_pt) {
    CGRect frame = CGRectNull;
    BOOL on_screen = NO;
    if (process_id <= 0 || rdx_app_window_frame(window, &frame, &on_screen, NULL) != 1)
        return RDX_APP_RESIZE_NO_WINDOW;
    rdx_app_rect target;
    rdx_app_rect now = {frame.origin.x, frame.origin.y, frame.size.width, frame.size.height};
    if (!rdx_app_window_for_points(now, display, width_pt, height_pt, &target)) return RDX_APP_RESIZE_DONE;
    CGRect to = CGRectMake(target.x, target.y, target.width, target.height);
    if (CGRectEqualToRect(to, frame)) return RDX_APP_RESIZE_DONE;
    AXUIElementRef application = AXUIElementCreateApplication(process_id);
    if (!application) return RDX_APP_RESIZE_REFUSED;
    AXUIElementSetMessagingTimeout(application, RDX_APP_WINDOW_AX_TIMEOUT_S);
    AXUIElementRef element = NULL;
    rdx_app_resize_result result = rdx_ax_window_at(application, frame, &element);
    if (element) {
        AXUIElementSetMessagingTimeout(element, RDX_APP_WINDOW_AX_TIMEOUT_S);
        result = rdx_ax_place(element, frame, to) ? RDX_APP_RESIZE_DONE : RDX_APP_RESIZE_REFUSED;
        CFRelease(element);
    }
    CFRelease(application);
    return result;
}

/* The resize waiting to run, and whether a run of the resize queue is due to take it. Under rdx_resize_lock. */
static os_unfair_lock rdx_resize_lock = OS_UNFAIR_LOCK_INIT;
static BOOL rdx_resize_due;
static pid_t rdx_resize_process;
static CGWindowID rdx_resize_window;
static rdx_app_rect rdx_resize_display;
static uint32_t rdx_resize_width, rdx_resize_height;
static void (^rdx_resize_done)(rdx_app_resize_result);

static void rdx_app_window_resize_next(void) {
    os_unfair_lock_lock(&rdx_resize_lock);
    pid_t process_id = rdx_resize_process;
    CGWindowID window = rdx_resize_window;
    rdx_app_rect display = rdx_resize_display;
    uint32_t width = rdx_resize_width, height = rdx_resize_height;
    void (^done)(rdx_app_resize_result) = rdx_resize_done;
    rdx_resize_done = nil;
    rdx_resize_due = NO;
    os_unfair_lock_unlock(&rdx_resize_lock);
    if (!done) return;
    rdx_app_resize_result result = rdx_app_window_place(process_id, window, display, width, height);
    dispatch_async(dispatch_get_main_queue(), ^{ done(result); });
}

void rdx_app_window_resize(pid_t process_id, CGWindowID window, rdx_app_rect display, uint32_t width_pt,
    uint32_t height_pt, void (^done)(rdx_app_resize_result result)) {
    if (!done) return;
    /* Accessibility asks the application and waits for its answer, so it never runs on the main thread. */
    static dispatch_queue_t queue;
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        queue = dispatch_queue_create("rdx.app-window.resize",
            dispatch_queue_attr_make_with_qos_class(DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INITIATED, 0));
    });
    os_unfair_lock_lock(&rdx_resize_lock);
    void (^replaced)(rdx_app_resize_result) = rdx_resize_done;
    rdx_resize_process = process_id;
    rdx_resize_window = window;
    rdx_resize_display = display;
    rdx_resize_width = width_pt;
    rdx_resize_height = height_pt;
    rdx_resize_done = done;
    BOOL schedule = !rdx_resize_due;
    rdx_resize_due = YES;
    os_unfair_lock_unlock(&rdx_resize_lock);
    if (replaced) dispatch_async(dispatch_get_main_queue(), ^{ replaced(RDX_APP_RESIZE_SUPERSEDED); });
    if (schedule) dispatch_async(queue, ^{ rdx_app_window_resize_next(); });
}

/* What input maps onto and where it may land. Main thread only. */
static struct {
    const void *owner;
    uint32_t display_id;
    rdx_app_window_mapping mapping;
} rdx_app_window_shown;

void rdx_app_window_publish(const void *owner, pid_t process_id, CGWindowID window, uint32_t display_id,
    rdx_app_rect shown) {
    if (!NSThread.isMainThread || !owner) return;
    if (rdx_app_window_shown.owner != owner) memset(&rdx_app_window_shown, 0, sizeof(rdx_app_window_shown));
    rdx_app_window_shown.owner = owner;
    rdx_app_window_shown.display_id = display_id;
    rdx_app_window_shown.mapping.process_id = process_id;
    rdx_app_window_shown.mapping.window = window;
    rdx_app_window_shown.mapping.shown = shown;
}

void rdx_app_window_reach_at(const void *owner, rdx_app_rect reach) {
    if (!NSThread.isMainThread || !owner || rdx_app_window_shown.owner != owner) return;
    rdx_app_window_shown.mapping.reach = reach;
}

void rdx_app_window_withdraw(const void *owner) {
    if (!NSThread.isMainThread || !owner || rdx_app_window_shown.owner != owner) return;
    memset(&rdx_app_window_shown, 0, sizeof(rdx_app_window_shown));
}

BOOL rdx_app_window_target(uint32_t display_id, rdx_app_window_mapping *mapping) {
    if (!NSThread.isMainThread || !rdx_app_window_shown.owner || !display_id ||
        rdx_app_window_shown.display_id != display_id) return NO;
    if (mapping) *mapping = rdx_app_window_shown.mapping;
    return YES;
}

/* The window's layer: false when the window list cannot say. */
static BOOL rdx_window_layer(CGWindowID window, int32_t *layer) {
    CFArrayRef list = CGWindowListCopyWindowInfo(kCGWindowListOptionIncludingWindow, window);
    if (!list) return NO;
    BOOL read = NO;
    if (CFArrayGetCount(list) > 0) {
        CFDictionaryRef info = CFArrayGetValueAtIndex(list, 0);
        uint32_t listed = 0;
        read = info && CFGetTypeID(info) == CFDictionaryGetTypeID() &&
            rdx_window_number(info, kCGWindowNumber, kCFNumberSInt32Type, &listed) && listed == window &&
            rdx_window_number(info, kCGWindowLayer, kCFNumberSInt32Type, layer);
    }
    CFRelease(list);
    return read;
}

/* Whether one window-list entry above the window takes a pointer event at point from it (rdx_app_window_covers): an
   entry that cannot be read does. */
static BOOL rdx_window_covers(CFDictionaryRef info, int32_t layer, pid_t process_id, CGPoint point,
    rdx_app_rect display) {
    CGRect bounds;
    int32_t above = 0;
    pid_t owner = 0;
    if (!info || CFGetTypeID(info) != CFDictionaryGetTypeID() || !rdx_window_bounds(info, &bounds) ||
        !rdx_window_number(info, kCGWindowLayer, kCFNumberSInt32Type, &above) ||
        !rdx_window_number(info, kCGWindowOwnerPID, kCFNumberSInt32Type, &owner)) return YES;
    double alpha = 1;
    if (!rdx_window_number(info, kCGWindowAlpha, kCFNumberDoubleType, &alpha)) return YES;
    rdx_app_rect frame = {bounds.origin.x, bounds.origin.y, bounds.size.width, bounds.size.height};
    return rdx_app_window_covers(layer, process_id, above, owner, alpha, frame, display, point.x, point.y);
}

BOOL rdx_app_window_uncovered(CGWindowID window, pid_t process_id, CGPoint point, rdx_app_rect display) {
    int32_t layer = 0;
    if (!NSThread.isMainThread || !window || process_id <= 0 || !rdx_window_layer(window, &layer)) return NO;
    CFArrayRef list = CGWindowListCopyWindowInfo(
        kCGWindowListOptionOnScreenAboveWindow | kCGWindowListExcludeDesktopElements, window);
    if (!list) return NO;
    BOOL uncovered = YES;
    for (CFIndex index = 0; index < CFArrayGetCount(list) && uncovered; index++)
        uncovered = !rdx_window_covers(CFArrayGetValueAtIndex(list, index), layer, process_id, point, display);
    CFRelease(list);
    return uncovered;
}

void rdx_app_window_front(pid_t process_id) {
    if (!NSThread.isMainThread || process_id <= 0 ||
        NSWorkspace.sharedWorkspace.frontmostApplication.processIdentifier == process_id) return;
    [[NSRunningApplication runningApplicationWithProcessIdentifier:process_id]
        activateWithOptions:NSApplicationActivateAllWindows];
}

BOOL rdx_app_window_quit(pid_t process_id) {
    NSRunningApplication *application = [NSRunningApplication runningApplicationWithProcessIdentifier:process_id];
    return !application || application.isTerminated;
}

void rdx_app_window_copy_utf8(NSString *text, char *buffer, size_t capacity) {
    if (!buffer || capacity == 0) return;
    buffer[0] = 0;
    const char *utf8 = text.UTF8String;
    if (!utf8) return;
    size_t length = strlen(utf8);
    if (length > capacity - 1) {
        length = capacity - 1;
        /* Back to the first byte of a character: a continuation byte is 10xxxxxx. */
        while (length > 0 && ((unsigned char)utf8[length] & 0xC0) == 0x80) length--;
    }
    memcpy(buffer, utf8, length);
    buffer[length] = 0;
}

/* The most applications one list reads before it is sorted and cut. */
static const NSUInteger RDX_APP_LIST_READ_MAX = 2048;

/* The name an installed application shows: its display name, else its name, else its folder's. */
static NSString *rdx_installed_name(NSURL *url, NSDictionary *info) {
    for (NSString *key in @[@"CFBundleDisplayName", @"CFBundleName"]) {
        id name = info[key];
        if ([name isKindOfClass:NSString.class] && [(NSString *)name length] > 0) return name;
    }
    return url.lastPathComponent.stringByDeletingPathExtension;
}

static BOOL rdx_listable_bundle(id bundle) {
    return [bundle isKindOfClass:NSString.class] && [(NSString *)bundle length] > 0 &&
        strlen([(NSString *)bundle UTF8String] ?: "") < sizeof(((rdx_desktop_app *)0)->id);
}

/* The installed applications of the folders a person opens applications from, as bundle identifier to name. */
static void rdx_installed_apps(NSMutableDictionary<NSString *, NSString *> *found) {
    NSFileManager *files = NSFileManager.defaultManager;
    NSString *home = [NSHomeDirectory() stringByAppendingPathComponent:@"Applications"];
    for (NSString *folder in @[@"/Applications", @"/Applications/Utilities", @"/System/Applications",
             @"/System/Applications/Utilities", home]) {
        NSArray<NSURL *> *entries = [files contentsOfDirectoryAtURL:[NSURL fileURLWithPath:folder isDirectory:YES]
            includingPropertiesForKeys:nil options:NSDirectoryEnumerationSkipsHiddenFiles error:nil];
        for (NSURL *url in entries) {
            if (found.count >= RDX_APP_LIST_READ_MAX) return;
            if (![url.pathExtension isEqualToString:@"app"]) continue;
            NSURL *plist = [url URLByAppendingPathComponent:@"Contents/Info.plist"];
            NSDictionary *info = [NSDictionary dictionaryWithContentsOfURL:plist];
            id bundle = info[@"CFBundleIdentifier"];
            if (!rdx_listable_bundle(bundle) || found[bundle]) continue;
            found[bundle] = rdx_installed_name(url, info);
        }
    }
}

static NSArray<NSString *> *rdx_by_name(NSDictionary<NSString *, NSString *> *apps) {
    return [apps keysSortedByValueUsingSelector:@selector(localizedCaseInsensitiveCompare:)];
}

uint32_t rdx_app_window_list(rdx_desktop_app *apps, uint32_t capacity) {
    if (!apps || capacity == 0) return 0;
    @autoreleasepool {
        NSMutableDictionary<NSString *, NSString *> *running = [NSMutableDictionary dictionary];
        for (NSRunningApplication *application in NSWorkspace.sharedWorkspace.runningApplications) {
            NSString *bundle = application.bundleIdentifier;
            if (application.activationPolicy != NSApplicationActivationPolicyRegular ||
                !rdx_listable_bundle(bundle) || running[bundle]) continue;
            running[bundle] = application.localizedName.length > 0 ? application.localizedName : bundle;
        }
        NSMutableDictionary<NSString *, NSString *> *installed = [NSMutableDictionary dictionary];
        rdx_installed_apps(installed);
        [installed removeObjectsForKeys:running.allKeys];
        uint32_t count = 0;
        for (NSDictionary<NSString *, NSString *> *group in @[running, installed]) {
            for (NSString *bundle in rdx_by_name(group)) {
                if (count == capacity) return count;
                rdx_desktop_app *app = &apps[count++];
                rdx_app_window_copy_utf8(bundle, app->id, sizeof(app->id));
                rdx_app_window_copy_utf8(group[bundle], app->name, sizeof(app->name));
                app->running = group == running ? 1 : 0;
            }
        }
        return count;
    }
}

/* The icon drawn into a bitmap of edge x edge pixels, one pixel a point. */
static NSBitmapImageRep *rdx_icon_bitmap(NSImage *icon, uint32_t edge) {
    NSBitmapImageRep *bitmap = [[NSBitmapImageRep alloc] initWithBitmapDataPlanes:NULL pixelsWide:edge
        pixelsHigh:edge bitsPerSample:8 samplesPerPixel:4 hasAlpha:YES isPlanar:NO
        colorSpaceName:NSCalibratedRGBColorSpace bytesPerRow:0 bitsPerPixel:0];
    NSGraphicsContext *context = bitmap ? [NSGraphicsContext graphicsContextWithBitmapImageRep:bitmap] : nil;
    if (!context) return nil;
    bitmap.size = NSMakeSize(edge, edge);
    [NSGraphicsContext saveGraphicsState];
    NSGraphicsContext.currentContext = context;
    context.imageInterpolation = NSImageInterpolationHigh;
    [icon drawInRect:NSMakeRect(0, 0, edge, edge) fromRect:NSZeroRect operation:NSCompositingOperationCopy
        fraction:1];
    [context flushGraphics];
    [NSGraphicsContext restoreGraphicsState];
    return bitmap;
}

uint32_t rdx_app_window_icon(NSString *bundle, uint32_t edge, uint8_t *png, uint32_t capacity) {
    if (!bundle || !png || edge == 0 || edge > 256 || capacity == 0 || NSThread.isMainThread) return 0;
    @autoreleasepool {
        NSURL *url = [NSWorkspace.sharedWorkspace URLForApplicationWithBundleIdentifier:bundle];
        NSImage *icon = url ? [NSWorkspace.sharedWorkspace iconForFile:url.path] : nil;
        NSBitmapImageRep *bitmap = icon ? rdx_icon_bitmap(icon, edge) : nil;
        NSData *data = bitmap ? [bitmap representationUsingType:NSBitmapImageFileTypePNG properties:@{}] : nil;
        if (!data || data.length == 0 || data.length > capacity) return 0;
        memcpy(png, data.bytes, data.length);
        return (uint32_t)data.length;
    }
}
