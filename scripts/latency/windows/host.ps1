# Session-1 task roles for scripts/latency_windows.py (never --daemon). Role hostowner, verb foreground: runs the
# development host with rdx host in this task's hidden console until the host exits, so the task lives as long as the
# host (rdx host --detach cannot start from a scheduled task: the task's job refuses the breakaway). Role host, verb
# down: stops it with rdx host down. The output, which names join addresses, stays in the hidden console; the result
# holds the exit code only.
param([string]$ArgsFile, [string]$ResultFile)
$ErrorActionPreference = 'Stop'
$a = Get-Content -LiteralPath $ArgsFile -Raw | ConvertFrom-Json
$cli = Join-Path $a.bin_dir 'rdx.exe'
$limit = 120000
if ($a.verb -eq 'foreground') { $words = @('host'); $limit = [int]::MaxValue }
elseif ($a.verb -eq 'down') { $words = @('host', 'down') }
else { exit 2 }
$process = Start-Process -FilePath $cli -ArgumentList $words -NoNewWindow -PassThru
$null = $process.Handle
$exited = $process.WaitForExit($limit)
if (-not $exited) { Stop-Process -Id $process.Id -Force -ErrorAction SilentlyContinue }
$code = $null
if ($exited) { $code = $process.ExitCode }
@{ verb = [string]$a.verb; exit_code = $code; timed_out = -not $exited } | ConvertTo-Json -Compress |
    Set-Content -LiteralPath $ResultFile -Encoding ascii
exit 0
