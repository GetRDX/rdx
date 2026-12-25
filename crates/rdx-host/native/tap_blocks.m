#import "tap_blocks.h"
#include <AudioToolbox/AudioToolbox.h>
#include <math.h>
#include <stdbool.h>
#include <stdlib.h>
#include <string.h>

enum {
    RDX_TAP_BLOCK_FRAMES = 480,
    /* IO buffers whose first frames are remembered with their host times: the converter's
       output lags its input by far less than this many buffers. */
    RDX_TAP_ANCHORS = 16,
    RDX_TAP_OUT_FRAMES = 2048,
};
static const double RDX_TAP_OUTPUT_RATE = 48000.0;
/* The input callback's answer once it gave its one buffer: no more input for this call. */
static const OSStatus RDX_TAP_NO_MORE_INPUT = 0x7264786d;

typedef struct {
    uint64_t first;
    int64_t host_us;
} rdx_tap_anchor;

struct rdx_tap_blocks {
    AudioStreamBasicDescription format;
    bool planar;
    AudioConverterRef converter;
    bool running;
    double next_sample_time;
    /* Frames fed and frames produced in the current run. */
    uint64_t input_frames;
    uint64_t output_frames;
    rdx_tap_anchor anchors[RDX_TAP_ANCHORS];
    uint32_t anchor_count;
    uint32_t anchor_next;
    int16_t block[RDX_TAP_BLOCK_FRAMES * 2];
    uint32_t block_frames;
    uint64_t block_first;
    int64_t last_us;
    int16_t out[RDX_TAP_OUT_FRAMES * 2];
};

typedef struct {
    const AudioBufferList *buffers;
    uint32_t frames;
    uint32_t bytes_per_frame;
    bool given;
} rdx_tap_input;

static bool rdx_tap_format_taken(const AudioStreamBasicDescription *format, bool *planar) {
    if (!format || format->mFormatID != kAudioFormatLinearPCM || format->mChannelsPerFrame != 2 ||
        format->mFramesPerPacket != 1 || !isfinite(format->mSampleRate) ||
        format->mSampleRate < 8000 || format->mSampleRate > 384000 ||
        !(format->mFormatFlags & kAudioFormatFlagIsPacked)) return false;
    uint32_t bits = format->mBitsPerChannel;
    if (bits != 16 && bits != 24 && bits != 32) return false;
    *planar = (format->mFormatFlags & kAudioFormatFlagIsNonInterleaved) != 0;
    uint32_t bytes = bits / 8 * (*planar ? 1u : 2u);
    return format->mBytesPerFrame == bytes && format->mBytesPerPacket == bytes;
}

/* A converter from a taken format to 48 kHz stereo PCM16, or NULL. */
static AudioConverterRef rdx_tap_converter_for(const AudioStreamBasicDescription *format) {
    AudioStreamBasicDescription output = {
        .mSampleRate = RDX_TAP_OUTPUT_RATE, .mFormatID = kAudioFormatLinearPCM,
        .mFormatFlags = kAudioFormatFlagIsSignedInteger | kAudioFormatFlagIsPacked,
        .mBytesPerPacket = 4, .mFramesPerPacket = 1, .mBytesPerFrame = 4,
        .mChannelsPerFrame = 2, .mBitsPerChannel = 16,
    };
    AudioConverterRef converter = NULL;
    if (AudioConverterNew(format, &output, &converter) != noErr) return NULL;
    /* Zero latency alignment when resampling: the converter takes the frames before a run as
       silence, so its output frame n lies at input time n / 48000 s of the run (tap_blocks.h).
       A converter of the sample format alone delays nothing and has neither property. */
    UInt32 prime = kConverterPrimeMethod_Normal;
    UInt32 quality = kAudioConverterQuality_High;
    if (format->mSampleRate != RDX_TAP_OUTPUT_RATE &&
        (AudioConverterSetProperty(converter, kAudioConverterPrimeMethod, sizeof(prime), &prime) != noErr ||
         AudioConverterSetProperty(converter, kAudioConverterSampleRateConverterQuality,
             sizeof(quality), &quality) != noErr)) {
        AudioConverterDispose(converter);
        return NULL;
    }
    return converter;
}

rdx_tap_blocks *rdx_tap_blocks_create(const AudioStreamBasicDescription *format) {
    bool planar = false;
    if (!rdx_tap_format_taken(format, &planar)) return NULL;
    rdx_tap_blocks *blocks = calloc(1, sizeof(*blocks));
    if (!blocks) return NULL;
    blocks->format = *format;
    blocks->planar = planar;
    blocks->converter = rdx_tap_converter_for(format);
    if (!blocks->converter) {
        free(blocks);
        return NULL;
    }
    return blocks;
}

void rdx_tap_blocks_destroy(rdx_tap_blocks *blocks) {
    if (!blocks) return;
    if (blocks->converter) AudioConverterDispose(blocks->converter);
    free(blocks);
}

void rdx_tap_blocks_restart(rdx_tap_blocks *blocks) {
    if (blocks) blocks->running = false;
}

uint32_t rdx_tap_blocks_set_format(rdx_tap_blocks *blocks, const AudioStreamBasicDescription *format) {
    bool planar = false;
    if (!blocks || !rdx_tap_format_taken(format, &planar)) return RDX_TAP_BLOCKS_INVALID;
    AudioConverterRef converter = rdx_tap_converter_for(format);
    if (!converter) return RDX_TAP_BLOCKS_FAILED;
    AudioConverterDispose(blocks->converter);
    blocks->converter = converter;
    blocks->format = *format;
    blocks->planar = planar;
    /* last_us stays: the new run's stamps go on from the old run's. */
    blocks->running = false;
    return RDX_TAP_BLOCKS_OK;
}

static bool rdx_tap_buffers_hold(const rdx_tap_blocks *blocks, const AudioBufferList *buffers,
    uint32_t frames) {
    uint32_t count = blocks->planar ? 2u : 1u;
    if (!buffers || buffers->mNumberBuffers != count) return false;
    size_t needed = (size_t)frames * blocks->format.mBytesPerFrame;
    for (uint32_t index = 0; index < count; index++) {
        const AudioBuffer *buffer = &buffers->mBuffers[index];
        if (!buffer->mData || buffer->mDataByteSize < needed ||
            buffer->mNumberChannels != (blocks->planar ? 1u : 2u)) return false;
    }
    return true;
}

static void rdx_tap_start_run(rdx_tap_blocks *blocks) {
    AudioConverterReset(blocks->converter);
    blocks->input_frames = 0;
    blocks->output_frames = 0;
    blocks->anchor_count = 0;
    blocks->anchor_next = 0;
    blocks->block_frames = 0;
    blocks->running = true;
}

static void rdx_tap_anchor_at(rdx_tap_blocks *blocks, int64_t host_us) {
    blocks->anchors[blocks->anchor_next] = (rdx_tap_anchor){blocks->input_frames, host_us};
    blocks->anchor_next = (blocks->anchor_next + 1) % RDX_TAP_ANCHORS;
    if (blocks->anchor_count < RDX_TAP_ANCHORS) blocks->anchor_count++;
}

/* The host time of output frame `output` of the run, from the IO buffer that held its input. */
static int64_t rdx_tap_time_of(const rdx_tap_blocks *blocks, uint64_t output) {
    double rate = blocks->format.mSampleRate;
    double position = (double)output * rate / RDX_TAP_OUTPUT_RATE;
    const rdx_tap_anchor *best = NULL, *oldest = NULL;
    for (uint32_t index = 0; index < blocks->anchor_count; index++) {
        const rdx_tap_anchor *anchor = &blocks->anchors[index];
        if (!oldest || anchor->first < oldest->first) oldest = anchor;
        if ((double)anchor->first <= position && (!best || anchor->first > best->first)) best = anchor;
    }
    if (!best) best = oldest;
    return best->host_us + (int64_t)llround((position - (double)best->first) * 1e6 / rate);
}

static void rdx_tap_take(rdx_tap_blocks *blocks, uint32_t frames, rdx_tap_block_sink sink, void *context) {
    for (uint32_t frame = 0; frame < frames; frame++) {
        if (blocks->block_frames == 0) blocks->block_first = blocks->output_frames;
        memcpy(&blocks->block[blocks->block_frames * 2], &blocks->out[frame * 2], 2 * sizeof(int16_t));
        blocks->output_frames++;
        if (++blocks->block_frames < RDX_TAP_BLOCK_FRAMES) continue;
        blocks->block_frames = 0;
        int64_t timestamp = rdx_tap_time_of(blocks, blocks->block_first);
        if (timestamp <= blocks->last_us) continue;
        blocks->last_us = timestamp;
        sink(context, blocks->block, RDX_TAP_BLOCK_FRAMES * 2, timestamp);
    }
}

static OSStatus rdx_tap_supply(AudioConverterRef converter, UInt32 *packets, AudioBufferList *data,
    AudioStreamPacketDescription **descriptions, void *info) {
    (void)converter;
    rdx_tap_input *input = info;
    if (descriptions) *descriptions = NULL;
    if (input->given || data->mNumberBuffers != input->buffers->mNumberBuffers) {
        *packets = 0;
        return RDX_TAP_NO_MORE_INPUT;
    }
    for (uint32_t index = 0; index < data->mNumberBuffers; index++) {
        const AudioBuffer *buffer = &input->buffers->mBuffers[index];
        data->mBuffers[index].mData = buffer->mData;
        data->mBuffers[index].mDataByteSize = input->frames * input->bytes_per_frame;
        data->mBuffers[index].mNumberChannels = buffer->mNumberChannels;
    }
    *packets = input->frames;
    input->given = true;
    return noErr;
}

uint32_t rdx_tap_blocks_push(rdx_tap_blocks *blocks, const AudioBufferList *buffers,
    uint32_t frames, int64_t host_us, double sample_time, rdx_tap_block_sink sink, void *context) {
    if (!blocks || !sink || host_us <= 0 || !isfinite(sample_time) ||
        !rdx_tap_buffers_hold(blocks, buffers, frames)) return RDX_TAP_BLOCKS_INVALID;
    if (frames == 0) return RDX_TAP_BLOCKS_OK;
    if (!blocks->running || fabs(sample_time - blocks->next_sample_time) > 0.5)
        rdx_tap_start_run(blocks);
    rdx_tap_anchor_at(blocks, host_us);
    blocks->input_frames += frames;
    blocks->next_sample_time = sample_time + frames;
    rdx_tap_input input = {buffers, frames, blocks->format.mBytesPerFrame, false};
    /* Until the converter asked for input once more: it may hold the buffer until then, and
       the buffer is the caller's only until return. */
    for (;;) {
        UInt32 produced = RDX_TAP_OUT_FRAMES;
        AudioBufferList output = {1, {{2, (UInt32)sizeof(blocks->out), blocks->out}}};
        OSStatus status = AudioConverterFillComplexBuffer(blocks->converter, rdx_tap_supply, &input,
            &produced, &output, NULL);
        if (status != noErr && status != RDX_TAP_NO_MORE_INPUT) {
            blocks->running = false;
            return RDX_TAP_BLOCKS_FAILED;
        }
        rdx_tap_take(blocks, produced, sink, context);
        if (status == RDX_TAP_NO_MORE_INPUT) return RDX_TAP_BLOCKS_OK;
        if (produced == 0) {
            blocks->running = false;
            return RDX_TAP_BLOCKS_FAILED;
        }
    }
}
