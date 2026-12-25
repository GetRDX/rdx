/*
 * Internal KMDF/ACX kernel-mode declarations for the RDX Windows 11 virtual
 * microphone driver (rdx_virtmic.sys).
 */

#pragma once

#include <ntifs.h>
#include <wdf.h>
#include <wdmsec.h>
#include <devguid.h>
#include <ks.h>
#include <ksmedia.h>
#include <acx.h>

#include "public_ioctl.h"
#include "ringbuf.h"

/* Non-paged NX pool tag ('MVXR' in little-endian memory). */
#define RDX_VIRTMIC_POOL_TAG                'MVXR'

/* Volume range exposed on the capture circuit's ACXVOLUME element (1/65536 dB). */
#define RDX_VIRTMIC_VOL_MIN_DB_Q16          (-96 * 65536)
#define RDX_VIRTMIC_VOL_MAX_DB_Q16          (0)
#define RDX_VIRTMIC_VOL_STEP_DB_Q16         (65536 / 2) /* 0.5 dB */

/* Maximum WaveRT RT packet count supported per stream (1=timer, 2=event-driven). */
#define RDX_VIRTMIC_MAX_RT_PACKETS          2u

/*
 * Unique ACX component GUID for the RDX Virtual Microphone capture circuit.
 * Instantiated once in driver.c (via <initguid.h>).
 */
DEFINE_GUID(
    GUID_RDX_VIRTMIC_CAPTURE_COMPONENT_ID,
    0xcb2085bf, 0xa3fd, 0x4c46,
    0xaa, 0x5c, 0x3b, 0x57, 0xc6, 0x77, 0xa7, 0x7f
);

/* Context attached to the main ACX PnP FDO (ROOT\RDXVirtualMic). */
typedef struct _RDX_DEVICE_CONTEXT {
    WDFDEVICE       Device;
    WDFDEVICE       ControlPdo;
    ACXCIRCUIT      CaptureCircuit;
    ACXJACK         CaptureJack;
    ACXVOLUME       CaptureVolume;
    ACXMUTE         CaptureMute;
    WDFSPINLOCK     Lock;
    WDFWAITLOCK     JackNotifyLock;
    WDFWORKITEM     JackNotifyWorkItem;
    RDX_PCM_RINGBUF RingBuf;
    BOOLEAN         JackConnected;
    BOOLEAN         ControlCleanedUp;
    LONG            ActiveReaders;
    LONG            ControlOpenCount;
    LONG            VolumeLevel;
    ULONG           MuteState;
} RDX_DEVICE_CONTEXT, *PRDX_DEVICE_CONTEXT;

WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(RDX_DEVICE_CONTEXT, RdxGetDeviceContext);

/* Context attached to the private exclusive Raw Child PDO (GUID_DEVINTERFACE_RDX_VIRTMIC_CONTROL). */
typedef struct _RDX_CONTROL_PDO_CONTEXT {
    WDFDEVICE       ParentFdo;
} RDX_CONTROL_PDO_CONTEXT, *PRDX_CONTROL_PDO_CONTEXT;

WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(RDX_CONTROL_PDO_CONTEXT, RdxGetControlPdoContext);

/* Context attached to the capture ACXCIRCUIT, ACXJACK, ACXVOLUME, and ACXMUTE objects. */
typedef struct _RDX_AUDIO_OBJ_CONTEXT {
    WDFDEVICE       ParentFdo;
} RDX_AUDIO_OBJ_CONTEXT, *PRDX_AUDIO_OBJ_CONTEXT;

WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(RDX_AUDIO_OBJ_CONTEXT, RdxGetAudioObjContext);

/* Context attached to each active WaveRT ACXSTREAM. */
typedef struct _RDX_STREAM_CONTEXT {
    WDFDEVICE       ParentFdo;
    ACXSTREAM       Stream;
    WDFTIMER        PacketTimer;
    KSPIN_LOCK      StreamLock;
    BOOLEAN         LockInitialized;
    ULONG           SampleRate;
    USHORT          Channels;
    USHORT          BitsPerSample;
    ULONG           BlockAlign;
    BOOLEAN         IsFloat32;
    ULONG           PacketCount;
    ULONG           PacketSizeBytes;
    SIZE_T          PacketAllocBytes;
    ULONG           PacketFrames;
    ULONG           Period100Ns;
    PMDL            PacketMdls[RDX_VIRTMIC_MAX_RT_PACKETS];
    PVOID           PacketBuffers[RDX_VIRTMIC_MAX_RT_PACKETS];
    ULONGLONG       RunAnchorQpc;
    ULONGLONG       RunAnchorPacket;
    ULONGLONG       QpcFreq;
    ULONGLONG       CompletedPacketCount;
    ULONGLONG       LastCapturePacket;
    ULONGLONG       LastCapturePacketQpc;
    ULONGLONG       PresentationFrames;
    ULONG           TimerGeneration;
    BOOLEAN         Running;
    BOOLEAN         DpcInFlight;
    BOOLEAN         ReaderCounted;
    rdx_i16_t       ScratchMono[RDX_VIRTMIC_MAX_WRITE_FRAMES];
} RDX_STREAM_CONTEXT, *PRDX_STREAM_CONTEXT;

WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(RDX_STREAM_CONTEXT, RdxGetStreamContext);

/* driver.c */
DRIVER_INITIALIZE DriverEntry;
EVT_WDF_DRIVER_UNLOAD RdxVirtMicEvtDriverUnload;

/* device.c */
EVT_WDF_DRIVER_DEVICE_ADD RdxVirtMicEvtDeviceAdd;
EVT_WDF_DEVICE_PREPARE_HARDWARE RdxVirtMicEvtDevicePrepareHardware;
EVT_WDF_DEVICE_RELEASE_HARDWARE RdxVirtMicEvtDeviceReleaseHardware;
EVT_WDF_DEVICE_SURPRISE_REMOVAL RdxVirtMicEvtDeviceSurpriseRemoval;
VOID RdxVirtMicNotifyJackState(_In_ PRDX_DEVICE_CONTEXT DevCtx);
VOID RdxVirtMicControlTeardown(
    _In_ PRDX_DEVICE_CONTEXT DevCtx,
    _In_ BOOLEAN             MarkCleanedUp
);

/* circuit.c */
_IRQL_requires_max_(PASSIVE_LEVEL)
NTSTATUS RdxVirtMicCreateCaptureCircuit(
    _In_  WDFDEVICE   Device,
    _Out_ ACXCIRCUIT *OutCircuit,
    _Out_ ACXJACK    *OutJack,
    _Out_ ACXMUTE    *OutMute,
    _Out_ ACXVOLUME  *OutVolume
);

/* stream.c */
EVT_ACX_CIRCUIT_CREATE_STREAM RdxVirtMicEvtCircuitCreateStream;

/* ioctl.c */
_IRQL_requires_max_(PASSIVE_LEVEL)
NTSTATUS RdxVirtMicCreateControlQueue(_In_ WDFDEVICE ControlPdo);
