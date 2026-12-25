/* The macOS viewer audio engine (RDXAudioOutput.h):
 * - Output-only DefaultOutput (AUHAL) when microphone is OFF (preserves AirPods stereo A2DP,
 *   no orange microphone dot).
 * - Single duplex VoiceProcessingIO when microphone is ON (Bus 0 renders 48 kHz stereo host
 *   playback via rdx_viewer_audio_render; Bus 1 captures 48 kHz mono float32 via AudioUnitRender
 *   into a pre-allocated buffer and pushes to rdx_viewer_audio_capture).
 *
 * Both RT callbacks run on CoreAudio's real-time threads. They read immutable setup fields and
 * one relaxed atomic, touch zero locks, allocate/free nothing, and invoke no Swift or ObjC.
 *
 * output_time_us, when the first frame of a render reaches the device, follows probe P5 of
 * step 4 (measured on the build Mac): mHostTime converted to CLOCK_UPTIME_RAW microseconds plus
 * (device latency + stream latency) / device rate. */
#include "RDXAudioOutput.h"

#include <AudioToolbox/AudioToolbox.h>
#include <Block.h>
#include <CoreAudio/CoreAudio.h>
#include <dispatch/dispatch.h>
#include <mach/mach_time.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdlib.h>
#include <string.h>

/* The render reads the latency with no lock. */
_Static_assert(ATOMIC_LLONG_LOCK_FREE == 2, "a 64-bit atomic must be lock-free");

/* The IO buffer asked of the output-only device: 256 frames, 5.33 ms at 48 kHz. */
enum {
    IO_FRAMES = 256,
    VPIO_MAX_FRAMES_REQUEST = 4096,
    VPIO_MIN_CAPTURE_CAPACITY = 8192,
};

struct rdx_app_audio_output {
    /* Read by RT callbacks; set before the unit starts and never changed while it runs. */
    rdx_viewer_session *output_session;
    rdx_viewer_session *input_session;
    float *capture_buf;
    uint32_t capture_capacity;
    uint32_t numer;
    uint32_t denom;
    /* (device latency + stream latency) of the device played to, in microseconds. Written on
       the change queue after a device change, read by the render. */
    _Atomic int64_t latency_us;

    int is_duplex;
    AudioDeviceID explicit_input_device;
    AudioComponentInstance unit;
    int is_initialized;
    int is_started;
    void *context;
    rdx_app_audio_output_changed output_changed;
    rdx_app_audio_input_changed input_changed;
    dispatch_queue_t queue;
    AudioObjectPropertyListenerBlock output_listener;
    AudioObjectPropertyListenerBlock input_listener;
    AudioObjectPropertyListenerBlock devices_listener;
};

static const AudioObjectPropertyAddress default_output_addr = {
    kAudioHardwarePropertyDefaultOutputDevice,
    kAudioObjectPropertyScopeGlobal,
    kAudioObjectPropertyElementMain,
};

static const AudioObjectPropertyAddress default_input_addr = {
    kAudioHardwarePropertyDefaultInputDevice,
    kAudioObjectPropertyScopeGlobal,
    kAudioObjectPropertyElementMain,
};

static const AudioObjectPropertyAddress hardware_devices_addr = {
    kAudioHardwarePropertyDevices,
    kAudioObjectPropertyScopeGlobal,
    kAudioObjectPropertyElementMain,
};

static int64_t ticks_to_us(const rdx_app_audio_output *output, uint64_t ticks) {
    return (int64_t)((__uint128_t)ticks * output->numer / output->denom / 1000);
}

/* Bus 0 RT render callback (both output-only AUHAL and duplex VoiceProcessingIO).
   Strictly pure C: zero locks, zero allocations, zero ObjC/Swift. */
static OSStatus render(void *reference, AudioUnitRenderActionFlags *flags, const AudioTimeStamp *time,
    UInt32 bus, UInt32 frames, AudioBufferList *data) {
    (void)flags;
    (void)bus;
    rdx_app_audio_output *output = reference;
    if (data == NULL || data->mNumberBuffers < 1 || data->mBuffers[0].mData == NULL) {
        return noErr;
    }
    /* One interleaved stereo float32 buffer; never more frames than it holds. */
    UInt32 fit = data->mBuffers[0].mDataByteSize / (UInt32)(sizeof(float) * RDX_AUDIO_CHANNELS);
    if (frames > fit) {
        frames = fit;
    }
    if (frames == 0) {
        return noErr;
    }
    if (output->output_session == NULL) {
        memset(data->mBuffers[0].mData, 0, (size_t)frames * RDX_AUDIO_CHANNELS * sizeof(float));
        return noErr;
    }
    uint64_t host = (time != NULL && (time->mFlags & kAudioTimeStampHostTimeValid)) ? time->mHostTime
                                                                                    : mach_absolute_time();
    int64_t at = ticks_to_us(output, host) + atomic_load_explicit(&output->latency_us, memory_order_relaxed);
    rdx_viewer_audio_render(output->output_session, data->mBuffers[0].mData, frames, at);
    return noErr;
}

/* Bus 1 RT capture callback (duplex VoiceProcessingIO only).
   Pulls processed 48 kHz mono float32 frames into the pre-allocated capture_buf and pushes
   lock-free into rdx_viewer_audio_capture. Zero locks, zero allocations, zero ObjC/Swift. */
static OSStatus capture_input(void *reference, AudioUnitRenderActionFlags *flags, const AudioTimeStamp *time,
    UInt32 bus, UInt32 frames, AudioBufferList *data) {
    (void)bus;
    (void)data;
    rdx_app_audio_output *output = reference;
    if (frames == 0 || output->input_session == NULL || output->capture_buf == NULL
        || frames > output->capture_capacity) {
        return noErr;
    }
    AudioBufferList abl;
    abl.mNumberBuffers = 1;
    abl.mBuffers[0].mNumberChannels = RDX_AUDIO_INPUT_CHANNELS;
    abl.mBuffers[0].mDataByteSize = frames * (UInt32)(sizeof(float) * RDX_AUDIO_INPUT_CHANNELS);
    abl.mBuffers[0].mData = output->capture_buf;
    OSStatus status = AudioUnitRender(output->unit, flags, time, 1, frames, &abl);
    if (status != noErr) {
        return status;
    }
    if (abl.mNumberBuffers < 1 || abl.mBuffers[0].mData == NULL) {
        return noErr;
    }
    UInt32 rendered = abl.mBuffers[0].mDataByteSize / (UInt32)(sizeof(float) * RDX_AUDIO_INPUT_CHANNELS);
    if (rendered > frames) {
        rendered = frames;
    }
    if (rendered == 0) {
        return noErr;
    }
    uint64_t host = (time != NULL && (time->mFlags & kAudioTimeStampHostTimeValid)) ? time->mHostTime
                                                                                    : mach_absolute_time();
    int64_t at = ticks_to_us(output, host);
    rdx_viewer_audio_capture(output->input_session, (const float *)abl.mBuffers[0].mData, rendered, at);
    return noErr;
}

static OSStatus read_property(AudioObjectID object, AudioObjectPropertySelector selector,
    AudioObjectPropertyScope scope, void *value, UInt32 size) {
    AudioObjectPropertyAddress address = {selector, scope, kAudioObjectPropertyElementMain};
    UInt32 read = size;
    OSStatus status = AudioObjectGetPropertyData(object, &address, 0, NULL, &read, value);
    return (status == noErr && read != size) ? kAudioHardwareBadPropertySizeError : status;
}

/* Returns 1 if `device` is alive and exposes at least one input channel. Off-RT only. */
static int device_has_input(AudioObjectID device) {
    if (device == kAudioObjectUnknown) {
        return 0;
    }
    UInt32 alive = 0;
    if (read_property(device, kAudioDevicePropertyDeviceIsAlive, kAudioObjectPropertyScopeGlobal, &alive,
            sizeof alive) != noErr || alive == 0) {
        return 0;
    }
    AudioObjectPropertyAddress address = {
        kAudioDevicePropertyStreamConfiguration, kAudioObjectPropertyScopeInput, kAudioObjectPropertyElementMain,
    };
    UInt32 size = 0;
    if (AudioObjectGetPropertyDataSize(device, &address, 0, NULL, &size) != noErr
        || size < sizeof(AudioBufferList)) {
        return 0;
    }
    AudioBufferList *list = malloc(size);
    if (list == NULL) {
        return 0;
    }
    int has_channels = 0;
    if (AudioObjectGetPropertyData(device, &address, 0, NULL, &size, list) == noErr) {
        for (UInt32 i = 0; i < list->mNumberBuffers; i++) {
            if (list->mBuffers[i].mNumberChannels > 0) {
                has_channels = 1;
                break;
            }
        }
    }
    free(list);
    return has_channels;
}

/* The first of the device's output streams, or kAudioObjectUnknown. */
static AudioStreamID first_output_stream(AudioObjectID device) {
    AudioObjectPropertyAddress address = {
        kAudioDevicePropertyStreams, kAudioObjectPropertyScopeOutput, kAudioObjectPropertyElementMain,
    };
    UInt32 size = 0;
    if (AudioObjectGetPropertyDataSize(device, &address, 0, NULL, &size) != noErr || size < sizeof(AudioStreamID)) {
        return kAudioObjectUnknown;
    }
    AudioStreamID *streams = malloc(size);
    if (streams == NULL) {
        return kAudioObjectUnknown;
    }
    AudioStreamID first = kAudioObjectUnknown;
    if (AudioObjectGetPropertyData(device, &address, 0, NULL, &size, streams) == noErr
        && size >= sizeof(AudioStreamID)) {
        first = streams[0];
    }
    free(streams);
    return first;
}

/* The device's output latency and its first output stream's, at its nominal rate. A value
   that cannot be read counts 0, so a device that reports nothing adds nothing. Off-RT only. */
static int64_t latency_us_of(AudioObjectID device) {
    UInt32 device_frames = 0;
    if (read_property(device, kAudioDevicePropertyLatency, kAudioObjectPropertyScopeOutput, &device_frames,
            sizeof device_frames) != noErr) {
        device_frames = 0;
    }
    UInt32 stream_frames = 0;
    AudioStreamID stream = first_output_stream(device);
    if (stream == kAudioObjectUnknown
        || read_property(stream, kAudioStreamPropertyLatency, kAudioObjectPropertyScopeGlobal, &stream_frames,
            sizeof stream_frames) != noErr) {
        stream_frames = 0;
    }
    Float64 rate = 0;
    if (read_property(device, kAudioDevicePropertyNominalSampleRate, kAudioObjectPropertyScopeGlobal, &rate,
            sizeof rate) != noErr || !(rate > 0)) {
        return 0;
    }
    return (int64_t)(((double)device_frames + (double)stream_frames) * 1e6 / rate + 0.5);
}

/* Asks `device` for an IO buffer of IO_FRAMES frames for this process, or the nearest size its
   range allows. A device whose range cannot be read, or that refuses, keeps its own period.
   Off-RT only. */
static void ask_io_frames(AudioObjectID device) {
    AudioValueRange range = {0, 0};
    if (read_property(device, kAudioDevicePropertyBufferFrameSizeRange, kAudioObjectPropertyScopeGlobal, &range,
            sizeof range) != noErr || !(range.mMinimum >= 1) || range.mMaximum < range.mMinimum) {
        return;
    }
    Float64 wanted = IO_FRAMES;
    if (wanted < range.mMinimum) {
        wanted = range.mMinimum;
    } else if (wanted > range.mMaximum) {
        wanted = range.mMaximum;
    }
    if (wanted > UINT32_MAX) {
        return;
    }
    UInt32 frames = (UInt32)wanted;
    AudioObjectPropertyAddress address = {
        kAudioDevicePropertyBufferFrameSize, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain,
    };
    (void)AudioObjectSetPropertyData(device, &address, 0, NULL, sizeof frames, &frames);
}

static AudioObjectID default_output_device(void) {
    AudioObjectID device = kAudioObjectUnknown;
    UInt32 size = sizeof device;
    if (AudioObjectGetPropertyData(kAudioObjectSystemObject, &default_output_addr, 0, NULL, &size, &device) != noErr) {
        return kAudioObjectUnknown;
    }
    return device;
}

static AudioObjectID default_input_device(void) {
    AudioObjectID device = kAudioObjectUnknown;
    UInt32 size = sizeof device;
    if (AudioObjectGetPropertyData(kAudioObjectSystemObject, &default_input_addr, 0, NULL, &size, &device) != noErr) {
        return kAudioObjectUnknown;
    }
    return device_has_input(device) ? device : kAudioObjectUnknown;
}

static void default_output_changed(rdx_app_audio_output *output) {
    AudioObjectID device = default_output_device();
    if (device != kAudioObjectUnknown) {
        if (!output->is_duplex) {
            ask_io_frames(device);
        }
        atomic_store_explicit(&output->latency_us, latency_us_of(device), memory_order_relaxed);
    }
    if (output->output_changed != NULL) {
        output->output_changed(output->context, device != kAudioObjectUnknown ? 1 : 0);
    }
}

static void default_input_changed(rdx_app_audio_output *output) {
    if (output->input_changed == NULL) {
        return;
    }
    int has_default = default_input_device() != kAudioObjectUnknown ? 1 : 0;
    int selected_lost = (output->explicit_input_device != kAudioObjectUnknown
        && !device_has_input(output->explicit_input_device))
        ? 1
        : 0;
    output->input_changed(output->context, has_default, selected_lost, 1);
}

static void hardware_devices_changed(rdx_app_audio_output *output) {
    if (output->input_changed == NULL) {
        return;
    }
    int has_default = default_input_device() != kAudioObjectUnknown ? 1 : 0;
    int selected_lost = (output->explicit_input_device != kAudioObjectUnknown
        && !device_has_input(output->explicit_input_device))
        ? 1
        : 0;
    output->input_changed(output->context, has_default, selected_lost, 0);
}

static void nothing(void *context) { (void)context; }

static void tear_down(rdx_app_audio_output *output) {
    if (output->is_started) {
        AudioOutputUnitStop(output->unit);
    }
    if (output->output_listener != NULL) {
        AudioObjectRemovePropertyListenerBlock(kAudioObjectSystemObject, &default_output_addr, output->queue,
            output->output_listener);
    }
    if (output->input_listener != NULL) {
        AudioObjectRemovePropertyListenerBlock(kAudioObjectSystemObject, &default_input_addr, output->queue,
            output->input_listener);
    }
    if (output->devices_listener != NULL) {
        AudioObjectRemovePropertyListenerBlock(kAudioObjectSystemObject, &hardware_devices_addr, output->queue,
            output->devices_listener);
    }
    /* A notice already on the queue runs before this returns, and none follows removal. */
    if (output->queue != NULL) {
        dispatch_sync_f(output->queue, NULL, nothing);
    }
    if (output->is_initialized) {
        AudioUnitUninitialize(output->unit);
    }
    if (output->unit != NULL) {
        AudioComponentInstanceDispose(output->unit);
    }
    if (output->output_listener != NULL) {
        Block_release(output->output_listener);
    }
    if (output->input_listener != NULL) {
        Block_release(output->input_listener);
    }
    if (output->devices_listener != NULL) {
        Block_release(output->devices_listener);
    }
    if (output->queue != NULL) {
        dispatch_release(output->queue);
    }
    free(output->capture_buf);
    free(output);
}

static AudioStreamBasicDescription stereo_render_format(void) {
    AudioStreamBasicDescription format = {
        .mSampleRate = RDX_AUDIO_SAMPLE_RATE,
        .mFormatID = kAudioFormatLinearPCM,
        .mFormatFlags = kAudioFormatFlagsNativeFloatPacked,
        .mBytesPerPacket = sizeof(float) * RDX_AUDIO_CHANNELS,
        .mFramesPerPacket = 1,
        .mBytesPerFrame = sizeof(float) * RDX_AUDIO_CHANNELS,
        .mChannelsPerFrame = RDX_AUDIO_CHANNELS,
        .mBitsPerChannel = 32,
    };
    return format;
}

static AudioStreamBasicDescription mono_capture_format(void) {
    AudioStreamBasicDescription format = {
        .mSampleRate = RDX_AUDIO_INPUT_SAMPLE_RATE,
        .mFormatID = kAudioFormatLinearPCM,
        .mFormatFlags = kAudioFormatFlagsNativeFloatPacked,
        .mBytesPerPacket = sizeof(float) * RDX_AUDIO_INPUT_CHANNELS,
        .mFramesPerPacket = 1,
        .mBytesPerFrame = sizeof(float) * RDX_AUDIO_INPUT_CHANNELS,
        .mChannelsPerFrame = RDX_AUDIO_INPUT_CHANNELS,
        .mBitsPerChannel = 32,
    };
    return format;
}

static OSStatus open_output_only_unit(rdx_app_audio_output *output) {
    AudioComponentDescription description = {
        kAudioUnitType_Output, kAudioUnitSubType_DefaultOutput, kAudioUnitManufacturer_Apple, 0, 0,
    };
    AudioComponent component = AudioComponentFindNext(NULL, &description);
    if (component == NULL) {
        return kAudioUnitErr_InvalidElement;
    }
    OSStatus status = AudioComponentInstanceNew(component, &output->unit);
    if (status != noErr) {
        output->unit = NULL;
        return status;
    }
    AudioStreamBasicDescription format = stereo_render_format();
    status = AudioUnitSetProperty(output->unit, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Input, 0, &format,
        sizeof format);
    if (status != noErr) {
        return status;
    }
    AURenderCallbackStruct callback = {render, output};
    status = AudioUnitSetProperty(output->unit, kAudioUnitProperty_SetRenderCallback, kAudioUnitScope_Input, 0,
        &callback, sizeof callback);
    if (status != noErr) {
        return status;
    }
    status = AudioUnitInitialize(output->unit);
    if (status != noErr) {
        return status;
    }
    output->is_initialized = 1;
    AudioDeviceID device = kAudioObjectUnknown;
    UInt32 size = sizeof device;
    if (AudioUnitGetProperty(output->unit, kAudioOutputUnitProperty_CurrentDevice, kAudioUnitScope_Global, 0, &device,
            &size) == noErr && device != kAudioObjectUnknown) {
        ask_io_frames(device);
        atomic_store_explicit(&output->latency_us, latency_us_of(device), memory_order_relaxed);
    }
    return noErr;
}

/* Sets explicit input device on macOS VoiceProcessingIO (Bus 1). Tries Global/1 first
   (standard macOS VPIO per-bus device selection) and falls back to Input/1 on any error
   (CoreAudio may return InvalidScope, InvalidElement, or ParamError). */
static OSStatus set_vpio_input_device(AudioComponentInstance unit, AudioDeviceID device) {
    if (device == kAudioObjectUnknown) {
        return noErr;
    }
    OSStatus status = AudioUnitSetProperty(unit, kAudioOutputUnitProperty_CurrentDevice,
        kAudioUnitScope_Global, 1, &device, sizeof device);
    if (status != noErr) {
        status = AudioUnitSetProperty(unit, kAudioOutputUnitProperty_CurrentDevice,
            kAudioUnitScope_Input, 1, &device, sizeof device);
    }
    return status;
}

static OSStatus open_duplex_unit(rdx_app_audio_output *output, AudioDeviceID input_device) {
    if (input_device != kAudioObjectUnknown) {
        if (!device_has_input(input_device)) {
            return RDX_APP_AUDIO_ERR_NO_INPUT;
        }
    } else if (default_input_device() == kAudioObjectUnknown) {
        return RDX_APP_AUDIO_ERR_NO_INPUT;
    }

    AudioComponentDescription description = {
        kAudioUnitType_Output, kAudioUnitSubType_VoiceProcessingIO, kAudioUnitManufacturer_Apple, 0, 0,
    };
    AudioComponent component = AudioComponentFindNext(NULL, &description);
    if (component == NULL) {
        return kAudioUnitErr_InvalidElement;
    }
    OSStatus status = AudioComponentInstanceNew(component, &output->unit);
    if (status != noErr) {
        output->unit = NULL;
        return status;
    }

    UInt32 enable_io = 1;
    status = AudioUnitSetProperty(output->unit, kAudioOutputUnitProperty_EnableIO,
        kAudioUnitScope_Output, 0, &enable_io, sizeof enable_io);
    if (status != noErr) {
        return status;
    }
    status = AudioUnitSetProperty(output->unit, kAudioOutputUnitProperty_EnableIO,
        kAudioUnitScope_Input, 1, &enable_io, sizeof enable_io);
    if (status != noErr) {
        return status;
    }

    /* Bind explicit input device while preserving system default output (e.g. AirPods stereo A2DP). */
    if (input_device != kAudioObjectUnknown) {
        AudioDeviceID out_device = default_output_device();
        if (out_device != kAudioObjectUnknown) {
            (void)AudioUnitSetProperty(output->unit, kAudioOutputUnitProperty_CurrentDevice,
                kAudioUnitScope_Global, 0, &out_device, sizeof out_device);
        }
        status = set_vpio_input_device(output->unit, input_device);
        if (status != noErr) {
            return status;
        }
    }

    /* Hardware AEC on, AGC on, minimum ducking of non-voice audio (macOS 14.0+). */
    UInt32 bypass = 0;
    (void)AudioUnitSetProperty(output->unit, kAUVoiceIOProperty_BypassVoiceProcessing,
        kAudioUnitScope_Global, 0, &bypass, sizeof bypass);
    UInt32 agc = 1;
    (void)AudioUnitSetProperty(output->unit, kAUVoiceIOProperty_VoiceProcessingEnableAGC,
        kAudioUnitScope_Global, 0, &agc, sizeof agc);
    AUVoiceIOOtherAudioDuckingConfiguration ducking = {
        .mEnableAdvancedDucking = false,
        .mDuckingLevel = kAUVoiceIOOtherAudioDuckingLevelMin,
    };
    (void)AudioUnitSetProperty(output->unit, kAUVoiceIOProperty_OtherAudioDuckingConfiguration,
        kAudioUnitScope_Global, 0, &ducking, sizeof ducking);

    UInt32 max_frames = VPIO_MAX_FRAMES_REQUEST;
    (void)AudioUnitSetProperty(output->unit, kAudioUnitProperty_MaximumFramesPerSlice,
        kAudioUnitScope_Global, 0, &max_frames, sizeof max_frames);

    /* Bus 0 playback (48 kHz stereo float32) feeds VPIO's far-end AEC reference. */
    AudioStreamBasicDescription render_format = stereo_render_format();
    status = AudioUnitSetProperty(output->unit, kAudioUnitProperty_StreamFormat,
        kAudioUnitScope_Input, 0, &render_format, sizeof render_format);
    if (status != noErr) {
        return status;
    }

    /* Bus 1 capture (48 kHz mono float32) delivers AEC-processed microphone frames. */
    AudioStreamBasicDescription capture_format = mono_capture_format();
    status = AudioUnitSetProperty(output->unit, kAudioUnitProperty_StreamFormat,
        kAudioUnitScope_Output, 1, &capture_format, sizeof capture_format);
    if (status != noErr) {
        return status;
    }

    AURenderCallbackStruct render_cb = {render, output};
    status = AudioUnitSetProperty(output->unit, kAudioUnitProperty_SetRenderCallback,
        kAudioUnitScope_Input, 0, &render_cb, sizeof render_cb);
    if (status != noErr) {
        return status;
    }

    AURenderCallbackStruct input_cb = {capture_input, output};
    status = AudioUnitSetProperty(output->unit, kAudioOutputUnitProperty_SetInputCallback,
        kAudioUnitScope_Global, 0, &input_cb, sizeof input_cb);
    if (status != noErr) {
        return status;
    }

    status = AudioUnitInitialize(output->unit);
    if (status != noErr) {
        return status;
    }
    output->is_initialized = 1;

    UInt32 actual_max = VPIO_MAX_FRAMES_REQUEST;
    UInt32 max_size = sizeof actual_max;
    if (AudioUnitGetProperty(output->unit, kAudioUnitProperty_MaximumFramesPerSlice,
            kAudioUnitScope_Global, 0, &actual_max, &max_size) != noErr || actual_max == 0) {
        actual_max = VPIO_MAX_FRAMES_REQUEST;
    }
    uint32_t capacity = actual_max > VPIO_MIN_CAPTURE_CAPACITY ? actual_max : VPIO_MIN_CAPTURE_CAPACITY;
    output->capture_buf = calloc(capacity, sizeof(float) * RDX_AUDIO_INPUT_CHANNELS);
    if (output->capture_buf == NULL) {
        return RDX_APP_AUDIO_ERR_INVALID;
    }
    output->capture_capacity = capacity;

    AudioDeviceID out_device = kAudioObjectUnknown;
    UInt32 out_size = sizeof out_device;
    if (AudioUnitGetProperty(output->unit, kAudioOutputUnitProperty_CurrentDevice,
            kAudioUnitScope_Global, 0, &out_device, &out_size) != noErr
        || out_device == kAudioObjectUnknown) {
        out_device = default_output_device();
    }
    if (out_device != kAudioObjectUnknown) {
        atomic_store_explicit(&output->latency_us, latency_us_of(out_device), memory_order_relaxed);
    }
    return noErr;
}

static OSStatus add_listener(const AudioObjectPropertyAddress *address, dispatch_queue_t queue,
    AudioObjectPropertyListenerBlock block, AudioObjectPropertyListenerBlock *slot) {
    AudioObjectPropertyListenerBlock copied = Block_copy(block);
    if (copied == NULL) {
        return RDX_APP_AUDIO_ERR_INVALID;
    }
    OSStatus status = AudioObjectAddPropertyListenerBlock(kAudioObjectSystemObject, address, queue, copied);
    if (status != noErr) {
        Block_release(copied);
        return status;
    }
    *slot = copied;
    return noErr;
}

static OSStatus listen_devices(rdx_app_audio_output *output, int observe_input) {
    output->queue = dispatch_queue_create("dev.panicisreal.rdx.sound-output", DISPATCH_QUEUE_SERIAL);
    if (output->queue == NULL) {
        return RDX_APP_AUDIO_ERR_INVALID;
    }
    OSStatus status = add_listener(&default_output_addr, output->queue,
        ^(UInt32 count, const AudioObjectPropertyAddress *addresses) {
            (void)count;
            (void)addresses;
            default_output_changed(output);
        },
        &output->output_listener);
    if (status != noErr || !observe_input) {
        return status;
    }
    status = add_listener(&default_input_addr, output->queue,
        ^(UInt32 count, const AudioObjectPropertyAddress *addresses) {
            (void)count;
            (void)addresses;
            default_input_changed(output);
        },
        &output->input_listener);
    if (status != noErr) {
        return status;
    }
    return add_listener(&hardware_devices_addr, output->queue,
        ^(UInt32 count, const AudioObjectPropertyAddress *addresses) {
            (void)count;
            (void)addresses;
            hardware_devices_changed(output);
        },
        &output->devices_listener);
}

static rdx_app_audio_output *alloc_engine(rdx_viewer_session *output_session, rdx_viewer_session *input_session,
    int is_duplex, AudioDeviceID input_device, void *context, rdx_app_audio_output_changed output_changed,
    rdx_app_audio_input_changed input_changed) {
    rdx_app_audio_output *output = calloc(1, sizeof *output);
    if (output == NULL) {
        return NULL;
    }
    mach_timebase_info_data_t timebase = {0, 0};
    if (mach_timebase_info(&timebase) != KERN_SUCCESS || timebase.numer == 0 || timebase.denom == 0) {
        free(output);
        return NULL;
    }
    output->output_session = output_session;
    output->input_session = input_session;
    output->is_duplex = is_duplex;
    output->explicit_input_device = input_device;
    output->numer = timebase.numer;
    output->denom = timebase.denom;
    output->context = context;
    output->output_changed = output_changed;
    output->input_changed = input_changed;
    atomic_init(&output->latency_us, 0);
    return output;
}

int32_t rdx_app_audio_output_start(rdx_viewer_session *session, void *context,
    rdx_app_audio_output_changed changed, rdx_app_audio_output **out) {
    if (out == NULL) {
        return RDX_APP_AUDIO_ERR_INVALID;
    }
    *out = NULL;
    if (session == NULL || changed == NULL) {
        return RDX_APP_AUDIO_ERR_INVALID;
    }
    rdx_app_audio_output *output = alloc_engine(session, NULL, 0, kAudioObjectUnknown, context, changed, NULL);
    if (output == NULL) {
        return RDX_APP_AUDIO_ERR_INVALID;
    }
    OSStatus status = open_output_only_unit(output);
    if (status == noErr) {
        status = listen_devices(output, 0);
    }
    if (status == noErr) {
        status = AudioOutputUnitStart(output->unit);
    }
    if (status != noErr) {
        tear_down(output);
        return status;
    }
    output->is_started = 1;
    *out = output;
    return RDX_APP_AUDIO_OK;
}

int32_t rdx_app_audio_duplex_start(rdx_viewer_session *output_session, rdx_viewer_session *input_session,
    uint32_t input_device_id, void *context, rdx_app_audio_output_changed output_changed,
    rdx_app_audio_input_changed input_changed, rdx_app_audio_output **out) {
    if (out == NULL) {
        return RDX_APP_AUDIO_ERR_INVALID;
    }
    *out = NULL;
    if (input_session == NULL) {
        return RDX_APP_AUDIO_ERR_INVALID;
    }
    AudioDeviceID device = input_device_id == 0 ? kAudioObjectUnknown : (AudioDeviceID)input_device_id;
    rdx_app_audio_output *output = alloc_engine(output_session, input_session, 1, device, context, output_changed,
        input_changed);
    if (output == NULL) {
        return RDX_APP_AUDIO_ERR_INVALID;
    }
    OSStatus status = open_duplex_unit(output, device);
    if (status == noErr) {
        status = listen_devices(output, 1);
    }
    if (status == noErr) {
        status = AudioOutputUnitStart(output->unit);
    }
    if (status != noErr) {
        tear_down(output);
        return status;
    }
    output->is_started = 1;
    *out = output;
    return RDX_APP_AUDIO_OK;
}

void rdx_app_audio_output_stop(rdx_app_audio_output *output) {
    if (output != NULL) {
        tear_down(output);
    }
}
