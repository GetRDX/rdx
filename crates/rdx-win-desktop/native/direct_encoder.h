// Shared C ABI declarations and codec/flag constants for the Windows Direct media encoder.
#pragma once
#include <cstddef>
#include <cstdint>

struct ID3D11Device;
struct ID3D11Texture2D;
struct tagRECT;
struct RdxWinEncoder;
using rdx_win_enc_t = RdxWinEncoder;

namespace rdx_win_enc {
enum : uint32_t { kOk = 0, kInvalid = 1, kUnavailable = 2, kBusy = 3, kFailed = 4 };
constexpr uint32_t kFlagCbr = 1;
constexpr uint32_t kFlagSoftware = 2;
constexpr uint32_t kFlagForceMft = 4;

// Capability bits reported by rdx_win_enc_capabilities.
constexpr uint32_t kCapNvenc = 1u << 0;
constexpr uint32_t kCapGdr = 1u << 1;
constexpr uint32_t kCapRpi = 1u << 2;

// Output frame flag bits passed in the `key_flags` parameter of the output callback.
constexpr int32_t kOutputFlagKey = 1;
constexpr int32_t kOutputFlagRecovery = 2;

// Wire codec ids (docs/direct.md §3.3): 1 H.264, 2 HEVC 4:2:0, 3 AV1, 4 reserved, 5 HEVC 4:4:4.
constexpr uint32_t kCodecH264 = 1;
constexpr uint32_t kCodecHevc = 2;
constexpr uint32_t kCodecAv1 = 3;
constexpr uint32_t kCodecHevc444 = 5;

constexpr uint32_t kNv12Surfaces = 3;
constexpr uint32_t kVendorNvidia = 0x10DE;

constexpr uint32_t codec_bit(uint32_t codec) { return 1u << (codec - 1); }

constexpr bool known_codec(uint32_t codec) {
    return codec == kCodecH264 || codec == kCodecHevc || codec == kCodecAv1 || codec == kCodecHevc444;
}
}  // namespace rdx_win_enc

extern "C" {
int64_t rdx_win_host_time_us();
int64_t rdx_win_qpc_to_us(int64_t ticks);
uint32_t rdx_win_encoder_submit_texture(void* encoder, ID3D11Texture2D* source, int64_t capture_us);
uint32_t rdx_win_encoder_submit_texture_dirty(void* encoder, ID3D11Texture2D* source, int64_t capture_us,
                                              const tagRECT* dirty_rects, uint32_t dirty_count);
// Ping-pong shared DXGI texture ring handoff: capture writes directly into a free shared slot on
// its own D3D11 device without an extra intermediate VRAM copy or keyed-mutex contention.
ID3D11Texture2D* rdx_win_encoder_acquire_write_slot(void* encoder, ID3D11Device* source_device, uint32_t width,
                                                    uint32_t height, uint32_t* slot_out);
uint32_t rdx_win_encoder_commit_write_slot(void* encoder, uint32_t slot, int64_t capture_us,
                                           const tagRECT* dirty_rects, uint32_t dirty_count);
void rdx_win_encoder_abort_write_slot(void* encoder, uint32_t slot);
int32_t rdx_win_encoder_is_nvenc(const RdxWinEncoder* encoder);
int32_t rdx_win_encoder_nvenc_available();
int32_t rdx_win_encoder_codec_dynamic_bitrate(uint32_t codec);
int32_t rdx_win_encoder_is_decoupled(const RdxWinEncoder* encoder);
void rdx_win_encoder_set_force_mft(int32_t force_mft);
uint32_t rdx_win_enc_invalidate_after(rdx_win_enc_t* encoder, int64_t acked_capture_us);
void rdx_win_enc_capabilities(const rdx_win_enc_t* encoder, uint32_t* caps_out);
}
