# Windows 11 Virtual Microphone Driver (`rdx_virtmic.sys`) — Build, Signing & Verification

This guide covers building, signing, installing, and verifying RDX's first-party Windows 11 ACX/KMDF virtual microphone driver (`native/windows/virtmic/`).

> **Current status:** Windows host microphone forwarding is disabled for now across the Windows host, CLI, doctor, TUI, and desktop GUI (`host_mic::IS_SUPPORTED` is macOS and Linux only) while Windows driver signing is deferred. Windows viewer WASAPI microphone capture remains enabled for macOS and Linux hosts, and `native/windows/virtmic/` + `crates/rdx-win-desktop/src/virtual_mic*` remain in-tree for future re-enablement.
>
> **Verification status:** Only the portable ring buffer and frozen IOCTL ABI (`native/windows/virtmic/tests/test_ringbuf.c`), C++17 header compilation, and `.vcxproj` XML validation have been run on macOS. Full WDK compilation (`StampInf` on `rdx_virtmic.inx`), `infverif /u` and `/w`, `Assert-NoBuildPath` on built PE binaries, Attestation Signing, and real Windows 11 24H2 HVCI/Secure Boot execution must run on a Windows machine with the WDK installed.

## 1. Why Kernel Attestation Signing Is Required

Windows 11 has no public user-mode API to register a system-wide virtual microphone capture endpoint (`IMMDevice`, `eCapture`). `AudioEndpointBuilder` and `audiodg.exe` enumerate capture endpoints only from kernel streaming drivers (ACX or legacy PortCls).

- **Secure Boot & HVCI:** Windows 11 with Secure Boot enabled blocks self-signed and publisher-only kernel drivers. A `.sys` driver must carry a **Microsoft Windows Hardware Compatibility Publisher** signature (produced by Microsoft Attestation Signing or full WHQL).
- **Why Azure Artifact Signing cannot sign `rdx_virtmic.sys`:** RDX's user-mode release script (`scripts/windows/build_release.ps1`) uses **Azure Artifact Signing** (`TRUSTEDSIGNING`), which is valid for user-mode `.exe`/`.dll` binaries only. Azure Artifact Signing cannot register an organization on the Microsoft Partner Center Hardware Dashboard and cannot issue kernel-mode Secure Boot signatures.
- **Decoupled release cadence:** The driver's user/kernel interface is frozen in `native/windows/virtmic/public_ioctl.h` (`RDX_VIRTMIC_ABI_VERSION = 1`). Sign and pin `rdx_virtmic.sys` + `rdx_virtmic.cat` + `rdx_virtmic.inf` independently so routine `rdx-host.exe` releases keep using Azure Artifact Signing with no Partner Center round-trips.

## 2. One-Time Prerequisites (Owner Onboarding)

Start these early — EV validation and Partner Center onboarding can take **1–3 weeks**:

1. **Organization EV Code Signing Certificate** issued on a hardware token or HSM (for example, DigiCert, Sectigo, or GlobalSign). Never commit certificate files, private keys, PINs, or thumbprints to git.
2. **Microsoft Partner Center — Windows Hardware Developer Program** account registered to the same legal organization, with the EV certificate uploaded and verified in Partner Center.
3. **Windows 11 build workstation** with:
   - Visual Studio 2022 (Desktop development with C++, Spectre-mitigated libraries for x64 and ARM64)
   - Windows 11 SDK and matching Windows Driver Kit (WDK 10.0.22621+ or 10.0.26100+) with WDK Visual Studio integration

## 3. Production Build & Attestation Signing Workflow

### Step 1: Build the HVCI-hardened driver and validate the INF

Run on Windows from the repository root:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass `
  -File scripts\windows\build_virtmic_driver.ps1 `
  -Configuration Release -Platform x64
```

Pass `-Platform ARM64` or `-Platform All` to build ARM64 as well. The script compiles `native\windows\virtmic\rdx_virtmic.vcxproj` (`/W4 /WX`, `POOL_NX_OPTIN=1`, `/guard:cf`, `/Qspectre`, `/INTEGRITYCHECK`, `/Brepro`, `/d1trimfile:`, `/PDBALTPATH:%_PDB%`, `/CETCOMPAT` on x64, linking `wdmsec.lib` and `ksguid.lib`), stamps `rdx_virtmic.inx` into an architecture-specific `rdx_virtmic.inf` via WDK `StampInf`, stages `rdx_virtmic.sys`, `rdx_virtmic.inf`, and `rdx_virtmic.pdb` under `target\windows\virtmic\stage\<Platform>\Release\`, verifies zero leaked build paths (`Assert-NoBuildPath`), validates the INF with `infverif.exe /u` and `/w`, checks PE hardening headers (`dumpbin`), and leaves the binary unsigned (never silently falling back to test-signing).

### Step 2: Pack and EV-sign the Partner Center `.cab`

Insert/unlock your EV hardware token (or configure your HSM CSP) and pass the EV certificate thumbprint or subject as a parameter (never hardcode it in scripts):

```powershell
powershell -NoProfile -ExecutionPolicy Bypass `
  -File scripts\windows\pack_virtmic_cab.ps1 `
  -DriverDir target\windows\virtmic\stage\x64\Release `
  -OutCab target\windows\virtmic\rdx_virtmic_x64.cab `
  -Architecture x64 `
  -CertThumbprint <40-HEX-EV-CERT-THUMBPRINT>
```

For HSM/hardware token providers that require explicit CSP, key container, or `.cer` file paths, pass `-CspName "<CSP>" -KeyContainer "<CONTAINER>"` (and optionally `-CertFile "<CERT.CER>"` instead of `-CertThumbprint`). Use `-UnsignedDryRun` to inspect the generated `.cab` structure before obtaining an EV certificate.

### Step 3: Submit for Microsoft Attestation Signing

1. Sign in to **Microsoft Partner Center -> Hardware -> Drivers -> Create new hardware submission**.
2. Upload `rdx_virtmic_x64.cab` (the `.ddf` places `.inf`, `.sys`, and `.pdb` inside an `rdx_virtmic_x64\` subfolder as Partner Center requires).
3. Select the target **Windows 11 Client (x64)** versions (repeat with a separate ARM64 `.cab` if shipping ARM64).
4. Submit for **Attestation Signing** (no HLK test log package is required for standalone installer distribution; HLK/WHQL is only needed for Windows Update distribution or Windows Server).
5. When Microsoft marks the submission complete, download the signed package ZIP and extract the Microsoft-signed `rdx_virtmic.sys`, `rdx_virtmic.cat`, and `rdx_virtmic.inf`.

### Step 4: Verify the Microsoft kernel signature

```powershell
signtool verify /kp /v rdx_virtmic.sys rdx_virtmic.cat
Get-AuthenticodeSignature rdx_virtmic.sys | Format-List Status, SignerCertificate, TimeStamperCertificate
```

Confirm `SignerCertificate` chains to **Microsoft Windows Hardware Compatibility Publisher** and `Status` is `Valid`.

## 4. Local Development Only: Test Signing Mode

Use a dedicated test PC (never a production machine or end-user installation) to iterate on driver changes before Partner Center submission:

1. Create a local development test certificate (Admin PowerShell) and trust it on the test machine only:
   ```powershell
   $cert = New-SelfSignedCertificate -Type CodeSigningCert -Subject "CN=RDX Local VirtMic Dev" -CertStoreLocation Cert:\LocalMachine\My
   $cer = Join-Path $env:TEMP 'rdx-virtmic-dev.cer'
   Export-Certificate -Cert $cert -FilePath $cer | Out-Null
   Import-Certificate -FilePath $cer -CertStoreLocation Cert:\LocalMachine\Root | Out-Null
   Import-Certificate -FilePath $cer -CertStoreLocation Cert:\LocalMachine\TrustedPublisher | Out-Null
   $cert.Thumbprint
   ```
2. Build and explicitly test-sign:
   ```powershell
   powershell -NoProfile -ExecutionPolicy Bypass `
     -File scripts\windows\build_virtmic_driver.ps1 `
     -Configuration Debug -Platform x64 `
     -TestSign -UseMachineStore -TestCertThumbprint <40-HEX-THUMBPRINT>
   ```
3. Enable Windows Test Signing Mode on the test PC (Secure Boot must be disabled in firmware while Test Signing Mode is active) and reboot:
   ```powershell
   bcdedit /set testsigning on
   ```
4. Turn Test Signing Mode back off and remove the test certificate when finished:
   ```powershell
   bcdedit /set testsigning off
   ```

## 5. Installing & Uninstalling (`pnputil` + `ROOT\RDXVirtualMic` Devnode)

Because a virtual microphone has no physical bus hardware, installation has two steps (both require elevation):

1. **Stage the driver package into the Windows Driver Store:**
   ```powershell
   pnputil /add-driver rdx_virtmic.inf /install
   ```
2. **Create the root-enumerated devnode with the unique Hardware ID `ROOT\RDXVirtualMic`** (required by Windows 11 24H2+ OS-upgrade audio endpoint migration rules):
   - During development/manual testing with WDK `devcon.exe`:
     ```powershell
     devcon install rdx_virtmic.inf ROOT\RDXVirtualMic
     ```
   - From the RDX installer / `rdx host mic install` (Wave 2): use `SetupDiCreateDeviceInfoW` + `SetupDiSetDeviceRegistryPropertyW(SPDRP_HARDWAREID, L"ROOT\\RDXVirtualMic\0\0")` + `UpdateDriverForPlugAndPlayDevicesW` (loading `newdev.dll` / `setupapi.dll` dynamically from System32).

### Clean Uninstall

1. Remove the `ROOT\RDXVirtualMic` device instance:
   ```powershell
   $inst = (pnputil /enum-devices /connected /class MEDIA | Select-String -Context 0,3 'ROOT\\RDXVirtualMic')
   # Remove directly using the exact instance ID printed above (never guess an instance ID):
   pnputil /remove-device "<INSTANCE-ID-FROM-ABOVE>"
   ```
2. Remove the driver package from the Driver Store (find the `oemXX.inf` published name via `pnputil /enum-drivers`):
   ```powershell
   pnputil /delete-driver oemXX.inf /uninstall /force
   ```

## 6. Windows 11 24H2 HVCI & Secure Boot Verification Checklist

Run these checks on a real Windows 11 24H2 machine with **Secure Boot ON** and **Memory Integrity (HVCI) ON** (using the Microsoft-attested package, not Test Signing Mode):

1. **Confirm HVCI & Secure Boot are active:**
   ```powershell
   Confirm-SecureBootUEFI
   (Get-CimInstance -Namespace root\Microsoft\Windows\DeviceGuard -ClassName Win32_DeviceGuard).SecurityServicesRunning
   # SecurityServicesRunning must include 2 (HVCI / Hypervisor-enforced Code Integrity)
   ```
2. **Confirm clean load under Driver Verifier (on a test machine):**
   ```powershell
   verifier /standard /driver rdx_virtmic.sys
   # Reboot, exercise IOCTLs + audio capture + surprise stop, then turn verifier off:
   verifier /reset
   ```
3. **Confirm device & jack lifecycle:**
   - Immediately after install (with no `rdx-host.exe` open), `RDX Microphone` advertises jack presence detection (`AcxJackConfigJackDetection`), reports `IsConnected = FALSE` (unplugged), and does **not** hijack the user's default microphone (Windows 11 ignores legacy `SetupPreferredAudioDevices` and relies on initial unplugged jack state).
   - Open `GUID_DEVINTERFACE_RDX_VIRTMIC_CONTROL` (`{21A9F9FF-79DC-4815-A6FA-AA8B26437207}`), send `IOCTL_RDX_VIRTMIC_GET_INFO` (expect `abi_version == 1`, `sample_rate == 48000`, `channels == 1`), then `IOCTL_RDX_VIRTMIC_SET_STATE(armed=1, jack_connected=1)`. Confirm `RDX Microphone` transitions to active and delivers PCM written via `IOCTL_RDX_VIRTMIC_WRITE_PCM`.
   - Terminate the feeder process abruptly (`TerminateProcess` / `taskkill /F /PID <pid>`). Confirm `EvtFileCleanup` immediately zeroes the ring buffer, disconnects the jack, and Windows Audio reverts recording to the user's physical microphone.
4. **Confirm control-interface access isolation:**
   - While one feeder holds `GUID_DEVINTERFACE_RDX_VIRTMIC_CONTROL`, a second `CreateFileW` returns `ERROR_ACCESS_DENIED` (`WdfDeviceInitSetExclusive(TRUE)`).
   - A Low-Integrity or AppContainer process attempting to open the control interface (even for `GENERIC_READ`) is refused with `ERROR_ACCESS_DENIED` (`D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU)` plus `EvtFileCreate` verifying `TokenIntegrityLevel >= SECURITY_MANDATORY_MEDIUM_RID`).
