/*
 * DriverEntry and ACX/KMDF driver initialization for rdx_virtmic.sys.
 *
 * Opts into NonPagedPoolNx (DrvRtPoolNxOptIn) at entry for Windows 11 HVCI /
 * Memory Integrity compliance.
 */

#include <initguid.h>
#include "driver.h"

#ifdef ALLOC_PRAGMA
#pragma alloc_text(INIT, DriverEntry)
#endif

VOID
RdxVirtMicEvtDriverUnload(
    _In_ WDFDRIVER Driver
)
{
    UNREFERENCED_PARAMETER(Driver);
}

NTSTATUS
DriverEntry(
    _In_ PDRIVER_OBJECT  DriverObject,
    _In_ PUNICODE_STRING RegistryPath
)
{
    NTSTATUS          status;
    WDF_DRIVER_CONFIG wdfConfig;
    ACX_DRIVER_CONFIG acxConfig;
    WDFDRIVER         driver = NULL;

    /* Mandatory for Windows 11 HVCI / Memory Integrity compliance. */
    ExInitializeDriverRuntime(DrvRtPoolNxOptIn);

    WDF_DRIVER_CONFIG_INIT(&wdfConfig, RdxVirtMicEvtDeviceAdd);
    wdfConfig.EvtDriverUnload = RdxVirtMicEvtDriverUnload;
    wdfConfig.DriverPoolTag = RDX_VIRTMIC_POOL_TAG;

    status = WdfDriverCreate(
        DriverObject,
        RegistryPath,
        WDF_NO_OBJECT_ATTRIBUTES,
        &wdfConfig,
        &driver
    );
    if (!NT_SUCCESS(status)) {
        return status;
    }

    ACX_DRIVER_CONFIG_INIT(&acxConfig);
    status = AcxDriverInitialize(driver, &acxConfig);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    return STATUS_SUCCESS;
}
