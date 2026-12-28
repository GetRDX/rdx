/* First-party CoreAudio HAL AudioServerPlugIn virtual microphone driver for RDX.
 *
 * Dual-Device Hidden-Sink Architecture inside one AudioBox:
 *   - AudioBox (kObjectID_Box): Always acquired, HasAudio = 1.
 *   - Device B (kObjectID_Device_Sink): Hidden output-only sink (IsHidden = 1,
 *     CanBeDefaultDevice = 0, CanBeDefaultSystemDevice = 0, 0 input / 1 output).
 *     Always present for UID lookup and diagnostics. Only an authorized RDX Host
 *     feeder holding the active single-feeder lease may write PCM via MixOutput.
 *   - Device A (kObjectID_Device_Input): Visible input-only microphone (IsHidden = 0,
 *     CanBeDefaultDevice = 1 for Input, 1 input / 0 output). Dynamically published
 *     while an authorized feeder holds an active lease and immediately removed on
 *     lease release, StopIO, or RemoveDeviceClient (SIGKILL crash cleanup).
 *
 * Real-time constraints:
 *   - Pure C11 + CoreFoundation + Mach/Dispatch (no Objective-C/Swift, no client
 *     CoreAudio HAL API calls, zero entitlements).
 *   - GetZeroTimeStamp / BeginIOOperation / DoIOOperation / EndIOOperation take
 *     no mutexes, allocate no heap memory, and make no blocking syscalls.
 */

#include "clock.h"
#include "rdx_virtmic_abi.h"
#include "ringbuf.h"

#include <Availability.h>
#include <CoreAudio/AudioServerPlugIn.h>
#include <CoreFoundation/CoreFoundation.h>
#include <arpa/inet.h>
#include <dispatch/dispatch.h>
#include <errno.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
#include <unistd.h>

/* ============================================================================
 * Compile-Time Channel & Team ID Configuration
 * ============================================================================ */

#if (defined(RDX_VIRTMIC_CHANNEL_RELEASE) + defined(RDX_VIRTMIC_CHANNEL_DEVELOPMENT) + \
     defined(RDX_VIRTMIC_CHANNEL_ADHOC)) > 1
#error "Define at most one of RDX_VIRTMIC_CHANNEL_RELEASE, DEVELOPMENT, or ADHOC"
#endif

#if defined(RDX_VIRTMIC_CHANNEL_RELEASE)
#define RDX_BUILT_CHANNEL       RDX_VIRTMIC_CH_RELEASE
#define RDX_IS_ADHOC_CHANNEL    0
#define RDX_NOTIFY_QUEUE_LABEL  "dev.panicisreal.rdx.virtmic.release.notify"
#elif defined(RDX_VIRTMIC_CHANNEL_DEVELOPMENT)
#define RDX_BUILT_CHANNEL       RDX_VIRTMIC_CH_DEVELOPMENT
#define RDX_IS_ADHOC_CHANNEL    0
#define RDX_NOTIFY_QUEUE_LABEL  "dev.panicisreal.rdx.virtmic.development.notify"
#else
#define RDX_BUILT_CHANNEL       RDX_VIRTMIC_CH_ADHOC
#define RDX_IS_ADHOC_CHANNEL    1
#define RDX_NOTIFY_QUEUE_LABEL  "dev.panicisreal.rdx.virtmic.adhoc.notify"
#endif

#ifndef RDX_VIRTMIC_TEAM_ID
#define RDX_VIRTMIC_TEAM_ID     ""
#endif

/* ============================================================================
 * Private Darwin csops ABI (best-effort code-signature verification)
 * ============================================================================ */

extern int csops(pid_t pid, unsigned int ops, void *useraddr, size_t usersize);

enum {
    RDX_CS_OPS_STATUS   = 0u,
    RDX_CS_OPS_IDENTITY = 11u,
    RDX_CS_OPS_TEAMID   = 14u,
    RDX_CS_VALID_BIT    = 0x00000001u, /* Security/CSCommon.h: kSecCodeStatusValid */
};

typedef struct rdx_csops_blob {
    uint32_t type;
    uint32_t length;
    char data[256];
} rdx_csops_blob_t;

typedef struct rdx_csops_diag {
    int32_t status_err;
    uint32_t status_flags;
    int32_t identity_err;
    bool identity_matched;
    int32_t teamid_err;
    bool teamid_matched;
} rdx_csops_diag_t;

/* ============================================================================
 * AudioObject IDs & Client HAL Buffer Selectors (without including AudioHardware.h)
 * ============================================================================ */

enum {
    kObjectID_Box           = 2u,
    kObjectID_Device_Sink   = 100u,
    kObjectID_Stream_Sink   = 101u,
    kObjectID_Device_Input  = 200u,
    kObjectID_Stream_Input  = 201u,
};

enum {
    kRDXPropBufferFrameSize      = 0x6673697Au, /* 'fsiz' (kAudioDevicePropertyBufferFrameSize) */
    kRDXPropBufferFrameSizeRange = 0x66737A23u, /* 'fsz#' (kAudioDevicePropertyBufferFrameSizeRange) */
    kRDXMaxSinkClients           = 64u,
};

typedef struct rdx_sink_client {
    bool in_use;
    UInt32 client_id;
    pid_t pid;
    bool authorized;
    bool io_running;
    uint64_t order;
} rdx_sink_client_t;

typedef struct rdx_driver_state {
    /* One-time primitives initialized via dispatch_once. */
    pthread_mutex_t mutex;
    dispatch_queue_t notify_queue;
    _Atomic uint32_t ref_count;

    /* Host callback interface (set by Initialize). */
    AudioServerPlugInHostRef host;

    /* Control-plane state protected by `mutex`. Only authorized Device B
     * clients are stored in `clients[]` so unauthorized processes cannot
     * exhaust client slots and starve RDX Host.app. */
    rdx_sink_client_t clients[kRDXMaxSinkClients];
    uint64_t next_client_order;
    pid_t active_lease_pid;
    uint64_t active_lease_token;
    bool device_a_published;
    uint32_t sink_io_count;
    uint32_t input_io_count;
    UInt32 sink_buffer_frames;
    UInt32 input_buffer_frames;
    rdx_virtmic_auth_result_t last_auth_result;
    rdx_csops_diag_t csops_diag;

    /* Lock-free real-time state (read/updated in DoIOOperation without `mutex`). */
    _Atomic uint32_t active_feeder_client_id;
    _Atomic bool armed;
    _Atomic bool input_io_active;
    _Atomic uint64_t dropped_unauthorized_calls;
    _Atomic uint64_t dropped_no_reader_frames;

    rdx_virtmic_clock_t clock;
    rdx_ringbuf_t ringbuf;
} rdx_driver_state_t;

static rdx_driver_state_t g_state;
static dispatch_once_t g_primitives_once;

static void init_primitives_once(void *ctx) {
    (void)ctx;
    pthread_mutex_init(&g_state.mutex, NULL);
    g_state.notify_queue = dispatch_queue_create(RDX_NOTIFY_QUEUE_LABEL,
                                                 DISPATCH_QUEUE_SERIAL);
    atomic_init(&g_state.ref_count, 0u);
}

static const rdx_virtmic_channel_info_t *channel_cfg(void) {
    return rdx_virtmic_channel_info(RDX_BUILT_CHANNEL);
}

static bool team_id_enforced(void) {
    return (!RDX_IS_ADHOC_CHANNEL) && (RDX_VIRTMIC_TEAM_ID[0] != '\0');
}

/* ============================================================================
 * Helpers: CoreFoundation, ASBD, Async Notifications
 * ============================================================================ */

static CFStringRef copy_cf_str(const char *s) {
    return CFStringCreateWithCString(kCFAllocatorDefault, s ? s : "", kCFStringEncodingUTF8);
}

static bool cf_string_equals_cstr(CFStringRef str, const char *expected) {
    if (str == NULL || expected == NULL || CFGetTypeID(str) != CFStringGetTypeID()) {
        return false;
    }
    CFStringRef exp = CFStringCreateWithCString(kCFAllocatorDefault, expected, kCFStringEncodingUTF8);
    if (exp == NULL) {
        return false;
    }
    const bool eq = (CFStringCompare(str, exp, 0) == kCFCompareEqualTo);
    CFRelease(exp);
    return eq;
}

static void dict_set_s32(CFMutableDictionaryRef dict, const char *key, int32_t val) {
    CFStringRef k = copy_cf_str(key);
    CFNumberRef n = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &val);
    if (k != NULL && n != NULL) {
        CFDictionarySetValue(dict, k, n);
    }
    if (k != NULL) CFRelease(k);
    if (n != NULL) CFRelease(n);
}

static void dict_set_s64(CFMutableDictionaryRef dict, const char *key, int64_t val) {
    CFStringRef k = copy_cf_str(key);
    CFNumberRef n = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt64Type, &val);
    if (k != NULL && n != NULL) {
        CFDictionarySetValue(dict, k, n);
    }
    if (k != NULL) CFRelease(k);
    if (n != NULL) CFRelease(n);
}

static void dict_set_bool(CFMutableDictionaryRef dict, const char *key, bool val) {
    CFStringRef k = copy_cf_str(key);
    if (k != NULL) {
        CFDictionarySetValue(dict, k, val ? kCFBooleanTrue : kCFBooleanFalse);
        CFRelease(k);
    }
}

static void dict_set_cstr(CFMutableDictionaryRef dict, const char *key, const char *val) {
    CFStringRef k = copy_cf_str(key);
    CFStringRef v = copy_cf_str(val);
    if (k != NULL && v != NULL) {
        CFDictionarySetValue(dict, k, v);
    }
    if (k != NULL) CFRelease(k);
    if (v != NULL) CFRelease(v);
}

static bool dict_get_s32(CFDictionaryRef dict, const char *key, int32_t *out) {
    CFStringRef k = copy_cf_str(key);
    if (k == NULL) {
        return false;
    }
    const void *val = CFDictionaryGetValue(dict, k);
    CFRelease(k);
    if (val == NULL) {
        return false;
    }
    if (CFGetTypeID(val) == CFNumberGetTypeID()) {
        return CFNumberGetValue((CFNumberRef)val, kCFNumberSInt32Type, out);
    }
    if (CFGetTypeID(val) == CFBooleanGetTypeID()) {
        *out = CFBooleanGetValue((CFBooleanRef)val) ? 1 : 0;
        return true;
    }
    return false;
}

static bool dict_get_s64(CFDictionaryRef dict, const char *key, int64_t *out) {
    CFStringRef k = copy_cf_str(key);
    if (k == NULL) {
        return false;
    }
    const void *val = CFDictionaryGetValue(dict, k);
    CFRelease(k);
    if (val == NULL || CFGetTypeID(val) != CFNumberGetTypeID()) {
        return false;
    }
    return CFNumberGetValue((CFNumberRef)val, kCFNumberSInt64Type, out);
}

static AudioStreamBasicDescription make_stream_asbd(void) {
    AudioStreamBasicDescription asbd;
    memset(&asbd, 0, sizeof(asbd));
    asbd.mSampleRate = RDX_VIRTMIC_SAMPLE_RATE;
    asbd.mFormatID = kAudioFormatLinearPCM;
    asbd.mFormatFlags = kAudioFormatFlagsNativeFloatPacked;
    asbd.mBytesPerPacket = sizeof(float) * RDX_VIRTMIC_CHANNELS;
    asbd.mFramesPerPacket = 1u;
    asbd.mBytesPerFrame = sizeof(float) * RDX_VIRTMIC_CHANNELS;
    asbd.mChannelsPerFrame = RDX_VIRTMIC_CHANNELS;
    asbd.mBitsPerChannel = RDX_VIRTMIC_BITS_PER_CHANNEL;
    return asbd;
}

static bool asbd_matches_supported(const AudioStreamBasicDescription *f) {
    if (f == NULL) {
        return false;
    }
    const AudioStreamBasicDescription exp = make_stream_asbd();
    return f->mSampleRate == exp.mSampleRate &&
           f->mFormatID == exp.mFormatID &&
           f->mFormatFlags == exp.mFormatFlags &&
           f->mBytesPerPacket == exp.mBytesPerPacket &&
           f->mFramesPerPacket == exp.mFramesPerPacket &&
           f->mBytesPerFrame == exp.mBytesPerFrame &&
           f->mChannelsPerFrame == exp.mChannelsPerFrame &&
           f->mBitsPerChannel == exp.mBitsPerChannel;
}

static bool qualifier_allows_class(UInt32 qual_size, const void *qual_data, AudioClassID cls) {
    if (qual_size == 0u || qual_data == NULL) {
        return true;
    }
    const UInt32 count = qual_size / (UInt32)sizeof(AudioClassID);
    const AudioClassID *classes = (const AudioClassID *)qual_data;
    for (UInt32 i = 0u; i < count; i++) {
        if (classes[i] == cls ||
            classes[i] == kAudioObjectClassID ||
            classes[i] == kAudioObjectClassIDWildcard) {
            return true;
        }
    }
    return false;
}

static void notify_device_list_changed_async(AudioServerPlugInHostRef host) {
    if (host == NULL || host->PropertiesChanged == NULL || g_state.notify_queue == NULL) {
        return;
    }
    dispatch_async(g_state.notify_queue, ^{
        const AudioObjectPropertyAddress plugin_addrs[2] = {
            { kAudioPlugInPropertyDeviceList, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain },
            { kAudioObjectPropertyOwnedObjects, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain },
        };
        host->PropertiesChanged(host, kAudioObjectPlugInObject, 2u, plugin_addrs);

        const AudioObjectPropertyAddress box_addrs[1] = {
            { kAudioBoxPropertyDeviceList, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain },
        };
        host->PropertiesChanged(host, kObjectID_Box, 1u, box_addrs);
    });
}

static void notify_object_property_async(AudioServerPlugInHostRef host,
                                         AudioObjectID obj_id,
                                         AudioObjectPropertySelector selector) {
    if (host == NULL || host->PropertiesChanged == NULL || g_state.notify_queue == NULL) {
        return;
    }
    dispatch_async(g_state.notify_queue, ^{
        const AudioObjectPropertyAddress addr = {
            selector, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain
        };
        host->PropertiesChanged(host, obj_id, 1u, &addr);
    });
}

/* ============================================================================
 * Defense-in-Depth Client Authorization (Bundle ID + best-effort SYS_csops)
 * ============================================================================ */

static bool extract_csops_string(const rdx_csops_blob_t *blob, char *out, size_t out_size) {
    if (blob == NULL || out == NULL || out_size == 0u) {
        return false;
    }
    out[0] = '\0';
    const uint32_t total_len = ntohl(blob->length);
    if (total_len <= 8u || total_len > (uint32_t)sizeof(*blob)) {
        return false;
    }
    const size_t payload_len = (size_t)(total_len - 8u);
    if (payload_len > sizeof(blob->data)) {
        return false;
    }
    /* Strip a single trailing NUL byte included in XNU csops blob length. */
    size_t str_len = payload_len;
    if (str_len > 0u && blob->data[str_len - 1u] == '\0') {
        str_len--;
    }
    /* Reject empty strings, embedded NULs, or any blob that would truncate. */
    if (str_len == 0u || str_len >= out_size || memchr(blob->data, '\0', str_len) != NULL) {
        return false;
    }
    memcpy(out, blob->data, str_len);
    out[str_len] = '\0';
    return true;
}

/* Runs best-effort csops(STATUS, IDENTITY, TEAMID) on `pid`, recording full
 * diagnostic status regardless of outcome.
 *
 * Returns RDX_VIRTMIC_AUTH_OK only if csops either verified the peer or was
 * explicitly denied by sandbox EPERM/EACCES (falling back to mBundleID +
 * single-feeder lease). Fails closed on ALL other errnos (ESRCH, ERANGE,
 * ENOENT, EINVAL, etc.) whenever the corresponding check is enforced, as well
 * as on invalid status, truncated/malformed blobs, identity mismatch
 * (release/dev), or missing/wrong Team ID when RDX_VIRTMIC_TEAM_ID is enforced. */
static rdx_virtmic_auth_result_t evaluate_csops(pid_t pid,
                                                const char *expected_bundle_id,
                                                rdx_csops_diag_t *diag) {
    memset(diag, 0, sizeof(*diag));
    if (pid <= 0) {
        diag->status_err = EINVAL;
        return RDX_VIRTMIC_AUTH_CSOPS_NO_PROCESS;
    }

    /* 1. CS_OPS_STATUS */
    uint32_t status_flags = 0u;
    errno = 0;
    if (csops(pid, RDX_CS_OPS_STATUS, &status_flags, sizeof(status_flags)) == 0) {
        diag->status_err = 0;
        diag->status_flags = status_flags;
        if ((status_flags & RDX_CS_VALID_BIT) == 0u) {
            return RDX_VIRTMIC_AUTH_CSOPS_INVALID_STATUS;
        }
    } else {
        const int err = errno;
        diag->status_err = (int32_t)err;
        if (err == ESRCH) {
            return RDX_VIRTMIC_AUTH_CSOPS_NO_PROCESS;
        }
        if (err != EPERM && err != EACCES) {
            return RDX_VIRTMIC_AUTH_CSOPS_INVALID_STATUS;
        }
        /* EPERM / EACCES inside Core-Audio-Driver-Service.xpc: fall through best-effort. */
    }

    /* 2. CS_OPS_IDENTITY */
    rdx_csops_blob_t blob;
    memset(&blob, 0, sizeof(blob));
    errno = 0;
    if (csops(pid, RDX_CS_OPS_IDENTITY, &blob, sizeof(blob)) == 0) {
        diag->identity_err = 0;
        char identity[256];
        if (extract_csops_string(&blob, identity, sizeof(identity)) &&
            expected_bundle_id != NULL &&
            strcmp(identity, expected_bundle_id) == 0) {
            diag->identity_matched = true;
        } else {
            diag->identity_matched = false;
            if (!RDX_IS_ADHOC_CHANNEL) {
                return RDX_VIRTMIC_AUTH_CSOPS_IDENTITY_MISMATCH;
            }
        }
    } else {
        const int err = errno;
        diag->identity_err = (int32_t)err;
        if (err == ESRCH) {
            return RDX_VIRTMIC_AUTH_CSOPS_NO_PROCESS;
        }
        if (err != EPERM && err != EACCES) {
            if (!RDX_IS_ADHOC_CHANNEL) {
                return RDX_VIRTMIC_AUTH_CSOPS_IDENTITY_MISMATCH;
            }
        }
        /* EPERM / EACCES inside Core-Audio-Driver-Service.xpc: fall through best-effort. */
    }

    /* 3. CS_OPS_TEAMID */
    memset(&blob, 0, sizeof(blob));
    errno = 0;
    if (csops(pid, RDX_CS_OPS_TEAMID, &blob, sizeof(blob)) == 0) {
        diag->teamid_err = 0;
        char teamid[64];
        if (extract_csops_string(&blob, teamid, sizeof(teamid)) &&
            RDX_VIRTMIC_TEAM_ID[0] != '\0' &&
            strcmp(teamid, RDX_VIRTMIC_TEAM_ID) == 0) {
            diag->teamid_matched = true;
        } else {
            diag->teamid_matched = false;
            if (team_id_enforced()) {
                return RDX_VIRTMIC_AUTH_CSOPS_TEAMID_MISMATCH;
            }
        }
    } else {
        const int err = errno;
        diag->teamid_err = (int32_t)err;
        if (err == ESRCH) {
            return RDX_VIRTMIC_AUTH_CSOPS_NO_PROCESS;
        }
        if (err != EPERM && err != EACCES && team_id_enforced()) {
            return (err == ENOENT) ? RDX_VIRTMIC_AUTH_CSOPS_TEAMID_MISSING
                                   : RDX_VIRTMIC_AUTH_CSOPS_TEAMID_MISMATCH;
        }
        /* EPERM / EACCES: sandbox denied cross-UID csops; allow best-effort. */
    }

    return RDX_VIRTMIC_AUTH_OK;
}

static rdx_sink_client_t *find_client_by_id_locked(UInt32 client_id) {
    for (size_t i = 0u; i < kRDXMaxSinkClients; i++) {
        if (g_state.clients[i].in_use && g_state.clients[i].client_id == client_id) {
            return &g_state.clients[i];
        }
    }
    return NULL;
}

/* Selects the preferred authorized client for `pid`:
 *   1. The currently active feeder client if it belongs to `pid` and is running IO.
 *   2. Otherwise the most recently added running authorized client of `pid`.
 *   3. Otherwise the most recently added authorized client of `pid`. */
static rdx_sink_client_t *find_preferred_authorized_client_for_pid_locked(pid_t pid) {
    const uint32_t active_cid =
        atomic_load_explicit(&g_state.active_feeder_client_id, memory_order_relaxed);
    if (active_cid != 0u) {
        rdx_sink_client_t *active = find_client_by_id_locked(active_cid);
        if (active != NULL && active->pid == pid && active->authorized && active->io_running) {
            return active;
        }
    }

    rdx_sink_client_t *best_running = NULL;
    rdx_sink_client_t *best_any = NULL;
    for (size_t i = 0u; i < kRDXMaxSinkClients; i++) {
        rdx_sink_client_t *c = &g_state.clients[i];
        if (c->in_use && c->pid == pid && c->authorized) {
            if (c->io_running && (best_running == NULL || c->order > best_running->order)) {
                best_running = c;
            }
            if (best_any == NULL || c->order > best_any->order) {
                best_any = c;
            }
        }
    }
    return (best_running != NULL) ? best_running : best_any;
}

static bool pid_has_any_client_locked(pid_t pid) {
    for (size_t i = 0u; i < kRDXMaxSinkClients; i++) {
        if (g_state.clients[i].in_use && g_state.clients[i].pid == pid) {
            return true;
        }
    }
    return false;
}

static bool pid_has_running_sink_io_locked(pid_t pid) {
    for (size_t i = 0u; i < kRDXMaxSinkClients; i++) {
        if (g_state.clients[i].in_use && g_state.clients[i].pid == pid && g_state.clients[i].io_running) {
            return true;
        }
    }
    return false;
}

/* Clears the active lease, disarms, requests immediate ring buffer silence/reset,
 * and unpublishes Device A. Caller MUST hold g_state.mutex. */
static void teardown_active_lease_locked(bool *out_devices_changed, bool *out_lease_changed) {
    const bool was_published = g_state.device_a_published;
    const bool had_lease = (g_state.active_lease_pid != 0) ||
                           (atomic_load_explicit(&g_state.active_feeder_client_id, memory_order_relaxed) != 0u);

    atomic_store_explicit(&g_state.armed, false, memory_order_release);
    atomic_store_explicit(&g_state.active_feeder_client_id, 0u, memory_order_release);
    rdx_ringbuf_request_reset(&g_state.ringbuf);

    g_state.active_lease_pid = 0;
    g_state.active_lease_token = 0u;
    g_state.device_a_published = false;

    if (g_state.sink_io_count == 0u && g_state.input_io_count == 0u) {
        rdx_ringbuf_zero_storage(&g_state.ringbuf);
    }

    if (out_devices_changed != NULL) {
        *out_devices_changed = was_published;
    }
    if (out_lease_changed != NULL) {
        *out_lease_changed = had_lease;
    }
}

/* Cleans up an existing sink client slot, updating sink_io_count and tearing
 * down any active lease bound to it. Caller MUST hold g_state.mutex. */
static void remove_sink_client_slot_locked(rdx_sink_client_t *slot,
                                           bool *out_devices_changed,
                                           bool *out_lease_changed,
                                           bool *out_armed_changed,
                                           bool *out_sink_running_changed) {
    if (slot == NULL || !slot->in_use) {
        return;
    }
    const UInt32 removed_cid = slot->client_id;
    const pid_t removed_pid = slot->pid;
    if (slot->io_running && g_state.sink_io_count > 0u) {
        g_state.sink_io_count--;
        if (g_state.sink_io_count == 0u) {
            if (out_sink_running_changed != NULL) {
                *out_sink_running_changed = true;
            }
            if (g_state.input_io_count == 0u) {
                rdx_clock_stop(&g_state.clock);
            }
        }
    }
    memset(slot, 0, sizeof(*slot));

    const uint32_t active_cid =
        atomic_load_explicit(&g_state.active_feeder_client_id, memory_order_acquire);
    const bool is_active_client = (active_cid != 0u && removed_cid == active_cid);
    const bool last_client_of_leaseholder =
        (g_state.active_lease_pid != 0 &&
         removed_pid == g_state.active_lease_pid &&
         !pid_has_any_client_locked(g_state.active_lease_pid));
    if (is_active_client || last_client_of_leaseholder) {
        bool dev_ch = false;
        bool lease_ch = false;
        teardown_active_lease_locked(&dev_ch, &lease_ch);
        if (dev_ch && out_devices_changed != NULL) {
            *out_devices_changed = true;
        }
        if (lease_ch) {
            if (out_lease_changed != NULL) *out_lease_changed = true;
            if (out_armed_changed != NULL) *out_armed_changed = true;
        }
    }
}

/* ============================================================================
 * Custom Property Builders & Setters
 * ============================================================================ */

static CFPropertyListRef copy_version_plist(void) {
    int32_t ver = (int32_t)RDX_VIRTMIC_ABI_VERSION;
    return CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &ver);
}

static CFPropertyListRef copy_armed_plist(void) {
    int32_t armed = atomic_load_explicit(&g_state.armed, memory_order_acquire) ? 1 : 0;
    return CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &armed);
}

static CFPropertyListRef copy_lease_plist_locked(pid_t caller_pid) {
    CFMutableDictionaryRef d = CFDictionaryCreateMutable(
        kCFAllocatorDefault, 8, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
    if (d == NULL) {
        return NULL;
    }
    const uint32_t cid = atomic_load_explicit(&g_state.active_feeder_client_id, memory_order_acquire);
    const int32_t armed = atomic_load_explicit(&g_state.armed, memory_order_acquire) ? 1 : 0;
    const bool is_owner = (caller_pid > 0 && g_state.active_lease_pid == caller_pid);
    dict_set_s32(d, RDX_VIRTMIC_LEASE_KEY_PID, (int32_t)g_state.active_lease_pid);
    dict_set_s64(d, RDX_VIRTMIC_LEASE_KEY_TOKEN, is_owner ? (int64_t)g_state.active_lease_token : 0);
    dict_set_s32(d, RDX_VIRTMIC_LEASE_KEY_CLIENT_ID, (int32_t)cid);
    dict_set_bool(d, RDX_VIRTMIC_LEASE_KEY_ACTIVE, cid != 0u && g_state.device_a_published);
    dict_set_s32(d, RDX_VIRTMIC_LEASE_KEY_ARMED, armed);
    return d;
}

static CFPropertyListRef copy_diagnostics_plist_locked(void) {
    CFMutableDictionaryRef d = CFDictionaryCreateMutable(
        kCFAllocatorDefault, 32, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
    if (d == NULL) {
        return NULL;
    }
    const rdx_virtmic_channel_info_t *cfg = channel_cfg();
    const uint32_t cid = atomic_load_explicit(&g_state.active_feeder_client_id, memory_order_acquire);
    const bool armed = atomic_load_explicit(&g_state.armed, memory_order_acquire);

    dict_set_s32(d, RDX_VIRTMIC_DIAG_KEY_ABI_VERSION, (int32_t)RDX_VIRTMIC_ABI_VERSION);
    dict_set_cstr(d, RDX_VIRTMIC_DIAG_KEY_CHANNEL, cfg->channel_name);
    dict_set_bool(d, RDX_VIRTMIC_DIAG_KEY_TEAM_ID_ENFORCED, team_id_enforced());
    dict_set_bool(d, RDX_VIRTMIC_DIAG_KEY_DEVICE_A_PUBLISHED, g_state.device_a_published);
    dict_set_bool(d, RDX_VIRTMIC_DIAG_KEY_ARMED, armed);
    dict_set_bool(d, RDX_VIRTMIC_DIAG_KEY_SINK_IO_RUNNING, g_state.sink_io_count > 0u);
    dict_set_bool(d, RDX_VIRTMIC_DIAG_KEY_INPUT_IO_RUNNING, g_state.input_io_count > 0u);
    dict_set_s32(d, RDX_VIRTMIC_DIAG_KEY_ACTIVE_CLIENT_ID, (int32_t)cid);
    dict_set_s32(d, RDX_VIRTMIC_DIAG_KEY_ACTIVE_PID, (int32_t)g_state.active_lease_pid);
    dict_set_s32(d, RDX_VIRTMIC_DIAG_KEY_RING_BUFFERED_FRAMES, (int32_t)rdx_ringbuf_available(&g_state.ringbuf));
    dict_set_s32(d, RDX_VIRTMIC_DIAG_KEY_RING_CAPACITY_FRAMES, (int32_t)RDX_VIRTMIC_RING_CAPACITY_FRAMES);
    dict_set_s64(d, RDX_VIRTMIC_DIAG_KEY_FRAMES_WRITTEN,
                 (int64_t)atomic_load_explicit(&g_state.ringbuf.frames_written, memory_order_relaxed));
    dict_set_s64(d, RDX_VIRTMIC_DIAG_KEY_FRAMES_READ,
                 (int64_t)atomic_load_explicit(&g_state.ringbuf.frames_read, memory_order_relaxed));
    dict_set_s64(d, RDX_VIRTMIC_DIAG_KEY_OVERRUN_FRAMES,
                 (int64_t)atomic_load_explicit(&g_state.ringbuf.overrun_frames, memory_order_relaxed));
    dict_set_s64(d, RDX_VIRTMIC_DIAG_KEY_UNDERRUN_FRAMES,
                 (int64_t)atomic_load_explicit(&g_state.ringbuf.underrun_frames, memory_order_relaxed));
    dict_set_s64(d, RDX_VIRTMIC_DIAG_KEY_DROPPED_UNAUTH_CALLS,
                 (int64_t)atomic_load_explicit(&g_state.dropped_unauthorized_calls, memory_order_relaxed));
    dict_set_s64(d, RDX_VIRTMIC_DIAG_KEY_DROPPED_NO_READER,
                 (int64_t)atomic_load_explicit(&g_state.dropped_no_reader_frames, memory_order_relaxed));
    dict_set_s32(d, RDX_VIRTMIC_DIAG_KEY_LAST_AUTH_RESULT, (int32_t)g_state.last_auth_result);
    dict_set_s32(d, RDX_VIRTMIC_DIAG_KEY_CSOPS_STATUS_ERR, g_state.csops_diag.status_err);
    dict_set_s64(d, RDX_VIRTMIC_DIAG_KEY_CSOPS_STATUS_FLAGS, (int64_t)g_state.csops_diag.status_flags);
    dict_set_s32(d, RDX_VIRTMIC_DIAG_KEY_CSOPS_IDENTITY_ERR, g_state.csops_diag.identity_err);
    dict_set_bool(d, RDX_VIRTMIC_DIAG_KEY_CSOPS_IDENTITY_MATCHED, g_state.csops_diag.identity_matched);
    dict_set_s32(d, RDX_VIRTMIC_DIAG_KEY_CSOPS_TEAMID_ERR, g_state.csops_diag.teamid_err);
    dict_set_bool(d, RDX_VIRTMIC_DIAG_KEY_CSOPS_TEAMID_MATCHED, g_state.csops_diag.teamid_matched);
    return d;
}

static OSStatus handle_set_client_lease(pid_t caller_pid,
                                        CFPropertyListRef plist,
                                        bool *out_devices_changed,
                                        bool *out_lease_changed,
                                        bool *out_armed_changed) {
    *out_devices_changed = false;
    *out_lease_changed = false;
    *out_armed_changed = false;

    if (caller_pid <= 0 || plist == NULL || CFGetTypeID(plist) != CFDictionaryGetTypeID()) {
        return kAudioHardwareIllegalOperationError;
    }

    CFDictionaryRef dict = (CFDictionaryRef)plist;
    int32_t req_pid = 0;
    int64_t req_token_signed = 0;
    if (!dict_get_s32(dict, RDX_VIRTMIC_LEASE_KEY_PID, &req_pid) ||
        !dict_get_s64(dict, RDX_VIRTMIC_LEASE_KEY_TOKEN, &req_token_signed)) {
        return kAudioHardwareBadPropertySizeError;
    }
    if ((pid_t)req_pid != caller_pid) {
        return kAudioHardwareIllegalOperationError;
    }
    const uint64_t req_token = (uint64_t)req_token_signed;
    int32_t req_armed_val = 0;
    const bool has_armed_key = dict_get_s32(dict, RDX_VIRTMIC_LEASE_KEY_ARMED, &req_armed_val);

    /* Release request (token == 0). */
    if (req_token == 0u) {
        if (g_state.active_lease_pid == caller_pid) {
            teardown_active_lease_locked(out_devices_changed, out_lease_changed);
            *out_armed_changed = true;
            return kAudioHardwareNoError;
        }
        return kAudioHardwareIllegalOperationError;
    }

    /* Single active feeder enforcement: reject if another PID holds the lease. */
    if (g_state.active_lease_pid != 0 && g_state.active_lease_pid != caller_pid) {
        g_state.last_auth_result = RDX_VIRTMIC_AUTH_LEASE_BUSY;
        return kAudioHardwareIllegalOperationError;
    }

    /* Require an authorized Device B client previously registered via AddDeviceClient.
     * Preferring an already-running client prevents a second probe client of the
     * leaseholder PID from clobbering active MixOutput audio. */
    rdx_sink_client_t *client = find_preferred_authorized_client_for_pid_locked(caller_pid);
    if (client == NULL) {
        g_state.last_auth_result = RDX_VIRTMIC_AUTH_NOT_AUTHORIZED;
        return kAudioHardwareIllegalOperationError;
    }

    const bool was_published = g_state.device_a_published;
    const bool prev_armed = atomic_load_explicit(&g_state.armed, memory_order_relaxed);
    const bool next_armed = has_armed_key ? (req_armed_val != 0) : prev_armed;

    g_state.active_lease_pid = caller_pid;
    g_state.active_lease_token = req_token;
    g_state.device_a_published = true;
    atomic_store_explicit(&g_state.active_feeder_client_id, client->client_id, memory_order_release);
    atomic_store_explicit(&g_state.armed, next_armed, memory_order_release);

    *out_devices_changed = !was_published;
    *out_lease_changed = true;
    *out_armed_changed = (next_armed != prev_armed);
    return kAudioHardwareNoError;
}

static OSStatus handle_set_armed(pid_t caller_pid,
                                 CFPropertyListRef plist,
                                 bool *out_armed_changed) {
    *out_armed_changed = false;
    if (caller_pid <= 0 || g_state.active_lease_pid != caller_pid ||
        atomic_load_explicit(&g_state.active_feeder_client_id, memory_order_acquire) == 0u) {
        g_state.last_auth_result = RDX_VIRTMIC_AUTH_NOT_AUTHORIZED;
        return kAudioHardwareIllegalOperationError;
    }
    if (plist == NULL) {
        return kAudioHardwareBadPropertySizeError;
    }
    bool next_armed = false;
    if (CFGetTypeID(plist) == CFNumberGetTypeID()) {
        int32_t v = 0;
        if (!CFNumberGetValue((CFNumberRef)plist, kCFNumberSInt32Type, &v)) {
            return kAudioHardwareBadPropertySizeError;
        }
        next_armed = (v != 0);
    } else if (CFGetTypeID(plist) == CFBooleanGetTypeID()) {
        next_armed = CFBooleanGetValue((CFBooleanRef)plist);
    } else {
        return kAudioHardwareBadPropertySizeError;
    }

    const bool prev_armed = atomic_load_explicit(&g_state.armed, memory_order_relaxed);
    atomic_store_explicit(&g_state.armed, next_armed, memory_order_release);
    *out_armed_changed = (next_armed != prev_armed);
    return kAudioHardwareNoError;
}

/* ============================================================================
 * IUnknown / CFPlugIn Methods
 * ============================================================================ */

static AudioServerPlugInDriverInterface g_driver_interface;
static AudioServerPlugInDriverInterface *g_driver_interface_ptr = &g_driver_interface;

static ULONG STDMETHODCALLTYPE rdx_add_ref(void *inDriver) {
    (void)inDriver;
    dispatch_once_f(&g_primitives_once, NULL, init_primitives_once);
    return (ULONG)(atomic_fetch_add_explicit(&g_state.ref_count, 1u, memory_order_relaxed) + 1u);
}

static ULONG STDMETHODCALLTYPE rdx_release(void *inDriver) {
    (void)inDriver;
    dispatch_once_f(&g_primitives_once, NULL, init_primitives_once);
    uint32_t cur = atomic_load_explicit(&g_state.ref_count, memory_order_relaxed);
    while (cur > 0u) {
        if (atomic_compare_exchange_weak_explicit(
                &g_state.ref_count, &cur, cur - 1u, memory_order_acq_rel, memory_order_relaxed)) {
            return (ULONG)(cur - 1u);
        }
    }
    return 0u;
}

static HRESULT STDMETHODCALLTYPE rdx_query_interface(void *inDriver, REFIID inUUID, LPVOID *outInterface) {
    if (outInterface == NULL) {
        return E_POINTER;
    }
    *outInterface = NULL;
    if (inDriver != &g_driver_interface_ptr) {
        return E_INVALIDARG;
    }
    CFUUIDRef req = CFUUIDCreateFromUUIDBytes(kCFAllocatorDefault, inUUID);
    if (req == NULL) {
        return E_NOINTERFACE;
    }
    const bool ok = CFEqual(req, IUnknownUUID) || CFEqual(req, kAudioServerPlugInDriverInterfaceUUID);
    CFRelease(req);
    if (!ok) {
        return E_NOINTERFACE;
    }
    rdx_add_ref(inDriver);
    *outInterface = inDriver;
    return S_OK;
}

/* ============================================================================
 * Basic Operations (Initialize, Create/Destroy, Client Lifecycle, Config)
 * ============================================================================ */

static OSStatus STDMETHODCALLTYPE rdx_initialize(AudioServerPlugInDriverRef inDriver,
                                                 AudioServerPlugInHostRef inHost) {
    if (inDriver != &g_driver_interface_ptr || inHost == NULL) {
        return kAudioHardwareIllegalOperationError;
    }
    dispatch_once_f(&g_primitives_once, NULL, init_primitives_once);

    /* Quiesce any in-flight async notifications from a previous lifecycle
     * strictly outside g_state.mutex so re-entrant callbacks cannot deadlock. */
    pthread_mutex_lock(&g_state.mutex);
    g_state.host = NULL;
    pthread_mutex_unlock(&g_state.mutex);
    if (g_state.notify_queue != NULL) {
        dispatch_sync(g_state.notify_queue, ^{});
    }

    pthread_mutex_lock(&g_state.mutex);
    g_state.host = inHost;
    memset(g_state.clients, 0, sizeof(g_state.clients));
    g_state.next_client_order = 1u;
    g_state.active_lease_pid = 0;
    g_state.active_lease_token = 0u;
    g_state.device_a_published = false;
    g_state.sink_io_count = 0u;
    g_state.input_io_count = 0u;
    g_state.sink_buffer_frames = RDX_VIRTMIC_DEFAULT_BUFFER_FRAMES;
    g_state.input_buffer_frames = RDX_VIRTMIC_DEFAULT_BUFFER_FRAMES;
    g_state.last_auth_result = RDX_VIRTMIC_AUTH_NONE;
    memset(&g_state.csops_diag, 0, sizeof(g_state.csops_diag));

    atomic_store_explicit(&g_state.active_feeder_client_id, 0u, memory_order_release);
    atomic_store_explicit(&g_state.armed, false, memory_order_release);
    atomic_store_explicit(&g_state.input_io_active, false, memory_order_release);
    atomic_store_explicit(&g_state.dropped_unauthorized_calls, 0u, memory_order_relaxed);
    atomic_store_explicit(&g_state.dropped_no_reader_frames, 0u, memory_order_relaxed);

    const bool clock_ok = rdx_clock_init(&g_state.clock, 0u, 0u);
    rdx_ringbuf_init(&g_state.ringbuf);
    pthread_mutex_unlock(&g_state.mutex);

    return clock_ok ? kAudioHardwareNoError : kAudioHardwareUnspecifiedError;
}

static OSStatus STDMETHODCALLTYPE rdx_create_device(AudioServerPlugInDriverRef inDriver,
                                                    CFDictionaryRef inDescription,
                                                    const AudioServerPlugInClientInfo *inClientInfo,
                                                    AudioObjectID *outDeviceObjectID) {
    (void)inDriver;
    (void)inDescription;
    (void)inClientInfo;
    if (outDeviceObjectID != NULL) {
        *outDeviceObjectID = kAudioObjectUnknown;
    }
    return kAudioHardwareUnsupportedOperationError;
}

static OSStatus STDMETHODCALLTYPE rdx_destroy_device(AudioServerPlugInDriverRef inDriver,
                                                     AudioObjectID inDeviceObjectID) {
    (void)inDriver;
    (void)inDeviceObjectID;
    return kAudioHardwareUnsupportedOperationError;
}

static OSStatus STDMETHODCALLTYPE rdx_add_device_client(AudioServerPlugInDriverRef inDriver,
                                                        AudioObjectID inDeviceObjectID,
                                                        const AudioServerPlugInClientInfo *inClientInfo) {
    if (inDriver != &g_driver_interface_ptr || inClientInfo == NULL) {
        return kAudioHardwareIllegalOperationError;
    }
    if (inDeviceObjectID == kObjectID_Device_Input) {
        /* Any consumer app (ChatGPT/Skydive, Audio MIDI Setup, etc.) may open Device A. */
        return kAudioHardwareNoError;
    }
    if (inDeviceObjectID != kObjectID_Device_Sink) {
        return kAudioHardwareBadObjectError;
    }

    const rdx_virtmic_channel_info_t *cfg = channel_cfg();
    bool authorized = false;
    rdx_virtmic_auth_result_t auth_res = RDX_VIRTMIC_AUTH_BUNDLE_MISMATCH;
    rdx_csops_diag_t diag;
    memset(&diag, 0, sizeof(diag));

    /* Always inspect csops when a real PID attaches so diagnostics stay informative. */
    if (inClientInfo->mProcessID > 0) {
        const rdx_virtmic_auth_result_t cs_res =
            evaluate_csops(inClientInfo->mProcessID, cfg->host_bundle_id, &diag);
        if (!cf_string_equals_cstr(inClientInfo->mBundleID, cfg->host_bundle_id)) {
            auth_res = RDX_VIRTMIC_AUTH_BUNDLE_MISMATCH;
            authorized = false;
        } else if (cs_res != RDX_VIRTMIC_AUTH_OK) {
            auth_res = cs_res;
            authorized = false;
        } else {
            auth_res = RDX_VIRTMIC_AUTH_OK;
            authorized = true;
        }
    }

    bool notify_devices = false;
    bool notify_lease = false;
    bool notify_armed = false;
    bool notify_sink_running = false;
    AudioServerPlugInHostRef host = NULL;

    pthread_mutex_lock(&g_state.mutex);
    host = g_state.host;
    if (inClientInfo->mProcessID > 0) {
        g_state.last_auth_result = auth_res;
        g_state.csops_diag = diag;
    }

    /* Store ONLY authorized clients in g_state.clients[] so unauthorized
     * processes can never fill the table and starve RDX Host.app. */
    rdx_sink_client_t *slot = find_client_by_id_locked(inClientInfo->mClientID);
    if (!authorized) {
        remove_sink_client_slot_locked(slot, &notify_devices, &notify_lease,
                                       &notify_armed, &notify_sink_running);
    } else {
        if (slot != NULL && slot->pid != inClientInfo->mProcessID) {
            remove_sink_client_slot_locked(slot, &notify_devices, &notify_lease,
                                           &notify_armed, &notify_sink_running);
        }
        if (slot == NULL) {
            for (size_t i = 0u; i < kRDXMaxSinkClients; i++) {
                if (!g_state.clients[i].in_use) {
                    slot = &g_state.clients[i];
                    break;
                }
            }
        }
        if (slot != NULL) {
            const bool keep_running =
                slot->in_use && (slot->pid == inClientInfo->mProcessID) && slot->io_running;
            slot->in_use = true;
            slot->client_id = inClientInfo->mClientID;
            slot->pid = inClientInfo->mProcessID;
            slot->authorized = true;
            slot->io_running = keep_running;
            slot->order = g_state.next_client_order++;
        }

        if (slot != NULL &&
            g_state.active_lease_pid == inClientInfo->mProcessID &&
            !pid_has_running_sink_io_locked(inClientInfo->mProcessID)) {
            /* Same active leaseholder opened a fresh client ID while idle: rebind. */
            atomic_store_explicit(&g_state.active_feeder_client_id, inClientInfo->mClientID, memory_order_release);
            notify_lease = true;
        }
    }

    pthread_mutex_unlock(&g_state.mutex);

    if (notify_devices) {
        notify_device_list_changed_async(host);
    }
    if (notify_lease) {
        notify_object_property_async(host, kObjectID_Device_Sink, kRDXMicPropertyClientLease);
    }
    if (notify_armed) {
        notify_object_property_async(host, kObjectID_Device_Sink, kRDXMicPropertyArmed);
    }
    if (notify_sink_running) {
        notify_object_property_async(host, kObjectID_Device_Sink, kAudioDevicePropertyDeviceIsRunning);
    }
    return kAudioHardwareNoError;
}

static OSStatus STDMETHODCALLTYPE rdx_remove_device_client(AudioServerPlugInDriverRef inDriver,
                                                           AudioObjectID inDeviceObjectID,
                                                           const AudioServerPlugInClientInfo *inClientInfo) {
    if (inDriver != &g_driver_interface_ptr || inClientInfo == NULL) {
        return kAudioHardwareIllegalOperationError;
    }
    if (inDeviceObjectID == kObjectID_Device_Input) {
        return kAudioHardwareNoError;
    }
    if (inDeviceObjectID != kObjectID_Device_Sink) {
        return kAudioHardwareBadObjectError;
    }

    bool notify_devices = false;
    bool notify_lease = false;
    bool notify_armed = false;
    bool notify_sink_running = false;
    AudioServerPlugInHostRef host = NULL;

    pthread_mutex_lock(&g_state.mutex);
    host = g_state.host;

    rdx_sink_client_t *slot = find_client_by_id_locked(inClientInfo->mClientID);
    remove_sink_client_slot_locked(slot, &notify_devices, &notify_lease,
                                   &notify_armed, &notify_sink_running);

    pthread_mutex_unlock(&g_state.mutex);

    if (notify_devices) {
        notify_device_list_changed_async(host);
    }
    if (notify_lease) {
        notify_object_property_async(host, kObjectID_Device_Sink, kRDXMicPropertyClientLease);
    }
    if (notify_armed) {
        notify_object_property_async(host, kObjectID_Device_Sink, kRDXMicPropertyArmed);
    }
    if (notify_sink_running) {
        notify_object_property_async(host, kObjectID_Device_Sink, kAudioDevicePropertyDeviceIsRunning);
    }
    return kAudioHardwareNoError;
}

static OSStatus STDMETHODCALLTYPE rdx_perform_config_change(AudioServerPlugInDriverRef inDriver,
                                                            AudioObjectID inDeviceObjectID,
                                                            UInt64 inChangeAction,
                                                            void *inChangeInfo) {
    (void)inDriver;
    (void)inDeviceObjectID;
    (void)inChangeAction;
    (void)inChangeInfo;
    return kAudioHardwareNoError;
}

static OSStatus STDMETHODCALLTYPE rdx_abort_config_change(AudioServerPlugInDriverRef inDriver,
                                                          AudioObjectID inDeviceObjectID,
                                                          UInt64 inChangeAction,
                                                          void *inChangeInfo) {
    (void)inDriver;
    (void)inDeviceObjectID;
    (void)inChangeAction;
    (void)inChangeInfo;
    return kAudioHardwareNoError;
}

/* ============================================================================
 * Property Table Helpers (PlugIn, Box, Device A/B, Stream A/B)
 * ============================================================================ */

static const AudioServerPlugInCustomPropertyInfo k_plugin_custom_props[] = {
    {
        kRDXMicPropertyVersion,
        kAudioServerPlugInCustomPropertyDataTypeCFPropertyList,
        kAudioServerPlugInCustomPropertyDataTypeNone,
    },
    {
        kRDXMicPropertyDiagnostics,
        kAudioServerPlugInCustomPropertyDataTypeCFPropertyList,
        kAudioServerPlugInCustomPropertyDataTypeNone,
    },
};

static const AudioServerPlugInCustomPropertyInfo k_sink_custom_props[] = {
    {
        kRDXMicPropertyVersion,
        kAudioServerPlugInCustomPropertyDataTypeCFPropertyList,
        kAudioServerPlugInCustomPropertyDataTypeNone,
    },
    {
        kRDXMicPropertyClientLease,
        kAudioServerPlugInCustomPropertyDataTypeCFPropertyList,
        kAudioServerPlugInCustomPropertyDataTypeNone,
    },
    {
        kRDXMicPropertyArmed,
        kAudioServerPlugInCustomPropertyDataTypeCFPropertyList,
        kAudioServerPlugInCustomPropertyDataTypeNone,
    },
    {
        kRDXMicPropertyDiagnostics,
        kAudioServerPlugInCustomPropertyDataTypeCFPropertyList,
        kAudioServerPlugInCustomPropertyDataTypeNone,
    },
};

static bool is_device_a_visible_locked(void) {
    return g_state.device_a_published;
}

static Boolean has_plugin_property(const AudioObjectPropertyAddress *addr) {
    if (addr->mScope != kAudioObjectPropertyScopeGlobal ||
        addr->mElement != kAudioObjectPropertyElementMain) {
        return false;
    }
    switch (addr->mSelector) {
        case kAudioObjectPropertyBaseClass:
        case kAudioObjectPropertyClass:
        case kAudioObjectPropertyManufacturer:
        case kAudioObjectPropertyOwnedObjects:
        case kAudioPlugInPropertyBoxList:
        case kAudioPlugInPropertyTranslateUIDToBox:
        case kAudioPlugInPropertyDeviceList:
        case kAudioPlugInPropertyTranslateUIDToDevice:
        case kAudioPlugInPropertyClockDeviceList:
        case kAudioPlugInPropertyTranslateUIDToClockDevice:
        case kAudioPlugInPropertyResourceBundle:
        case kAudioObjectPropertyCustomPropertyInfoList:
        case kRDXMicPropertyVersion:
        case kRDXMicPropertyDiagnostics:
            return true;
        default:
            return false;
    }
}

static Boolean has_box_property(const AudioObjectPropertyAddress *addr) {
    if (addr->mScope != kAudioObjectPropertyScopeGlobal ||
        addr->mElement != kAudioObjectPropertyElementMain) {
        return false;
    }
    switch (addr->mSelector) {
        case kAudioObjectPropertyBaseClass:
        case kAudioObjectPropertyClass:
        case kAudioObjectPropertyOwner:
        case kAudioObjectPropertyOwnedObjects:
        case kAudioObjectPropertyName:
        case kAudioObjectPropertyModelName:
        case kAudioObjectPropertyManufacturer:
        case kAudioObjectPropertySerialNumber:
        case kAudioObjectPropertyFirmwareVersion:
        case kAudioBoxPropertyBoxUID:
        case kAudioBoxPropertyTransportType:
        case kAudioBoxPropertyHasAudio:
        case kAudioBoxPropertyHasVideo:
        case kAudioBoxPropertyHasMIDI:
        case kAudioBoxPropertyIsProtected:
        case kAudioBoxPropertyAcquired:
        case kAudioBoxPropertyAcquisitionFailed:
        case kAudioBoxPropertyDeviceList:
        case kAudioBoxPropertyClockDeviceList:
            return true;
        default:
            return false;
    }
}

static Boolean has_device_property(AudioObjectID dev_id, const AudioObjectPropertyAddress *addr) {
    const bool is_input = (dev_id == kObjectID_Device_Input);
    const AudioObjectPropertyScope dir_scope =
        is_input ? kAudioObjectPropertyScopeInput : kAudioObjectPropertyScopeOutput;

    if (addr->mSelector == kAudioObjectPropertyElementName) {
        return (addr->mElement == 1u) &&
               (addr->mScope == kAudioObjectPropertyScopeGlobal || addr->mScope == dir_scope);
    }
    if (addr->mElement != kAudioObjectPropertyElementMain) {
        return false;
    }
    switch (addr->mSelector) {
        case kAudioObjectPropertyBaseClass:
        case kAudioObjectPropertyClass:
        case kAudioObjectPropertyOwner:
        case kAudioObjectPropertyName:
        case kAudioObjectPropertyModelName:
        case kAudioObjectPropertyManufacturer:
        case kAudioDevicePropertyDeviceUID:
        case kAudioDevicePropertyModelUID:
        case kAudioDevicePropertyTransportType:
        case kAudioDevicePropertyRelatedDevices:
        case kAudioDevicePropertyClockDomain:
        case kAudioDevicePropertyDeviceIsAlive:
        case kAudioDevicePropertyDeviceIsRunning:
        case kAudioDevicePropertyIsHidden:
        case kAudioDevicePropertyNominalSampleRate:
        case kAudioDevicePropertyAvailableNominalSampleRates:
        case kAudioDevicePropertyZeroTimeStampPeriod:
        case kAudioDevicePropertyClockAlgorithm:
        case kAudioDevicePropertyClockIsStable:
#if defined(__MAC_26_0) && __MAC_OS_X_VERSION_MAX_ALLOWED >= __MAC_26_0
        case kAudioDevicePropertyWantsControlsRestored:
        case kAudioDevicePropertyWantsStreamFormatsRestored:
#endif
        case kAudioDevicePropertyConfigurationApplication:
            return addr->mScope == kAudioObjectPropertyScopeGlobal;

        case kAudioObjectPropertyOwnedObjects:
        case kAudioDevicePropertyStreams:
        case kAudioObjectPropertyControlList:
        case kAudioDevicePropertyDeviceCanBeDefaultDevice:
        case kAudioDevicePropertyDeviceCanBeDefaultSystemDevice:
        case kAudioDevicePropertyLatency:
        case kAudioDevicePropertySafetyOffset:
        case kRDXPropBufferFrameSize:
        case kRDXPropBufferFrameSizeRange:
            return addr->mScope == kAudioObjectPropertyScopeGlobal ||
                   addr->mScope == kAudioObjectPropertyScopeInput ||
                   addr->mScope == kAudioObjectPropertyScopeOutput;

        case kAudioDevicePropertyPreferredChannelsForStereo:
        case kAudioDevicePropertyPreferredChannelLayout:
            return addr->mScope == kAudioObjectPropertyScopeGlobal ||
                   addr->mScope == dir_scope;

        case kAudioObjectPropertyCustomPropertyInfoList:
        case kRDXMicPropertyVersion:
        case kRDXMicPropertyClientLease:
        case kRDXMicPropertyArmed:
        case kRDXMicPropertyDiagnostics:
            return (!is_input) && (addr->mScope == kAudioObjectPropertyScopeGlobal);

        default:
            return false;
    }
}

static Boolean has_stream_property(const AudioObjectPropertyAddress *addr) {
    if (addr->mScope != kAudioObjectPropertyScopeGlobal ||
        addr->mElement != kAudioObjectPropertyElementMain) {
        return false;
    }
    switch (addr->mSelector) {
        case kAudioObjectPropertyBaseClass:
        case kAudioObjectPropertyClass:
        case kAudioObjectPropertyOwner:
        case kAudioStreamPropertyIsActive:
        case kAudioStreamPropertyDirection:
        case kAudioStreamPropertyTerminalType:
        case kAudioStreamPropertyStartingChannel:
        case kAudioStreamPropertyLatency:
        case kAudioStreamPropertyVirtualFormat:
        case kAudioStreamPropertyPhysicalFormat:
        case kAudioStreamPropertyAvailableVirtualFormats:
        case kAudioStreamPropertyAvailablePhysicalFormats:
            return true;
        default:
            return false;
    }
}

/* ============================================================================
 * Property Operations: HasProperty, IsPropertySettable, GetSize, GetData, SetData
 * ============================================================================ */

static Boolean STDMETHODCALLTYPE rdx_has_property(AudioServerPlugInDriverRef inDriver,
                                                  AudioObjectID inObjectID,
                                                  pid_t inClientProcessID,
                                                  const AudioObjectPropertyAddress *inAddress) {
    (void)inClientProcessID;
    if (inDriver != &g_driver_interface_ptr || inAddress == NULL) {
        return false;
    }
    switch (inObjectID) {
        case kAudioObjectPlugInObject:
            return has_plugin_property(inAddress);
        case kObjectID_Box:
            return has_box_property(inAddress);
        case kObjectID_Device_Sink:
            return has_device_property(inObjectID, inAddress);
        case kObjectID_Stream_Sink:
            return has_stream_property(inAddress);
        case kObjectID_Device_Input: {
            pthread_mutex_lock(&g_state.mutex);
            const bool vis = is_device_a_visible_locked();
            pthread_mutex_unlock(&g_state.mutex);
            return vis ? has_device_property(inObjectID, inAddress) : false;
        }
        case kObjectID_Stream_Input: {
            pthread_mutex_lock(&g_state.mutex);
            const bool vis = is_device_a_visible_locked();
            pthread_mutex_unlock(&g_state.mutex);
            return vis ? has_stream_property(inAddress) : false;
        }
        default:
            return false;
    }
}

static OSStatus STDMETHODCALLTYPE rdx_is_property_settable(AudioServerPlugInDriverRef inDriver,
                                                           AudioObjectID inObjectID,
                                                           pid_t inClientProcessID,
                                                           const AudioObjectPropertyAddress *inAddress,
                                                           Boolean *outIsSettable) {
    (void)inClientProcessID;
    if (inDriver != &g_driver_interface_ptr || inAddress == NULL || outIsSettable == NULL) {
        return kAudioHardwareIllegalOperationError;
    }
    *outIsSettable = false;

    pthread_mutex_lock(&g_state.mutex);
    OSStatus status = kAudioHardwareNoError;
    switch (inObjectID) {
        case kAudioObjectPlugInObject:
            if (!has_plugin_property(inAddress)) {
                status = kAudioHardwareUnknownPropertyError;
            }
            break;
        case kObjectID_Box:
            if (!has_box_property(inAddress)) {
                status = kAudioHardwareUnknownPropertyError;
            }
            break;
        case kObjectID_Device_Sink:
            if (!has_device_property(inObjectID, inAddress)) {
                status = kAudioHardwareUnknownPropertyError;
            } else if (inAddress->mSelector == kRDXMicPropertyClientLease ||
                       inAddress->mSelector == kRDXMicPropertyArmed ||
                       inAddress->mSelector == kAudioDevicePropertyNominalSampleRate ||
                       inAddress->mSelector == kRDXPropBufferFrameSize) {
                *outIsSettable = true;
            }
            break;
        case kObjectID_Device_Input:
            if (!is_device_a_visible_locked()) {
                status = kAudioHardwareBadObjectError;
            } else if (!has_device_property(inObjectID, inAddress)) {
                status = kAudioHardwareUnknownPropertyError;
            } else if (inAddress->mSelector == kAudioDevicePropertyNominalSampleRate ||
                       inAddress->mSelector == kRDXPropBufferFrameSize) {
                *outIsSettable = true;
            }
            break;
        case kObjectID_Stream_Input:
            if (!is_device_a_visible_locked()) {
                status = kAudioHardwareBadObjectError;
                break;
            }
            /* fallthrough */
        case kObjectID_Stream_Sink:
            if (!has_stream_property(inAddress)) {
                status = kAudioHardwareUnknownPropertyError;
            } else if (inAddress->mSelector == kAudioStreamPropertyVirtualFormat ||
                       inAddress->mSelector == kAudioStreamPropertyPhysicalFormat) {
                *outIsSettable = true;
            }
            break;
        default:
            status = kAudioHardwareBadObjectError;
            break;
    }
    pthread_mutex_unlock(&g_state.mutex);
    return status;
}

static UInt32 collect_plugin_owned_locked(UInt32 qual_size,
                                          const void *qual_data,
                                          AudioObjectID out_ids[3]) {
    UInt32 count = 0u;
    if (qualifier_allows_class(qual_size, qual_data, kAudioBoxClassID)) {
        out_ids[count++] = kObjectID_Box;
    }
    if (qualifier_allows_class(qual_size, qual_data, kAudioDeviceClassID)) {
        out_ids[count++] = kObjectID_Device_Sink;
        if (is_device_a_visible_locked()) {
            out_ids[count++] = kObjectID_Device_Input;
        }
    }
    return count;
}

static UInt32 collect_device_list_locked(AudioObjectID out_ids[2]) {
    UInt32 count = 0u;
    out_ids[count++] = kObjectID_Device_Sink;
    if (is_device_a_visible_locked()) {
        out_ids[count++] = kObjectID_Device_Input;
    }
    return count;
}

static UInt32 collect_device_streams(AudioObjectID dev_id,
                                     AudioObjectPropertyScope scope,
                                     AudioObjectID out_ids[1]) {
    if (dev_id == kObjectID_Device_Input) {
        if (scope == kAudioObjectPropertyScopeGlobal || scope == kAudioObjectPropertyScopeInput) {
            out_ids[0] = kObjectID_Stream_Input;
            return 1u;
        }
        return 0u;
    }
    if (dev_id == kObjectID_Device_Sink) {
        if (scope == kAudioObjectPropertyScopeGlobal || scope == kAudioObjectPropertyScopeOutput) {
            out_ids[0] = kObjectID_Stream_Sink;
            return 1u;
        }
        return 0u;
    }
    return 0u;
}

static OSStatus copy_array_out(const void *src,
                               size_t elem_size,
                               UInt32 count,
                               UInt32 in_data_size,
                               UInt32 *out_data_size,
                               void *out_data) {
    UInt32 max_elems = (elem_size > 0u) ? (UInt32)(in_data_size / elem_size) : 0u;
    UInt32 to_copy = (count < max_elems) ? count : max_elems;
    UInt32 bytes = to_copy * (UInt32)elem_size;
    if (bytes > 0u) {
        memcpy(out_data, src, bytes);
    }
    *out_data_size = bytes;
    return kAudioHardwareNoError;
}

static OSStatus copy_scalar_out(const void *src,
                                UInt32 size,
                                UInt32 in_data_size,
                                UInt32 *out_data_size,
                                void *out_data) {
    if (in_data_size < size) {
        return kAudioHardwareBadPropertySizeError;
    }
    memcpy(out_data, src, size);
    *out_data_size = size;
    return kAudioHardwareNoError;
}

static OSStatus copy_u32_out(UInt32 val,
                             UInt32 in_data_size,
                             UInt32 *out_data_size,
                             void *out_data) {
    return copy_scalar_out(&val, sizeof(val), in_data_size, out_data_size, out_data);
}

static OSStatus copy_cf_out(CFTypeRef obj,
                            UInt32 in_data_size,
                            UInt32 *out_data_size,
                            void *out_data) {
    if (obj == NULL) {
        return kAudioHardwareUnspecifiedError;
    }
    const OSStatus st = copy_scalar_out(&obj, sizeof(obj), in_data_size, out_data_size, out_data);
    if (st != kAudioHardwareNoError) {
        CFRelease(obj);
    }
    return st;
}

static OSStatus STDMETHODCALLTYPE rdx_get_property_data_size(AudioServerPlugInDriverRef inDriver,
                                                             AudioObjectID inObjectID,
                                                             pid_t inClientProcessID,
                                                             const AudioObjectPropertyAddress *inAddress,
                                                             UInt32 inQualifierDataSize,
                                                             const void *inQualifierData,
                                                             UInt32 *outDataSize) {
    (void)inClientProcessID;
    if (inDriver != &g_driver_interface_ptr || inAddress == NULL || outDataSize == NULL) {
        return kAudioHardwareIllegalOperationError;
    }
    *outDataSize = 0u;

    pthread_mutex_lock(&g_state.mutex);
    OSStatus status = kAudioHardwareNoError;

    switch (inObjectID) {
        case kAudioObjectPlugInObject:
            if (!has_plugin_property(inAddress)) {
                status = kAudioHardwareUnknownPropertyError;
                break;
            }
            switch (inAddress->mSelector) {
                case kAudioObjectPropertyBaseClass:
                case kAudioObjectPropertyClass:
                    *outDataSize = sizeof(AudioClassID);
                    break;
                case kAudioObjectPropertyManufacturer:
                case kAudioPlugInPropertyResourceBundle:
                    *outDataSize = sizeof(CFStringRef);
                    break;
                case kAudioObjectPropertyOwnedObjects: {
                    AudioObjectID ids[3];
                    const UInt32 n = collect_plugin_owned_locked(inQualifierDataSize, inQualifierData, ids);
                    *outDataSize = n * (UInt32)sizeof(AudioObjectID);
                    break;
                }
                case kAudioPlugInPropertyBoxList:
                    *outDataSize = sizeof(AudioObjectID);
                    break;
                case kAudioPlugInPropertyTranslateUIDToBox:
                case kAudioPlugInPropertyTranslateUIDToDevice:
                case kAudioPlugInPropertyTranslateUIDToClockDevice:
                    *outDataSize = sizeof(AudioObjectID);
                    break;
                case kAudioPlugInPropertyDeviceList: {
                    AudioObjectID ids[2];
                    *outDataSize = collect_device_list_locked(ids) * (UInt32)sizeof(AudioObjectID);
                    break;
                }
                case kAudioPlugInPropertyClockDeviceList:
                    *outDataSize = 0u;
                    break;
                case kAudioObjectPropertyCustomPropertyInfoList:
                    *outDataSize = (UInt32)sizeof(k_plugin_custom_props);
                    break;
                case kRDXMicPropertyVersion:
                case kRDXMicPropertyDiagnostics:
                    *outDataSize = sizeof(CFPropertyListRef);
                    break;
                default:
                    status = kAudioHardwareUnknownPropertyError;
                    break;
            }
            break;

        case kObjectID_Box:
            if (!has_box_property(inAddress)) {
                status = kAudioHardwareUnknownPropertyError;
                break;
            }
            switch (inAddress->mSelector) {
                case kAudioObjectPropertyBaseClass:
                case kAudioObjectPropertyClass:
                    *outDataSize = sizeof(AudioClassID);
                    break;
                case kAudioObjectPropertyOwner:
                    *outDataSize = sizeof(AudioObjectID);
                    break;
                case kAudioObjectPropertyOwnedObjects:
                case kAudioBoxPropertyClockDeviceList:
                    *outDataSize = 0u;
                    break;
                case kAudioObjectPropertyName:
                case kAudioObjectPropertyModelName:
                case kAudioObjectPropertyManufacturer:
                case kAudioObjectPropertySerialNumber:
                case kAudioObjectPropertyFirmwareVersion:
                case kAudioBoxPropertyBoxUID:
                    *outDataSize = sizeof(CFStringRef);
                    break;
                case kAudioBoxPropertyTransportType:
                case kAudioBoxPropertyHasAudio:
                case kAudioBoxPropertyHasVideo:
                case kAudioBoxPropertyHasMIDI:
                case kAudioBoxPropertyIsProtected:
                case kAudioBoxPropertyAcquired:
                    *outDataSize = sizeof(UInt32);
                    break;
                case kAudioBoxPropertyAcquisitionFailed:
                    *outDataSize = sizeof(OSStatus);
                    break;
                case kAudioBoxPropertyDeviceList: {
                    AudioObjectID ids[2];
                    *outDataSize = collect_device_list_locked(ids) * (UInt32)sizeof(AudioObjectID);
                    break;
                }
                default:
                    status = kAudioHardwareUnknownPropertyError;
                    break;
            }
            break;

        case kObjectID_Device_Input:
            if (!is_device_a_visible_locked()) {
                status = kAudioHardwareBadObjectError;
                break;
            }
            /* fallthrough */
        case kObjectID_Device_Sink:
            if (!has_device_property(inObjectID, inAddress)) {
                status = kAudioHardwareUnknownPropertyError;
                break;
            }
            switch (inAddress->mSelector) {
                case kAudioObjectPropertyBaseClass:
                case kAudioObjectPropertyClass:
                    *outDataSize = sizeof(AudioClassID);
                    break;
                case kAudioObjectPropertyOwner:
                case kAudioDevicePropertyRelatedDevices:
                    *outDataSize = sizeof(AudioObjectID);
                    break;
                case kAudioObjectPropertyOwnedObjects: {
                    AudioObjectID st[1];
                    UInt32 n = collect_device_streams(inObjectID, inAddress->mScope, st);
                    if (n > 0u && !qualifier_allows_class(inQualifierDataSize, inQualifierData, kAudioStreamClassID)) {
                        n = 0u;
                    }
                    *outDataSize = n * (UInt32)sizeof(AudioObjectID);
                    break;
                }
                case kAudioDevicePropertyStreams: {
                    AudioObjectID st[1];
                    *outDataSize = collect_device_streams(inObjectID, inAddress->mScope, st) *
                                   (UInt32)sizeof(AudioObjectID);
                    break;
                }
                case kAudioObjectPropertyControlList:
                    *outDataSize = 0u;
                    break;
                case kAudioObjectPropertyName:
                case kAudioObjectPropertyModelName:
                case kAudioObjectPropertyManufacturer:
                case kAudioObjectPropertyElementName:
                case kAudioDevicePropertyDeviceUID:
                case kAudioDevicePropertyModelUID:
                case kAudioDevicePropertyConfigurationApplication:
                    *outDataSize = sizeof(CFStringRef);
                    break;
                case kAudioDevicePropertyTransportType:
                case kAudioDevicePropertyClockDomain:
                case kAudioDevicePropertyDeviceIsAlive:
                case kAudioDevicePropertyDeviceIsRunning:
                case kAudioDevicePropertyDeviceCanBeDefaultDevice:
                case kAudioDevicePropertyDeviceCanBeDefaultSystemDevice:
                case kAudioDevicePropertyLatency:
                case kAudioDevicePropertySafetyOffset:
                case kAudioDevicePropertyIsHidden:
                case kAudioDevicePropertyZeroTimeStampPeriod:
                case kAudioDevicePropertyClockAlgorithm:
                case kAudioDevicePropertyClockIsStable:
#if defined(__MAC_26_0) && __MAC_OS_X_VERSION_MAX_ALLOWED >= __MAC_26_0
                case kAudioDevicePropertyWantsControlsRestored:
                case kAudioDevicePropertyWantsStreamFormatsRestored:
#endif
                case kRDXPropBufferFrameSize:
                    *outDataSize = sizeof(UInt32);
                    break;
                case kAudioDevicePropertyNominalSampleRate:
                    *outDataSize = sizeof(Float64);
                    break;
                case kAudioDevicePropertyAvailableNominalSampleRates:
                case kRDXPropBufferFrameSizeRange:
                    *outDataSize = sizeof(AudioValueRange);
                    break;
                case kAudioDevicePropertyPreferredChannelsForStereo:
                    *outDataSize = 2u * (UInt32)sizeof(UInt32);
                    break;
                case kAudioDevicePropertyPreferredChannelLayout:
                    *outDataSize = (UInt32)sizeof(AudioChannelLayout);
                    break;
                case kAudioObjectPropertyCustomPropertyInfoList:
                    *outDataSize = (UInt32)sizeof(k_sink_custom_props);
                    break;
                case kRDXMicPropertyVersion:
                case kRDXMicPropertyClientLease:
                case kRDXMicPropertyArmed:
                case kRDXMicPropertyDiagnostics:
                    *outDataSize = sizeof(CFPropertyListRef);
                    break;
                default:
                    status = kAudioHardwareUnknownPropertyError;
                    break;
            }
            break;

        case kObjectID_Stream_Input:
            if (!is_device_a_visible_locked()) {
                status = kAudioHardwareBadObjectError;
                break;
            }
            /* fallthrough */
        case kObjectID_Stream_Sink:
            if (!has_stream_property(inAddress)) {
                status = kAudioHardwareUnknownPropertyError;
                break;
            }
            switch (inAddress->mSelector) {
                case kAudioObjectPropertyBaseClass:
                case kAudioObjectPropertyClass:
                    *outDataSize = sizeof(AudioClassID);
                    break;
                case kAudioObjectPropertyOwner:
                    *outDataSize = sizeof(AudioObjectID);
                    break;
                case kAudioStreamPropertyIsActive:
                case kAudioStreamPropertyDirection:
                case kAudioStreamPropertyTerminalType:
                case kAudioStreamPropertyStartingChannel:
                case kAudioStreamPropertyLatency:
                    *outDataSize = sizeof(UInt32);
                    break;
                case kAudioStreamPropertyVirtualFormat:
                case kAudioStreamPropertyPhysicalFormat:
                    *outDataSize = sizeof(AudioStreamBasicDescription);
                    break;
                case kAudioStreamPropertyAvailableVirtualFormats:
                case kAudioStreamPropertyAvailablePhysicalFormats:
                    *outDataSize = sizeof(AudioStreamRangedDescription);
                    break;
                default:
                    status = kAudioHardwareUnknownPropertyError;
                    break;
            }
            break;

        default:
            status = kAudioHardwareBadObjectError;
            break;
    }

    pthread_mutex_unlock(&g_state.mutex);
    return status;
}

static OSStatus STDMETHODCALLTYPE rdx_get_property_data(AudioServerPlugInDriverRef inDriver,
                                                        AudioObjectID inObjectID,
                                                        pid_t inClientProcessID,
                                                        const AudioObjectPropertyAddress *inAddress,
                                                        UInt32 inQualifierDataSize,
                                                        const void *inQualifierData,
                                                        UInt32 inDataSize,
                                                        UInt32 *outDataSize,
                                                        void *outData) {
    if (inDriver != &g_driver_interface_ptr || inAddress == NULL ||
        outDataSize == NULL || (inDataSize > 0u && outData == NULL)) {
        return kAudioHardwareIllegalOperationError;
    }
    *outDataSize = 0u;
    const rdx_virtmic_channel_info_t *cfg = channel_cfg();

    pthread_mutex_lock(&g_state.mutex);
    OSStatus status = kAudioHardwareNoError;

    switch (inObjectID) {
        case kAudioObjectPlugInObject:
            if (!has_plugin_property(inAddress)) {
                status = kAudioHardwareUnknownPropertyError;
                break;
            }
            switch (inAddress->mSelector) {
                case kAudioObjectPropertyBaseClass:
                    status = copy_u32_out(kAudioObjectClassID, inDataSize, outDataSize, outData);
                    break;
                case kAudioObjectPropertyClass:
                    status = copy_u32_out(kAudioPlugInClassID, inDataSize, outDataSize, outData);
                    break;
                case kAudioObjectPropertyManufacturer:
                    status = copy_cf_out(copy_cf_str("RDX"), inDataSize, outDataSize, outData);
                    break;
                case kAudioPlugInPropertyResourceBundle:
                    status = copy_cf_out(copy_cf_str(""), inDataSize, outDataSize, outData);
                    break;
                case kAudioObjectPropertyOwnedObjects: {
                    AudioObjectID ids[3];
                    const UInt32 n = collect_plugin_owned_locked(inQualifierDataSize, inQualifierData, ids);
                    status = copy_array_out(ids, sizeof(AudioObjectID), n, inDataSize, outDataSize, outData);
                    break;
                }
                case kAudioPlugInPropertyBoxList: {
                    AudioObjectID id = kObjectID_Box;
                    status = copy_array_out(&id, sizeof(AudioObjectID), 1u, inDataSize, outDataSize, outData);
                    break;
                }
                case kAudioPlugInPropertyTranslateUIDToBox: {
                    AudioObjectID id = kAudioObjectUnknown;
                    if (inQualifierDataSize == sizeof(CFStringRef) && inQualifierData != NULL) {
                        CFStringRef q = *(const CFStringRef *)inQualifierData;
                        if (cf_string_equals_cstr(q, cfg->box_uid)) {
                            id = kObjectID_Box;
                        }
                    }
                    status = copy_u32_out(id, inDataSize, outDataSize, outData);
                    break;
                }
                case kAudioPlugInPropertyDeviceList: {
                    AudioObjectID ids[2];
                    const UInt32 n = collect_device_list_locked(ids);
                    status = copy_array_out(ids, sizeof(AudioObjectID), n, inDataSize, outDataSize, outData);
                    break;
                }
                case kAudioPlugInPropertyTranslateUIDToDevice: {
                    AudioObjectID id = kAudioObjectUnknown;
                    if (inQualifierDataSize == sizeof(CFStringRef) && inQualifierData != NULL) {
                        CFStringRef q = *(const CFStringRef *)inQualifierData;
                        if (cf_string_equals_cstr(q, cfg->sink_uid)) {
                            id = kObjectID_Device_Sink;
                        } else if (is_device_a_visible_locked() && cf_string_equals_cstr(q, cfg->input_uid)) {
                            id = kObjectID_Device_Input;
                        }
                    }
                    status = copy_u32_out(id, inDataSize, outDataSize, outData);
                    break;
                }
                case kAudioPlugInPropertyClockDeviceList:
                    *outDataSize = 0u;
                    break;
                case kAudioPlugInPropertyTranslateUIDToClockDevice:
                    status = copy_u32_out(kAudioObjectUnknown, inDataSize, outDataSize, outData);
                    break;
                case kAudioObjectPropertyCustomPropertyInfoList:
                    status = copy_array_out(k_plugin_custom_props,
                                            sizeof(AudioServerPlugInCustomPropertyInfo),
                                            (UInt32)(sizeof(k_plugin_custom_props) / sizeof(k_plugin_custom_props[0])),
                                            inDataSize, outDataSize, outData);
                    break;
                case kRDXMicPropertyVersion:
                    status = copy_cf_out(copy_version_plist(), inDataSize, outDataSize, outData);
                    break;
                case kRDXMicPropertyDiagnostics:
                    status = copy_cf_out(copy_diagnostics_plist_locked(), inDataSize, outDataSize, outData);
                    break;
                default:
                    status = kAudioHardwareUnknownPropertyError;
                    break;
            }
            break;

        case kObjectID_Box:
            if (!has_box_property(inAddress)) {
                status = kAudioHardwareUnknownPropertyError;
                break;
            }
            switch (inAddress->mSelector) {
                case kAudioObjectPropertyBaseClass:
                    status = copy_u32_out(kAudioObjectClassID, inDataSize, outDataSize, outData);
                    break;
                case kAudioObjectPropertyClass:
                    status = copy_u32_out(kAudioBoxClassID, inDataSize, outDataSize, outData);
                    break;
                case kAudioObjectPropertyOwner:
                    status = copy_u32_out(kAudioObjectPlugInObject, inDataSize, outDataSize, outData);
                    break;
                case kAudioObjectPropertyOwnedObjects:
                case kAudioBoxPropertyClockDeviceList:
                    *outDataSize = 0u;
                    break;
                case kAudioObjectPropertyName:
                    status = copy_cf_out(copy_cf_str(cfg->box_name), inDataSize, outDataSize, outData);
                    break;
                case kAudioObjectPropertyModelName:
                    status = copy_cf_out(copy_cf_str("RDX Virtual Audio"), inDataSize, outDataSize, outData);
                    break;
                case kAudioObjectPropertyManufacturer:
                    status = copy_cf_out(copy_cf_str("RDX"), inDataSize, outDataSize, outData);
                    break;
                case kAudioObjectPropertySerialNumber:
                    status = copy_cf_out(copy_cf_str(cfg->channel_name), inDataSize, outDataSize, outData);
                    break;
                case kAudioObjectPropertyFirmwareVersion:
                    status = copy_cf_out(copy_cf_str("1"), inDataSize, outDataSize, outData);
                    break;
                case kAudioBoxPropertyBoxUID:
                    status = copy_cf_out(copy_cf_str(cfg->box_uid), inDataSize, outDataSize, outData);
                    break;
                case kAudioBoxPropertyTransportType:
                    status = copy_u32_out(kAudioDeviceTransportTypeVirtual, inDataSize, outDataSize, outData);
                    break;
                case kAudioBoxPropertyHasAudio:
                case kAudioBoxPropertyAcquired:
                    status = copy_u32_out(1u, inDataSize, outDataSize, outData);
                    break;
                case kAudioBoxPropertyHasVideo:
                case kAudioBoxPropertyHasMIDI:
                case kAudioBoxPropertyIsProtected:
                    status = copy_u32_out(0u, inDataSize, outDataSize, outData);
                    break;
                case kAudioBoxPropertyAcquisitionFailed: {
                    OSStatus v = kAudioHardwareNoError;
                    status = copy_scalar_out(&v, sizeof(v), inDataSize, outDataSize, outData);
                    break;
                }
                case kAudioBoxPropertyDeviceList: {
                    AudioObjectID ids[2];
                    const UInt32 n = collect_device_list_locked(ids);
                    status = copy_array_out(ids, sizeof(AudioObjectID), n, inDataSize, outDataSize, outData);
                    break;
                }
                default:
                    status = kAudioHardwareUnknownPropertyError;
                    break;
            }
            break;

        case kObjectID_Device_Input:
            if (!is_device_a_visible_locked()) {
                status = kAudioHardwareBadObjectError;
                break;
            }
            /* fallthrough */
        case kObjectID_Device_Sink: {
            if (!has_device_property(inObjectID, inAddress)) {
                status = kAudioHardwareUnknownPropertyError;
                break;
            }
            const bool is_input = (inObjectID == kObjectID_Device_Input);
            switch (inAddress->mSelector) {
                case kAudioObjectPropertyBaseClass:
                    status = copy_u32_out(kAudioObjectClassID, inDataSize, outDataSize, outData);
                    break;
                case kAudioObjectPropertyClass:
                    status = copy_u32_out(kAudioDeviceClassID, inDataSize, outDataSize, outData);
                    break;
                case kAudioObjectPropertyOwner:
                    status = copy_u32_out(kAudioObjectPlugInObject, inDataSize, outDataSize, outData);
                    break;
                case kAudioDevicePropertyRelatedDevices: {
                    AudioObjectID v = inObjectID;
                    status = copy_array_out(&v, sizeof(AudioObjectID), 1u, inDataSize, outDataSize, outData);
                    break;
                }
                case kAudioObjectPropertyOwnedObjects: {
                    AudioObjectID st[1];
                    UInt32 n = collect_device_streams(inObjectID, inAddress->mScope, st);
                    if (n > 0u && !qualifier_allows_class(inQualifierDataSize, inQualifierData, kAudioStreamClassID)) {
                        n = 0u;
                    }
                    status = copy_array_out(st, sizeof(AudioObjectID), n, inDataSize, outDataSize, outData);
                    break;
                }
                case kAudioDevicePropertyStreams: {
                    AudioObjectID st[1];
                    const UInt32 n = collect_device_streams(inObjectID, inAddress->mScope, st);
                    status = copy_array_out(st, sizeof(AudioObjectID), n, inDataSize, outDataSize, outData);
                    break;
                }
                case kAudioObjectPropertyControlList:
                    *outDataSize = 0u;
                    break;
                case kAudioObjectPropertyName:
                    status = copy_cf_out(copy_cf_str(is_input ? cfg->display_name : cfg->sink_name),
                                         inDataSize, outDataSize, outData);
                    break;
                case kAudioObjectPropertyModelName:
                    status = copy_cf_out(copy_cf_str(is_input ? "RDX Virtual Microphone"
                                                              : "RDX Virtual Microphone Sink"),
                                         inDataSize, outDataSize, outData);
                    break;
                case kAudioObjectPropertyManufacturer:
                    status = copy_cf_out(copy_cf_str("RDX"), inDataSize, outDataSize, outData);
                    break;
                case kAudioObjectPropertyElementName:
                    status = copy_cf_out(copy_cf_str("Mono"), inDataSize, outDataSize, outData);
                    break;
                case kAudioDevicePropertyDeviceUID:
                    status = copy_cf_out(copy_cf_str(is_input ? cfg->input_uid : cfg->sink_uid),
                                         inDataSize, outDataSize, outData);
                    break;
                case kAudioDevicePropertyModelUID:
                    status = copy_cf_out(copy_cf_str(is_input ? "dev.panicisreal.rdx.mic.model.input"
                                                              : "dev.panicisreal.rdx.mic.model.sink"),
                                         inDataSize, outDataSize, outData);
                    break;
                case kAudioDevicePropertyConfigurationApplication:
                    status = copy_cf_out(copy_cf_str("com.apple.audio.AudioMIDISetup"),
                                         inDataSize, outDataSize, outData);
                    break;
                case kAudioDevicePropertyTransportType:
                    status = copy_u32_out(kAudioDeviceTransportTypeVirtual, inDataSize, outDataSize, outData);
                    break;
                case kAudioDevicePropertyClockDomain:
                    status = copy_u32_out(cfg->clock_domain, inDataSize, outDataSize, outData);
                    break;
                case kAudioDevicePropertyDeviceIsAlive:
                case kAudioDevicePropertyClockIsStable:
                    status = copy_u32_out(1u, inDataSize, outDataSize, outData);
                    break;
                case kAudioDevicePropertyDeviceIsRunning:
                    status = copy_u32_out((is_input ? g_state.input_io_count : g_state.sink_io_count) > 0u ? 1u : 0u,
                                          inDataSize, outDataSize, outData);
                    break;
                case kAudioDevicePropertyDeviceCanBeDefaultDevice:
                    status = copy_u32_out((is_input && inAddress->mScope == kAudioObjectPropertyScopeInput) ? 1u : 0u,
                                          inDataSize, outDataSize, outData);
                    break;
                case kAudioDevicePropertyDeviceCanBeDefaultSystemDevice:
                case kAudioDevicePropertyLatency:
                case kAudioDevicePropertySafetyOffset:
#if defined(__MAC_26_0) && __MAC_OS_X_VERSION_MAX_ALLOWED >= __MAC_26_0
                case kAudioDevicePropertyWantsControlsRestored:
                case kAudioDevicePropertyWantsStreamFormatsRestored:
#endif
                    status = copy_u32_out(0u, inDataSize, outDataSize, outData);
                    break;
                case kAudioDevicePropertyIsHidden:
                    status = copy_u32_out(is_input ? 0u : 1u, inDataSize, outDataSize, outData);
                    break;
                case kAudioDevicePropertyZeroTimeStampPeriod:
                    status = copy_u32_out(RDX_VIRTMIC_ZERO_TS_PERIOD, inDataSize, outDataSize, outData);
                    break;
                case kAudioDevicePropertyClockAlgorithm:
                    status = copy_u32_out(kAudioDeviceClockAlgorithmRaw, inDataSize, outDataSize, outData);
                    break;
                case kRDXPropBufferFrameSize:
                    status = copy_u32_out(is_input ? g_state.input_buffer_frames : g_state.sink_buffer_frames,
                                          inDataSize, outDataSize, outData);
                    break;
                case kRDXPropBufferFrameSizeRange: {
                    AudioValueRange r = {
                        (Float64)RDX_VIRTMIC_MIN_BUFFER_FRAMES,
                        (Float64)RDX_VIRTMIC_MAX_BUFFER_FRAMES,
                    };
                    status = copy_scalar_out(&r, sizeof(r), inDataSize, outDataSize, outData);
                    break;
                }
                case kAudioDevicePropertyNominalSampleRate: {
                    Float64 v = RDX_VIRTMIC_SAMPLE_RATE;
                    status = copy_scalar_out(&v, sizeof(v), inDataSize, outDataSize, outData);
                    break;
                }
                case kAudioDevicePropertyAvailableNominalSampleRates: {
                    AudioValueRange r = { RDX_VIRTMIC_SAMPLE_RATE, RDX_VIRTMIC_SAMPLE_RATE };
                    status = copy_array_out(&r, sizeof(r), 1u, inDataSize, outDataSize, outData);
                    break;
                }
                case kAudioDevicePropertyPreferredChannelsForStereo: {
                    UInt32 ch[2] = { 1u, 1u };
                    status = copy_scalar_out(ch, sizeof(ch), inDataSize, outDataSize, outData);
                    break;
                }
                case kAudioDevicePropertyPreferredChannelLayout: {
                    AudioChannelLayout layout;
                    memset(&layout, 0, sizeof(layout));
                    layout.mChannelLayoutTag = kAudioChannelLayoutTag_UseChannelDescriptions;
                    layout.mNumberChannelDescriptions = 1u;
                    layout.mChannelDescriptions[0].mChannelLabel = kAudioChannelLabel_Mono;
                    status = copy_scalar_out(&layout, sizeof(layout), inDataSize, outDataSize, outData);
                    break;
                }
                case kAudioObjectPropertyCustomPropertyInfoList:
                    status = copy_array_out(k_sink_custom_props,
                                            sizeof(AudioServerPlugInCustomPropertyInfo),
                                            (UInt32)(sizeof(k_sink_custom_props) / sizeof(k_sink_custom_props[0])),
                                            inDataSize, outDataSize, outData);
                    break;
                case kRDXMicPropertyVersion:
                    status = copy_cf_out(copy_version_plist(), inDataSize, outDataSize, outData);
                    break;
                case kRDXMicPropertyClientLease:
                    status = copy_cf_out(copy_lease_plist_locked(inClientProcessID), inDataSize, outDataSize, outData);
                    break;
                case kRDXMicPropertyArmed:
                    status = copy_cf_out(copy_armed_plist(), inDataSize, outDataSize, outData);
                    break;
                case kRDXMicPropertyDiagnostics:
                    status = copy_cf_out(copy_diagnostics_plist_locked(), inDataSize, outDataSize, outData);
                    break;
                default:
                    status = kAudioHardwareUnknownPropertyError;
                    break;
            }
            break;
        }

        case kObjectID_Stream_Input:
            if (!is_device_a_visible_locked()) {
                status = kAudioHardwareBadObjectError;
                break;
            }
            /* fallthrough */
        case kObjectID_Stream_Sink: {
            if (!has_stream_property(inAddress)) {
                status = kAudioHardwareUnknownPropertyError;
                break;
            }
            const bool is_input = (inObjectID == kObjectID_Stream_Input);
            switch (inAddress->mSelector) {
                case kAudioObjectPropertyBaseClass:
                    status = copy_u32_out(kAudioObjectClassID, inDataSize, outDataSize, outData);
                    break;
                case kAudioObjectPropertyClass:
                    status = copy_u32_out(kAudioStreamClassID, inDataSize, outDataSize, outData);
                    break;
                case kAudioObjectPropertyOwner:
                    status = copy_u32_out(is_input ? kObjectID_Device_Input : kObjectID_Device_Sink,
                                          inDataSize, outDataSize, outData);
                    break;
                case kAudioStreamPropertyIsActive:
                case kAudioStreamPropertyStartingChannel:
                    status = copy_u32_out(1u, inDataSize, outDataSize, outData);
                    break;
                case kAudioStreamPropertyDirection:
                    /* AudioHardwareBase.h: 0 = output, 1 = input. */
                    status = copy_u32_out(is_input ? 1u : 0u, inDataSize, outDataSize, outData);
                    break;
                case kAudioStreamPropertyTerminalType:
                    status = copy_u32_out(is_input ? kAudioStreamTerminalTypeMicrophone
                                                   : kAudioStreamTerminalTypeUnknown,
                                          inDataSize, outDataSize, outData);
                    break;
                case kAudioStreamPropertyLatency:
                    status = copy_u32_out(0u, inDataSize, outDataSize, outData);
                    break;
                case kAudioStreamPropertyVirtualFormat:
                case kAudioStreamPropertyPhysicalFormat: {
                    AudioStreamBasicDescription f = make_stream_asbd();
                    status = copy_scalar_out(&f, sizeof(f), inDataSize, outDataSize, outData);
                    break;
                }
                case kAudioStreamPropertyAvailableVirtualFormats:
                case kAudioStreamPropertyAvailablePhysicalFormats: {
                    AudioStreamRangedDescription r;
                    r.mFormat = make_stream_asbd();
                    r.mSampleRateRange.mMinimum = RDX_VIRTMIC_SAMPLE_RATE;
                    r.mSampleRateRange.mMaximum = RDX_VIRTMIC_SAMPLE_RATE;
                    status = copy_array_out(&r, sizeof(r), 1u, inDataSize, outDataSize, outData);
                    break;
                }
                default:
                    status = kAudioHardwareUnknownPropertyError;
                    break;
            }
            break;
        }

        default:
            status = kAudioHardwareBadObjectError;
            break;
    }

    pthread_mutex_unlock(&g_state.mutex);
    return status;
}

static OSStatus STDMETHODCALLTYPE rdx_set_property_data(AudioServerPlugInDriverRef inDriver,
                                                        AudioObjectID inObjectID,
                                                        pid_t inClientProcessID,
                                                        const AudioObjectPropertyAddress *inAddress,
                                                        UInt32 inQualifierDataSize,
                                                        const void *inQualifierData,
                                                        UInt32 inDataSize,
                                                        const void *inData) {
    (void)inQualifierDataSize;
    (void)inQualifierData;
    if (inDriver != &g_driver_interface_ptr || inAddress == NULL || inData == NULL) {
        return kAudioHardwareIllegalOperationError;
    }

    bool notify_devices = false;
    bool notify_lease = false;
    bool notify_armed = false;
    bool notify_bufsize = false;
    AudioServerPlugInHostRef host = NULL;
    OSStatus status = kAudioHardwareBadObjectError;

    pthread_mutex_lock(&g_state.mutex);
    host = g_state.host;

    if (inObjectID == kAudioObjectPlugInObject) {
        status = has_plugin_property(inAddress)
                     ? kAudioHardwareUnsupportedOperationError
                     : kAudioHardwareUnknownPropertyError;
    } else if (inObjectID == kObjectID_Box) {
        status = has_box_property(inAddress)
                     ? kAudioHardwareUnsupportedOperationError
                     : kAudioHardwareUnknownPropertyError;
    } else if (inObjectID == kObjectID_Device_Sink) {
        if (!has_device_property(inObjectID, inAddress)) {
            status = kAudioHardwareUnknownPropertyError;
        } else switch (inAddress->mSelector) {
            case kRDXMicPropertyClientLease:
                if (inDataSize != sizeof(CFPropertyListRef)) {
                    status = kAudioHardwareBadPropertySizeError;
                } else {
                    CFPropertyListRef plist = *(const CFPropertyListRef *)inData;
                    status = handle_set_client_lease(inClientProcessID, plist,
                                                     &notify_devices, &notify_lease, &notify_armed);
                }
                break;

            case kRDXMicPropertyArmed:
                if (inDataSize != sizeof(CFPropertyListRef)) {
                    status = kAudioHardwareBadPropertySizeError;
                } else {
                    CFPropertyListRef plist = *(const CFPropertyListRef *)inData;
                    status = handle_set_armed(inClientProcessID, plist, &notify_armed);
                }
                break;

            case kAudioDevicePropertyNominalSampleRate:
                if (inDataSize != sizeof(Float64)) {
                    status = kAudioHardwareBadPropertySizeError;
                } else {
                    const Float64 rate = *(const Float64 *)inData;
                    status = (rate == RDX_VIRTMIC_SAMPLE_RATE)
                                 ? kAudioHardwareNoError
                                 : kAudioDeviceUnsupportedFormatError;
                }
                break;

            case kRDXPropBufferFrameSize:
                if (inDataSize != sizeof(UInt32)) {
                    status = kAudioHardwareBadPropertySizeError;
                } else {
                    const UInt32 frames = *(const UInt32 *)inData;
                    if (frames < RDX_VIRTMIC_MIN_BUFFER_FRAMES || frames > RDX_VIRTMIC_MAX_BUFFER_FRAMES) {
                        status = kAudioHardwareIllegalOperationError;
                    } else {
                        notify_bufsize = (g_state.sink_buffer_frames != frames);
                        g_state.sink_buffer_frames = frames;
                        status = kAudioHardwareNoError;
                    }
                }
                break;

            default:
                status = kAudioHardwareUnsupportedOperationError;
                break;
        }
    } else if (inObjectID == kObjectID_Device_Input) {
        if (!is_device_a_visible_locked()) {
            status = kAudioHardwareBadObjectError;
        } else if (!has_device_property(inObjectID, inAddress)) {
            status = kAudioHardwareUnknownPropertyError;
        } else if (inAddress->mSelector == kAudioDevicePropertyNominalSampleRate) {
            if (inDataSize != sizeof(Float64)) {
                status = kAudioHardwareBadPropertySizeError;
            } else {
                const Float64 rate = *(const Float64 *)inData;
                status = (rate == RDX_VIRTMIC_SAMPLE_RATE)
                             ? kAudioHardwareNoError
                             : kAudioDeviceUnsupportedFormatError;
            }
        } else if (inAddress->mSelector == kRDXPropBufferFrameSize) {
            if (inDataSize != sizeof(UInt32)) {
                status = kAudioHardwareBadPropertySizeError;
            } else {
                const UInt32 frames = *(const UInt32 *)inData;
                if (frames < RDX_VIRTMIC_MIN_BUFFER_FRAMES || frames > RDX_VIRTMIC_MAX_BUFFER_FRAMES) {
                    status = kAudioHardwareIllegalOperationError;
                } else {
                    notify_bufsize = (g_state.input_buffer_frames != frames);
                    g_state.input_buffer_frames = frames;
                    status = kAudioHardwareNoError;
                }
            }
        } else {
            status = kAudioHardwareUnsupportedOperationError;
        }
    } else if (inObjectID == kObjectID_Stream_Sink ||
               (inObjectID == kObjectID_Stream_Input && is_device_a_visible_locked())) {
        if (!has_stream_property(inAddress)) {
            status = kAudioHardwareUnknownPropertyError;
        } else if (inAddress->mSelector == kAudioStreamPropertyVirtualFormat ||
            inAddress->mSelector == kAudioStreamPropertyPhysicalFormat) {
            if (inDataSize != sizeof(AudioStreamBasicDescription)) {
                status = kAudioHardwareBadPropertySizeError;
            } else {
                const AudioStreamBasicDescription *f = (const AudioStreamBasicDescription *)inData;
                status = asbd_matches_supported(f)
                             ? kAudioHardwareNoError
                             : kAudioDeviceUnsupportedFormatError;
            }
        } else {
            status = kAudioHardwareUnsupportedOperationError;
        }
    } else if (inObjectID == kObjectID_Stream_Input) {
        status = kAudioHardwareBadObjectError;
    }

    pthread_mutex_unlock(&g_state.mutex);

    if (notify_devices) {
        notify_device_list_changed_async(host);
    }
    if (notify_lease) {
        notify_object_property_async(host, kObjectID_Device_Sink, kRDXMicPropertyClientLease);
    }
    if (notify_armed) {
        notify_object_property_async(host, kObjectID_Device_Sink, kRDXMicPropertyArmed);
    }
    if (notify_bufsize) {
        notify_object_property_async(host, inObjectID, kRDXPropBufferFrameSize);
    }
    return status;
}

/* ============================================================================
 * IO Lifecycle & Real-Time Audio Path
 * ============================================================================ */

static OSStatus STDMETHODCALLTYPE rdx_start_io(AudioServerPlugInDriverRef inDriver,
                                               AudioObjectID inDeviceObjectID,
                                               UInt32 inClientID) {
    if (inDriver != &g_driver_interface_ptr) {
        return kAudioHardwareIllegalOperationError;
    }

    bool notify_running = false;
    AudioServerPlugInHostRef host = NULL;
    OSStatus status = kAudioHardwareNoError;

    pthread_mutex_lock(&g_state.mutex);
    host = g_state.host;

    if (inDeviceObjectID == kObjectID_Device_Sink) {
        if (inClientID != kAudioServerPlugInHostClientID) {
            rdx_sink_client_t *c = find_client_by_id_locked(inClientID);
            if (c == NULL || !c->authorized) {
                g_state.last_auth_result = RDX_VIRTMIC_AUTH_NOT_AUTHORIZED;
                status = kAudioHardwareIllegalOperationError;
            } else if (!c->io_running) {
                if (g_state.active_lease_pid == c->pid && !pid_has_running_sink_io_locked(c->pid)) {
                    atomic_store_explicit(&g_state.active_feeder_client_id, c->client_id, memory_order_release);
                }
                c->io_running = true;
                if (g_state.sink_io_count == 0u && g_state.input_io_count == 0u) {
                    rdx_clock_start(&g_state.clock, 0u);
                }
                g_state.sink_io_count++;
                notify_running = (g_state.sink_io_count == 1u);
            }
        } else {
            if (g_state.sink_io_count == 0u && g_state.input_io_count == 0u) {
                rdx_clock_start(&g_state.clock, 0u);
            }
            g_state.sink_io_count++;
            notify_running = (g_state.sink_io_count == 1u);
        }
    } else if (inDeviceObjectID == kObjectID_Device_Input) {
        if (!is_device_a_visible_locked()) {
            status = kAudioHardwareBadObjectError;
        } else {
            if (g_state.sink_io_count == 0u && g_state.input_io_count == 0u) {
                rdx_clock_start(&g_state.clock, 0u);
            }
            g_state.input_io_count++;
            if (g_state.input_io_count == 1u) {
                atomic_store_explicit(&g_state.input_io_active, true, memory_order_release);
                notify_running = true;
            }
        }
    } else {
        status = kAudioHardwareBadObjectError;
    }

    pthread_mutex_unlock(&g_state.mutex);

    if (status == kAudioHardwareNoError && notify_running) {
        notify_object_property_async(host, inDeviceObjectID, kAudioDevicePropertyDeviceIsRunning);
    }
    return status;
}

static OSStatus STDMETHODCALLTYPE rdx_stop_io(AudioServerPlugInDriverRef inDriver,
                                              AudioObjectID inDeviceObjectID,
                                              UInt32 inClientID) {
    if (inDriver != &g_driver_interface_ptr) {
        return kAudioHardwareIllegalOperationError;
    }

    bool notify_devices = false;
    bool notify_lease = false;
    bool notify_running = false;
    AudioServerPlugInHostRef host = NULL;
    OSStatus status = kAudioHardwareNoError;

    pthread_mutex_lock(&g_state.mutex);
    host = g_state.host;

    if (inDeviceObjectID == kObjectID_Device_Sink) {
        if (inClientID != kAudioServerPlugInHostClientID) {
            rdx_sink_client_t *c = find_client_by_id_locked(inClientID);
            if (c != NULL && c->io_running) {
                c->io_running = false;
                if (g_state.sink_io_count > 0u) {
                    g_state.sink_io_count--;
                    notify_running = (g_state.sink_io_count == 0u);
                }
            }
        } else if (g_state.sink_io_count > 0u) {
            g_state.sink_io_count--;
            notify_running = (g_state.sink_io_count == 0u);
        }

        if (g_state.sink_io_count == 0u && g_state.input_io_count == 0u) {
            rdx_clock_stop(&g_state.clock);
        }

        /* Instant SIGKILL / stop cleanup if the active feeder stopped IO. */
        const uint32_t active_cid = atomic_load_explicit(&g_state.active_feeder_client_id, memory_order_acquire);
        if (active_cid != 0u && inClientID == active_cid) {
            teardown_active_lease_locked(&notify_devices, &notify_lease);
        }
    } else if (inDeviceObjectID == kObjectID_Device_Input) {
        if (g_state.input_io_count > 0u) {
            g_state.input_io_count--;
            if (g_state.input_io_count == 0u) {
                atomic_store_explicit(&g_state.input_io_active, false, memory_order_release);
                /* Scrub any buffered unread speech immediately so a later consumer
                 * never replays stale audio even when Device B stays running. */
                rdx_ringbuf_request_reset(&g_state.ringbuf);
                notify_running = true;
                if (g_state.sink_io_count == 0u) {
                    rdx_clock_stop(&g_state.clock);
                    rdx_ringbuf_zero_storage(&g_state.ringbuf);
                }
            }
        }
    } else {
        status = kAudioHardwareBadObjectError;
    }

    pthread_mutex_unlock(&g_state.mutex);

    if (notify_devices) {
        notify_device_list_changed_async(host);
    }
    if (notify_lease) {
        notify_object_property_async(host, kObjectID_Device_Sink, kRDXMicPropertyClientLease);
        notify_object_property_async(host, kObjectID_Device_Sink, kRDXMicPropertyArmed);
    }
    if (notify_running) {
        notify_object_property_async(host, inDeviceObjectID, kAudioDevicePropertyDeviceIsRunning);
    }
    return status;
}

static OSStatus STDMETHODCALLTYPE rdx_get_zero_timestamp(AudioServerPlugInDriverRef inDriver,
                                                         AudioObjectID inDeviceObjectID,
                                                         UInt32 inClientID,
                                                         Float64 *outSampleTime,
                                                         UInt64 *outHostTime,
                                                         UInt64 *outSeed) {
    (void)inClientID;
    if (inDriver != &g_driver_interface_ptr ||
        outSampleTime == NULL || outHostTime == NULL || outSeed == NULL) {
        return kAudioHardwareIllegalOperationError;
    }
    if (inDeviceObjectID != kObjectID_Device_Sink && inDeviceObjectID != kObjectID_Device_Input) {
        return kAudioHardwareBadObjectError;
    }
    double sample_time = 0.0;
    uint64_t host_time = 0u;
    uint64_t seed = 1u;
    rdx_clock_zero_timestamp(&g_state.clock, &sample_time, &host_time, &seed);
    *outSampleTime = (Float64)sample_time;
    *outHostTime = (UInt64)host_time;
    *outSeed = (UInt64)seed;
    return kAudioHardwareNoError;
}

static OSStatus STDMETHODCALLTYPE rdx_will_do_io_operation(AudioServerPlugInDriverRef inDriver,
                                                           AudioObjectID inDeviceObjectID,
                                                           UInt32 inClientID,
                                                           UInt32 inOperationID,
                                                           Boolean *outWillDo,
                                                           Boolean *outWillDoInPlace) {
    (void)inClientID;
    if (inDriver != &g_driver_interface_ptr || outWillDo == NULL || outWillDoInPlace == NULL) {
        return kAudioHardwareIllegalOperationError;
    }
    *outWillDo = false;
    *outWillDoInPlace = true;

    if (inDeviceObjectID == kObjectID_Device_Input) {
        if (inOperationID == kAudioServerPlugInIOOperationReadInput) {
            *outWillDo = true;
            *outWillDoInPlace = true;
        }
        return kAudioHardwareNoError;
    }
    if (inDeviceObjectID == kObjectID_Device_Sink) {
        if (inOperationID == kAudioServerPlugInIOOperationMixOutput) {
            *outWillDo = true;
            *outWillDoInPlace = true;
        }
        return kAudioHardwareNoError;
    }
    return kAudioHardwareBadObjectError;
}

static OSStatus STDMETHODCALLTYPE rdx_begin_io_operation(AudioServerPlugInDriverRef inDriver,
                                                         AudioObjectID inDeviceObjectID,
                                                         UInt32 inClientID,
                                                         UInt32 inOperationID,
                                                         UInt32 inIOBufferFrameSize,
                                                         const AudioServerPlugInIOCycleInfo *inIOCycleInfo) {
    (void)inDriver;
    (void)inDeviceObjectID;
    (void)inClientID;
    (void)inOperationID;
    (void)inIOBufferFrameSize;
    (void)inIOCycleInfo;
    return kAudioHardwareNoError;
}

static OSStatus STDMETHODCALLTYPE rdx_do_io_operation(AudioServerPlugInDriverRef inDriver,
                                                      AudioObjectID inDeviceObjectID,
                                                      AudioObjectID inStreamObjectID,
                                                      UInt32 inClientID,
                                                      UInt32 inOperationID,
                                                      UInt32 inIOBufferFrameSize,
                                                      const AudioServerPlugInIOCycleInfo *inIOCycleInfo,
                                                      void *ioMainBuffer,
                                                      void *ioSecondaryBuffer) {
    (void)inIOCycleInfo;
    (void)ioSecondaryBuffer;
    if (inDriver != &g_driver_interface_ptr) {
        return kAudioHardwareIllegalOperationError;
    }
    if (ioMainBuffer == NULL || inIOBufferFrameSize == 0u) {
        return kAudioHardwareNoError;
    }

    if (inDeviceObjectID == kObjectID_Device_Sink &&
        inStreamObjectID == kObjectID_Stream_Sink &&
        inOperationID == kAudioServerPlugInIOOperationMixOutput) {
        const uint32_t active_cid =
            atomic_load_explicit(&g_state.active_feeder_client_id, memory_order_acquire);
        if (active_cid == 0u || inClientID != active_cid) {
            atomic_fetch_add_explicit(&g_state.dropped_unauthorized_calls, 1u, memory_order_relaxed);
            return kAudioHardwareNoError;
        }
        if (!atomic_load_explicit(&g_state.input_io_active, memory_order_acquire)) {
            atomic_fetch_add_explicit(&g_state.dropped_no_reader_frames,
                                      inIOBufferFrameSize, memory_order_relaxed);
            return kAudioHardwareNoError;
        }
        if (!atomic_load_explicit(&g_state.armed, memory_order_acquire)) {
            return kAudioHardwareNoError;
        }
        (void)rdx_ringbuf_write(&g_state.ringbuf, (const float *)ioMainBuffer, inIOBufferFrameSize);
        return kAudioHardwareNoError;
    }

    if (inDeviceObjectID == kObjectID_Device_Input &&
        inStreamObjectID == kObjectID_Stream_Input &&
        inOperationID == kAudioServerPlugInIOOperationReadInput) {
        const bool has_feeder =
            atomic_load_explicit(&g_state.active_feeder_client_id, memory_order_acquire) != 0u;
        const bool armed = atomic_load_explicit(&g_state.armed, memory_order_acquire);
        (void)rdx_ringbuf_read(&g_state.ringbuf, (float *)ioMainBuffer,
                               inIOBufferFrameSize, has_feeder && armed);
        return kAudioHardwareNoError;
    }

    return kAudioHardwareNoError;
}

static OSStatus STDMETHODCALLTYPE rdx_end_io_operation(AudioServerPlugInDriverRef inDriver,
                                                       AudioObjectID inDeviceObjectID,
                                                       UInt32 inClientID,
                                                       UInt32 inOperationID,
                                                       UInt32 inIOBufferFrameSize,
                                                       const AudioServerPlugInIOCycleInfo *inIOCycleInfo) {
    (void)inDriver;
    (void)inDeviceObjectID;
    (void)inClientID;
    (void)inOperationID;
    (void)inIOBufferFrameSize;
    (void)inIOCycleInfo;
    return kAudioHardwareNoError;
}

/* ============================================================================
 * AudioServerPlugInDriverInterface VTable & Exported CFPlugIn Factory
 * ============================================================================ */

static AudioServerPlugInDriverInterface g_driver_interface = {
    NULL, /* _reserved */
    rdx_query_interface,
    rdx_add_ref,
    rdx_release,
    rdx_initialize,
    rdx_create_device,
    rdx_destroy_device,
    rdx_add_device_client,
    rdx_remove_device_client,
    rdx_perform_config_change,
    rdx_abort_config_change,
    rdx_has_property,
    rdx_is_property_settable,
    rdx_get_property_data_size,
    rdx_get_property_data,
    rdx_set_property_data,
    rdx_start_io,
    rdx_stop_io,
    rdx_get_zero_timestamp,
    rdx_will_do_io_operation,
    rdx_begin_io_operation,
    rdx_do_io_operation,
    rdx_end_io_operation,
};

__attribute__((visibility("default")))
void *RDXMicrophonePlugInFactory(CFAllocatorRef inAllocator, CFUUIDRef inRequestedTypeUUID) {
    (void)inAllocator;
    if (inRequestedTypeUUID == NULL || !CFEqual(inRequestedTypeUUID, kAudioServerPlugInTypeUUID)) {
        return NULL;
    }
    rdx_add_ref(&g_driver_interface_ptr);
    return &g_driver_interface_ptr;
}
