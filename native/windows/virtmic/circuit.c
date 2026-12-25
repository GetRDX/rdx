/*
 * Input-only capture ACXCIRCUIT ("RDX Microphone") for rdx_virtmic.sys.
 *
 * Topology:
 *   Bridge Pin (KSNODETYPE_MICROPHONE, dynamic ACXJACK)
 *     -> ACXMUTE (2ch)
 *     -> ACXVOLUME (-96 dB .. 0 dB, 0.5 dB step, 2ch)
 *     -> Host Capture Pin (KSCATEGORY_AUDIO, WaveRT streaming, 48 kHz)
 *
 * Supported capture data formats on the Host Pin:
 *   - 48 kHz, 1 channel (mono), 16-bit PCM (default)
 *   - 48 kHz, 1 channel (mono), 32-bit IEEE Float
 *   - 48 kHz, 2 channels (dual-mono stereo compat), 16-bit PCM
 *   - 48 kHz, 2 channels (dual-mono stereo compat), 32-bit IEEE Float
 */

#include "driver.h"

static EVT_ACX_JACK_RETRIEVE_PRESENCE_STATE RdxVirtMicEvtJackRetrievePresenceState;
static EVT_ACX_VOLUME_ASSIGN_LEVEL          RdxVirtMicEvtVolumeAssignLevel;
static EVT_ACX_VOLUME_RETRIEVE_LEVEL        RdxVirtMicEvtVolumeRetrieveLevel;
static EVT_ACX_MUTE_ASSIGN_STATE            RdxVirtMicEvtMuteAssignState;
static EVT_ACX_MUTE_RETRIEVE_STATE          RdxVirtMicEvtMuteRetrieveState;

static NTSTATUS
RdxVirtMicEvtJackRetrievePresenceState(
    _In_  ACXJACK  Jack,
    _Out_ PBOOLEAN IsConnected
)
{
    PRDX_AUDIO_OBJ_CONTEXT jackCtx = RdxGetAudioObjContext(Jack);
    PRDX_DEVICE_CONTEXT    devCtx = RdxGetDeviceContext(jackCtx->ParentFdo);

    WdfSpinLockAcquire(devCtx->Lock);
    *IsConnected = devCtx->JackConnected;
    WdfSpinLockRelease(devCtx->Lock);

    return STATUS_SUCCESS;
}

static NTSTATUS
RdxVirtMicEvtVolumeAssignLevel(
    _In_ ACXVOLUME Volume,
    _In_ ULONG     Channel,
    _In_ LONG      VolumeLevel
)
{
    PRDX_AUDIO_OBJ_CONTEXT objCtx = RdxGetAudioObjContext(Volume);
    PRDX_DEVICE_CONTEXT    devCtx = RdxGetDeviceContext(objCtx->ParentFdo);

    if (Channel != 0u && Channel != 1u && Channel != ALL_CHANNELS_ID) {
        return STATUS_INVALID_PARAMETER;
    }

    if (VolumeLevel < RDX_VIRTMIC_VOL_MIN_DB_Q16) {
        VolumeLevel = RDX_VIRTMIC_VOL_MIN_DB_Q16;
    } else if (VolumeLevel > RDX_VIRTMIC_VOL_MAX_DB_Q16) {
        VolumeLevel = RDX_VIRTMIC_VOL_MAX_DB_Q16;
    }

    WdfSpinLockAcquire(devCtx->Lock);
    devCtx->VolumeLevel = VolumeLevel;
    WdfSpinLockRelease(devCtx->Lock);

    return STATUS_SUCCESS;
}

static NTSTATUS
RdxVirtMicEvtVolumeRetrieveLevel(
    _In_  ACXVOLUME Volume,
    _In_  ULONG     Channel,
    _Out_ LONG     *VolumeLevel
)
{
    PRDX_AUDIO_OBJ_CONTEXT objCtx = RdxGetAudioObjContext(Volume);
    PRDX_DEVICE_CONTEXT    devCtx = RdxGetDeviceContext(objCtx->ParentFdo);

    if (Channel != 0u && Channel != 1u && Channel != ALL_CHANNELS_ID) {
        return STATUS_INVALID_PARAMETER;
    }

    WdfSpinLockAcquire(devCtx->Lock);
    *VolumeLevel = devCtx->VolumeLevel;
    WdfSpinLockRelease(devCtx->Lock);

    return STATUS_SUCCESS;
}

static NTSTATUS
RdxVirtMicEvtMuteAssignState(
    _In_ ACXMUTE Mute,
    _In_ ULONG   Channel,
    _In_ ULONG   State
)
{
    PRDX_AUDIO_OBJ_CONTEXT objCtx = RdxGetAudioObjContext(Mute);
    PRDX_DEVICE_CONTEXT    devCtx = RdxGetDeviceContext(objCtx->ParentFdo);

    if (Channel != 0u && Channel != 1u && Channel != ALL_CHANNELS_ID) {
        return STATUS_INVALID_PARAMETER;
    }

    WdfSpinLockAcquire(devCtx->Lock);
    devCtx->MuteState = (State != 0u) ? 1u : 0u;
    WdfSpinLockRelease(devCtx->Lock);

    return STATUS_SUCCESS;
}

static NTSTATUS
RdxVirtMicEvtMuteRetrieveState(
    _In_  ACXMUTE Mute,
    _In_  ULONG   Channel,
    _Out_ ULONG  *State
)
{
    PRDX_AUDIO_OBJ_CONTEXT objCtx = RdxGetAudioObjContext(Mute);
    PRDX_DEVICE_CONTEXT    devCtx = RdxGetDeviceContext(objCtx->ParentFdo);

    if (Channel != 0u && Channel != 1u && Channel != ALL_CHANNELS_ID) {
        return STATUS_INVALID_PARAMETER;
    }

    WdfSpinLockAcquire(devCtx->Lock);
    *State = devCtx->MuteState;
    WdfSpinLockRelease(devCtx->Lock);

    return STATUS_SUCCESS;
}

_IRQL_requires_max_(PASSIVE_LEVEL)
static NTSTATUS
RdxVirtMicAddPinFormat(
    _In_  WDFDEVICE         Device,
    _In_  ACXDATAFORMATLIST FormatList,
    _In_  USHORT            Channels,
    _In_  USHORT            BitsPerSample,
    _In_  ULONG             ChannelMask,
    _In_  const GUID       *SubFormat,
    _In_  BOOLEAN           MakeDefault
)
{
    NTSTATUS                           status;
    KSDATAFORMAT_WAVEFORMATEXTENSIBLE  ksFmt;
    ACX_DATAFORMAT_CONFIG              fmtCfg;
    WDF_OBJECT_ATTRIBUTES              attrs;
    ACXDATAFORMAT                      dataFormat = NULL;
    USHORT                             blockAlign;

    blockAlign = (USHORT)(Channels * (BitsPerSample / 8u));

    RtlZeroMemory(&ksFmt, sizeof(ksFmt));
    ksFmt.DataFormat.FormatSize = sizeof(KSDATAFORMAT_WAVEFORMATEXTENSIBLE);
    ksFmt.DataFormat.Flags = 0u;
    ksFmt.DataFormat.SampleSize = blockAlign;
    ksFmt.DataFormat.Reserved = 0u;
    ksFmt.DataFormat.MajorFormat = KSDATAFORMAT_TYPE_AUDIO;
    ksFmt.DataFormat.SubFormat = *SubFormat;
    ksFmt.DataFormat.Specifier = KSDATAFORMAT_SPECIFIER_WAVEFORMATEX;

    ksFmt.WaveFormatExt.Format.wFormatTag = WAVE_FORMAT_EXTENSIBLE;
    ksFmt.WaveFormatExt.Format.nChannels = Channels;
    ksFmt.WaveFormatExt.Format.nSamplesPerSec = RDX_VIRTMIC_SAMPLE_RATE;
    ksFmt.WaveFormatExt.Format.nAvgBytesPerSec = RDX_VIRTMIC_SAMPLE_RATE * (ULONG)blockAlign;
    ksFmt.WaveFormatExt.Format.nBlockAlign = blockAlign;
    ksFmt.WaveFormatExt.Format.wBitsPerSample = BitsPerSample;
    ksFmt.WaveFormatExt.Format.cbSize = sizeof(WAVEFORMATEXTENSIBLE) - sizeof(WAVEFORMATEX);
    ksFmt.WaveFormatExt.Samples.wValidBitsPerSample = BitsPerSample;
    ksFmt.WaveFormatExt.dwChannelMask = ChannelMask;
    ksFmt.WaveFormatExt.SubFormat = *SubFormat;

    ACX_DATAFORMAT_CONFIG_INIT_KS(&fmtCfg, (PKSDATAFORMAT)&ksFmt);
    WDF_OBJECT_ATTRIBUTES_INIT(&attrs);
    attrs.ParentObject = FormatList;

    status = AcxDataFormatCreate(Device, &attrs, &fmtCfg, &dataFormat);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    status = AcxDataFormatListAddDataFormat(FormatList, dataFormat);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    if (MakeDefault) {
        status = AcxDataFormatListAssignDefaultDataFormat(FormatList, dataFormat);
        if (!NT_SUCCESS(status)) {
            return status;
        }
    }

    return STATUS_SUCCESS;
}

_IRQL_requires_max_(PASSIVE_LEVEL)
NTSTATUS
RdxVirtMicCreateCaptureCircuit(
    _In_  WDFDEVICE   Device,
    _Out_ ACXCIRCUIT *OutCircuit,
    _Out_ ACXJACK    *OutJack,
    _Out_ ACXMUTE    *OutMute,
    _Out_ ACXVOLUME  *OutVolume
)
{
    NTSTATUS               status;
    PACXCIRCUIT_INIT       circuitInit = NULL;
    WDF_OBJECT_ATTRIBUTES  attrs;
    ACXCIRCUIT             circuit = NULL;
    ACXELEMENT             elements[2];
    ACXMUTE                muteElem = NULL;
    ACXVOLUME              volElem = NULL;
    ACXPIN                 pins[2];
    ACXPIN                 hostPin = NULL;
    ACXPIN                 bridgePin = NULL;
    ACXJACK                jack = NULL;
    ACXDATAFORMATLIST      formatList = NULL;
    ACX_MUTE_CALLBACKS     muteCallbacks;
    ACX_MUTE_CONFIG        muteCfg;
    ACX_VOLUME_CALLBACKS   volCallbacks;
    ACX_VOLUME_CONFIG      volCfg;
    ACX_PIN_CONFIG         hostPinCfg;
    ACX_PIN_CONFIG         bridgePinCfg;
    ACX_JACK_CALLBACKS     jackCallbacks;
    ACX_JACK_CONFIG        jackCfg;
    ACX_CONNECTION         connections[3];
    GUID                   categories[4];
    GUID                   pcmSubformat;
    GUID                   floatSubformat;
    PRDX_AUDIO_OBJ_CONTEXT objCtx;

    DECLARE_CONST_UNICODE_STRING(circuitName, RDX_VIRTMIC_ENDPOINT_NAME_W);

    *OutCircuit = NULL;
    *OutJack = NULL;
    *OutMute = NULL;
    *OutVolume = NULL;

    circuitInit = AcxCircuitInitAllocate(Device);
    if (circuitInit == NULL) {
        return STATUS_INSUFFICIENT_RESOURCES;
    }

    AcxCircuitInitSetCircuitType(circuitInit, AcxCircuitTypeCapture);
    AcxCircuitInitSetComponentId(circuitInit, &GUID_RDX_VIRTMIC_CAPTURE_COMPONENT_ID);

    status = AcxCircuitInitAssignName(circuitInit, &circuitName);
    if (!NT_SUCCESS(status)) {
        goto fail_init;
    }

    categories[0] = KSCATEGORY_AUDIO;
    categories[1] = KSCATEGORY_CAPTURE;
    categories[2] = KSCATEGORY_REALTIME;
    categories[3] = KSCATEGORY_TOPOLOGY;
    status = AcxCircuitInitAssignCategories(circuitInit, categories, ARRAYSIZE(categories));
    if (!NT_SUCCESS(status)) {
        goto fail_init;
    }

    status = AcxCircuitInitAssignAcxCreateStreamCallback(
        circuitInit,
        RdxVirtMicEvtCircuitCreateStream
    );
    if (!NT_SUCCESS(status)) {
        goto fail_init;
    }

    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attrs, RDX_AUDIO_OBJ_CONTEXT);
    attrs.ParentObject = Device;
    status = AcxCircuitCreate(Device, &attrs, &circuitInit, &circuit);
    if (!NT_SUCCESS(status)) {
        goto fail_init;
    }
    circuitInit = NULL;

    objCtx = RdxGetAudioObjContext(circuit);
    objCtx->ParentFdo = Device;

    /* Create ACXMUTE element. */
    ACX_MUTE_CALLBACKS_INIT(&muteCallbacks);
    muteCallbacks.EvtAcxMuteAssignState = RdxVirtMicEvtMuteAssignState;
    muteCallbacks.EvtAcxMuteRetrieveState = RdxVirtMicEvtMuteRetrieveState;

    ACX_MUTE_CONFIG_INIT(&muteCfg);
    muteCfg.ChannelsCount = 2u;
    muteCfg.Name = &KSAUDFNAME_MIC_MUTE;
    muteCfg.Callbacks = &muteCallbacks;

    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attrs, RDX_AUDIO_OBJ_CONTEXT);
    attrs.ParentObject = circuit;
    status = AcxMuteCreate(circuit, &attrs, &muteCfg, &muteElem);
    if (!NT_SUCCESS(status)) {
        goto fail_circuit;
    }
    RdxGetAudioObjContext(muteElem)->ParentFdo = Device;

    /* Create ACXVOLUME element. */
    ACX_VOLUME_CALLBACKS_INIT(&volCallbacks);
    volCallbacks.EvtAcxVolumeAssignLevel = RdxVirtMicEvtVolumeAssignLevel;
    volCallbacks.EvtAcxVolumeRetrieveLevel = RdxVirtMicEvtVolumeRetrieveLevel;

    ACX_VOLUME_CONFIG_INIT(&volCfg);
    volCfg.ChannelsCount = 2u;
    volCfg.Minimum = RDX_VIRTMIC_VOL_MIN_DB_Q16;
    volCfg.Maximum = RDX_VIRTMIC_VOL_MAX_DB_Q16;
    volCfg.SteppingDelta = RDX_VIRTMIC_VOL_STEP_DB_Q16;
    volCfg.Name = &KSAUDFNAME_MIC_VOLUME;
    volCfg.Callbacks = &volCallbacks;

    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attrs, RDX_AUDIO_OBJ_CONTEXT);
    attrs.ParentObject = circuit;
    status = AcxVolumeCreate(circuit, &attrs, &volCfg, &volElem);
    if (!NT_SUCCESS(status)) {
        goto fail_circuit;
    }
    RdxGetAudioObjContext(volElem)->ParentFdo = Device;

    elements[0] = (ACXELEMENT)muteElem;
    elements[1] = (ACXELEMENT)volElem;
    status = AcxCircuitAddElements(circuit, elements, ARRAYSIZE(elements));
    if (!NT_SUCCESS(status)) {
        goto fail_circuit;
    }

    /* Pin 0: Host WaveRT capture streaming pin. */
    ACX_PIN_CONFIG_INIT(&hostPinCfg);
    hostPinCfg.Type = AcxPinTypeSource;
    hostPinCfg.Communication = AcxPinCommunicationSink;
    hostPinCfg.Qualifier = AcxPinQualifierNone;
    hostPinCfg.Category = &KSCATEGORY_AUDIO;
    hostPinCfg.MaxStreams = 1u;

    WDF_OBJECT_ATTRIBUTES_INIT(&attrs);
    attrs.ParentObject = circuit;
    status = AcxPinCreate(circuit, &attrs, &hostPinCfg, &hostPin);
    if (!NT_SUCCESS(status)) {
        goto fail_circuit;
    }

    formatList = AcxPinGetRawDataFormatList(hostPin);
    if (formatList == NULL) {
        status = STATUS_INSUFFICIENT_RESOURCES;
        goto fail_circuit;
    }

    pcmSubformat = KSDATAFORMAT_SUBTYPE_PCM;
    floatSubformat = KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;

    /* 48 kHz mono 16-bit PCM (default format). */
    status = RdxVirtMicAddPinFormat(
        Device, formatList, 1u, 16u, KSAUDIO_SPEAKER_MONO, &pcmSubformat, TRUE
    );
    if (!NT_SUCCESS(status)) {
        goto fail_circuit;
    }

    /* 48 kHz mono 32-bit IEEE Float. */
    status = RdxVirtMicAddPinFormat(
        Device, formatList, 1u, 32u, KSAUDIO_SPEAKER_MONO, &floatSubformat, FALSE
    );
    if (!NT_SUCCESS(status)) {
        goto fail_circuit;
    }

    /* 48 kHz 2ch dual-mono 16-bit PCM (Windows Audio Engine compatibility). */
    status = RdxVirtMicAddPinFormat(
        Device, formatList, 2u, 16u, KSAUDIO_SPEAKER_STEREO, &pcmSubformat, FALSE
    );
    if (!NT_SUCCESS(status)) {
        goto fail_circuit;
    }

    /* 48 kHz 2ch dual-mono 32-bit IEEE Float (Windows Audio Engine compatibility). */
    status = RdxVirtMicAddPinFormat(
        Device, formatList, 2u, 32u, KSAUDIO_SPEAKER_STEREO, &floatSubformat, FALSE
    );
    if (!NT_SUCCESS(status)) {
        goto fail_circuit;
    }

    /* Pin 1: Microphone bridge pin with dynamic ACXJACK presence detection. */
    ACX_PIN_CONFIG_INIT(&bridgePinCfg);
    bridgePinCfg.Type = AcxPinTypeSink;
    bridgePinCfg.Communication = AcxPinCommunicationNone;
    bridgePinCfg.Qualifier = AcxPinQualifierNone;
    bridgePinCfg.Category = &KSNODETYPE_MICROPHONE;

    WDF_OBJECT_ATTRIBUTES_INIT(&attrs);
    attrs.ParentObject = circuit;
    status = AcxPinCreate(circuit, &attrs, &bridgePinCfg, &bridgePin);
    if (!NT_SUCCESS(status)) {
        goto fail_circuit;
    }

    ACX_JACK_CALLBACKS_INIT(&jackCallbacks);
    jackCallbacks.EvtAcxJackRetrievePresenceState = RdxVirtMicEvtJackRetrievePresenceState;

    ACX_JACK_CONFIG_INIT(&jackCfg);
    jackCfg.Flags = AcxJackConfigJackDetection;
    jackCfg.Callbacks = &jackCallbacks;
    jackCfg.Description.ChannelMapping = 0u;
    jackCfg.Description.Color = 0x00000000u;
    jackCfg.Description.ConnectionType = (ACX_JACK_CONNECTION_TYPE)eConnTypeOtherDigital;
    jackCfg.Description.GeoLocation = (ACX_JACK_GEO_LOCATION)eGeoLocNotApplicable;
    jackCfg.Description.GenLocation = (ACX_JACK_GEN_LOCATION)eGenLocSeparate;
    jackCfg.Description.PortConnection = (ACX_JACK_PORT_CONNECTION)ePortConnJack;

    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attrs, RDX_AUDIO_OBJ_CONTEXT);
    attrs.ParentObject = bridgePin;
    status = AcxJackCreate(bridgePin, &attrs, &jackCfg, &jack);
    if (!NT_SUCCESS(status)) {
        goto fail_circuit;
    }
    RdxGetAudioObjContext(jack)->ParentFdo = Device;

    status = AcxPinAddJacks(bridgePin, &jack, 1u);
    if (!NT_SUCCESS(status)) {
        goto fail_circuit;
    }

    pins[0] = hostPin;
    pins[1] = bridgePin;
    status = AcxCircuitAddPins(circuit, pins, ARRAYSIZE(pins));
    if (!NT_SUCCESS(status)) {
        goto fail_circuit;
    }

    /* Explicit topology: Circuit(Bridge Sink) -> Mute -> Volume -> Circuit(Host Source). */
    ACX_CONNECTION_INIT(&connections[0], circuit, elements[0]);
    ACX_CONNECTION_INIT(&connections[1], elements[0], elements[1]);
    ACX_CONNECTION_INIT(&connections[2], elements[1], circuit);
    status = AcxCircuitAddConnections(circuit, connections, ARRAYSIZE(connections));
    if (!NT_SUCCESS(status)) {
        goto fail_circuit;
    }

    *OutCircuit = circuit;
    *OutJack = jack;
    *OutMute = muteElem;
    *OutVolume = volElem;
    return STATUS_SUCCESS;

fail_circuit:
    if (circuit != NULL) {
        WdfObjectDelete(circuit);
    }
    return status;

fail_init:
    if (circuitInit != NULL) {
        AcxCircuitInitFree(circuitInit);
    }
    return status;
}
