#import "audio_tap.h"
#import <AudioToolbox/AudioToolbox.h>
#import <CoreAudio/AudioHardwareTapping.h>
#import <CoreAudio/CATapDescription.h>
#import <CoreAudio/CoreAudio.h>
#import <CoreMedia/CoreMedia.h>
#import <Foundation/Foundation.h>
#import <os/log.h>
#include <stdatomic.h>
#include <unistd.h>

#if RDX_RELEASE_HOST
#error "A release host contains no Core Audio tap: build.rs leaves audio_tap.m out of it"
#endif

/* Diagnostics that say what macOS gave, never a device's name. */
static const int64_t RDX_TAP_NO_IO_MS = 2000;
static const int64_t RDX_TAP_SILENT_MS = 5000;
/* Low-latency IO buffer target: 240 frames (5 ms at 48 kHz) preferred, falling back to 480 frames
   (10 ms, matching tap_blocks.m) clamped to the aggregate device's supported range. */
static const UInt32 RDX_TAP_PREFERRED_BUFFER_FRAMES = 240;
static const UInt32 RDX_TAP_FALLBACK_BUFFER_FRAMES = 480;

static os_log_t rdx_tap_log(void) {
    static os_log_t log;
    static dispatch_once_t once;
    dispatch_once(&once, ^{ log = os_log_create("dev.panicisreal.rdx.host", "capture"); });
    return log;
}

static AudioObjectPropertyAddress rdx_tap_address(AudioObjectPropertySelector selector,
    AudioObjectPropertyScope scope) {
    return (AudioObjectPropertyAddress){selector, scope, kAudioObjectPropertyElementMain};
}

/* The IO buffer's host time in host-clock microseconds, the clock of rdx_desktop_host_time_us;
   0 when it is missing. */
static int64_t rdx_tap_host_us(const AudioTimeStamp *time) {
    if (!time || !(time->mFlags & kAudioTimeStampHostTimeValid) || time->mHostTime == 0) return 0;
    CMTime host = CMClockMakeHostTimeFromSystemUnits(time->mHostTime);
    CMTime micros = CMTimeConvertScale(host, 1000000, kCMTimeRoundingMethod_RoundTowardZero);
    return CMTIME_IS_NUMERIC(micros) && micros.epoch == 0 && micros.value > 0 ? micros.value : 0;
}

static BOOL rdx_tap_buffers_silent(const AudioBufferList *buffers) {
    for (uint32_t index = 0; index < buffers->mNumberBuffers; index++) {
        const uint8_t *bytes = buffers->mBuffers[index].mData;
        if (!bytes) continue;
        for (uint32_t offset = 0; offset < buffers->mBuffers[index].mDataByteSize; offset++)
            if (bytes[offset]) return NO;
    }
    return YES;
}

static OSStatus rdx_tap_self_object(AudioObjectID *object) {
    AudioObjectPropertyAddress address = rdx_tap_address(kAudioHardwarePropertyTranslatePIDToProcessObject,
        kAudioObjectPropertyScopeGlobal);
    pid_t pid = getpid();
    UInt32 size = sizeof(*object);
    *object = kAudioObjectUnknown;
    return AudioObjectGetPropertyData(kAudioObjectSystemObject, &address, sizeof(pid), &pid, &size, object);
}

/* The default output device's UID, and how many input streams it has. */
static uint32_t rdx_tap_output_device(NSString **uid, uint32_t *inputs, OSStatus *status) {
    AudioObjectPropertyAddress address = rdx_tap_address(kAudioHardwarePropertyDefaultOutputDevice,
        kAudioObjectPropertyScopeGlobal);
    AudioObjectID device = kAudioObjectUnknown;
    UInt32 size = sizeof(device);
    *status = AudioObjectGetPropertyData(kAudioObjectSystemObject, &address, 0, NULL, &size, &device);
    if (*status != noErr || device == kAudioObjectUnknown) return RDX_AUDIO_TAP_NO_OUTPUT_DEVICE;
    CFStringRef value = NULL;
    size = sizeof(value);
    address = rdx_tap_address(kAudioDevicePropertyDeviceUID, kAudioObjectPropertyScopeGlobal);
    *status = AudioObjectGetPropertyData(device, &address, 0, NULL, &size, &value);
    if (*status != noErr || !value) return RDX_AUDIO_TAP_NO_OUTPUT_DEVICE;
    *uid = (__bridge_transfer NSString *)value;
    address = rdx_tap_address(kAudioDevicePropertyStreams, kAudioObjectPropertyScopeInput);
    size = 0;
    *status = AudioObjectGetPropertyDataSize(device, &address, 0, NULL, &size);
    if (*status != noErr) return RDX_AUDIO_TAP_NO_OUTPUT_DEVICE;
    *inputs = size / (UInt32)sizeof(AudioStreamID);
    return RDX_AUDIO_TAP_STARTED;
}

API_AVAILABLE(macos(14.2))
@interface RDXAudioTap : NSObject {
@public
    rdx_tap_block_sink _sink;
    void *_context;
    atomic_bool _handingOn;
    atomic_bool _closing;
    /* The sound stopped after the start: an output device the tap was not or could not be
       rebuilt on. Stays set when a later change resumes it. */
    atomic_bool _interrupted;
    /* IO buffers that arrived, that held only zeros, and that the blocks refused. */
    atomic_uint_fast64_t _ioCount;
    atomic_uint_fast64_t _silentCount;
    atomic_uint_fast64_t _refusedCount;
    /* Set once the RDX_TAP_SILENT_MS startup diagnostic window completes so takeInput stops
       scanning every audio byte for silence during steady-state streaming. */
    atomic_bool _silenceWindowDone;
    /* IO queue only, except while the IO is stopped and drained (rebuild, close). */
    rdx_tap_blocks *_blocks;
    uint32_t _bytesPerFrame;
    /* Control queue only. */
    AudioStreamBasicDescription _format;
    AudioObjectID _tap;
    AudioObjectID _aggregate;
    AudioDeviceIOProcID _proc;
    uint32_t _rebuilds;
}
@property(nonatomic, strong) dispatch_queue_t control;
@property(nonatomic, strong) dispatch_queue_t io;
@property(nonatomic, copy) NSString *tapUID;
@property(nonatomic, copy) AudioObjectPropertyListenerBlock outputListener;
@property(nonatomic, copy) AudioObjectPropertyListenerBlock formatListener;
/* On the aggregate device while it exists. */
@property(nonatomic, copy) AudioObjectPropertyListenerBlock rateListener;
@end

static BOOL rdx_tap_same_format(const AudioStreamBasicDescription *left, const AudioStreamBasicDescription *right) {
    return left->mSampleRate == right->mSampleRate && left->mFormatID == right->mFormatID &&
        left->mFormatFlags == right->mFormatFlags && left->mBytesPerPacket == right->mBytesPerPacket &&
        left->mFramesPerPacket == right->mFramesPerPacket && left->mBytesPerFrame == right->mBytesPerFrame &&
        left->mChannelsPerFrame == right->mChannelsPerFrame && left->mBitsPerChannel == right->mBitsPerChannel;
}

API_AVAILABLE(macos(14.2))
static void rdx_tap_hand(void *context, const int16_t *samples, size_t sample_count, int64_t timestamp_us) {
    RDXAudioTap *tap = (__bridge RDXAudioTap *)context;
    /* The blocks keep their stamps rising across a new run and a new format, so across a new
       device too (tap_blocks.h). */
    if (atomic_load(&tap->_handingOn) && !atomic_load(&tap->_closing))
        tap->_sink(tap->_context, samples, sample_count, timestamp_us);
}

@implementation RDXAudioTap
- (instancetype)init {
    self = [super init];
    if (self) {
        atomic_init(&_handingOn, false);
        atomic_init(&_closing, false);
        atomic_init(&_interrupted, false);
        atomic_init(&_ioCount, 0);
        atomic_init(&_silentCount, 0);
        atomic_init(&_refusedCount, 0);
        atomic_init(&_silenceWindowDone, false);
        _tap = kAudioObjectUnknown;
        _aggregate = kAudioObjectUnknown;
        _control = dispatch_queue_create("rdx.audio.tap.control", DISPATCH_QUEUE_SERIAL);
        /* Sound is on the capture-to-playout path, so it runs at the frames' QoS. */
        _io = dispatch_queue_create("rdx.audio.tap.io",
            dispatch_queue_attr_make_with_qos_class(DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INTERACTIVE, 0));
    }
    return self;
}

/* Why the blocks did not take an IO buffer, or NULL when they did. */
- (const char *)pushInput:(const AudioBufferList *)input time:(const AudioTimeStamp *)time {
    int64_t host_us = rdx_tap_host_us(time);
    if (host_us <= 0) return "no_host_time";
    if (!(time->mFlags & kAudioTimeStampSampleTimeValid)) return "no_sample_time";
    uint32_t frames = input->mNumberBuffers > 0 && _bytesPerFrame ?
        input->mBuffers[0].mDataByteSize / _bytesPerFrame : 0;
    switch (rdx_tap_blocks_push(_blocks, input, frames, host_us, time->mSampleTime, rdx_tap_hand,
        (__bridge void *)self)) {
    case RDX_TAP_BLOCKS_OK: return NULL;
    case RDX_TAP_BLOCKS_INVALID: return "invalid";
    default: return "converter";
    }
}

/* One IO buffer of the aggregate device, on the IO queue. A buffer the blocks cannot take is
   dropped and starts their run over: sound goes on with the next buffer, and the session never
   ends for it. The first refusal says why (`tap_refused`). */
- (void)takeInput:(const AudioBufferList *)input time:(const AudioTimeStamp *)time {
    if (atomic_load(&_closing) || !input || !_blocks) return;
    uint64_t io = atomic_fetch_add(&_ioCount, 1) + 1;
    if (!atomic_load_explicit(&_silenceWindowDone, memory_order_relaxed) &&
        input->mNumberBuffers > 0 && rdx_tap_buffers_silent(input))
        atomic_fetch_add(&_silentCount, 1);
    const char *refusal = [self pushInput:input time:time];
    if (!refusal) return;
    rdx_tap_blocks_restart(_blocks);
    if (atomic_fetch_add(&_refusedCount, 1) == 0)
        os_log(rdx_tap_log(), "audio_capture tap_refused reason=%{public}s io=%llu", refusal, (unsigned long long)io);
}

- (uint32_t)createTap:(OSStatus *)status {
    AudioObjectID selfObject = kAudioObjectUnknown;
    *status = rdx_tap_self_object(&selfObject);
    if (*status != noErr || selfObject == kAudioObjectUnknown) return RDX_AUDIO_TAP_SELF_UNKNOWN;
    CATapDescription *description =
        [[CATapDescription alloc] initStereoGlobalTapButExcludeProcesses:@[@(selfObject)]];
    description.name = @"RDX system sound";
    description.privateTap = YES;
    description.muteBehavior = CATapUnmuted;
    AudioObjectID tap = kAudioObjectUnknown;
    *status = AudioHardwareCreateProcessTap(description, &tap);
    if (*status != noErr || tap == kAudioObjectUnknown) return RDX_AUDIO_TAP_CREATE;
    _tap = tap;
    self.tapUID = description.UUID.UUIDString;
    return RDX_AUDIO_TAP_STARTED;
}

/* The tap's format now. */
- (uint32_t)readFormat:(AudioStreamBasicDescription *)format status:(OSStatus *)status {
    *format = (AudioStreamBasicDescription){0};
    UInt32 size = sizeof(*format);
    AudioObjectPropertyAddress address = rdx_tap_address(kAudioTapPropertyFormat, kAudioObjectPropertyScopeGlobal);
    *status = AudioObjectGetPropertyData(_tap, &address, 0, NULL, &size, format);
    return *status == noErr ? RDX_AUDIO_TAP_STARTED : RDX_AUDIO_TAP_FORMAT;
}

/* The blocks cut `format` from here on. While the IO is stopped. */
- (void)takeFormat:(const AudioStreamBasicDescription *)format {
    _format = *format;
    _bytesPerFrame = format->mBytesPerFrame;
}

/* Best-effort low-latency IO buffer frame size (240 frames / 5 ms preferred, else 480 frames /
   10 ms, clamped to the aggregate device's supported range) before starting IO. */
static void rdx_tap_configure_buffer_size(AudioObjectID aggregate) {
    UInt32 desired = RDX_TAP_PREFERRED_BUFFER_FRAMES;
    AudioObjectPropertyAddress rangeAddr = rdx_tap_address(kAudioDevicePropertyBufferFrameSizeRange,
        kAudioObjectPropertyScopeGlobal);
    AudioValueRange range = {0, 0};
    UInt32 rangeSize = sizeof(range);
    if (AudioObjectGetPropertyData(aggregate, &rangeAddr, 0, NULL, &rangeSize, &range) == noErr &&
        range.mMinimum > 0 && range.mMaximum >= range.mMinimum) {
        if ((double)desired < range.mMinimum) {
            desired = (double)RDX_TAP_FALLBACK_BUFFER_FRAMES >= range.mMinimum
                ? RDX_TAP_FALLBACK_BUFFER_FRAMES
                : (UInt32)range.mMinimum;
        }
        if ((double)desired > range.mMaximum) desired = (UInt32)range.mMaximum;
    }
    AudioObjectPropertyAddress sizeAddr = rdx_tap_address(kAudioDevicePropertyBufferFrameSize,
        kAudioObjectPropertyScopeGlobal);
    (void)AudioObjectSetPropertyData(aggregate, &sizeAddr, 0, NULL, sizeof(desired), &desired);
}

/* The aggregate device that holds the tap, and its IO. Output-only devices clock the aggregate
   as its main sub-device; combo devices with input streams (built-in audio, USB interfaces,
   headsets, Bluetooth) use a tap-only private aggregate so their microphone input stream is
   never opened. */
- (uint32_t)openDevice:(OSStatus *)status {
    NSString *outputUID = nil;
    uint32_t inputs = 0;
    uint32_t result = rdx_tap_output_device(&outputUID, &inputs, status);
    if (result != RDX_AUDIO_TAP_STARTED) return result;
    NSMutableDictionary *description = [@{
        @kAudioAggregateDeviceNameKey: @"RDX system sound",
        @kAudioAggregateDeviceUIDKey: NSUUID.UUID.UUIDString,
        @kAudioAggregateDeviceIsPrivateKey: @YES,
        @kAudioAggregateDeviceIsStackedKey: @NO,
        @kAudioAggregateDeviceTapAutoStartKey: @YES,
        @kAudioAggregateDeviceTapListKey: @[@{
            @kAudioSubTapDriftCompensationKey: @YES,
            @kAudioSubTapUIDKey: self.tapUID,
        }],
    } mutableCopy];
    if (!inputs) {
        description[@kAudioAggregateDeviceMainSubDeviceKey] = outputUID;
        description[@kAudioAggregateDeviceSubDeviceListKey] = @[@{@kAudioSubDeviceUIDKey: outputUID}];
    }
    AudioObjectID aggregate = kAudioObjectUnknown;
    *status = AudioHardwareCreateAggregateDevice((__bridge CFDictionaryRef)description, &aggregate);
    if (*status != noErr || aggregate == kAudioObjectUnknown) return RDX_AUDIO_TAP_AGGREGATE;
    _aggregate = aggregate;
    rdx_tap_configure_buffer_size(aggregate);
    [self watchRate];
    __weak RDXAudioTap *owner = self;
    AudioDeviceIOProcID proc = NULL;
    *status = AudioDeviceCreateIOProcIDWithBlock(&proc, aggregate, self.io,
        ^(const AudioTimeStamp *now, const AudioBufferList *input, const AudioTimeStamp *inputTime,
            AudioBufferList *output, const AudioTimeStamp *outputTime) {
            (void)now;
            (void)output;
            (void)outputTime;
            [owner takeInput:input time:inputTime];
        });
    if (*status != noErr || !proc) {
        [self closeDevice];
        return RDX_AUDIO_TAP_IO;
    }
    _proc = proc;
    *status = AudioDeviceStart(aggregate, proc);
    if (*status != noErr) {
        [self closeDevice];
        return RDX_AUDIO_TAP_IO;
    }
    return RDX_AUDIO_TAP_STARTED;
}

/* Stops the IO, waits for every buffer already queued, and removes the aggregate device. */
- (void)closeDevice {
    if (_proc) {
        AudioDeviceStop(_aggregate, _proc);
        AudioDeviceDestroyIOProcID(_aggregate, _proc);
        _proc = NULL;
    }
    dispatch_sync(self.io, ^{});
    [self unwatchRate];
    if (_aggregate != kAudioObjectUnknown) {
        AudioHardwareDestroyAggregateDevice(_aggregate);
        _aggregate = kAudioObjectUnknown;
    }
}

- (void)closeTap {
    [self closeDevice];
    if (_tap != kAudioObjectUnknown) {
        AudioHardwareDestroyProcessTap(_tap);
        _tap = kAudioObjectUnknown;
    }
    rdx_tap_blocks_destroy(_blocks);
    _blocks = NULL;
}

/* A new default output device, or a new format of the tap (a new rate on the same device):
   the aggregate device is made again for the default output device, and the blocks take
   the tap's format as it is now. On the control queue. */
- (void)followOutput {
    if (atomic_load(&_closing)) return;
    [self closeDevice];
    OSStatus status = 0;
    AudioStreamBasicDescription format;
    uint32_t result = [self readFormat:&format status:&status];
    if (result == RDX_AUDIO_TAP_STARTED && rdx_tap_blocks_set_format(_blocks, &format) != RDX_TAP_BLOCKS_OK)
        result = RDX_AUDIO_TAP_FORMAT;
    if (result == RDX_AUDIO_TAP_STARTED) {
        [self takeFormat:&format];
        result = [self openDevice:&status];
    }
    _rebuilds++;
    if (result == RDX_AUDIO_TAP_STARTED) {
        os_log(rdx_tap_log(), "audio_capture tap_rebuilt");
        return;
    }
    atomic_store(&_interrupted, true);
    os_log(rdx_tap_log(), "audio_capture tap_failed step=%{public}s status=%d", rdx_audio_tap_reason(result),
        (int)status);
}

/* Core Audio said the tap's format changed: the device is made again only when the format is
   not the one the blocks cut, or cannot be read. On the control queue. */
- (void)followFormat {
    if (atomic_load(&_closing)) return;
    OSStatus status = 0;
    AudioStreamBasicDescription format;
    if ([self readFormat:&format status:&status] == RDX_AUDIO_TAP_STARTED && rdx_tap_same_format(&format, &_format))
        return;
    [self followOutput];
}

/* Follows the default output device and the tap's format, on the control queue. */
- (void)watchOutput {
    AudioObjectPropertyAddress output = rdx_tap_address(kAudioHardwarePropertyDefaultOutputDevice,
        kAudioObjectPropertyScopeGlobal);
    AudioObjectPropertyAddress format = rdx_tap_address(kAudioTapPropertyFormat, kAudioObjectPropertyScopeGlobal);
    /* Weak: a change queued before the listener was removed may still run after close. */
    __weak RDXAudioTap *owner = self;
    self.outputListener = ^(UInt32 count, const AudioObjectPropertyAddress *addresses) {
        (void)count;
        (void)addresses;
        [owner followOutput];
    };
    self.formatListener = ^(UInt32 count, const AudioObjectPropertyAddress *addresses) {
        (void)count;
        (void)addresses;
        [owner followFormat];
    };
    OSStatus status = AudioObjectAddPropertyListenerBlock(kAudioObjectSystemObject, &output, self.control,
        self.outputListener);
    if (status != noErr) {
        self.outputListener = nil;
        os_log(rdx_tap_log(), "audio_capture tap_failed step=output_watch status=%d", (int)status);
    }
    status = AudioObjectAddPropertyListenerBlock(_tap, &format, self.control, self.formatListener);
    if (status != noErr) {
        self.formatListener = nil;
        os_log(rdx_tap_log(), "audio_capture tap_failed step=format_watch status=%d", (int)status);
    }
}

/* The aggregate device's rate, in case Core Audio changes it in place without saying the tap's
   format changed: followed as a change of format, which does nothing when the format did not. */
- (void)watchRate {
    AudioObjectPropertyAddress rate = rdx_tap_address(kAudioDevicePropertyNominalSampleRate,
        kAudioObjectPropertyScopeGlobal);
    __weak RDXAudioTap *owner = self;
    self.rateListener = ^(UInt32 count, const AudioObjectPropertyAddress *addresses) {
        (void)count;
        (void)addresses;
        [owner followFormat];
    };
    OSStatus status = AudioObjectAddPropertyListenerBlock(_aggregate, &rate, self.control, self.rateListener);
    if (status != noErr) {
        self.rateListener = nil;
        os_log(rdx_tap_log(), "audio_capture tap_failed step=rate_watch status=%d", (int)status);
    }
}

/* Before the aggregate device is destroyed. */
- (void)unwatchRate {
    if (!self.rateListener) return;
    AudioObjectPropertyAddress rate = rdx_tap_address(kAudioDevicePropertyNominalSampleRate,
        kAudioObjectPropertyScopeGlobal);
    AudioObjectRemovePropertyListenerBlock(_aggregate, &rate, self.control, self.rateListener);
    self.rateListener = nil;
}

/* Before the tap is destroyed. */
- (void)unwatchOutput {
    if (self.outputListener) {
        AudioObjectPropertyAddress output = rdx_tap_address(kAudioHardwarePropertyDefaultOutputDevice,
            kAudioObjectPropertyScopeGlobal);
        AudioObjectRemovePropertyListenerBlock(kAudioObjectSystemObject, &output, self.control, self.outputListener);
        self.outputListener = nil;
    }
    if (self.formatListener) {
        AudioObjectPropertyAddress format = rdx_tap_address(kAudioTapPropertyFormat, kAudioObjectPropertyScopeGlobal);
        AudioObjectRemovePropertyListenerBlock(_tap, &format, self.control, self.formatListener);
        self.formatListener = nil;
    }
}

/* What the tap saw so far says whether macOS gives it sound: none at all, or only zeros, which
   is also what a refused permission is believed to give; and whether the blocks took any. */
- (void)reportLater {
    __weak RDXAudioTap *weakSelf = self;
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, RDX_TAP_NO_IO_MS * NSEC_PER_MSEC), self.control, ^{
        RDXAudioTap *tap = weakSelf;
        if (tap && !atomic_load(&tap->_closing) && atomic_load(&tap->_ioCount) == 0)
            os_log(rdx_tap_log(), "audio_capture tap_no_io ms=%lld", (long long)RDX_TAP_NO_IO_MS);
    });
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, RDX_TAP_SILENT_MS * NSEC_PER_MSEC), self.control, ^{
        RDXAudioTap *tap = weakSelf;
        if (!tap || atomic_load(&tap->_closing)) return;
        uint64_t io = atomic_load(&tap->_ioCount);
        uint64_t silent = atomic_load(&tap->_silentCount);
        uint64_t refused = atomic_load(&tap->_refusedCount);
        atomic_store_explicit(&tap->_silenceWindowDone, true, memory_order_relaxed);
        if (io > 0 && silent == io)
            os_log(rdx_tap_log(), "audio_capture tap_silent ms=%lld io=%llu", (long long)RDX_TAP_SILENT_MS,
                (unsigned long long)io);
        if (io > 0 && refused == io)
            os_log(rdx_tap_log(), "audio_capture tap_refused_all ms=%lld io=%llu", (long long)RDX_TAP_SILENT_MS,
                (unsigned long long)io);
    });
}

- (uint32_t)start:(OSStatus *)status {
    __block uint32_t result = RDX_AUDIO_TAP_STARTED;
    dispatch_sync(self.control, ^{
        result = [self createTap:status];
        AudioStreamBasicDescription format;
        if (result == RDX_AUDIO_TAP_STARTED) result = [self readFormat:&format status:status];
        if (result == RDX_AUDIO_TAP_STARTED) {
            self->_blocks = rdx_tap_blocks_create(&format);
            if (!self->_blocks) result = RDX_AUDIO_TAP_FORMAT;
        }
        if (result == RDX_AUDIO_TAP_STARTED) {
            [self takeFormat:&format];
            result = [self openDevice:status];
        }
        if (result != RDX_AUDIO_TAP_STARTED) {
            [self closeTap];
            return;
        }
        [self watchOutput];
        /* A change between reading the format and adding the listeners, the one making the
           aggregate device may cause among them, is followed once they are in place. */
        __weak RDXAudioTap *owner = self;
        dispatch_async(self.control, ^{ [owner followFormat]; });
        [self reportLater];
    });
    return result;
}

- (void)closeThen:(rdx_audio_tap_closed)done {
    atomic_store(&_closing, true);
    dispatch_async(self.control, ^{
        [self unwatchOutput];
        [self closeTap];
        os_log(rdx_tap_log(), "audio_capture tap_end io=%llu silent=%llu refused=%llu rebuilds=%u",
            (unsigned long long)atomic_load(&self->_ioCount), (unsigned long long)atomic_load(&self->_silentCount),
            (unsigned long long)atomic_load(&self->_refusedCount), self->_rebuilds);
        /* Every rebuild queued before the close has run; none runs after it. */
        if (done) done(atomic_load(&self->_interrupted) ? 1 : 0);
    });
}
@end

static BOOL rdx_tap_usage_described(void) {
    id value = [NSBundle.mainBundle objectForInfoDictionaryKey:@"NSAudioCaptureUsageDescription"];
    return [value isKindOfClass:NSString.class] && [(NSString *)value length] > 0;
}

uint32_t rdx_audio_tap_start(rdx_tap_block_sink sink, void *context, rdx_audio_tap **tap, int32_t *status) {
    if (!tap || !status) return RDX_AUDIO_TAP_CREATE;
    *tap = NULL;
    *status = 0;
    if (!sink) return RDX_AUDIO_TAP_CREATE;
    if (@available(macOS 14.2, *)) {
        if (!rdx_tap_usage_described()) return RDX_AUDIO_TAP_NO_USAGE_DESCRIPTION;
        RDXAudioTap *object = [[RDXAudioTap alloc] init];
        object->_sink = sink;
        object->_context = context;
        OSStatus started = 0;
        uint32_t result = [object start:&started];
        *status = (int32_t)started;
        if (result == RDX_AUDIO_TAP_STARTED) *tap = (__bridge_retained void *)object;
        return result;
    }
    return RDX_AUDIO_TAP_UNSUPPORTED_OS;
}

void rdx_audio_tap_hand_on(rdx_audio_tap *tap) {
    if (!tap) return;
    if (@available(macOS 14.2, *)) {
        RDXAudioTap *object = (__bridge RDXAudioTap *)(void *)tap;
        atomic_store(&object->_handingOn, true);
    }
}

void rdx_audio_tap_close(rdx_audio_tap *tap, rdx_audio_tap_closed done) {
    if (!tap) {
        if (done) done(0);
        return;
    }
    if (@available(macOS 14.2, *)) {
        RDXAudioTap *object = (__bridge_transfer RDXAudioTap *)(void *)tap;
        [object closeThen:done];
    } else if (done) {
        done(0);
    }
}

const char *rdx_audio_tap_reason(uint32_t result) {
    switch (result) {
    case RDX_AUDIO_TAP_STARTED: return "started";
    case RDX_AUDIO_TAP_UNSUPPORTED_OS: return "unsupported_os";
    case RDX_AUDIO_TAP_NO_USAGE_DESCRIPTION: return "no_usage_description";
    case RDX_AUDIO_TAP_SELF_UNKNOWN: return "self_unknown";
    case RDX_AUDIO_TAP_CREATE: return "tap_create";
    case RDX_AUDIO_TAP_FORMAT: return "tap_format";
    case RDX_AUDIO_TAP_NO_OUTPUT_DEVICE: return "no_output_device";
    case RDX_AUDIO_TAP_OUTPUT_HAS_INPUT: return "output_has_input";
    case RDX_AUDIO_TAP_AGGREGATE: return "aggregate";
    case RDX_AUDIO_TAP_IO: return "io";
    case RDX_AUDIO_TAP_TIMEOUT: return "tap_timeout";
    default: return "unknown";
    }
}
