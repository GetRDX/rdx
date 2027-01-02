// Direct NVENC hardware encoder session (zero-copy D3D11 input, ultra-low-latency synchronous
// encode, live mid-stream bitrate/fps/maxQP reconfiguration).
#pragma once
#include "direct_encoder.h"
#include "nvenc_runtime.h"
#include <d3d11_4.h>
#include <dxgi1_2.h>
#include <cstdint>
#include <vector>

namespace rdx_nvenc {

struct OpenParams {
    ID3D11Device* device = nullptr;
    ID3D11Texture2D* const* surfaces = nullptr;
    uint32_t surface_count = 0;
    uint32_t codec = 0;
    uint32_t width = 0;
    uint32_t height = 0;
    // Maximum Dynamic Resolution Change (DRC) bounds (typically native capture dimensions).
    // 0 defaults to width/height.
    uint32_t max_width = 0;
    uint32_t max_height = 0;
    uint32_t bitrate_bps = 0;
    uint32_t frame_rate = 60;
    uint32_t max_qp = 0;
    uint32_t flags = 0;
};

using BitstreamCallback = void (*)(void* ctx, const uint8_t* bytes, size_t length, bool is_key);

class NvencSession {
public:
    NvencSession() = default;
    ~NvencSession() { close(); }

    NvencSession(const NvencSession&) = delete;
    NvencSession& operator=(const NvencSession&) = delete;

    // Opens a DirectX NVENC session, registers the input textures (NV12 for H.264/HEVC/AV1,
    // BGRA/ARGB for HEVC 4:4:4), and allocates a reusable output bitstream buffer.
    bool open(const OpenParams& params, NVENCSTATUS* status_out = nullptr);

    // Live mid-stream reconfiguration of bitrate, frame rate, and max QP with zero keyframes
    // and zero session reopens.
    bool reconfigure(uint32_t bitrate_bps, uint32_t frame_rate, uint32_t max_qp,
                     NVENCSTATUS* status_out = nullptr);

    // Whether this open session supports Dynamic Resolution Change (DRC) to `width` x `height`
    // in place via nvEncReconfigureEncoder without destroying/reopening the NVENC session.
    bool can_reconfigure_resolution(uint32_t width, uint32_t height) const;

    // Unregisters all currently registered D3D11 input textures so the caller can release and
    // reallocate them before calling `reconfigure_resolution`.
    void unregister_surfaces();

    // Dynamic Resolution Change (DRC): registers `surfaces` of `width` x `height`, updates rate
    // parameters, and reconfigures NVENC in place without tearing down the session.
    bool reconfigure_resolution(uint32_t width, uint32_t height, ID3D11Texture2D* const* surfaces,
                                uint32_t surface_count, uint32_t bitrate_bps, uint32_t frame_rate,
                                uint32_t max_qp, NVENCSTATUS* status_out = nullptr);

    // Synchronous encode of registered surface `surface_index`. Optional `dirty_rects` (in encoded
    // picture coordinates) drive NVENC `qpDeltaMap` ROI bias at 2-12 Mbps for crisp text.
    bool encode(uint32_t surface_index, int64_t capture_us, bool force_key,
                BitstreamCallback callback, void* callback_ctx,
                const RECT* dirty_rects = nullptr, uint32_t dirty_count = 0,
                NVENCSTATUS* status_out = nullptr);

    // Invalidates every unacknowledged reference frame whose capture_us > acked_capture_us
    // via nvEncInvalidateRefFrames. Returns true when RPI is active on this session.
    bool invalidate_after(int64_t acked_capture_us, uint32_t* invalidated_count_out = nullptr);

    void close();

    bool is_open() const { return handle_ != nullptr; }
    bool gdr_enabled() const { return gdr_enabled_; }
    bool rpi_enabled() const { return rpi_enabled_; }
    bool qp_delta_map_enabled() const { return qp_delta_map_enabled_ && !qp_delta_map_.empty(); }
    const std::vector<uint8_t>& header() const { return header_; }
    uint32_t bitrate() const { return bitrate_; }
    uint32_t frame_rate() const { return frame_rate_; }
    uint32_t max_qp() const { return max_qp_; }
    uint32_t codec() const { return codec_; }

private:
    struct RefFrameEntry {
        int64_t capture_us = 0;
        uint64_t nvenc_ts = 0;
        bool valid = false;
        bool invalidated = false;
        bool aliased = false;
    };
    // Matches the 6-frame DPB depth configured in configure_codec_params (maxNumRefFrames /
    // maxNumRefFramesInDPB = 6) so >6-frame loss never falsely reports a surviving reference.
    static constexpr size_t kRefRingSize = 6;

    void apply_rate_config(uint32_t bitrate_bps, uint32_t frame_rate, uint32_t max_qp);
    bool build_qp_delta_map(const RECT* dirty_rects, uint32_t dirty_count);
    void refresh_sequence_header();
    bool register_surfaces(ID3D11Texture2D* const* surfaces, uint32_t surface_count,
                           uint32_t width, uint32_t height, NVENCSTATUS* status_out);

    void* handle_ = nullptr;
    void* bitstream_ = nullptr;
    std::vector<void*> registered_;
    NV_ENC_INITIALIZE_PARAMS init_params_{};
    NV_ENC_CONFIG encode_config_{};
    NV_ENC_BUFFER_FORMAT buffer_format_ = NV_ENC_BUFFER_FORMAT_NV12;
    std::vector<uint8_t> header_;
    std::vector<int8_t> qp_delta_map_;
    uint32_t qp_block_size_ = 16;
    uint32_t qp_grid_w_ = 0;
    uint32_t qp_grid_h_ = 0;
    uint32_t codec_ = 0;
    uint32_t width_ = 0;
    uint32_t height_ = 0;
    uint32_t max_width_ = 0;
    uint32_t max_height_ = 0;
    uint32_t bitrate_ = 0;
    uint32_t frame_rate_ = 60;
    uint32_t max_qp_ = 0;
    uint32_t transfer_ = 13;
    uint32_t ltr_frames_ = 0;
    uint32_t frame_idx_ = 0;
    uint64_t nvenc_input_ts_ = 0;
    RefFrameEntry ref_ring_[kRefRingSize]{};
    size_t ref_ring_head_ = 0;
    bool has_max_capture_us_ = false;
    int64_t max_capture_us_ = 0;
    bool caps_gdr_ = false;
    bool caps_drc_ = false;
    bool gdr_enabled_ = false;
    bool rpi_enabled_ = false;
    // Whether the open NVENC session config has rcParams.qpMapMode == NV_ENC_QP_MAP_DELTA,
    // kept distinct from qp_delta_map_enabled_ so a failed live qpMapMode disable never
    // re-enables rejected ROI after DRC or mismatches reconfigure config.
    bool qp_map_config_enabled_ = false;
    bool qp_delta_map_enabled_ = false;
    bool low_delay_kf_scale_supported_ = true;
    bool preset_reconfigure_supported_ = true;
    bool bitstream_locked_ = false;
};

// Probes the NVIDIA primary adapter for NVENC-supported codecs, returning a bitmask of
// rdx_win_enc::codec_bit(kCodecH264 | kCodecHevc | kCodecAv1 | kCodecHevc444).
// Returns 0 if nvEncodeAPI64.dll is unavailable or the adapter is not NVENC-capable.
uint32_t probe_codecs(IDXGIAdapter1* adapter);

}  // namespace rdx_nvenc
