/* macOS CoreAudio HAL backend for RDX's host virtual microphone.
 *
 * Strictly pure C (no Objective-C messages, no ARC traffic) so the real-time
 * AudioDeviceIOProc executes with zero locks, zero heap allocations, and zero
 * runtime retain/release overhead.
 *
 * Security & privacy invariants:
 *   - Probe is 100% read-only: checks bundle presence on disk, verifies code
 *     signature via Security.framework against the caller's requirement, and
 *     queries HAL plugin/sink presence + ABI version without opening any audio
 *     device or touching Microphone TCC.
 *   - RDX Host opens ONLY hidden output-only Device B (sink_uid), never input
 *     Device A, and never requests Microphone TCC.
 *   - Never logs audio samples or user-identifying strings.
 */

#include "virtual_mic_macos.h"

#include <CoreAudio/CoreAudio.h>
#include <CoreFoundation/CoreFoundation.h>
#include <Security/Security.h>
#include <mach/mach_time.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static const char *const kHalPlugInsDir = "/Library/Audio/Plug-Ins/HAL";
/* Maximum time to wait for Device A to publish after ClientLease is set. */
static const uint32_t kDeviceAPublishTimeoutMs = 1500u;
static const uint32_t kDeviceAPublishPollMs = 15u;
/* Wait duration after disarming so the HAL driver's 5 ms ramp-to-zero completes cleanly. */
static const useconds_t kDisarmRampWaitUs = 10000u;
/* Maximum Info.plist bytes read directly from disk during read-only probe. */
static const size_t kMaxInfoPlistBytes = 65536u;

typedef struct rdx_virtmic_handle {
    const rdx_virtmic_channel_info_t *info;
    AudioObjectID device_b;
    AudioDeviceIOProcID io_proc_id;
    mach_timebase_info_data_t timebase;
    rdx_virtmic_render_fn render_fn;
    void *render_ctx;
    _Atomic bool armed;
    _Atomic uint64_t io_callbacks;
    _Atomic uint64_t frames_rendered;
    bool io_started;
    bool lease_held;
    bool switched_default;
    char saved_default_input_uid[256];
} rdx_virtmic_handle_t;

static AudioObjectPropertyAddress make_addr(AudioObjectPropertySelector selector,
                                            AudioObjectPropertyScope scope) {
    AudioObjectPropertyAddress addr = {
        selector,
        scope,
        kAudioObjectPropertyElementMain,
    };
    return addr;
}

static CFStringRef make_cfstr(const char *cstr) {
    if (cstr == NULL) {
        return NULL;
    }
    return CFStringCreateWithCString(kCFAllocatorDefault, cstr, kCFStringEncodingUTF8);
}

static bool build_driver_path(const rdx_virtmic_channel_info_t *info, char *out, size_t cap) {
    if (info == NULL || info->driver_bundle_name == NULL || out == NULL || cap == 0u) {
        return false;
    }
    int written = snprintf(out, cap, "%s/%s", kHalPlugInsDir, info->driver_bundle_name);
    return written > 0 && (size_t)written < cap;
}

static bool directory_exists(const char *path) {
    struct stat st;
    return path != NULL && lstat(path, &st) == 0 && S_ISDIR(st.st_mode);
}

static void read_bundle_short_version(const char *driver_path, char *out, size_t cap) {
    if (driver_path == NULL || out == NULL || cap == 0u) {
        return;
    }
    out[0] = '\0';
    char plist_path[512];
    int written = snprintf(plist_path, sizeof(plist_path), "%s/Contents/Info.plist", driver_path);
    if (written <= 0 || (size_t)written >= sizeof(plist_path)) {
        return;
    }
    FILE *fp = fopen(plist_path, "rb");
    if (fp == NULL) {
        return;
    }
    if (fseek(fp, 0, SEEK_END) != 0) {
        fclose(fp);
        return;
    }
    long size = ftell(fp);
    if (size <= 0 || (size_t)size > kMaxInfoPlistBytes || fseek(fp, 0, SEEK_SET) != 0) {
        fclose(fp);
        return;
    }
    uint8_t *buf = (uint8_t *)malloc((size_t)size);
    if (buf == NULL) {
        fclose(fp);
        return;
    }
    size_t read_n = fread(buf, 1u, (size_t)size, fp);
    fclose(fp);
    if (read_n != (size_t)size) {
        free(buf);
        return;
    }
    CFDataRef data = CFDataCreateWithBytesNoCopy(
        kCFAllocatorDefault, buf, (CFIndex)read_n, kCFAllocatorNull);
    if (data != NULL) {
        CFPropertyListRef plist = CFPropertyListCreateWithData(
            kCFAllocatorDefault, data, kCFPropertyListImmutable, NULL, NULL);
        if (plist != NULL) {
            if (CFGetTypeID(plist) == CFDictionaryGetTypeID()) {
                CFTypeRef val = CFDictionaryGetValue(
                    (CFDictionaryRef)plist, CFSTR("CFBundleShortVersionString"));
                if (val != NULL && CFGetTypeID(val) == CFStringGetTypeID()) {
                    if (!CFStringGetCString(
                            (CFStringRef)val, out, (CFIndex)cap, kCFStringEncodingUTF8)) {
                        out[0] = '\0';
                    }
                }
            }
            CFRelease(plist);
        }
        CFRelease(data);
    }
    free(buf);
}

static bool verify_adhoc_code_identity(SecStaticCodeRef code,
                                       SecCSFlags flags,
                                       const char *expected_bundle_id) {
    if (expected_bundle_id == NULL || expected_bundle_id[0] == '\0') {
        return false;
    }
    /* Validate the bundle's own signature and designated requirement (cdhash) without weakening
     * to an identifier-only requirement string. */
    if (SecStaticCodeCheckValidity(code, flags, NULL) != errSecSuccess) {
        return false;
    }
    CFDictionaryRef signing_info = NULL;
    OSStatus st = SecCodeCopySigningInformation(code, kSecCSSigningInformation, &signing_info);
    if (st != errSecSuccess || signing_info == NULL) {
        return false;
    }
    bool ok = false;
    CFTypeRef ident = CFDictionaryGetValue(signing_info, kSecCodeInfoIdentifier);
    if (ident != NULL && CFGetTypeID(ident) == CFStringGetTypeID()) {
        CFStringRef expected = make_cfstr(expected_bundle_id);
        if (expected != NULL) {
            ok = CFEqual(ident, expected);
            CFRelease(expected);
        }
    }
    CFRelease(signing_info);
    return ok;
}

static bool verify_driver_code_signature(uint32_t channel,
                                         const rdx_virtmic_channel_info_t *info,
                                         const char *driver_path,
                                         const char *code_requirement) {
    if (info == NULL || driver_path == NULL) {
        return false;
    }
    const bool is_adhoc = (channel == RDX_VIRTMIC_CH_ADHOC);
    if (is_adhoc) {
        if (code_requirement != NULL) {
            return false;
        }
    } else if (code_requirement == NULL || code_requirement[0] == '\0') {
        return false;
    }
    CFURLRef url = CFURLCreateFromFileSystemRepresentation(
        kCFAllocatorDefault,
        (const UInt8 *)driver_path,
        (CFIndex)strlen(driver_path),
        true);
    if (url == NULL) {
        return false;
    }
    SecStaticCodeRef code = NULL;
    OSStatus st = SecStaticCodeCreateWithPath(url, kSecCSDefaultFlags, &code);
    CFRelease(url);
    if (st != errSecSuccess || code == NULL) {
        return false;
    }
    const SecCSFlags flags =
        (SecCSFlags)(kSecCSCheckAllArchitectures | kSecCSCheckNestedCode | kSecCSStrictValidate);
    if (is_adhoc) {
        bool ok = verify_adhoc_code_identity(code, flags, info->bundle_id);
        CFRelease(code);
        return ok;
    }
    CFStringRef req_str = make_cfstr(code_requirement);
    if (req_str == NULL) {
        CFRelease(code);
        return false;
    }
    SecRequirementRef req = NULL;
    st = SecRequirementCreateWithString(req_str, kSecCSDefaultFlags, &req);
    CFRelease(req_str);
    if (st != errSecSuccess || req == NULL) {
        CFRelease(code);
        return false;
    }
    st = SecStaticCodeCheckValidity(code, flags, req);
    CFRelease(req);
    CFRelease(code);
    return st == errSecSuccess;
}

static AudioObjectID translate_bundle_id_to_plugin(const char *bundle_id_cstr) {
    CFStringRef bundle_id = make_cfstr(bundle_id_cstr);
    if (bundle_id == NULL) {
        return kAudioObjectUnknown;
    }
    AudioObjectID plugin = kAudioObjectUnknown;
    UInt32 size = (UInt32)sizeof(plugin);
    AudioObjectPropertyAddress addr = make_addr(
        kAudioHardwarePropertyTranslateBundleIDToPlugIn, kAudioObjectPropertyScopeGlobal);
    OSStatus st = AudioObjectGetPropertyData(
        kAudioObjectSystemObject, &addr, (UInt32)sizeof(bundle_id), &bundle_id, &size, &plugin);
    CFRelease(bundle_id);
    return (st == noErr) ? plugin : kAudioObjectUnknown;
}

static AudioObjectID translate_uid_to_device(const char *uid_cstr) {
    CFStringRef uid = make_cfstr(uid_cstr);
    if (uid == NULL) {
        return kAudioObjectUnknown;
    }
    AudioObjectID dev = kAudioObjectUnknown;
    UInt32 size = (UInt32)sizeof(dev);
    AudioObjectPropertyAddress addr = make_addr(
        kAudioHardwarePropertyTranslateUIDToDevice, kAudioObjectPropertyScopeGlobal);
    OSStatus st = AudioObjectGetPropertyData(
        kAudioObjectSystemObject, &addr, (UInt32)sizeof(uid), &uid, &size, &dev);
    CFRelease(uid);
    return (st == noErr) ? dev : kAudioObjectUnknown;
}

static bool read_abi_version(AudioObjectID obj, uint32_t *out_version) {
    if (obj == kAudioObjectUnknown || out_version == NULL) {
        return false;
    }
    AudioObjectPropertyAddress addr = make_addr(
        kRDXMicPropertyVersion, kAudioObjectPropertyScopeGlobal);
    if (!AudioObjectHasProperty(obj, &addr)) {
        return false;
    }
    CFPropertyListRef plist = NULL;
    UInt32 size = (UInt32)sizeof(plist);
    OSStatus st = AudioObjectGetPropertyData(obj, &addr, 0u, NULL, &size, &plist);
    if (st != noErr || plist == NULL) {
        return false;
    }
    bool ok = false;
    if (CFGetTypeID(plist) == CFNumberGetTypeID()) {
        int32_t val = 0;
        if (CFNumberGetValue((CFNumberRef)plist, kCFNumberSInt32Type, &val) && val >= 0) {
            *out_version = (uint32_t)val;
            ok = true;
        }
    }
    CFRelease(plist);
    return ok;
}

static AudioObjectID get_default_input_device(void) {
    AudioObjectID dev = kAudioObjectUnknown;
    UInt32 size = (UInt32)sizeof(dev);
    AudioObjectPropertyAddress addr = make_addr(
        kAudioHardwarePropertyDefaultInputDevice, kAudioObjectPropertyScopeGlobal);
    if (AudioObjectGetPropertyData(kAudioObjectSystemObject, &addr, 0u, NULL, &size, &dev) != noErr) {
        return kAudioObjectUnknown;
    }
    return dev;
}

static bool copy_device_uid(AudioObjectID dev, char *out, size_t cap) {
    if (dev == kAudioObjectUnknown || out == NULL || cap == 0u) {
        return false;
    }
    out[0] = '\0';
    CFStringRef uid = NULL;
    UInt32 size = (UInt32)sizeof(uid);
    AudioObjectPropertyAddress addr = make_addr(
        kAudioDevicePropertyDeviceUID, kAudioObjectPropertyScopeGlobal);
    OSStatus st = AudioObjectGetPropertyData(dev, &addr, 0u, NULL, &size, &uid);
    if (st != noErr || uid == NULL) {
        return false;
    }
    bool ok = CFStringGetCString(uid, out, (CFIndex)cap, kCFStringEncodingUTF8);
    CFRelease(uid);
    if (!ok) {
        out[0] = '\0';
    }
    return ok;
}

static OSStatus set_default_input_device(AudioObjectID dev) {
    AudioObjectPropertyAddress addr = make_addr(
        kAudioHardwarePropertyDefaultInputDevice, kAudioObjectPropertyScopeGlobal);
    return AudioObjectSetPropertyData(
        kAudioObjectSystemObject, &addr, 0u, NULL, (UInt32)sizeof(dev), &dev);
}

static OSStatus set_client_lease(AudioObjectID sink_dev, pid_t pid, uint64_t token, int32_t armed) {
    CFMutableDictionaryRef dict = CFDictionaryCreateMutable(
        kCFAllocatorDefault, 4, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
    if (dict == NULL) {
        return kAudioHardwareUnspecifiedError;
    }
    int32_t pid32 = (int32_t)pid;
    int64_t tok64 = (int64_t)token;
    CFStringRef k_pid = make_cfstr(RDX_VIRTMIC_LEASE_KEY_PID);
    CFStringRef k_tok = make_cfstr(RDX_VIRTMIC_LEASE_KEY_TOKEN);
    CFStringRef k_arm = make_cfstr(RDX_VIRTMIC_LEASE_KEY_ARMED);
    CFNumberRef n_pid = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &pid32);
    CFNumberRef n_tok = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt64Type, &tok64);
    CFNumberRef n_arm = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &armed);
    OSStatus st = kAudioHardwareUnspecifiedError;
    if (k_pid && k_tok && k_arm && n_pid && n_tok && n_arm) {
        CFDictionarySetValue(dict, k_pid, n_pid);
        CFDictionarySetValue(dict, k_tok, n_tok);
        CFDictionarySetValue(dict, k_arm, n_arm);
        AudioObjectPropertyAddress addr = make_addr(
            kRDXMicPropertyClientLease, kAudioObjectPropertyScopeGlobal);
        CFPropertyListRef plist = dict;
        st = AudioObjectSetPropertyData(sink_dev, &addr, 0u, NULL, (UInt32)sizeof(plist), &plist);
    }
    if (n_arm) CFRelease(n_arm);
    if (n_tok) CFRelease(n_tok);
    if (n_pid) CFRelease(n_pid);
    if (k_arm) CFRelease(k_arm);
    if (k_tok) CFRelease(k_tok);
    if (k_pid) CFRelease(k_pid);
    CFRelease(dict);
    return st;
}

static OSStatus set_driver_armed(AudioObjectID sink_dev, int32_t armed) {
    CFNumberRef num = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &armed);
    if (num == NULL) {
        return kAudioHardwareUnspecifiedError;
    }
    AudioObjectPropertyAddress addr = make_addr(
        kRDXMicPropertyArmed, kAudioObjectPropertyScopeGlobal);
    CFPropertyListRef plist = num;
    OSStatus st = AudioObjectSetPropertyData(
        sink_dev, &addr, 0u, NULL, (UInt32)sizeof(plist), &plist);
    CFRelease(num);
    return st;
}

static uint64_t generate_nonzero_token(void) {
    uint64_t token = 0u;
    do {
        arc4random_buf(&token, sizeof(token));
    } while (token == 0u);
    return token;
}

/* Strictly real-time CoreAudio IOProc on hidden output-only Device B:
 * zero locks, zero allocations, zero ObjC/Swift calls. */
static OSStatus rdx_virtmic_io_proc(AudioObjectID inDevice,
                                    const AudioTimeStamp *inNow,
                                    const AudioBufferList *inInputData,
                                    const AudioTimeStamp *inInputTime,
                                    AudioBufferList *outOutputData,
                                    const AudioTimeStamp *inOutputTime,
                                    void *inClientData) {
    (void)inDevice;
    (void)inNow;
    (void)inInputData;
    (void)inInputTime;
    rdx_virtmic_handle_t *h = (rdx_virtmic_handle_t *)inClientData;
    if (h == NULL || outOutputData == NULL || outOutputData->mNumberBuffers == 0u) {
        return noErr;
    }
    for (UInt32 b = 1u; b < outOutputData->mNumberBuffers; b++) {
        if (outOutputData->mBuffers[b].mData != NULL &&
            outOutputData->mBuffers[b].mDataByteSize > 0u) {
            memset(outOutputData->mBuffers[b].mData, 0, outOutputData->mBuffers[b].mDataByteSize);
        }
    }
    AudioBuffer *buf = &outOutputData->mBuffers[0];
    float *samples = (float *)buf->mData;
    if (samples == NULL || buf->mDataByteSize < sizeof(float)) {
        return noErr;
    }
    const uint32_t frames = buf->mDataByteSize / (uint32_t)sizeof(float);
    atomic_fetch_add_explicit(&h->io_callbacks, 1u, memory_order_relaxed);
    atomic_fetch_add_explicit(&h->frames_rendered, (uint64_t)frames, memory_order_relaxed);

    if (!atomic_load_explicit(&h->armed, memory_order_acquire) || h->render_fn == NULL) {
        memset(samples, 0, (size_t)frames * sizeof(float));
        return noErr;
    }

    int64_t output_time_us = 0;
    if (h->timebase.denom != 0u) {
        const uint64_t host_time =
            (inOutputTime != NULL && (inOutputTime->mFlags & kAudioTimeStampHostTimeValid) != 0u)
                ? inOutputTime->mHostTime
                : mach_absolute_time();
        const __uint128_t ns = ((__uint128_t)host_time * h->timebase.numer) / h->timebase.denom;
        output_time_us = (int64_t)(ns / 1000u);
    }
    h->render_fn(h->render_ctx, samples, frames, output_time_us);
    return noErr;
}

static void restore_default_input_if_ours(rdx_virtmic_handle_t *h) {
    if (h == NULL || !h->switched_default || h->info == NULL) {
        return;
    }
    h->switched_default = false;
    if (h->saved_default_input_uid[0] == '\0') {
        return;
    }
    AudioObjectID current = get_default_input_device();
    char current_uid[256];
    if (!copy_device_uid(current, current_uid, sizeof(current_uid))) {
        return;
    }
    if (strcmp(current_uid, h->info->input_uid) != 0) {
        /* User switched input devices manually during the session: never clobber their choice. */
        return;
    }
    AudioObjectID saved = translate_uid_to_device(h->saved_default_input_uid);
    if (saved != kAudioObjectUnknown) {
        (void)set_default_input_device(saved);
    }
}

static void cleanup_handle(rdx_virtmic_handle_t *h, bool wait_for_ramp) {
    if (h == NULL) {
        return;
    }
    if (h->lease_held) {
        (void)set_driver_armed(h->device_b, 0);
    }
    atomic_store_explicit(&h->armed, false, memory_order_release);
    if (wait_for_ramp && h->io_started) {
        usleep(kDisarmRampWaitUs);
    }
    restore_default_input_if_ours(h);
    if (h->lease_held) {
        (void)set_client_lease(h->device_b, getpid(), 0u, 0);
        h->lease_held = false;
    }
    if (h->io_started) {
        (void)AudioDeviceStop(h->device_b, h->io_proc_id);
        h->io_started = false;
    }
    if (h->io_proc_id != NULL) {
        (void)AudioDeviceDestroyIOProcID(h->device_b, h->io_proc_id);
        h->io_proc_id = NULL;
    }
    free(h);
}

static uint64_t dict_u64(CFDictionaryRef dict, const char *key_cstr) {
    if (dict == NULL || key_cstr == NULL) {
        return 0u;
    }
    CFStringRef key = make_cfstr(key_cstr);
    if (key == NULL) {
        return 0u;
    }
    CFTypeRef val = CFDictionaryGetValue(dict, key);
    CFRelease(key);
    if (val == NULL) {
        return 0u;
    }
    if (CFGetTypeID(val) == CFBooleanGetTypeID()) {
        return CFBooleanGetValue((CFBooleanRef)val) ? 1u : 0u;
    }
    if (CFGetTypeID(val) == CFNumberGetTypeID()) {
        int64_t signed_val = 0;
        if (CFNumberGetValue((CFNumberRef)val, kCFNumberSInt64Type, &signed_val) &&
            signed_val > 0) {
            return (uint64_t)signed_val;
        }
    }
    return 0u;
}

void rdx_virtmic_macos_probe(uint32_t channel, const char *code_requirement,
                             rdx_virtmic_probe_result_t *out) {
    if (out == NULL) {
        return;
    }
    memset(out, 0, sizeof(*out));
    out->state = RDX_VIRTMIC_PROBE_NOT_INSTALLED;

    const rdx_virtmic_channel_info_t *info =
        rdx_virtmic_channel_info((rdx_virtmic_channel_t)channel);
    if (info == NULL) {
        out->state = RDX_VIRTMIC_PROBE_NOT_VERIFIED;
        return;
    }
    char driver_path[512];
    if (!build_driver_path(info, driver_path, sizeof(driver_path)) ||
        !directory_exists(driver_path)) {
        out->state = RDX_VIRTMIC_PROBE_NOT_INSTALLED;
        return;
    }
    read_bundle_short_version(driver_path, out->driver_version, sizeof(out->driver_version));

    if (!verify_driver_code_signature(channel, info, driver_path, code_requirement)) {
        out->state = RDX_VIRTMIC_PROBE_NOT_VERIFIED;
        return;
    }

    AudioObjectID plugin_id = translate_bundle_id_to_plugin(info->bundle_id);
    AudioObjectID sink_id = translate_uid_to_device(info->sink_uid);
    if (plugin_id == kAudioObjectUnknown || sink_id == kAudioObjectUnknown) {
        out->state = RDX_VIRTMIC_PROBE_RESTART_REQUIRED;
        return;
    }

    uint32_t version = 0u;
    bool got_version = read_abi_version(sink_id, &version) || read_abi_version(plugin_id, &version);
    out->abi_version = version;
    if (!got_version || version != RDX_VIRTMIC_ABI_VERSION) {
        out->state = RDX_VIRTMIC_PROBE_OUTDATED;
        return;
    }
    out->state = RDX_VIRTMIC_PROBE_READY;
}

uint32_t rdx_virtmic_macos_open(uint32_t channel, const char *code_requirement,
                                rdx_virtmic_render_fn render_fn, void *render_ctx,
                                void **out_handle) {
    if (out_handle == NULL || render_fn == NULL) {
        return RDX_VIRTMIC_OPEN_INVALID_ARGS;
    }
    *out_handle = NULL;

    const rdx_virtmic_channel_info_t *info =
        rdx_virtmic_channel_info((rdx_virtmic_channel_t)channel);
    if (info == NULL) {
        return RDX_VIRTMIC_OPEN_INVALID_ARGS;
    }
    if (channel == RDX_VIRTMIC_CH_ADHOC) {
        if (code_requirement != NULL) {
            return RDX_VIRTMIC_OPEN_INVALID_ARGS;
        }
    } else if (code_requirement == NULL || code_requirement[0] == '\0') {
        return RDX_VIRTMIC_OPEN_NOT_VERIFIED;
    }

    char driver_path[512];
    if (!build_driver_path(info, driver_path, sizeof(driver_path)) ||
        !directory_exists(driver_path) ||
        !verify_driver_code_signature(channel, info, driver_path, code_requirement)) {
        return RDX_VIRTMIC_OPEN_NOT_VERIFIED;
    }

    AudioObjectID device_b = translate_uid_to_device(info->sink_uid);
    if (device_b == kAudioObjectUnknown) {
        return RDX_VIRTMIC_OPEN_SINK_NOT_FOUND;
    }
    AudioObjectID plugin_id = translate_bundle_id_to_plugin(info->bundle_id);
    uint32_t abi_version = 0u;
    bool got_version =
        read_abi_version(device_b, &abi_version) || read_abi_version(plugin_id, &abi_version);
    if (!got_version || abi_version != RDX_VIRTMIC_ABI_VERSION) {
        return RDX_VIRTMIC_OPEN_ABI_MISMATCH;
    }

    rdx_virtmic_handle_t *h = (rdx_virtmic_handle_t *)calloc(1u, sizeof(*h));
    if (h == NULL) {
        return RDX_VIRTMIC_OPEN_IOPROC_FAILED;
    }
    h->info = info;
    h->device_b = device_b;
    h->render_fn = render_fn;
    h->render_ctx = render_ctx;
    atomic_init(&h->armed, false);
    atomic_init(&h->io_callbacks, 0u);
    atomic_init(&h->frames_rendered, 0u);
    if (mach_timebase_info(&h->timebase) != KERN_SUCCESS || h->timebase.denom == 0u) {
        h->timebase.numer = 1u;
        h->timebase.denom = 1u;
    }

    /* Capture the current default input UID BEFORE ClientLease publishes Device A; macOS may
     * auto-switch default input to Device A upon attach, which would otherwise hide the prior
     * default and turn teardown restoration into a no-op. */
    AudioObjectID prev_default = get_default_input_device();
    if (prev_default != kAudioObjectUnknown) {
        char prev_uid[256];
        if (copy_device_uid(prev_default, prev_uid, sizeof(prev_uid)) &&
            strcmp(prev_uid, info->input_uid) != 0) {
            strncpy(h->saved_default_input_uid, prev_uid, sizeof(h->saved_default_input_uid) - 1u);
            h->saved_default_input_uid[sizeof(h->saved_default_input_uid) - 1u] = '\0';
        }
    }

    /* 1. Register IOProc on hidden output-only Device B (triggers AddDeviceClient + csops auth). */
    OSStatus st = AudioDeviceCreateIOProcID(device_b, rdx_virtmic_io_proc, h, &h->io_proc_id);
    if (st != noErr || h->io_proc_id == NULL) {
        cleanup_handle(h, false);
        return RDX_VIRTMIC_OPEN_IOPROC_FAILED;
    }

    /* 2. Acquire feeder ClientLease with non-zero CSPRNG token (disarmed initially). */
    const uint64_t token = generate_nonzero_token();
    st = set_client_lease(device_b, getpid(), token, 0);
    if (st != noErr) {
        cleanup_handle(h, false);
        return RDX_VIRTMIC_OPEN_LEASE_FAILED;
    }
    h->lease_held = true;
    /* Mark restore-eligible once Device A can publish (restore_default_input_if_ours only acts
     * if the current default is actually Device A). */
    h->switched_default = true;

    /* 3. Verify Device A (input_uid) dynamically publishes before switching default input. */
    AudioObjectID device_a = kAudioObjectUnknown;
    for (uint32_t waited = 0u; waited <= kDeviceAPublishTimeoutMs; waited += kDeviceAPublishPollMs) {
        device_a = translate_uid_to_device(info->input_uid);
        if (device_a != kAudioObjectUnknown) {
            break;
        }
        usleep((useconds_t)kDeviceAPublishPollMs * 1000u);
    }
    if (device_a == kAudioObjectUnknown) {
        cleanup_handle(h, false);
        return RDX_VIRTMIC_OPEN_INPUT_NOT_PUBLISHED;
    }

    /* 4. Switch default input to Device A. */
    if (set_default_input_device(device_a) != noErr) {
        cleanup_handle(h, false);
        return RDX_VIRTMIC_OPEN_DEFAULT_SWITCH_FAILED;
    }

    /* 5. Start Device B IO (disarmed; RT callback outputs exact 0.0f zeros until set_armed(1)). */
    if (AudioDeviceStart(device_b, h->io_proc_id) != noErr) {
        cleanup_handle(h, false);
        return RDX_VIRTMIC_OPEN_IO_START_FAILED;
    }
    h->io_started = true;

    *out_handle = h;
    return RDX_VIRTMIC_OPEN_OK;
}

int32_t rdx_virtmic_macos_set_armed(void *handle, int32_t armed) {
    rdx_virtmic_handle_t *h = (rdx_virtmic_handle_t *)handle;
    if (h == NULL || !h->lease_held) {
        return -1;
    }
    const bool enable = armed != 0;
    if (enable) {
        atomic_store_explicit(&h->armed, true, memory_order_release);
        OSStatus st = set_driver_armed(h->device_b, 1);
        if (st != noErr) {
            atomic_store_explicit(&h->armed, false, memory_order_release);
            return (int32_t)st;
        }
        return 0;
    } else {
        OSStatus st = set_driver_armed(h->device_b, 0);
        atomic_store_explicit(&h->armed, false, memory_order_release);
        return (st == noErr) ? 0 : (int32_t)st;
    }
}

void rdx_virtmic_macos_telemetry(void *handle, rdx_virtmic_telemetry_t *out) {
    if (out == NULL) {
        return;
    }
    memset(out, 0, sizeof(*out));
    rdx_virtmic_handle_t *h = (rdx_virtmic_handle_t *)handle;
    if (h == NULL) {
        return;
    }
    out->io_callbacks = atomic_load_explicit(&h->io_callbacks, memory_order_relaxed);
    out->frames_rendered = atomic_load_explicit(&h->frames_rendered, memory_order_relaxed);
    out->armed = atomic_load_explicit(&h->armed, memory_order_acquire) ? 1u : 0u;

    AudioObjectPropertyAddress addr = make_addr(
        kRDXMicPropertyDiagnostics, kAudioObjectPropertyScopeGlobal);
    if (!AudioObjectHasProperty(h->device_b, &addr)) {
        return;
    }
    CFPropertyListRef plist = NULL;
    UInt32 size = (UInt32)sizeof(plist);
    if (AudioObjectGetPropertyData(h->device_b, &addr, 0u, NULL, &size, &plist) == noErr &&
        plist != NULL) {
        if (CFGetTypeID(plist) == CFDictionaryGetTypeID()) {
            CFDictionaryRef dict = (CFDictionaryRef)plist;
            out->driver_frames_written = dict_u64(dict, RDX_VIRTMIC_DIAG_KEY_FRAMES_WRITTEN);
            out->driver_frames_read = dict_u64(dict, RDX_VIRTMIC_DIAG_KEY_FRAMES_READ);
            out->driver_overrun_frames = dict_u64(dict, RDX_VIRTMIC_DIAG_KEY_OVERRUN_FRAMES);
            out->driver_underrun_frames = dict_u64(dict, RDX_VIRTMIC_DIAG_KEY_UNDERRUN_FRAMES);
            out->ring_buffered_frames =
                (uint32_t)dict_u64(dict, RDX_VIRTMIC_DIAG_KEY_RING_BUFFERED_FRAMES);
            out->device_a_published =
                (uint32_t)dict_u64(dict, RDX_VIRTMIC_DIAG_KEY_DEVICE_A_PUBLISHED);
            out->armed = (uint32_t)dict_u64(dict, RDX_VIRTMIC_DIAG_KEY_ARMED);
            out->last_auth_result =
                (uint32_t)dict_u64(dict, RDX_VIRTMIC_DIAG_KEY_LAST_AUTH_RESULT);
        }
        CFRelease(plist);
    }
}

void rdx_virtmic_macos_close(void *handle) {
    cleanup_handle((rdx_virtmic_handle_t *)handle, true);
}
