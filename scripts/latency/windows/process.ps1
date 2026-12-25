# Process checks for scripts/latency_windows.py (docs/latency-windows.md). Runs in session 0 over SSH.
# listener: the process listening on TCP 49379: its PID, image name and, for an rdx-host.exe under
#           %LOCALAPPDATA%\RDX\development\components, its component directory name (else 'other').
# alive:    whether process Id still runs.
# stop:     stops process Id only when its image name starts with Name; never by name alone.
param([string]$Action, [int]$Id = 0, [string]$Name = '')
$ErrorActionPreference = 'Stop'
$Port = 49379

function Reply($value) { [Console]::Out.WriteLine(($value | ConvertTo-Json -Compress)) }

# A host that rdx host starts runs from a verbatim path (\\?\C:\...); compare plain paths.
function PlainPath([string]$path) {
    if ($path.StartsWith('\\?\UNC\')) { return '\\' + $path.Substring(8) }
    if ($path.StartsWith('\\?\')) { return $path.Substring(4) }
    $path
}

switch ($Action) {
    'listener' {
        $connection = @(Get-NetTCPConnection -LocalPort $Port -State Listen -ErrorAction SilentlyContinue) | Select-Object -First 1
        if (-not $connection) { Reply @{ listening = $false }; break }
        $process = Get-CimInstance Win32_Process -Filter "ProcessId=$($connection.OwningProcess)"
        $components = Join-Path $env:LOCALAPPDATA 'RDX\development\components'
        $component = 'other'
        if ($process.ExecutablePath) {
            $directory = Split-Path -Parent (PlainPath $process.ExecutablePath)
            if ((Split-Path -Parent $directory) -ieq $components) { $component = Split-Path -Leaf $directory }
        }
        Reply @{ listening = $true; pid = [int]$connection.OwningProcess; name = [string]$process.Name; component = $component }
    }
    'alive' {
        Reply @{ alive = [bool](Get-Process -Id $Id -ErrorAction SilentlyContinue) }
    }
    'stop' {
        $process = Get-Process -Id $Id -ErrorAction SilentlyContinue
        if (-not $process) { Reply @{ found = $false; stopped = $false }; break }
        if (-not $Name -or -not $process.ProcessName.StartsWith($Name, [StringComparison]::OrdinalIgnoreCase)) {
            Reply @{ found = $true; stopped = $false; reason = 'name_mismatch' }
            break
        }
        Stop-Process -Id $Id -Force
        Reply @{ found = $true; stopped = $true }
    }
    default { Reply @{ error = 'unknown_action' }; exit 2 }
}
