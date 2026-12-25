#ifndef RDX_AUDIO_TAP_H
#define RDX_AUDIO_TAP_H
#include <dispatch/dispatch.h>
#include <stdint.h>
#include "tap_blocks.h"
#ifdef __cplusplus
extern "C" {
#endif

/* This Mac's sound from a Core Audio process tap (issue 171; docs/macos-host.md, "System sound
   from a Core Audio tap"): a private global stereo tap that leaves out this process's own sound,
   in a private aggregate device (clocked by the default output device when it has no input
   streams, or tap-only when it also records so its microphone is never opened), read by an IO
   block on a serial queue of its own and cut into 10 ms blocks (tap_blocks.h). macOS 14.2 and
   later, and development hosts only: build.rs leaves this file out of a release host.

   When the default output device or the tap's format changes (a new rate on the same device,
   seen through the tap's format or the aggregate device's nominal rate, and checked once more
   after the listeners are in place), the aggregate device is made again at the tap's format as
   it is then (`tap_rebuilt`). Any failure stops the sound (`tap_failed`) until a later change.
   A buffer the blocks refuse is dropped; the first refusal is logged with its reason
   (`tap_refused`).

   It needs the System Audio Recording permission, which no public call checks or asks for: the
   first start may ask macOS, and a refused or unanswered permission is believed to give silence,
   which the tap counts and logs (`tap_silent`) but cannot tell from a Mac that plays nothing. */

/* Why a start gave no tap; rdx_audio_tap_reason gives the capture log's word for each. */
enum {
    RDX_AUDIO_TAP_STARTED = 0,
    RDX_AUDIO_TAP_UNSUPPORTED_OS = 1,
    /* The bundle has no NSAudioCaptureUsageDescription, without which macOS may refuse the tap
       or end the process. */
    RDX_AUDIO_TAP_NO_USAGE_DESCRIPTION = 2,
    /* This process has no Core Audio process object, so its own sound could not be left out. */
    RDX_AUDIO_TAP_SELF_UNKNOWN = 3,
    RDX_AUDIO_TAP_CREATE = 4,
    RDX_AUDIO_TAP_FORMAT = 5,
    RDX_AUDIO_TAP_NO_OUTPUT_DEVICE = 6,
    /* Retired: output devices that also record now use a tap-only aggregate device. Kept for
       stable enum numbering and log decoding. */
    RDX_AUDIO_TAP_OUTPUT_HAS_INPUT = 7,
    RDX_AUDIO_TAP_AGGREGATE = 8,
    RDX_AUDIO_TAP_IO = 9,
    /* Not a start's answer: the capture that waited for one gave up (desktop_capture.m). */
    RDX_AUDIO_TAP_TIMEOUT = 10,
};

typedef struct rdx_audio_tap rdx_audio_tap;

/* Blocks the calling thread while Core Audio sets the tap up: never call it on the main thread.
   On STARTED, *tap is a running tap that hands nothing on until rdx_audio_tap_hand_on; on any
   other answer *tap is NULL, nothing is left behind, and *status holds the failed call's
   OSStatus (0 when no call failed). sink runs on the tap's own serial queue with context, with
   timestamps that only rise for the tap's whole life, also across a change of output device or
   of format. */
uint32_t rdx_audio_tap_start(rdx_tap_block_sink sink, void *context, rdx_audio_tap **tap,
    int32_t *status);
/* From here on the tap hands its blocks to its sink. Any thread. */
void rdx_audio_tap_hand_on(rdx_audio_tap *tap);
/* What a closed tap says: interrupted is 1 when its sound stopped after it started
   (`tap_paused`, `tap_failed`), also when a later change resumed it, and 0 otherwise. It is
   read after every rebuild already queued has run, so a change still running at close counts. */
typedef void (^rdx_audio_tap_closed)(int32_t interrupted);
/* Any thread, never blocks: the tap hands nothing on from here, stops its IO and removes its
   device and itself on a queue of its own, logs its totals, and then calls done (when not NULL)
   on that queue. Once done runs, the sink is never called again. The handle is freed. A NULL
   tap calls done at once with 0. */
void rdx_audio_tap_close(rdx_audio_tap *tap, rdx_audio_tap_closed done);
/* The capture log's word for a start's answer. */
const char *rdx_audio_tap_reason(uint32_t result);

#ifdef __cplusplus
}
#endif
#endif
