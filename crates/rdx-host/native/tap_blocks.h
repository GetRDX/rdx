#ifndef RDX_TAP_BLOCKS_H
#define RDX_TAP_BLOCKS_H
#include <CoreAudio/CoreAudioTypes.h>
#include <stddef.h>
#include <stdint.h>
#ifdef __cplusplus
extern "C" {
#endif

/* The Core Audio tap's sound as capture hands it on (issue 171; docs/macos-host.md, "System
   sound from a Core Audio tap"): the tap's IO buffers, in the tap's own format (linear PCM,
   two channels, at the device's rate), converted to 48 kHz stereo PCM16 and cut into 10 ms
   blocks of 960 interleaved samples, the block ScreenCaptureKit's sound is handed on in.

   Each block is stamped with its first sample's time in microseconds on the host clock (the
   clock of rdx_desktop_host_time_us), taken from the IO buffer that holds that sample: its host
   time plus the sample's offset in it at the device's rate, so the stamps follow the host clock
   and do not drift with the frame count. A rate other than 48 kHz is converted with zero
   latency alignment (output sample n lies at input time n / 48000 s of the run).

   A buffer continues the run when its sample time is the previous buffer's plus its frames,
   within half a frame; any other starts a new run: the part block is dropped and the converter
   starts afresh. A block stamped no later than the last one handed on is dropped, so the stamps
   only rise. One thread at a time. */
typedef struct rdx_tap_blocks rdx_tap_blocks;
/* Samples are borrowed until return. */
typedef void (*rdx_tap_block_sink)(void *context, const int16_t *samples, size_t sample_count,
    int64_t timestamp_us);
enum { RDX_TAP_BLOCKS_OK = 0, RDX_TAP_BLOCKS_INVALID = 1, RDX_TAP_BLOCKS_FAILED = 2 };

/* NULL for a format that is not packed linear PCM of exactly two channels at 8 to 384 kHz, or
   that the converter does not take. */
rdx_tap_blocks *rdx_tap_blocks_create(const AudioStreamBasicDescription *format);
/* One IO buffer of frames, with its first frame's host time (> 0) and sample time. INVALID,
   with nothing handed on and the run unchanged, when the buffers do not hold frames of the
   format; FAILED when the converter fails, after which the next buffer starts a new run. */
uint32_t rdx_tap_blocks_push(rdx_tap_blocks *blocks, const AudioBufferList *buffers,
    uint32_t frames, int64_t host_us, double sample_time, rdx_tap_block_sink sink, void *context);
/* The next buffer starts a new run. */
void rdx_tap_blocks_restart(rdx_tap_blocks *blocks);
/* The tap's format changed (a new rate on the same device, or a new device): the converter is
   made again for `format` and the next buffer starts a new run; the stamps still only rise.
   INVALID for a format create refuses, FAILED when no converter could be made: either way the
   blocks keep the format and converter they had. */
uint32_t rdx_tap_blocks_set_format(rdx_tap_blocks *blocks, const AudioStreamBasicDescription *format);
void rdx_tap_blocks_destroy(rdx_tap_blocks *blocks);

#ifdef __cplusplus
}
#endif
#endif
