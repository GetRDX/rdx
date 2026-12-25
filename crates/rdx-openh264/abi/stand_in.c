/*
 * Libraries with openh264's exported functions and no codec, for the tests in src/lib.rs that
 * such a library is refused. Built as is, it is Fedora's noopenh264
 * (gitlab.com/freedesktop-sdk/noopenh264): it reports a version and makes neither an encoder
 * nor a decoder, writing no pointer. Built with
 *
 *   -DRDX_STAND_IN_OBJECTS  it makes an encoder and a decoder whose every method answers 0 and
 *                           outputs nothing, so its decoder decodes no picture;
 *   -DRDX_STAND_IN_HUGE     its decoder's first picture is 16x16, and every one after it
 *                           16896x16 (1056 macroblocks wide), larger than H.264 allows, from a
 *                           buffer far too small for it;
 *   -DRDX_STAND_IN_MINOR=n  it reports openh264 2.n.1 in place of 2.4.1.
 */
#include <string.h>

#ifndef RDX_STAND_IN_MINOR
#define RDX_STAND_IN_MINOR 4
#endif
#ifdef RDX_STAND_IN_HUGE
#define RDX_STAND_IN_OBJECTS
#endif

typedef struct { unsigned int uMajor, uMinor, uRevision, uReserved; } OpenH264Version;

void WelsGetCodecVersionEx(OpenH264Version *version) {
  OpenH264Version reported = {2, RDX_STAND_IN_MINOR, 1, 0};
  memcpy(version, &reported, sizeof reported);
}

#ifndef RDX_STAND_IN_OBJECTS

int WelsCreateSVCEncoder(void **encoder) { (void)encoder; return 1; }
void WelsDestroySVCEncoder(void *encoder) { (void)encoder; }
long WelsCreateDecoder(void **decoder) { (void)decoder; return 3; }
void WelsDestroyDecoder(void *decoder) { (void)decoder; }

#else

/* SBufferInfo as codec_app_def.h lays it out on 64-bit Linux. */
typedef struct { int iWidth, iHeight, iFormat, iStride[2]; } SysMemBuffer;
typedef struct {
  int iBufferStatus;
  unsigned long long uiInBsTimeStamp, uiOutYuvTimeStamp;
  SysMemBuffer sSystemBuffer;
  unsigned char *pDst[3];
} BufferInfo;

static long answer(void *self) { (void)self; return 0; }
static long answer2(void *self, void *a) { (void)self; (void)a; return 0; }
static long answer3(void *self, long a, void *b) { (void)self; (void)a; (void)b; return 0; }
static long encode(void *self, const void *source, void *output) {
  (void)self; (void)source; (void)output; return 0;
}
static long force_intra(void *self, int idr, int layer) {
  (void)self; (void)idr; (void)layer; return 0;
}

static long decode_no_delay(void *self, const unsigned char *source, int length,
                            unsigned char **planes, BufferInfo *info) {
  (void)self; (void)source; (void)length; (void)planes;
#ifdef RDX_STAND_IN_HUGE
  static unsigned char samples[256];
  static int pictures;
  int width = pictures++ == 0 ? 16 : 1056 * 16;
  info->iBufferStatus = 1;
  info->sSystemBuffer.iWidth = width;
  info->sSystemBuffer.iHeight = 16;
  info->sSystemBuffer.iFormat = 23; /* videoFormatI420 */
  info->sSystemBuffer.iStride[0] = width;
  info->sSystemBuffer.iStride[1] = width / 2;
  info->pDst[0] = info->pDst[1] = info->pDst[2] = samples;
#else
  (void)info;
#endif
  return 0;
}

/* ISVCEncoderVtbl: Initialize, InitializeExt, GetDefaultParams, Uninitialize, EncodeFrame,
 * EncodeParameterSets, ForceIntraFrame, SetOption, GetOption. */
static const void *encoder_calls[] = {
  (void *)answer2, (void *)answer2, (void *)answer2, (void *)answer, (void *)encode,
  (void *)answer2, (void *)force_intra, (void *)answer3, (void *)answer3,
};
/* ISVCDecoderVtbl: Initialize, Uninitialize, DecodeFrame, DecodeFrameNoDelay, DecodeFrame2,
 * FlushFrame, DecodeParser, DecodeFrameEx, SetOption, GetOption. */
static const void *decoder_calls[] = {
  (void *)answer2, (void *)answer, (void *)answer, (void *)decode_no_delay, (void *)answer,
  (void *)answer, (void *)answer, (void *)answer, (void *)answer3, (void *)answer3,
};
static const void *encoder_object = encoder_calls;
static const void *decoder_object = decoder_calls;

int WelsCreateSVCEncoder(void **encoder) { *encoder = (void *)&encoder_object; return 0; }
void WelsDestroySVCEncoder(void *encoder) { (void)encoder; }
long WelsCreateDecoder(void **decoder) { *decoder = (void *)&decoder_object; return 0; }
void WelsDestroyDecoder(void *decoder) { (void)decoder; }

#endif
