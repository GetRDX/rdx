/* Spike 1 hardware verification harness for RDXMicrophone*.driver on macOS.
 *
 * Exercises all 5 Spike 1 gates once the .driver bundle is installed into
 * /Library/Audio/Plug-Ins/HAL/ and loaded by coreaudiod:
 *   1. Hidden Device B (IsHidden=1) lookup via TranslateUIDToDevice, lease
 *      acquisition, dynamic Device A publication, and 440 Hz sine audio transfer
 *      from Device B output -> Device A input (plus disarm silence check).
 *   2. AVCaptureDevice.authorizationStatus(for: .audio) remains unchanged on the
 *      feeder process (no Microphone TCC prompt or grant change).
 *   3. Custom property kRDXMicPropertyVersion & kRDXMicPropertyDiagnostics read,
 *      reporting exact SYS_csops outcomes inside Core-Audio-Driver-Service.xpc.
 *   4. Third-party global CATapDescription isolation probe (macOS 14.2+): checks
 *      whether an unrelated global process tap captures hidden Device B output.
 *   5. DefaultInputDevice switch to Device A and automatic coreaudiod failover
 *      to a live physical mic when Device B stops (plus optional --hold mode for
 *      interactive ChatGPT/Skydive & SIGKILL crash testing).
 *
 * Build example (with embedded Info.plist so coreaudiod sees the channel host bundle ID):
 *   clang -std=c11 -Wall -Wextra -Werror \
 *     -framework CoreAudio -framework CoreFoundation -lobjc \
 *     spike_verify.c -o spike_verify
 *
 * For adhoc channel testing against coreaudiod, embed a minimal Info.plist setting
 * CFBundleIdentifier=dev.panicisreal.rdx.host.adhoc via:
 *   -Wl,-sectcreate,__TEXT,__info_plist,/path/to/spike-info.plist
 * and sign with:
 *   codesign --force --sign - --identifier dev.panicisreal.rdx.host.adhoc spike_verify
 */

#include "rdx_virtmic_abi.h"

#include <CoreAudio/CoreAudio.h>
#include <CoreFoundation/CoreFoundation.h>
#include <dlfcn.h>
#include <math.h>
#include <objc/message.h>
#include <objc/runtime.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#ifndef M_PI
#define M_PI 3.14159265358979323846
#endif

static const double kToneFreqHz = 440.0;
static const float kToneAmplitude = 0.5f;

typedef struct sine_feeder {
    _Atomic uint64_t phase_frames;
    _Atomic uint64_t callbacks;
} sine_feeder_t;

typedef struct capture_probe {
    float *samples;
    uint32_t capacity;
    _Atomic uint32_t count;
    _Atomic uint64_t callbacks;
    _Atomic bool active;
} capture_probe_t;

typedef struct dual_capture_probe {
    float *tone_samples;
    uint32_t tone_capacity;
    _Atomic uint32_t tone_count;

    float *silent_samples;
    uint32_t silent_capacity;
    _Atomic uint32_t silent_count;

    /* 0 = paused, 1 = capture tone, 2 = capture disarm silence. */
    _Atomic uint32_t phase;
    _Atomic uint64_t callbacks;
} dual_capture_probe_t;

static AudioObjectPropertyAddress make_addr(AudioObjectPropertySelector sel,
                                            AudioObjectPropertyScope scope) {
    AudioObjectPropertyAddress a = { sel, scope, kAudioObjectPropertyElementMain };
    return a;
}

static CFStringRef make_cfstr(const char *s) {
    return CFStringCreateWithCString(kCFAllocatorDefault, s, kCFStringEncodingUTF8);
}

static AudioObjectID translate_uid_to_device(const char *uid_cstr) {
    CFStringRef uid = make_cfstr(uid_cstr);
    if (uid == NULL) {
        return kAudioObjectUnknown;
    }
    AudioObjectID dev = kAudioObjectUnknown;
    UInt32 size = sizeof(dev);
    AudioObjectPropertyAddress addr =
        make_addr(kAudioHardwarePropertyTranslateUIDToDevice, kAudioObjectPropertyScopeGlobal);
    OSStatus st = AudioObjectGetPropertyData(kAudioObjectSystemObject, &addr,
                                             sizeof(uid), &uid, &size, &dev);
    CFRelease(uid);
    return (st == noErr) ? dev : kAudioObjectUnknown;
}

static bool device_in_public_list(AudioObjectID target) {
    AudioObjectPropertyAddress addr =
        make_addr(kAudioHardwarePropertyDevices, kAudioObjectPropertyScopeGlobal);
    UInt32 size = 0u;
    if (AudioObjectGetPropertyDataSize(kAudioObjectSystemObject, &addr, 0u, NULL, &size) != noErr ||
        size == 0u) {
        return false;
    }
    AudioObjectID *list = (AudioObjectID *)malloc(size);
    if (list == NULL) {
        return false;
    }
    bool found = false;
    if (AudioObjectGetPropertyData(kAudioObjectSystemObject, &addr, 0u, NULL, &size, list) == noErr) {
        const UInt32 n = size / (UInt32)sizeof(AudioObjectID);
        for (UInt32 i = 0u; i < n; i++) {
            if (list[i] == target) {
                found = true;
                break;
            }
        }
    }
    free(list);
    return found;
}

static AudioObjectID get_default_input_device(void) {
    AudioObjectID dev = kAudioObjectUnknown;
    UInt32 size = sizeof(dev);
    AudioObjectPropertyAddress addr =
        make_addr(kAudioHardwarePropertyDefaultInputDevice, kAudioObjectPropertyScopeGlobal);
    if (AudioObjectGetPropertyData(kAudioObjectSystemObject, &addr, 0u, NULL, &size, &dev) != noErr) {
        return kAudioObjectUnknown;
    }
    return dev;
}

static OSStatus set_default_input_device(AudioObjectID dev) {
    AudioObjectPropertyAddress addr =
        make_addr(kAudioHardwarePropertyDefaultInputDevice, kAudioObjectPropertyScopeGlobal);
    return AudioObjectSetPropertyData(kAudioObjectSystemObject, &addr, 0u, NULL, sizeof(dev), &dev);
}

static OSStatus set_lease(AudioObjectID sink_dev, pid_t pid, uint64_t token, int32_t armed) {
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
    CFDictionarySetValue(dict, k_pid, n_pid);
    CFDictionarySetValue(dict, k_tok, n_tok);
    CFDictionarySetValue(dict, k_arm, n_arm);

    AudioObjectPropertyAddress addr =
        make_addr(kRDXMicPropertyClientLease, kAudioObjectPropertyScopeGlobal);
    CFPropertyListRef plist = dict;
    OSStatus st = AudioObjectSetPropertyData(sink_dev, &addr, 0u, NULL, sizeof(plist), &plist);

    CFRelease(n_arm);
    CFRelease(n_tok);
    CFRelease(n_pid);
    CFRelease(k_arm);
    CFRelease(k_tok);
    CFRelease(k_pid);
    CFRelease(dict);
    return st;
}

static OSStatus set_armed(AudioObjectID sink_dev, int32_t armed) {
    CFNumberRef n = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &armed);
    if (n == NULL) {
        return kAudioHardwareUnspecifiedError;
    }
    AudioObjectPropertyAddress addr =
        make_addr(kRDXMicPropertyArmed, kAudioObjectPropertyScopeGlobal);
    CFPropertyListRef plist = n;
    OSStatus st = AudioObjectSetPropertyData(sink_dev, &addr, 0u, NULL, sizeof(plist), &plist);
    CFRelease(n);
    return st;
}

static OSStatus sink_io_proc(AudioObjectID inDevice,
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
    (void)inOutputTime;
    sine_feeder_t *feeder = (sine_feeder_t *)inClientData;
    if (outOutputData == NULL || outOutputData->mNumberBuffers < 1u ||
        outOutputData->mBuffers[0].mData == NULL) {
        return noErr;
    }
    float *buf = (float *)outOutputData->mBuffers[0].mData;
    const uint32_t frames = outOutputData->mBuffers[0].mDataByteSize / (uint32_t)sizeof(float);
    uint64_t p = atomic_load_explicit(&feeder->phase_frames, memory_order_relaxed);
    const double step = 2.0 * M_PI * kToneFreqHz / RDX_VIRTMIC_SAMPLE_RATE;
    for (uint32_t i = 0u; i < frames; i++) {
        buf[i] = kToneAmplitude * (float)sin(step * (double)(p + i));
    }
    atomic_store_explicit(&feeder->phase_frames, p + frames, memory_order_relaxed);
    atomic_fetch_add_explicit(&feeder->callbacks, 1u, memory_order_relaxed);
    return noErr;
}

static void append_input_buffers(const AudioBufferList *in_list,
                                 float *dst,
                                 uint32_t capacity,
                                 _Atomic uint32_t *count_atomic) {
    if (in_list == NULL || dst == NULL || capacity == 0u) {
        return;
    }
    uint32_t cur = atomic_load_explicit(count_atomic, memory_order_relaxed);
    for (UInt32 b = 0u; b < in_list->mNumberBuffers && cur < capacity; b++) {
        if (in_list->mBuffers[b].mData == NULL || in_list->mBuffers[b].mDataByteSize == 0u) {
            continue;
        }
        const float *src = (const float *)in_list->mBuffers[b].mData;
        const uint32_t n_floats = in_list->mBuffers[b].mDataByteSize / (uint32_t)sizeof(float);
        const uint32_t avail = capacity - cur;
        const uint32_t copy_n = (n_floats < avail) ? n_floats : avail;
        if (copy_n > 0u) {
            memcpy(&dst[cur], src, (size_t)copy_n * sizeof(float));
            cur += copy_n;
        }
    }
    atomic_store_explicit(count_atomic, cur, memory_order_release);
}

static OSStatus input_io_proc(AudioObjectID inDevice,
                              const AudioTimeStamp *inNow,
                              const AudioBufferList *inInputData,
                              const AudioTimeStamp *inInputTime,
                              AudioBufferList *outOutputData,
                              const AudioTimeStamp *inOutputTime,
                              void *inClientData) {
    (void)inDevice;
    (void)inNow;
    (void)inInputTime;
    (void)outOutputData;
    (void)inOutputTime;
    capture_probe_t *cap = (capture_probe_t *)inClientData;
    atomic_fetch_add_explicit(&cap->callbacks, 1u, memory_order_relaxed);
    if (!atomic_load_explicit(&cap->active, memory_order_acquire) ||
        inInputData == NULL || inInputData->mNumberBuffers < 1u) {
        return noErr;
    }
    append_input_buffers(inInputData, cap->samples, cap->capacity, &cap->count);
    return noErr;
}

static OSStatus dual_input_io_proc(AudioObjectID inDevice,
                                   const AudioTimeStamp *inNow,
                                   const AudioBufferList *inInputData,
                                   const AudioTimeStamp *inInputTime,
                                   AudioBufferList *outOutputData,
                                   const AudioTimeStamp *inOutputTime,
                                   void *inClientData) {
    (void)inDevice;
    (void)inNow;
    (void)inInputTime;
    (void)outOutputData;
    (void)inOutputTime;
    dual_capture_probe_t *cap = (dual_capture_probe_t *)inClientData;
    atomic_fetch_add_explicit(&cap->callbacks, 1u, memory_order_relaxed);
    if (inInputData == NULL || inInputData->mNumberBuffers < 1u) {
        return noErr;
    }
    const uint32_t phase = atomic_load_explicit(&cap->phase, memory_order_acquire);
    if (phase == 1u) {
        append_input_buffers(inInputData, cap->tone_samples, cap->tone_capacity, &cap->tone_count);
    } else if (phase == 2u) {
        append_input_buffers(inInputData, cap->silent_samples, cap->silent_capacity, &cap->silent_count);
    }
    return noErr;
}

static double goertzel_magnitude(const float *samples, uint32_t count, double target_hz) {
    if (samples == NULL || count == 0u) {
        return 0.0;
    }
    const double omega = 2.0 * M_PI * target_hz / RDX_VIRTMIC_SAMPLE_RATE;
    const double coeff = 2.0 * cos(omega);
    double s0 = 0.0;
    double s1 = 0.0;
    double s2 = 0.0;
    for (uint32_t i = 0u; i < count; i++) {
        s0 = (double)samples[i] + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    const double power = s1 * s1 + s2 * s2 - coeff * s1 * s2;
    return (power > 0.0) ? (2.0 * sqrt(power) / (double)count) : 0.0;
}

static long query_av_mic_auth_status(void) {
    void *handle = dlopen("/System/Library/Frameworks/AVFoundation.framework/AVFoundation", RTLD_LAZY);
    if (handle == NULL) {
        return -1;
    }
    Class cls = objc_getClass("AVCaptureDevice");
    if (cls == Nil) {
        dlclose(handle);
        return -1;
    }
    CFStringRef media_audio = CFSTR("soun");
    CFStringRef *sym = (CFStringRef *)dlsym(handle, "AVMediaTypeAudio");
    if (sym != NULL && *sym != NULL) {
        media_audio = *sym;
    }
    typedef long (*auth_fn_t)(id, SEL, CFStringRef);
    auth_fn_t fn = (auth_fn_t)objc_msgSend;
    const long status = fn((id)cls, sel_registerName("authorizationStatusForMediaType:"), media_audio);
    dlclose(handle);
    return status;
}

static const char *av_auth_status_name(long status) {
    switch (status) {
        case 0: return "NotDetermined";
        case 1: return "Restricted";
        case 2: return "Denied";
        case 3: return "Authorized";
        default: return "Unavailable";
    }
}

static void print_diag_int(CFDictionaryRef d, const char *key) {
    CFStringRef k = make_cfstr(key);
    const void *v = CFDictionaryGetValue(d, k);
    CFRelease(k);
    if (v == NULL) {
        printf("    %s = <missing>\n", key);
        return;
    }
    if (CFGetTypeID(v) == CFNumberGetTypeID()) {
        int64_t val = 0;
        CFNumberGetValue((CFNumberRef)v, kCFNumberSInt64Type, &val);
        printf("    %s = %lld\n", key, (long long)val);
    } else if (CFGetTypeID(v) == CFBooleanGetTypeID()) {
        printf("    %s = %s\n", key, CFBooleanGetValue((CFBooleanRef)v) ? "true" : "false");
    } else if (CFGetTypeID(v) == CFStringGetTypeID()) {
        char buf[128];
        if (CFStringGetCString((CFStringRef)v, buf, (CFIndex)sizeof(buf), kCFStringEncodingUTF8)) {
            printf("    %s = \"%s\"\n", key, buf);
        }
    }
}

static void probe_diagnostics(AudioObjectID sink_dev) {
    AudioObjectPropertyAddress ver_addr =
        make_addr(kRDXMicPropertyVersion, kAudioObjectPropertyScopeGlobal);
    CFPropertyListRef ver_pl = NULL;
    UInt32 size = sizeof(ver_pl);
    OSStatus st = AudioObjectGetPropertyData(sink_dev, &ver_addr, 0u, NULL, &size, &ver_pl);
    int32_t ver = -1;
    if (st == noErr && ver_pl != NULL && CFGetTypeID(ver_pl) == CFNumberGetTypeID()) {
        CFNumberGetValue((CFNumberRef)ver_pl, kCFNumberSInt32Type, &ver);
    }
    if (ver_pl != NULL) {
        CFRelease(ver_pl);
    }
    printf("[3] Custom properties: kRDXMicPropertyVersion status=%d abi_version=%d (expected %u)\n",
           (int)st, (int)ver, RDX_VIRTMIC_ABI_VERSION);

    AudioObjectPropertyAddress diag_addr =
        make_addr(kRDXMicPropertyDiagnostics, kAudioObjectPropertyScopeGlobal);
    CFPropertyListRef diag_pl = NULL;
    size = sizeof(diag_pl);
    st = AudioObjectGetPropertyData(sink_dev, &diag_addr, 0u, NULL, &size, &diag_pl);
    if (st != noErr || diag_pl == NULL || CFGetTypeID(diag_pl) != CFDictionaryGetTypeID()) {
        printf("    kRDXMicPropertyDiagnostics FAILED status=%d\n", (int)st);
        if (diag_pl != NULL) CFRelease(diag_pl);
        return;
    }
    CFDictionaryRef d = (CFDictionaryRef)diag_pl;
    print_diag_int(d, RDX_VIRTMIC_DIAG_KEY_CHANNEL);
    print_diag_int(d, RDX_VIRTMIC_DIAG_KEY_TEAM_ID_ENFORCED);
    print_diag_int(d, RDX_VIRTMIC_DIAG_KEY_DEVICE_A_PUBLISHED);
    print_diag_int(d, RDX_VIRTMIC_DIAG_KEY_ARMED);
    print_diag_int(d, RDX_VIRTMIC_DIAG_KEY_ACTIVE_CLIENT_ID);
    print_diag_int(d, RDX_VIRTMIC_DIAG_KEY_LAST_AUTH_RESULT);
    print_diag_int(d, RDX_VIRTMIC_DIAG_KEY_CSOPS_STATUS_ERR);
    print_diag_int(d, RDX_VIRTMIC_DIAG_KEY_CSOPS_STATUS_FLAGS);
    print_diag_int(d, RDX_VIRTMIC_DIAG_KEY_CSOPS_IDENTITY_ERR);
    print_diag_int(d, RDX_VIRTMIC_DIAG_KEY_CSOPS_IDENTITY_MATCHED);
    print_diag_int(d, RDX_VIRTMIC_DIAG_KEY_CSOPS_TEAMID_ERR);
    print_diag_int(d, RDX_VIRTMIC_DIAG_KEY_CSOPS_TEAMID_MATCHED);
    print_diag_int(d, RDX_VIRTMIC_DIAG_KEY_FRAMES_WRITTEN);
    print_diag_int(d, RDX_VIRTMIC_DIAG_KEY_FRAMES_READ);
    print_diag_int(d, RDX_VIRTMIC_DIAG_KEY_OVERRUN_FRAMES);
    print_diag_int(d, RDX_VIRTMIC_DIAG_KEY_UNDERRUN_FRAMES);
    CFRelease(diag_pl);
}

/* Spike 1 item 4: Check whether an unrelated global CATapDescription (macOS 14.2+)
 * captures audio written to hidden output Device B. */
static void probe_global_tap_isolation(void) {
    typedef OSStatus (*create_tap_fn_t)(id, AudioObjectID *);
    typedef OSStatus (*destroy_tap_fn_t)(AudioObjectID);
    create_tap_fn_t create_tap =
        (create_tap_fn_t)dlsym(RTLD_DEFAULT, "AudioHardwareCreateProcessTap");
    destroy_tap_fn_t destroy_tap =
        (destroy_tap_fn_t)dlsym(RTLD_DEFAULT, "AudioHardwareDestroyProcessTap");
    void *foundation = dlopen("/System/Library/Frameworks/Foundation.framework/Foundation", RTLD_LAZY);
    Class tap_cls = objc_getClass("CATapDescription");
    Class arr_cls = objc_getClass("NSArray");
    if (create_tap == NULL || destroy_tap == NULL || tap_cls == Nil || arr_cls == Nil) {
        if (foundation != NULL) dlclose(foundation);
        printf("[4] CATapDescription isolation: SKIPPED (requires macOS 14.2+ CoreAudio tap API)\n");
        return;
    }

    typedef id (*alloc_fn_t)(id, SEL);
    typedef id (*init_tap_fn_t)(id, SEL, id);
    typedef void (*release_fn_t)(id, SEL);
    typedef void (*set_bool_fn_t)(id, SEL, bool);
    typedef id (*get_id_fn_t)(id, SEL);

    id empty_arr = ((alloc_fn_t)objc_msgSend)((id)arr_cls, sel_registerName("alloc"));
    empty_arr = ((alloc_fn_t)objc_msgSend)(empty_arr, sel_registerName("init"));
    id desc = ((alloc_fn_t)objc_msgSend)((id)tap_cls, sel_registerName("alloc"));
    desc = ((init_tap_fn_t)objc_msgSend)(
        desc, sel_registerName("initStereoGlobalTapButExcludeProcesses:"), empty_arr);
    ((release_fn_t)objc_msgSend)(empty_arr, sel_registerName("release"));
    if (desc == nil) {
        if (foundation != NULL) dlclose(foundation);
        printf("[4] CATapDescription isolation: SKIPPED (failed to allocate CATapDescription)\n");
        return;
    }
    ((set_bool_fn_t)objc_msgSend)(desc, sel_registerName("setPrivate:"), true);

    AudioObjectID tap_id = kAudioObjectUnknown;
    OSStatus st = create_tap(desc, &tap_id);
    if (st != noErr || tap_id == kAudioObjectUnknown) {
        printf("[4] CATapDescription isolation: SKIPPED (AudioHardwareCreateProcessTap status=%d; "
               "grant System Audio Recording to run this check)\n", (int)st);
        ((release_fn_t)objc_msgSend)(desc, sel_registerName("release"));
        if (foundation != NULL) dlclose(foundation);
        return;
    }

    /* Obtain tap UUID string and attach to a private aggregate device to read samples. */
    id uuid_obj = ((get_id_fn_t)objc_msgSend)(desc, sel_registerName("UUID"));
    CFStringRef tap_uuid = (uuid_obj != nil)
        ? (CFStringRef)((get_id_fn_t)objc_msgSend)(uuid_obj, sel_registerName("UUIDString"))
        : NULL;
    if (tap_uuid == NULL) {
        printf("[4] CATapDescription isolation: SKIPPED (tap UUID unavailable)\n");
        destroy_tap(tap_id);
        ((release_fn_t)objc_msgSend)(desc, sel_registerName("release"));
        if (foundation != NULL) dlclose(foundation);
        return;
    }

    CFMutableDictionaryRef tap_entry = CFDictionaryCreateMutable(
        kCFAllocatorDefault, 2, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
    CFMutableArrayRef tap_list = CFArrayCreateMutable(kCFAllocatorDefault, 1, &kCFTypeArrayCallBacks);
    CFMutableDictionaryRef agg_desc = CFDictionaryCreateMutable(
        kCFAllocatorDefault, 6, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
    if (tap_entry == NULL || tap_list == NULL || agg_desc == NULL) {
        if (agg_desc != NULL) CFRelease(agg_desc);
        if (tap_list != NULL) CFRelease(tap_list);
        if (tap_entry != NULL) CFRelease(tap_entry);
        printf("[4] CATapDescription isolation: SKIPPED (CF allocation failed)\n");
        destroy_tap(tap_id);
        ((release_fn_t)objc_msgSend)(desc, sel_registerName("release"));
        if (foundation != NULL) dlclose(foundation);
        return;
    }

    CFDictionarySetValue(tap_entry, CFSTR("uid"), tap_uuid);
    CFDictionarySetValue(tap_entry, CFSTR("drift"), kCFBooleanTrue);
    CFArrayAppendValue(tap_list, tap_entry);

    CFDictionarySetValue(agg_desc, CFSTR("name"), CFSTR("RDX Spike Tap Probe"));
    CFDictionarySetValue(agg_desc, CFSTR("uid"), CFSTR("dev.panicisreal.rdx.spike.tap.agg"));
    CFDictionarySetValue(agg_desc, CFSTR("private"), kCFBooleanTrue);
    CFDictionarySetValue(agg_desc, CFSTR("stacked"), kCFBooleanFalse);
    CFDictionarySetValue(agg_desc, CFSTR("tapautostart"), kCFBooleanTrue);
    CFDictionarySetValue(agg_desc, CFSTR("taps"), tap_list);

    AudioObjectID agg_id = kAudioObjectUnknown;
    st = AudioHardwareCreateAggregateDevice(agg_desc, &agg_id);
    CFRelease(agg_desc);
    CFRelease(tap_list);
    CFRelease(tap_entry);

    if (st != noErr || agg_id == kAudioObjectUnknown) {
        printf("[4] CATapDescription isolation: SKIPPED (AudioHardwareCreateAggregateDevice status=%d)\n",
               (int)st);
        destroy_tap(tap_id);
        ((release_fn_t)objc_msgSend)(desc, sel_registerName("release"));
        if (foundation != NULL) dlclose(foundation);
        return;
    }

    capture_probe_t probe;
    memset(&probe, 0, sizeof(probe));
    probe.capacity = 48000u; /* 500 ms stereo across interleaved or non-interleaved buffers */
    probe.samples = (float *)calloc(probe.capacity, sizeof(float));
    if (probe.samples == NULL) {
        printf("[4] CATapDescription isolation: SKIPPED (OOM)\n");
        AudioHardwareDestroyAggregateDevice(agg_id);
        destroy_tap(tap_id);
        ((release_fn_t)objc_msgSend)(desc, sel_registerName("release"));
        if (foundation != NULL) dlclose(foundation);
        return;
    }
    atomic_init(&probe.count, 0u);
    atomic_init(&probe.callbacks, 0u);
    atomic_init(&probe.active, true);

    AudioDeviceIOProcID tap_proc = NULL;
    st = AudioDeviceCreateIOProcID(agg_id, input_io_proc, &probe, &tap_proc);
    if (st == noErr) {
        st = AudioDeviceStart(agg_id, tap_proc);
        if (st == noErr) {
            usleep(250000);
            AudioDeviceStop(agg_id, tap_proc);
        }
        AudioDeviceDestroyIOProcID(agg_id, tap_proc);
    }

    const uint32_t captured = atomic_load_explicit(&probe.count, memory_order_acquire);
    float peak = 0.0f;
    for (uint32_t i = 0u; i < captured; i++) {
        const float a = fabsf(probe.samples[i]);
        if (a > peak) peak = a;
    }
    if (st != noErr || captured == 0u) {
        printf("[4] CATapDescription isolation: INCONCLUSIVE (status=%d captured=%u callbacks=%llu)\n",
               (int)st, captured, (unsigned long long)atomic_load(&probe.callbacks));
    } else if (peak < 1e-4f) {
        printf("[4] CATapDescription isolation: PASS (isolated, captured=%u peak=%.6f)\n",
               captured, (double)peak);
    } else {
        printf("[4] CATapDescription isolation: LEAK_DETECTED (captured=%u peak=%.4f — "
               "third-party global tap hears hidden Device B)\n", captured, (double)peak);
    }

    free(probe.samples);
    AudioHardwareDestroyAggregateDevice(agg_id);
    destroy_tap(tap_id);
    ((release_fn_t)objc_msgSend)(desc, sel_registerName("release"));
    if (foundation != NULL) dlclose(foundation);
}

int main(int argc, char **argv) {
    rdx_virtmic_channel_t channel = RDX_VIRTMIC_CH_ADHOC;
    bool hold_mode = false;

    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "--channel") == 0 && i + 1 < argc) {
            if (!rdx_virtmic_channel_from_name(argv[++i], &channel)) {
                fprintf(stderr, "Invalid channel (expected release|development|adhoc)\n");
                return 2;
            }
        } else if (strcmp(argv[i], "--hold") == 0) {
            hold_mode = true;
        } else {
            fprintf(stderr, "Usage: %s [--channel release|development|adhoc] [--hold]\n", argv[0]);
            return 2;
        }
    }

    const rdx_virtmic_channel_info_t *cfg = rdx_virtmic_channel_info(channel);
    printf("=== RDX Virtual Mic Spike 1 Harness (channel=%s) ===\n", cfg->channel_name);

    /* [2] Baseline Microphone TCC status BEFORE touching any audio device. */
    const long av_before = query_av_mic_auth_status();
    printf("[2] AVCaptureDevice(.audio) before feeder open: %ld (%s)\n",
           av_before, av_auth_status_name(av_before));

    /* [1] Locate hidden Device B via TranslateUIDToDevice. */
    const AudioObjectID sink_dev = translate_uid_to_device(cfg->sink_uid);
    if (sink_dev == kAudioObjectUnknown) {
        fprintf(stderr, "[1] FAIL: sink UID '%s' not found (install .driver and reload coreaudiod)\n",
                cfg->sink_uid);
        return 1;
    }

    UInt32 is_hidden = 0u;
    UInt32 prop_size = sizeof(is_hidden);
    AudioObjectPropertyAddress hidden_addr =
        make_addr(kAudioDevicePropertyIsHidden, kAudioObjectPropertyScopeGlobal);
    OSStatus st = AudioObjectGetPropertyData(sink_dev, &hidden_addr, 0u, NULL, &prop_size, &is_hidden);
    const bool sink_public = device_in_public_list(sink_dev);
    printf("[1] Hidden sink Device B id=%u IsHidden=%u (st=%d) in_public_list=%s\n",
           (unsigned)sink_dev, (unsigned)is_hidden, (int)st, sink_public ? "YES(FAIL)" : "no(OK)");

    /* Attach IOProc on Device B -> triggers AddDeviceClient inside coreaudiod. */
    sine_feeder_t feeder;
    atomic_init(&feeder.phase_frames, 0u);
    atomic_init(&feeder.callbacks, 0u);
    AudioDeviceIOProcID sink_proc = NULL;
    st = AudioDeviceCreateIOProcID(sink_dev, sink_io_proc, &feeder, &sink_proc);
    if (st != noErr) {
        fprintf(stderr, "[1] FAIL: AudioDeviceCreateIOProcID(sink) failed: %d\n", (int)st);
        probe_diagnostics(sink_dev);
        return 1;
    }

    /* Acquire feeder lease (arms = 1) -> Device A should publish dynamically. */
    const pid_t self_pid = getpid();
    st = set_lease(sink_dev, self_pid, 0x5244585350494B45ULL, 1);
    if (st != noErr) {
        fprintf(stderr, "[1] FAIL: set_lease(pid=%d) rejected: %d "
                        "(ensure binary embeds CFBundleIdentifier=%s)\n",
                (int)self_pid, (int)st, cfg->host_bundle_id);
        probe_diagnostics(sink_dev);
        AudioDeviceDestroyIOProcID(sink_dev, sink_proc);
        return 1;
    }

    /* Wait up to 2 s for coreaudiod to enumerate dynamically published Device A. */
    AudioObjectID input_dev = kAudioObjectUnknown;
    for (int attempt = 0; attempt < 40; attempt++) {
        input_dev = translate_uid_to_device(cfg->input_uid);
        if (input_dev != kAudioObjectUnknown) {
            break;
        }
        usleep(50000);
    }
    if (input_dev == kAudioObjectUnknown) {
        fprintf(stderr, "[1] FAIL: Device A '%s' did not appear after lease acquisition\n",
                cfg->input_uid);
        probe_diagnostics(sink_dev);
        (void)set_lease(sink_dev, self_pid, 0u, 0);
        AudioDeviceDestroyIOProcID(sink_dev, sink_proc);
        return 1;
    }
    printf("[1] Dynamic Device A published: id=%u in_public_list=%s\n",
           (unsigned)input_dev, device_in_public_list(input_dev) ? "yes(OK)" : "NO(FAIL)");

    /* Start feeder IO on Device B. */
    st = AudioDeviceStart(sink_dev, sink_proc);
    if (st != noErr) {
        fprintf(stderr, "[1] FAIL: AudioDeviceStart(sink) failed: %d\n", (int)st);
        probe_diagnostics(sink_dev);
        (void)set_lease(sink_dev, self_pid, 0u, 0);
        AudioDeviceDestroyIOProcID(sink_dev, sink_proc);
        return 1;
    }

    /* [2] Re-check Microphone TCC status while feeding output-only Device B. */
    const long av_feeder = query_av_mic_auth_status();
    printf("[2] AVCaptureDevice(.audio) while feeding Device B: %ld (%s) -> %s\n",
           av_feeder, av_auth_status_name(av_feeder),
           (av_feeder == av_before) ? "PASS (unchanged)" : "CHANGED");

    /* [4] Run global CATapDescription isolation check while 440 Hz tone feeds Device B. */
    probe_global_tap_isolation();

    /* [1] Capture from Device A and verify 440 Hz tone + disarm silence without racing IOProc. */
    dual_capture_probe_t cap;
    memset(&cap, 0, sizeof(cap));
    cap.tone_capacity = 14400u;   /* 300 ms @ 48 kHz */
    cap.silent_capacity = 9600u;  /* 200 ms @ 48 kHz */
    cap.tone_samples = (float *)calloc(cap.tone_capacity, sizeof(float));
    cap.silent_samples = (float *)calloc(cap.silent_capacity, sizeof(float));
    atomic_init(&cap.tone_count, 0u);
    atomic_init(&cap.silent_count, 0u);
    atomic_init(&cap.phase, 1u);
    atomic_init(&cap.callbacks, 0u);

    AudioDeviceIOProcID input_proc = NULL;
    st = (cap.tone_samples != NULL && cap.silent_samples != NULL)
             ? AudioDeviceCreateIOProcID(input_dev, dual_input_io_proc, &cap, &input_proc)
             : kAudioHardwareUnspecifiedError;
    if (st == noErr) {
        st = AudioDeviceStart(input_dev, input_proc);
    }
    if (st != noErr) {
        fprintf(stderr, "[1] FAIL: start Device A capture failed: %d\n", (int)st);
        if (input_proc != NULL) {
            AudioDeviceDestroyIOProcID(input_dev, input_proc);
        }
    } else {
        /* Phase 1: capture 440 Hz tone while armed. */
        usleep(350000);
        atomic_store_explicit(&cap.phase, 0u, memory_order_release);

        /* Disarm while Device A stays running, allow 5 ms ramp + buffer flush, then capture silence. */
        (void)set_armed(sink_dev, 0);
        usleep(30000);
        atomic_store_explicit(&cap.phase, 2u, memory_order_release);
        usleep(120000);

        /* Join IO thread completely before inspecting either sample buffer. */
        AudioDeviceStop(input_dev, input_proc);
        AudioDeviceDestroyIOProcID(input_dev, input_proc);

        const uint32_t n = atomic_load_explicit(&cap.tone_count, memory_order_acquire);
        const uint32_t skip = (n > 2400u) ? 2400u : 0u; /* skip initial startup buffer */
        const uint32_t eval_n = (n > skip) ? (n - skip) : 0u;
        const double mag440 = goertzel_magnitude(cap.tone_samples + skip, eval_n, kToneFreqHz);
        const double mag1000 = goertzel_magnitude(cap.tone_samples + skip, eval_n, 1000.0);
        printf("[1] 440 Hz transfer: captured=%u frames mag440=%.4f (expected ~%.2f) mag1000=%.4f -> %s\n",
               n, mag440, (double)kToneAmplitude, mag1000,
               (mag440 > 0.30 && mag1000 < 0.05) ? "PASS" : "FAIL");

        const uint32_t silent_n = atomic_load_explicit(&cap.silent_count, memory_order_acquire);
        float max_silent = 0.0f;
        for (uint32_t i = 0u; i < silent_n; i++) {
            const float a = fabsf(cap.silent_samples[i]);
            if (a > max_silent) max_silent = a;
        }
        printf("[1] Disarm silence check: frames=%u max_abs=%.6f -> %s\n",
               silent_n, (double)max_silent,
               (silent_n > 0u && max_silent == 0.0f) ? "PASS" : "FAIL");
    }
    free(cap.tone_samples);
    free(cap.silent_samples);

    /* [3] Print full driver diagnostics including SYS_csops results. */
    probe_diagnostics(sink_dev);

    /* [5] Test DefaultInputDevice switch to Device A and failover on Device B stop. */
    const AudioObjectID orig_default_in = get_default_input_device();
    st = set_default_input_device(input_dev);
    const AudioObjectID switched_in = get_default_input_device();
    printf("[5] DefaultInputDevice switch: orig=%u target=%u actual=%u (st=%d) -> %s\n",
           (unsigned)orig_default_in, (unsigned)input_dev, (unsigned)switched_in, (int)st,
           (st == noErr && switched_in == input_dev) ? "PASS" : "FAIL");

    if (hold_mode) {
        (void)set_armed(sink_dev, 1);
        printf("[5] --hold active (pid=%d): Device A is DefaultInputDevice and streaming 440 Hz.\n"
               "    Test ChatGPT/Skydive or run `kill -9 %d` to verify SIGKILL failover.\n"
               "    Press Ctrl-C to stop cleanly.\n", (int)self_pid, (int)self_pid);
        fflush(stdout);
        for (;;) {
            sleep(1);
        }
    }

    /* Stop Device B -> triggers immediate lease teardown & Device A removal -> failover! */
    AudioDeviceStop(sink_dev, sink_proc);
    AudioDeviceDestroyIOProcID(sink_dev, sink_proc);

    AudioObjectID after_failover = input_dev;
    bool disappeared = false;
    for (int attempt = 0; attempt < 40; attempt++) {
        after_failover = get_default_input_device();
        if (translate_uid_to_device(cfg->input_uid) == kAudioObjectUnknown &&
            after_failover != input_dev) {
            disappeared = true;
            break;
        }
        usleep(50000);
    }
    printf("[5] Failover after StopIO: device_a_removed=%s default_input_after=%u -> %s\n",
           disappeared ? "yes" : "NO", (unsigned)after_failover,
           (disappeared && after_failover != input_dev && after_failover != kAudioObjectUnknown)
               ? "PASS"
               : "CHECK");

    if (orig_default_in != kAudioObjectUnknown && orig_default_in != after_failover) {
        (void)set_default_input_device(orig_default_in);
    }
    return 0;
}
