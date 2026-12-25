/*
 * WaveRT ACXSTREAM capture stream implementation for rdx_virtmic.sys.
 *
 * Allocates dedicated page-aligned, whole-page MDLs (MmAllocatePagesForMdlEx
 * + MdlMappingNoExecute) so user-mode audiodg.exe mappings never share physical
 * pages with unrelated kernel pool allocations and remain HVCI/NX compliant.
 *
 * A single-flight one-shot high-resolution WDFTIMER (active only while the
 * stream is Running) drains the kernel PCM ring buffer on exact QPC-anchored
 * packet deadlines (zero cumulative drift across power-of-2 WASAPI buffer
 * sizes such as 512/256/128 frames), applies mute and Q15 volume attenuation
 * purely in integer arithmetic, fills the cyclic RT packet buffer (exact zeros
 * on mute/disarm/underrun), and signals ACX via AcxRtStreamNotifyPacketComplete.
 */

#include "driver.h"

/* Upper bound on a single WaveRT RT packet (16 MiB) so ROUND_TO_PAGES and Period100Ns fit in ULONG. */
#define RDX_VIRTMIC_MAX_PACKET_BYTES  (16u * 1024u * 1024u)
/* Smooth catch-up delay (100 us) when a single tick fires slightly behind schedule. */
#define RDX_VIRTMIC_CATCHUP_DELAY_US  100ULL

static EVT_ACX_STREAM_PREPARE_HARDWARE          RdxVirtMicEvtStreamPrepareHardware;
static EVT_ACX_STREAM_RELEASE_HARDWARE          RdxVirtMicEvtStreamReleaseHardware;
static EVT_ACX_STREAM_RUN                       RdxVirtMicEvtStreamRun;
static EVT_ACX_STREAM_PAUSE                     RdxVirtMicEvtStreamPause;
static EVT_ACX_STREAM_GET_HW_LATENCY            RdxVirtMicEvtStreamGetHwLatency;
static EVT_ACX_STREAM_ALLOCATE_RTPACKETS        RdxVirtMicEvtStreamAllocateRtPackets;
static EVT_ACX_STREAM_FREE_RTPACKETS            RdxVirtMicEvtStreamFreeRtPackets;
static EVT_ACX_STREAM_GET_CURRENT_PACKET        RdxVirtMicEvtStreamGetCurrentPacket;
static EVT_ACX_STREAM_GET_CAPTURE_PACKET        RdxVirtMicEvtStreamGetCapturePacket;
static EVT_ACX_STREAM_GET_PRESENTATION_POSITION RdxVirtMicEvtStreamGetPresentationPosition;
static EVT_WDF_TIMER                            RdxVirtMicStreamTimerDpc;
static EVT_WDF_OBJECT_CONTEXT_CLEANUP           RdxVirtMicTimerEvtCleanup;
static EVT_WDF_OBJECT_CONTEXT_CLEANUP           RdxVirtMicStreamEvtCleanup;

/*
 * Computes round(Frames * QpcFreq / SampleRate) purely in 64-bit unsigned
 * integer arithmetic without overflow over multi-year continuous streams.
 */
static ULONGLONG
RdxFramesToQpcTicks(
    _In_ ULONGLONG Frames,
    _In_ ULONGLONG QpcFreq,
    _In_ ULONGLONG SampleRate
)
{
    ULONGLONG wholeSec;
    ULONGLONG remFrames;

    if (SampleRate == 0ULL || QpcFreq == 0ULL) {
        return 0ULL;
    }

    wholeSec = Frames / SampleRate;
    remFrames = Frames % SampleRate;
    return (wholeSec * QpcFreq) + (((remFrames * QpcFreq) + (SampleRate / 2ULL)) / SampleRate);
}

/*
 * Computes round(Ticks * 1,000,000 / QpcFreq) purely in 64-bit unsigned
 * integer arithmetic without overflow.
 */
static ULONGLONG
RdxQpcTicksToUs(
    _In_ ULONGLONG Ticks,
    _In_ ULONGLONG QpcFreq
)
{
    ULONGLONG wholeSec;
    ULONGLONG remTicks;

    if (QpcFreq == 0ULL) {
        return 1000ULL;
    }

    wholeSec = Ticks / QpcFreq;
    remTicks = Ticks % QpcFreq;
    return (wholeSec * 1000000ULL) + (((remTicks * 1000000ULL) + (QpcFreq / 2ULL)) / QpcFreq);
}

/*
 * Computes the relative high-resolution WDF timer due time (negative 100-ns
 * units via WDF_REL_TIMEOUT_IN_US) until the next QPC-anchored packet deadline.
 * Caller holds StreamCtx->StreamLock.
 */
static LONGLONG
RdxComputeNextDueTimeLocked(
    _Inout_ PRDX_STREAM_CONTEXT StreamCtx,
    _In_    ULONGLONG           QpcNow
)
{
    ULONGLONG qpcFreq = (StreamCtx->QpcFreq > 0ULL) ? StreamCtx->QpcFreq : 10000000ULL;
    ULONGLONG sampleRate = (ULONGLONG)StreamCtx->SampleRate;
    ULONGLONG packetFrames = (ULONGLONG)StreamCtx->PacketFrames;
    ULONGLONG packetsFromAnchor;
    ULONGLONG framesFromAnchor;
    ULONGLONG periodQpcTicks;
    ULONGLONG nextDeadlineQpc;
    ULONGLONG deltaUs;

    if (packetFrames == 0ULL || sampleRate == 0ULL) {
        return WDF_REL_TIMEOUT_IN_US(10000ULL);
    }

    packetsFromAnchor = (StreamCtx->CompletedPacketCount >= StreamCtx->RunAnchorPacket)
        ? ((StreamCtx->CompletedPacketCount - StreamCtx->RunAnchorPacket) + 1ULL)
        : 1ULL;
    framesFromAnchor = packetsFromAnchor * packetFrames;
    periodQpcTicks = RdxFramesToQpcTicks(packetFrames, qpcFreq, sampleRate);
    nextDeadlineQpc = StreamCtx->RunAnchorQpc +
        RdxFramesToQpcTicks(framesFromAnchor, qpcFreq, sampleRate);

    if (QpcNow >= nextDeadlineQpc) {
        ULONGLONG behind = QpcNow - nextDeadlineQpc;
        if (periodQpcTicks > 0ULL && behind > (periodQpcTicks * 2ULL)) {
            /* Re-anchor after prolonged OS stall/sleep to prevent catch-up DPC storms. */
            StreamCtx->RunAnchorQpc = QpcNow;
            StreamCtx->RunAnchorPacket = StreamCtx->CompletedPacketCount;
            deltaUs = RdxQpcTicksToUs(periodQpcTicks, qpcFreq);
        } else {
            deltaUs = RDX_VIRTMIC_CATCHUP_DELAY_US;
        }
    } else {
        deltaUs = RdxQpcTicksToUs(nextDeadlineQpc - QpcNow, qpcFreq);
    }

    if (deltaUs == 0ULL) {
        deltaUs = 1ULL;
    }

    return WDF_REL_TIMEOUT_IN_US(deltaUs);
}

static VOID
RdxVirtMicTimerEvtCleanup(
    _In_ WDFOBJECT TimerObject
)
{
    ACXSTREAM           stream = (ACXSTREAM)WdfTimerGetParentObject((WDFTIMER)TimerObject);
    PRDX_STREAM_CONTEXT streamCtx = RdxGetStreamContext(stream);
    KIRQL               oldIrql;

    if (!streamCtx->LockInitialized) {
        return;
    }

    KeAcquireSpinLock(&streamCtx->StreamLock, &oldIrql);
    if (streamCtx->PacketTimer == (WDFTIMER)TimerObject) {
        streamCtx->PacketTimer = NULL;
    }
    streamCtx->Running = FALSE;
    streamCtx->TimerGeneration++;
    KeReleaseSpinLock(&streamCtx->StreamLock, oldIrql);
}

static VOID
RdxVirtMicStreamStopInternal(
    _In_ PRDX_STREAM_CONTEXT StreamCtx,
    _In_ BOOLEAN             WaitForDpc
)
{
    KIRQL    oldIrql;
    BOOLEAN  wasCounted = FALSE;
    WDFTIMER timer = NULL;

    if (!StreamCtx->LockInitialized) {
        return;
    }

    KeAcquireSpinLock(&StreamCtx->StreamLock, &oldIrql);
    StreamCtx->Running = FALSE;
    StreamCtx->TimerGeneration++;
    wasCounted = StreamCtx->ReaderCounted;
    StreamCtx->ReaderCounted = FALSE;
    timer = StreamCtx->PacketTimer;
    if (timer != NULL) {
        WdfObjectReference(timer);
    }
    KeReleaseSpinLock(&StreamCtx->StreamLock, oldIrql);

    /*
     * Stop outside StreamLock to avoid DPC deadlock. Never pass Wait = TRUE
     * above PASSIVE_LEVEL.
     */
    if (timer != NULL) {
        BOOLEAN syncWait = (WaitForDpc && KeGetCurrentIrql() == PASSIVE_LEVEL) ? TRUE : FALSE;
        (VOID)WdfTimerStop(timer, syncWait);
        WdfObjectDereference(timer);
    }

    if (wasCounted && StreamCtx->ParentFdo != NULL) {
        PRDX_DEVICE_CONTEXT devCtx = RdxGetDeviceContext(StreamCtx->ParentFdo);
        InterlockedDecrement(&devCtx->ActiveReaders);
    }
}

static VOID
RdxVirtMicStreamEvtCleanup(
    _In_ WDFOBJECT StreamObject
)
{
    PRDX_STREAM_CONTEXT streamCtx = RdxGetStreamContext((ACXSTREAM)StreamObject);
    KIRQL               oldIrql;
    BOOLEAN             wasCounted = FALSE;

    if (!streamCtx->LockInitialized) {
        return;
    }

    /*
     * EvtCleanupCallback can run at IRQL <= DISPATCH_LEVEL, and KMDF already
     * disposes child PacketTimer (running RdxVirtMicTimerEvtCleanup) before
     * invoking Stream's cleanup callback. Never call WdfTimerStop here.
     */
    KeAcquireSpinLock(&streamCtx->StreamLock, &oldIrql);
    streamCtx->Running = FALSE;
    streamCtx->TimerGeneration++;
    streamCtx->PacketTimer = NULL;
    wasCounted = streamCtx->ReaderCounted;
    streamCtx->ReaderCounted = FALSE;
    KeReleaseSpinLock(&streamCtx->StreamLock, oldIrql);

    if (wasCounted && streamCtx->ParentFdo != NULL) {
        PRDX_DEVICE_CONTEXT devCtx = RdxGetDeviceContext(streamCtx->ParentFdo);
        InterlockedDecrement(&devCtx->ActiveReaders);
    }
}

static VOID
RdxVirtMicStreamTimerDpc(
    _In_ WDFTIMER Timer
)
{
    ACXSTREAM           stream = (ACXSTREAM)WdfTimerGetParentObject(Timer);
    PRDX_STREAM_CONTEXT streamCtx = RdxGetStreamContext(stream);
    PRDX_DEVICE_CONTEXT devCtx = RdxGetDeviceContext(streamCtx->ParentFdo);
    KIRQL               oldIrql;
    ULONG               gen;
    ULONG               sampleRate;
    ULONG               packetCount;
    ULONG               packetFrames;
    ULONG               blockAlign;
    USHORT              channels;
    BOOLEAN             isFloat32;
    ULONGLONG           packetIndex;
    ULONG               slot;
    PUCHAR              dstBase;
    ULONG               framesRemaining;
    ULONG               frameOffset;
    LONG                volumeLevel;
    ULONG               muteState;
    rdx_u32_t           gainQ15;
    LARGE_INTEGER       qpcFreq;
    LARGE_INTEGER       qpcNow;
    LARGE_INTEGER       qpcArm;
    ULONGLONG           qpcFreqVal;
    ULONGLONG           periodQpcTicks;
    ULONGLONG           packetStartQpc;

    if (!streamCtx->LockInitialized) {
        return;
    }

    KeAcquireSpinLock(&streamCtx->StreamLock, &oldIrql);
    if (!streamCtx->Running ||
        streamCtx->DpcInFlight ||
        streamCtx->PacketTimer != Timer ||
        streamCtx->PacketCount == 0u ||
        streamCtx->PacketFrames == 0u) {
        KeReleaseSpinLock(&streamCtx->StreamLock, oldIrql);
        return;
    }

    streamCtx->DpcInFlight = TRUE;
    gen = streamCtx->TimerGeneration;
    sampleRate = streamCtx->SampleRate;
    packetCount = streamCtx->PacketCount;
    packetFrames = streamCtx->PacketFrames;
    blockAlign = streamCtx->BlockAlign;
    channels = streamCtx->Channels;
    isFloat32 = streamCtx->IsFloat32;
    packetIndex = streamCtx->CompletedPacketCount;
    slot = (ULONG)(packetIndex % (ULONGLONG)packetCount);
    dstBase = (PUCHAR)streamCtx->PacketBuffers[slot];
    KeReleaseSpinLock(&streamCtx->StreamLock, oldIrql);

    if (dstBase == NULL) {
        KeAcquireSpinLock(&streamCtx->StreamLock, &oldIrql);
        streamCtx->DpcInFlight = FALSE;
        KeReleaseSpinLock(&streamCtx->StreamLock, oldIrql);
        return;
    }

    /*
     * Drain in chunks bounded by ScratchMono capacity so arbitrarily large
     * WaveRT packet sizes work without heap allocation or large kernel stack use.
     * Single-flight one-shot scheduling + DpcInFlight guarantees exclusive use
     * of ScratchMono and PacketBuffers[slot].
     */
    framesRemaining = packetFrames;
    frameOffset = 0u;
    while (framesRemaining > 0u) {
        ULONG chunk = framesRemaining;
        if (chunk > RDX_VIRTMIC_MAX_WRITE_FRAMES) {
            chunk = RDX_VIRTMIC_MAX_WRITE_FRAMES;
        }

        WdfSpinLockAcquire(devCtx->Lock);
        rdx_ringbuf_read_mono_s16(&devCtx->RingBuf, streamCtx->ScratchMono, chunk);
        volumeLevel = devCtx->VolumeLevel;
        muteState = devCtx->MuteState;
        WdfSpinLockRelease(devCtx->Lock);

        gainQ15 = rdx_pcm_db_q16_to_linear_q15((rdx_i32_t)volumeLevel);
        rdx_pcm_render_capture(
            streamCtx->ScratchMono,
            chunk,
            dstBase + ((SIZE_T)frameOffset * (SIZE_T)blockAlign),
            channels,
            isFloat32 ? 1u : 0u,
            gainQ15,
            muteState
        );

        frameOffset += chunk;
        framesRemaining -= chunk;
    }

    qpcFreq.QuadPart = 0;
    qpcNow = KeQueryPerformanceCounter(&qpcFreq);
    qpcFreqVal = (qpcFreq.QuadPart > 0) ? (ULONGLONG)qpcFreq.QuadPart : 10000000ULL;
    periodQpcTicks = RdxFramesToQpcTicks((ULONGLONG)packetFrames, qpcFreqVal, (ULONGLONG)sampleRate);
    packetStartQpc = ((ULONGLONG)qpcNow.QuadPart >= periodQpcTicks)
        ? ((ULONGLONG)qpcNow.QuadPart - periodQpcTicks)
        : 0ULL;

    KeAcquireSpinLock(&streamCtx->StreamLock, &oldIrql);
    if (!streamCtx->Running ||
        streamCtx->TimerGeneration != gen ||
        streamCtx->PacketTimer != Timer) {
        streamCtx->DpcInFlight = FALSE;
        KeReleaseSpinLock(&streamCtx->StreamLock, oldIrql);
        return;
    }
    streamCtx->QpcFreq = qpcFreqVal;
    streamCtx->LastCapturePacket = packetIndex;
    streamCtx->LastCapturePacketQpc = packetStartQpc;
    streamCtx->CompletedPacketCount = packetIndex + 1ULL;
    streamCtx->PresentationFrames += (ULONGLONG)packetFrames;
    KeReleaseSpinLock(&streamCtx->StreamLock, oldIrql);

    /*
     * Notify ACX before re-arming the one-shot timer so packet completion
     * notifications are strictly ordered and single-flight.
     */
    (VOID)AcxRtStreamNotifyPacketComplete(stream, packetIndex, (ULONGLONG)qpcNow.QuadPart);

    KeAcquireSpinLock(&streamCtx->StreamLock, &oldIrql);
    streamCtx->DpcInFlight = FALSE;
    if (streamCtx->Running &&
        streamCtx->TimerGeneration == gen &&
        streamCtx->PacketTimer == Timer) {
        LONGLONG nextDueTime;
        qpcArm = KeQueryPerformanceCounter(NULL);
        nextDueTime = RdxComputeNextDueTimeLocked(streamCtx, (ULONGLONG)qpcArm.QuadPart);
        (VOID)WdfTimerStart(Timer, nextDueTime);
    }
    KeReleaseSpinLock(&streamCtx->StreamLock, oldIrql);
}

static NTSTATUS
RdxVirtMicEvtStreamAllocateRtPackets(
    _In_  ACXSTREAM       Stream,
    _In_  ULONG           PacketCount,
    _In_  ULONG           PacketSize,
    _Out_ PACX_RTPACKET  *Packets
)
{
    PRDX_STREAM_CONTEXT streamCtx = RdxGetStreamContext(Stream);
    PACX_RTPACKET       packets = NULL;
    PHYSICAL_ADDRESS    lowAddr;
    PHYSICAL_ADDRESS    highAddr;
    PHYSICAL_ADDRESS    skipBytes;
    SIZE_T              allocBytes;
    ULONGLONG           period100Ns;
    ULONG               i;

    *Packets = NULL;

    if (PacketCount == 0u || PacketCount > RDX_VIRTMIC_MAX_RT_PACKETS) {
        return STATUS_INVALID_PARAMETER;
    }
    if (PacketSize == 0u ||
        PacketSize > RDX_VIRTMIC_MAX_PACKET_BYTES ||
        streamCtx->BlockAlign == 0u ||
        (PacketSize % streamCtx->BlockAlign) != 0u) {
        return STATUS_INVALID_PARAMETER;
    }

    for (i = 0u; i < RDX_VIRTMIC_MAX_RT_PACKETS; ++i) {
        if (streamCtx->PacketMdls[i] != NULL) {
            return STATUS_INVALID_DEVICE_STATE;
        }
    }

    /* Round each packet allocation to whole pages for isolated user-mode WaveRT mapping. */
    allocBytes = ROUND_TO_PAGES((SIZE_T)PacketSize);
    if (allocBytes == 0 || allocBytes > MAXULONG) {
        return STATUS_INVALID_PARAMETER;
    }

    packets = (PACX_RTPACKET)ExAllocatePool2(
        POOL_FLAG_NON_PAGED,
        sizeof(ACX_RTPACKET) * (SIZE_T)PacketCount,
        RDX_VIRTMIC_POOL_TAG
    );
    if (packets == NULL) {
        return STATUS_INSUFFICIENT_RESOURCES;
    }

    lowAddr.QuadPart = 0;
    highAddr.QuadPart = (LONGLONG)-1;
    skipBytes.QuadPart = 0;

    for (i = 0u; i < PacketCount; ++i) {
        PMDL  mdl;
        PVOID sysVa;

        mdl = MmAllocatePagesForMdlEx(
            lowAddr,
            highAddr,
            skipBytes,
            allocBytes,
            MmCached,
            MM_ALLOCATE_FULLY_REQUIRED
        );
        if (mdl == NULL) {
            goto fail;
        }

        sysVa = MmGetSystemAddressForMdlSafe(
            mdl,
            NormalPagePriority | MdlMappingNoExecute
        );
        if (sysVa == NULL) {
            MmFreePagesFromMdl(mdl);
            ExFreePool(mdl);
            goto fail;
        }

        RtlZeroMemory(sysVa, allocBytes);

        streamCtx->PacketMdls[i] = mdl;
        streamCtx->PacketBuffers[i] = sysVa;

        ACX_RTPACKET_INIT(&packets[i]);
        /* ACX requires the MDL descriptor length to be page-aligned (matching the MDL). */
        WDF_MEMORY_DESCRIPTOR_INIT_MDL(&packets[i].RtPacketBuffer, mdl, (ULONG)allocBytes);
        packets[i].RtPacketOffset = 0u;
        packets[i].RtPacketSize = PacketSize;
    }

    streamCtx->PacketCount = PacketCount;
    streamCtx->PacketSizeBytes = PacketSize;
    streamCtx->PacketAllocBytes = allocBytes;
    streamCtx->PacketFrames = PacketSize / streamCtx->BlockAlign;
    period100Ns = (((ULONGLONG)streamCtx->PacketFrames * 10000000ULL) +
        ((ULONGLONG)streamCtx->SampleRate / 2ULL)) / (ULONGLONG)streamCtx->SampleRate;
    streamCtx->Period100Ns = (period100Ns > 0ULL && period100Ns <= MAXULONG)
        ? (ULONG)period100Ns
        : 100000u;

    *Packets = packets;
    return STATUS_SUCCESS;

fail:
    for (i = 0u; i < RDX_VIRTMIC_MAX_RT_PACKETS; ++i) {
        if (streamCtx->PacketMdls[i] != NULL) {
            MmFreePagesFromMdl(streamCtx->PacketMdls[i]);
            ExFreePool(streamCtx->PacketMdls[i]);
            streamCtx->PacketMdls[i] = NULL;
            streamCtx->PacketBuffers[i] = NULL;
        }
    }
    ExFreePoolWithTag(packets, RDX_VIRTMIC_POOL_TAG);
    return STATUS_INSUFFICIENT_RESOURCES;
}

static VOID
RdxVirtMicEvtStreamFreeRtPackets(
    _In_ ACXSTREAM     Stream,
    _In_ PACX_RTPACKET Packets,
    _In_ ULONG         PacketCount
)
{
    PRDX_STREAM_CONTEXT streamCtx = RdxGetStreamContext(Stream);
    ULONG               i;

    UNREFERENCED_PARAMETER(PacketCount);

    RdxVirtMicStreamStopInternal(streamCtx, TRUE);

    /* Iterate every slot defensively regardless of caller-supplied PacketCount. */
    for (i = 0u; i < RDX_VIRTMIC_MAX_RT_PACKETS; ++i) {
        if (streamCtx->PacketMdls[i] != NULL) {
            if (streamCtx->PacketBuffers[i] != NULL && streamCtx->PacketAllocBytes > 0) {
                RtlSecureZeroMemory(streamCtx->PacketBuffers[i], streamCtx->PacketAllocBytes);
            }
            MmFreePagesFromMdl(streamCtx->PacketMdls[i]);
            ExFreePool(streamCtx->PacketMdls[i]);
            streamCtx->PacketMdls[i] = NULL;
            streamCtx->PacketBuffers[i] = NULL;
        }
    }

    streamCtx->PacketCount = 0u;
    streamCtx->PacketSizeBytes = 0u;
    streamCtx->PacketAllocBytes = 0;
    streamCtx->PacketFrames = 0u;
    streamCtx->Period100Ns = 0u;

    if (Packets != NULL) {
        ExFreePoolWithTag(Packets, RDX_VIRTMIC_POOL_TAG);
    }
}

static VOID
RdxVirtMicStreamDestroyTimer(
    _In_ PRDX_STREAM_CONTEXT StreamCtx
)
{
    WDFTIMER timer = NULL;
    KIRQL    oldIrql;

    RdxVirtMicStreamStopInternal(StreamCtx, TRUE);

    KeAcquireSpinLock(&StreamCtx->StreamLock, &oldIrql);
    timer = StreamCtx->PacketTimer;
    StreamCtx->PacketTimer = NULL;
    KeReleaseSpinLock(&StreamCtx->StreamLock, oldIrql);

    if (timer != NULL) {
        WdfObjectDelete(timer);
    }
}

static NTSTATUS
RdxVirtMicEvtStreamPrepareHardware(
    _In_ ACXSTREAM Stream
)
{
    NTSTATUS              status;
    PRDX_STREAM_CONTEXT   streamCtx = RdxGetStreamContext(Stream);
    WDF_TIMER_CONFIG      timerCfg;
    WDF_OBJECT_ATTRIBUTES timerAttrs;
    WDFTIMER              newTimer = NULL;
    KIRQL                 oldIrql;

    RdxVirtMicStreamDestroyTimer(streamCtx);

    /*
     * One-shot high-resolution WDFTIMER re-armed at DPC exit to exact QPC
     * deadlines. ExecutionLevel = WdfExecutionLevelDispatch is required so
     * UseHighResolutionTimer = WdfTrue succeeds even if ACXSTREAM is passive.
     */
    WDF_TIMER_CONFIG_INIT(&timerCfg, RdxVirtMicStreamTimerDpc);
    timerCfg.AutomaticSerialization = FALSE;
    timerCfg.TolerableDelay = 0u;
    timerCfg.UseHighResolutionTimer = WdfTrue;

    WDF_OBJECT_ATTRIBUTES_INIT(&timerAttrs);
    timerAttrs.ParentObject = Stream;
    timerAttrs.ExecutionLevel = WdfExecutionLevelDispatch;
    timerAttrs.EvtCleanupCallback = RdxVirtMicTimerEvtCleanup;

    status = WdfTimerCreate(&timerCfg, &timerAttrs, &newTimer);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    KeAcquireSpinLock(&streamCtx->StreamLock, &oldIrql);
    streamCtx->PacketTimer = newTimer;
    KeReleaseSpinLock(&streamCtx->StreamLock, oldIrql);

    return STATUS_SUCCESS;
}

static NTSTATUS
RdxVirtMicEvtStreamReleaseHardware(
    _In_ ACXSTREAM Stream
)
{
    PRDX_STREAM_CONTEXT streamCtx = RdxGetStreamContext(Stream);
    RdxVirtMicStreamDestroyTimer(streamCtx);
    return STATUS_SUCCESS;
}

static NTSTATUS
RdxVirtMicEvtStreamRun(
    _In_ ACXSTREAM Stream
)
{
    PRDX_STREAM_CONTEXT streamCtx = RdxGetStreamContext(Stream);
    PRDX_DEVICE_CONTEXT devCtx = RdxGetDeviceContext(streamCtx->ParentFdo);
    BOOLEAN             shouldIncrement = FALSE;
    LARGE_INTEGER       qpcFreq;
    LARGE_INTEGER       qpcStart;
    LONGLONG            initialDueTime;
    KIRQL               oldIrql;

    qpcFreq.QuadPart = 0;
    qpcStart = KeQueryPerformanceCounter(&qpcFreq);

    KeAcquireSpinLock(&streamCtx->StreamLock, &oldIrql);
    if (streamCtx->PacketTimer == NULL ||
        streamCtx->PacketCount == 0u ||
        streamCtx->PacketFrames == 0u) {
        KeReleaseSpinLock(&streamCtx->StreamLock, oldIrql);
        return STATUS_INVALID_DEVICE_STATE;
    }

    if (streamCtx->Running) {
        KeReleaseSpinLock(&streamCtx->StreamLock, oldIrql);
        return STATUS_SUCCESS;
    }

    streamCtx->QpcFreq = (qpcFreq.QuadPart > 0) ? (ULONGLONG)qpcFreq.QuadPart : 10000000ULL;
    streamCtx->RunAnchorQpc = (ULONGLONG)qpcStart.QuadPart;
    streamCtx->RunAnchorPacket = 0ULL;
    streamCtx->CompletedPacketCount = 0ULL;
    streamCtx->LastCapturePacket = 0ULL;
    streamCtx->LastCapturePacketQpc = 0ULL;
    streamCtx->TimerGeneration++;
    streamCtx->Running = TRUE;
    if (!streamCtx->ReaderCounted) {
        streamCtx->ReaderCounted = TRUE;
        shouldIncrement = TRUE;
    }

    initialDueTime = RdxComputeNextDueTimeLocked(streamCtx, (ULONGLONG)qpcStart.QuadPart);
    /* High-resolution WDF timers require a negative (relative) due time. */
    (VOID)WdfTimerStart(streamCtx->PacketTimer, initialDueTime);
    KeReleaseSpinLock(&streamCtx->StreamLock, oldIrql);

    if (shouldIncrement) {
        InterlockedIncrement(&devCtx->ActiveReaders);
    }

    return STATUS_SUCCESS;
}

static NTSTATUS
RdxVirtMicEvtStreamPause(
    _In_ ACXSTREAM Stream
)
{
    PRDX_STREAM_CONTEXT streamCtx = RdxGetStreamContext(Stream);
    RdxVirtMicStreamStopInternal(streamCtx, TRUE);
    return STATUS_SUCCESS;
}

static NTSTATUS
RdxVirtMicEvtStreamGetHwLatency(
    _In_  ACXSTREAM Stream,
    _Out_ ULONG    *FifoSize,
    _Out_ ULONG    *Delay
)
{
    PRDX_STREAM_CONTEXT streamCtx = RdxGetStreamContext(Stream);

    *FifoSize = streamCtx->PacketSizeBytes;
    *Delay = streamCtx->Period100Ns; /* Exact packet period in 100-ns units */
    return STATUS_SUCCESS;
}

static NTSTATUS
RdxVirtMicEvtStreamGetCurrentPacket(
    _In_  ACXSTREAM Stream,
    _Out_ PULONG    CurrentPacket
)
{
    PRDX_STREAM_CONTEXT streamCtx = RdxGetStreamContext(Stream);
    KIRQL               oldIrql;

    KeAcquireSpinLock(&streamCtx->StreamLock, &oldIrql);
    *CurrentPacket = (ULONG)streamCtx->CompletedPacketCount;
    KeReleaseSpinLock(&streamCtx->StreamLock, oldIrql);

    return STATUS_SUCCESS;
}

static NTSTATUS
RdxVirtMicEvtStreamGetCapturePacket(
    _In_  ACXSTREAM  Stream,
    _Out_ PULONG     LastCapturePacket,
    _Out_ PULONGLONG QPCPacketStart,
    _Out_ PBOOLEAN   MoreData
)
{
    PRDX_STREAM_CONTEXT streamCtx = RdxGetStreamContext(Stream);
    NTSTATUS            status = STATUS_SUCCESS;
    KIRQL               oldIrql;

    KeAcquireSpinLock(&streamCtx->StreamLock, &oldIrql);
    if (streamCtx->CompletedPacketCount == 0ULL) {
        *LastCapturePacket = 0u;
        *QPCPacketStart = 0ULL;
        *MoreData = FALSE;
        status = STATUS_DEVICE_NOT_READY;
    } else {
        *LastCapturePacket = (ULONG)streamCtx->LastCapturePacket;
        *QPCPacketStart = streamCtx->LastCapturePacketQpc;
        *MoreData = FALSE;
    }
    KeReleaseSpinLock(&streamCtx->StreamLock, oldIrql);

    return status;
}

static NTSTATUS
RdxVirtMicEvtStreamGetPresentationPosition(
    _In_  ACXSTREAM  Stream,
    _Out_ PULONGLONG PositionInBlocks,
    _Out_ PULONGLONG QPCPosition
)
{
    PRDX_STREAM_CONTEXT streamCtx = RdxGetStreamContext(Stream);
    LARGE_INTEGER       qpcNow;
    KIRQL               oldIrql;

    KeAcquireSpinLock(&streamCtx->StreamLock, &oldIrql);
    qpcNow = KeQueryPerformanceCounter(NULL);
    *PositionInBlocks = streamCtx->PresentationFrames;
    *QPCPosition = (ULONGLONG)qpcNow.QuadPart;
    KeReleaseSpinLock(&streamCtx->StreamLock, oldIrql);

    return STATUS_SUCCESS;
}

static NTSTATUS
RdxVirtMicValidateStreamFormat(
    _In_  ACXDATAFORMAT StreamFormat,
    _Out_ PUSHORT       OutChannels,
    _Out_ PUSHORT       OutBitsPerSample,
    _Out_ PULONG        OutBlockAlign,
    _Out_ PBOOLEAN      OutIsFloat32
)
{
    ULONG                               sampleRate;
    USHORT                              channels;
    ULONG                               bitsPerSample;
    ULONG                               blockAlign;
    PKSDATAFORMAT                       ksFormat;
    PKSDATAFORMAT_WAVEFORMATEXTENSIBLE  ksExt;
    BOOLEAN                             isFloat32 = FALSE;

    sampleRate = AcxDataFormatGetSampleRate(StreamFormat);
    channels = AcxDataFormatGetChannelsCount(StreamFormat);
    bitsPerSample = AcxDataFormatGetBitsPerSample(StreamFormat);
    blockAlign = AcxDataFormatGetBlockAlign(StreamFormat);

    if (sampleRate != RDX_VIRTMIC_SAMPLE_RATE || (channels != 1u && channels != 2u)) {
        return STATUS_NOT_SUPPORTED;
    }

    ksFormat = (PKSDATAFORMAT)AcxDataFormatGetKsDataFormat(StreamFormat);
    if (ksFormat == NULL) {
        return STATUS_INVALID_PARAMETER;
    }

    if (IsEqualGUID(&ksFormat->SubFormat, &KSDATAFORMAT_SUBTYPE_IEEE_FLOAT)) {
        isFloat32 = TRUE;
    } else if (IsEqualGUID(&ksFormat->SubFormat, &KSDATAFORMAT_SUBTYPE_PCM)) {
        isFloat32 = FALSE;
    } else if (ksFormat->FormatSize >= sizeof(KSDATAFORMAT_WAVEFORMATEXTENSIBLE)) {
        ksExt = (PKSDATAFORMAT_WAVEFORMATEXTENSIBLE)ksFormat;
        if (ksExt->WaveFormatExt.Format.wFormatTag == WAVE_FORMAT_EXTENSIBLE) {
            if (IsEqualGUID(&ksExt->WaveFormatExt.SubFormat, &KSDATAFORMAT_SUBTYPE_IEEE_FLOAT)) {
                isFloat32 = TRUE;
            } else if (IsEqualGUID(&ksExt->WaveFormatExt.SubFormat, &KSDATAFORMAT_SUBTYPE_PCM)) {
                isFloat32 = FALSE;
            } else {
                return STATUS_NOT_SUPPORTED;
            }
        } else {
            return STATUS_NOT_SUPPORTED;
        }
    } else {
        return STATUS_NOT_SUPPORTED;
    }

    if (isFloat32 && bitsPerSample != 32u) {
        return STATUS_NOT_SUPPORTED;
    }
    if (!isFloat32 && bitsPerSample != 16u) {
        return STATUS_NOT_SUPPORTED;
    }
    if (blockAlign != (ULONG)channels * (bitsPerSample / 8u)) {
        return STATUS_INVALID_PARAMETER;
    }

    *OutChannels = channels;
    *OutBitsPerSample = (USHORT)bitsPerSample;
    *OutBlockAlign = blockAlign;
    *OutIsFloat32 = isFloat32;
    return STATUS_SUCCESS;
}

NTSTATUS
RdxVirtMicEvtCircuitCreateStream(
    _In_ WDFDEVICE       Device,
    _In_ ACXCIRCUIT      Circuit,
    _In_ ACXPIN          Pin,
    _In_ PACXSTREAM_INIT StreamInit,
    _In_ ACXDATAFORMAT   StreamFormat,
    _In_ const GUID     *SignalProcessingMode,
    _In_ ACXOBJECTBAG    VarArguments
)
{
    NTSTATUS                status;
    USHORT                  channels = 0u;
    USHORT                  bitsPerSample = 0u;
    ULONG                   blockAlign = 0u;
    BOOLEAN                 isFloat32 = FALSE;
    ACX_STREAM_CALLBACKS    streamCallbacks;
    ACX_RT_STREAM_CALLBACKS rtCallbacks;
    WDF_OBJECT_ATTRIBUTES   streamAttrs;
    ACXSTREAM               stream = NULL;
    PRDX_STREAM_CONTEXT     streamCtx;

    UNREFERENCED_PARAMETER(Pin);
    UNREFERENCED_PARAMETER(SignalProcessingMode);
    UNREFERENCED_PARAMETER(VarArguments);

    status = RdxVirtMicValidateStreamFormat(
        StreamFormat,
        &channels,
        &bitsPerSample,
        &blockAlign,
        &isFloat32
    );
    if (!NT_SUCCESS(status)) {
        return status;
    }

    ACX_STREAM_CALLBACKS_INIT(&streamCallbacks);
    streamCallbacks.EvtAcxStreamPrepareHardware = RdxVirtMicEvtStreamPrepareHardware;
    streamCallbacks.EvtAcxStreamReleaseHardware = RdxVirtMicEvtStreamReleaseHardware;
    streamCallbacks.EvtAcxStreamRun = RdxVirtMicEvtStreamRun;
    streamCallbacks.EvtAcxStreamPause = RdxVirtMicEvtStreamPause;

    status = AcxStreamInitAssignAcxStreamCallbacks(StreamInit, &streamCallbacks);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    ACX_RT_STREAM_CALLBACKS_INIT(&rtCallbacks);
    rtCallbacks.EvtAcxStreamGetHwLatency = RdxVirtMicEvtStreamGetHwLatency;
    rtCallbacks.EvtAcxStreamAllocateRtPackets = RdxVirtMicEvtStreamAllocateRtPackets;
    rtCallbacks.EvtAcxStreamFreeRtPackets = RdxVirtMicEvtStreamFreeRtPackets;
    rtCallbacks.EvtAcxStreamGetCurrentPacket = RdxVirtMicEvtStreamGetCurrentPacket;
    rtCallbacks.EvtAcxStreamGetCapturePacket = RdxVirtMicEvtStreamGetCapturePacket;
    rtCallbacks.EvtAcxStreamGetPresentationPosition = RdxVirtMicEvtStreamGetPresentationPosition;

    status = AcxStreamInitAssignAcxRtStreamCallbacks(StreamInit, &rtCallbacks);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&streamAttrs, RDX_STREAM_CONTEXT);
    streamAttrs.EvtCleanupCallback = RdxVirtMicStreamEvtCleanup;

    status = AcxRtStreamCreate(Device, Circuit, &streamAttrs, &StreamInit, &stream);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    streamCtx = RdxGetStreamContext(stream);
    RtlZeroMemory(streamCtx, sizeof(*streamCtx));
    KeInitializeSpinLock(&streamCtx->StreamLock);
    streamCtx->LockInitialized = TRUE;
    streamCtx->ParentFdo = Device;
    streamCtx->Stream = stream;
    streamCtx->SampleRate = RDX_VIRTMIC_SAMPLE_RATE;
    streamCtx->Channels = channels;
    streamCtx->BitsPerSample = bitsPerSample;
    streamCtx->BlockAlign = blockAlign;
    streamCtx->IsFloat32 = isFloat32;

    return STATUS_SUCCESS;
}
