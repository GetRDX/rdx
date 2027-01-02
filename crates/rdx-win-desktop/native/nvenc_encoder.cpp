// Direct NVENC hardware encoder session (zero-copy D3D11, synchronous ultra-low-latency,
// live mid-stream rate/QP reconfiguration).
#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include "nvenc_encoder.h"
#include <wrl/client.h>
#include <algorithm>
#include <cstdio>
#include <cstring>

using Microsoft::WRL::ComPtr;

namespace rdx_nvenc {
namespace {

// Below 2 Mbps, tight caller maxQP caps are relaxed to kLowBitrateMaxQpFloor (44) and
// dirty-rect qpDeltaMap bias is neutralized so constrained VBV budgets do not pulse.
constexpr uint32_t kLowBitrateThresholdBps = 2'000'000u;
constexpr uint32_t kLowBitrateMaxQpFloor = 44u;
constexpr uint32_t kAv1MaxQIndex = 220u;
// Bitrate below which tighter low-latency 2-frame VBV and lowDelayKeyFrameScale engage.
constexpr uint32_t kConstrainedBitrateBps = 12'000'000u;
// Periodic GDR intra-refresh threshold: H.264/HEVC use LTR+RPI when supported; AV1 lacks NVENC
// RPI, so allow gentle periodic GDR on constrained/lossy UDP paths down to 1 Mbps instead of
// disabling both RPI and GDR below 12 Mbps.
constexpr uint32_t kGdrMinBitrateBps = 12'000'000u;
constexpr uint32_t kAv1GdrMinBitrateBps = 1'000'000u;
// Tight low-latency CBR VBV bounds in bits: 8 KiB floor avoids a 524 ms burst window at 1 Mbps,
// while high-bitrate LAN caps at 1 MB (250 ms at 32 Mbps) to bound single-frame wire spikes.
constexpr uint32_t kMinVbvBits = 64'000u;
constexpr uint32_t kMaxVbvBits = 8'000'000u;
// NV_ENC_CAPS_SUPPORT_DYN_RES_CHANGE = 21 in NVIDIA Video Codec SDK 12.0.
constexpr NV_ENC_CAPS kCapSupportDynResChange = static_cast<NV_ENC_CAPS>(21);

bool guid_equal(const GUID& a, const GUID& b) {
    return std::memcmp(&a, &b, sizeof(GUID)) == 0;
}

bool codec_guid_of(uint32_t codec, GUID& out) {
    switch (codec) {
        case rdx_win_enc::kCodecH264:
            out = kCodecH264Guid;
            return true;
        case rdx_win_enc::kCodecHevc:
        case rdx_win_enc::kCodecHevc444:
            out = kCodecHevcGuid;
            return true;
        case rdx_win_enc::kCodecAv1:
            out = kCodecAv1Guid;
            return true;
        default:
            return false;
    }
}

GUID profile_guid_of(uint32_t codec) {
    switch (codec) {
        case rdx_win_enc::kCodecHevc:
            return kHevcProfileMainGuid;
        case rdx_win_enc::kCodecHevc444:
            return kHevcProfileFrextGuid;
        case rdx_win_enc::kCodecAv1:
            return kAv1ProfileMainGuid;
        default:
            return kH264ProfileHighGuid;
    }
}

void set_vui_bt709(NV_ENC_CONFIG_H264_VUI_PARAMETERS& vui, uint32_t transfer) {
    vui.videoSignalTypePresentFlag = 1;
    vui.videoFormat = 5;  // Unspecified
    vui.videoFullRangeFlag = 0;  // Limited range (16-235)
    vui.colourDescriptionPresentFlag = 1;
    vui.colourPrimaries = 1;  // BT.709
    vui.transferCharacteristics = transfer;
    vui.colourMatrix = 1;  // BT.709
}

int query_cap(const Runtime* rt, void* handle, const GUID& codec_guid, NV_ENC_CAPS cap) {
    NV_ENC_CAPS_PARAM params{};
    params.version = kCapsParamVer;
    params.capsToQuery = cap;
    int value = 0;
    return (rt->fns.nvEncGetEncodeCaps(handle, codec_guid, &params, &value) == NV_ENC_SUCCESS) ? value : 0;
}

void apply_gdr_params(NV_ENC_CONFIG& cfg, uint32_t codec, bool enable_gdr, uint32_t frame_rate) {
    const uint32_t fps = std::max(frame_rate, 1u);
    // 10 s refresh period with a 20-30 frame sweep keeps per-frame intra stripe overhead small (~3-5%)
    // so GDR fits cleanly inside tight low-latency VBV budgets on constrained AV1 UDP paths.
    const uint32_t refresh_period = std::max(fps * 10u, 300u);
    const uint32_t refresh_cnt = std::clamp(fps / 2u, 20u, 30u);
    if (codec == rdx_win_enc::kCodecH264) {
        auto& h264 = cfg.encodeCodecConfig.h264Config;
        h264.enableIntraRefresh = enable_gdr ? 1u : 0u;
        h264.singleSliceIntraRefresh = enable_gdr ? 1u : 0u;
        h264.intraRefreshPeriod = enable_gdr ? refresh_period : 0u;
        h264.intraRefreshCnt = enable_gdr ? refresh_cnt : 0u;
        h264.outputRecoveryPointSEI = enable_gdr ? 1u : 0u;
    } else if (codec == rdx_win_enc::kCodecHevc || codec == rdx_win_enc::kCodecHevc444) {
        auto& hevc = cfg.encodeCodecConfig.hevcConfig;
        hevc.enableIntraRefresh = enable_gdr ? 1u : 0u;
        hevc.singleSliceIntraRefresh = enable_gdr ? 1u : 0u;
        hevc.intraRefreshPeriod = enable_gdr ? refresh_period : 0u;
        hevc.intraRefreshCnt = enable_gdr ? refresh_cnt : 0u;
        hevc.outputRecoveryPointSEI = enable_gdr ? 1u : 0u;
    } else if (codec == rdx_win_enc::kCodecAv1) {
        auto& av1 = cfg.encodeCodecConfig.av1Config;
        av1.enableIntraRefresh = enable_gdr ? 1u : 0u;
        av1.intraRefreshPeriod = enable_gdr ? refresh_period : 0u;
        av1.intraRefreshCnt = enable_gdr ? refresh_cnt : 0u;
    }
}

void configure_codec_params(NV_ENC_CONFIG& cfg, uint32_t codec, uint32_t transfer, bool enable_gdr,
                            bool enable_rpi, uint32_t ltr_num_frames, uint32_t frame_rate) {
    if (codec == rdx_win_enc::kCodecH264) {
        auto& h264 = cfg.encodeCodecConfig.h264Config;
        h264.idrPeriod = kInfiniteGopLength;
        h264.repeatSPSPPS = 1;
        h264.disableSPSPPS = 0;
        h264.outputAUD = 0;
        h264.chromaFormatIDC = 1;
        if (enable_rpi && ltr_num_frames > 0) {
            h264.enableLTR = 1;
            h264.ltrTrustMode = 1;
            h264.ltrNumFrames = ltr_num_frames;
            h264.maxNumRefFrames = std::max(h264.maxNumRefFrames, 6u);
        }
        set_vui_bt709(h264.h264VUIParameters, transfer);
    } else if (codec == rdx_win_enc::kCodecHevc || codec == rdx_win_enc::kCodecHevc444) {
        auto& hevc = cfg.encodeCodecConfig.hevcConfig;
        hevc.idrPeriod = kInfiniteGopLength;
        hevc.repeatSPSPPS = 1;
        hevc.disableSPSPPS = 0;
        hevc.outputAUD = 0;
        hevc.chromaFormatIDC = (codec == rdx_win_enc::kCodecHevc444) ? 3u : 1u;
        hevc.pixelBitDepthMinus8 = 0;
        if (enable_rpi && ltr_num_frames > 0) {
            hevc.enableLTR = 1;
            hevc.ltrTrustMode = 1;
            hevc.ltrNumFrames = ltr_num_frames;
            hevc.maxNumRefFramesInDPB = std::max(hevc.maxNumRefFramesInDPB, 6u);
        }
        set_vui_bt709(hevc.hevcVUIParameters, transfer);
    } else if (codec == rdx_win_enc::kCodecAv1) {
        auto& av1 = cfg.encodeCodecConfig.av1Config;
        av1.idrPeriod = kInfiniteGopLength;
        av1.repeatSeqHdr = 1;
        av1.disableSeqHdr = 0;
        av1.outputAnnexBFormat = 0;
        av1.chromaFormatIDC = 1;
        av1.inputPixelBitDepthMinus8 = 0;
        av1.pixelBitDepthMinus8 = 0;
        av1.enableBitstreamPadding = 0;
        av1.colorPrimaries = 1;  // BT.709
        av1.transferCharacteristics = transfer;
        av1.matrixCoefficients = 1;  // BT.709
        av1.colorRange = 0;  // Limited range (16-235)
        av1.chromaSamplePosition = 1;  // CSP_VERTICAL (left-sited, matching YCBCR_STUDIO_G22_LEFT_P709)
    }
    apply_gdr_params(cfg, codec, enable_gdr, frame_rate);
}

// Adaptive NVENC preset: P4 at cellular/WAN bitrates (<8 Mbps, <=60 fps) and P3 up to 25 Mbps
// (<=60 fps) so sessions starting at 25 Mbps aren't locked to P1's poor bits/quality when
// bandwidth drops; P1 at >60 fps high-refresh or >25 Mbps LAN for minimum encode latency.
GUID select_preset_guid(uint32_t bitrate_bps, uint32_t frame_rate) {
    if (frame_rate <= 60 && bitrate_bps < 8'000'000u) return kPresetP4Guid;
    if (frame_rate <= 60 && bitrate_bps <= 25'000'000u) return kPresetP3Guid;
    return kPresetP1Guid;
}

GUID select_reconfigure_preset(const GUID& current, uint32_t bitrate_bps, uint32_t frame_rate) {
    if (frame_rate > 60) return kPresetP1Guid;
    if (guid_equal(current, kPresetP4Guid)) {
        if (bitrate_bps >= 18'000'000u) return kPresetP1Guid;
        if (bitrate_bps >= 10'000'000u) return kPresetP3Guid;
        return kPresetP4Guid;
    }
    if (guid_equal(current, kPresetP3Guid)) {
        if (bitrate_bps < 8'000'000u) return kPresetP4Guid;
        if (bitrate_bps >= 28'000'000u) return kPresetP1Guid;
        return kPresetP3Guid;
    }
    if (bitrate_bps < 8'000'000u) return kPresetP4Guid;
    if (bitrate_bps < 16'000'000u) return kPresetP3Guid;
    return kPresetP1Guid;
}

bool want_gdr_for_codec(uint32_t codec, bool caps_gdr, bool rpi_enabled, uint32_t bitrate_bps) {
    if (rpi_enabled || !caps_gdr) return false;
    const uint32_t min_bps = (codec == rdx_win_enc::kCodecAv1) ? kAv1GdrMinBitrateBps : kGdrMinBitrateBps;
    return bitrate_bps >= min_bps;
}

uint32_t qp_block_size_of(uint32_t codec) {
    switch (codec) {
        case rdx_win_enc::kCodecH264:
            return 16;
        case rdx_win_enc::kCodecHevc:
        case rdx_win_enc::kCodecHevc444:
            return 32;
        default:
            return 64;
    }
}

void log_nvenc_error(const Runtime* rt, void* handle, const char* step, NVENCSTATUS status) {
    const char* detail = (rt && handle && rt->fns.nvEncGetLastErrorString)
                             ? rt->fns.nvEncGetLastErrorString(handle)
                             : nullptr;
    std::fprintf(stderr, "direct media: NVENC %s failed (status %u%s%s)\n", step,
                 static_cast<unsigned>(status), (detail && *detail) ? ": " : "",
                 (detail && *detail) ? detail : "");
    std::fflush(stderr);
}

}  // namespace

void NvencSession::apply_rate_config(uint32_t bitrate_bps, uint32_t frame_rate, uint32_t max_qp) {
    const uint32_t fps = std::max(frame_rate, 1u);
    init_params_.frameRateNum = fps;
    init_params_.frameRateDen = 1;

    NV_ENC_RC_PARAMS& rc = encode_config_.rcParams;
    rc.version = kRcParamsVer;
    rc.rateControlMode = NV_ENC_PARAMS_RC_CBR;
    rc.averageBitRate = bitrate_bps;
    rc.maxBitRate = bitrate_bps;
    // Tight low-latency CBR VBV: below 12 Mbps, clamp to ~2 frame intervals (8 KiB floor, 250 ms
    // ceiling) so constrained links cannot emit multi-hundred-millisecond bursts (e.g. eliminating
    // the old 524 ms floor at 1 Mbps). Above 12 Mbps LAN, allow 250 ms up to 1 MB.
    uint32_t vbv = 0;
    if (bitrate_bps < kConstrainedBitrateBps) {
        const uint64_t two_frame_bits = (static_cast<uint64_t>(bitrate_bps) * 2u) / fps;
        const uint64_t max_constrained = std::max<uint64_t>(kMinVbvBits, bitrate_bps / 4u);
        vbv = static_cast<uint32_t>(std::clamp<uint64_t>(two_frame_bits, kMinVbvBits, max_constrained));
    } else {
        vbv = std::clamp(bitrate_bps / 4u, kMinVbvBits, kMaxVbvBits);
    }
    rc.vbvBufferSize = vbv;
    rc.vbvInitialDelay = vbv;
    // Bound IDR size under tight VBV on H.264/HEVC (SDK 12.0 lowDelayKeyFrameScale).
    rc.lowDelayKeyFrameScale =
        (low_delay_kf_scale_supported_ && codec_ != rdx_win_enc::kCodecAv1 && bitrate_bps < kConstrainedBitrateBps)
            ? 2u
            : 0u;
    rc.enableAQ = 1;
    rc.aqStrength = 2;
    rc.enableLookahead = 0;
    rc.enableTemporalAQ = 0;
    rc.zeroReorderDelay = (codec_ != rdx_win_enc::kCodecAv1) ? 1u : 0u;
    rc.qpMapMode = qp_map_config_enabled_ ? NV_ENC_QP_MAP_DELTA : NV_ENC_QP_MAP_DISABLED;
    if (max_qp > 0) {
        // Below 2 Mbps, relax tight caller QP caps to a protective soft ceiling (QP 44) instead
        // of disabling enableMaxQP altogether (which let AV1 qindex collapse to 255).
        const uint32_t effective_qp =
            (bitrate_bps < kLowBitrateThresholdBps) ? std::max(max_qp, kLowBitrateMaxQpFloor) : max_qp;
        rc.enableMaxQP = 1;
        // AV1 qindex is non-linear across 0..255; scaling by 4x (capped at 220) tracks H.264/HEVC
        // perceptual sharpness without collapsing into waxy CDEF blur.
        const uint32_t qp = (codec_ == rdx_win_enc::kCodecAv1)
                                ? std::min(effective_qp * 4u, kAv1MaxQIndex)
                                : std::min(effective_qp, 51u);
        rc.maxQP.qpInterP = qp;
        rc.maxQP.qpInterB = qp;
        rc.maxQP.qpIntra = qp;
    } else {
        rc.enableMaxQP = 0;
        rc.maxQP = {};
    }

    bitrate_ = bitrate_bps;
    frame_rate_ = fps;
    max_qp_ = max_qp;
}

bool NvencSession::build_qp_delta_map(const RECT* dirty_rects, uint32_t dirty_count) {
    if (!qp_delta_map_enabled_ || qp_delta_map_.empty()) return false;
    if (!dirty_rects || dirty_count == 0 || bitrate_ < kLowBitrateThresholdBps || bitrate_ >= 12'000'000) {
        std::fill(qp_delta_map_.begin(), qp_delta_map_.end(), int8_t{0});
        return false;
    }
    // AV1 qindex spans 0..255 (~4x the 0..51 scale of H.264/HEVC), so scale ROI offsets by 4x.
    const int8_t static_delta = (codec_ == rdx_win_enc::kCodecAv1) ? int8_t{8} : int8_t{2};
    const int8_t dirty_delta = (codec_ == rdx_win_enc::kCodecAv1) ? int8_t{-16} : int8_t{-4};
    std::fill(qp_delta_map_.begin(), qp_delta_map_.end(), static_delta);
    const uint32_t bs = qp_block_size_;
    uint32_t dirty_blocks = 0;
    for (uint32_t i = 0; i < dirty_count; ++i) {
        const RECT& r = dirty_rects[i];
        if (r.right <= r.left || r.bottom <= r.top) continue;
        const uint32_t x0 = static_cast<uint32_t>(std::max<LONG>(0, r.left)) / bs;
        const uint32_t y0 = static_cast<uint32_t>(std::max<LONG>(0, r.top)) / bs;
        const uint32_t x1 =
            std::min(qp_grid_w_,
                     (static_cast<uint32_t>(std::clamp<LONG>(r.right, 0, static_cast<LONG>(width_))) + bs - 1) / bs);
        const uint32_t y1 =
            std::min(qp_grid_h_,
                     (static_cast<uint32_t>(std::clamp<LONG>(r.bottom, 0, static_cast<LONG>(height_))) + bs - 1) / bs);
        for (uint32_t by = y0; by < y1; ++by) {
            int8_t* row = qp_delta_map_.data() + static_cast<size_t>(by) * qp_grid_w_;
            for (uint32_t bx = x0; bx < x1; ++bx) {
                if (row[bx] != dirty_delta) {
                    row[bx] = dirty_delta;
                    ++dirty_blocks;
                }
            }
        }
    }
    // If nothing changed or >75% of the frame changed (full-screen video/scroll), neutralize map.
    if (dirty_blocks == 0 || dirty_blocks * 4 > qp_delta_map_.size() * 3) {
        std::fill(qp_delta_map_.begin(), qp_delta_map_.end(), int8_t{0});
        return false;
    }
    return true;
}

bool NvencSession::open(const OpenParams& params, NVENCSTATUS* status_out) {
    close();
    const Runtime* rt = runtime();
    GUID codec_guid{};
    if (!rt || !params.device || !params.surfaces || params.surface_count == 0 || params.width < 2 ||
        params.height < 2 || !codec_guid_of(params.codec, codec_guid)) {
        if (status_out) *status_out = NV_ENC_ERR_INVALID_PARAM;
        return false;
    }

    NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS open_params{};
    open_params.version = kOpenSessionExParamsVer;
    open_params.deviceType = NV_ENC_DEVICE_TYPE_DIRECTX;
    open_params.device = params.device;
    open_params.apiVersion = kApiVersion;

    NVENCSTATUS status = rt->fns.nvEncOpenEncodeSessionEx(&open_params, &handle_);
    if (status != NV_ENC_SUCCESS || !handle_) {
        log_nvenc_error(rt, nullptr, "OpenEncodeSessionEx", status);
        if (status_out) *status_out = status;
        return false;
    }

    codec_ = params.codec;
    width_ = params.width;
    height_ = params.height;
    buffer_format_ = (codec_ == rdx_win_enc::kCodecHevc444) ? NV_ENC_BUFFER_FORMAT_ARGB : NV_ENC_BUFFER_FORMAT_NV12;
    frame_idx_ = 0;

    GUID preset_guid = select_preset_guid(params.bitrate_bps, params.frame_rate);
    NV_ENC_PRESET_CONFIG preset{};
    preset.version = kPresetConfigVer;
    preset.presetCfg.version = kConfigVer;
    status = rt->fns.nvEncGetEncodePresetConfigEx(handle_, codec_guid, preset_guid,
                                                  NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY, &preset);
    if (status != NV_ENC_SUCCESS && !guid_equal(preset_guid, kPresetP1Guid)) {
        preset_guid = kPresetP1Guid;
        preset = {};
        preset.version = kPresetConfigVer;
        preset.presetCfg.version = kConfigVer;
        status = rt->fns.nvEncGetEncodePresetConfigEx(handle_, codec_guid, preset_guid,
                                                      NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY, &preset);
    }
    if (status != NV_ENC_SUCCESS) {
        log_nvenc_error(rt, handle_, "GetEncodePresetConfigEx", status);
        close();
        if (status_out) *status_out = status;
        return false;
    }

    encode_config_ = preset.presetCfg;
    encode_config_.version = kConfigVer;
    encode_config_.profileGUID = profile_guid_of(codec_);
    encode_config_.gopLength = kInfiniteGopLength;
    encode_config_.frameIntervalP = 1;  // Zero B-frames

    init_params_ = {};
    init_params_.version = kInitializeParamsVer;
    init_params_.encodeGUID = codec_guid;
    init_params_.presetGUID = preset_guid;
    init_params_.tuningInfo = NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY;
    init_params_.encodeWidth = width_;
    init_params_.encodeHeight = height_;
    init_params_.darWidth = width_;
    init_params_.darHeight = height_;
    init_params_.enableEncodeAsync = 0;
    init_params_.enablePTD = 1;

    const bool caps_drc = query_cap(rt, handle_, codec_guid, kCapSupportDynResChange) > 0;
    const int hw_max_w = query_cap(rt, handle_, codec_guid, NV_ENC_CAPS_WIDTH_MAX);
    const int hw_max_h = query_cap(rt, handle_, codec_guid, NV_ENC_CAPS_HEIGHT_MAX);
    uint32_t drc_max_w = std::max(width_, params.max_width & ~1u);
    uint32_t drc_max_h = std::max(height_, params.max_height & ~1u);
    if (hw_max_w > 0) drc_max_w = std::max(width_, std::min(drc_max_w, static_cast<uint32_t>(hw_max_w) & ~1u));
    if (hw_max_h > 0) drc_max_h = std::max(height_, std::min(drc_max_h, static_cast<uint32_t>(hw_max_h) & ~1u));
    caps_drc_ = caps_drc;
    max_width_ = caps_drc_ ? drc_max_w : width_;
    max_height_ = caps_drc_ ? drc_max_h : height_;
    init_params_.maxEncodeWidth = max_width_;
    init_params_.maxEncodeHeight = max_height_;
    init_params_.encodeConfig = &encode_config_;

    const bool is_h264_or_hevc =
        codec_ == rdx_win_enc::kCodecH264 || codec_ == rdx_win_enc::kCodecHevc ||
        codec_ == rdx_win_enc::kCodecHevc444;
    // Enable NV_ENC_QP_MAP_DELTA for dirty-rect ROI across H.264, HEVC, HEVC 4:4:4, and AV1
    // (64x64 SuperBlocks on AV1), with safe init-time and live encode-time fallback if the driver
    // refuses it alongside AQ or on an older architecture.
    qp_map_config_enabled_ = true;
    qp_delta_map_enabled_ = true;
    low_delay_kf_scale_supported_ = true;
    preset_reconfigure_supported_ = true;
    apply_rate_config(params.bitrate_bps, params.frame_rate, params.max_qp);

    const bool caps_gdr = query_cap(rt, handle_, codec_guid, NV_ENC_CAPS_SUPPORT_INTRA_REFRESH) > 0;
    const bool caps_rpi = query_cap(rt, handle_, codec_guid, NV_ENC_CAPS_SUPPORT_REF_PIC_INVALIDATION) > 0;
    const int max_ltr = query_cap(rt, handle_, codec_guid, NV_ENC_CAPS_NUM_MAX_LTR_FRAMES);
    const uint32_t ltr_frames =
        (is_h264_or_hevc && max_ltr > 0) ? std::min<uint32_t>(4u, static_cast<uint32_t>(max_ltr)) : 0u;
    caps_gdr_ = caps_gdr;
    ltr_frames_ = ltr_frames;
    const bool want_gdr = want_gdr_for_codec(codec_, caps_gdr, false, params.bitrate_bps);
    const bool want_rpi =
        is_h264_or_hevc && caps_rpi && ltr_frames > 0 && rt->fns.nvEncInvalidateRefFrames != nullptr;

    // Keep base_config immutable across all mode/ROI/DRC retries so an unrelated qpMapMode, RPI,
    // GDR, or DRC failure never poisons low_delay_kf_scale_supported_.
    const NV_ENC_CONFIG base_config = encode_config_;
    const uint32_t base_kf_scale = base_config.rcParams.lowDelayKeyFrameScale;
    auto try_init_one = [&](bool enable_gdr, bool enable_rpi, bool enable_qp_map) -> NVENCSTATUS {
        struct InitAttempt {
            uint32_t transfer;
            uint32_t kf_scale;
        };
        const InitAttempt attempts[4] = {
            {13u, base_kf_scale},
            {1u, base_kf_scale},
            {13u, 0u},
            {1u, 0u},
        };
        const size_t attempt_count = (base_kf_scale != 0u) ? 4u : 2u;
        NVENCSTATUS res = NV_ENC_ERR_UNSUPPORTED_PARAM;
        for (size_t i = 0; i < attempt_count; ++i) {
            const InitAttempt& a = attempts[i];
            encode_config_ = base_config;
            encode_config_.rcParams.lowDelayKeyFrameScale = a.kf_scale;
            encode_config_.rcParams.qpMapMode = enable_qp_map ? NV_ENC_QP_MAP_DELTA : NV_ENC_QP_MAP_DISABLED;
            configure_codec_params(encode_config_, codec_, a.transfer, enable_gdr, enable_rpi, ltr_frames, frame_rate_);
            res = rt->fns.nvEncInitializeEncoder(handle_, &init_params_);
            if (res == NV_ENC_SUCCESS) {
                gdr_enabled_ = enable_gdr;
                rpi_enabled_ = enable_rpi;
                qp_map_config_enabled_ = enable_qp_map;
                qp_delta_map_enabled_ = enable_qp_map;
                transfer_ = a.transfer;
                if (base_kf_scale != 0u && a.kf_scale == 0u) {
                    low_delay_kf_scale_supported_ = false;
                }
                return res;
            }
        }
        return res;
    };
    auto try_init = [&](bool enable_gdr, bool enable_rpi) -> NVENCSTATUS {
        const NVENCSTATUS with_roi = try_init_one(enable_gdr, enable_rpi, true);
        if (with_roi == NV_ENC_SUCCESS) return with_roi;
        return try_init_one(enable_gdr, enable_rpi, false);
    };

    // NVENC hardware/driver forbids using nvEncInvalidateRefFrames simultaneously with periodic
    // Intra-Refresh (enableIntraRefresh=1 causes nvEncInvalidateRefFrames to return
    // NV_ENC_ERR_UNSUPPORTED_PARAM, status 12). Prefer LTR + RPI on codecs that support it
    // (H.264, HEVC, HEVC 4:4:4) for immediate feedback-driven reference recovery without IDR
    // spikes, and use periodic GDR on codecs without LTR/RPI (AV1, or fallback if RPI fails).
    auto attempt_init_modes = [&]() -> NVENCSTATUS {
        NVENCSTATUS res = NV_ENC_ERR_UNSUPPORTED_PARAM;
        if (want_rpi) {
            res = try_init(false, true);
        }
        if (res != NV_ENC_SUCCESS && want_gdr) {
            res = try_init(true, false);
        }
        if (res != NV_ENC_SUCCESS) {
            // Graceful fallback without GDR/LTR so encoding never regresses.
            res = try_init(false, false);
        }
        return res;
    };
    status = attempt_init_modes();
    if (status != NV_ENC_SUCCESS && (max_width_ != width_ || max_height_ != height_)) {
        // Driver rejected wider DRC maxEncode bounds: fall back to exact dimensions so open succeeds.
        caps_drc_ = false;
        max_width_ = width_;
        max_height_ = height_;
        init_params_.maxEncodeWidth = width_;
        init_params_.maxEncodeHeight = height_;
        status = attempt_init_modes();
    }
    if (status != NV_ENC_SUCCESS) {
        log_nvenc_error(rt, handle_, "InitializeEncoder", status);
        close();
        if (status_out) *status_out = status;
        return false;
    }

    if (qp_delta_map_enabled_) {
        qp_block_size_ = qp_block_size_of(codec_);
        qp_grid_w_ = (width_ + qp_block_size_ - 1) / qp_block_size_;
        qp_grid_h_ = (height_ + qp_block_size_ - 1) / qp_block_size_;
        qp_delta_map_.assign(static_cast<size_t>(qp_grid_w_) * qp_grid_h_, int8_t{0});
    }

    refresh_sequence_header();

    NV_ENC_CREATE_BITSTREAM_BUFFER bs{};
    bs.version = kCreateBitstreamBufferVer;
    status = rt->fns.nvEncCreateBitstreamBuffer(handle_, &bs);
    if (status != NV_ENC_SUCCESS || !bs.bitstreamBuffer) {
        log_nvenc_error(rt, handle_, "CreateBitstreamBuffer", status);
        close();
        if (status_out) *status_out = status;
        return false;
    }
    bitstream_ = bs.bitstreamBuffer;

    if (!register_surfaces(params.surfaces, params.surface_count, width_, height_, status_out)) {
        close();
        return false;
    }

    if (status_out) *status_out = NV_ENC_SUCCESS;
    return true;
}

void NvencSession::refresh_sequence_header() {
    header_.clear();
    const Runtime* rt = runtime();
    if (!rt || !handle_ || !rt->fns.nvEncGetSequenceParams) return;
    std::vector<uint8_t> seq_buf(1024);
    uint32_t out_size = 0;
    NV_ENC_SEQUENCE_PARAM_PAYLOAD payload{};
    payload.version = kSequenceParamPayloadVer;
    payload.inBufferSize = static_cast<uint32_t>(seq_buf.size());
    payload.spsppsBuffer = seq_buf.data();
    payload.outSPSPPSPayloadSize = &out_size;
    if (rt->fns.nvEncGetSequenceParams(handle_, &payload) == NV_ENC_SUCCESS && out_size > 0 &&
        out_size <= seq_buf.size()) {
        seq_buf.resize(out_size);
        header_ = std::move(seq_buf);
    }
}

void NvencSession::unregister_surfaces() {
    const Runtime* rt = runtime();
    if (rt && handle_) {
        for (void* reg : registered_) {
            if (reg) rt->fns.nvEncUnregisterResource(handle_, reg);
        }
    }
    registered_.clear();
}

bool NvencSession::register_surfaces(ID3D11Texture2D* const* surfaces, uint32_t surface_count,
                                     uint32_t width, uint32_t height, NVENCSTATUS* status_out) {
    const Runtime* rt = runtime();
    if (!rt || !handle_ || !surfaces || surface_count == 0) {
        if (status_out) *status_out = NV_ENC_ERR_INVALID_PARAM;
        return false;
    }
    registered_.reserve(surface_count);
    for (uint32_t i = 0; i < surface_count; ++i) {
        NV_ENC_REGISTER_RESOURCE reg{};
        reg.version = kRegisterResourceVer;
        reg.resourceType = NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX;
        reg.width = width;
        reg.height = height;
        reg.pitch = 0;
        reg.subResourceIndex = 0;
        reg.resourceToRegister = surfaces[i];
        reg.bufferFormat = buffer_format_;
        reg.bufferUsage = NV_ENC_INPUT_IMAGE;
        const NVENCSTATUS status = rt->fns.nvEncRegisterResource(handle_, &reg);
        if (status != NV_ENC_SUCCESS || !reg.registeredResource) {
            log_nvenc_error(rt, handle_, "RegisterResource", status);
            unregister_surfaces();
            if (status_out) *status_out = status;
            return false;
        }
        registered_.push_back(reg.registeredResource);
    }
    return true;
}

bool NvencSession::can_reconfigure_resolution(uint32_t width, uint32_t height) const {
    return handle_ != nullptr && caps_drc_ && width >= 2 && height >= 2 && (width & 1u) == 0 &&
           (height & 1u) == 0 && width <= max_width_ && height <= max_height_;
}

bool NvencSession::reconfigure(uint32_t bitrate_bps, uint32_t frame_rate, uint32_t max_qp,
                               NVENCSTATUS* status_out) {
    const Runtime* rt = runtime();
    if (!rt || !handle_) {
        if (status_out) *status_out = NV_ENC_ERR_ENCODER_NOT_INITIALIZED;
        return false;
    }
    const uint32_t fps = std::max(frame_rate, 1u);
    if (bitrate_bps == bitrate_ && fps == frame_rate_ && max_qp == max_qp_) {
        if (status_out) *status_out = NV_ENC_SUCCESS;
        return true;
    }

    const NV_ENC_INITIALIZE_PARAMS prev_init = init_params_;
    const NV_ENC_CONFIG prev_cfg = encode_config_;
    const uint32_t prev_bitrate = bitrate_;
    const uint32_t prev_fps = frame_rate_;
    const uint32_t prev_max_qp = max_qp_;
    const bool prev_gdr = gdr_enabled_;

    apply_rate_config(bitrate_bps, fps, max_qp);

    // Allow adaptive P3/P4 selection when bitrate becomes constrained (<16 / <8 Mbps) via live
    // reconfigure when the driver supports preset switching, falling back to rate-only cleanly.
    const GUID desired_preset = select_reconfigure_preset(init_params_.presetGUID, bitrate_bps, fps);
    bool tried_preset_switch = false;
    const NV_ENC_CONFIG rate_only_cfg = encode_config_;
    NV_ENC_CONFIG preset_base_cfg{};
    if (preset_reconfigure_supported_ && !guid_equal(desired_preset, init_params_.presetGUID)) {
        NV_ENC_PRESET_CONFIG preset{};
        preset.version = kPresetConfigVer;
        preset.presetCfg.version = kConfigVer;
        if (rt->fns.nvEncGetEncodePresetConfigEx(handle_, init_params_.encodeGUID, desired_preset,
                                                 NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY, &preset) == NV_ENC_SUCCESS) {
            encode_config_ = preset.presetCfg;
            encode_config_.version = kConfigVer;
            encode_config_.profileGUID = profile_guid_of(codec_);
            encode_config_.gopLength = kInfiniteGopLength;
            encode_config_.frameIntervalP = 1;
            apply_rate_config(bitrate_bps, fps, max_qp);
            configure_codec_params(encode_config_, codec_, transfer_, prev_gdr, rpi_enabled_, ltr_frames_, fps);
            preset_base_cfg = encode_config_;
            tried_preset_switch = true;
        }
    }

    // When periodic GDR is the active recovery mode (no LTR/RPI), keep AV1 GDR active on
    // constrained/lossy UDP paths down to 1 Mbps and re-apply if crossing the threshold.
    const bool want_gdr = want_gdr_for_codec(codec_, caps_gdr_, rpi_enabled_, bitrate_bps);
    const bool toggling_gdr = want_gdr != gdr_enabled_;
    const uint32_t wanted_kf_scale = rate_only_cfg.rcParams.lowDelayKeyFrameScale;
    const bool has_kf = wanted_kf_scale != 0u;

    auto try_reconf = [&](bool use_preset, bool apply_gdr_toggle, bool use_kf_scale) -> NVENCSTATUS {
        init_params_.presetGUID = use_preset ? desired_preset : prev_init.presetGUID;
        encode_config_ = use_preset ? preset_base_cfg : rate_only_cfg;
        if (!use_preset) {
            encode_config_.encodeCodecConfig = prev_cfg.encodeCodecConfig;
        }
        if (apply_gdr_toggle) {
            apply_gdr_params(encode_config_, codec_, want_gdr, fps);
        }
        encode_config_.rcParams.lowDelayKeyFrameScale = use_kf_scale ? wanted_kf_scale : 0u;
        NV_ENC_RECONFIGURE_PARAMS reconf{};
        reconf.version = kReconfigureParamsVer;
        reconf.reInitEncodeParams = init_params_;
        reconf.reInitEncodeParams.encodeConfig = &encode_config_;
        reconf.resetEncoder = 0;
        reconf.forceIDR = 0;
        return rt->fns.nvEncReconfigureEncoder(handle_, &reconf);
    };

    // Isolate optional reconfigure deltas cleanly: revert mid-stream GDR toggles before blaming
    // preset switching or lowDelayKeyFrameScale, and latch sticky *_supported_ flags only when
    // removing that specific feature actually makes reconfigure succeed.
    bool final_gdr_toggled = toggling_gdr;
    bool dropped_preset = false;
    bool dropped_kf = false;
    NVENCSTATUS status = try_reconf(tried_preset_switch, toggling_gdr, has_kf);
    if (status != NV_ENC_SUCCESS && toggling_gdr) {
        status = try_reconf(tried_preset_switch, false, has_kf);
        if (status == NV_ENC_SUCCESS) {
            final_gdr_toggled = false;
        }
    }
    if (status != NV_ENC_SUCCESS && tried_preset_switch) {
        if (toggling_gdr) {
            status = try_reconf(false, true, has_kf);
            if (status == NV_ENC_SUCCESS) {
                dropped_preset = true;
                final_gdr_toggled = true;
            }
        }
        if (status != NV_ENC_SUCCESS) {
            status = try_reconf(false, false, has_kf);
            if (status == NV_ENC_SUCCESS) {
                dropped_preset = true;
                final_gdr_toggled = false;
            }
        }
    }
    if (status != NV_ENC_SUCCESS && has_kf) {
        if (tried_preset_switch) {
            if (toggling_gdr) {
                status = try_reconf(true, true, false);
                if (status == NV_ENC_SUCCESS) {
                    dropped_kf = true;
                    final_gdr_toggled = true;
                }
            }
            if (status != NV_ENC_SUCCESS) {
                status = try_reconf(true, false, false);
                if (status == NV_ENC_SUCCESS) {
                    dropped_kf = true;
                    final_gdr_toggled = false;
                }
            }
        }
        if (status != NV_ENC_SUCCESS && toggling_gdr) {
            status = try_reconf(false, true, false);
            if (status == NV_ENC_SUCCESS) {
                dropped_kf = true;
                dropped_preset = tried_preset_switch;
                final_gdr_toggled = true;
            }
        }
        if (status != NV_ENC_SUCCESS) {
            status = try_reconf(false, false, false);
            if (status == NV_ENC_SUCCESS) {
                dropped_kf = true;
                dropped_preset = tried_preset_switch;
                final_gdr_toggled = false;
            }
        }
    }
    if (status == NV_ENC_SUCCESS) {
        if (dropped_preset) preset_reconfigure_supported_ = false;
        if (dropped_kf) low_delay_kf_scale_supported_ = false;
        if (final_gdr_toggled) gdr_enabled_ = want_gdr;
    }
    if (status != NV_ENC_SUCCESS) {
        init_params_ = prev_init;
        encode_config_ = prev_cfg;
        init_params_.encodeConfig = &encode_config_;
        bitrate_ = prev_bitrate;
        frame_rate_ = prev_fps;
        max_qp_ = prev_max_qp;
        gdr_enabled_ = prev_gdr;
        log_nvenc_error(rt, handle_, "ReconfigureEncoder", status);
        if (status_out) *status_out = status;
        return false;
    }
    if (status_out) *status_out = NV_ENC_SUCCESS;
    return true;
}

bool NvencSession::reconfigure_resolution(uint32_t width, uint32_t height, ID3D11Texture2D* const* surfaces,
                                          uint32_t surface_count, uint32_t bitrate_bps, uint32_t frame_rate,
                                          uint32_t max_qp, NVENCSTATUS* status_out) {
    const Runtime* rt = runtime();
    if (!rt || !handle_ || !can_reconfigure_resolution(width, height)) {
        if (status_out) *status_out = NV_ENC_ERR_UNSUPPORTED_PARAM;
        return false;
    }
    unregister_surfaces();
    if (!register_surfaces(surfaces, surface_count, width, height, status_out)) {
        return false;
    }

    const NV_ENC_INITIALIZE_PARAMS prev_init = init_params_;
    const NV_ENC_CONFIG prev_cfg = encode_config_;
    const uint32_t prev_bitrate = bitrate_;
    const uint32_t prev_fps = frame_rate_;
    const uint32_t prev_max_qp = max_qp_;
    const bool prev_gdr = gdr_enabled_;

    const uint32_t fps = std::max(frame_rate, 1u);
    init_params_.encodeWidth = width;
    init_params_.encodeHeight = height;
    init_params_.darWidth = width;
    init_params_.darHeight = height;
    apply_rate_config(bitrate_bps, fps, max_qp);

    const bool want_gdr = want_gdr_for_codec(codec_, caps_gdr_, rpi_enabled_, bitrate_bps);
    const bool toggling_gdr = want_gdr != gdr_enabled_;
    const NV_ENC_CONFIG drc_base_cfg = encode_config_;
    const uint32_t wanted_kf_scale = drc_base_cfg.rcParams.lowDelayKeyFrameScale;
    const bool has_kf = wanted_kf_scale != 0u;

    auto try_drc = [&](bool apply_gdr_toggle, bool use_kf_scale) -> NVENCSTATUS {
        encode_config_ = drc_base_cfg;
        encode_config_.encodeCodecConfig = prev_cfg.encodeCodecConfig;
        if (apply_gdr_toggle) {
            apply_gdr_params(encode_config_, codec_, want_gdr, fps);
        }
        encode_config_.rcParams.lowDelayKeyFrameScale = use_kf_scale ? wanted_kf_scale : 0u;
        NV_ENC_RECONFIGURE_PARAMS reconf{};
        reconf.version = kReconfigureParamsVer;
        reconf.reInitEncodeParams = init_params_;
        reconf.reInitEncodeParams.encodeConfig = &encode_config_;
        reconf.resetEncoder = 1;
        reconf.forceIDR = 1;
        return rt->fns.nvEncReconfigureEncoder(handle_, &reconf);
    };

    bool final_gdr_toggled = toggling_gdr;
    bool dropped_kf = false;
    NVENCSTATUS status = try_drc(toggling_gdr, has_kf);
    if (status != NV_ENC_SUCCESS && toggling_gdr) {
        status = try_drc(false, has_kf);
        if (status == NV_ENC_SUCCESS) {
            final_gdr_toggled = false;
        }
    }
    if (status != NV_ENC_SUCCESS && has_kf) {
        if (toggling_gdr) {
            status = try_drc(true, false);
            if (status == NV_ENC_SUCCESS) {
                dropped_kf = true;
                final_gdr_toggled = true;
            }
        }
        if (status != NV_ENC_SUCCESS) {
            status = try_drc(false, false);
            if (status == NV_ENC_SUCCESS) {
                dropped_kf = true;
                final_gdr_toggled = false;
            }
        }
    }
    if (status == NV_ENC_SUCCESS) {
        if (dropped_kf) low_delay_kf_scale_supported_ = false;
        if (final_gdr_toggled) gdr_enabled_ = want_gdr;
    }
    if (status != NV_ENC_SUCCESS) {
        init_params_ = prev_init;
        encode_config_ = prev_cfg;
        init_params_.encodeConfig = &encode_config_;
        bitrate_ = prev_bitrate;
        frame_rate_ = prev_fps;
        max_qp_ = prev_max_qp;
        gdr_enabled_ = prev_gdr;
        unregister_surfaces();
        log_nvenc_error(rt, handle_, "ReconfigureResolution", status);
        if (status_out) *status_out = status;
        return false;
    }

    width_ = width;
    height_ = height;
    if (qp_delta_map_enabled_) {
        qp_block_size_ = qp_block_size_of(codec_);
        qp_grid_w_ = (width_ + qp_block_size_ - 1) / qp_block_size_;
        qp_grid_h_ = (height_ + qp_block_size_ - 1) / qp_block_size_;
        qp_delta_map_.assign(static_cast<size_t>(qp_grid_w_) * qp_grid_h_, int8_t{0});
    }
    for (auto& entry : ref_ring_) {
        entry = {};
    }
    ref_ring_head_ = 0;
    has_max_capture_us_ = false;
    max_capture_us_ = 0;
    refresh_sequence_header();
    if (status_out) *status_out = NV_ENC_SUCCESS;
    return true;
}

bool NvencSession::encode(uint32_t surface_index, int64_t capture_us, bool force_key,
                          BitstreamCallback callback, void* callback_ctx,
                          const RECT* dirty_rects, uint32_t dirty_count, NVENCSTATUS* status_out) {
    const Runtime* rt = runtime();
    if (!rt || !handle_ || !bitstream_ || !callback || surface_index >= registered_.size()) {
        if (status_out) *status_out = NV_ENC_ERR_INVALID_PARAM;
        return false;
    }

    NV_ENC_MAP_INPUT_RESOURCE map{};
    map.version = kMapInputResourceVer;
    map.registeredResource = registered_[surface_index];
    NVENCSTATUS status = rt->fns.nvEncMapInputResource(handle_, &map);
    if (status != NV_ENC_SUCCESS || !map.mappedResource) {
        log_nvenc_error(rt, handle_, "MapInputResource", status);
        if (status_out) *status_out = status;
        return false;
    }

    const uint64_t nvenc_ts = ++nvenc_input_ts_;
    NV_ENC_PIC_PARAMS pic{};
    pic.version = kPicParamsVer;
    pic.inputWidth = width_;
    pic.inputHeight = height_;
    pic.inputPitch = width_;
    pic.inputBuffer = map.mappedResource;
    pic.outputBitstream = bitstream_;
    pic.bufferFmt = map.mappedBufferFmt;
    pic.pictureStruct = NV_ENC_PIC_STRUCT_FRAME;
    pic.frameIdx = frame_idx_++;
    pic.inputTimeStamp = nvenc_ts;
    pic.inputDuration = 1'000'000 / std::max(frame_rate_, 1u);
    bool used_qp_map = false;
    if (qp_delta_map_enabled_ && !qp_delta_map_.empty()) {
        if (!force_key) {
            build_qp_delta_map(dirty_rects, dirty_count);
        } else {
            std::fill(qp_delta_map_.begin(), qp_delta_map_.end(), int8_t{0});
        }
        pic.qpDeltaMap = qp_delta_map_.data();
        pic.qpDeltaMapSize = static_cast<uint32_t>(qp_delta_map_.size());
        used_qp_map = true;
    }
    if (force_key) {
        if (codec_ == rdx_win_enc::kCodecAv1) {
            // AV1: FORCEINTRA alone emits INTRA_ONLY_FRAME; FORCEIDR emits a true shown KEY_FRAME
            // with the Sequence Header OBU (repeatSeqHdr=1 / OUTPUT_SPSPPS).
            pic.encodePicFlags =
                NV_ENC_PIC_FLAG_FORCEINTRA | NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS;
        } else {
            pic.encodePicFlags = NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS;
        }
    }

    status = rt->fns.nvEncEncodePicture(handle_, &pic);
    if (used_qp_map && (status == NV_ENC_ERR_INVALID_PARAM || status == NV_ENC_ERR_UNSUPPORTED_PARAM)) {
        // Safe live fallback if the driver refuses qpDeltaMap at encode time: disable qpMapMode
        // via live reconfigure (when accepted) and retry the same picture without ROI bias.
        const uint32_t prev_qp_mode = encode_config_.rcParams.qpMapMode;
        encode_config_.rcParams.qpMapMode = NV_ENC_QP_MAP_DISABLED;
        NV_ENC_RECONFIGURE_PARAMS reconf{};
        reconf.version = kReconfigureParamsVer;
        reconf.reInitEncodeParams = init_params_;
        reconf.reInitEncodeParams.encodeConfig = &encode_config_;
        reconf.resetEncoder = 0;
        reconf.forceIDR = 0;
        if (rt->fns.nvEncReconfigureEncoder(handle_, &reconf) == NV_ENC_SUCCESS) {
            qp_map_config_enabled_ = false;
            qp_delta_map_enabled_ = false;
            qp_delta_map_.clear();
        } else {
            encode_config_.rcParams.qpMapMode = prev_qp_mode;
        }
        pic.qpDeltaMap = nullptr;
        pic.qpDeltaMapSize = 0;
        status = rt->fns.nvEncEncodePicture(handle_, &pic);
        if (status == NV_ENC_SUCCESS) {
            // Permanently disable ROI map submission for this session even if live qpMapMode
            // reconfigure was refused, so a later DRC never re-allocates the rejected map.
            qp_delta_map_enabled_ = false;
            qp_delta_map_.clear();
        }
    }
    if (status != NV_ENC_SUCCESS) {
        rt->fns.nvEncUnmapInputResource(handle_, map.mappedResource);
        log_nvenc_error(rt, handle_, "EncodePicture", status);
        if (status_out) *status_out = status;
        return false;
    }

    NV_ENC_LOCK_BITSTREAM lock{};
    lock.version = kLockBitstreamVer;
    lock.outputBitstream = bitstream_;
    lock.doNotWait = 0;
    status = rt->fns.nvEncLockBitstream(handle_, &lock);
    if (status != NV_ENC_SUCCESS) {
        rt->fns.nvEncUnmapInputResource(handle_, map.mappedResource);
        log_nvenc_error(rt, handle_, "LockBitstream", status);
        if (status_out) *status_out = status;
        return false;
    }

    const auto* ptr = static_cast<const uint8_t*>(lock.bitstreamBufferPtr);
    if (!ptr || lock.bitstreamSizeInBytes == 0) {
        rt->fns.nvEncUnlockBitstream(handle_, bitstream_);
        rt->fns.nvEncUnmapInputResource(handle_, map.mappedResource);
        if (status_out) *status_out = NV_ENC_ERR_GENERIC;
        return false;
    }
    // Only true IDR frames clear the DPB and carry parameter sets; non-IDR NV_ENC_PIC_TYPE_I
    // frames must not wipe ref_ring_ or be marked as key frames.
    const bool is_key = (lock.pictureType == NV_ENC_PIC_TYPE_IDR);

    int64_t track_us = capture_us;
    bool aliased = false;
    if (is_key) {
        // An IDR clears the DPB: prior reference frames are no longer valid targets for RPI.
        for (auto& entry : ref_ring_) {
            entry = {};
        }
        ref_ring_head_ = 0;
        has_max_capture_us_ = true;
        max_capture_us_ = capture_us;
    } else if (has_max_capture_us_ && capture_us <= max_capture_us_) {
        // Idle refresh or duplicate capture_us: mark every tracked entry at or after capture_us
        // as aliased so a lost refresh sharing capture_us = T with an earlier acked frame is
        // never treated as acknowledged.
        for (auto& entry : ref_ring_) {
            if (entry.valid && entry.capture_us >= capture_us) {
                entry.aliased = true;
            }
        }
        track_us = max_capture_us_;
        aliased = true;
    } else {
        has_max_capture_us_ = true;
        max_capture_us_ = capture_us;
    }
    ref_ring_[ref_ring_head_] = {track_us, nvenc_ts, true, false, aliased};
    ref_ring_head_ = (ref_ring_head_ + 1) % kRefRingSize;

    rt->fns.nvEncUnmapInputResource(handle_, map.mappedResource);

    struct BitstreamUnlockGuard {
        const Runtime* rt;
        void* handle;
        void* bitstream;
        bool& locked;
        ~BitstreamUnlockGuard() {
            locked = false;
            rt->fns.nvEncUnlockBitstream(handle, bitstream);
        }
    };
    bitstream_locked_ = true;
    {
        BitstreamUnlockGuard unlock_guard{rt, handle_, bitstream_, bitstream_locked_};
        callback(callback_ctx, ptr, static_cast<size_t>(lock.bitstreamSizeInBytes), is_key);
    }

    if (status_out) *status_out = NV_ENC_SUCCESS;
    return true;
}

bool NvencSession::invalidate_after(int64_t acked_capture_us, uint32_t* invalidated_count_out) {
    if (invalidated_count_out) *invalidated_count_out = 0;
    const Runtime* rt = runtime();
    if (!rt || !handle_ || !rpi_enabled_ || bitstream_locked_ || !rt->fns.nvEncInvalidateRefFrames) {
        return false;
    }
    auto is_unacked = [acked_capture_us](const RefFrameEntry& entry) {
        return entry.capture_us > acked_capture_us ||
               (entry.capture_us == acked_capture_us && entry.aliased);
    };
    bool has_surviving_ref = false;
    for (const auto& entry : ref_ring_) {
        if (entry.valid && !entry.invalidated && !is_unacked(entry)) {
            has_surviving_ref = true;
            break;
        }
    }
    if (!has_surviving_ref) {
        return false;
    }
    uint32_t invalidated = 0;
    for (size_t offset = 0; offset < kRefRingSize; ++offset) {
        auto& entry = ref_ring_[(ref_ring_head_ + offset) % kRefRingSize];
        if (!entry.valid || entry.invalidated || !is_unacked(entry)) {
            continue;
        }
        const NVENCSTATUS status = rt->fns.nvEncInvalidateRefFrames(handle_, entry.nvenc_ts);
        if (status != NV_ENC_SUCCESS) {
            log_nvenc_error(rt, handle_, "InvalidateRefFrames", status);
            if (invalidated_count_out) *invalidated_count_out = 0;
            return false;
        }
        entry.invalidated = true;
        ++invalidated;
    }
    if (invalidated_count_out) *invalidated_count_out = invalidated;
    return true;
}

void NvencSession::close() {
    const Runtime* rt = runtime();
    if (rt && handle_) {
        unregister_surfaces();
        if (bitstream_) rt->fns.nvEncDestroyBitstreamBuffer(handle_, bitstream_);
        rt->fns.nvEncDestroyEncoder(handle_);
    }
    registered_.clear();
    bitstream_ = nullptr;
    handle_ = nullptr;
    header_.clear();
    qp_delta_map_.clear();
    qp_block_size_ = 16;
    qp_grid_w_ = 0;
    qp_grid_h_ = 0;
    codec_ = 0;
    width_ = 0;
    height_ = 0;
    max_width_ = 0;
    max_height_ = 0;
    bitrate_ = 0;
    frame_rate_ = 60;
    max_qp_ = 0;
    transfer_ = 13;
    ltr_frames_ = 0;
    frame_idx_ = 0;
    nvenc_input_ts_ = 0;
    for (auto& entry : ref_ring_) {
        entry = {};
    }
    ref_ring_head_ = 0;
    has_max_capture_us_ = false;
    max_capture_us_ = 0;
    caps_gdr_ = false;
    caps_drc_ = false;
    gdr_enabled_ = false;
    rpi_enabled_ = false;
    qp_map_config_enabled_ = false;
    qp_delta_map_enabled_ = false;
    low_delay_kf_scale_supported_ = true;
    preset_reconfigure_supported_ = true;
    bitstream_locked_ = false;
}

uint32_t probe_codecs(IDXGIAdapter1* adapter) {
    const Runtime* rt = runtime();
    if (!rt || !adapter) return 0;

    DXGI_ADAPTER_DESC1 desc{};
    if (FAILED(adapter->GetDesc1(&desc)) || desc.VendorId != rdx_win_enc::kVendorNvidia) return 0;

    ComPtr<ID3D11Device> device;
    ComPtr<ID3D11DeviceContext> context;
    D3D_FEATURE_LEVEL level{};
    if (FAILED(D3D11CreateDevice(adapter, D3D_DRIVER_TYPE_UNKNOWN, nullptr,
                                 D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                                 nullptr, 0, D3D11_SDK_VERSION, &device, &level, &context))) {
        return 0;
    }

    NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS open_params{};
    open_params.version = kOpenSessionExParamsVer;
    open_params.deviceType = NV_ENC_DEVICE_TYPE_DIRECTX;
    open_params.device = device.Get();
    open_params.apiVersion = kApiVersion;

    void* handle = nullptr;
    if (rt->fns.nvEncOpenEncodeSessionEx(&open_params, &handle) != NV_ENC_SUCCESS || !handle) {
        return 0;
    }

    uint32_t found = 0;
    uint32_t guid_count = 0;
    if (rt->fns.nvEncGetEncodeGUIDCount(handle, &guid_count) == NV_ENC_SUCCESS && guid_count > 0 &&
        guid_count <= 64) {
        std::vector<GUID> guids(guid_count);
        uint32_t out_count = 0;
        if (rt->fns.nvEncGetEncodeGUIDs(handle, guids.data(), guid_count, &out_count) == NV_ENC_SUCCESS) {
            for (uint32_t i = 0; i < out_count; ++i) {
                if (guid_equal(guids[i], kCodecH264Guid)) {
                    found |= rdx_win_enc::codec_bit(rdx_win_enc::kCodecH264);
                } else if (guid_equal(guids[i], kCodecHevcGuid)) {
                    found |= rdx_win_enc::codec_bit(rdx_win_enc::kCodecHevc);
                    NV_ENC_CAPS_PARAM caps{};
                    caps.version = kCapsParamVer;
                    caps.capsToQuery = NV_ENC_CAPS_SUPPORT_YUV444_ENCODE;
                    int yuv444 = 0;
                    if (rt->fns.nvEncGetEncodeCaps(handle, kCodecHevcGuid, &caps, &yuv444) == NV_ENC_SUCCESS &&
                        yuv444 > 0) {
                        found |= rdx_win_enc::codec_bit(rdx_win_enc::kCodecHevc444);
                    }
                } else if (guid_equal(guids[i], kCodecAv1Guid)) {
                    found |= rdx_win_enc::codec_bit(rdx_win_enc::kCodecAv1);
                }
            }
        }
    }

    rt->fns.nvEncDestroyEncoder(handle);
    return found;
}

}  // namespace rdx_nvenc
