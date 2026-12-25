<#
.SYNOPSIS
Checks the interface package that build_interface.ps1 made, as a user would unpack it.

.DESCRIPTION
Run it on the output folder of build_interface.ps1. It:
1. reads interface-dist.json and checks that the zip it names has the SHA-256 recorded there;
2. expands the zip with Expand-Archive into <OutDir>\unzipped, a new folder (it refuses one that exists);
3. checks that the unzipped folder holds exactly rdx-interface.exe and rdx-component.json, each byte for byte
   (SHA-256) the file of <OutDir>\interface-stage\bundle, and that the manifest names the component "interface" with
   the channel and version of interface-dist.json.

With -StartWindowless it then starts the unzipped rdx-interface.exe with --ask-quit, without a window and with its
standard error read, waits at most 30 seconds (when it has not ended by then it kills that one process, which this
script started, and fails) and fails unless the exit code is 0. --ask-quit asks a running interface of this
development build, in this account's same Windows session, to quit, and exits 0 when none runs; it opens no window.
So the switch is for CI, where the runner works in session 0 and no interface runs, and must not be used in a
desktop session where the interface is open: it would ask that interface to quit.

It writes only under -OutDir, installs nothing, and changes no firewall, Tailscale, service, scheduled task or
registry setting.

.PARAMETER OutDir
The output folder of build_interface.ps1.

.PARAMETER StartWindowless
Also starts the unzipped program with --ask-quit; see above.

.EXAMPLE
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\windows\check_interface_package.ps1 -OutDir D:\rdx-work\interface -StartWindowless
#>
param(
    [Parameter(Mandatory)][string]$OutDir,
    [switch]$StartWindowless
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$OutDir = (Resolve-Path -LiteralPath $OutDir).Path
$ProgramName = 'rdx-interface.exe'
$ManifestName = 'rdx-component.json'

function Get-Sha256([string]$File) {
    (Get-FileHash -LiteralPath $File -Algorithm SHA256).Hash.ToLowerInvariant()
}

# The first part of what a process wrote to standard error, for the message of a failure.
function Get-ErrorText($Reading) {
    $text = ([string]$Reading.Result).Trim()
    if ($text.Length -gt 500) { $text = $text.Substring(0, 500) }
    $text
}

$distPath = Join-Path $OutDir 'interface-dist.json'
if (-not (Test-Path -LiteralPath $distPath -PathType Leaf)) { throw "Missing $distPath." }
$dist = Get-Content -LiteralPath $distPath -Raw | ConvertFrom-Json
if ($dist.zip -ne [IO.Path]::GetFileName($dist.zip)) { throw "interface-dist.json names '$($dist.zip)', which is not a file in $OutDir." }
$zip = Join-Path $OutDir $dist.zip
if (-not (Test-Path -LiteralPath $zip -PathType Leaf)) { throw "Missing $zip." }
$zipSha = Get-Sha256 $zip
if ($zipSha -ne ([string]$dist.zip_sha256).ToLowerInvariant()) {
    throw "$($dist.zip) hashes to $zipSha, but interface-dist.json records $($dist.zip_sha256)."
}

$unzipped = Join-Path $OutDir 'unzipped'
if (Test-Path -LiteralPath $unzipped) { throw "$unzipped exists; the check expands the zip into a new folder." }
Expand-Archive -LiteralPath $zip -DestinationPath $unzipped

$found = @(Get-ChildItem -LiteralPath $unzipped -Recurse -Force)
$names = @($found | Where-Object { -not $_.PSIsContainer } | ForEach-Object { $_.FullName.Substring($unzipped.Length + 1) } | Sort-Object)
$expected = @($ManifestName, $ProgramName)
if (@($found | Where-Object { $_.PSIsContainer }).Count -gt 0 -or ($names -join '|') -cne ($expected -join '|')) {
    throw "The zip must hold exactly $($expected -join ' and ') at its root; it holds: $($found | ForEach-Object { $_.Name })."
}
$bundle = Join-Path $OutDir 'interface-stage\bundle'
foreach ($name in $expected) {
    $staged = Join-Path $bundle $name
    if (-not (Test-Path -LiteralPath $staged -PathType Leaf)) { throw "Missing $staged." }
    if ((Get-Sha256 (Join-Path $unzipped $name)) -ne (Get-Sha256 $staged)) { throw "$name in the zip differs from the staged bundle." }
}

$manifest = Get-Content -LiteralPath (Join-Path $unzipped $ManifestName) -Raw | ConvertFrom-Json
if ($manifest.component -cne 'interface') { throw "The manifest names the component '$($manifest.component)', not 'interface'." }
if ($manifest.channel -cne $dist.channel) { throw "The manifest names the channel '$($manifest.channel)', not '$($dist.channel)'." }
if ($manifest.version -cne $dist.version) { throw "The manifest names the version '$($manifest.version)', not '$($dist.version)'." }
Write-Host "The zip matches interface-dist.json, holds exactly $($expected -join ' and '), both as staged, and its manifest names the interface $($manifest.version) of the $($manifest.channel) channel."

if ($StartWindowless) {
    $start = New-Object Diagnostics.ProcessStartInfo
    $start.FileName = Join-Path $unzipped $ProgramName
    $start.Arguments = '--ask-quit'
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.RedirectStandardError = $true
    $process = [Diagnostics.Process]::Start($start)
    try {
        $reading = $process.StandardError.ReadToEndAsync()
        if (-not $process.WaitForExit(30000)) {
            $process.Kill()
            throw "$ProgramName --ask-quit did not end within 30 seconds."
        }
        if ($process.ExitCode -ne 0) {
            throw "$ProgramName --ask-quit failed with exit code $($process.ExitCode): $(Get-ErrorText $reading)"
        }
    } finally {
        $process.Dispose()
    }
    Write-Host "The unzipped $ProgramName started without a window and ended --ask-quit with exit code 0."
}
