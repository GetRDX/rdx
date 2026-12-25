# Session-1 task role for scripts/latency_windows.py (the console command): runs one program in the console session, for
# the hardware probes of the Windows Direct host design. The args file holds the directory to run in, the program, its
# arguments and its seconds. The program's standard output and error go to console-out.txt and console-err.txt beside
# the args file, which the driver reads before it removes the run directory. A program that outlives its seconds is ended
# with its children by process id (never by name). Nothing under the owner's client directory is a place to run in. The
# result holds the exit code, a timed-out flag and the output sizes only.
param([string]$ArgsFile, [string]$ResultFile)
$ErrorActionPreference = 'Stop'
$a = Get-Content -LiteralPath $ArgsFile -Raw | ConvertFrom-Json
$runDir = Split-Path -Parent $ArgsFile
$out = Join-Path $runDir 'console-out.txt'
$err = Join-Path $runDir 'console-err.txt'

function Finish($result) {
    $result | ConvertTo-Json -Compress | Set-Content -LiteralPath $ResultFile -Encoding ascii
    exit 0
}

# Windows command-line quoting for one argument: quotes escaped, backslashes before them (and at the end) doubled.
function Quote([string]$word) {
    if ($word -eq '') { return '""' }
    if ($word -notmatch '[\s"]') { return $word }
    '"' + (($word -replace '(\\*)"', '$1$1\"') -replace '(\\+)$', '$1$1') + '"'
}

if (-not (Test-Path -LiteralPath $a.work_dir -PathType Container)) { Finish @{ error = 'no_work_dir' } }
$resolved = (Resolve-Path -LiteralPath $a.work_dir).Path
$client = [IO.Path]::GetFullPath((Join-Path $env:USERPROFILE 'rdx-client')).TrimEnd('\')
function InClient([string]$path) {
    $full = [IO.Path]::GetFullPath($path).TrimEnd('\')
    $full.Equals($client, [StringComparison]::OrdinalIgnoreCase) -or
        $full.StartsWith($client + '\', [StringComparison]::OrdinalIgnoreCase)
}
if (InClient $resolved) {
    Finish @{ error = 'owner_client' }
}
# A program that is a file in the directory runs from there; anything else (cargo) is found on the PATH.
$program = [string]$a.program
if ([IO.Path]::IsPathRooted($program)) {
    $full = [IO.Path]::GetFullPath($program)
    if (InClient $full) { Finish @{ error = 'owner_client' } }
    $program = $full
} else {
    $local = [IO.Path]::GetFullPath((Join-Path $resolved $program))
    if (InClient $local) { Finish @{ error = 'owner_client' } }
    if ($program.IndexOfAny(@('\', '/')) -ge 0) {
        $program = $local
    } elseif (Test-Path -LiteralPath $local -PathType Leaf) {
        $program = $local
    } else {
        $cmd = Get-Command -Name $program -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($cmd -and $cmd.Source -and (InClient $cmd.Source)) { Finish @{ error = 'owner_client' } }
    }
}
$start = @{
    FilePath = $program; WorkingDirectory = $resolved; NoNewWindow = $true; PassThru = $true
    RedirectStandardOutput = $out; RedirectStandardError = $err
}
$words = if ($null -ne $a.arguments) { @($a.arguments | ForEach-Object { Quote ([string]$_) }) } else { @() }
if ($words.Count -gt 0) { $start.ArgumentList = $words }
try {
    $process = Start-Process @start
    $null = $process.Handle
} catch {
    Finish @{ error = 'start_failed' }
}
$exited = $process.WaitForExit([int]$a.seconds * 1000)
if (-not $exited) {
    # cargo run starts the example as a child, which stopping cargo alone would leave running.
    & (Join-Path $env:SystemRoot 'System32\taskkill.exe') /PID $process.Id /T /F | Out-Null
    $null = $process.WaitForExit(10000)
}
$code = $null
if ($process.HasExited) { $code = $process.ExitCode }
Finish @{
    exit_code = $code; timed_out = -not $exited
    stdout_bytes = (Get-Item -LiteralPath $out).Length; stderr_bytes = (Get-Item -LiteralPath $err).Length
}
