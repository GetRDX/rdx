# Read-only preflight for scripts/latency_windows.py (docs/latency-windows.md). Runs in session 0 over SSH and prints
# one JSON object of names and numbers: build tools running (process names only; node as each process's CPU share),
# the console session's state and idle time (never the user name), LogonUI, free space on C:, whether the SSH user is the console user, any persistent
# RDX_DIRECT_MEDIA value, and with -Firewall yes whether the Private profile blocks all incoming connections and the
# rules naming an rdx-host.exe (component directory name, or 'other') or blocking any program ('any'), each reduced to
# protocol, local port, action, profile, state, direction and whether it is narrowed as `rdx host` judges it (scoped:
# a package, owner, service, address, remote port, interface, interface type or authentication condition, or one
# that cannot be read).
param([string]$Firewall = 'no')
$ErrorActionPreference = 'Stop'
$tools = @('cargo', 'rustc', 'link', 'cl', 'ninja', 'msbuild')
$running = @(Get-Process -Name $tools -ErrorAction SilentlyContinue | ForEach-Object { $_.ProcessName.ToLowerInvariant() } |
    Sort-Object -Unique)
# node is also a long-lived app runtime, so it is reported as each process's CPU (percent of one core) over 2 s, and
# the driver counts it as build load only while it computes.
$sampleMs = 2000
$nodeBefore = @{}
foreach ($process in @(Get-Process -Name 'node' -ErrorAction SilentlyContinue)) {
    try { $nodeBefore[$process.Id] = $process.TotalProcessorTime.TotalMilliseconds } catch { }
}
Start-Sleep -Milliseconds $sampleMs
$nodeCpu = @(foreach ($process in @(Get-Process -Name 'node' -ErrorAction SilentlyContinue)) {
    try {
        $before = if ($nodeBefore.ContainsKey($process.Id)) { $nodeBefore[$process.Id] } else { 0 }
        [math]::Round(100 * ($process.TotalProcessorTime.TotalMilliseconds - $before) / $sampleMs, 1)
    } catch { }
})

$console = $null
foreach ($line in @((query user 2>$null) | Select-Object -Skip 1)) {
    $columns = $line.Trim().TrimStart('>') -split '\s{2,}'
    if ($columns.Count -ge 6 -and $columns[1] -eq 'console') {
        $console = @{ state = $columns[-3]; idle = $columns[-2] }
    }
}

$currentIdentity = [Security.Principal.WindowsIdentity]::GetCurrent()
$identity = $currentIdentity.Name
$isElevated = (New-Object Security.Principal.WindowsPrincipal($currentIdentity)).IsInRole(
    [Security.Principal.WindowsBuiltInRole]::Administrator)
$consoleUser = (Get-CimInstance Win32_ComputerSystem).UserName
$facts = @{
    build_tools = $running
    node_cpu = $nodeCpu
    console = $console
    logonui = [bool](Get-Process -Name 'LogonUI' -ErrorAction SilentlyContinue)
    c_free_gb = [math]::Round((Get-PSDrive -Name C).Free / 1GB, 2)
    same_user = ($identity -eq $consoleUser)
    elevated = [bool]$isElevated
    persistent_direct_media = @{
        user = [Environment]::GetEnvironmentVariable('RDX_DIRECT_MEDIA', 'User')
        machine = [Environment]::GetEnvironmentVariable('RDX_DIRECT_MEDIA', 'Machine')
    }
    firewall = @()
}

# Rules are read as `rdx host` reads them (crates/rdx-win-desktop/native/firewall.cpp): from the stored policy, the
# default store of the NetSecurity WMI classes, joined by InstanceID. HNetCfg.FwPolicy2 returns a rule's program with
# every variable already expanded for the caller, which would make %LOCALAPPDATA% look like this user's path.
$PolicyClasses = @{ application = 'MSFT_NetApplicationFilter'; port = 'MSFT_NetProtocolPortFilter'
    address = 'MSFT_NetAddressFilter'; interface = 'MSFT_NetInterfaceFilter'; interface_type = 'MSFT_NetInterfaceTypeFilter'
    security = 'MSFT_NetNetworkLayerSecurityFilter'; service = 'MSFT_NetServiceFilter' }

function Get-PolicyRows([string]$class) {
    $rows = @{}
    foreach ($row in @(Get-CimInstance -Namespace 'root/StandardCimv2' -ClassName $class)) { $rows[$row.InstanceID] = $row }
    return $rows
}

function Test-AnyValue($values) {
    foreach ($value in @($values)) {
        if (-not [string]::IsNullOrEmpty($value) -and $value -ne '*' -and $value -ne 'Any') { return $false }
    }
    return $true
}

function Test-Narrowed($rule, $filter) {
    # The conditions `rdx host` treats as narrowing (crates/rdx-win-desktop/src/firewall.rs, `scope`), plus any
    # interface list: the preflight judges the LAN only. A rule missing a filter counts as narrowed, as unreadable.
    if ($rule.Action -notin 2, 4 -or $rule.Owner -or $rule.PackageFamilyName -or
        -not (Test-AnyValue $rule.RemoteDynamicKeywordAddresses)) { return $true }
    foreach ($name in $PolicyClasses.Keys) { if ($null -eq $filter[$name]) { return $true } }
    if ($filter.application.Package -or $filter.interface_type.InterfaceType -ne 0) { return $true }
    foreach ($values in @($filter.port.RemotePort, $filter.address.LocalAddress, $filter.address.RemoteAddress,
                          $filter.interface.InterfaceAlias)) {
        if (-not (Test-AnyValue $values)) { return $true }
    }
    $security = $filter.security
    if ($security.Authentication -ne 0 -or $security.Encryption -ne 0 -or $security.OverrideBlockRules) { return $true }
    # The class's own names: LocalUser, RemoteUser and RemoteMachine exist only on Get-NetFirewallSecurityFilter output.
    foreach ($values in @($security.LocalUsers, $security.RemoteUsers, $security.RemoteMachines)) {
        if (-not (Test-AnyValue $values)) { return $true }
    }
    # "*" names every service, which still excludes an ordinary program.
    $service = $filter.service.ServiceName
    return -not [string]::IsNullOrEmpty($service) -and $service -ne 'Any'
}

# Variables that hold the same value for every account; keep in step with kMachineVariables in
# crates/rdx-win-desktop/native/firewall.cpp.
$MachineVariables = @('SystemRoot', 'windir', 'SystemDrive', 'ProgramFiles', 'ProgramFiles(x86)', 'ProgramW6432',
    'ProgramData', 'ALLUSERSPROFILE', 'CommonProgramFiles', 'CommonProgramFiles(x86)', 'CommonProgramW6432')

function Get-RuleProgram([string]$application) {
    # The program a rule names, as `rdx host` matches it (crates/rdx-win-desktop/native/firewall.cpp, same_program):
    # the stored program with machine-wide environment variables expanded and an extended-length prefix removed
    # (\\?\UNC\server\... is \\server\..., \\?\C:\... is C:\...); callers compare it ignoring case. $null when the rule
    # names any other variable, such as %LOCALAPPDATA%, whose value depends on the account expanding it.
    foreach ($variable in [regex]::Matches($application, '%([^%]*)%')) {
        $name = $variable.Groups[1].Value
        if ($MachineVariables -notcontains $name -or $null -eq [Environment]::GetEnvironmentVariable($name)) { return $null }
    }
    $program = [Environment]::ExpandEnvironmentVariables($application)
    return $program -replace '^\\\\\?\\UNC\\', '\\' -replace '^\\\\\?\\', ''
}

function Get-ProfileText([int]$profiles) {
    # 0 is every profile.
    if ($profiles -eq 0 -or ($profiles -band 7) -eq 7) { return 'Any' }
    return (@(@{ 1 = 'Domain'; 2 = 'Private'; 4 = 'Public' }.GetEnumerator() | Sort-Object Name |
        Where-Object { $profiles -band $_.Name } | ForEach-Object { $_.Value }) -join ', ')
}

if ($Firewall -eq 'yes') {
    $components = Join-Path $env:LOCALAPPDATA 'RDX\development\components'
    $policy = New-Object -ComObject HNetCfg.FwPolicy2
    $privateProfile = 2
    $facts.firewall_shielded = [bool]($policy.FirewallEnabled($privateProfile) -and
        $policy.BlockAllInboundTraffic($privateProfile))
    if (-not $isElevated) {
        $facts.firewall_error = 'elevation_required'
    } else {
        try {
            $filters = @{}
            foreach ($name in $PolicyClasses.Keys) { $filters[$name] = Get-PolicyRows $PolicyClasses[$name] }
            $protocols = @{ '6' = 'TCP'; '17' = 'UDP' }
            $rules = @()
            foreach ($rule in @(Get-CimInstance -Namespace 'root/StandardCimv2' -ClassName MSFT_NetFirewallRule)) {
                $filter = @{}
                foreach ($name in $PolicyClasses.Keys) { $filter[$name] = $filters[$name][$rule.InstanceID] }
                if ($null -eq $filter.application -or $null -eq $filter.port) { continue }
                $application = $filter.application.AppPath
                $component = $null
                if ([string]::IsNullOrEmpty($application)) {
                    if ($rule.Action -eq 4) { $component = 'any' }
                } elseif ($application -like '*\rdx-host.exe') {
                    $program = Get-RuleProgram $application
                    $component = 'other'
                    if ($program) {
                        $directory = Split-Path -Parent $program
                        if ((Split-Path -Parent $directory) -ieq $components) { $component = Split-Path -Leaf $directory }
                    }
                }
                if (-not $component) { continue }
                $protocol = [string]$filter.port.Protocol
                if ([string]::IsNullOrEmpty($protocol)) { $protocol = 'Any' }
                if ($protocols.ContainsKey($protocol)) { $protocol = $protocols[$protocol] }
                $localPort = if (Test-AnyValue $filter.port.LocalPort) { 'Any' } else { @($filter.port.LocalPort) -join ',' }
                $narrowed = $true
                try { $narrowed = Test-Narrowed $rule $filter } catch { }
                $rules += @{
                    component = $component; protocol = $protocol; local_port = $localPort
                    action = $(if ($rule.Action -eq 4) { 'Block' } else { 'Allow' }); profile = Get-ProfileText $rule.Profiles
                    enabled = ($rule.Enabled -eq 1); direction = $(if ($rule.Direction -eq 1) { 'Inbound' } else { 'Outbound' })
                    scoped = [bool]$narrowed
                }
            }
            $facts.firewall = $rules
        } catch {
            $facts.firewall_error = 'access_denied'
            $facts.firewall = @()
        }
    }
}
[Console]::Out.WriteLine(($facts | ConvertTo-Json -Compress -Depth 5))
