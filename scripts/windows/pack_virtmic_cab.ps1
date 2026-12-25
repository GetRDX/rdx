<#
.SYNOPSIS
Packages rdx_virtmic.sys, rdx_virtmic.inf and rdx_virtmic.pdb into an EV-signed .cab
for Microsoft Partner Center Hardware Dashboard Attestation Signing.

.DESCRIPTION
Generates a makecab.exe Directive Definition File (.ddf) placing the driver files inside
an architecture subfolder (required by Partner Center; files at the root of the cabinet
are rejected), verifies zero leaked build paths (Assert-NoBuildPath), checks that
rdx_virtmic.inf is stamped for the target architecture, validates it with infverif.exe
/u and /w, verifies rdx_virtmic.sys is not test-signed, builds the .cab, and signs it
with the owner's Extended Validation (EV) code signing certificate (passed as parameter;
never hardcoded).

Azure Artifact Signing cannot register Partner Center Hardware Dashboard or sign kernel
drivers for Windows 11 Secure Boot. See docs\windows-virtmic-signing.md.

.EXAMPLE
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\windows\pack_virtmic_cab.ps1 -DriverDir target\windows\virtmic\stage\x64\Release -OutCab target\windows\virtmic\rdx_virtmic_x64.cab -Architecture x64 -CertThumbprint <40-HEX-EV-THUMBPRINT>

.EXAMPLE
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\windows\pack_virtmic_cab.ps1 -DriverDir target\windows\virtmic\stage\x64\Release -OutCab target\windows\virtmic\rdx_virtmic_x64.cab -Architecture x64 -CertSubject "Example Publisher" -CspName "eToken Base Cryptographic Provider" -KeyContainer "<KEY-CONTAINER>"
#>
param(
    [Parameter(Mandatory)]
    [string]$DriverDir,
    [Parameter(Mandatory)]
    [string]$OutCab,
    [ValidateSet('x64', 'ARM64')]
    [string]$Architecture = 'x64',
    [string]$Source = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path,
    [string]$CertThumbprint = '',
    [string]$CertSubject = '',
    [string]$CertFile = '',
    [string]$CertStore = 'My',
    [switch]$UseMachineStore,
    [string]$CspName = '',
    [string]$KeyContainer = '',
    [string]$TimestampUrl = 'http://timestamp.digicert.com',
    [string]$WdkRoot = '',
    [switch]$UnsignedDryRun
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

. (Join-Path $PSScriptRoot 'dev_common.ps1')

function Invoke-Checked([string]$Label, [scriptblock]$Action) {
    Write-Host "==> $Label"
    & $Action | Out-Host
    if ($LASTEXITCODE -ne 0) {
        throw "$Label failed with exit code $LASTEXITCODE."
    }
}

function Assert-StampedInfArchitecture([string]$InfFile, [string]$PlatformName) {
    $infText = [System.IO.File]::ReadAllText($InfFile)
    if ($infText -match '\$ARCH\$|\$KMDFVERSION\$') {
        throw "Unexpanded StampInf placeholder remains in $InfFile."
    }

    $expectedDecor = if ($PlatformName -eq 'ARM64') { 'NTarm64.10.0...22000' } else { 'NTamd64.10.0...22000' }
    $forbiddenDecor = if ($PlatformName -eq 'ARM64') { 'NTamd64.10.0...22000' } else { 'NTarm64.10.0...22000' }

    if ($infText.IndexOf($expectedDecor, [StringComparison]::OrdinalIgnoreCase) -lt 0) {
        throw "INF $InfFile does not advertise expected architecture $expectedDecor."
    }
    if ($infText.IndexOf($forbiddenDecor, [StringComparison]::OrdinalIgnoreCase) -ge 0) {
        throw "INF $InfFile advertises mismatched architecture $forbiddenDecor for a single-architecture $PlatformName cabinet."
    }
}

function Resolve-WdkRoot([string]$ExplicitRoot) {
    if ($ExplicitRoot) {
        if (-not (Test-Path -LiteralPath $ExplicitRoot)) {
            throw "-WdkRoot not found: $ExplicitRoot"
        }
        return (Resolve-Path -LiteralPath $ExplicitRoot).Path
    }
    $candidates = @()
    if ($env:WindowsSdkDir) { $candidates += $env:WindowsSdkDir }
    if (${env:ProgramFiles(x86)}) { $candidates += (Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10') }
    if ($env:ProgramFiles) { $candidates += (Join-Path $env:ProgramFiles 'Windows Kits\10') }
    foreach ($root in $candidates) {
        if ($root -and (Test-Path -LiteralPath $root)) {
            return (Resolve-Path -LiteralPath $root).Path
        }
    }
    return $null
}

function Find-WdkTool([string]$KitRoot, [string]$ToolName, [string[]]$SubRoots) {
    if ($KitRoot) {
        foreach ($sub in $SubRoots) {
            $base = Join-Path $KitRoot $sub
            if (-not (Test-Path -LiteralPath $base)) { continue }
            $versionDirs = @(Get-ChildItem -LiteralPath $base -Directory -ErrorAction SilentlyContinue |
                Where-Object { $_.Name -match '^\d+\.\d+\.\d+\.\d+$' } |
                Sort-Object { [version]$_.Name } -Descending)
            foreach ($ver in $versionDirs) {
                foreach ($arch in @('x64', 'x86', 'arm64')) {
                    $candidate = Join-Path $ver.FullName (Join-Path $arch $ToolName)
                    if (Test-Path -LiteralPath $candidate) { return $candidate }
                }
            }
            foreach ($arch in @('x64', 'x86', 'arm64')) {
                $candidate = Join-Path $base (Join-Path $arch $ToolName)
                if (Test-Path -LiteralPath $candidate) { return $candidate }
            }
        }
    }
    $onPath = Get-Command $ToolName -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($onPath) { return $onPath.Source }
    return $null
}

# Validate signing options upfront (fail-closed: never silently produce an unsigned CAB).
if ($UnsignedDryRun) {
    Write-Warning '-UnsignedDryRun set: creating an UNSIGNED .cab for inspection only. Partner Center will reject an unsigned .cab.'
} else {
    $selectorCount = ([int][bool]$CertThumbprint) + ([int][bool]$CertSubject) + ([int][bool]$CertFile)
    if ($selectorCount -ne 1) {
        throw 'Provide exactly one of -CertThumbprint, -CertSubject, or -CertFile for EV signing (or pass -UnsignedDryRun for an unsigned dry run).'
    }
    if ($CertThumbprint -and ($CertThumbprint -notmatch '^[0-9A-Fa-f]{40}$')) {
        throw '-CertThumbprint must be a 40-character hexadecimal SHA-1 thumbprint.'
    }
    if ($CertFile -and -not (Test-Path -LiteralPath $CertFile)) {
        throw "-CertFile not found: $CertFile"
    }
    if (([bool]$CspName) -ne ([bool]$KeyContainer)) {
        throw '-CspName and -KeyContainer must be provided together when signing with an HSM or hardware token.'
    }
    $tsUri = $null
    if (-not [Uri]::TryCreate($TimestampUrl, [UriKind]::Absolute, [ref]$tsUri) -or
        ($tsUri.Scheme -ne 'http' -and $tsUri.Scheme -ne 'https')) {
        throw "-TimestampUrl must be an absolute http or https URL: $TimestampUrl"
    }
}

$DriverDir = (Resolve-Path -LiteralPath $DriverDir).Path
$OutCab = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutCab)
if (-not $OutCab.EndsWith('.cab', [StringComparison]::OrdinalIgnoreCase)) {
    throw "-OutCab must end with .cab: $OutCab"
}

$sysPath = Join-Path $DriverDir 'rdx_virtmic.sys'
$infPath = Join-Path $DriverDir 'rdx_virtmic.inf'
$pdbPath = Join-Path $DriverDir 'rdx_virtmic.pdb'

foreach ($required in @($sysPath, $infPath, $pdbPath)) {
    if (-not (Test-Path -LiteralPath $required)) {
        throw "Required driver file missing in ${DriverDir}: $(Split-Path -Leaf $required)"
    }
}

# Refuse to submit a locally test-signed or invalidly signed .sys to Partner Center.
$sysSig = Get-AuthenticodeSignature -LiteralPath $sysPath
if ($sysSig.Status -ne 'NotSigned' -and $sysSig.Status -ne 'Valid') {
    throw "rdx_virtmic.sys has an invalid or untrusted signature ($($sysSig.Status)). Rebuild without -TestSign before packing for Partner Center."
}
if ($sysSig.Status -eq 'Valid' -and $sysSig.SignerCertificate -and
    ($sysSig.SignerCertificate.Subject -eq $sysSig.SignerCertificate.Issuer)) {
    throw 'rdx_virtmic.sys is self-signed (test certificate). Rebuild without -TestSign before packing for Partner Center.'
}

# Confirm no local build paths leaked into the shipping driver binary or INF.
Assert-NoBuildPath @($sysPath, $infPath) $Source
Assert-StampedInfArchitecture $infPath $Architecture

$kitRoot = Resolve-WdkRoot $WdkRoot
$infVerif = Find-WdkTool $kitRoot 'infverif.exe' @('Tools', 'bin')
if (-not $infVerif) {
    throw 'infverif.exe not found. Install the Windows 11 WDK or pass -WdkRoot so the INF is verified before packing.'
}

Invoke-Checked 'Verifying Universal INF with InfVerif /u before packing' {
    & $infVerif /u $infPath
}
Invoke-Checked 'Verifying Windows Driver Isolation INF with InfVerif /w before packing' {
    & $infVerif /w $infPath
}

$makecab = (Get-Command makecab.exe -ErrorAction SilentlyContinue | Select-Object -First 1)
if (-not $makecab) {
    throw 'makecab.exe not found on PATH.'
}

$signtool = $null
if (-not $UnsignedDryRun) {
    $signtool = Find-WdkTool $kitRoot 'signtool.exe' @('bin', 'Tools')
    if (-not $signtool) {
        throw 'signtool.exe not found. Install the Windows SDK/WDK or pass -WdkRoot.'
    }
}

$outParent = Split-Path -Parent $OutCab
if ($outParent -and -not (Test-Path -LiteralPath $outParent)) {
    New-Item -ItemType Directory -Path $outParent -Force | Out-Null
}
if (Test-Path -LiteralPath $OutCab) {
    Remove-Item -LiteralPath $OutCab -Force
}

$workDir = Join-Path ([System.IO.Path]::GetTempPath()) ("rdx-virtmic-cab-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $workDir -Force | Out-Null

try {
    $cabFileName = Split-Path -Leaf $OutCab
    $tempCabName = 'out.cab'
    $cabSubdir = "rdx_virtmic_$($Architecture.ToLowerInvariant())"
    $ddfName = 'rdx_virtmic.ddf'
    $ddfPath = Join-Path $workDir $ddfName
    $diskDir = Join-Path $workDir 'disk1'

    # Partner Center requires driver files inside a subfolder (not flat at the CAB root).
    # Use space-free relative DiskDirectory1 and CabinetNameTemplate under Push-Location $workDir
    # so makecab succeeds even when $env:TEMP or $OutCab contains spaces, then rename on Move-Item.
    $ddfLines = @(
        '.OPTION EXPLICIT'
        ".Set CabinetNameTemplate=$tempCabName"
        '.Set DiskDirectory1=disk1'
        '.Set CompressionType=LZX'
        '.Set CompressionMemory=21'
        '.Set MaxDiskSize=0'
        '.Set Cabinet=on'
        '.Set Compress=on'
        ".Set DestinationDir=$cabSubdir"
        "`"$infPath`""
        "`"$sysPath`""
        "`"$pdbPath`""
    )
    [System.IO.File]::WriteAllLines($ddfPath, $ddfLines, (New-Object System.Text.UTF8Encoding($false)))

    Push-Location $workDir
    try {
        Invoke-Checked "Building Attestation Signing cabinet ($cabFileName)" {
            & $makecab.Source /F $ddfName
        }
    } finally {
        Pop-Location
    }

    $builtCab = Join-Path $diskDir $tempCabName
    if (-not (Test-Path -LiteralPath $builtCab)) {
        throw "makecab.exe did not produce expected cabinet: $builtCab"
    }

    Move-Item -LiteralPath $builtCab -Destination $OutCab -Force
} finally {
    Remove-Item -LiteralPath $workDir -Recurse -Force -ErrorAction SilentlyContinue
}

if (-not $UnsignedDryRun) {
    $signArgs = @('sign', '/v', '/fd', 'sha256', '/tr', $TimestampUrl, '/td', 'sha256')
    if ($CertFile) {
        $signArgs += @('/f', $CertFile)
    } else {
        $signArgs += @('/s', $CertStore)
        if ($UseMachineStore) { $signArgs += '/sm' }
        if ($CertThumbprint) { $signArgs += @('/sha1', $CertThumbprint) }
        if ($CertSubject) { $signArgs += @('/n', $CertSubject) }
    }
    if ($CspName) { $signArgs += @('/csp', $CspName, '/k', $KeyContainer) }

    Invoke-Checked "Signing cabinet with EV certificate ($cabFileName)" {
        & $signtool @signArgs $OutCab
    }

    Invoke-Checked 'Verifying cabinet signature and RFC 3161 timestamp' {
        & $signtool verify /pa /v $OutCab
    }
}

$cabSha = (Get-FileHash -LiteralPath $OutCab -Algorithm SHA256).Hash.ToLowerInvariant()
Write-Host ""
Write-Host "Cabinet ready: $OutCab"
Write-Host "  Architecture: $Architecture"
Write-Host "  SHA-256:      $cabSha"
Write-Host ""
Write-Host "Next steps (Microsoft Partner Center Hardware Dashboard):"
Write-Host "  1. Open Partner Center -> Hardware -> Drivers -> Create new hardware submission."
Write-Host "  2. Upload $OutCab and select target Windows 11 ($Architecture) client versions for Attestation Signing."
Write-Host "  3. Once Microsoft finishes signing, download the signed ZIP from the submission page."
Write-Host "  4. Extract the Microsoft-signed rdx_virtmic.sys, rdx_virtmic.cat, and rdx_virtmic.inf."
Write-Host "  5. Verify with: signtool verify /kp /v rdx_virtmic.sys rdx_virtmic.cat"
Write-Host "  See docs\windows-virtmic-signing.md for pnputil installation and Win11 24H2 HVCI verification."
