#import "direct_encoder_testing.h"
#import "direct_encoder.h"
#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreText/CoreText.h>
#import <VideoToolbox/VideoToolbox.h>
#include <mach/mach_time.h>
#include <string.h>

enum { RDX_TEST_OK = 0, RDX_TEST_INVALID = 1, RDX_TEST_NO_PICTURE = 3, RDX_TEST_FAILED = 4 };
enum { RDX_TEST_MAX_DIMENSION = 8192 };

int64_t rdx_direct_encoder_test_now_us(void) {
    static mach_timebase_info_data_t timebase;
    if (timebase.denom == 0) mach_timebase_info(&timebase);
    return (int64_t)(mach_absolute_time() * timebase.numer / timebase.denom / 1000);
}

static void rdx_test_put(uint8_t *pixel, uint32_t rgb) {
    pixel[0] = (uint8_t)rgb;
    pixel[1] = (uint8_t)(rgb >> 8);
    pixel[2] = (uint8_t)(rgb >> 16);
    pixel[3] = 255;
}

CVPixelBufferRef rdx_direct_encoder_test_buffer(uint32_t width, uint32_t height, uint32_t rgb) {
    if (width == 0 || height == 0 || width > RDX_TEST_MAX_DIMENSION || height > RDX_TEST_MAX_DIMENSION) return NULL;
    NSDictionary *attributes = @{
        (id)kCVPixelBufferIOSurfacePropertiesKey: @{},
        (id)kCVPixelBufferPixelFormatTypeKey: @(kCVPixelFormatType_32BGRA),
    };
    CVPixelBufferRef pixels = NULL;
    if (CVPixelBufferCreate(kCFAllocatorDefault, width, height, kCVPixelFormatType_32BGRA,
            (__bridge CFDictionaryRef)attributes, &pixels) != kCVReturnSuccess) return NULL;
    CGColorSpaceRef srgb = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    CVBufferSetAttachment(pixels, kCVImageBufferCGColorSpaceKey, srgb, kCVAttachmentMode_ShouldPropagate);
    CGColorSpaceRelease(srgb);
    rdx_direct_encoder_test_fill(pixels, 0, 0, width, height, rgb);
    return pixels;
}

int32_t rdx_direct_encoder_test_probe_h264(void) {
    @autoreleasepool {
        NSDictionary *specification = @{
            (id)kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder: @YES,
            (id)kVTVideoEncoderSpecification_EnableLowLatencyRateControl: @YES,
        };
        VTCompressionSessionRef session = NULL;
        CVPixelBufferRef pixels = NULL;
        __block int32_t outputStatus = RDX_TEST_NO_PICTURE;
        OSStatus status = VTCompressionSessionCreate(kCFAllocatorDefault, 640, 400, kCMVideoCodecType_H264,
            (__bridge CFDictionaryRef)specification, NULL, kCFAllocatorDefault, NULL, NULL, &session);
        if (status == noErr) status = VTCompressionSessionPrepareToEncodeFrames(session);
        if (status == noErr) {
            pixels = rdx_direct_encoder_test_buffer(640, 400, 0xffffff);
            if (!pixels) status = RDX_TEST_FAILED;
        }
        if (status == noErr) {
            status = VTCompressionSessionEncodeFrameWithOutputHandler(session, pixels, CMTimeMake(0, 1),
                kCMTimeInvalid, NULL, NULL,
                ^(OSStatus callbackStatus, VTEncodeInfoFlags flags, CMSampleBufferRef sample) {
                    if (callbackStatus != noErr) {
                        outputStatus = callbackStatus;
                    } else if (sample && !(flags & kVTEncodeInfo_FrameDropped) &&
                        CMSampleBufferDataIsReady(sample) && CMSampleBufferGetTotalSampleSize(sample) > 0) {
                        outputStatus = noErr;
                    }
                });
        }
        if (status == noErr) status = VTCompressionSessionCompleteFrames(session, kCMTimeInvalid);
        if (status == noErr) status = outputStatus;
        if (session) {
            VTCompressionSessionInvalidate(session);
            CFRelease(session);
        }
        if (pixels) CVPixelBufferRelease(pixels);
        return status;
    }
}

/* BT.709 luma and colour differences of BGRA codes, in video range (16-235, 16-240). */
static double rdx_test_luma(const uint8_t *bgra) {
    return 0.2126 * bgra[2] + 0.7152 * bgra[1] + 0.0722 * bgra[0];
}

static uint8_t rdx_test_code(double value) {
    return (uint8_t)lround(value < 0 ? 0 : value > 255 ? 255 : value);
}

static void rdx_test_write_nv12(CVPixelBufferRef pixels, const uint8_t *bgra, size_t stride, size_t width,
    size_t height) {
    uint8_t *luma = CVPixelBufferGetBaseAddressOfPlane(pixels, 0), *chroma = CVPixelBufferGetBaseAddressOfPlane(pixels, 1);
    size_t lumaBytes = CVPixelBufferGetBytesPerRowOfPlane(pixels, 0);
    size_t chromaBytes = CVPixelBufferGetBytesPerRowOfPlane(pixels, 1);
    for (size_t row = 0; row < height; row++)
        for (size_t column = 0; column < width; column++)
            luma[row * lumaBytes + column] =
                rdx_test_code(16 + 219 * rdx_test_luma(bgra + row * stride + column * 4) / 255);
    for (size_t row = 0; row < height / 2; row++) {
        for (size_t column = 0; column < width / 2; column++) {
            double blue = 0, red = 0;
            for (size_t corner = 0; corner < 4; corner++) {
                const uint8_t *pixel = bgra + (row * 2 + corner / 2) * stride + (column * 2 + corner % 2) * 4;
                double y = rdx_test_luma(pixel);
                blue += (pixel[0] - y) / 1.8556 / 4;
                red += (pixel[2] - y) / 1.5748 / 4;
            }
            chroma[row * chromaBytes + column * 2] = rdx_test_code(128 + 224 * blue / 255);
            chroma[row * chromaBytes + column * 2 + 1] = rdx_test_code(128 + 224 * red / 255);
        }
    }
}

CVPixelBufferRef rdx_direct_encoder_test_nv12_buffer_from_bgra(uint32_t width, uint32_t height, const uint8_t *bgra,
    size_t stride) {
    if (!bgra || width == 0 || height == 0 || width % 2 || height % 2 || width > RDX_TEST_MAX_DIMENSION ||
        height > RDX_TEST_MAX_DIMENSION) return NULL;
    NSDictionary *attributes = @{(id)kCVPixelBufferIOSurfacePropertiesKey: @{}};
    CVPixelBufferRef pixels = NULL;
    if (CVPixelBufferCreate(kCFAllocatorDefault, width, height, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
            (__bridge CFDictionaryRef)attributes, &pixels) != kCVReturnSuccess) return NULL;
    CVBufferSetAttachment(pixels, kCVImageBufferYCbCrMatrixKey, kCVImageBufferYCbCrMatrix_ITU_R_709_2,
        kCVAttachmentMode_ShouldPropagate);
    CVBufferSetAttachment(pixels, kCVImageBufferColorPrimariesKey, kCVImageBufferColorPrimaries_ITU_R_709_2,
        kCVAttachmentMode_ShouldPropagate);
    CVBufferSetAttachment(pixels, kCVImageBufferTransferFunctionKey, kCVImageBufferTransferFunction_sRGB,
        kCVAttachmentMode_ShouldPropagate);
    if (rdx_direct_encoder_test_write_bgra(pixels, bgra, stride) != RDX_TEST_OK) {
        CVPixelBufferRelease(pixels);
        return NULL;
    }
    return pixels;
}

uint32_t rdx_direct_encoder_test_write_bgra(CVPixelBufferRef pixels, const uint8_t *bgra, size_t stride) {
    if (!pixels || !bgra) return RDX_TEST_INVALID;
    size_t width = CVPixelBufferGetWidth(pixels), height = CVPixelBufferGetHeight(pixels);
    if (stride < width * 4) return RDX_TEST_INVALID;
    if (CVPixelBufferLockBaseAddress(pixels, 0) != kCVReturnSuccess) return RDX_TEST_FAILED;
    if (CVPixelBufferGetPixelFormatType(pixels) == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange) {
        rdx_test_write_nv12(pixels, bgra, stride, width, height);
        CVPixelBufferUnlockBaseAddress(pixels, 0);
        return RDX_TEST_OK;
    }
    uint8_t *base = CVPixelBufferGetBaseAddress(pixels);
    size_t rowBytes = CVPixelBufferGetBytesPerRow(pixels);
    for (size_t row = 0; row < height; row++) memcpy(base + row * rowBytes, bgra + row * stride, width * 4);
    CVPixelBufferUnlockBaseAddress(pixels, 0);
    return RDX_TEST_OK;
}

CVPixelBufferRef rdx_direct_encoder_test_buffer_from_bgra(uint32_t width, uint32_t height, const uint8_t *bgra,
    size_t stride) {
    if (!bgra) return NULL;
    CVPixelBufferRef pixels = rdx_direct_encoder_test_buffer(width, height, 0);
    if (pixels && rdx_direct_encoder_test_write_bgra(pixels, bgra, stride) != RDX_TEST_OK) {
        CVPixelBufferRelease(pixels);
        return NULL;
    }
    return pixels;
}

uint32_t rdx_direct_encoder_test_fill(CVPixelBufferRef pixels, uint32_t x, uint32_t y, uint32_t width,
    uint32_t height, uint32_t rgb) {
    if (!pixels) return RDX_TEST_INVALID;
    size_t bufferWidth = CVPixelBufferGetWidth(pixels), bufferHeight = CVPixelBufferGetHeight(pixels);
    size_t right = MIN((size_t)x + width, bufferWidth), bottom = MIN((size_t)y + height, bufferHeight);
    if (CVPixelBufferLockBaseAddress(pixels, 0) != kCVReturnSuccess) return RDX_TEST_FAILED;
    uint8_t *base = CVPixelBufferGetBaseAddress(pixels);
    size_t rowBytes = CVPixelBufferGetBytesPerRow(pixels);
    for (size_t row = y; row < bottom; row++)
        for (size_t column = x; column < right; column++) rdx_test_put(base + row * rowBytes + column * 4, rgb);
    CVPixelBufferUnlockBaseAddress(pixels, 0);
    return RDX_TEST_OK;
}

uint32_t rdx_direct_encoder_test_draw_text(CVPixelBufferRef pixels, double x, double y, double point_size,
    const char *utf8, uint32_t rgb) {
    if (!pixels || !utf8 || !(point_size > 0)) return RDX_TEST_INVALID;
    NSString *text = [NSString stringWithUTF8String:utf8];
    if (!text) return RDX_TEST_INVALID;
    if (CVPixelBufferLockBaseAddress(pixels, 0) != kCVReturnSuccess) return RDX_TEST_FAILED;
    size_t width = CVPixelBufferGetWidth(pixels), height = CVPixelBufferGetHeight(pixels);
    CGColorSpaceRef srgb = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    CGContextRef context = CGBitmapContextCreate(CVPixelBufferGetBaseAddress(pixels), width, height, 8,
        CVPixelBufferGetBytesPerRow(pixels), srgb,
        (CGBitmapInfo)kCGImageAlphaPremultipliedFirst | kCGBitmapByteOrder32Little);
    uint32_t result = RDX_TEST_FAILED;
    if (context) {
        CTFontRef font = CTFontCreateUIFontForLanguage(kCTFontUIFontSystem, point_size, NULL);
        CGFloat components[] = {((rgb >> 16) & 255) / 255.0, ((rgb >> 8) & 255) / 255.0, (rgb & 255) / 255.0, 1};
        CGColorRef color = CGColorCreate(srgb, components);
        NSDictionary *attributes = @{(id)kCTFontAttributeName: (__bridge id)font,
            (id)kCTForegroundColorAttributeName: (__bridge id)color};
        NSAttributedString *string = [[NSAttributedString alloc] initWithString:text attributes:attributes];
        CTLineRef line = CTLineCreateWithAttributedString((__bridge CFAttributedStringRef)string);
        CGContextSetShouldAntialias(context, true);
        /* CoreGraphics counts rows from the bottom; place the baseline one ascent below the top. */
        CGContextSetTextPosition(context, x, (double)height - y - CTFontGetAscent(font));
        CTLineDraw(line, context);
        CGContextFlush(context);
        CFRelease(line);
        CGColorRelease(color);
        CFRelease(font);
        CGContextRelease(context);
        result = RDX_TEST_OK;
    }
    CGColorSpaceRelease(srgb);
    CVPixelBufferUnlockBaseAddress(pixels, 0);
    return result;
}

/* The responder's fixed-seed xorshift generator. */
static uint32_t rdx_test_next_random(uint32_t *state) {
    uint32_t value = *state;
    value ^= value << 13;
    value ^= value >> 17;
    value ^= value << 5;
    return *state = value;
}

/* One line of random words in random colours, filling the columns the way the responder does. */
static NSAttributedString *rdx_test_code_line(uint32_t *state, size_t columns, NSFont *font, NSArray *colours) {
    static const char alphabet[] =
        "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789{}()[];:.,=+-*/<>_";
    enum { MAX_WORD = 10 };
    NSMutableAttributedString *line = [NSMutableAttributedString new];
    for (size_t used = 0; used + MAX_WORD + 1 <= columns;) {
        char word[MAX_WORD + 2] = {0};
        size_t length = 1 + rdx_test_next_random(state) % MAX_WORD;
        for (size_t index = 0; index < length; index++)
            word[index] = alphabet[rdx_test_next_random(state) % (sizeof alphabet - 1)];
        word[length] = ' ';
        used += length + 1;
        id colour = colours[rdx_test_next_random(state) % colours.count];
        [line appendAttributedString:[[NSAttributedString alloc] initWithString:@(word)
            attributes:@{(id)kCTFontAttributeName: font, (id)kCTForegroundColorAttributeName: colour}]];
    }
    return line;
}

uint32_t rdx_direct_encoder_test_render_code_page(uint8_t *bgra, uint32_t width, uint32_t height, size_t stride,
    double scale, uint32_t seed) {
    enum { LINE_HEIGHT = 14, INDENT = 16 };
    if (!bgra || width == 0 || height == 0 || stride < (size_t)width * 4 || !(scale > 0)) return RDX_TEST_INVALID;
    CGColorSpaceRef srgb = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    CGContextRef context = CGBitmapContextCreate(bgra, width, height, 8, stride, srgb,
        (CGBitmapInfo)kCGImageAlphaPremultipliedFirst | kCGBitmapByteOrder32Little);
    if (!context) {
        CGColorSpaceRelease(srgb);
        return RDX_TEST_FAILED;
    }
    @autoreleasepool {
        NSFont *font = [NSFont monospacedSystemFontOfSize:11 weight:NSFontWeightRegular];
        CGFloat advance = [@"0" sizeWithAttributes:@{NSFontAttributeName: font}].width;
        CGFloat rgb[][3] = {{0, 0, 0}, {0.1, 0.2, 0.7}, {0.6, 0.1, 0.1}, {0.1, 0.45, 0.15}, {0.45, 0.15, 0.55}};
        NSMutableArray *colours = [NSMutableArray array];
        for (size_t index = 0; index < sizeof rgb / sizeof rgb[0]; index++) {
            CGFloat components[] = {rgb[index][0], rgb[index][1], rgb[index][2], 1};
            [colours addObject:(__bridge_transfer id)CGColorCreate(srgb, components)];
        }
        CGContextSetRGBFillColor(context, 1, 1, 1, 1);
        CGContextFillRect(context, CGRectMake(0, 0, width, height));
        CGContextScaleCTM(context, scale, scale);
        CGSize points = CGSizeMake(width / scale, height / scale);
        uint32_t state = seed ? seed : 1;
        /* CoreGraphics counts from the bottom, like the responder's unflipped context. */
        for (CGFloat baseline = points.height - LINE_HEIGHT; baseline > 0; baseline -= LINE_HEIGHT) {
            CGFloat indent = (rdx_test_next_random(&state) % 6) * INDENT;
            size_t columns = (size_t)((points.width - indent) / advance);
            NSAttributedString *text = rdx_test_code_line(&state, columns, font, colours);
            CTLineRef line = CTLineCreateWithAttributedString((__bridge CFAttributedStringRef)text);
            CGContextSetTextPosition(context, indent, baseline);
            CTLineDraw(line, context);
            CFRelease(line);
        }
        CGContextFlush(context);
    }
    CGContextRelease(context);
    CGColorSpaceRelease(srgb);
    return RDX_TEST_OK;
}

struct rdx_direct_encoder_test_decoder {
    uint32_t codec, outputFormat;
    VTDecompressionSessionRef session;
    CMVideoFormatDescriptionRef format;
    /* The parameter sets the open session was made from: VPS (HEVC only), SPS and PPS. */
    CFDataRef vps, sps, pps;
    CVPixelBufferRef picture;
    OSStatus status;
};

static void rdx_test_decoded(void *refcon, void *frameRefcon, OSStatus status, VTDecodeInfoFlags flags,
    CVImageBufferRef image, CMTime presentation, CMTime duration) {
    (void)frameRefcon;
    (void)flags;
    (void)presentation;
    (void)duration;
    rdx_direct_encoder_test_decoder *decoder = refcon;
    decoder->status = status;
    if (status == noErr && image) {
        if (decoder->picture) CVPixelBufferRelease(decoder->picture);
        decoder->picture = CVPixelBufferRetain(image);
    }
}

rdx_direct_encoder_test_decoder *rdx_direct_encoder_test_decoder_create(uint32_t codec, uint32_t output_format) {
    if (output_format != RDX_DIRECT_ENCODER_TEST_DECODE_BGRA && output_format != RDX_DIRECT_ENCODER_TEST_DECODE_420V)
        return NULL;
    if (codec != RDX_DIRECT_ENCODER_CODEC_H264 && codec != RDX_DIRECT_ENCODER_CODEC_HEVC) return NULL;
    rdx_direct_encoder_test_decoder *decoder = calloc(1, sizeof(*decoder));
    if (!decoder) return NULL;
    decoder->codec = codec;
    decoder->outputFormat = output_format;
    return decoder;
}

static void rdx_test_close_session(rdx_direct_encoder_test_decoder *decoder) {
    if (decoder->session) {
        VTDecompressionSessionInvalidate(decoder->session);
        CFRelease(decoder->session);
        decoder->session = NULL;
    }
    if (decoder->format) CFRelease(decoder->format);
    decoder->format = NULL;
}

void rdx_direct_encoder_test_decoder_destroy(rdx_direct_encoder_test_decoder *decoder) {
    if (!decoder) return;
    rdx_test_close_session(decoder);
    if (decoder->picture) CVPixelBufferRelease(decoder->picture);
    if (decoder->vps) CFRelease(decoder->vps);
    if (decoder->sps) CFRelease(decoder->sps);
    if (decoder->pps) CFRelease(decoder->pps);
    free(decoder);
}

static void rdx_test_keep(CFDataRef *slot, NSData *data) {
    if (*slot) CFRelease(*slot);
    *slot = data ? (__bridge_retained CFDataRef)data : NULL;
}

/* Opens a session for new parameter sets: SPS and PPS for H.264, VPS, SPS and PPS for HEVC. */
static OSStatus rdx_test_open_session(rdx_direct_encoder_test_decoder *decoder, NSData *vps, NSData *sps,
    NSData *pps) {
    BOOL hevc = decoder->codec == RDX_DIRECT_ENCODER_CODEC_HEVC;
    BOOL same = decoder->session && [sps isEqualToData:(__bridge NSData *)decoder->sps] &&
        [pps isEqualToData:(__bridge NSData *)decoder->pps] &&
        (!hevc || [vps isEqualToData:(__bridge NSData *)decoder->vps]);
    if (same) return noErr;
    rdx_test_close_session(decoder);
    OSStatus status;
    if (hevc) {
        const uint8_t *sets[] = {vps.bytes, sps.bytes, pps.bytes};
        const size_t sizes[] = {vps.length, sps.length, pps.length};
        status = CMVideoFormatDescriptionCreateFromHEVCParameterSets(kCFAllocatorDefault, 3, sets, sizes, 4, NULL,
            &decoder->format);
    } else {
        const uint8_t *sets[] = {sps.bytes, pps.bytes};
        const size_t sizes[] = {sps.length, pps.length};
        status = CMVideoFormatDescriptionCreateFromH264ParameterSets(kCFAllocatorDefault, 2, sets, sizes, 4,
            &decoder->format);
    }
    if (status != noErr) return status;
    OSType pixelFormat = decoder->outputFormat == RDX_DIRECT_ENCODER_TEST_DECODE_BGRA
        ? kCVPixelFormatType_32BGRA : kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
    NSDictionary *attributes = @{(id)kCVPixelBufferPixelFormatTypeKey: @(pixelFormat)};
    VTDecompressionOutputCallbackRecord callback = {rdx_test_decoded, decoder};
    status = VTDecompressionSessionCreate(kCFAllocatorDefault, decoder->format, NULL,
        (__bridge CFDictionaryRef)attributes, &callback, &decoder->session);
    if (status != noErr) return status;
    rdx_test_keep(&decoder->vps, vps);
    rdx_test_keep(&decoder->sps, sps);
    rdx_test_keep(&decoder->pps, pps);
    return noErr;
}

/* Splits an Annex-B unit into its parameter sets and a length-prefixed sample of the other NAL units. H.264 types are
   the header's low 5 bits (7 SPS, 8 PPS, 9 delimiter); HEVC types bits 1-6 of the first of two header bytes (32 VPS,
   33 SPS, 34 PPS, 35 delimiter). */
static BOOL rdx_test_split(BOOL hevc, const uint8_t *data, size_t length, NSData **vps, NSData **sps, NSData **pps,
    NSMutableData *sample) {
    size_t at = 0;
    while (at + 3 <= length && !(data[at] == 0 && data[at + 1] == 0 && data[at + 2] == 1)) at++;
    while (at + 3 <= length) {
        size_t start = at + 3, end = start;
        while (end + 3 <= length && !(data[end] == 0 && data[end + 1] == 0 && data[end + 2] == 1)) end++;
        if (end + 3 > length) end = length;
        size_t next = end;
        while (end > start && data[end - 1] == 0) end--;
        if (end == start) return NO;
        NSData *unit = [NSData dataWithBytes:data + start length:end - start];
        uint8_t type = hevc ? (data[start] >> 1) & 0x3f : data[start] & 0x1f;
        if (hevc ? type == 32 : NO) *vps = unit;
        else if (type == (hevc ? 33 : 7)) *sps = unit;
        else if (type == (hevc ? 34 : 8)) *pps = unit;
        else if (type != (hevc ? 35 : 9)) {
            uint32_t size = CFSwapInt32HostToBig((uint32_t)unit.length);
            [sample appendBytes:&size length:4];
            [sample appendData:unit];
        }
        at = next;
    }
    return sample.length > 0;
}

static uint32_t rdx_test_copy_picture(CVPixelBufferRef picture, uint32_t outputFormat, uint8_t *out,
    size_t capacity, uint32_t *width, uint32_t *height) {
    size_t w = CVPixelBufferGetWidth(picture), h = CVPixelBufferGetHeight(picture);
    *width = (uint32_t)w;
    *height = (uint32_t)h;
    BOOL bgra = outputFormat == RDX_DIRECT_ENCODER_TEST_DECODE_BGRA;
    size_t chromaRows = (h + 1) / 2, chromaBytes = (w + 1) / 2 * 2;
    size_t needed = bgra ? w * h * 4 : w * h + chromaBytes * chromaRows;
    if (!out || capacity < needed) return RDX_TEST_INVALID;
    if (CVPixelBufferLockBaseAddress(picture, kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess) return RDX_TEST_FAILED;
    if (bgra) {
        const uint8_t *base = CVPixelBufferGetBaseAddress(picture);
        size_t rowBytes = CVPixelBufferGetBytesPerRow(picture);
        for (size_t row = 0; row < h; row++) memcpy(out + row * w * 4, base + row * rowBytes, w * 4);
    } else {
        const uint8_t *luma = CVPixelBufferGetBaseAddressOfPlane(picture, 0);
        const uint8_t *chroma = CVPixelBufferGetBaseAddressOfPlane(picture, 1);
        size_t lumaBytes = CVPixelBufferGetBytesPerRowOfPlane(picture, 0);
        size_t chromaRowBytes = CVPixelBufferGetBytesPerRowOfPlane(picture, 1);
        for (size_t row = 0; row < h; row++) memcpy(out + row * w, luma + row * lumaBytes, w);
        for (size_t row = 0; row < chromaRows; row++)
            memcpy(out + w * h + row * chromaBytes, chroma + row * chromaRowBytes, chromaBytes);
    }
    CVPixelBufferUnlockBaseAddress(picture, kCVPixelBufferLock_ReadOnly);
    return RDX_TEST_OK;
}

uint32_t rdx_direct_encoder_test_decode(rdx_direct_encoder_test_decoder *decoder, const uint8_t *data,
    size_t length, uint8_t *out, size_t capacity, uint32_t *width, uint32_t *height) {
    if (!decoder || !data || !length || !width || !height) return RDX_TEST_INVALID;
    @autoreleasepool {
        BOOL hevc = decoder->codec == RDX_DIRECT_ENCODER_CODEC_HEVC;
        NSData *vps = (__bridge NSData *)decoder->vps, *sps = (__bridge NSData *)decoder->sps,
            *pps = (__bridge NSData *)decoder->pps;
        NSMutableData *sample = [NSMutableData data];
        if (!rdx_test_split(hevc, data, length, &vps, &sps, &pps, sample) || !sps || !pps || (hevc && !vps))
            return RDX_TEST_INVALID;
        if (rdx_test_open_session(decoder, vps, sps, pps) != noErr) return RDX_TEST_FAILED;
        CMBlockBufferRef block = NULL;
        OSStatus status = CMBlockBufferCreateWithMemoryBlock(kCFAllocatorDefault, NULL, sample.length,
            kCFAllocatorDefault, NULL, 0, sample.length, kCMBlockBufferAssureMemoryNowFlag, &block);
        if (status == noErr) status = CMBlockBufferReplaceDataBytes(sample.bytes, block, 0, sample.length);
        CMSampleBufferRef buffer = NULL;
        size_t sampleSize = sample.length;
        if (status == noErr)
            status = CMSampleBufferCreateReady(kCFAllocatorDefault, block, decoder->format, 1, 0, NULL, 1,
                &sampleSize, &buffer);
        if (block) CFRelease(block);
        if (status != noErr) return RDX_TEST_FAILED;
        if (decoder->picture) CVPixelBufferRelease(decoder->picture);
        decoder->picture = NULL;
        decoder->status = noErr;
        status = VTDecompressionSessionDecodeFrame(decoder->session, buffer, 0, NULL, NULL);
        if (status == noErr) status = VTDecompressionSessionWaitForAsynchronousFrames(decoder->session);
        CFRelease(buffer);
        if (status != noErr || decoder->status != noErr) return RDX_TEST_FAILED;
        if (!decoder->picture) return RDX_TEST_NO_PICTURE;
        return rdx_test_copy_picture(decoder->picture, decoder->outputFormat, out, capacity, width, height);
    }
}
