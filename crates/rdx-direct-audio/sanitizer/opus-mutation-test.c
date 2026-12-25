// libopus under AddressSanitizer and UBSan, fed what a host could put in AUDIO bodies (the release review's M2;
// docs/direct.md §22.1): every build of the RDX app decodes a host's frames with this C library. At least 100 000
// frames: real 10 ms frames as the host's encoder makes them (CELT at both of Direct audio's points) and as a voice
// encoder makes them (SILK and hybrid), mutated, and random bytes behind every table-of-contents byte. Each goes
// through the decoder the way `rdx_direct_audio::Decoder` calls it (the duration checked first, then a 10 ms decode),
// and through a decode of any duration, with concealment and resets between. Built against the libopus sources that
// `opusic-sys` bundles, with the hardening Direct audio's build has, by sanitizer/test-opus.mjs.
#include <math.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "opus.h"

enum {
  kRate = 48000,
  kChannels = 2,
  kFrame = 480,           // 10 ms at 48 kHz, FRAME_LEN
  kMaxFrame = 5760,       // 120 ms, the longest a packet holds
  kMaxPacket = 400,       // PRIMARY_MAX_LEN
  kRealFrames = 96,
  kRequiredCases = 100000,
};

static uint64_t state = 0x9e3779b97f4a7c15ULL;
static uint64_t Next(void) {
  state ^= state >> 12;
  state ^= state << 25;
  state ^= state >> 27;
  return state * 0x2545f4914f6cdd1dULL;
}
static size_t Below(size_t bound) { return (size_t)(Next() % bound); }

static int failures = 0;
#define CHECK(condition)                                                                 \
  do {                                                                                   \
    if (!(condition)) {                                                                  \
      fprintf(stderr, "%s:%d: CHECK failed: %s\n", __FILE__, __LINE__, #condition);     \
      ++failures;                                                                        \
    }                                                                                    \
  } while (0)

typedef struct {
  unsigned char bytes[kMaxPacket];
  int length;
} Packet;

// 10 ms frames of noise over a tone, from an encoder set as `application` at `bitrate`; Direct audio's host encodes
// with RESTRICTED_LOWDELAY at 128 and 64 kb/s, constant rate, complexity 9, music, full band.
static int EncodeReal(Packet* out, int count, int application, opus_int32 bitrate) {
  int error = 0;
  OpusEncoder* encoder = opus_encoder_create(kRate, kChannels, application, &error);
  if (error != OPUS_OK || !encoder) return 0;
  opus_encoder_ctl(encoder, OPUS_SET_BITRATE(bitrate));
  opus_encoder_ctl(encoder, OPUS_SET_VBR(0));
  opus_encoder_ctl(encoder, OPUS_SET_COMPLEXITY(9));
  if (application == OPUS_APPLICATION_RESTRICTED_LOWDELAY) {
    opus_encoder_ctl(encoder, OPUS_SET_SIGNAL(OPUS_SIGNAL_MUSIC));
    opus_encoder_ctl(encoder, OPUS_SET_BANDWIDTH(OPUS_BANDWIDTH_FULLBAND));
  }
  opus_int16 pcm[kFrame * kChannels];
  int made = 0;
  for (int index = 0; index < count; ++index) {
    for (int at = 0; at < kFrame * kChannels; ++at) {
      const double tone = sin((double)(at + index * kFrame * kChannels) * 0.05) * 6000.0;
      pcm[at] = (opus_int16)(tone / 2 + (double)(int16_t)Next() / 8);
    }
    const int length = opus_encode(encoder, pcm, kFrame, out[made].bytes, kMaxPacket);
    if (length > 0) out[made++].length = length;
  }
  opus_encoder_destroy(encoder);
  return made;
}

static float pcm[kMaxFrame * kChannels];

// One frame through the decoder as Direct audio's viewer calls it, then through a decode of any duration.
static void Exercise(OpusDecoder* decoder, const unsigned char* bytes, int length) {
  const int samples = opus_packet_get_nb_samples(bytes, length, kRate);
  if (samples == kFrame) {
    const int decoded = opus_decode_float(decoder, bytes, length, pcm, kFrame, 0);
    if (decoded == kFrame)
      for (int at = 0; at < kFrame * kChannels; ++at) CHECK(isfinite(pcm[at]));
  }
  const int decoded = opus_decode_float(decoder, bytes, length, pcm, kMaxFrame, 0);
  CHECK(decoded <= kMaxFrame);
  for (int at = 0; decoded > 0 && at < decoded * kChannels; ++at) CHECK(isfinite(pcm[at]));
  switch (Below(64)) {
    case 0: CHECK(opus_decode_float(decoder, NULL, 0, pcm, kFrame, 0) == kFrame); break;  // a lost frame, concealed
    case 1: CHECK(opus_decoder_ctl(decoder, OPUS_RESET_STATE) == OPUS_OK); break;           // RESET, and unmute
    default: break;
  }
}

// An exactly sized heap copy, so AddressSanitizer sees any read past the end. A frame is never empty: the AUDIO body
// refuses an empty primary, and an empty redundant frame is no frame.
static void ExerciseExact(OpusDecoder* decoder, const unsigned char* bytes, int length) {
  if (length <= 0) return;
  unsigned char* exact = malloc((size_t)length);
  memcpy(exact, bytes, (size_t)length);
  Exercise(decoder, exact, length);
  free(exact);
}

static int Mutate(unsigned char* bytes, int length) {
  const int edits = 1 + (int)Below(8);
  for (int edit = 0; edit < edits; ++edit) {
    if (length <= 1) {
      bytes[length++] = (unsigned char)Next();
      continue;
    }
    const int at = (int)Below((size_t)length);
    switch (Below(4)) {
      case 0: bytes[at] ^= (unsigned char)(1u << Below(8)); break;
      case 1: bytes[at] = (unsigned char)Next(); break;
      case 2:
        memmove(bytes + at, bytes + at + 1, (size_t)(length - at - 1));
        --length;
        break;
      default:
        if (length < kMaxPacket) {
          memmove(bytes + at + 1, bytes + at, (size_t)(length - at));
          bytes[at] = (unsigned char)Next();
          ++length;
        }
        break;
    }
  }
  return length;
}

int main(void) {
  static Packet real[kRealFrames * 3];
  int count = EncodeReal(real, kRealFrames, OPUS_APPLICATION_RESTRICTED_LOWDELAY, 128000);
  count += EncodeReal(real + count, kRealFrames, OPUS_APPLICATION_RESTRICTED_LOWDELAY, 64000);
  count += EncodeReal(real + count, kRealFrames, OPUS_APPLICATION_VOIP, 24000);
  CHECK(count == kRealFrames * 3);

  int error = 0;
  OpusDecoder* decoder = opus_decoder_create(kRate, kChannels, &error);
  CHECK(error == OPUS_OK && decoder);
  if (!decoder) return 1;

  // The real frames decode cleanly in order: the seeds reach the codec's own paths.
  for (int index = 0; index < count; ++index)
    CHECK(opus_decode_float(decoder, real[index].bytes, real[index].length, pcm, kFrame, 0) == kFrame);

  size_t cases = 0;
  unsigned char bytes[kMaxPacket];
  for (int index = 0; index < count; ++index)  // every truncation of each real frame
    for (int length = 1; length <= real[index].length; ++length, ++cases)
      ExerciseExact(decoder, real[index].bytes, length);
  while (cases < kRequiredCases + 20000) {
    int length = 0;
    switch (Below(3)) {
      case 0: {  // a real frame, mutated
        const Packet* seed = &real[Below((size_t)count)];
        memcpy(bytes, seed->bytes, (size_t)seed->length);
        length = Mutate(bytes, seed->length);
        break;
      }
      case 1: {  // a 10 ms table of contents of any mode and bandwidth, and random bytes
        static const unsigned char kTenMs[] = {0, 4, 8, 12, 14, 18, 22, 26, 30};
        bytes[0] = (unsigned char)(kTenMs[Below(sizeof kTenMs)] << 3 | (unsigned char)Below(2) << 2);
        length = 1 + (int)Below(kMaxPacket);
        for (int at = 1; at < length; ++at) bytes[at] = (unsigned char)Next();
        break;
      }
      default:  // any table of contents, frame counts and paddings included
        length = 1 + (int)Below(kMaxPacket);
        for (int at = 0; at < length; ++at) bytes[at] = (unsigned char)Next();
        break;
    }
    ExerciseExact(decoder, bytes, length);
    ++cases;
  }
  opus_decoder_destroy(decoder);
  printf("opus-mutation: %zu cases from %d real frames, %d failures\n", cases, count, failures);
  return failures == 0 && cases >= kRequiredCases ? 0 : 1;
}
