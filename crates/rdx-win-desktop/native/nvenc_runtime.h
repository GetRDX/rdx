// NVIDIA Video Codec SDK (NVENC) runtime loader and ABI v12.0 definitions.
// Loaded strictly from System32 (nvEncodeAPI64.dll) with zero build-time NVIDIA SDK dependency.
#pragma once
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>
#include <guiddef.h>
#include <cstdint>

namespace rdx_nvenc {

#if defined(_WIN32)
#define RDX_NVENCAPI __stdcall
#else
#define RDX_NVENCAPI
#endif

// Target NVENC API 12.0 (supported by R522+ drivers through current R616+ drivers, with AV1 + HEVC 4:4:4).
constexpr uint32_t kApiMajor = 12;
constexpr uint32_t kApiMinor = 0;
constexpr uint32_t kApiVersion = kApiMajor | (kApiMinor << 24);

constexpr uint32_t struct_version(uint32_t ver) {
    return kApiVersion | (ver << 16) | (0x7u << 28);
}

constexpr uint32_t kStructVersionExtBit = 1u << 31;

// Exact NVENC SDK 12.0 struct version constants.
constexpr uint32_t kFunctionListVer = struct_version(2);
constexpr uint32_t kOpenSessionExParamsVer = struct_version(1);
constexpr uint32_t kCapsParamVer = struct_version(1);
constexpr uint32_t kPresetConfigVer = struct_version(4) | kStructVersionExtBit;
constexpr uint32_t kConfigVer = struct_version(8) | kStructVersionExtBit;
constexpr uint32_t kRcParamsVer = struct_version(1);
constexpr uint32_t kInitializeParamsVer = struct_version(5) | kStructVersionExtBit;
constexpr uint32_t kReconfigureParamsVer = struct_version(1) | kStructVersionExtBit;
constexpr uint32_t kCreateBitstreamBufferVer = struct_version(1);
constexpr uint32_t kRegisterResourceVer = struct_version(4);
constexpr uint32_t kMapInputResourceVer = struct_version(4);
constexpr uint32_t kPicParamsVer = struct_version(4) | kStructVersionExtBit;
constexpr uint32_t kLockBitstreamVer = struct_version(1) | kStructVersionExtBit;
constexpr uint32_t kSequenceParamPayloadVer = struct_version(1);

constexpr uint32_t kInfiniteGopLength = 0xFFFFFFFFu;

// Codec GUIDs.
constexpr GUID kCodecH264Guid = {0x6bc82762, 0x4e63, 0x4ca4, {0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf}};
constexpr GUID kCodecHevcGuid = {0x790cdc88, 0x4522, 0x4d7b, {0x94, 0x25, 0xbd, 0xa9, 0x97, 0x5f, 0x76, 0x03}};
constexpr GUID kCodecAv1Guid = {0x0a352289, 0x0aa7, 0x4759, {0x86, 0x2d, 0x5d, 0x15, 0xcd, 0x16, 0xd2, 0x54}};

// Profile GUIDs.
constexpr GUID kH264ProfileHighGuid = {0xe7cbc309, 0x4f7a, 0x4b89, {0xaf, 0x2a, 0xd5, 0x37, 0xc9, 0x2b, 0xe3, 0x10}};
constexpr GUID kHevcProfileMainGuid = {0xb514c39a, 0xb55b, 0x40fa, {0x87, 0x8f, 0xf1, 0x25, 0x3b, 0x4d, 0xfd, 0xec}};
constexpr GUID kHevcProfileFrextGuid = {0x51ec32b5, 0x1b4c, 0x453c, {0x9c, 0xbd, 0xb6, 0x16, 0xbd, 0x62, 0x13, 0x41}};
constexpr GUID kAv1ProfileMainGuid = {0x5f2a39f5, 0xf14e, 0x4f95, {0x9a, 0x9e, 0xb7, 0x6d, 0x56, 0x8f, 0xcf, 0x97}};

// Presets P1 (fastest / lowest latency), P3 (balanced fast), P4 (medium / better quality-per-bit).
constexpr GUID kPresetP1Guid = {0xfc0a8d3e, 0x45f8, 0x4cf8, {0x80, 0xc7, 0x29, 0x88, 0x71, 0x59, 0x0e, 0xbf}};
constexpr GUID kPresetP3Guid = {0x36850110, 0x3a07, 0x441f, {0x94, 0xd5, 0x36, 0x70, 0x63, 0x1f, 0x91, 0xf6}};
constexpr GUID kPresetP4Guid = {0x90a7b826, 0xdf06, 0x4862, {0xb9, 0xd2, 0xcd, 0x6d, 0x73, 0xa0, 0x86, 0x81}};

enum NV_ENC_QP_MAP_MODE : uint32_t {
    NV_ENC_QP_MAP_DISABLED = 0,
    NV_ENC_QP_MAP_EMPHASIS = 1,
    NV_ENC_QP_MAP_DELTA = 2,
};

enum NVENCSTATUS : uint32_t {
    NV_ENC_SUCCESS = 0,
    NV_ENC_ERR_NO_ENCODE_DEVICE = 1,
    NV_ENC_ERR_UNSUPPORTED_DEVICE = 2,
    NV_ENC_ERR_INVALID_ENCODERDEVICE = 3,
    NV_ENC_ERR_INVALID_DEVICE = 4,
    NV_ENC_ERR_DEVICE_NOT_EXIST = 5,
    NV_ENC_ERR_INVALID_PTR = 6,
    NV_ENC_ERR_INVALID_EVENT = 7,
    NV_ENC_ERR_INVALID_PARAM = 8,
    NV_ENC_ERR_INVALID_CALL = 9,
    NV_ENC_ERR_OUT_OF_MEMORY = 10,
    NV_ENC_ERR_ENCODER_NOT_INITIALIZED = 11,
    NV_ENC_ERR_UNSUPPORTED_PARAM = 12,
    NV_ENC_ERR_LOCK_BUSY = 13,
    NV_ENC_ERR_NOT_ENOUGH_BUFFER = 14,
    NV_ENC_ERR_INVALID_VERSION = 15,
    NV_ENC_ERR_MAP_FAILED = 16,
    NV_ENC_ERR_NEED_MORE_INPUT = 17,
    NV_ENC_ERR_ENCODER_BUSY = 18,
    NV_ENC_ERR_EVENT_NOT_REGISTERD = 19,
    NV_ENC_ERR_GENERIC = 20,
    NV_ENC_ERR_INCOMPATIBLE_CLIENT_KEY = 21,
    NV_ENC_ERR_UNIMPLEMENTED = 22,
    NV_ENC_ERR_RESOURCE_REGISTER_FAILED = 23,
    NV_ENC_ERR_RESOURCE_NOT_REGISTERED = 24,
    NV_ENC_ERR_RESOURCE_NOT_MAPPED = 25,
};

enum NV_ENC_DEVICE_TYPE : uint32_t {
    NV_ENC_DEVICE_TYPE_DIRECTX = 0x0,
    NV_ENC_DEVICE_TYPE_CUDA = 0x1,
    NV_ENC_DEVICE_TYPE_OPENGL = 0x2,
};

enum NV_ENC_INPUT_RESOURCE_TYPE : uint32_t {
    NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX = 0x0,
    NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR = 0x1,
    NV_ENC_INPUT_RESOURCE_TYPE_CUDAARRAY = 0x2,
    NV_ENC_INPUT_RESOURCE_TYPE_OPENGL_TEX = 0x3,
};

enum NV_ENC_BUFFER_USAGE : uint32_t {
    NV_ENC_INPUT_IMAGE = 0x0,
    NV_ENC_OUTPUT_MOTION_VECTOR = 0x1,
    NV_ENC_OUTPUT_BITSTREAM = 0x2,
};

enum NV_ENC_BUFFER_FORMAT : uint32_t {
    NV_ENC_BUFFER_FORMAT_UNDEFINED = 0x00000000,
    NV_ENC_BUFFER_FORMAT_NV12 = 0x00000001,
    NV_ENC_BUFFER_FORMAT_YV12 = 0x00000010,
    NV_ENC_BUFFER_FORMAT_IYUV = 0x00000100,
    NV_ENC_BUFFER_FORMAT_YUV444 = 0x00001000,
    NV_ENC_BUFFER_FORMAT_ARGB = 0x01000000,
    NV_ENC_BUFFER_FORMAT_ABGR = 0x10000000,
};

enum NV_ENC_TUNING_INFO : uint32_t {
    NV_ENC_TUNING_INFO_UNDEFINED = 0,
    NV_ENC_TUNING_INFO_HIGH_QUALITY = 1,
    NV_ENC_TUNING_INFO_LOW_LATENCY = 2,
    NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY = 3,
    NV_ENC_TUNING_INFO_LOSSLESS = 4,
};

enum NV_ENC_PARAMS_RC_MODE : uint32_t {
    NV_ENC_PARAMS_RC_CONSTQP = 0x0,
    NV_ENC_PARAMS_RC_VBR = 0x1,
    NV_ENC_PARAMS_RC_CBR = 0x2,
};

enum NV_ENC_PIC_STRUCT : uint32_t {
    NV_ENC_PIC_STRUCT_FRAME = 0x01,
};

enum NV_ENC_PIC_TYPE : uint32_t {
    NV_ENC_PIC_TYPE_P = 0x0,
    NV_ENC_PIC_TYPE_B = 0x1,
    NV_ENC_PIC_TYPE_I = 0x2,
    NV_ENC_PIC_TYPE_IDR = 0x3,
    NV_ENC_PIC_TYPE_BI = 0x4,
    NV_ENC_PIC_TYPE_SKIPPED = 0x5,
    NV_ENC_PIC_TYPE_INTRA_REFRESH = 0x6,
    NV_ENC_PIC_TYPE_NONREF_P = 0x7,
    NV_ENC_PIC_TYPE_SWITCH = 0x8,
    NV_ENC_PIC_TYPE_UNKNOWN = 0xFF,
};

enum NV_ENC_PIC_FLAGS : uint32_t {
    NV_ENC_PIC_FLAG_FORCEINTRA = 0x1,
    NV_ENC_PIC_FLAG_FORCEIDR = 0x2,
    NV_ENC_PIC_FLAG_OUTPUT_SPSPPS = 0x4,
    NV_ENC_PIC_FLAG_EOS = 0x8,
};

enum NV_ENC_CAPS : uint32_t {
    NV_ENC_CAPS_NUM_MAX_BFRAMES = 0,
    NV_ENC_CAPS_WIDTH_MAX = 16,
    NV_ENC_CAPS_HEIGHT_MAX = 17,
    NV_ENC_CAPS_SUPPORT_DYN_BITRATE_CHANGE = 20,
    NV_ENC_CAPS_SUPPORT_INTRA_REFRESH = 25,
    NV_ENC_CAPS_SUPPORT_CUSTOM_VBV_BUF_SIZE = 26,
    NV_ENC_CAPS_SUPPORT_REF_PIC_INVALIDATION = 28,
    NV_ENC_CAPS_SUPPORT_YUV444_ENCODE = 33,
    NV_ENC_CAPS_NUM_MAX_LTR_FRAMES = 40,
};

struct NV_ENC_QP {
    uint32_t qpInterP;
    uint32_t qpInterB;
    uint32_t qpIntra;
};

struct NV_ENC_RC_PARAMS {
    uint32_t version;
    uint32_t rateControlMode;
    NV_ENC_QP constQP;
    uint32_t averageBitRate;
    uint32_t maxBitRate;
    uint32_t vbvBufferSize;
    uint32_t vbvInitialDelay;
    uint32_t enableMinQP : 1;
    uint32_t enableMaxQP : 1;
    uint32_t enableInitialRCQP : 1;
    uint32_t enableAQ : 1;
    uint32_t reservedBitField1 : 1;
    uint32_t enableLookahead : 1;
    uint32_t disableIadapt : 1;
    uint32_t disableBadapt : 1;
    uint32_t enableTemporalAQ : 1;
    uint32_t zeroReorderDelay : 1;
    uint32_t enableNonRefP : 1;
    uint32_t strictGOPTarget : 1;
    uint32_t aqStrength : 4;
    uint32_t reservedBitFields : 16;
    NV_ENC_QP minQP;
    NV_ENC_QP maxQP;
    NV_ENC_QP initialRCQP;
    uint32_t temporallayerIdxMask;
    uint8_t temporalLayerQP[8];
    uint8_t targetQuality;
    uint8_t targetQualityLSB;
    uint16_t lookaheadDepth;
    uint8_t lowDelayKeyFrameScale;
    int8_t yDcQPIndexOffset;
    int8_t uDcQPIndexOffset;
    int8_t vDcQPIndexOffset;
    uint32_t qpMapMode;
    uint32_t multiPass;
    uint32_t alphaLayerBitrateRatio;
    int8_t cbQPIndexOffset;
    int8_t crQPIndexOffset;
    uint16_t reserved2;
    uint32_t reserved[4];
};
static_assert(sizeof(NV_ENC_RC_PARAMS) == 128, "NV_ENC_RC_PARAMS ABI size");

struct NV_ENC_CONFIG_H264_VUI_PARAMETERS {
    uint32_t overscanInfoPresentFlag;
    uint32_t overscanInfo;
    uint32_t videoSignalTypePresentFlag;
    uint32_t videoFormat;
    uint32_t videoFullRangeFlag;
    uint32_t colourDescriptionPresentFlag;
    uint32_t colourPrimaries;
    uint32_t transferCharacteristics;
    uint32_t colourMatrix;
    uint32_t chromaSampleLocationFlag;
    uint32_t chromaSampleLocationTop;
    uint32_t chromaSampleLocationBot;
    uint32_t bitstreamRestrictionFlag;
    uint32_t timingInfoPresentFlag;
    uint32_t numUnitInTicks;
    uint32_t timeScale;
    uint32_t fixedFrameRateFlag;
    uint32_t reserved[11];
};
static_assert(sizeof(NV_ENC_CONFIG_H264_VUI_PARAMETERS) == 112, "VUI ABI size");

using NV_ENC_CONFIG_HEVC_VUI_PARAMETERS = NV_ENC_CONFIG_H264_VUI_PARAMETERS;

struct NV_ENC_CONFIG_H264 {
    uint32_t enableTemporalSVC : 1;
    uint32_t enableStereoMVC : 1;
    uint32_t hierarchicalPFrames : 1;
    uint32_t hierarchicalBFrames : 1;
    uint32_t outputBufferingPeriodSEI : 1;
    uint32_t outputPictureTimingSEI : 1;
    uint32_t outputAUD : 1;
    uint32_t disableSPSPPS : 1;
    uint32_t outputFramePackingSEI : 1;
    uint32_t outputRecoveryPointSEI : 1;
    uint32_t enableIntraRefresh : 1;
    uint32_t enableConstrainedEncoding : 1;
    uint32_t repeatSPSPPS : 1;
    uint32_t enableVFR : 1;
    uint32_t enableLTR : 1;
    uint32_t qpPrimeYZeroTransformBypassFlag : 1;
    uint32_t useConstrainedIntraPred : 1;
    uint32_t enableFillerDataInsertion : 1;
    uint32_t disableSVCPrefixNalu : 1;
    uint32_t enableScalabilityInfoSEI : 1;
    uint32_t singleSliceIntraRefresh : 1;
    uint32_t enableTimeCode : 1;
    uint32_t reservedBitFields : 10;
    uint32_t level;
    uint32_t idrPeriod;
    uint32_t separateColourPlaneFlag;
    uint32_t disableDeblockingFilterIDC;
    uint32_t numTemporalLayers;
    uint32_t spsId;
    uint32_t ppsId;
    uint32_t adaptiveTransformMode;
    uint32_t fmoMode;
    uint32_t bdirectMode;
    uint32_t entropyCodingMode;
    uint32_t stereoMode;
    uint32_t intraRefreshPeriod;
    uint32_t intraRefreshCnt;
    uint32_t maxNumRefFrames;
    uint32_t sliceMode;
    uint32_t sliceModeData;
    NV_ENC_CONFIG_H264_VUI_PARAMETERS h264VUIParameters;
    uint32_t ltrNumFrames;
    uint32_t ltrTrustMode;
    uint32_t chromaFormatIDC;
    uint32_t maxTemporalLayers;
    uint32_t useBFramesAsRef;
    uint32_t numRefL0;
    uint32_t numRefL1;
    uint32_t reserved1[267];
    void* reserved2[64];
};
static_assert(sizeof(NV_ENC_CONFIG_H264) == 1792, "NV_ENC_CONFIG_H264 ABI size");

struct NV_ENC_CONFIG_HEVC {
    uint32_t level;
    uint32_t tier;
    uint32_t minCUSize;
    uint32_t maxCUSize;
    uint32_t useConstrainedIntraPred : 1;
    uint32_t disableDeblockAcrossSliceBoundary : 1;
    uint32_t outputBufferingPeriodSEI : 1;
    uint32_t outputPictureTimingSEI : 1;
    uint32_t outputAUD : 1;
    uint32_t enableLTR : 1;
    uint32_t disableSPSPPS : 1;
    uint32_t repeatSPSPPS : 1;
    uint32_t enableIntraRefresh : 1;
    uint32_t chromaFormatIDC : 2;
    uint32_t pixelBitDepthMinus8 : 3;
    uint32_t enableFillerDataInsertion : 1;
    uint32_t enableConstrainedEncoding : 1;
    uint32_t enableAlphaLayerEncoding : 1;
    uint32_t singleSliceIntraRefresh : 1;
    uint32_t outputRecoveryPointSEI : 1;
    uint32_t outputTimeCodeSEI : 1;
    uint32_t reserved : 12;
    uint32_t idrPeriod;
    uint32_t intraRefreshPeriod;
    uint32_t intraRefreshCnt;
    uint32_t maxNumRefFramesInDPB;
    uint32_t ltrNumFrames;
    uint32_t vpsId;
    uint32_t spsId;
    uint32_t ppsId;
    uint32_t sliceMode;
    uint32_t sliceModeData;
    uint32_t maxTemporalLayersMinus1;
    NV_ENC_CONFIG_HEVC_VUI_PARAMETERS hevcVUIParameters;
    uint32_t ltrTrustMode;
    uint32_t useBFramesAsRef;
    uint32_t numRefL0;
    uint32_t numRefL1;
    uint32_t reserved1[214];
    void* reserved2[64];
};

struct NV_ENC_CONFIG_AV1 {
    uint32_t level;
    uint32_t tier;
    uint32_t minPartSize;
    uint32_t maxPartSize;
    uint32_t outputAnnexBFormat : 1;
    uint32_t enableTimingInfo : 1;
    uint32_t enableDecoderModelInfo : 1;
    uint32_t enableFrameIdNumbers : 1;
    uint32_t disableSeqHdr : 1;
    uint32_t repeatSeqHdr : 1;
    uint32_t enableIntraRefresh : 1;
    uint32_t chromaFormatIDC : 2;
    uint32_t enableBitstreamPadding : 1;
    uint32_t enableCustomTileConfig : 1;
    uint32_t enableFilmGrainParams : 1;
    uint32_t inputPixelBitDepthMinus8 : 3;
    uint32_t pixelBitDepthMinus8 : 3;
    uint32_t reserved : 14;
    uint32_t idrPeriod;
    uint32_t intraRefreshPeriod;
    uint32_t intraRefreshCnt;
    uint32_t maxNumRefFramesInDPB;
    uint32_t numTileColumns;
    uint32_t numTileRows;
    uint32_t reserved2;
    uint32_t* tileWidths;
    uint32_t* tileHeights;
    uint32_t maxTemporalLayersMinus1;
    uint32_t colorPrimaries;
    uint32_t transferCharacteristics;
    uint32_t matrixCoefficients;
    uint32_t colorRange;
    uint32_t chromaSamplePosition;
    uint32_t useBFramesAsRef;
    void* filmGrainParams;
    uint32_t numFwdRefs;
    uint32_t numBwdRefs;
    uint32_t reserved1[235];
    void* reserved3[62];
};

union NV_ENC_CODEC_CONFIG {
    NV_ENC_CONFIG_H264 h264Config;
    NV_ENC_CONFIG_HEVC hevcConfig;
    NV_ENC_CONFIG_AV1 av1Config;
    uint32_t reserved[320];
};

struct NV_ENC_CONFIG {
    uint32_t version;
    GUID profileGUID;
    uint32_t gopLength;
    int32_t frameIntervalP;
    uint32_t monoChromeEncoding;
    uint32_t frameFieldMode;
    uint32_t mvPrecision;
    NV_ENC_RC_PARAMS rcParams;
    NV_ENC_CODEC_CONFIG encodeCodecConfig;
    uint32_t reserved[278];
    void* reserved2[64];
};

struct NVENC_EXTERNAL_ME_HINT_COUNTS_PER_BLOCKTYPE {
    uint32_t numCandsPerBlk16x16 : 4;
    uint32_t numCandsPerBlk16x8 : 4;
    uint32_t numCandsPerBlk8x16 : 4;
    uint32_t numCandsPerBlk8x8 : 4;
    uint32_t reserved : 16;
    uint32_t reserved1[3];
};

struct NV_ENC_INITIALIZE_PARAMS {
    uint32_t version;
    GUID encodeGUID;
    GUID presetGUID;
    uint32_t encodeWidth;
    uint32_t encodeHeight;
    uint32_t darWidth;
    uint32_t darHeight;
    uint32_t frameRateNum;
    uint32_t frameRateDen;
    uint32_t enableEncodeAsync;
    uint32_t enablePTD;
    uint32_t reportSliceOffsets : 1;
    uint32_t enableSubFrameWrite : 1;
    uint32_t enableExternalMEHints : 1;
    uint32_t enableMEOnlyMode : 1;
    uint32_t enableWeightedPrediction : 1;
    uint32_t splitEncodeMode : 4;
    uint32_t enableOutputInVidmem : 1;
    uint32_t enableReconFrameOutput : 1;
    uint32_t enableOutputStats : 1;
    uint32_t enableUniDirectionalB : 1;
    uint32_t reservedBitFields : 19;
    uint32_t privDataSize;
    void* privData;
    NV_ENC_CONFIG* encodeConfig;
    uint32_t maxEncodeWidth;
    uint32_t maxEncodeHeight;
    NVENC_EXTERNAL_ME_HINT_COUNTS_PER_BLOCKTYPE maxMEHintCountsPerBlock[2];
    NV_ENC_TUNING_INFO tuningInfo;
    NV_ENC_BUFFER_FORMAT bufferFormat;
    uint32_t numStateBuffers;
    uint32_t outputStatsLevel;
    uint32_t reserved[285];
    void* reserved2[64];
};

struct NV_ENC_RECONFIGURE_PARAMS {
    uint32_t version;
    NV_ENC_INITIALIZE_PARAMS reInitEncodeParams;
    uint32_t resetEncoder : 1;
    uint32_t forceIDR : 1;
    uint32_t reserved : 30;
};

struct NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS {
    uint32_t version;
    uint32_t deviceType;
    void* device;
    void* reserved;
    uint32_t apiVersion;
    uint32_t reserved1[253];
    void* reserved2[64];
};

struct NV_ENC_CAPS_PARAM {
    uint32_t version;
    uint32_t capsToQuery;
    uint32_t reserved[62];
};

struct NV_ENC_PRESET_CONFIG {
    uint32_t version;
    NV_ENC_CONFIG presetCfg;
    uint32_t reserved1[255];
    void* reserved2[64];
};

struct NV_ENC_CREATE_BITSTREAM_BUFFER {
    uint32_t version;
    uint32_t size;
    uint32_t memoryHeap;
    uint32_t reserved;
    void* bitstreamBuffer;
    void* bitstreamBufferPtr;
    uint32_t reserved1[58];
    void* reserved2[64];
};

struct NV_ENC_REGISTER_RESOURCE {
    uint32_t version;
    uint32_t resourceType;
    uint32_t width;
    uint32_t height;
    uint32_t pitch;
    uint32_t subResourceIndex;
    void* resourceToRegister;
    void* registeredResource;
    uint32_t bufferFormat;
    uint32_t bufferUsage;
    void* pInputFencePoint;
    uint32_t chromaOffset[2];
    uint32_t chromaOffsetIn[2];
    uint32_t reserved1[244];
    void* reserved2[61];
};

struct NV_ENC_MAP_INPUT_RESOURCE {
    uint32_t version;
    uint32_t subResourceIndex;
    void* inputResource;
    void* registeredResource;
    void* mappedResource;
    uint32_t mappedBufferFmt;
    uint32_t reserved1[251];
    void* reserved2[63];
};

// Sized to cover H.264/HEVC/AV1 per-picture params union cleanly (all zeroed when unused).
struct NV_ENC_CODEC_PIC_PARAMS_PAD {
    uint32_t words[256];
    void* ptrs[64];
};

struct NV_ENC_PIC_PARAMS {
    uint32_t version;
    uint32_t inputWidth;
    uint32_t inputHeight;
    uint32_t inputPitch;
    uint32_t encodePicFlags;
    uint32_t frameIdx;
    uint64_t inputTimeStamp;
    uint64_t inputDuration;
    void* inputBuffer;
    void* outputBitstream;
    void* completionEvent;
    uint32_t bufferFmt;
    uint32_t pictureStruct;
    uint32_t pictureType;
    NV_ENC_CODEC_PIC_PARAMS_PAD codecPicParams;
    NVENC_EXTERNAL_ME_HINT_COUNTS_PER_BLOCKTYPE meHintCountsPerBlock[2];
    void* meExternalHints;
    uint32_t reserved1[6];
    void* reserved2[2];
    void* qpDeltaMap;
    uint32_t qpDeltaMapSize;
    uint32_t reservedBitFields;
    uint16_t meHintRefPicDist[2];
    void* alphaBuffer;
    void* meExternalSbHints;
    uint32_t meSbHintsCount;
    uint32_t stateBufferIdx;
    void* outputReconBuffer;
    uint32_t reserved3[284];
    void* reserved4[57];
};

struct NV_ENC_LOCK_BITSTREAM {
    uint32_t version;
    uint32_t doNotWait : 1;
    uint32_t ltrFrame : 1;
    uint32_t getRCStats : 1;
    uint32_t reservedBitFields : 29;
    void* outputBitstream;
    uint32_t* sliceOffsets;
    uint32_t frameIdx;
    uint32_t hwEncodeStatus;
    uint32_t numSlices;
    uint32_t bitstreamSizeInBytes;
    uint64_t outputTimeStamp;
    uint64_t outputDuration;
    void* bitstreamBufferPtr;
    uint32_t pictureType;
    uint32_t pictureStruct;
    uint32_t frameAvgQP;
    uint32_t frameSatd;
    uint32_t ltrFrameIdx;
    uint32_t ltrFrameBitmap;
    uint32_t temporalId;
    uint32_t intraMBCount;
    uint32_t interMBCount;
    uint32_t mvSad;
    uint32_t reserved[228];
    void* reserved2[64];
};

struct NV_ENC_SEQUENCE_PARAM_PAYLOAD {
    uint32_t version;
    uint32_t inBufferSize;
    uint32_t spsId;
    uint32_t ppsId;
    void* spsppsBuffer;
    uint32_t* outSPSPPSPayloadSize;
    uint32_t reserved[250];
    void* reserved2[64];
};

using PNVENCOPENENCODESESSIONEX = NVENCSTATUS(RDX_NVENCAPI*)(NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS*, void**);
using PNVENCGETENCODEGUIDCOUNT = NVENCSTATUS(RDX_NVENCAPI*)(void*, uint32_t*);
using PNVENCGETENCODEGUIDS = NVENCSTATUS(RDX_NVENCAPI*)(void*, GUID*, uint32_t, uint32_t*);
using PNVENCGETENCODECAPS = NVENCSTATUS(RDX_NVENCAPI*)(void*, GUID, NV_ENC_CAPS_PARAM*, int*);
using PNVENCINITIALIZEENCODER = NVENCSTATUS(RDX_NVENCAPI*)(void*, NV_ENC_INITIALIZE_PARAMS*);
using PNVENCCREATEBITSTREAMBUFFER = NVENCSTATUS(RDX_NVENCAPI*)(void*, NV_ENC_CREATE_BITSTREAM_BUFFER*);
using PNVENCDESTROYBITSTREAMBUFFER = NVENCSTATUS(RDX_NVENCAPI*)(void*, void*);
using PNVENCENCODEPICTURE = NVENCSTATUS(RDX_NVENCAPI*)(void*, NV_ENC_PIC_PARAMS*);
using PNVENCLOCKBITSTREAM = NVENCSTATUS(RDX_NVENCAPI*)(void*, NV_ENC_LOCK_BITSTREAM*);
using PNVENCUNLOCKBITSTREAM = NVENCSTATUS(RDX_NVENCAPI*)(void*, void*);
using PNVENCGETSEQUENCEPARAMS = NVENCSTATUS(RDX_NVENCAPI*)(void*, NV_ENC_SEQUENCE_PARAM_PAYLOAD*);
using PNVENCMAPINPUTRESOURCE = NVENCSTATUS(RDX_NVENCAPI*)(void*, NV_ENC_MAP_INPUT_RESOURCE*);
using PNVENCUNMAPINPUTRESOURCE = NVENCSTATUS(RDX_NVENCAPI*)(void*, void*);
using PNVENCDESTROYENCODER = NVENCSTATUS(RDX_NVENCAPI*)(void*);
using PNVENCINVALIDATEREFFRAMES = NVENCSTATUS(RDX_NVENCAPI*)(void*, uint64_t);
using PNVENCREGISTERRESOURCE = NVENCSTATUS(RDX_NVENCAPI*)(void*, NV_ENC_REGISTER_RESOURCE*);
using PNVENCUNREGISTERRESOURCE = NVENCSTATUS(RDX_NVENCAPI*)(void*, void*);
using PNVENCRECONFIGUREENCODER = NVENCSTATUS(RDX_NVENCAPI*)(void*, NV_ENC_RECONFIGURE_PARAMS*);
using PNVENCGETLASTERRORSTRING = const char*(RDX_NVENCAPI*)(void*);
using PNVENCGETENCODEPRESETCONFIGEX =
    NVENCSTATUS(RDX_NVENCAPI*)(void*, GUID, GUID, NV_ENC_TUNING_INFO, NV_ENC_PRESET_CONFIG*);

struct NV_ENCODE_API_FUNCTION_LIST {
    uint32_t version;
    uint32_t reserved;
    void* nvEncOpenEncodeSession;
    PNVENCGETENCODEGUIDCOUNT nvEncGetEncodeGUIDCount;
    void* nvEncGetEncodeProfileGUIDCount;
    void* nvEncGetEncodeProfileGUIDs;
    PNVENCGETENCODEGUIDS nvEncGetEncodeGUIDs;
    void* nvEncGetInputFormatCount;
    void* nvEncGetInputFormats;
    PNVENCGETENCODECAPS nvEncGetEncodeCaps;
    void* nvEncGetEncodePresetCount;
    void* nvEncGetEncodePresetGUIDs;
    void* nvEncGetEncodePresetConfig;
    PNVENCINITIALIZEENCODER nvEncInitializeEncoder;
    void* nvEncCreateInputBuffer;
    void* nvEncDestroyInputBuffer;
    PNVENCCREATEBITSTREAMBUFFER nvEncCreateBitstreamBuffer;
    PNVENCDESTROYBITSTREAMBUFFER nvEncDestroyBitstreamBuffer;
    PNVENCENCODEPICTURE nvEncEncodePicture;
    PNVENCLOCKBITSTREAM nvEncLockBitstream;
    PNVENCUNLOCKBITSTREAM nvEncUnlockBitstream;
    void* nvEncLockInputBuffer;
    void* nvEncUnlockInputBuffer;
    void* nvEncGetEncodeStats;
    PNVENCGETSEQUENCEPARAMS nvEncGetSequenceParams;
    void* nvEncRegisterAsyncEvent;
    void* nvEncUnregisterAsyncEvent;
    PNVENCMAPINPUTRESOURCE nvEncMapInputResource;
    PNVENCUNMAPINPUTRESOURCE nvEncUnmapInputResource;
    PNVENCDESTROYENCODER nvEncDestroyEncoder;
    PNVENCINVALIDATEREFFRAMES nvEncInvalidateRefFrames;
    PNVENCOPENENCODESESSIONEX nvEncOpenEncodeSessionEx;
    PNVENCREGISTERRESOURCE nvEncRegisterResource;
    PNVENCUNREGISTERRESOURCE nvEncUnregisterResource;
    PNVENCRECONFIGUREENCODER nvEncReconfigureEncoder;
    void* reserved1;
    void* nvEncCreateMVBuffer;
    void* nvEncDestroyMVBuffer;
    void* nvEncRunMotionEstimationOnly;
    PNVENCGETLASTERRORSTRING nvEncGetLastErrorString;
    void* nvEncSetIOCudaStreams;
    PNVENCGETENCODEPRESETCONFIGEX nvEncGetEncodePresetConfigEx;
    void* nvEncGetSequenceParamEx;
    void* nvEncRestoreEncoderState;
    void* reserved2[277];
};

struct Runtime {
    uint32_t max_major = 0;
    uint32_t max_minor = 0;
    NV_ENCODE_API_FUNCTION_LIST fns{};
};

template <typename Function>
bool resolve_proc(HMODULE module, const char* name, Function& out) {
    out = reinterpret_cast<Function>(reinterpret_cast<void*>(GetProcAddress(module, name)));
    return out != nullptr;
}

// Loads nvEncodeAPI64.dll strictly from System32 once per process and validates ABI >= 12.0.
// Returns nullptr when absent, older than 12.0, or missing required entry points.
inline const Runtime* runtime() {
    static const Runtime* const resolved = []() -> const Runtime* {
        static Runtime state;
        HMODULE module = LoadLibraryExW(L"nvEncodeAPI64.dll", nullptr, LOAD_LIBRARY_SEARCH_SYSTEM32);
        if (!module) return nullptr;

        using GetMaxVerFn = NVENCSTATUS(RDX_NVENCAPI*)(uint32_t*);
        using CreateInstFn = NVENCSTATUS(RDX_NVENCAPI*)(NV_ENCODE_API_FUNCTION_LIST*);
        GetMaxVerFn get_max_ver = nullptr;
        CreateInstFn create_inst = nullptr;
        if (!resolve_proc(module, "NvEncodeAPIGetMaxSupportedVersion", get_max_ver) ||
            !resolve_proc(module, "NvEncodeAPICreateInstance", create_inst)) {
            FreeLibrary(module);
            return nullptr;
        }
        uint32_t max_ver = 0;
        if (get_max_ver(&max_ver) != NV_ENC_SUCCESS) {
            FreeLibrary(module);
            return nullptr;
        }
        state.max_major = max_ver >> 4;
        state.max_minor = max_ver & 0xFu;
        if (state.max_major < kApiMajor || (state.max_major == kApiMajor && state.max_minor < kApiMinor)) {
            FreeLibrary(module);
            return nullptr;
        }
        state.fns.version = kFunctionListVer;
        if (create_inst(&state.fns) != NV_ENC_SUCCESS) {
            FreeLibrary(module);
            return nullptr;
        }
        const bool complete =
            state.fns.nvEncOpenEncodeSessionEx && state.fns.nvEncGetEncodeGUIDCount &&
            state.fns.nvEncGetEncodeGUIDs && state.fns.nvEncGetEncodeCaps &&
            state.fns.nvEncGetEncodePresetConfigEx && state.fns.nvEncInitializeEncoder &&
            state.fns.nvEncCreateBitstreamBuffer && state.fns.nvEncDestroyBitstreamBuffer &&
            state.fns.nvEncRegisterResource && state.fns.nvEncUnregisterResource &&
            state.fns.nvEncMapInputResource && state.fns.nvEncUnmapInputResource &&
            state.fns.nvEncEncodePicture && state.fns.nvEncLockBitstream &&
            state.fns.nvEncUnlockBitstream && state.fns.nvEncReconfigureEncoder &&
            state.fns.nvEncDestroyEncoder;
        if (!complete) {
            FreeLibrary(module);
            return nullptr;
        }
        return &state;
    }();
    return resolved;
}

inline bool available() { return runtime() != nullptr; }

}  // namespace rdx_nvenc
