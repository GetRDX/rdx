/* A session's sound output and optional duplex microphone capture on macOS:
 * - Mic OFF (default): output-only default-output audio unit (AUHAL), preserving AirPods
 *   stereo A2DP and showing no microphone indicator.
 * - Mic ON: single duplex VoiceProcessingIO audio unit where Bus 0 renders host playback
 *   (48 kHz stereo f32) via rdx_viewer_audio_render and Bus 1 captures 48 kHz mono f32 into
 *   a pre-allocated buffer and pushes via rdx_viewer_audio_capture, giving Apple's hardware
 *   AEC the exact decoded host playback reference.
 *
 * Every real-time audio callback is strictly pure C with zero Swift, Objective-C, locks, or
 * allocations. The core's headers are taken from where the core keeps them, by place relative
 * to this file, so there is one copy. */
#ifndef RDX_APP_AUDIO_OUTPUT_H_
#define RDX_APP_AUDIO_OUTPUT_H_
#include <stdint.h>
#include "../../../../../crates/rdx-viewer-core/include/rdx_audio_output.h"
#include "../../../../../crates/rdx-viewer-core/include/rdx_audio_input.h"

typedef struct rdx_app_audio_output rdx_app_audio_output;

enum {
    RDX_APP_AUDIO_OK = 0,
    RDX_APP_AUDIO_ERR_INVALID = -1,
    RDX_APP_AUDIO_ERR_NO_INPUT = -2,
};

/* The default output device changed: `has_output` is 1 when there is one, which the unit
 * now plays to, and 0 when the computer has none. Told on a queue of the output's own,
 * never on the device's thread, and never after rdx_app_audio_output_stop returned. */
typedef void (*rdx_app_audio_output_changed)(void *context, int32_t has_output);

/* Input device availability or hardware device list changed while duplex VPIO is running:
 * - `has_input`: 1 when a usable input device exists, 0 otherwise.
 * - `selected_lost`: 1 when an explicitly chosen input device disappeared from the system.
 * - `default_changed`: 1 when the system default input device changed.
 * Told on a queue of the output's own, never on the device's thread, and never after
 * rdx_app_audio_output_stop returned. */
typedef void (*rdx_app_audio_input_changed)(void *context, int32_t has_input, int32_t selected_lost,
    int32_t default_changed);

/* Opens the output-only default output unit (AUHAL) for the audio port `session`, sets the
 * core's format and starts it. 0 with *out set; otherwise a nonzero status (an OSStatus, or
 * RDX_APP_AUDIO_ERR_INVALID for an argument or memory) and *out NULL, with nothing left open.
 * `session` is not released before rdx_app_audio_output_stop returned. */
int32_t rdx_app_audio_output_start(rdx_viewer_session *session, void *context,
    rdx_app_audio_output_changed changed, rdx_app_audio_output **out);

/* Opens a single duplex VoiceProcessingIO unit:
 * - Bus 0 renders `output_session` (48 kHz stereo f32) when non-NULL, or zeros when NULL.
 * - Bus 1 captures 48 kHz mono f32 into a pre-allocated buffer and pushes into `input_session`.
 * - `input_device_id`: explicit CoreAudio AudioDeviceID, or 0 (`kAudioObjectUnknown`) for the
 *   system default input device.
 * - Configures minimum other-audio ducking (mEnableAdvancedDucking = false, Min ducking level).
 * - Observes default output device, default input device, and hardware device list changes.
 * Returns 0 with *out set; RDX_APP_AUDIO_ERR_NO_INPUT when no usable input device exists;
 * otherwise a nonzero status with nothing left open. Neither `output_session` nor
 * `input_session` may be released before rdx_app_audio_output_stop returned. */
int32_t rdx_app_audio_duplex_start(rdx_viewer_session *output_session, rdx_viewer_session *input_session,
    uint32_t input_device_id, void *context, rdx_app_audio_output_changed output_changed,
    rdx_app_audio_input_changed input_changed, rdx_app_audio_output **out);

/* Stops the unit, so that no render or capture call runs or will start, stops all device
 * change notices and waits for any under way, disposes of the unit and frees `output`. NULL
 * does nothing. Never call from a device change callback. */
void rdx_app_audio_output_stop(rdx_app_audio_output *output);

#endif
