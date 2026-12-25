# Disposable session-1 tasks for scripts/latency_windows.py (docs/latency-windows.md). Runs in session 0 over SSH.
# start:  registers a task that runs <RunDir>\<Role>.ps1 -ArgsFile <RunDir>\<Role>-args.json
#         -ResultFile <RunDir>\<Role>-result.json as the console user in the interactive session, and starts it.
#         Refuses while any task of ours (rdx-lat-*) other than the host owner's is registered.
# finish: waits up to Limit seconds for the task to end (then stops it), always deletes it, and prints its exit code
#         and the role's result file.
# clean:  stops and deletes this run's task for Role if it is still registered, or with -Task the task of that name, one
#         the driver started whose run directory may be gone. Reports whether a task of that name remains.
# start replies with the task's name, so the driver can delete a task a dropped connection left registered: while one
# is, every start is refused.
# Prints one JSON line; never prints a user name, a command line or a path.
param([string]$Action, [string]$RunDir, [string]$Role, [int]$Limit = 600, [string]$Task = '')
$ErrorActionPreference = 'Stop'
$Prefix = 'rdx-lat-'
$NameFile = Join-Path $RunDir "$Role.task"

function Reply($value) { [Console]::Out.WriteLine(($value | ConvertTo-Json -Compress -Depth 6)) }

function OurTasks([string]$role) {
    # The host owner's task runs for the whole session, beside the responder's and the host's stop;
    # starting hostowner itself (or console) still refuses if any hostowner-* task is already registered.
    $allowHostOwner = $role -in @('responder', 'host')
    @(Get-ScheduledTask -TaskPath '\' -ErrorAction SilentlyContinue |
        Where-Object {
            $_.TaskName -like "$Prefix*" -and
            (-not $allowHostOwner -or $_.TaskName -notlike "${Prefix}hostowner-*")
        })
}

function TaskName {
    if (-not (Test-Path -LiteralPath $NameFile)) { return $null }
    (Get-Content -LiteralPath $NameFile -TotalCount 1).Trim()
}

function Registered($name) {
    Get-ScheduledTask -TaskName $name -TaskPath '\' -ErrorAction SilentlyContinue
}

function IsPendingOrRunning($name, [datetime]$startDeadline) {
    $scheduled = Registered $name
    if (-not $scheduled) { return $false }
    if ($scheduled.State -eq 'Running' -or $scheduled.State -eq 'Queued') { return $true }
    # Start-ScheduledTask is asynchronous: a newly started task briefly stays in State='Ready' with
    # LastTaskResult 0x41303 (SCHED_S_TASK_HAS_NOT_RUN = 267011) or 0x41301 (SCHED_S_TASK_RUNNING = 267009).
    if ((Get-Date) -lt $startDeadline) {
        $info = Get-ScheduledTaskInfo -TaskName $name -TaskPath '\' -ErrorAction SilentlyContinue
        if ($info -and ($info.LastTaskResult -eq 267011 -or $info.LastTaskResult -eq 267009)) {
            return $true
        }
    }
    return $false
}

function Remove($name) {
    $scheduled = Registered $name
    if ($scheduled -and ($scheduled.State -eq 'Running' -or $scheduled.State -eq 'Queued')) {
        Stop-ScheduledTask -TaskName $name -TaskPath '\' -ErrorAction SilentlyContinue
    }
    Unregister-ScheduledTask -TaskName $name -TaskPath '\' -Confirm:$false -ErrorAction SilentlyContinue
}

switch ($Action) {
    'start' {
        $others = OurTasks $Role
        if ($others.Count -gt 0) { Reply @{ started = $false; reason = 'another_task'; tasks = $others.Count }; exit 3 }
        $name = $Prefix + $Role + '-' + [guid]::NewGuid().ToString('N').Substring(0, 8)
        # The host owner runs host.ps1, with arguments and a result of its own.
        $scriptRole = if ($Role -eq 'hostowner') { 'host' } else { $Role }
        $script = Join-Path $RunDir "$scriptRole.ps1"
        $arguments = "-NoProfile -NonInteractive -WindowStyle Hidden -ExecutionPolicy Bypass -File `"$script`" " +
            "-ArgsFile `"$RunDir\$Role-args.json`" -ResultFile `"$RunDir\$Role-result.json`""
        $powershell = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
        $user = (Get-CimInstance Win32_ComputerSystem).UserName
        if (-not $user) { Reply @{ started = $false; reason = 'no_console_user' }; exit 3 }
        $taskAction = New-ScheduledTaskAction -Execute $powershell -Argument $arguments -WorkingDirectory $RunDir
        $principal = New-ScheduledTaskPrincipal -UserId $user -LogonType Interactive -RunLevel Limited
        $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries `
            -ExecutionTimeLimit (New-TimeSpan -Seconds ($Limit + 60)) -MultipleInstances IgnoreNew
        Register-ScheduledTask -TaskName $name -TaskPath '\' -Action $taskAction -Principal $principal `
            -Settings $settings | Out-Null
        Set-Content -LiteralPath $NameFile -Value $name -Encoding ascii
        try {
            Start-ScheduledTask -TaskName $name -TaskPath '\'
        } catch {
            Remove $name
            Remove-Item -LiteralPath $NameFile -ErrorAction SilentlyContinue
            Reply @{ started = $false; reason = 'start_failed' }
            exit 3
        }
        Reply @{ started = $true; task = $name }
    }
    'finish' {
        $name = TaskName
        if (-not $name) { Reply @{ finished = $false; reason = 'no_task' }; exit 4 }
        $deadline = (Get-Date).AddSeconds($Limit)
        $startDeadline = (Get-Date).AddSeconds([Math]::Min([Math]::Max($Limit, 0), 15))
        $timedOut = $false
        $code = $null
        try {
            while (IsPendingOrRunning $name $startDeadline) {
                if ((Get-Date) -gt $deadline) {
                    $timedOut = $true
                    Stop-ScheduledTask -TaskName $name -TaskPath '\' -ErrorAction SilentlyContinue
                    Start-Sleep -Seconds 2
                    break
                }
                Start-Sleep -Milliseconds 500
            }
            $info = Get-ScheduledTaskInfo -TaskName $name -TaskPath '\' -ErrorAction SilentlyContinue
            if ($info) { $code = $info.LastTaskResult }
        } finally {
            Remove $name
            Remove-Item -LiteralPath $NameFile -ErrorAction SilentlyContinue
        }
        $resultFile = Join-Path $RunDir "$Role-result.json"
        $result = $null
        if (Test-Path -LiteralPath $resultFile) { $result = Get-Content -LiteralPath $resultFile -Raw | ConvertFrom-Json }
        Reply @{ finished = $true; timed_out = $timedOut; exit_code = $code; result = $result }
    }
    'clean' {
        if ($Task) {
            if ($Task -notmatch '^rdx-lat-[a-z]+-[0-9a-f]{8}$') { Reply @{ error = 'not_our_task' }; exit 2 }
            $name = $Task
        } else {
            $name = TaskName
            Remove-Item -LiteralPath $NameFile -ErrorAction SilentlyContinue
        }
        if ($name) { Remove $name }
        Reply @{ cleaned = [bool]$name; remaining = [bool]($name -and (Registered $name)) }
    }
    default { Reply @{ error = 'unknown_action' }; exit 2 }
}
