/*
 * METHOD_BUFFERED IOCTL handler for the private exclusive control PDO
 * (GUID_DEVINTERFACE_RDX_VIRTMIC_CONTROL) in rdx_virtmic.sys.
 *
 * Every input and output buffer length and every field value is validated
 * fail-closed before touching device or ring-buffer state. METHOD_BUFFERED
 * avoids user-memory MDL mapping and HVCI hazards.
 */

#include "driver.h"

static EVT_WDF_IO_QUEUE_IO_DEVICE_CONTROL RdxVirtMicEvtIoDeviceControl;

static NTSTATUS
RdxVirtMicHandleGetInfo(
    _In_  PRDX_DEVICE_CONTEXT DevCtx,
    _In_  WDFREQUEST          Request,
    _In_  size_t              OutputBufferLength,
    _Out_ size_t             *BytesWritten
)
{
    NTSTATUS          status;
    PRDX_VIRTMIC_INFO outInfo = NULL;
    size_t            actualLen = 0;
    LONG              readers;

    *BytesWritten = 0;

    if (OutputBufferLength < sizeof(RDX_VIRTMIC_INFO)) {
        return STATUS_BUFFER_TOO_SMALL;
    }

    status = WdfRequestRetrieveOutputBuffer(
        Request,
        sizeof(RDX_VIRTMIC_INFO),
        (PVOID *)&outInfo,
        &actualLen
    );
    if (!NT_SUCCESS(status) || actualLen < sizeof(RDX_VIRTMIC_INFO)) {
        return NT_SUCCESS(status) ? STATUS_BUFFER_TOO_SMALL : status;
    }

    readers = InterlockedCompareExchange(&DevCtx->ActiveReaders, 0, 0);

    outInfo->abi_version = RDX_VIRTMIC_ABI_VERSION;
    outInfo->driver_version = RDX_VIRTMIC_DRIVER_VERSION;
    outInfo->sample_rate = RDX_VIRTMIC_SAMPLE_RATE;
    outInfo->channels = RDX_VIRTMIC_CHANNELS;
    outInfo->bits_per_sample = RDX_VIRTMIC_BITS_PER_SAMPLE_S16;
    outInfo->active_readers = (rdx_u32_t)((readers > 0) ? readers : 0);

    WdfSpinLockAcquire(DevCtx->Lock);
    if (DevCtx->ControlCleanedUp) {
        WdfSpinLockRelease(DevCtx->Lock);
        return STATUS_FILE_CLOSED;
    }
    outInfo->jack_connected = DevCtx->JackConnected ? 1u : 0u;
    outInfo->armed = DevCtx->RingBuf.armed;
    WdfSpinLockRelease(DevCtx->Lock);

    *BytesWritten = sizeof(RDX_VIRTMIC_INFO);
    return STATUS_SUCCESS;
}

static NTSTATUS
RdxVirtMicHandleSetState(
    _In_ PRDX_DEVICE_CONTEXT DevCtx,
    _In_ WDFREQUEST          Request,
    _In_ size_t              InputBufferLength
)
{
    NTSTATUS           status;
    PRDX_VIRTMIC_STATE inState = NULL;
    size_t             actualLen = 0;
    BOOLEAN            newJack;
    BOOLEAN            jackChanged = FALSE;

    if (InputBufferLength != sizeof(RDX_VIRTMIC_STATE)) {
        return STATUS_INVALID_BUFFER_SIZE;
    }

    status = WdfRequestRetrieveInputBuffer(
        Request,
        sizeof(RDX_VIRTMIC_STATE),
        (PVOID *)&inState,
        &actualLen
    );
    if (!NT_SUCCESS(status) || actualLen != sizeof(RDX_VIRTMIC_STATE)) {
        return NT_SUCCESS(status) ? STATUS_INVALID_BUFFER_SIZE : status;
    }

    if (inState->armed > 1u || inState->jack_connected > 1u) {
        return STATUS_INVALID_PARAMETER;
    }
    if (inState->sample_rate != 0u && inState->sample_rate != RDX_VIRTMIC_SAMPLE_RATE) {
        return STATUS_INVALID_PARAMETER;
    }
    if ((inState->flags & ~RDX_VIRTMIC_STATE_VALID_FLAGS) != 0u) {
        return STATUS_INVALID_PARAMETER;
    }

    newJack = (inState->jack_connected != 0u) ? TRUE : FALSE;

    WdfSpinLockAcquire(DevCtx->Lock);
    if (DevCtx->ControlCleanedUp) {
        WdfSpinLockRelease(DevCtx->Lock);
        return STATUS_FILE_CLOSED;
    }

    if (inState->armed == 0u) {
        rdx_ringbuf_disarm(&DevCtx->RingBuf);
    } else {
        rdx_ringbuf_arm(&DevCtx->RingBuf);
    }

    if ((inState->flags & RDX_VIRTMIC_STATE_FLAG_FLUSH) != 0u) {
        rdx_ringbuf_flush(&DevCtx->RingBuf);
    }

    if (DevCtx->JackConnected != newJack) {
        DevCtx->JackConnected = newJack;
        jackChanged = TRUE;
    }
    WdfSpinLockRelease(DevCtx->Lock);

    /* Notify ACX outside DevCtx->Lock at PASSIVE_LEVEL with referenced jack lifetime. */
    if (jackChanged) {
        RdxVirtMicNotifyJackState(DevCtx);
    }

    return STATUS_SUCCESS;
}

static NTSTATUS
RdxVirtMicHandleWritePcm(
    _In_  PRDX_DEVICE_CONTEXT DevCtx,
    _In_  WDFREQUEST          Request,
    _In_  size_t              InputBufferLength,
    _In_  size_t              OutputBufferLength,
    _Out_ size_t             *BytesWritten
)
{
    NTSTATUS                      status;
    PRDX_VIRTMIC_WRITE_PCM_HEADER hdr = NULL;
    PRDX_VIRTMIC_WRITE_PCM_RESULT outRes = NULL;
    RDX_VIRTMIC_WRITE_PCM_RESULT  snapshot;
    size_t                        actualInLen = 0;
    size_t                        actualOutLen = 0;
    size_t                        bytesPerFrame;
    size_t                        expectedInLen;
    const UCHAR                  *payload;

    *BytesWritten = 0;

    if (InputBufferLength < sizeof(RDX_VIRTMIC_WRITE_PCM_HEADER)) {
        return STATUS_INVALID_BUFFER_SIZE;
    }
    if (OutputBufferLength > 0 && OutputBufferLength < sizeof(RDX_VIRTMIC_WRITE_PCM_RESULT)) {
        return STATUS_BUFFER_TOO_SMALL;
    }

    status = WdfRequestRetrieveInputBuffer(
        Request,
        sizeof(RDX_VIRTMIC_WRITE_PCM_HEADER),
        (PVOID *)&hdr,
        &actualInLen
    );
    if (!NT_SUCCESS(status) || actualInLen != InputBufferLength) {
        return NT_SUCCESS(status) ? STATUS_INVALID_BUFFER_SIZE : status;
    }

    if (hdr->flags != 0u) {
        return STATUS_INVALID_PARAMETER;
    }
    if (hdr->frame_count == 0u || hdr->frame_count > RDX_VIRTMIC_MAX_WRITE_FRAMES) {
        return STATUS_INVALID_PARAMETER;
    }

    if (hdr->format == RDX_VIRTMIC_FORMAT_PCM_S16) {
        bytesPerFrame = sizeof(rdx_i16_t);
    } else if (hdr->format == RDX_VIRTMIC_FORMAT_PCM_F32) {
        bytesPerFrame = sizeof(rdx_u32_t);
    } else {
        return STATUS_INVALID_PARAMETER;
    }

    /* frame_count <= 1920 and bytesPerFrame <= 4, so multiplication cannot overflow. */
    expectedInLen = sizeof(RDX_VIRTMIC_WRITE_PCM_HEADER) + ((size_t)hdr->frame_count * bytesPerFrame);
    if (actualInLen != expectedInLen) {
        return STATUS_INVALID_BUFFER_SIZE;
    }

    if (OutputBufferLength >= sizeof(RDX_VIRTMIC_WRITE_PCM_RESULT)) {
        status = WdfRequestRetrieveOutputBuffer(
            Request,
            sizeof(RDX_VIRTMIC_WRITE_PCM_RESULT),
            (PVOID *)&outRes,
            &actualOutLen
        );
        if (!NT_SUCCESS(status) || actualOutLen < sizeof(RDX_VIRTMIC_WRITE_PCM_RESULT)) {
            return NT_SUCCESS(status) ? STATUS_BUFFER_TOO_SMALL : status;
        }
    }

    /*
     * Copy input payload under spinlock into the ring buffer. Note that
     * METHOD_BUFFERED shares SystemBuffer between input and output, so we
     * snapshot telemetry to the stack and write outRes only AFTER reading
     * the input payload completely.
     */
    payload = ((const UCHAR *)hdr) + sizeof(RDX_VIRTMIC_WRITE_PCM_HEADER);
    RtlZeroMemory(&snapshot, sizeof(snapshot));

    WdfSpinLockAcquire(DevCtx->Lock);
    if (DevCtx->ControlCleanedUp) {
        WdfSpinLockRelease(DevCtx->Lock);
        return STATUS_FILE_CLOSED;
    }
    if (hdr->format == RDX_VIRTMIC_FORMAT_PCM_S16) {
        (VOID)rdx_ringbuf_write_s16(&DevCtx->RingBuf, (const rdx_i16_t *)payload, hdr->frame_count);
    } else {
        (VOID)rdx_ringbuf_write_f32_bits(&DevCtx->RingBuf, (const rdx_u32_t *)payload, hdr->frame_count);
    }
    rdx_ringbuf_snapshot_telemetry(&DevCtx->RingBuf, &snapshot);
    WdfSpinLockRelease(DevCtx->Lock);

    if (outRes != NULL) {
        *outRes = snapshot;
        *BytesWritten = sizeof(RDX_VIRTMIC_WRITE_PCM_RESULT);
    }

    return STATUS_SUCCESS;
}

static VOID
RdxVirtMicEvtIoDeviceControl(
    _In_ WDFQUEUE   Queue,
    _In_ WDFREQUEST Request,
    _In_ size_t     OutputBufferLength,
    _In_ size_t     InputBufferLength,
    _In_ ULONG      IoControlCode
)
{
    WDFDEVICE                pdo = WdfIoQueueGetDevice(Queue);
    PRDX_CONTROL_PDO_CONTEXT pdoCtx = RdxGetControlPdoContext(pdo);
    PRDX_DEVICE_CONTEXT      devCtx = RdxGetDeviceContext(pdoCtx->ParentFdo);
    NTSTATUS                 status = STATUS_INVALID_DEVICE_REQUEST;
    size_t                   bytesWritten = 0;

    switch (IoControlCode) {
    case IOCTL_RDX_VIRTMIC_GET_INFO:
        status = RdxVirtMicHandleGetInfo(devCtx, Request, OutputBufferLength, &bytesWritten);
        break;

    case IOCTL_RDX_VIRTMIC_SET_STATE:
        status = RdxVirtMicHandleSetState(devCtx, Request, InputBufferLength);
        break;

    case IOCTL_RDX_VIRTMIC_WRITE_PCM:
        status = RdxVirtMicHandleWritePcm(
            devCtx,
            Request,
            InputBufferLength,
            OutputBufferLength,
            &bytesWritten
        );
        break;

    default:
        status = STATUS_INVALID_DEVICE_REQUEST;
        break;
    }

    WdfRequestCompleteWithInformation(Request, status, bytesWritten);
}

_IRQL_requires_max_(PASSIVE_LEVEL)
NTSTATUS
RdxVirtMicCreateControlQueue(
    _In_ WDFDEVICE ControlPdo
)
{
    WDF_IO_QUEUE_CONFIG   queueConfig;
    WDF_OBJECT_ATTRIBUTES queueAttrs;
    WDFQUEUE              queue = NULL;

    /*
     * Sequential + PASSIVE_LEVEL dispatch serializes SET_STATE/WRITE_PCM on the
     * exclusive handle and guarantees AcxJackChangeStateNotification runs at PASSIVE_LEVEL.
     */
    WDF_IO_QUEUE_CONFIG_INIT_DEFAULT_QUEUE(&queueConfig, WdfIoQueueDispatchSequential);
    queueConfig.EvtIoDeviceControl = RdxVirtMicEvtIoDeviceControl;

    WDF_OBJECT_ATTRIBUTES_INIT(&queueAttrs);
    queueAttrs.ExecutionLevel = WdfExecutionLevelPassive;

    return WdfIoQueueCreate(
        ControlPdo,
        &queueConfig,
        &queueAttrs,
        &queue
    );
}
