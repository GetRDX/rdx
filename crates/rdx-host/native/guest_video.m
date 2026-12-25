#import <Accelerate/Accelerate.h>
#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <VideoToolbox/VideoToolbox.h>

/* The pictures of a guest's video and JPEG stream on this Mac (guest_video.rs): the capture's IOSurface-backed
   420v (NV12) or BGRA buffers, passed directly to VideoToolbox when capture already matches the target size, scaled
   on the GPU into matching BT.709 / sRGB 420v NV12 buffers during transitions, and read on the CPU only for a JPEG
   picture. */

static BOOL rdx_guest_video_is_bgra(CVPixelBufferRef pixels) {
    return pixels && CFGetTypeID(pixels) == CVPixelBufferGetTypeID() &&
        CVPixelBufferGetPixelFormatType(pixels) == kCVPixelFormatType_32BGRA && !CVPixelBufferIsPlanar(pixels) &&
        CVPixelBufferGetIOSurface(pixels);
}

static BOOL rdx_guest_video_is_nv12(CVPixelBufferRef pixels) {
    return pixels && CFGetTypeID(pixels) == CVPixelBufferGetTypeID() &&
        CVPixelBufferGetPixelFormatType(pixels) == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange &&
        CVPixelBufferIsPlanar(pixels) && CVPixelBufferGetPlaneCount(pixels) == 2 &&
        CVPixelBufferGetIOSurface(pixels);
}

static BOOL rdx_guest_video_is_supported(CVPixelBufferRef pixels) {
    return rdx_guest_video_is_bgra(pixels) || rdx_guest_video_is_nv12(pixels);
}

/* A +1 retain of `pixels` with its width and height, or NULL for an unsupported buffer. */
CVPixelBufferRef rdx_guest_video_retain(CVPixelBufferRef pixels, uint32_t *width, uint32_t *height) {
    if (!rdx_guest_video_is_supported(pixels) || !width || !height) return NULL;
    size_t w = CVPixelBufferGetWidth(pixels), h = CVPixelBufferGetHeight(pixels);
    if (w == 0 || h == 0 || w > UINT32_MAX || h > UINT32_MAX) return NULL;
    *width = (uint32_t)w;
    *height = (uint32_t)h;
    return CVPixelBufferRetain(pixels);
}

uint32_t rdx_guest_video_is_buffer_nv12(CVPixelBufferRef pixels) {
    return rdx_guest_video_is_nv12(pixels) ? 1 : 0;
}

static uint32_t rdx_guest_video_bgra_to_rgba(CVPixelBufferRef pixels, uint8_t *out, size_t capacity) {
    size_t width = CVPixelBufferGetWidth(pixels), height = CVPixelBufferGetHeight(pixels);
    if (width == 0 || height == 0 || capacity / 4 / width != height || capacity != width * height * 4) return 1;
    if (CVPixelBufferLockBaseAddress(pixels, kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess) return 1;
    vImage_Buffer source = {CVPixelBufferGetBaseAddress(pixels), height, width, CVPixelBufferGetBytesPerRow(pixels)};
    vImage_Buffer destination = {out, height, width, width * 4};
    /* Destination channel i is source channel map[i]: R, G, B from B, G, R; the copy mask's 0x1 is the last
       channel, alpha, which takes the background's 255. */
    static const uint8_t map[4] = {2, 1, 0, 3};
    static const Pixel_8888 opaque = {0, 0, 0, 255};
    vImage_Error error = source.data
        ? vImagePermuteChannelsWithMaskedInsert_ARGB8888(&source, &destination, map, 0x1, opaque, kvImageNoFlags)
        : kvImageNullPointerArgument;
    CVPixelBufferUnlockBaseAddress(pixels, kCVPixelBufferLock_ReadOnly);
    return error == kvImageNoError ? 0 : 1;
}

/* Copies the buffer's pixels as tightly packed RGBA, width * 4 bytes per row, every alpha 255. Supports both BGRA
   (one vImage pass) and 420v NV12 (converted to BGRA via VideoToolbox to preserve colour attachments, only on JPEG
   fallback). 0 on success; 1 on invalid capacity or read error. */
uint32_t rdx_guest_video_rgba(CVPixelBufferRef pixels, uint8_t *out, size_t capacity) {
    if (!out) return 1;
    if (rdx_guest_video_is_bgra(pixels)) {
        return rdx_guest_video_bgra_to_rgba(pixels, out, capacity);
    }
    if (!rdx_guest_video_is_nv12(pixels)) return 1;
    size_t width = CVPixelBufferGetWidth(pixels), height = CVPixelBufferGetHeight(pixels);
    if (width == 0 || height == 0 || capacity / 4 / width != height || capacity != width * height * 4) return 1;
    @autoreleasepool {
        NSDictionary *attributes = @{
            (id)kCVPixelBufferPixelFormatTypeKey: @(kCVPixelFormatType_32BGRA),
            (id)kCVPixelBufferWidthKey: @(width),
            (id)kCVPixelBufferHeightKey: @(height),
            (id)kCVPixelBufferIOSurfacePropertiesKey: @{},
        };
        CVPixelBufferRef bgra = NULL;
        if (CVPixelBufferCreate(kCFAllocatorDefault, width, height, kCVPixelFormatType_32BGRA,
                (__bridge CFDictionaryRef)attributes, &bgra) != kCVReturnSuccess || !bgra) {
            return 1;
        }
        VTPixelTransferSessionRef session = NULL;
        if (VTPixelTransferSessionCreate(kCFAllocatorDefault, &session) != noErr || !session) {
            CVPixelBufferRelease(bgra);
            return 1;
        }
        OSStatus transferred = VTPixelTransferSessionTransferImage(session, pixels, bgra);
        VTPixelTransferSessionInvalidate(session);
        CFRelease(session);
        uint32_t status = transferred == noErr ? rdx_guest_video_bgra_to_rgba(bgra, out, capacity) : 1;
        CVPixelBufferRelease(bgra);
        return status;
    }
}

/* A +1 pool of IOSurface-backed 420v NV12 or BGRA buffers of width x height, or NULL. Release it with
   CVPixelBufferPoolRelease. */
CVPixelBufferPoolRef rdx_guest_video_pool_create_format(uint32_t width, uint32_t height, uint32_t is_nv12) {
    if (width == 0 || height == 0) return NULL;
    @autoreleasepool {
        OSType format = is_nv12 ? kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange : kCVPixelFormatType_32BGRA;
        NSDictionary *attributes = @{
            (id)kCVPixelBufferPixelFormatTypeKey: @(format),
            (id)kCVPixelBufferWidthKey: @(width),
            (id)kCVPixelBufferHeightKey: @(height),
            (id)kCVPixelBufferIOSurfacePropertiesKey: @{},
        };
        CVPixelBufferPoolRef pool = NULL;
        if (CVPixelBufferPoolCreate(kCFAllocatorDefault, NULL, (__bridge CFDictionaryRef)attributes, &pool) !=
            kCVReturnSuccess)
            return NULL;
        return pool;
    }
}

/* A +1 pixel transfer session that scales BGRA directly into BT.709 / sRGB 420v NV12 in one GPU pass,
   averaging the source pixels each output pixel covers so that text stays legible when a picture shrinks, or NULL.
   Release it with VTPixelTransferSessionInvalidate and CFRelease (rdx_guest_video_scaler_release). */
VTPixelTransferSessionRef rdx_guest_video_scaler_create(void) {
    VTPixelTransferSessionRef session = NULL;
    if (VTPixelTransferSessionCreate(kCFAllocatorDefault, &session) != noErr || !session) return NULL;
    /* Best effort: a session that refuses a property falls back to its own default. */
    (void)VTSessionSetProperty(session, kVTPixelTransferPropertyKey_DownsamplingMode, kVTDownsamplingMode_Average);
    (void)VTSessionSetProperty(session, kVTPixelTransferPropertyKey_DestinationColorPrimaries,
        kCVImageBufferColorPrimaries_ITU_R_709_2);
    (void)VTSessionSetProperty(session, kVTPixelTransferPropertyKey_DestinationTransferFunction,
        kCVImageBufferTransferFunction_sRGB);
    (void)VTSessionSetProperty(session, kVTPixelTransferPropertyKey_DestinationYCbCrMatrix,
        kCVImageBufferYCbCrMatrix_ITU_R_709_2);
    return session;
}

void rdx_guest_video_scaler_release(VTPixelTransferSessionRef session) {
    if (!session) return;
    VTPixelTransferSessionInvalidate(session);
    CFRelease(session);
}

static void rdx_guest_video_tag_bt709_srgb(CVPixelBufferRef pixels) {
    CVBufferSetAttachment(pixels, kCVImageBufferColorPrimariesKey, kCVImageBufferColorPrimaries_ITU_R_709_2,
        kCVAttachmentMode_ShouldPropagate);
    CVBufferSetAttachment(pixels, kCVImageBufferTransferFunctionKey, kCVImageBufferTransferFunction_sRGB,
        kCVAttachmentMode_ShouldPropagate);
    CVBufferSetAttachment(pixels, kCVImageBufferYCbCrMatrixKey, kCVImageBufferYCbCrMatrix_ITU_R_709_2,
        kCVAttachmentMode_ShouldPropagate);
}

/* A +1 buffer of the pool holding `source` (420v NV12 or BGRA) scaled on the GPU, or NULL. When scaling into a 420v
   NV12 pool, matching BT.709 / sRGB CVBuffer attachments are applied before transfer (for transfer colour matching) and
   re-applied after transfer in case VideoToolbox overwrote them, so the encoder encodes without re-converting.
   Release it with CVPixelBufferRelease. */
CVPixelBufferRef rdx_guest_video_scale(VTPixelTransferSessionRef session, CVPixelBufferPoolRef pool,
    CVPixelBufferRef source) {
    if (!session || !pool || !rdx_guest_video_is_supported(source)) return NULL;
    CVPixelBufferRef pixels = NULL;
    if (CVPixelBufferPoolCreatePixelBuffer(kCFAllocatorDefault, pool, &pixels) != kCVReturnSuccess || !pixels)
        return NULL;
    BOOL output_nv12 = rdx_guest_video_is_nv12(pixels);
    if (output_nv12) {
        rdx_guest_video_tag_bt709_srgb(pixels);
    } else {
        CVBufferPropagateAttachments(source, pixels);
        if (!CVBufferHasAttachment(pixels, kCVImageBufferCGColorSpaceKey)) {
            CGColorSpaceRef srgb = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
            CVBufferSetAttachment(pixels, kCVImageBufferCGColorSpaceKey, srgb, kCVAttachmentMode_ShouldPropagate);
            CGColorSpaceRelease(srgb);
        }
    }
    if (VTPixelTransferSessionTransferImage(session, source, pixels) != noErr) {
        CVPixelBufferRelease(pixels);
        return NULL;
    }
    if (output_nv12) {
        rdx_guest_video_tag_bt709_srgb(pixels);
    }
    return pixels;
}

/* Standard CSS cursor keyword fast-path matching `rdx_guest::CursorKeyword` byte values (0..=13),
   -2 when the OS cursor is hidden (e.g. a fullscreen game hid it via CGDisplayHideCursor /
   NSCursor hide), or -1 when the current system cursor is custom (caller falls back to
   `rdx_cursor_sample` PNG). Main thread only. */
int32_t rdx_guest_cursor_keyword(void) {
    if (!NSThread.isMainThread) return -1;
    #pragma clang diagnostic push
    #pragma clang diagnostic ignored "-Wdeprecated-declarations"
    boolean_t cursor_visible = CGCursorIsVisible();
    #pragma clang diagnostic pop
    if (!cursor_visible) return -2; /* Hidden */
    @autoreleasepool {
        NSCursor *cursor = NSCursor.currentSystemCursor;
        if (!cursor) return -1;
        if ([cursor isEqual:NSCursor.arrowCursor]) return 0; /* Default */
        if ([cursor isEqual:NSCursor.IBeamCursor]) return 1; /* Text */
        if ([cursor isEqual:NSCursor.pointingHandCursor]) return 2; /* Pointer */
        if ([cursor isEqual:NSCursor.crosshairCursor]) return 3; /* Crosshair */
        if ([cursor isEqual:NSCursor.resizeLeftRightCursor] ||
            [cursor isEqual:NSCursor.resizeLeftCursor] ||
            [cursor isEqual:NSCursor.resizeRightCursor]) return 4; /* EwResize */
        if ([cursor isEqual:NSCursor.resizeUpDownCursor] ||
            [cursor isEqual:NSCursor.resizeUpCursor] ||
            [cursor isEqual:NSCursor.resizeDownCursor]) return 5; /* NsResize */
        if ([cursor isEqual:NSCursor.openHandCursor]) return 9; /* Grab */
        if ([cursor isEqual:NSCursor.closedHandCursor]) return 10; /* Grabbing */
        if ([cursor isEqual:NSCursor.operationNotAllowedCursor]) return 13; /* NotAllowed */
        return -1;
    }
}
