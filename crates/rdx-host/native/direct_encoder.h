#ifndef RDX_DIRECT_ENCODER_H
#define RDX_DIRECT_ENCODER_H
#include <CoreVideo/CoreVideo.h>
#include <stddef.h>
#include <stdint.h>
#ifdef __cplusplus
extern "C" {
#endif
typedef struct rdx_direct_encoder rdx_direct_encoder;
enum { RDX_DIRECT_ENCODER_OK = 0, RDX_DIRECT_ENCODER_INVALID = 1, RDX_DIRECT_ENCODER_UNAVAILABLE = 2,
       RDX_DIRECT_ENCODER_BUSY = 3, RDX_DIRECT_ENCODER_FAILED = 4 };
/* COMPANION: for as long as an encoding session is open, also keep one small H.264 session with default rate
   control open, which encodes one blank frame and is idle from then on (docs/direct.md §8.1). A host session
   without a WebRTC peer asks for it; beside a peer, libwebrtc's own encoder is such a session.
   CAVLC: ask every H.264 encoding session for CAVLC entropy coding instead of CABAC, best effort (docs/direct.md
   §8.1). HEVC has no CAVLC, and an HEVC session ignores the flag. */
enum { RDX_DIRECT_ENCODER_LOW_LATENCY_RC = 1u, RDX_DIRECT_ENCODER_COMPANION = 2u, RDX_DIRECT_ENCODER_CAVLC = 4u };
/* Output frame flag bits passed in `flags` to rdx_direct_encoder_output. */
enum { RDX_DIRECT_ENCODER_OUTPUT_KEY = 1, RDX_DIRECT_ENCODER_OUTPUT_RECOVERY = 2 };
/* The codec of a session (docs/direct.md §3.3, §8.1), numbered as the wire's codec ids: H.264 High, HEVC Main
   (4:2:0, 8 bits), or HEVC Main 4:4:4 (8 bits, BGRA capture only). Wire id 4 is reserved. The encoder codes
   Annex-B either way, with the parameter sets before every key frame. */
enum {
    RDX_DIRECT_ENCODER_CODEC_H264 = 1u,
    RDX_DIRECT_ENCODER_CODEC_HEVC = 2u,
    RDX_DIRECT_ENCODER_CODEC_HEVC_444 = 5u
};
/* Failure status of the watchdog: an encode without output for 500 ms (§8.7). VideoToolbox statuses are negative. */
#define RDX_DIRECT_ENCODER_STATUS_STALLED 1
typedef struct {
    uint32_t bitrate_bps;   /* 100000..=200000000 */
    uint32_t expected_fps;  /* 1..=240, a hint, held to the level's rate at the encoded size */
    uint32_t max_qp;        /* 0 none, else 1..=51 */
    uint32_t flags;         /* RDX_DIRECT_ENCODER_* */
    uint32_t codec;         /* RDX_DIRECT_ENCODER_CODEC_*: the first session's; set_codec changes it */
} rdx_direct_encoder_config;
/* On the encoder's output thread: one Annex-B access unit of `codec` (RDX_DIRECT_ENCODER_CODEC_*), valid only during
   the call. Every key frame carries its parameter sets first: SPS and PPS for H.264, VPS, SPS and PPS for HEVC.
   `flags` carries RDX_DIRECT_ENCODER_OUTPUT_KEY (bit 0) and RDX_DIRECT_ENCODER_OUTPUT_RECOVERY (bit 1, set on IDRs
   and on non-IDR LTR recovery P-frames). */
typedef void (*rdx_direct_encoder_output)(void *context, const uint8_t *data, size_t length, int32_t flags,
    int64_t capture_us, int64_t encoded_us, uint32_t width, uint32_t height, uint32_t codec);
/* A VideoToolbox failure or a stall; the encoder stops running until rdx_direct_encoder_set_running(encoder, 1). */
typedef void (*rdx_direct_encoder_failure)(void *context, int32_t status);
/* The admission gate (§7.4): nonzero when an encode may start. Called before every encode start; it must be fast and
   must not call into the encoder. */
typedef int32_t (*rdx_direct_encoder_admission)(void *context);
/* 1 when a hardware H.264 encoder session can be created; checked once per process, any thread. */
int32_t rdx_direct_encoder_available(void);
/* The codecs a hardware encoder session can be created for, as bits 1 << (codec - 1): bit 0 H.264, bit 1 HEVC,
   bit 4 HEVC 4:4:4. Checked once per process, any thread. */
uint32_t rdx_direct_encoder_codecs(void);
uint32_t rdx_direct_encoder_create(const rdx_direct_encoder_config *config, rdx_direct_encoder_output output,
    rdx_direct_encoder_failure failure, rdx_direct_encoder_admission admission, void *context,
    rdx_direct_encoder **encoder);
/* Any thread. Borrowed IOSurface-backed BGRA or 420v pixels (docs/direct.md §8.1), retained as needed; any other
   format is INVALID. Not running: kept as the newest buffer only.
   Running: encoded now when nothing is in flight and the gate is open, otherwise pending (replacing an older
   pending buffer). replaced_pending leaves out a replaced buffer that the frame-rate cap held or the closed gate
   refused (it waits for the pace) until an encode starts; one replaced before the gate was asked still counts. */
uint32_t rdx_direct_encoder_submit(rdx_direct_encoder *encoder, CVPixelBufferRef pixels, int64_t capture_us);
/* Any thread. Starts an encode of the pending buffer when running, nothing is in flight and the gate is open. */
uint32_t rdx_direct_encoder_kick(rdx_direct_encoder *encoder);
/* Running starts with a key frame from the newest buffer when there is one. Stopping waits for the in-flight frame and
   releases the VideoToolbox session; the newest buffer is kept. */
uint32_t rdx_direct_encoder_set_running(rdx_direct_encoder *encoder, int32_t running);
/* Any thread. Releases the newest buffer, and a pending one, so neither a refresh, a start nor copy_newest uses it
   until a new submit (the display-switch design, section 5, switch step 1). */
uint32_t rdx_direct_encoder_drop_newest(rdx_direct_encoder *encoder);
/* Re-encodes the newest buffer. BUSY while a frame is in flight or pending, while the gate is closed, when not running,
   or with no buffer. force_key makes it an IDR; while running, a key frame forced when busy or gated queues the
   newest buffer so it encodes as soon as the encoder is idle and admitted. */
uint32_t rdx_direct_encoder_refresh(rdx_direct_encoder *encoder, int32_t force_key);
/* Invalidates unacknowledged reference frames captured after acked_capture_us using VideoToolbox
   long-term reference / RPI when supported by hardware, falling back cleanly to a forced IDR
   when LTR is unavailable or no acknowledged LTR predates the loss. Any thread. */
uint32_t rdx_direct_encoder_invalidate_after(rdx_direct_encoder *encoder, int64_t acked_capture_us);
/* The codec of the sessions opened from now on, RDX_DIRECT_ENCODER_CODEC_*. An open session of another codec is
   closed before the next encode, whose output is then a key frame of the new codec. UNAVAILABLE for a codec this
   Mac has no hardware encoder for, INVALID for an unknown one; either leaves the codec as it was. */
uint32_t rdx_direct_encoder_set_codec(rdx_direct_encoder *encoder, uint32_t codec);
/* Applies from the next encode. max_qp 0 none, else 1..=51. */
uint32_t rdx_direct_encoder_set_rate(rdx_direct_encoder *encoder, uint32_t bitrate_bps, uint32_t expected_fps,
    uint32_t max_qp);
/* The frame-rate cap, 0 none, else 1..=240 encodes a second (quality controls, "Host actuators"). Encodes start at
   most that often on average and never closer than half an interval; a capture that comes earlier stays the pending
   buffer (a newer one replaces it, and that replacement is not counted in replaced_pending) and is encoded when the
   interval ends, with no key frame. A refresh within the interval is BUSY unless it forces a key frame. A picture
   too large for H.264 level 6.2 at the cap, or at 240 without one, is held to the rate the level allows its size
   (capture_level.h) the same way, keeping its size. */
uint32_t rdx_direct_encoder_set_max_fps(rdx_direct_encoder *encoder, uint32_t max_fps);
/* Copies the newest buffer as tightly packed BGRA (width * 4 bytes per row). INVALID with *width and *height set when
   capacity is too small; BUSY when there is no buffer or it is 420v, which only a session without a WebRTC peer
   submits and which never needs a resume frame. */
uint32_t rdx_direct_encoder_copy_newest(rdx_direct_encoder *encoder, uint8_t *out, size_t capacity,
    uint32_t *width, uint32_t *height, int64_t *capture_us);
/* Development fault injection only: from now on discard VideoToolbox outputs, so the watchdog fires (§8.7). */
uint32_t rdx_direct_encoder_inject_stall(rdx_direct_encoder *encoder);
typedef struct {
    uint64_t submitted, encoded, key_frames, replaced_pending, refreshes, failures, sessions, gate_closed, stalls;
    /* dropped: encodes that finished without output because rate control dropped the frame and that are not encoded
       again (a dropped key frame that was asked for is asked for again from the newest buffer, and not counted). */
    uint64_t dropped;
    /* companion: 1 when the newest encoding session that was opened got its companion session, else 0.
       cavlc: 1 when the newest encoding session that was opened took CAVLC entropy coding, else 0.
       nv12: 1 when the newest encode started from a 420v buffer, 0 from BGRA or before the first encode.
       codec: the RDX_DIRECT_ENCODER_CODEC_* of the newest encoding session that was opened, 0 before the first. */
    uint32_t encode_p50_us, encode_p90_us, encode_max_us, companion, cavlc, nv12, codec;
} rdx_direct_encoder_stats;
uint32_t rdx_direct_encoder_read_stats(rdx_direct_encoder *encoder, rdx_direct_encoder_stats *stats);
/* Stops, waits for output, releases every buffer. No callback runs after it returns. Accepts NULL. */
void rdx_direct_encoder_destroy(rdx_direct_encoder *encoder);
#ifdef __cplusplus
}
#endif
#endif
