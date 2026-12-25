# Builds scripts/latency/responder_win.cpp for scripts/latency_windows.py (docs/latency-windows.md). Session 0, SSH.
# The source is <RunDir>\responder_win.cpp; Hash is the first 16 hex digits of its SHA-256. The executable is cached as
# rdx-latency-responder-<Hash>.exe beside RunDir, so an unchanged source is built once. MSVC is found with vswhere and
# set up with vcvars64; the build is cl /O2 /W4 /WX /EHsc. Prints one JSON line with the compiler's diagnostics.
param([string]$RunDir, [string]$Hash)
$ErrorActionPreference = 'Stop'
function Reply($value) { [Console]::Out.WriteLine(($value | ConvertTo-Json -Compress -Depth 3)) }
$root = Split-Path -Parent $RunDir
$exe = Join-Path $root "rdx-latency-responder-$Hash.exe"
if (Test-Path -LiteralPath $exe) { Reply @{ built = $false; cached = $true }; exit 0 }
$source = Join-Path $RunDir 'responder_win.cpp'
$actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $source).Hash.ToLowerInvariant().Substring(0, 16)
if ($actual -ne $Hash) { Reply @{ built = $false; cached = $false; reason = 'hash_mismatch' }; exit 3 }
$vswhere = if (${env:ProgramFiles(x86)}) { Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe' } else { '' }
if (-not $vswhere -or -not (Test-Path -LiteralPath $vswhere -PathType Leaf)) {
    Reply @{ built = $false; cached = $false; reason = 'no_msvc' }; exit 3
}
$prevErrorAction = $ErrorActionPreference
try {
    $ErrorActionPreference = 'Continue'
    $install = (& $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath 2>$null | Select-Object -First 1)
    $vswhereCode = $LASTEXITCODE
} finally {
    $ErrorActionPreference = $prevErrorAction
}
if ($vswhereCode -ne 0 -or [string]::IsNullOrWhiteSpace($install)) {
    Reply @{ built = $false; cached = $false; reason = 'no_msvc' }; exit 3
}
$vcvars = Join-Path $install.Trim() 'VC\Auxiliary\Build\vcvars64.bat'
if (-not (Test-Path -LiteralPath $vcvars -PathType Leaf)) {
    Reply @{ built = $false; cached = $false; reason = 'no_msvc' }; exit 3
}
$work = Join-Path $RunDir 'build'
New-Item -ItemType Directory -Path $work -Force | Out-Null
$script = Join-Path $work 'build.cmd'
Set-Content -LiteralPath $script -Encoding ascii -Value @(
    '@echo off',
    "call `"$vcvars`" >nul",
    "cl /nologo /O2 /W4 /WX /EHsc /Fo`"$work\\`" /Fe`"$work\responder.exe`" `"$source`"",
    'exit /b %ERRORLEVEL%')
# In Windows PowerShell 5.1, redirecting native stderr with 2>&1 under ErrorActionPreference='Stop'
# turns stderr lines into terminating NativeCommandError records before $LASTEXITCODE and Reply run.
$prevErrorAction = $ErrorActionPreference
try {
    $ErrorActionPreference = 'Continue'
    $output = @(& cmd.exe /d /c "`"$script`"" 2>&1 | ForEach-Object { [string]$_ })
    $code = $LASTEXITCODE
} finally {
    $ErrorActionPreference = $prevErrorAction
}
if ($code -eq 0) { Move-Item -LiteralPath (Join-Path $work 'responder.exe') -Destination $exe -Force }
Reply @{
    built = ($code -eq 0); cached = $false; exit_code = $code
    diagnostics = @($output | Where-Object { $_ -match '\b(error|warning)\b' } | Select-Object -First 20)
}
if ($code -ne 0) { exit 3 }
