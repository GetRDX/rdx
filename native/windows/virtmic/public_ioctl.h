/*
 * Frozen shared ABI between the RDX Windows 11 ACX virtual microphone driver
 * (rdx_virtmic.sys) and the user-mode RDX host client (crates/rdx-win-desktop).
 *
 * This header compiles in three environments:
 *   1. KMDF/ACX kernel mode (_KERNEL_MODE defined; no user-mode CRT headers).
 *   2. Win32 user mode (_WIN32 defined without _KERNEL_MODE).
 *   3. Portable C11/C++ host tests (macOS/Linux unit tests verifying ABI sizes,
 *      offsets, and ring-buffer invariants).
 *
 * Freezing this ABI decouples Microsoft Partner Center Attestation Signing of
 * rdx_virtmic.sys from regular user-mode rdx-host.exe releases. Any breaking
 * change requires bumping RDX_VIRTMIC_ABI_VERSION.
 */

#ifndef RDX_VIRTMIC_PUBLIC_IOCTL_H
#define RDX_VIRTMIC_PUBLIC_IOCTL_H

#if defined(_KERNEL_MODE)
#if !defined(_NTDDK_) && !defined(_WDMDDK_) && !defined(_NTIFS_)
#include <wdm.h>
#endif
#include <guiddef.h>
typedef UINT8  rdx_u8_t;
typedef INT16  rdx_i16_t;
typedef UINT16 rdx_u16_t;
typedef INT32  rdx_i32_t;
typedef UINT32 rdx_u32_t;
typedef INT64  rdx_i64_t;
typedef UINT64 rdx_u64_t;
typedef SIZE_T rdx_size_t;
#elif defined(_WIN32)
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <windows.h>
#include <winioctl.h>
#include <guiddef.h>
#include <stddef.h>
#include <stdint.h>
typedef uint8_t  rdx_u8_t;
typedef int16_t  rdx_i16_t;
typedef uint16_t rdx_u16_t;
typedef int32_t  rdx_i32_t;
typedef uint32_t rdx_u32_t;
typedef int64_t  rdx_i64_t;
typedef uint64_t rdx_u64_t;
typedef size_t   rdx_size_t;
#else
#include <stddef.h>
#include <stdint.h>
typedef uint8_t  rdx_u8_t;
typedef int16_t  rdx_i16_t;
typedef uint16_t rdx_u16_t;
typedef int32_t  rdx_i32_t;
typedef uint32_t rdx_u32_t;
typedef int64_t  rdx_i64_t;
typedef uint64_t rdx_u64_t;
typedef size_t   rdx_size_t;

#ifndef RDX_PORTABLE_GUID_DEFINED
#define RDX_PORTABLE_GUID_DEFINED
typedef struct _GUID {
    uint32_t Data1;
    uint16_t Data2;
    uint16_t Data3;
    uint8_t  Data4[8];
} GUID;
#endif

#ifndef FILE_DEVICE_SOUND
#define FILE_DEVICE_SOUND 0x0000001du
#endif
#ifndef METHOD_BUFFERED
#define METHOD_BUFFERED 0u
#endif
#ifndef FILE_READ_ACCESS
#define FILE_READ_ACCESS 0x0001u
#endif
#ifndef FILE_WRITE_ACCESS
#define FILE_WRITE_ACCESS 0x0002u
#endif
#ifndef CTL_CODE
#define CTL_CODE(DeviceType, Function, Method, Access) \
    (((uint32_t)(DeviceType) << 16) | ((uint32_t)(Access) << 14) | \
     ((uint32_t)(Function) << 2) | (uint32_t)(Method))
#endif
#endif /* environment selection */

#ifdef __cplusplus
extern "C" {
#endif

/*
 * Private control/injection PnP device interface exposed by the driver's
 * exclusive, SDDL-protected Raw Child PDO:
 *   {21A9F9FF-79DC-4815-A6FA-AA8B26437207}
 *
 * User-mode discovery uses CM_Get_Device_Interface_ListW with this GUID.
 * Because the control PDO sets WdfDeviceInitSetExclusive(TRUE), only one
 * feeder (rdx-host.exe) may hold an open handle at a time; a concurrent
 * probe calling CreateFileW while a host holds the handle receives
 * ERROR_ACCESS_DENIED (CM_Get_Device_Interface_ListW stays read-only and
 * succeeds without opening a handle).
 */
#if defined(_KERNEL_MODE) || defined(_WIN32)
DEFINE_GUID(
    GUID_DEVINTERFACE_RDX_VIRTMIC_CONTROL,
    0x21a9f9ff, 0x79dc, 0x4815,
    0xa6, 0xfa, 0xaa, 0x8b, 0x26, 0x43, 0x72, 0x07
);
#else
#define RDX_VIRTMIC_CONTROL_GUID_INITIALIZER \
    { 0x21a9f9ffu, 0x79dcu, 0x4815u, { 0xa6u, 0xfau, 0xaau, 0x8bu, 0x26u, 0x43u, 0x72u, 0x07u } }
#endif

/* Frozen ABI & driver version constants. */
#define RDX_VIRTMIC_ABI_VERSION          1u
#define RDX_VIRTMIC_DRIVER_VERSION_MAJOR 1u
#define RDX_VIRTMIC_DRIVER_VERSION_MINOR 0u
#define RDX_VIRTMIC_DRIVER_VERSION \
    ((RDX_VIRTMIC_DRIVER_VERSION_MAJOR << 16) | RDX_VIRTMIC_DRIVER_VERSION_MINOR)

/*
 * Unique root-enumerated Hardware ID (required by Windows 11 24H2+ OS-upgrade
 * audio endpoint migration rules) and audio endpoint display name.
 */
#define RDX_VIRTMIC_HARDWARE_ID_A        "ROOT\\RDXVirtualMic"
#define RDX_VIRTMIC_HARDWARE_ID_W        L"ROOT\\RDXVirtualMic"
#define RDX_VIRTMIC_ENDPOINT_NAME_A      "RDX Microphone"
#define RDX_VIRTMIC_ENDPOINT_NAME_W      L"RDX Microphone"

/*
 * Strict DACL applied to the private control PDO via WdfDeviceInitAssignSDDLString:
 *   SY = LocalSystem (Generic All)
 *   BA = Built-in Administrators (Generic All)
 *   IU = Interactive User (Generic Read + Generic Write)
 * AppContainer (AC), Everyone (WD), Anonymous (AN), and Network (NU) are denied
 * by the DACL. In addition, EvtFileCreate verifies that the caller token's
 * TokenIntegrityLevel is at least SECURITY_MANDATORY_MEDIUM_RID so Low-Integrity
 * and Untrusted processes cannot open even a read-only handle or squat the
 * exclusive control PDO.
 */
#define RDX_VIRTMIC_CONTROL_SDDL_W       L"D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU)"

/* Audio stream & ring buffer constants (48 kHz mono wire/ring format). */
#define RDX_VIRTMIC_SAMPLE_RATE          48000u
#define RDX_VIRTMIC_CHANNELS             1u
#define RDX_VIRTMIC_BITS_PER_SAMPLE_S16  16u
#define RDX_VIRTMIC_BITS_PER_SAMPLE_F32  32u
#define RDX_VIRTMIC_FRAME_10MS           480u
#define RDX_VIRTMIC_FRAME_20MS           960u
#define RDX_VIRTMIC_MAX_WRITE_FRAMES     1920u   /* 40 ms max per WRITE_PCM IOCTL */
#define RDX_VIRTMIC_RING_CAPACITY_FRAMES 9600u   /* 200 ms kernel ring buffer */
#define RDX_VIRTMIC_FADE_FRAMES          240u    /* 5 ms linear fade-to-zero */

/* PCM sample format tags for RDX_VIRTMIC_WRITE_PCM_HEADER.format. */
#define RDX_VIRTMIC_FORMAT_PCM_S16       1u      /* Signed 16-bit LE mono PCM */
#define RDX_VIRTMIC_FORMAT_PCM_F32       2u      /* IEEE 754 float32 [-1, 1] mono PCM */

/* Optional bitflags for RDX_VIRTMIC_STATE.flags. */
#define RDX_VIRTMIC_STATE_FLAG_NONE      0x00000000u
#define RDX_VIRTMIC_STATE_FLAG_FLUSH     0x00000001u /* Zero & clear queued ring PCM */
#define RDX_VIRTMIC_STATE_VALID_FLAGS    (RDX_VIRTMIC_STATE_FLAG_FLUSH)

/* METHOD_BUFFERED IOCTL codes (FILE_DEVICE_SOUND, vendor functions 0x800..0x802). */
#define RDX_VIRTMIC_IOCTL_FUNC_GET_INFO  0x800u
#define RDX_VIRTMIC_IOCTL_FUNC_SET_STATE 0x801u
#define RDX_VIRTMIC_IOCTL_FUNC_WRITE_PCM 0x802u

#define IOCTL_RDX_VIRTMIC_GET_INFO \
    CTL_CODE(FILE_DEVICE_SOUND, RDX_VIRTMIC_IOCTL_FUNC_GET_INFO, METHOD_BUFFERED, FILE_READ_ACCESS)

#define IOCTL_RDX_VIRTMIC_SET_STATE \
    CTL_CODE(FILE_DEVICE_SOUND, RDX_VIRTMIC_IOCTL_FUNC_SET_STATE, METHOD_BUFFERED, FILE_WRITE_ACCESS)

#define IOCTL_RDX_VIRTMIC_WRITE_PCM \
    CTL_CODE(FILE_DEVICE_SOUND, RDX_VIRTMIC_IOCTL_FUNC_WRITE_PCM, METHOD_BUFFERED, FILE_WRITE_ACCESS)

/*
 * Output payload for IOCTL_RDX_VIRTMIC_GET_INFO (32 bytes, naturally aligned).
 * Reports driver ABI/version, native control PCM parameters, active WaveRT
 * capture stream count, jack connection state, and armed state.
 */
typedef struct _RDX_VIRTMIC_INFO {
    rdx_u32_t abi_version;      /* RDX_VIRTMIC_ABI_VERSION (1) */
    rdx_u32_t driver_version;   /* (major << 16) | minor */
    rdx_u32_t sample_rate;      /* 48000 */
    rdx_u32_t channels;         /* 1 (mono control input) */
    rdx_u32_t bits_per_sample;  /* 16 (native S16 ring; F32 also accepted in WRITE_PCM) */
    rdx_u32_t active_readers;   /* Active ACX WaveRT capture streams currently running */
    rdx_u32_t jack_connected;   /* 0 = unplugged, 1 = plugged in */
    rdx_u32_t armed;            /* 0 = disarmed/silent, 1 = armed */
} RDX_VIRTMIC_INFO, *PRDX_VIRTMIC_INFO;

/*
 * Input payload for IOCTL_RDX_VIRTMIC_SET_STATE (16 bytes, naturally aligned).
 *   armed:          0 or 1. Disarming triggers a 5 ms fade-to-zero and scrubs
 *                   queued PCM so no stale audio can leak on re-arm.
 *   jack_connected: 0 or 1. Drives ACXJACK presence notification.
 *   sample_rate:    0 (keep 48000) or 48000. Any other value fails closed.
 *   flags:          0 or RDX_VIRTMIC_STATE_FLAG_FLUSH. Unknown bits fail closed.
 */
typedef struct _RDX_VIRTMIC_STATE {
    rdx_u32_t armed;
    rdx_u32_t jack_connected;
    rdx_u32_t sample_rate;
    rdx_u32_t flags;
} RDX_VIRTMIC_STATE, *PRDX_VIRTMIC_STATE;

/*
 * Input prefix for IOCTL_RDX_VIRTMIC_WRITE_PCM (16 bytes, naturally aligned).
 * Immediately followed in the same METHOD_BUFFERED input buffer by exactly:
 *   - frame_count * 2 bytes when format == RDX_VIRTMIC_FORMAT_PCM_S16
 *   - frame_count * 4 bytes when format == RDX_VIRTMIC_FORMAT_PCM_F32
 * frame_count must be in [1, RDX_VIRTMIC_MAX_WRITE_FRAMES].
 * flags must be 0.
 */
typedef struct _RDX_VIRTMIC_WRITE_PCM_HEADER {
    rdx_u32_t format;
    rdx_u32_t frame_count;
    rdx_u32_t flags;
    rdx_u32_t sequence;
} RDX_VIRTMIC_WRITE_PCM_HEADER, *PRDX_VIRTMIC_WRITE_PCM_HEADER;

/*
 * Output payload for IOCTL_RDX_VIRTMIC_WRITE_PCM (32 bytes, naturally aligned).
 * Gives user-space scalar-only telemetry for clock-drift / PI control and
 * diagnostics (no audio samples are returned or logged).
 */
typedef struct _RDX_VIRTMIC_WRITE_PCM_RESULT {
    rdx_u32_t ring_fill_frames;
    rdx_u32_t ring_capacity_frames;
    rdx_u64_t wavert_position_frames;
    rdx_u64_t underruns;
    rdx_u64_t overruns;
} RDX_VIRTMIC_WRITE_PCM_RESULT, *PRDX_VIRTMIC_WRITE_PCM_RESULT;

/* Compile-time ABI layout verification (no implicit padding). */
#if defined(_KERNEL_MODE) || defined(_WIN32)
#define RDX_STATIC_ASSERT(cond, msg) C_ASSERT(cond)
#elif defined(__STDC_VERSION__) && (__STDC_VERSION__ >= 201112L)
#define RDX_STATIC_ASSERT(cond, msg) _Static_assert(cond, msg)
#elif defined(__cplusplus) && (__cplusplus >= 201103L)
#define RDX_STATIC_ASSERT(cond, msg) static_assert(cond, msg)
#else
#define RDX_STATIC_ASSERT(cond, msg) typedef char rdx_static_assert_##__LINE__[(cond) ? 1 : -1]
#endif

RDX_STATIC_ASSERT(sizeof(RDX_VIRTMIC_INFO) == 32, "RDX_VIRTMIC_INFO must be 32 bytes");
RDX_STATIC_ASSERT(sizeof(RDX_VIRTMIC_STATE) == 16, "RDX_VIRTMIC_STATE must be 16 bytes");
RDX_STATIC_ASSERT(sizeof(RDX_VIRTMIC_WRITE_PCM_HEADER) == 16, "RDX_VIRTMIC_WRITE_PCM_HEADER must be 16 bytes");
RDX_STATIC_ASSERT(sizeof(RDX_VIRTMIC_WRITE_PCM_RESULT) == 32, "RDX_VIRTMIC_WRITE_PCM_RESULT must be 32 bytes");

#ifdef __cplusplus
}
#endif

#endif /* RDX_VIRTMIC_PUBLIC_IOCTL_H */
