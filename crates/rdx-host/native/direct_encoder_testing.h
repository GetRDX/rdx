#ifndef RDX_DIRECT_ENCODER_TESTING_H
#define RDX_DIRECT_ENCODER_TESTING_H
#include <CoreVideo/CoreVideo.h>
#include <stddef.h>
#include <stdint.h>
#ifdef __cplusplus
extern "C" {
#endif
/* Development builds only: synthetic capture buffers and a VideoToolbox decoder for the Direct encoder's tests and
   probe. Colours are 0xRRGGBB. */

/* An IOSurface-backed 32BGRA buffer tagged sRGB like ScreenCaptureKit's, filled with one colour. NULL on failure;
   release it with CVPixelBufferRelease. */
CVPixelBufferRef rdx_direct_encoder_test_buffer(uint32_t width, uint32_t height, uint32_t rgb);
/* The same, holding a copy of BGRA rows. */
CVPixelBufferRef rdx_direct_encoder_test_buffer_from_bgra(uint32_t width, uint32_t height, const uint8_t *bgra,
    size_t stride);
/* An IOSurface-backed 420v buffer holding BGRA rows converted through the BT.709 matrix into video range, chroma
   averaged over each 2x2 block, and tagged as capture tags its 420v samples (BT.709 matrix and primaries, sRGB
   transfer function, docs/direct.md §8.2). Even dimensions only. */
CVPixelBufferRef rdx_direct_encoder_test_nv12_buffer_from_bgra(uint32_t width, uint32_t height, const uint8_t *bgra,
    size_t stride);
/* Replaces a buffer's pixels with BGRA rows of the same size, converted as above when it is a 420v buffer. 0 on
   success. */
uint32_t rdx_direct_encoder_test_write_bgra(CVPixelBufferRef pixels, const uint8_t *bgra, size_t stride);
/* Fills a rectangle, clipped to the buffer. 0 on success. */
uint32_t rdx_direct_encoder_test_fill(CVPixelBufferRef pixels, uint32_t x, uint32_t y, uint32_t width,
    uint32_t height, uint32_t rgb);
/* Draws one antialiased line of UTF-8 text with CoreGraphics; (x, y) is the top left in pixels. 0 on success. */
uint32_t rdx_direct_encoder_test_draw_text(CVPixelBufferRef pixels, double x, double y, double point_size,
    const char *utf8, uint32_t rgb);
/* Renders the latency bench's dense code-like text page (scripts/latency/responder.m's text pattern: 11 pt monospaced
   words in five colours on 14 pt lines, white paper) into BGRA rows at `scale` pixels per point, from `seed`.
   0 on success. */
uint32_t rdx_direct_encoder_test_render_code_page(uint8_t *bgra, uint32_t width, uint32_t height, size_t stride,
    double scale, uint32_t seed);
/* The host clock in microseconds (the clock of the encoder's timestamps). */
int64_t rdx_direct_encoder_test_now_us(void);
/* Proves that this process can produce one frame through accelerated low-latency H.264. Returns an OSStatus or a
   RDX_TEST_* status. */
int32_t rdx_direct_encoder_test_probe_h264(void);

typedef struct rdx_direct_encoder_test_decoder rdx_direct_encoder_test_decoder;
enum { RDX_DIRECT_ENCODER_TEST_DECODE_BGRA = 0, RDX_DIRECT_ENCODER_TEST_DECODE_420V = 1 };
/* codec is an RDX_DIRECT_ENCODER_CODEC_* of direct_encoder.h. */
rdx_direct_encoder_test_decoder *rdx_direct_encoder_test_decoder_create(uint32_t codec, uint32_t output_format);
/* Decodes one Annex-B access unit through VTDecompressionSession and copies the picture out tightly packed: BGRA as
   width * 4 bytes per row, or 420v as the luma plane followed by the interleaved chroma plane. 0 on success; 1 when
   capacity is too small (with *width and *height set) or the unit is malformed; 3 when no picture was produced;
   4 when VideoToolbox failed. */
uint32_t rdx_direct_encoder_test_decode(rdx_direct_encoder_test_decoder *decoder, const uint8_t *data,
    size_t length, uint8_t *out, size_t capacity, uint32_t *width, uint32_t *height);
void rdx_direct_encoder_test_decoder_destroy(rdx_direct_encoder_test_decoder *decoder);
#ifdef __cplusplus
}
#endif
#endif
