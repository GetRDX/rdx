<#
.SYNOPSIS
Builds the first-party Windows 11 ACX/KMDF virtual microphone driver (rdx_virtmic.sys)
and verifies its Universal/DCH INF with InfVerif.

.DESCRIPTION
Locates MSBuild (via vswhere or PATH) and the Windows Driver Kit (WDK 10/11), builds
native\windows\virtmic\rdx_virtmic.vcxproj (stamping rdx_virtmic.inx via StampInf)
for x64 and/or ARM64, stages rdx_virtmic.sys, architecture-specific rdx_virtmic.inf,
and rdx_virtmic.pdb into -OutDir, verifies no local build paths leaked into shipping
binaries (Assert-NoBuildPath), validates the INF with infverif.exe /u and /w, and
verifies PE hardening flags (CFG, Force Integrity, x64 CET, zero RWX sections).

Signing policy (fail-closed):
- Release / default mode leaves rdx_virtmic.sys unsigned so it can be packed with
  scripts\windows\pack_virtmic_cab.ps1 and submitted to the Microsoft Partner Center
  Hardware Dashboard for Attestation Signing. This script NEVER silently falls back
  to test-signing.
- Local development test-signing requires passing -TestSign AND -TestCertThumbprint
  explicitly (only for development machines booted with Windows Test Signing Mode).

Nothing here installs a driver, modifies BCD/Test Signing Mode, or changes registry/system state.

.EXAMPLE
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\windows\build_virtmic_driver.ps1 -Configuration Release -Platform x64

.EXAMPLE
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\windows\build_virtmic_driver.ps1 -Configuration Debug -Platform x64 -TestSign -TestCertThumbprint <40-HEX-THUMBPRINT>
#>
param(
    [string]$Source = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path,
    [ValidateSet('Release', 'Debug')]
    [string]$Configuration = 'Release',
    [ValidateSet('x64', 'ARM64', 'All')]
    [string]$Platform = 'x64',
    [string]$OutDir = '',
    [string]$WdkRoot = '',
    [string]$MsBuildPath = '',
    [switch]$TestSign,
    [string]$TestCertThumbprint = '',
    [switch]$UseMachineStore,
    [string]$TimestampUrl = '',
    [string]$Inf2CatOsX64 = '10_NI_X64',
    [string]$Inf2CatOsArm64 = '10_NI_ARM64'
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

. (Join-Path $PSScriptRoot 'dev_common.ps1')

if (-not $OutDir) {
    $OutDir = Join-Path $Source 'target\windows\virtmic\stage'
}
$OutDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutDir)

function Invoke-Checked([string]$Label, [scriptblock]$Action) {
    Write-Host "==> $Label"
    & $Action | Out-Host
    if ($LASTEXITCODE -ne 0) {
        throw "$Label failed with exit code $LASTEXITCODE."
    }
}

function Get-VsWherePaths {
    $candidates = @()
    if (${env:ProgramFiles(x86)}) {
        $candidates += (Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe')
    }
    if ($env:ProgramFiles) {
        $candidates += (Join-Path $env:ProgramFiles 'Microsoft Visual Studio\Installer\vswhere.exe')
    }
    @($candidates | Where-Object { $_ -and (Test-Path -LiteralPath $_) })
}

function Resolve-MsBuild([string]$ExplicitPath) {
    if ($ExplicitPath) {
        if (-not (Test-Path -LiteralPath $ExplicitPath)) {
            throw "-MsBuildPath not found: $ExplicitPath"
        }
        return (Resolve-Path -LiteralPath $ExplicitPath).Path
    }

    foreach ($vswhere in (Get-VsWherePaths)) {
        $found = & $vswhere -latest -products * -requires Microsoft.Component.MSBuild -find 'MSBuild\**\Bin\MSBuild.exe' |
            Select-Object -First 1
        if ($found -and (Test-Path -LiteralPath $found)) {
            return $found
        }
    }

    $cmd = Get-Command MSBuild.exe -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($cmd) {
        return $cmd.Source
    }
    throw 'MSBuild.exe not found. Install Visual Studio 2022 Build Tools with C++ desktop workload and WDK, or pass -MsBuildPath.'
}

function Resolve-Dumpbin {
    $cmd = Get-Command dumpbin.exe -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($cmd) {
        return $cmd.Source
    }

    foreach ($vswhere in (Get-VsWherePaths)) {
        foreach ($pattern in @(
            'VC\Tools\MSVC\**\bin\Hostx64\x64\dumpbin.exe',
            'VC\Tools\MSVC\**\bin\HostARM64\arm64\dumpbin.exe',
            'VC\Tools\MSVC\**\bin\Hostx86\x86\dumpbin.exe'
        )) {
            $found = & $vswhere -latest -products * -find $pattern | Select-Object -First 1
            if ($found -and (Test-Path -LiteralPath $found)) {
                return $found
            }
        }
    }
    return $null
}

function Assert-StampedInfArchitecture([string]$InfFile, [string]$PlatformName) {
    $infText = [System.IO.File]::ReadAllText($InfFile)
    if ($infText -match '\$ARCH\$|\$KMDFVERSION\$') {
        throw "Unexpanded StampInf placeholder remains in $InfFile."
    }

    $expectedDecor = if ($PlatformName -eq 'ARM64') { 'NTarm64.10.0...22000' } else { 'NTamd64.10.0...22000' }
    $forbiddenDecor = if ($PlatformName -eq 'ARM64') { 'NTamd64.10.0...22000' } else { 'NTarm64.10.0...22000' }

    if ($infText.IndexOf($expectedDecor, [StringComparison]::OrdinalIgnoreCase) -lt 0) {
        throw "Stamped INF $InfFile does not advertise expected architecture $expectedDecor."
    }
    if ($infText.IndexOf($forbiddenDecor, [StringComparison]::OrdinalIgnoreCase) -ge 0) {
        throw "Stamped INF $InfFile advertises mismatched architecture $forbiddenDecor alongside a single-architecture $PlatformName binary."
    }
}

function Assert-PeHardening([string]$DumpbinExe, [string]$SysFile, [string]$PlatformName) {
    Write-Host "==> Checking PE hardening flags ($PlatformName)"
    $headers = (& $DumpbinExe /headers /loadconfig $SysFile) -join "`n"
    if ($LASTEXITCODE -ne 0) {
        throw "dumpbin.exe failed with exit code $LASTEXITCODE for $SysFile."
    }
    if ($headers -notmatch 'Guard\s+CF|CF\s+Instrumented') {
        throw "Control Flow Guard (/guard:cf) missing in PE headers for $SysFile."
    }
    if ($headers -notmatch 'Force\s+Integrity') {
        throw "IMAGE_DLLCHARACTERISTICS_FORCE_INTEGRITY (/INTEGRITYCHECK) missing in PE headers for $SysFile."
    }
    if ($PlatformName -eq 'x64' -and $headers -notmatch 'CET\s+compatible') {
        throw "/CETCOMPAT missing in PE headers for x64 driver $SysFile."
    }

    $sections = @($headers -split '(?m)^SECTION HEADER #')
    for ($i = 1; $i -lt $sections.Count; $i++) {
        $sec = $sections[$i]
        if ($sec -match '(?s)\bflags\b(.*?)(?:\r?\n\r?\n|\z)') {
            $flagsBlock = $Matches[1]
            if ($flagsBlock -match '\bExecute\b' -and $flagsBlock -match '\bWrite\b') {
                throw "Writable+executable (RWX) section detected in $SysFile (HVCI violation)."
            }
        }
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
    throw 'Windows Driver Kit (Windows Kits\10) not found. Install the Windows 11 WDK or pass -WdkRoot.'
}

function Find-WdkTool([string]$KitRoot, [string]$ToolName, [string[]]$SubRoots) {
    foreach ($sub in $SubRoots) {
        $base = Join-Path $KitRoot $sub
        if (-not (Test-Path -LiteralPath $base)) { continue }

        # Prefer newest versioned SDK/WDK subdirectory (e.g., 10.0.26100.0 > 10.0.22621.0).
        $versionDirs = @(Get-ChildItem -LiteralPath $base -Directory -ErrorAction SilentlyContinue |
            Where-Object { $_.Name -match '^\d+\.\d+\.\d+\.\d+$' } |
            Sort-Object { [version]$_.Name } -Descending)

        foreach ($ver in $versionDirs) {
            foreach ($arch in @('x64', 'x86', 'arm64')) {
                $candidate = Join-Path $ver.FullName (Join-Path $arch $ToolName)
                if (Test-Path -LiteralPath $candidate) {
                    return $candidate
                }
            }
        }

        foreach ($arch in @('x64', 'x86', 'arm64')) {
            $candidate = Join-Path $base (Join-Path $arch $ToolName)
            if (Test-Path -LiteralPath $candidate) {
                return $candidate
            }
        }
    }

    $onPath = Get-Command $ToolName -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($onPath) { return $onPath.Source }
    return $null
}

# Validate signing parameters upfront so a misconfiguration never wastes a build.
if ($TestSign) {
    if ($Configuration -eq 'Release') {
        Write-Warning '-TestSign was explicitly requested on a Release build. Test-signed drivers only load under Windows Test Signing Mode and MUST NOT be distributed.'
    } else {
        Write-Warning 'Local development test-signing enabled (-TestSign). Do not distribute test-signed binaries.'
    }
    if ($TestCertThumbprint -notmatch '^[0-9A-Fa-f]{40}$') {
        throw '-TestSign requires -TestCertThumbprint set to a 40-character hexadecimal SHA-1 thumbprint of a local test certificate.'
    }
    if ($TimestampUrl) {
        $tsUri = $null
        if (-not [Uri]::TryCreate($TimestampUrl, [UriKind]::Absolute, [ref]$tsUri) -or
            ($tsUri.Scheme -ne 'http' -and $tsUri.Scheme -ne 'https')) {
            throw "-TimestampUrl must be an absolute http or https URL: $TimestampUrl"
        }
    }
} else {
    if ($TestCertThumbprint) {
        throw '-TestCertThumbprint was supplied without -TestSign. Pass -TestSign explicitly for local test-signing.'
    }
}

$projectFile = Join-Path $Source 'native\windows\virtmic\rdx_virtmic.vcxproj'
if (-not (Test-Path -LiteralPath $projectFile)) {
    throw "Driver project not found: $projectFile"
}

$msbuild = Resolve-MsBuild $MsBuildPath
$kitRoot = Resolve-WdkRoot $WdkRoot
$infVerif = Find-WdkTool $kitRoot 'infverif.exe' @('Tools', 'bin')
if (-not $infVerif) {
    throw "infverif.exe not found under $kitRoot. Ensure the Windows 11 WDK (not just the Windows SDK) is installed."
}

$signtool = $null
$inf2cat = $null
if ($TestSign) {
    $signtool = Find-WdkTool $kitRoot 'signtool.exe' @('bin', 'Tools')
    if (-not $signtool) {
        throw "signtool.exe not found under $kitRoot."
    }
    $inf2cat = Find-WdkTool $kitRoot 'inf2cat.exe' @('bin', 'Tools')
    if (-not $inf2cat) {
        throw "inf2cat.exe not found under $kitRoot."
    }
}

$dumpbin = Resolve-Dumpbin
$platforms = if ($Platform -eq 'All') { @('x64', 'ARM64') } else { @($Platform) }

Write-Host "MSBuild:  $msbuild"
Write-Host "WDK root: $kitRoot"
Write-Host "InfVerif: $infVerif"
if ($dumpbin) {
    Write-Host "Dumpbin:  $dumpbin"
} else {
    Write-Warning 'dumpbin.exe not found on PATH or via vswhere; PE header hardening verification will be skipped.'
}

foreach ($plat in $platforms) {
    $buildOut = Join-Path $Source "target\windows\virtmic\$plat\$Configuration"
    $buildObj = Join-Path $Source "target\windows\virtmic\obj\$plat\$Configuration"
    $stageDir = Join-Path $OutDir "$plat\$Configuration"

    if (Test-Path -LiteralPath $stageDir) {
        Remove-Item -LiteralPath $stageDir -Recurse -Force
    }
    New-Item -ItemType Directory -Path $stageDir -Force | Out-Null

    $outTrim = $buildOut.TrimEnd('\')
    $objTrim = $buildObj.TrimEnd('\')
    $msbuildOutDir = if ($outTrim -match '\s') { "$outTrim\\" } else { "$outTrim\" }
    $msbuildIntDir = if ($objTrim -match '\s') { "$objTrim\\" } else { "$objTrim\" }
    Invoke-Checked "Building rdx_virtmic.sys ($Configuration|$plat)" {
        & $msbuild $projectFile `
            /m /nologo /t:Build `
            "/p:Configuration=$Configuration" `
            "/p:Platform=$plat" `
            "/p:OutDir=$msbuildOutDir" `
            "/p:IntDir=$msbuildIntDir" `
            /p:SignMode=Off `
            /p:EnableInf2cat=false
    }

    $sysPath = Join-Path $buildOut 'rdx_virtmic.sys'
    $pdbPath = Join-Path $buildOut 'rdx_virtmic.pdb'
    $infPath = Join-Path $buildOut 'rdx_virtmic.inf'

    foreach ($artifact in @($sysPath, $pdbPath, $infPath)) {
        if (-not (Test-Path -LiteralPath $artifact)) {
            throw "Expected driver artifact missing (ensure StampInf processed rdx_virtmic.inx): $artifact"
        }
        Copy-Item -LiteralPath $artifact -Destination $stageDir -Force
    }

    $stagedSys = Join-Path $stageDir 'rdx_virtmic.sys'
    $stagedInf = Join-Path $stageDir 'rdx_virtmic.inf'
    $stagedPdb = Join-Path $stageDir 'rdx_virtmic.pdb'

    Assert-StampedInfArchitecture $stagedInf $plat
    Assert-NoBuildPath @($stagedSys, $stagedInf) $Source

    Invoke-Checked "Validating Universal INF with InfVerif /u ($plat)" {
        & $infVerif /u $stagedInf
    }
    Invoke-Checked "Validating Windows Driver Isolation INF with InfVerif /w ($plat)" {
        & $infVerif /w $stagedInf
    }

    if ($dumpbin) {
        Assert-PeHardening $dumpbin $stagedSys $plat
    }

    if ($TestSign) {
        $osArg = if ($plat -eq 'ARM64') { $Inf2CatOsArm64 } else { $Inf2CatOsX64 }
        Invoke-Checked "Generating local test catalog with Inf2Cat ($plat, /os:$osArg)" {
            & $inf2cat "/driver:$stageDir" "/os:$osArg"
        }

        $stagedCat = Join-Path $stageDir 'rdx_virtmic.cat'
        if (-not (Test-Path -LiteralPath $stagedCat)) {
            throw "Inf2Cat did not produce $stagedCat"
        }

        $signArgs = @('sign', '/v', '/fd', 'sha256', '/sha1', $TestCertThumbprint)
        if ($UseMachineStore) { $signArgs += '/sm' }
        if ($TimestampUrl) { $signArgs += @('/tr', $TimestampUrl, '/td', 'sha256') }

        Invoke-Checked "Test-signing rdx_virtmic.sys and rdx_virtmic.cat ($plat)" {
            & $signtool @signArgs $stagedSys $stagedCat
        }

        # Use /pa (Default Authenticode) for local self-signed test certificates;
        # /kp enforces the production Microsoft KMCS root and is used only on
        # Microsoft-attested production binaries (see docs\windows-virtmic-signing.md).
        Invoke-Checked "Verifying local test signatures ($plat)" {
            & $signtool verify /pa /v $stagedSys $stagedCat
        }
    }

    Write-Host ""
    Write-Host "Staged driver package ($Configuration|$plat): $stageDir"
    foreach ($file in @($stagedSys, $stagedInf, $stagedPdb, (Join-Path $stageDir 'rdx_virtmic.cat'))) {
        if (Test-Path -LiteralPath $file) {
            $sha = (Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash.ToLowerInvariant()
            Write-Host "  $(Split-Path -Leaf $file)  SHA-256: $sha"
        }
    }
}

if (-not $TestSign) {
    Write-Host ""
    Write-Host "Next step (production/Secure Boot): pack and EV-sign for Microsoft Partner Center Attestation Signing:"
    Write-Host "  powershell -NoProfile -ExecutionPolicy Bypass -File scripts\windows\pack_virtmic_cab.ps1 -DriverDir <stageDir> -OutCab <out.cab> -Architecture <x64|ARM64> -CertThumbprint <EV_THUMBPRINT>"
}
