#ifndef RDX_VIRTUAL_MIC_MACOS_H
#define RDX_VIRTUAL_MIC_MACOS_H

#include "../../../native/macos/virtmic/rdx_virtmic_abi.h"
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef enum rdx_virtmic_probe_state {
    RDX_VIRTMIC_PROBE_READY = 0,
    RDX_VIRTMIC_PROBE_RESTART_REQUIRED = 1,
    RDX_VIRTMIC_PROBE_OUTDATED = 2,
    RDX_VIRTMIC_PROBE_NOT_INSTALLED = 3,
    RDX_VIRTMIC_PROBE_NOT_VERIFIED = 4,
} rdx_virtmic_probe_state_t;

typedef struct rdx_virtmic_probe_result {
    uint32_t state;
    uint32_t abi_version;
    char driver_version[64];
} rdx_virtmic_probe_result_t;

typedef struct rdx_virtmic_telemetry {
    uint64_t io_callbacks;
    uint64_t frames_rendered;
    uint64_t driver_frames_written;
    uint64_t driver_frames_read;
    uint64_t driver_overrun_frames;
    uint64_t driver_underrun_frames;
    uint32_t ring_buffered_frames;
    uint32_t device_a_published;
    uint32_t armed;
    uint32_t last_auth_result;
} rdx_virtmic_telemetry_t;

typedef enum rdx_virtmic_open_error {
    RDX_VIRTMIC_OPEN_OK = 0,
    RDX_VIRTMIC_OPEN_INVALID_ARGS = 1,
    RDX_VIRTMIC_OPEN_SINK_NOT_FOUND = 2,
    RDX_VIRTMIC_OPEN_IOPROC_FAILED = 3,
    RDX_VIRTMIC_OPEN_LEASE_FAILED = 4,
    RDX_VIRTMIC_OPEN_INPUT_NOT_PUBLISHED = 5,
    RDX_VIRTMIC_OPEN_DEFAULT_SWITCH_FAILED = 6,
    RDX_VIRTMIC_OPEN_IO_START_FAILED = 7,
    RDX_VIRTMIC_OPEN_NOT_VERIFIED = 8,
    RDX_VIRTMIC_OPEN_ABI_MISMATCH = 9,
} rdx_virtmic_open_error_t;

/* Real-time CoreAudio IOProc render callback: fills `frames` 48 kHz mono float32 samples into
 * `mono_out`. Must be strictly lock-free, allocation-free, and ObjC-free. */
typedef void (*rdx_virtmic_render_fn)(void *ctx, float *mono_out, uint32_t frames,
                                      int64_t output_time_us);

/* Read-only probe of the channel's CoreAudio HAL virtual microphone driver. Never opens an
 * audio device, never triggers Microphone TCC, and never prompts. */
void rdx_virtmic_macos_probe(uint32_t channel, const char *code_requirement,
                             rdx_virtmic_probe_result_t *out);

/* Opens hidden output-only Device B, creates the RT IOProc, acquires ClientLease, verifies
 * Device A publishes, saves & switches default input to Device A, and starts IO disarmed
 * (streaming exact 0.0f zeros until armed). Call only off the Tokio / main event loops. */
uint32_t rdx_virtmic_macos_open(uint32_t channel, const char *code_requirement,
                                rdx_virtmic_render_fn render_fn, void *render_ctx,
                                void **out_handle);

/* Arms (`armed != 0`) or disarms (`armed == 0`) audio transmission while keeping Device A
 * published. Returns 0 on success, non-zero on CoreAudio/HAL failure. */
int32_t rdx_virtmic_macos_set_armed(void *handle, int32_t armed);

/* Reads non-sensitive scalar telemetry & driver diagnostics off the real-time thread. */
void rdx_virtmic_macos_telemetry(void *handle, rdx_virtmic_telemetry_t *out);

/* Ramps to silence, restores the saved previous default input device only if the current
 * default is still Device A, releases ClientLease, stops IO, destroys the IOProc (synchronously
 * draining any in-flight RT callback), and frees `handle`. */
void rdx_virtmic_macos_close(void *handle);

#ifdef __cplusplus
}
#endif

#endif /* RDX_VIRTUAL_MIC_MACOS_H */
