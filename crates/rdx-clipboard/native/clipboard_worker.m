#import <AppKit/AppKit.h>
#include <time.h>
#include "clipboard_worker.h"

static const size_t maximumText = 262144;
static const size_t maximumPicture = 16777216;
enum { Text = 0, Written = 1, NoText = 2, Denied = 3, SetupRequired = 4,
       TooLarge = 5, Expired = 6, Unknown = 7, Failed = 8, AccessAllowed = 9 };

uint64_t rdx_clipboard_now_ns(void) {
    return clock_gettime_nsec_np(CLOCK_MONOTONIC_RAW);
}

// The general pasteboard's change count. It reads no contents, so it needs no pasteboard
// access and never shows the system's paste alert.
int64_t rdx_clipboard_change_count(void) {
    @autoreleasepool {
        return (int64_t)[NSPasteboard generalPasteboard].changeCount;
    }
}

static int readText(NSPasteboard *board, BOOL checkAccess, uint64_t deadline,
                    uint8_t *output, size_t capacity, size_t *length) {
    if (rdx_clipboard_now_ns() >= deadline) return Expired;
    if (checkAccess) {
        if (@available(macOS 15.4, *)) {
            switch (board.accessBehavior) {
                case NSPasteboardAccessBehaviorAlwaysDeny: return Denied;
                case NSPasteboardAccessBehaviorAlwaysAllow: break;
                case NSPasteboardAccessBehaviorDefault:
                case NSPasteboardAccessBehaviorAsk: return SetupRequired;
                default: return SetupRequired;
            }
        }
    }
    NSString *text = [board stringForType:NSPasteboardTypeString];
    if (rdx_clipboard_now_ns() >= deadline) return Expired;
    if (!text) return NoText;
    NSData *bytes = [text dataUsingEncoding:NSUTF8StringEncoding allowLossyConversion:NO];
    if (!bytes) return Failed;
    if (bytes.length > maximumText || bytes.length > capacity) return TooLarge;
    if (bytes.length) memcpy(output, bytes.bytes, bytes.length);
    *length = bytes.length;
    return Text;
}

static int writeText(NSPasteboard *board, uint64_t deadline,
                     const uint8_t *input, size_t length) {
    if (length > maximumText) return TooLarge;
    NSString *text = [[NSString alloc] initWithBytes:input length:length
                                           encoding:NSUTF8StringEncoding];
    if (!text) return Failed;
    NSPasteboardItem *item = [[NSPasteboardItem alloc] init];
    if (!item || ![item setString:text forType:NSPasteboardTypeString]) return Failed;
    if (rdx_clipboard_now_ns() >= deadline) return Expired;
    @try {
        // Preparing clears existing data, so all failures after this point are uncertain.
        [board prepareForNewContentsWithOptions:NSPasteboardContentsCurrentHostOnly];
        return [board writeObjects:@[item]] ? Written : Unknown;
    } @catch (NSException *exception) {
        (void)exception;
        return Unknown;
    }
}

// A picture as PNG, only when the pasteboard holds no text: its PNG as written, or its TIFF
// (what screenshots and most Mac apps put there) converted to PNG.
static int readPicture(NSPasteboard *board, uint64_t deadline,
                       uint8_t *output, size_t capacity, size_t *length) {
    if (rdx_clipboard_now_ns() >= deadline) return Expired;
    if ([board availableTypeFromArray:@[NSPasteboardTypeString]]) return NoText;
    NSData *png = [board dataForType:NSPasteboardTypePNG];
    if (!png) {
        NSData *tiff = [board dataForType:NSPasteboardTypeTIFF];
        if (rdx_clipboard_now_ns() >= deadline) return Expired;
        if (!tiff) return NoText;
        NSBitmapImageRep *image = [NSBitmapImageRep imageRepWithData:tiff];
        if (!image) return Failed;
        png = [image representationUsingType:NSBitmapImageFileTypePNG properties:@{}];
        if (!png) return Failed;
    }
    if (rdx_clipboard_now_ns() >= deadline) return Expired;
    if (png.length > maximumPicture || png.length > capacity) return TooLarge;
    if (!png.length) return NoText;
    memcpy(output, png.bytes, png.length);
    *length = png.length;
    return Text;
}

static int writePicture(NSPasteboard *board, uint64_t deadline,
                        const uint8_t *input, size_t length) {
    if (length > maximumPicture) return TooLarge;
    NSData *png = [NSData dataWithBytes:input length:length];
    NSPasteboardItem *item = [[NSPasteboardItem alloc] init];
    if (!png || !item || ![item setData:png forType:NSPasteboardTypePNG]) return Failed;
    if (rdx_clipboard_now_ns() >= deadline) return Expired;
    @try {
        // Preparing clears existing data, so all failures after this point are uncertain.
        [board prepareForNewContentsWithOptions:NSPasteboardContentsCurrentHostOnly];
        return [board writeObjects:@[item]] ? Written : Unknown;
    } @catch (NSException *exception) {
        (void)exception;
        return Unknown;
    }
}

int rdx_clipboard_operation(int operation, uint64_t deadline, const uint8_t *input,
                            size_t input_length, uint8_t *output, size_t capacity,
                            size_t *output_length) {
    @autoreleasepool {
        BOOL isPicture = operation == 4 || operation == 5;
        if (!output_length || !output || !input) return Failed;
        if (capacity > (isPicture ? maximumPicture : maximumText)) return Failed;
        *output_length = 0;
        if (rdx_clipboard_now_ns() >= deadline) return Expired;
        NSPasteboard *owned = nil;
        @try {
            NSPasteboard *board;
            if (operation == 2) {
                owned = [NSPasteboard pasteboardWithUniqueName];
                board = owned;
            } else {
                board = [NSPasteboard generalPasteboard];
            }
            if (!board) return Failed;
            if (operation == 3) {
                if (@available(macOS 15.4, *)) {
                    if (board.accessBehavior == NSPasteboardAccessBehaviorAlwaysDeny) return Denied;
                    if (board.accessBehavior == NSPasteboardAccessBehaviorAlwaysAllow) return AccessAllowed;
                    if (rdx_clipboard_now_ns() >= deadline) return Expired;
                    (void)[board stringForType:NSPasteboardTypeString];
                    if (rdx_clipboard_now_ns() >= deadline) return Expired;
                    switch (board.accessBehavior) {
                        case NSPasteboardAccessBehaviorAlwaysAllow: return AccessAllowed;
                        case NSPasteboardAccessBehaviorAlwaysDeny: return Denied;
                        default: return SetupRequired;
                    }
                }
                return SetupRequired;
            }
            if (operation == 0)
                return readText(board, YES, deadline, output, capacity, output_length);
            if (operation == 4) {
                // The same access rule as text: a picture is read only where text may be.
                if (@available(macOS 15.4, *)) {
                    if (board.accessBehavior == NSPasteboardAccessBehaviorAlwaysDeny) return Denied;
                    if (board.accessBehavior != NSPasteboardAccessBehaviorAlwaysAllow) return SetupRequired;
                }
                if (capacity == 0) {
                    if ([board availableTypeFromArray:@[NSPasteboardTypeString]]) return NoText;
                    return [board availableTypeFromArray:@[NSPasteboardTypePNG, NSPasteboardTypeTIFF]]
                        ? AccessAllowed : NoText;
                }
                return readPicture(board, deadline, output, capacity, output_length);
            }
            if (operation == 5) return writePicture(board, deadline, input, input_length);
            if (operation != 1 && operation != 2) return Failed;
            int result = writeText(board, deadline, input, input_length);
            if (operation == 2 && result == Written)
                return readText(board, NO, deadline, output, capacity, output_length);
            return result;
        } @catch (NSException *exception) {
            (void)exception;
            return Failed;
        } @finally {
            if (owned) [owned releaseGlobally];
        }
    }
}
