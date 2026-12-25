# Read-only sampler for scripts/latency_windows.py (docs/latency-windows.md). Runs in session 0 over SSH for one run.
# Role host: the development host's processes, matched by executable path under
#            %LOCALAPPDATA%\RDX\development\components on every sample (a session runs in a child process). It is the
#            one role: the viewer role sampled the retired Electron viewer on the PC.
# Lines (parsed by latency_windows.parse_watch; addresses stay in the driver's memory):
#   c <pid> <ppid> <cpu seconds> <role>  ...  @ <ms since start>      once per second
#   ~begin / ~u <tag> <address> <port> / ~end                          UDP endpoints, every PathEvery seconds
#   ~a <ifIndex> <InterfaceType> <tailscale 0|1> <PhysicalMediaType>   adapters, once
#   ~ip <ifIndex> <address>                                            addresses, once
#   ~s start|end <ifIndex> <bytes received> <bytes sent>               interface counters
#   ~busy start|end <percent>                                          Win32_Processor LoadPercentage
#   lookup executable_path, ~ready, ~done
# It ends after Seconds, or when <RunDir>\stop exists.
param([string]$Role, [int]$Seconds, [int]$PathEvery = 3, [string]$RunDir)
$ErrorActionPreference = 'Stop'
if ($Role -ne 'host') {
    [Console]::Error.WriteLine("watch.ps1: unsupported role '$Role' (expected 'host')")
    exit 2
}
if ($Seconds -le 0) {
    [Console]::Error.WriteLine("watch.ps1: Seconds must be > 0")
    exit 2
}
if ([string]::IsNullOrWhiteSpace($RunDir) -or -not (Test-Path -LiteralPath $RunDir -PathType Container)) {
    [Console]::Error.WriteLine("watch.ps1: RunDir does not exist")
    exit 2
}
$Invariant = [Globalization.CultureInfo]::InvariantCulture
$Development = Join-Path $env:LOCALAPPDATA 'RDX\development'
$Components = Join-Path $Development 'components'
$StopFile = Join-Path $RunDir 'stop'
$Clock = [Diagnostics.Stopwatch]::StartNew()

function Say([string]$text) { [Console]::Out.WriteLine($text); [Console]::Out.Flush() }

# A host that rdx host starts runs from a verbatim path (\\?\C:\...); compare plain paths.
function PlainPath([string]$path) {
    if ($path.StartsWith('\\?\UNC\')) { return '\\' + $path.Substring(8) }
    if ($path.StartsWith('\\?\')) { return $path.Substring(4) }
    $path
}

function CpuSeconds($process) {
    (([double]$process.KernelModeTime + [double]$process.UserModeTime) / 1e7).ToString('F3', $Invariant)
}

function HostProcesses {
    $prefix = $Components + '\'
    @(Get-CimInstance Win32_Process -Filter "Name='rdx-host.exe'" -ErrorAction SilentlyContinue | Where-Object {
        $_.ExecutablePath -and (PlainPath $_.ExecutablePath).StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase) })
}

# (pid, ppid, role) of the processes this role samples, found again on every call.
function Sampled {
    @(HostProcesses | ForEach-Object { [pscustomobject]@{ Process = $_; Role = $Role } })
}

function CpuSample($sampled) {
    if ($sampled.Count -gt 0) { Say 'lookup executable_path' }
    foreach ($item in $sampled) {
        $process = $item.Process
        Say "c $($process.ProcessId) $($process.ParentProcessId) $(CpuSeconds $process) $($item.Role)"
    }
    Say "@ $($Clock.ElapsedMilliseconds)"
}

function PathSample($sampled) {
    Say '~begin'
    foreach ($item in $sampled) {
        $tag = $item.Role
        foreach ($endpoint in @(Get-NetUDPEndpoint -OwningProcess ([uint32]$item.Process.ProcessId) -ErrorAction SilentlyContinue)) {
            Say "~u $tag $($endpoint.LocalAddress) $($endpoint.LocalPort)"
        }
    }
    Say '~end'
}

function Counters([string]$which) {
    foreach ($interface in [Net.NetworkInformation.NetworkInterface]::GetAllNetworkInterfaces()) {
        try {
            $properties = $interface.GetIPProperties()
        } catch { continue }
        $index = $null
        try { $index = $properties.GetIPv4Properties().Index } catch { }
        if ($null -eq $index) { try { $index = $properties.GetIPv6Properties().Index } catch { } }
        if ($null -eq $index) { continue }
        try {
            $statistics = $interface.GetIPStatistics()
            Say "~s $which $index $($statistics.BytesReceived) $($statistics.BytesSent)"
        } catch { }
    }
}

function Busy([string]$which) {
    $load = (@(Get-CimInstance Win32_Processor -ErrorAction SilentlyContinue) | Measure-Object -Property LoadPercentage -Average).Average
    if ($null -ne $load) { Say "~busy $which $([int][math]::Round($load))" }
}

foreach ($adapter in @(Get-NetAdapter -ErrorAction SilentlyContinue)) {
    $tailscale = [int]($adapter.InterfaceDescription -match 'Tailscale')
    Say "~a $($adapter.ifIndex) $($adapter.InterfaceType) $tailscale $($adapter.PhysicalMediaType)"
}
foreach ($address in @(Get-NetIPAddress -ErrorAction SilentlyContinue)) { Say "~ip $($address.InterfaceIndex) $($address.IPAddress)" }
Busy 'start'
Counters 'start'
Say '~ready'
$tick = 0
while ($Clock.Elapsed.TotalSeconds -lt $Seconds -and -not (Test-Path -LiteralPath $StopFile)) {
    $sampled = Sampled
    CpuSample $sampled
    if ($PathEvery -gt 0 -and ($tick % $PathEvery) -eq 0) { PathSample $sampled }
    $tick += 1
    Start-Sleep -Milliseconds 1000
}
$sampled = Sampled
CpuSample $sampled
PathSample $sampled
Counters 'end'
Busy 'end'
Say '~done'
