# Session-1 task role for scripts/latency_windows.py: runs the latency responder until it exits by itself (after its
# --seconds) or the driver stops it by the PID it reported. The result file names that PID as soon as it is known.
param([string]$ArgsFile, [string]$ResultFile)
$ErrorActionPreference = 'Stop'
$a = Get-Content -LiteralPath $ArgsFile -Raw | ConvertFrom-Json
# Windows command-line quoting for one argument: quotes escaped, backslashes before them (and at the end) doubled.
function Quote([string]$word) {
    if ($word -eq '') { return '""' }
    if ($word -notmatch '[\s"]') { return $word }
    '"' + (($word -replace '(\\*)"', '$1$1\"') -replace '(\\+)$', '$1$1') + '"'
}
$start = @{ FilePath = [string]$a.exe; PassThru = $true }
$words = if ($null -ne $a.arguments) { @($a.arguments | ForEach-Object { Quote ([string]$_) }) } else { @() }
if ($words.Count -gt 0) { $start.ArgumentList = $words }
$process = Start-Process @start
$null = $process.Handle
@{ pid = $process.Id } | ConvertTo-Json -Compress | Set-Content -LiteralPath $ResultFile -Encoding ascii
$process.WaitForExit()
@{ pid = $process.Id; exit_code = $process.ExitCode } | ConvertTo-Json -Compress |
    Set-Content -LiteralPath $ResultFile -Encoding ascii
exit 0
