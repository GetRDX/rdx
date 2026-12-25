<#
.SYNOPSIS
Builds the Windows package of the GPUI interface (rdx-interface.exe) on the development channel.

.DESCRIPTION
1. Builds rdx-interface.exe from apps\interface with the static C runtime, for x86_64-pc-windows-msvc, without the
   interface's `development` feature (that feature only adds the --fault switches used for screenshots; a package
   refuses --fault). GPUI's build compiles its shaders with fxc.exe, so the Windows SDK must be installed.
   Neither the build machine's home folder nor this checkout's path may be left in the program (dev_common.ps1).
2. Stages it with scripts\package_windows_app.mjs --interface, the viewer app's packager, as
   rdx-interface-development-win32-x64\ in interface-stage\interface.app.tar.gz, with interface-stage\report.json.
   The packager checks that the program is a native x64 GUI program importing only system libraries and no C runtime,
   and that its one embedded manifest requests asInvoker without uiAccess, so the interface never asks for
   elevation.
3. Zips the staged folder, rdx-interface.exe and rdx-component.json at the zip's root, as
   rdx-interface-windows-x64.zip, and writes interface-dist.json: the zip and its SHA-256, the component archive and
   its SHA-256 and tree digest, the channel, the version, the 12-character revision and the commit time of -Source.

There is no catalog and no pin: this archive and zip are the interface on its own, which no CLI pins. The interface
that a user runs travels inside the RDX app's package (build_dev.ps1, build_release.ps1: --with-interface), so it is
pinned and updated with the app; this build is the standalone check of the same program. The build installs nothing, launches nothing, signs and
uploads nothing, and changes no firewall, Tailscale, service, scheduled task or registry setting. It writes only into
-OutDir (which must not exist) and the Cargo target directory.

.PARAMETER Source
The checkout to build; the repository this script is in by default.

.PARAMETER TargetDir
The Cargo target directory; CARGO_TARGET_DIR, else <Source>\target.

.PARAMETER OutDir
A new folder that receives the package.

.EXAMPLE
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\windows\build_interface.ps1 -TargetDir D:\rdx-work\target -OutDir D:\rdx-work\interface
#>
param(
    [string]$Source = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path,
    [string]$TargetDir = $(if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { '' }),
    [Parameter(Mandatory)][string]$OutDir
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
. (Join-Path $PSScriptRoot 'dev_common.ps1')

if ($env:PROCESSOR_ARCHITECTURE -ne 'AMD64') { throw 'The Windows interface build requires Windows x64.' }
if (-not $TargetDir) { $TargetDir = Join-Path $Source 'target' }
# The packager takes absolute paths only, and cargo runs from $Source while this shell may not.
$OutDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutDir)
$TargetDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($TargetDir)
if (Test-Path -LiteralPath $OutDir) { throw "$OutDir exists; the interface build writes only into a new directory." }
New-Item -ItemType Directory $OutDir | Out-Null

$ZipName = 'rdx-interface-windows-x64.zip'
$StageName = 'interface-stage'

$env:RDX_BUILD_CHANNEL = $Channel
$env:CARGO_TARGET_DIR = $TargetDir

# No binary of this build carries the build account's home folder or this checkout's path (dev_common.ps1). The
# shell's own RUSTFLAGS, CFLAGS and CXXFLAGS come back when the script ends.
$savedBuildEnvironment = Set-BuildPathRemap $Source
Push-Location $Source
try {
    $exe = Build-InterfaceProgram $Source $TargetDir

    $stage = Join-Path $OutDir $StageName
    Invoke-Checked 'Staging the Windows interface component.' {
        node (Join-Path $Source 'scripts\package_windows_app.mjs') --channel $Channel --interface $exe --out $stage
    }
    $report = Get-Content -LiteralPath (Join-Path $stage 'report.json') -Raw | ConvertFrom-Json
    if ($report.outcome -ne 'staged_unauthenticated') { throw "Interface staging did not complete: $($report.outcome)" }

    $zip = Join-Path $OutDir $ZipName
    New-FolderZip (Join-Path $stage 'bundle') $zip

    $revision = (& git -C $Source rev-parse --short=12 HEAD).Trim()
    if ($LASTEXITCODE -ne 0 -or $revision -notmatch '^[0-9a-f]{12}$') { throw "Could not read the revision of $Source." }
    $committed = (& git -C $Source show -s --format=%ct HEAD).Trim()
    if ($LASTEXITCODE -ne 0 -or $committed -notmatch '^[1-9][0-9]{0,18}$') { throw "Could not read the commit time of $Source." }
    $dist = [ordered]@{
        zip            = $ZipName
        zip_sha256     = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash.ToLowerInvariant()
        archive        = "$StageName\$($report.archive.file)"
        archive_sha256 = $report.archive.sha256
        tree_sha256    = $report.archive.tree_sha256
        channel        = $Channel
        version        = $report.version
        revision       = $revision
        committed      = [long]$committed
    }
    [IO.File]::WriteAllText((Join-Path $OutDir 'interface-dist.json'), (($dist | ConvertTo-Json) + "`n"))
    Write-Host "Built $zip (version $($report.version), revision $revision)."
} finally {
    Pop-Location
    Restore-BuildEnvironment $savedBuildEnvironment
}
