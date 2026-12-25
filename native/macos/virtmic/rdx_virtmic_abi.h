/* Public ABI contract for RDX's macOS CoreAudio HAL AudioServerPlugIn virtual
 * microphone driver (RDXMicrophone*.driver).
 *
 * Shared between:
 *   - native/macos/virtmic/driver.c (the AudioServerPlugIn itself)
 *   - crates/rdx-host (the macOS host feeder and lifecycle/doctor probes)
 *   - native/macos/virtmic/spike_verify.c and tests/test_virtmic.c
 *
 * All custom properties are registered in kAudioObjectPropertyCustomPropertyInfoList
 * using kAudioServerPlugInCustomPropertyDataTypeCFPropertyList ('plst') so
 * Core-Audio-Driver-Service.xpc marshals them across the coreaudiod XPC boundary.
 */
#ifndef RDX_VIRTMIC_ABI_H
#define RDX_VIRTMIC_ABI_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>
#include <sys/types.h>

#ifdef __cplusplus
extern "C" {
#endif

/* ============================================================================
 * ABI Version & Audio Stream Constants
 * ============================================================================ */

#define RDX_VIRTMIC_ABI_VERSION             1u

#define RDX_VIRTMIC_SAMPLE_RATE             48000.0
#define RDX_VIRTMIC_SAMPLE_RATE_HZ          48000u
#define RDX_VIRTMIC_CHANNELS                1u
#define RDX_VIRTMIC_BITS_PER_CHANNEL        32u

/* AudioServerPlugIn.h requires kAudioDevicePropertyZeroTimeStampPeriod >= 10923. */
#define RDX_VIRTMIC_ZERO_TS_PERIOD          16384u

/* IO buffer frame range and default (240 frames = 5.0 ms at 48 kHz). */
#define RDX_VIRTMIC_MIN_BUFFER_FRAMES       64u
#define RDX_VIRTMIC_MAX_BUFFER_FRAMES       4096u
#define RDX_VIRTMIC_DEFAULT_BUFFER_FRAMES   240u

/* Linear ramp-to-zero duration on disarm or underrun (5.0 ms at 48 kHz). */
#define RDX_VIRTMIC_RAMP_FRAMES             240u

/* Lock-free SPSC ring buffer capacity (power of two, ~341.3 ms at 48 kHz). */
#define RDX_VIRTMIC_RING_CAPACITY_FRAMES    16384u

/* Non-zero per-channel clock domains shared identically by Device A (input) and
 * Device B (sink) within one channel, kept distinct across co-installed channels
 * so coreaudiod never conflates independent plugin clocks. */
#define RDX_VIRTMIC_CLOCK_DOMAIN_RELEASE        0x52445831u /* 'RDX1' */
#define RDX_VIRTMIC_CLOCK_DOMAIN_DEVELOPMENT    0x52445832u /* 'RDX2' */
#define RDX_VIRTMIC_CLOCK_DOMAIN_ADHOC          0x52445833u /* 'RDX3' */

/* AudioServerPlugIn CFPlugIn type UUID (443ABAB8-E7B3-491A-B985-BEB9187030DB). */
#define RDX_VIRTMIC_PLUGIN_TYPE_UUID        "443ABAB8-E7B3-491A-B985-BEB9187030DB"

/* ============================================================================
 * Channel-Parameterized Identifiers
 * ============================================================================ */

#define RDX_VIRTMIC_BUNDLE_ID_RELEASE           "dev.panicisreal.rdx.audio.release"
#define RDX_VIRTMIC_BUNDLE_ID_DEVELOPMENT       "dev.panicisreal.rdx.audio.development"
#define RDX_VIRTMIC_BUNDLE_ID_ADHOC             "dev.panicisreal.rdx.audio.adhoc"

#define RDX_VIRTMIC_DRIVER_NAME_RELEASE         "RDXMicrophone.driver"
#define RDX_VIRTMIC_DRIVER_NAME_DEVELOPMENT     "RDXMicrophoneDevelopment.driver"
#define RDX_VIRTMIC_DRIVER_NAME_ADHOC           "RDXMicrophoneAdHoc.driver"

#define RDX_VIRTMIC_DISPLAY_NAME_RELEASE        "RDX Microphone"
#define RDX_VIRTMIC_DISPLAY_NAME_DEVELOPMENT    "RDX Microphone Development"
#define RDX_VIRTMIC_DISPLAY_NAME_ADHOC          "RDX Microphone Ad Hoc"

#define RDX_VIRTMIC_SINK_NAME_RELEASE           "RDX Microphone Sink"
#define RDX_VIRTMIC_SINK_NAME_DEVELOPMENT       "RDX Microphone Development Sink"
#define RDX_VIRTMIC_SINK_NAME_ADHOC             "RDX Microphone Ad Hoc Sink"

#define RDX_VIRTMIC_BOX_NAME_RELEASE            "RDX Audio"
#define RDX_VIRTMIC_BOX_NAME_DEVELOPMENT        "RDX Audio Development"
#define RDX_VIRTMIC_BOX_NAME_ADHOC              "RDX Audio Ad Hoc"

#define RDX_VIRTMIC_INPUT_UID_RELEASE           "dev.panicisreal.rdx.mic.release.input"
#define RDX_VIRTMIC_INPUT_UID_DEVELOPMENT       "dev.panicisreal.rdx.mic.development.input"
#define RDX_VIRTMIC_INPUT_UID_ADHOC             "dev.panicisreal.rdx.mic.adhoc.input"

#define RDX_VIRTMIC_SINK_UID_RELEASE            "dev.panicisreal.rdx.mic.release.sink"
#define RDX_VIRTMIC_SINK_UID_DEVELOPMENT        "dev.panicisreal.rdx.mic.development.sink"
#define RDX_VIRTMIC_SINK_UID_ADHOC              "dev.panicisreal.rdx.mic.adhoc.sink"

#define RDX_VIRTMIC_BOX_UID_RELEASE             "dev.panicisreal.rdx.mic.release.box"
#define RDX_VIRTMIC_BOX_UID_DEVELOPMENT         "dev.panicisreal.rdx.mic.development.box"
#define RDX_VIRTMIC_BOX_UID_ADHOC               "dev.panicisreal.rdx.mic.adhoc.box"

#define RDX_VIRTMIC_HOST_BUNDLE_ID_RELEASE      "dev.panicisreal.rdx.host.release"
#define RDX_VIRTMIC_HOST_BUNDLE_ID_DEVELOPMENT  "dev.panicisreal.rdx.host.development"
#define RDX_VIRTMIC_HOST_BUNDLE_ID_ADHOC        "dev.panicisreal.rdx.host.adhoc"

#define RDX_VIRTMIC_FACTORY_UUID_RELEASE        "7A8E41C0-5F3B-4E1A-9D21-6C0B4E8A0001"
#define RDX_VIRTMIC_FACTORY_UUID_DEVELOPMENT    "7A8E41C0-5F3B-4E1A-9D21-6C0B4E8A0002"
#define RDX_VIRTMIC_FACTORY_UUID_ADHOC          "7A8E41C0-5F3B-4E1A-9D21-6C0B4E8A0003"

typedef enum rdx_virtmic_channel {
    RDX_VIRTMIC_CH_RELEASE = 0,
    RDX_VIRTMIC_CH_DEVELOPMENT = 1,
    RDX_VIRTMIC_CH_ADHOC = 2,
} rdx_virtmic_channel_t;

typedef struct rdx_virtmic_channel_info {
    rdx_virtmic_channel_t channel;
    const char *channel_name;
    const char *bundle_id;
    const char *driver_bundle_name;
    const char *display_name;
    const char *sink_name;
    const char *box_name;
    const char *input_uid;
    const char *sink_uid;
    const char *box_uid;
    const char *host_bundle_id;
    const char *factory_uuid;
    uint32_t clock_domain;
} rdx_virtmic_channel_info_t;

static inline const rdx_virtmic_channel_info_t *
rdx_virtmic_channel_info(rdx_virtmic_channel_t channel) {
    static const rdx_virtmic_channel_info_t k_channels[3] = {
        {
            RDX_VIRTMIC_CH_RELEASE,
            "release",
            RDX_VIRTMIC_BUNDLE_ID_RELEASE,
            RDX_VIRTMIC_DRIVER_NAME_RELEASE,
            RDX_VIRTMIC_DISPLAY_NAME_RELEASE,
            RDX_VIRTMIC_SINK_NAME_RELEASE,
            RDX_VIRTMIC_BOX_NAME_RELEASE,
            RDX_VIRTMIC_INPUT_UID_RELEASE,
            RDX_VIRTMIC_SINK_UID_RELEASE,
            RDX_VIRTMIC_BOX_UID_RELEASE,
            RDX_VIRTMIC_HOST_BUNDLE_ID_RELEASE,
            RDX_VIRTMIC_FACTORY_UUID_RELEASE,
            RDX_VIRTMIC_CLOCK_DOMAIN_RELEASE,
        },
        {
            RDX_VIRTMIC_CH_DEVELOPMENT,
            "development",
            RDX_VIRTMIC_BUNDLE_ID_DEVELOPMENT,
            RDX_VIRTMIC_DRIVER_NAME_DEVELOPMENT,
            RDX_VIRTMIC_DISPLAY_NAME_DEVELOPMENT,
            RDX_VIRTMIC_SINK_NAME_DEVELOPMENT,
            RDX_VIRTMIC_BOX_NAME_DEVELOPMENT,
            RDX_VIRTMIC_INPUT_UID_DEVELOPMENT,
            RDX_VIRTMIC_SINK_UID_DEVELOPMENT,
            RDX_VIRTMIC_BOX_UID_DEVELOPMENT,
            RDX_VIRTMIC_HOST_BUNDLE_ID_DEVELOPMENT,
            RDX_VIRTMIC_FACTORY_UUID_DEVELOPMENT,
            RDX_VIRTMIC_CLOCK_DOMAIN_DEVELOPMENT,
        },
        {
            RDX_VIRTMIC_CH_ADHOC,
            "adhoc",
            RDX_VIRTMIC_BUNDLE_ID_ADHOC,
            RDX_VIRTMIC_DRIVER_NAME_ADHOC,
            RDX_VIRTMIC_DISPLAY_NAME_ADHOC,
            RDX_VIRTMIC_SINK_NAME_ADHOC,
            RDX_VIRTMIC_BOX_NAME_ADHOC,
            RDX_VIRTMIC_INPUT_UID_ADHOC,
            RDX_VIRTMIC_SINK_UID_ADHOC,
            RDX_VIRTMIC_BOX_UID_ADHOC,
            RDX_VIRTMIC_HOST_BUNDLE_ID_ADHOC,
            RDX_VIRTMIC_FACTORY_UUID_ADHOC,
            RDX_VIRTMIC_CLOCK_DOMAIN_ADHOC,
        },
    };
    if ((unsigned)channel >= 3u) {
        return NULL;
    }
    return &k_channels[channel];
}

static inline bool
rdx_virtmic_channel_from_name(const char *name, rdx_virtmic_channel_t *out) {
    if (name == NULL || out == NULL) {
        return false;
    }
    if (strcmp(name, "release") == 0) {
        *out = RDX_VIRTMIC_CH_RELEASE;
        return true;
    }
    if (strcmp(name, "development") == 0) {
        *out = RDX_VIRTMIC_CH_DEVELOPMENT;
        return true;
    }
    if (strcmp(name, "adhoc") == 0) {
        *out = RDX_VIRTMIC_CH_ADHOC;
        return true;
    }
    return false;
}

/* ============================================================================
 * Custom AudioObject Property Selectors (CFPropertyList marshaled)
 * ============================================================================ */

enum {
    /* Read-only on PlugIn object and Device B (sink).
     * Value: CFNumber (SInt32) == RDX_VIRTMIC_ABI_VERSION. */
    kRDXMicPropertyVersion      = 0x72647876u, /* 'rdxv' */

    /* Read/Write on Device B (sink).
     * Value: CFDictionary describing the feeder lease.
     *   Set (acquire): { "pid": SInt32, "token": SInt64 (non-zero), optional "armed": SInt32 (0|1) }
     *   Set (release): { "pid": SInt32, "token": SInt64 (0) }
     *   Get: { "pid": SInt32, "token": SInt64 (redacted to 0 for non-leaseholder PIDs),
     *          "client_id": SInt32, "active": CFBoolean, "armed": SInt32 }
     *
     * Required feeder lifecycle (AddDeviceClient must precede ClientLease):
     *   1. Translate sink UID -> Device B.
     *   2. AudioDeviceCreateIOProcID on Device B (triggers AddDeviceClient).
     *   3. AudioObjectSetPropertyData(Device B, kRDXMicPropertyClientLease, {pid, token}).
     *      Once bound to the authorized inClientID, Device A publishes dynamically.
     *   4. AudioDeviceStart(Device B), then toggle kRDXMicPropertyArmed (0|1).
     */
    kRDXMicPropertyClientLease  = 0x7264786Cu, /* 'rdxl' */

    /* Read/Write on Device B (sink). Only writable by the active leaseholder PID.
     * Value: CFNumber (SInt32): 0 = muted (5 ms ramp to exact 0.0f), 1 = live audio. */
    kRDXMicPropertyArmed        = 0x72647861u, /* 'rdxa' */

    /* Read-only on PlugIn object and Device B (sink).
     * Value: CFDictionary containing non-sensitive driver health & csops diagnostics. */
    kRDXMicPropertyDiagnostics  = 0x72647864u, /* 'rdxd' */
};

/* Dictionary keys for kRDXMicPropertyClientLease (CFPropertyList CFDictionary). */
#define RDX_VIRTMIC_LEASE_KEY_PID           "pid"
#define RDX_VIRTMIC_LEASE_KEY_TOKEN         "token"
#define RDX_VIRTMIC_LEASE_KEY_CLIENT_ID     "client_id"
#define RDX_VIRTMIC_LEASE_KEY_ACTIVE        "active"
#define RDX_VIRTMIC_LEASE_KEY_ARMED         "armed"

/* Dictionary keys for kRDXMicPropertyDiagnostics (CFPropertyList CFDictionary). */
#define RDX_VIRTMIC_DIAG_KEY_ABI_VERSION            "abi_version"
#define RDX_VIRTMIC_DIAG_KEY_CHANNEL                "channel"
#define RDX_VIRTMIC_DIAG_KEY_TEAM_ID_ENFORCED       "team_id_enforced"
#define RDX_VIRTMIC_DIAG_KEY_DEVICE_A_PUBLISHED     "device_a_published"
#define RDX_VIRTMIC_DIAG_KEY_ARMED                  "armed"
#define RDX_VIRTMIC_DIAG_KEY_SINK_IO_RUNNING        "sink_io_running"
#define RDX_VIRTMIC_DIAG_KEY_INPUT_IO_RUNNING       "input_io_running"
#define RDX_VIRTMIC_DIAG_KEY_ACTIVE_CLIENT_ID       "active_client_id"
#define RDX_VIRTMIC_DIAG_KEY_ACTIVE_PID             "active_pid"
#define RDX_VIRTMIC_DIAG_KEY_RING_BUFFERED_FRAMES   "ring_buffered_frames"
#define RDX_VIRTMIC_DIAG_KEY_RING_CAPACITY_FRAMES   "ring_capacity_frames"
#define RDX_VIRTMIC_DIAG_KEY_FRAMES_WRITTEN         "frames_written"
#define RDX_VIRTMIC_DIAG_KEY_FRAMES_READ            "frames_read"
#define RDX_VIRTMIC_DIAG_KEY_OVERRUN_FRAMES         "overrun_frames"
#define RDX_VIRTMIC_DIAG_KEY_UNDERRUN_FRAMES        "underrun_frames"
#define RDX_VIRTMIC_DIAG_KEY_DROPPED_UNAUTH_CALLS   "dropped_unauthorized_calls"
#define RDX_VIRTMIC_DIAG_KEY_DROPPED_NO_READER      "dropped_no_reader_frames"
#define RDX_VIRTMIC_DIAG_KEY_LAST_AUTH_RESULT       "last_auth_result"
#define RDX_VIRTMIC_DIAG_KEY_CSOPS_STATUS_ERR       "last_csops_status_err"
#define RDX_VIRTMIC_DIAG_KEY_CSOPS_STATUS_FLAGS     "last_csops_status_flags"
#define RDX_VIRTMIC_DIAG_KEY_CSOPS_IDENTITY_ERR     "last_csops_identity_err"
#define RDX_VIRTMIC_DIAG_KEY_CSOPS_IDENTITY_MATCHED "last_csops_identity_matched"
#define RDX_VIRTMIC_DIAG_KEY_CSOPS_TEAMID_ERR       "last_csops_teamid_err"
#define RDX_VIRTMIC_DIAG_KEY_CSOPS_TEAMID_MATCHED   "last_csops_teamid_matched"

/* Auth evaluation outcome codes stored in diagnostics. */
typedef enum rdx_virtmic_auth_result {
    RDX_VIRTMIC_AUTH_NONE                    = 0,
    RDX_VIRTMIC_AUTH_OK                      = 1,
    RDX_VIRTMIC_AUTH_BUNDLE_MISMATCH         = 2,
    RDX_VIRTMIC_AUTH_CSOPS_INVALID_STATUS    = 3,
    RDX_VIRTMIC_AUTH_CSOPS_NO_PROCESS        = 4,
    RDX_VIRTMIC_AUTH_CSOPS_IDENTITY_MISMATCH = 5,
    RDX_VIRTMIC_AUTH_CSOPS_TEAMID_MISMATCH   = 6,
    RDX_VIRTMIC_AUTH_CSOPS_TEAMID_MISSING    = 7,
    RDX_VIRTMIC_AUTH_LEASE_BUSY              = 8,
    RDX_VIRTMIC_AUTH_NOT_AUTHORIZED          = 9,
} rdx_virtmic_auth_result_t;

/* Convenience C struct mirroring the kRDXMicPropertyClientLease dictionary fields. */
typedef struct rdx_virtmic_lease {
    pid_t pid;
    uint64_t token;
    uint32_t client_id;
    uint32_t armed;
    bool active;
} rdx_virtmic_lease_t;

#ifdef __cplusplus
}
#endif

#endif /* RDX_VIRTMIC_ABI_H */
