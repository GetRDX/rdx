/*
 * Device lifecycle and private exclusive control PDO for rdx_virtmic.sys.
 *
 * Architecture:
 *   - The PnP FDO (ROOT\RDXVirtualMic) hosts the ACX capture circuit
 *     (KSCATEGORY_AUDIO / KSCATEGORY_CAPTURE / KSCATEGORY_REALTIME /
 *     KSCATEGORY_TOPOLOGY) so AudioEndpointBuilder and audiodg.exe can open KS
 *     handles freely.
 *   - A hidden static Raw Child PDO (RDXVirtualMic\Control) exposes
 *     GUID_DEVINTERFACE_RDX_VIRTMIC_CONTROL with:
 *       * Strict SDDL: D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU)
 *       * Explicit TokenIntegrityLevel >= SECURITY_MANDATORY_MEDIUM_RID check
 *         in EvtFileCreate (blocks Low-Integrity / Untrusted handle squatting)
 *       * FILE_DEVICE_SECURE_OPEN (OR'd into PDO characteristics)
 *       * WdfDeviceInitSetExclusive(TRUE) (single feeder handle at a time)
 *       * Sequential PASSIVE_LEVEL METHOD_BUFFERED I/O queue (zero user-MDL mapping)
 *   - EvtFileCleanup and EvtFileClose on the control PDO latch ControlCleanedUp,
 *     unconditionally scrub the PCM ring buffer to zero, and notify ACX that the
 *     microphone jack is unplugged, so Windows auto-reverts to the user's real
 *     microphone even after TerminateProcess or JobChild termination.
 */

#include "driver.h"

static EVT_WDF_DEVICE_FILE_CREATE RdxVirtMicControlEvtFileCreate;
static EVT_WDF_FILE_CLEANUP       RdxVirtMicControlEvtFileCleanup;
static EVT_WDF_FILE_CLOSE         RdxVirtMicControlEvtFileClose;
static EVT_WDF_WORKITEM           RdxVirtMicJackNotifyWorkItemEvt;

_IRQL_requires_max_(PASSIVE_LEVEL)
static VOID
RdxVirtMicNotifyJackPassive(
    _In_ PRDX_DEVICE_CONTEXT DevCtx
)
{
    ACXJACK jack = NULL;

    WdfWaitLockAcquire(DevCtx->JackNotifyLock, NULL);

    WdfSpinLockAcquire(DevCtx->Lock);
    jack = DevCtx->CaptureJack;
    if (jack != NULL) {
        WdfObjectReference(jack);
    }
    WdfSpinLockRelease(DevCtx->Lock);

    if (jack != NULL) {
        AcxJackChangeStateNotification(jack);
        WdfObjectDereference(jack);
    }

    WdfWaitLockRelease(DevCtx->JackNotifyLock);
}

static VOID
RdxVirtMicJackNotifyWorkItemEvt(
    _In_ WDFWORKITEM WorkItem
)
{
    WDFDEVICE           device = (WDFDEVICE)WdfWorkItemGetParentObject(WorkItem);
    PRDX_DEVICE_CONTEXT devCtx = RdxGetDeviceContext(device);

    RdxVirtMicNotifyJackPassive(devCtx);
}

VOID
RdxVirtMicNotifyJackState(
    _In_ PRDX_DEVICE_CONTEXT DevCtx
)
{
    /*
     * AcxJackChangeStateNotification requires PASSIVE_LEVEL. All normal callers
     * (passive sequential IOCTL queue, EvtFileCleanup/Close) already execute at
     * PASSIVE_LEVEL; fall back to the FDO workitem defensively if ever above.
     */
    if (KeGetCurrentIrql() == PASSIVE_LEVEL) {
        RdxVirtMicNotifyJackPassive(DevCtx);
    } else if (DevCtx->JackNotifyWorkItem != NULL) {
        WdfWorkItemEnqueue(DevCtx->JackNotifyWorkItem);
    }
}

VOID
RdxVirtMicControlTeardown(
    _In_ PRDX_DEVICE_CONTEXT DevCtx,
    _In_ BOOLEAN             MarkCleanedUp
)
{
    BOOLEAN wasConnected = FALSE;

    WdfSpinLockAcquire(DevCtx->Lock);
    if (MarkCleanedUp) {
        DevCtx->ControlCleanedUp = TRUE;
    }
    rdx_ringbuf_hard_reset(&DevCtx->RingBuf);
    wasConnected = DevCtx->JackConnected;
    DevCtx->JackConnected = FALSE;
    WdfSpinLockRelease(DevCtx->Lock);

    /* Never invoke ACX notifications while holding a spinlock at DISPATCH_LEVEL. */
    if (wasConnected) {
        RdxVirtMicNotifyJackState(DevCtx);
    }
}

/*
 * Enforces TokenIntegrityLevel >= SECURITY_MANDATORY_MEDIUM_RID for all
 * user-mode opens of the exclusive control PDO so Low-Integrity or Untrusted
 * processes holding IU (S-1-5-4) cannot open a read-only handle and DoS
 * rdx-host.exe. Fails closed on any query or SID validation error.
 */
_IRQL_requires_max_(PASSIVE_LEVEL)
static NTSTATUS
RdxVirtMicVerifyCallerIntegrity(
    _In_ WDFREQUEST Request
)
{
    WDF_REQUEST_PARAMETERS    params;
    PIO_SECURITY_CONTEXT      secCtx;
    PSECURITY_SUBJECT_CONTEXT subjCtx;
    PACCESS_TOKEN             token = NULL;
    HANDLE                    tokenHandle = NULL;
    NTSTATUS                  status;
    ULONG                     returnLength = 0u;
    PSID                      sid;
    PUCHAR                    subAuthCountPtr;
    PULONG                    ridPtr;
    union {
        TOKEN_MANDATORY_LABEL Label;
        UCHAR                 Raw[sizeof(TOKEN_MANDATORY_LABEL) + SECURITY_MAX_SID_SIZE];
    } labelBuf;

    if (WdfRequestGetRequestorMode(Request) == KernelMode) {
        return STATUS_SUCCESS;
    }

    if (KeGetCurrentIrql() != PASSIVE_LEVEL) {
        return STATUS_ACCESS_DENIED;
    }

    WDF_REQUEST_PARAMETERS_INIT(&params);
    WdfRequestGetParameters(Request, &params);
    if (params.Type != WdfRequestTypeCreate) {
        return STATUS_ACCESS_DENIED;
    }

    secCtx = params.Parameters.Create.SecurityContext;
    if (secCtx == NULL || secCtx->AccessState == NULL) {
        return STATUS_ACCESS_DENIED;
    }

    subjCtx = &secCtx->AccessState->SubjectSecurityContext;
    SeLockSubjectContext(subjCtx);
    token = SeQuerySubjectContextToken(subjCtx);
    if (token != NULL) {
        ObReferenceObject(token);
    }
    SeUnlockSubjectContext(subjCtx);

    if (token == NULL) {
        return STATUS_ACCESS_DENIED;
    }

    status = ObOpenObjectByPointer(
        token,
        OBJ_KERNEL_HANDLE,
        NULL,
        TOKEN_QUERY,
        *SeTokenObjectType,
        KernelMode,
        &tokenHandle
    );
    ObDereferenceObject(token);
    if (!NT_SUCCESS(status)) {
        return STATUS_ACCESS_DENIED;
    }

    RtlZeroMemory(&labelBuf, sizeof(labelBuf));
    status = ZwQueryInformationToken(
        tokenHandle,
        TokenIntegrityLevel,
        &labelBuf,
        (ULONG)sizeof(labelBuf),
        &returnLength
    );
    (VOID)ZwClose(tokenHandle);
    if (!NT_SUCCESS(status) || returnLength < sizeof(TOKEN_MANDATORY_LABEL)) {
        return STATUS_ACCESS_DENIED;
    }

    sid = labelBuf.Label.Sid;
    if (sid == NULL || !RtlValidSid(sid)) {
        return STATUS_ACCESS_DENIED;
    }

    subAuthCountPtr = RtlSubAuthorityCountSid(sid);
    if (subAuthCountPtr == NULL || *subAuthCountPtr == 0) {
        return STATUS_ACCESS_DENIED;
    }

    ridPtr = RtlSubAuthoritySid(sid, (ULONG)(*subAuthCountPtr - 1));
    if (ridPtr == NULL || *ridPtr < (ULONG)SECURITY_MANDATORY_MEDIUM_RID) {
        return STATUS_ACCESS_DENIED;
    }

    return STATUS_SUCCESS;
}

static VOID
RdxVirtMicControlEvtFileCreate(
    _In_ WDFDEVICE     Device,
    _In_ WDFREQUEST    Request,
    _In_ WDFFILEOBJECT FileObject
)
{
    PRDX_CONTROL_PDO_CONTEXT pdoCtx = RdxGetControlPdoContext(Device);
    PRDX_DEVICE_CONTEXT      devCtx = RdxGetDeviceContext(pdoCtx->ParentFdo);
    NTSTATUS                 status;

    UNREFERENCED_PARAMETER(FileObject);

    status = RdxVirtMicVerifyCallerIntegrity(Request);
    if (!NT_SUCCESS(status)) {
        WdfRequestComplete(Request, status);
        return;
    }

    /* Defense-in-depth alongside WdfDeviceInitSetExclusive(TRUE). */
    if (InterlockedCompareExchange(&devCtx->ControlOpenCount, 1, 0) != 0) {
        WdfRequestComplete(Request, STATUS_ACCESS_DENIED);
        return;
    }

    WdfSpinLockAcquire(devCtx->Lock);
    rdx_ringbuf_hard_reset(&devCtx->RingBuf);
    devCtx->ControlCleanedUp = FALSE;
    WdfSpinLockRelease(devCtx->Lock);

    WdfRequestComplete(Request, STATUS_SUCCESS);
}

static VOID
RdxVirtMicControlEvtFileCleanup(
    _In_ WDFFILEOBJECT FileObject
)
{
    WDFDEVICE                pdo = WdfFileObjectGetDevice(FileObject);
    PRDX_CONTROL_PDO_CONTEXT pdoCtx = RdxGetControlPdoContext(pdo);
    PRDX_DEVICE_CONTEXT      devCtx = RdxGetDeviceContext(pdoCtx->ParentFdo);

    /*
     * Fired synchronously by the I/O Manager as soon as the last user-mode
     * handle closes (including TerminateProcess and JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE).
     */
    RdxVirtMicControlTeardown(devCtx, TRUE);
}

static VOID
RdxVirtMicControlEvtFileClose(
    _In_ WDFFILEOBJECT FileObject
)
{
    WDFDEVICE                pdo = WdfFileObjectGetDevice(FileObject);
    PRDX_CONTROL_PDO_CONTEXT pdoCtx = RdxGetControlPdoContext(pdo);
    PRDX_DEVICE_CONTEXT      devCtx = RdxGetDeviceContext(pdoCtx->ParentFdo);

    RdxVirtMicControlTeardown(devCtx, TRUE);
    InterlockedExchange(&devCtx->ControlOpenCount, 0);
}

_IRQL_requires_max_(PASSIVE_LEVEL)
static NTSTATUS
RdxVirtMicCreateControlPdo(
    _In_  WDFDEVICE  ParentFdo,
    _Out_ WDFDEVICE *OutControlPdo
)
{
    NTSTATUS                    status;
    PWDFDEVICE_INIT             pdoInit = NULL;
    WDFDEVICE                   controlPdo = NULL;
    WDF_OBJECT_ATTRIBUTES       pdoAttrs;
    WDF_FILEOBJECT_CONFIG       fileConfig;
    WDF_DEVICE_PNP_CAPABILITIES pnpCaps;
    WDF_DEVICE_STATE            devState;
    PRDX_CONTROL_PDO_CONTEXT    pdoCtx;

    DECLARE_CONST_UNICODE_STRING(sddl, RDX_VIRTMIC_CONTROL_SDDL_W);
    DECLARE_CONST_UNICODE_STRING(deviceId, L"RDXVirtualMic\\Control");
    DECLARE_CONST_UNICODE_STRING(hardwareId, L"RDXVirtualMic\\Control");
    DECLARE_CONST_UNICODE_STRING(instanceId, L"0");
    DECLARE_CONST_UNICODE_STRING(deviceDesc, L"RDX Virtual Microphone Control");
    DECLARE_CONST_UNICODE_STRING(deviceLocation, L"RDX Virtual Audio");

    *OutControlPdo = NULL;

    pdoInit = WdfPdoInitAllocate(ParentFdo);
    if (pdoInit == NULL) {
        return STATUS_INSUFFICIENT_RESOURCES;
    }

    status = WdfPdoInitAssignRawDevice(pdoInit, &GUID_DEVCLASS_SYSTEM);
    if (!NT_SUCCESS(status)) {
        goto fail_init;
    }

    status = WdfDeviceInitAssignSDDLString(pdoInit, &sddl);
    if (!NT_SUCCESS(status)) {
        goto fail_init;
    }

    WdfDeviceInitSetExclusive(pdoInit, TRUE);
    /* OrInValues = TRUE preserves FILE_AUTOGENERATED_DEVICE_NAME set by WdfPdoInitAllocate. */
    WdfDeviceInitSetCharacteristics(pdoInit, FILE_DEVICE_SECURE_OPEN, TRUE);
    WdfDeviceInitSetIoType(pdoInit, WdfDeviceIoBuffered);

    status = WdfPdoInitAssignDeviceID(pdoInit, &deviceId);
    if (!NT_SUCCESS(status)) {
        goto fail_init;
    }

    status = WdfPdoInitAddHardwareID(pdoInit, &hardwareId);
    if (!NT_SUCCESS(status)) {
        goto fail_init;
    }

    status = WdfPdoInitAssignInstanceID(pdoInit, &instanceId);
    if (!NT_SUCCESS(status)) {
        goto fail_init;
    }

    status = WdfPdoInitAddDeviceText(pdoInit, &deviceDesc, &deviceLocation, 0x0409);
    if (!NT_SUCCESS(status)) {
        goto fail_init;
    }
    WdfPdoInitSetDefaultLocale(pdoInit, 0x0409);

    WDF_FILEOBJECT_CONFIG_INIT(
        &fileConfig,
        RdxVirtMicControlEvtFileCreate,
        RdxVirtMicControlEvtFileClose,
        RdxVirtMicControlEvtFileCleanup
    );
    fileConfig.AutoForwardCleanupClose = WdfFalse;
    WdfDeviceInitSetFileObjectConfig(pdoInit, &fileConfig, WDF_NO_OBJECT_ATTRIBUTES);

    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&pdoAttrs, RDX_CONTROL_PDO_CONTEXT);
    status = WdfDeviceCreate(&pdoInit, &pdoAttrs, &controlPdo);
    if (!NT_SUCCESS(status)) {
        goto fail_init;
    }
    /* WdfDeviceCreate consumed pdoInit on success. */
    pdoInit = NULL;

    pdoCtx = RdxGetControlPdoContext(controlPdo);
    pdoCtx->ParentFdo = ParentFdo;

    WDF_DEVICE_PNP_CAPABILITIES_INIT(&pnpCaps);
    pnpCaps.RawDeviceOK = WdfTrue;
    pnpCaps.SilentInstall = WdfTrue;
    pnpCaps.NoDisplayInUI = WdfTrue;
    pnpCaps.Removable = WdfFalse;
    pnpCaps.SurpriseRemovalOK = WdfTrue;
    WdfDeviceSetPnpCapabilities(controlPdo, &pnpCaps);

    WDF_DEVICE_STATE_INIT(&devState);
    devState.DontDisplayInUI = WdfTrue;
    WdfDeviceSetDeviceState(controlPdo, &devState);

    status = RdxVirtMicCreateControlQueue(controlPdo);
    if (!NT_SUCCESS(status)) {
        WdfObjectDelete(controlPdo);
        return status;
    }

    status = WdfDeviceCreateDeviceInterface(
        controlPdo,
        &GUID_DEVINTERFACE_RDX_VIRTMIC_CONTROL,
        NULL
    );
    if (!NT_SUCCESS(status)) {
        WdfObjectDelete(controlPdo);
        return status;
    }

    status = WdfFdoAddStaticChild(ParentFdo, controlPdo);
    if (!NT_SUCCESS(status)) {
        WdfObjectDelete(controlPdo);
        return status;
    }

    *OutControlPdo = controlPdo;
    return STATUS_SUCCESS;

fail_init:
    if (pdoInit != NULL) {
        WdfDeviceInitFree(pdoInit);
    }
    return status;
}

_IRQL_requires_max_(PASSIVE_LEVEL)
static VOID
RdxVirtMicDetachCaptureCircuit(
    _In_ WDFDEVICE           Device,
    _In_ PRDX_DEVICE_CONTEXT DevCtx
)
{
    ACXCIRCUIT circuit = NULL;
    ACXJACK    jack = NULL;

    WdfWaitLockAcquire(DevCtx->JackNotifyLock, NULL);

    WdfSpinLockAcquire(DevCtx->Lock);
    rdx_ringbuf_hard_reset(&DevCtx->RingBuf);
    DevCtx->JackConnected = FALSE;
    circuit = DevCtx->CaptureCircuit;
    DevCtx->CaptureCircuit = NULL;
    jack = DevCtx->CaptureJack;
    DevCtx->CaptureJack = NULL;
    DevCtx->CaptureMute = NULL;
    DevCtx->CaptureVolume = NULL;
    WdfSpinLockRelease(DevCtx->Lock);

    if (circuit != NULL) {
        /* AcxDeviceRemoveCircuit unregisters and deletes the circuit object. */
        (VOID)AcxDeviceRemoveCircuit(Device, circuit);
    }

    WdfWaitLockRelease(DevCtx->JackNotifyLock);

    if (DevCtx->JackNotifyWorkItem != NULL) {
        WdfWorkItemFlush(DevCtx->JackNotifyWorkItem);
    }

    if (jack != NULL) {
        WdfObjectDereference(jack);
    }
}

NTSTATUS
RdxVirtMicEvtDevicePrepareHardware(
    _In_ WDFDEVICE    Device,
    _In_ WDFCMRESLIST ResourcesRaw,
    _In_ WDFCMRESLIST ResourcesTranslated
)
{
    NTSTATUS            status;
    PRDX_DEVICE_CONTEXT devCtx = RdxGetDeviceContext(Device);

    UNREFERENCED_PARAMETER(ResourcesRaw);
    UNREFERENCED_PARAMETER(ResourcesTranslated);

    if (devCtx->CaptureCircuit == NULL) {
        ACXCIRCUIT circuit = NULL;
        ACXJACK    jack = NULL;
        ACXMUTE    muteElem = NULL;
        ACXVOLUME  volElem = NULL;

        status = RdxVirtMicCreateCaptureCircuit(
            Device,
            &circuit,
            &jack,
            &muteElem,
            &volElem
        );
        if (!NT_SUCCESS(status)) {
            return status;
        }

        status = AcxDeviceAddCircuit(Device, circuit);
        if (!NT_SUCCESS(status)) {
            WdfObjectDelete(circuit);
            return status;
        }

        /* Publish circuit and child audio objects only after AcxDeviceAddCircuit succeeds. */
        WdfObjectReference(jack);
        WdfSpinLockAcquire(devCtx->Lock);
        devCtx->CaptureCircuit = circuit;
        devCtx->CaptureJack = jack;
        devCtx->CaptureMute = muteElem;
        devCtx->CaptureVolume = volElem;
        WdfSpinLockRelease(devCtx->Lock);
    }

    return STATUS_SUCCESS;
}

VOID
RdxVirtMicEvtDeviceSurpriseRemoval(
    _In_ WDFDEVICE Device
)
{
    PRDX_DEVICE_CONTEXT devCtx = RdxGetDeviceContext(Device);
    RdxVirtMicDetachCaptureCircuit(Device, devCtx);
}

NTSTATUS
RdxVirtMicEvtDeviceReleaseHardware(
    _In_ WDFDEVICE    Device,
    _In_ WDFCMRESLIST ResourcesTranslated
)
{
    PRDX_DEVICE_CONTEXT devCtx = RdxGetDeviceContext(Device);

    UNREFERENCED_PARAMETER(ResourcesTranslated);

    RdxVirtMicDetachCaptureCircuit(Device, devCtx);
    return STATUS_SUCCESS;
}

NTSTATUS
RdxVirtMicEvtDeviceAdd(
    _In_    WDFDRIVER       Driver,
    _Inout_ PWDFDEVICE_INIT DeviceInit
)
{
    NTSTATUS                     status;
    WDF_PNPPOWER_EVENT_CALLBACKS pnpCallbacks;
    ACX_DEVICEINIT_CONFIG        acxInitCfg;
    ACX_DEVICE_CONFIG            acxDevCfg;
    WDF_OBJECT_ATTRIBUTES        devAttrs;
    WDF_OBJECT_ATTRIBUTES        lockAttrs;
    WDF_WORKITEM_CONFIG          workItemCfg;
    WDF_OBJECT_ATTRIBUTES        workItemAttrs;
    WDFDEVICE                    device = NULL;
    PRDX_DEVICE_CONTEXT          devCtx;

    UNREFERENCED_PARAMETER(Driver);

    WDF_PNPPOWER_EVENT_CALLBACKS_INIT(&pnpCallbacks);
    pnpCallbacks.EvtDevicePrepareHardware = RdxVirtMicEvtDevicePrepareHardware;
    pnpCallbacks.EvtDeviceReleaseHardware = RdxVirtMicEvtDeviceReleaseHardware;
    pnpCallbacks.EvtDeviceSurpriseRemoval = RdxVirtMicEvtDeviceSurpriseRemoval;
    WdfDeviceInitSetPnpPowerEventCallbacks(DeviceInit, &pnpCallbacks);

    ACX_DEVICEINIT_CONFIG_INIT(&acxInitCfg);
    status = AcxDeviceInitInitialize(DeviceInit, &acxInitCfg);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&devAttrs, RDX_DEVICE_CONTEXT);
    status = WdfDeviceCreate(&DeviceInit, &devAttrs, &device);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    devCtx = RdxGetDeviceContext(device);
    RtlZeroMemory(devCtx, sizeof(*devCtx));
    devCtx->Device = device;
    devCtx->JackConnected = FALSE;
    devCtx->ControlCleanedUp = TRUE; /* Fail closed until a verified create opens the handle. */
    devCtx->VolumeLevel = 0;         /* 0 dB unity gain */
    devCtx->MuteState = 0u;          /* unmuted */

    WDF_OBJECT_ATTRIBUTES_INIT(&lockAttrs);
    lockAttrs.ParentObject = device;
    status = WdfSpinLockCreate(&lockAttrs, &devCtx->Lock);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    WDF_OBJECT_ATTRIBUTES_INIT(&lockAttrs);
    lockAttrs.ParentObject = device;
    status = WdfWaitLockCreate(&lockAttrs, &devCtx->JackNotifyLock);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    WDF_WORKITEM_CONFIG_INIT(&workItemCfg, RdxVirtMicJackNotifyWorkItemEvt);
    workItemCfg.AutomaticSerialization = FALSE;
    WDF_OBJECT_ATTRIBUTES_INIT(&workItemAttrs);
    workItemAttrs.ParentObject = device;
    status = WdfWorkItemCreate(&workItemCfg, &workItemAttrs, &devCtx->JackNotifyWorkItem);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    rdx_ringbuf_init(
        &devCtx->RingBuf,
        RDX_VIRTMIC_RING_CAPACITY_FRAMES,
        RDX_VIRTMIC_FADE_FRAMES
    );

    ACX_DEVICE_CONFIG_INIT(&acxDevCfg);
    status = AcxDeviceInitialize(device, &acxDevCfg);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    status = RdxVirtMicCreateControlPdo(device, &devCtx->ControlPdo);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    return STATUS_SUCCESS;
}
