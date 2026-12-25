# Latency with a Windows end

`scripts/latency_windows.py` measures the latency bench's numbers ([docs/latency.md](latency.md)) with a Windows PC at one end:

- **Direction `host`**, the one direction: this Mac's RDX app (`--viewer-bin PATH`) against the development host on the PC, joining by Direct version 2 (a session without a WebRTC peer, [direct.md §21](direct.md#21-windows-hosts-on-version-2)). The host encodes with Media Foundation hardware H.264, or HEVC where the primary adapter has a hardware HEVC encoder.

> **The Electron viewer was retired**, and with it this Mac's Electron arm (`rdx join --viewer webrtc`), the direction `viewer` (the PC's Electron development viewer, with `viewer.ps1` and `probe.ps1`) and the `ab` command, whose arms set the Electron viewer's `RDXDirectMedia` default. The Windows app has no latency probe, so the PC cannot be the measured viewer until it gets one. `run` takes no `--arm`: every run records `arm` `direct`. Sections below that describe the viewer direction, WebRTC arms or A/B pairs describe runs made before; their reports still read.

Compare Direct media with WebRTC only within one direction, never across directions. The displays differ: this Mac's is a fixed 60 Hz output, and the PC's run at 479 or 165 Hz. A Windows host's Direct media samples its monitor at the refresh, up to 240 frames a second ([direct.md §21.3](direct.md#213-capture)), so the PC's monitors give 240 and 165, while its WebRTC video stays at 30.

## Diagnostic only

No Windows pair can be decided this round. The pre-registered rule's validity checks cannot be met with a Windows end as written:

- Check (b) reads the host's `vm.loadavg`. A Windows host has no load average.
- Check (c) runs the macOS desktop present probe on the viewer. A Windows viewer has no such probe.

So every report carries `"diagnostic": true`, every printed table starts with `DIAGNOSTIC`, and the A/B driver reruns nothing. `latency_decide.py` is not changed, and Windows viewers keep Direct media opt-in (rule section 9). The analysis is the evaluator's diagnostic mode, which ignores validity, attempt accounting and sample size, and never decides:

```sh
python3 scripts/latency_decide.py --reports <DIR> --diagnostic
```

## Reports

Each run writes one report with latency_bench's keys, so `latency_decide.py --reports DIR --diagnostic` and `latency_compare.py` read it unchanged:

- `schema_version`, `run_id`, `label`, `input`, `pattern`, `timeout_ms`, `trials`;
- `arm`, `pair`, `slot`, `attempt` (always 1), `runtime_class` (from `--runtime-class`, a label only, required for `ab` and `lan` by default for `run`);
- `platform_pair`: `macos-arm64/windows` (`windows-x86_64/macos` in reports of the retired direction `viewer`);
- `host_load`, `path_hygiene`, `settle_ms`, `require_direct`, `started_at`, `cli_version`, `responder_ready`, `window_requested`, `surface`, `locks`, `host_stages`, `host_stages_reason`, `cpu`, `summary` and `events`.

They add these keys:

- `diagnostic`;
- `direction`;
- `host_cpu_busy`: `{start, end}`, Win32_Processor `LoadPercentage` on a Windows host, else null;
- `desktop`;
- `viewer_cpu_busy`: the same on a Windows viewer;
- `cleanup_errors`: the cleanup steps that failed after the run, such as a dropped SSH connection while the responder or the viewer task was ended. They are kept apart from `error`, so a hiccup after the trials completed does not void them;
- the viewer task's outcome.

Labels follow the A/B convention: `<prefix>-on-<input>-<pattern>-<pair>` for Direct and `-off-` for WebRTC.

A run that fails is still written, with `error` and no events. The evaluator skips a run without trials. The A/B driver also writes `<time>-<prefix>-windows-ab.json`, an index of every run with its error and path class. That file has no `events`, so the evaluator never reads it as a run.

What a Windows end cannot report:

| Key | Windows host (direction `host`) | Windows viewer (direction `viewer`) |
| --- | --- | --- |
| `host_load` | null: no load average. `host_cpu_busy` is recorded instead. | The Mac host's, as usual. |
| `host_stages` | The `dm_` lines the host wrote to `%LOCALAPPDATA%\RDX\development\logs\host-latency.log` during the run (`hostlog.ps1` reads the bytes the file gained after the run began), merged as the Mac bench merges them. The host writes them for every session in which Direct media opened, a `direct` session of the app and a session beside a WebRTC peer alike; a session without Direct media writes none: null, with `host_stages_reason` `no_line` (also the WebRTC arm), `log_rotated` (the file passed 4 MiB during the run), `log_read_failed` (the PC did not answer a read), or `windows_host` for a run that never read it, which includes one whose host stopped before the first read (the reason starts as `windows_host`, not as `log_read_failed`). A session writes its four lines one after another when it ends, so after the first poll that finds any the file is read once more a second later, and a poll between two of the writes cannot merge a partial set. The session's own totals line is a Mac host's; the Windows host has only the `dm_` lines. | The Mac host's line, as usual. |
| `desktop` | `{"not_run": "diagnostic"}`, or with `--desktop-check` the macOS desktop present check before and after each run (this Mac is the viewer). | `{"unsupported": "windows-viewer"}`. |

## Prerequisites

Both directions need:

- The PC reachable over SSH under the alias passed as `--pc`. If that times out, the PC's VPN is probably on; `--pc-jump <build Mac alias>` reaches it through the build Mac. The driver reaches the PC with `/usr/bin/ssh` and `/usr/bin/scp` and the user's SSH config, so an `ssh` wrapper put first on `PATH` to reach the build Mac does not affect it.
- The console session Active, with the owner away, and the GUI locks `viewer-gui`, `pc-gui` and, for direction `viewer`, `build-gui` (`scripts/gui_lock.py`; `pc-gui` is a directory on this Mac and covers any window on the PC).
- `--pc-bin`: a PC directory without spaces holding the measured `rdx.exe`, for example a scratch build under `D:\rdx-work`. Never the owner's client directory.

Direction `viewer` needs:

- A Windows development viewer packaged with `RDX_DEVELOPMENT_LATENCY_PROBE=1` (`scripts/package_windows_viewer.mjs` sets it for development packages). Without it the probe is compiled out and the run fails with "the probe was not armed".
- A saved LAN pairing from the PC to the build Mac's host, and that host running.
- The build Mac reachable as `ssh_host` (`.codex/verification.local.json`, or `--ssh-host`), as for `latency_bench.py`.

Direction `host` needs:

- **Gate 0.** The measured host component installed once, with its firewall rules. The first interactive start of the measured `rdx.exe` (for example the owner's `rdx host` in the desktop session) adds them before it listens, after Windows' approval prompt; `rdx host allow-firewall` does the same. The driver itself never changes the firewall.
  - The preflight requires enabled inbound allow rules for that exact component, for TCP and for UDP on port 49379 (or Any) and the Private profile, no block rule for it or for any program, and a Private profile that does not block all incoming connections. Rules are judged as `rdx host` judges them ([Windows Defender Firewall](cli.md#windows-defender-firewall)): a rule narrowed by package, owner, service, address, remote port, interface, interface type or authentication neither admits nor blocks. Unlike `rdx host`, the gate never counts an allow rule for any program (the run needs the owner's rules for the measured host), and it counts a block rule with a condition it cannot read as narrowed, where `rdx host` never reports the host admitted beside such a rule.
  - Pass the component directory as `--component rdx-host-development-win32-x64`: interactive hosting runs the host from that fixed directory, whatever version the CLI pins, and its rules stay across rebuilds. The fixed name does not say which version runs; the driver never guesses one from other directories.
  - Without the rules, the driver refuses to start the host and prints the owner's command. A host started without a rule can leave block rules behind if a Defender prompt is dismissed.
  - Rebuilding the host keeps the rules: the next start replaces the fixed directory's contents, not its path. Builds from before the fixed directory ran from a hash directory, which needs its own rules.
- No other process listening on TCP 49379 on the PC: the driver neither uses nor stops a host it did not start.
- This Mac's development CLI (`--cli`) and probe-enabled viewer, as for `latency_bench.py`. A viewer built without the core's `development` feature (such as the app `scripts/app/bundle.py` packages) is refused at the start, within a second, naming the rebuild; only a viewer that can arm the probe but is not connected yet waits the 90 s for its first record. The target is the PC's tailnet name or LAN address, resolved by the caller at run time and never recorded.
- With `--viewer native`: the RDX app built for the bench as for the Mac bench ([Measuring the native viewer](latency.md#measuring-the-native-viewer): `RDX_APP_DEVELOPMENT=1`, `--viewer-bin` the absolute path of its executable), and a Windows host built with `windows-direct-session` (`build_dev.ps1` does), or the app is told that the host offers no Direct session. `--viewer native` is for this direction only; direction `viewer` refuses it and `--viewer-bin`, since the PC is the viewer there. The report adds the app's version and how it joined. A native run and an Electron run are different setups and are not compared across (`latency_compare.py` refuses it without `--cross-viewer`).
- A trust path from this Mac to the PC's host, which only the owner sets up:
  - a LAN target needs a saved LAN pairing, and the run must say so with `--lan` (the app then joins as `--lan <target>`; without it the target is joined over Tailscale, as a bare name). The first join asks for the code the host shows, in an interactive terminal on this Mac and with the host in the PC's console. The driver's host prints its code to a hidden console, so pair once beforehand. Without a pairing, the join ends with "Pairing needs an interactive terminal" and the run with "the viewer did not arm the latency probe";
  - a tailnet target needs the tailnet ACL to admit this Mac to the PC on TCP 49379, and UDP 49379 for Direct media over Tailscale. An ACL that admits only SSH lets `ssh` work while the join ends, after "Connecting to the host…", with "Could not connect to <name> at <address>: it did not answer on the RDX port. Check that it is on and connected to Tailscale, that rdx host is running there, and that the tailnet policy and its firewall allow port 49379."

## Preflight

Before a session, `latency_windows.py` runs `preflight.ps1` read-only in session 0. It reports names and numbers only:

- **Foreign build tools.** No `cargo`, `rustc`, `link`, `cl`, `ninja` or `msbuild` process may run (process names only).
  `node` counts only while a node process uses at least 20 % of one core over a 2 s sample: the PC also runs long-lived
  node apps (tray helpers, local servers) that sit idle, and a name check alone would hold every run forever.
- **Console.** The console session is Active and `LogonUI.exe` is not running.
- **Owner idle.** `query user` must show the console session idle for at least 10 minutes, because the runs inject input and cover the primary monitor. The user name is never read out.
  - The driver polls every minute for up to 30 minutes, also while a build or a locked console clears.
  - Then it stops and asks for a time window with the owner.
  - Only the first check of a session asks for idleness: a Windows host's injected input resets the idle time itself.
- **C: space.** At least 2 GB must be free on C:.
- **SSH user.** The SSH user must be the console user, or `%LOCALAPPDATA%` would differ between the two sessions.
- **Persistent `RDX_DIRECT_MEDIA`.** A user or machine value is reported and never changed. The viewer task sets or removes it in its own environment, so it never decides an arm.
- **Firewall (direction `host` only).** The rules above.

Owner override: `run` and `ab` accept `--owner-window MINUTES` (1 to 480) when the owner has approved a window of that length starting now. A software KVM injecting input keeps the console from ever idling, so inside the window the idle requirement is skipped; every other check above still refuses. Each report then carries `owner_window` (`started_at`, `minutes`, `idle_minutes_seen`), so a reader knows the idle gate was overridden. Without the flag nothing changes.

Before each run of a session the same checks run again, without the idle requirement. A check that cannot pass by waiting (C: space, the SSH user, the firewall) fails the run. Otherwise the driver waits up to 30 minutes. A run that still cannot start is recorded as failed, and the driver goes on.

## The session-1 task model

SSH on the PC runs in session 0, which has no desktop. Everything that needs the console session runs through `task.ps1`:

- It registers a disposable scheduled task, `rdx-lat-<role>-<random>`, as the console user with an interactive logon. The task runs `powershell -WindowStyle Hidden -File <role>.ps1` from the run's directory.
- It refuses while any `rdx-lat-*` task is registered.
- It always deletes its task, also when the task timed out and had to be stopped.
- It returns the task's exit code and the role's result file.
- Its start replies with the task's name. The driver keeps the name of every task it started until the PC confirms the task deleted. When a dropped SSH connection leaves one registered (the task's end and the fallback delete both failed), the driver deletes it by name before it starts the next task, so later runs and the host's stop are not refused.

The roles:

| Role | What it does |
| --- | --- |
| `responder` | Runs the latency responder until it exits by itself after `--seconds`. The driver stops it earlier only by the PID it reported, after checking that the PID is the responder. |
| `viewer` | Notes the viewer processes already running. Sets `RDX_DIRECT_MEDIA=1` in its own environment for the Direct arm, and removes it for WebRTC. Starts `<bin>\rdx.exe join <target>` in its console with stdin kept open, because `rdx join` treats end-of-input as cancel, and brings the new viewer window to the front. When the watcher's `close` file appears (or at the deadline, or when the join fails), it closes exactly the new viewer processes: `CloseMainWindow`, then `Stop-Process -Id`. |
| `hostowner` | `rdx.exe host` (never `--daemon`) in the task's hidden console, until the host exits. The task lives as long as the host, so `task.ps1` lets the other roles start beside it, and the driver never counts it as a leftover. Its output, which names join addresses, stays in the hidden console. |
| `host` | `rdx.exe host down`. |

Every task argument (the target, the bin directory, the arm) travels in `<role>-args.json` in the run's directory, never on a command line or in the task definition. `cmd.exe`, the PC's SSH shell, would mangle it, and the target is never recorded.

Each run uploads its scripts to `D:\rdx-work\latency\run-<id>` and removes exactly that directory at the end.

The PC work root `D:\rdx-work` is private to its owner, SYSTEM and Administrators: `scripts/remote_check.py` and `scripts/latency_windows.py` make it so on first use (`scripts/windows_work_root.py`) and refuse (`remote_check.py` with exit 70, `latency_windows.py` with an error) if it later grants anyone else or is owned by another account, because what is built there is run and published from the elevated SSH account.

The host's lifecycle in direction `host` is one start and one stop per invocation:

1. Before the runs, the driver starts the host with `rdx host` in the `hostowner` task, which runs for the whole session. `rdx host --detach` started from a scheduled task starts the host inside the task's job when that job does not end its processes on close, and otherwise refuses and names `rdx host --daemon`. The round-7 job probe (`windows_job::tests::detach_job_probe`), run from a Task Scheduler task, gave `branch=inside` (breakaway refused, `kill_on_close` 0), and its child outlived both the action's exit and the task's deletion; starting a real host from a task is still owner hands-on (the firewall prompt). The driver keeps the foreground task, and reports record `host_start` `foreground_task`.
2. It waits up to 120 s for a listener and confirms that the process listening on TCP 49379 is `rdx-host.exe` from the `--component` directory. If the started host is anything else, the driver stops it at once with `rdx host down`, and the session ends. A listener that was there before the start is never used or stopped: the session refuses to start.
3. After the runs, it stops the host with `rdx host down` in a task and confirms that the recorded PID exited, or says the exit is unconfirmed. It then ends and deletes the owner's task; one that had to be stopped (which ends the host with the task's job) leaves the exit unconfirmed. Only a host the session started is ever stopped, and nothing is killed by name.
4. When the stop cannot run, for example because the PC stays unreachable, the driver says that the host may still be running, with its PID, the `rdx.exe host down` to run in the PC's console session and the `schtasks /Delete` for each of its leftover tasks, the owner's included. The command then exits non-zero, as it does when the exit is unconfirmed.

## The responder on Windows

`scripts/latency/responder_win.cpp` is the Win32 counterpart of `responder.m`. It takes the same flags (`--log --rect --toggle --pattern --square --band --seconds`) and logs the same events (`ready`, `toggle`, `click`, `move_repeat`, `band`, `became_key`, `resigned_key`, `expired`) with the same fields. A test parses both sources and checks that they still match.

The window:

- The process is per-monitor DPI aware (v2).
- `--rect`, `--square` and `--band` are thousandths of the primary monitor in physical pixels. The Windows host captures that monitor (`MONITORINFOF_PRIMARY`).
- The window is a borderless `WS_POPUP`, `WS_EX_TOPMOST | WS_EX_TOOLWINDOW`.
- The `ready` event adds the monitor's `display_width`, `display_height`, `refresh_hz` and `dpi`. The report keeps them under `responder_ready`.

Input:

- Keys arrive through Raw Input with `RIDEV_INPUTSINK`, so they count without focus.
- Only the probe key flips the square. That is F13, the viewer's `PROBE_KEY`, which the Windows host injects as scan code 0x64. `responder.m` flips on any key, but a sink also sees every other key typed on the PC.
- Raw input has no repeat flag, so a press counts only after its key was released.
- Clicks arrive as `WM_LBUTTONDOWN`, moves as `WM_MOUSEMOVE`.
- Windows also posts `WM_MOUSEMOVE` when windows change, so a move to the last position is logged as `move_repeat` and never flips.

The patterns:

- `text` renders two DIBs from `responder.m`'s seed, alphabet and draw order, in Consolas at the monitor's scale. The second is the exact inverse of the first. A flip swaps them with a synchronous paint (`RedrawWindow` with `RDW_UPDATENOW`).
- `busy` adds a DirectComposition visual whose `OffsetY` follows a repeating `IDCompositionAnimation`. The compositor scrolls the band by one tile height every 4 s, at display rate, and the responder draws nothing per frame.
  - `band_fps` is the monitor's refresh rate.
  - The `band` event compares two reads of the band's corner through the composed desktop, 250 ms apart.
  - The receiver's decoded frame rate is still the real check.

Timing:

- `SetThreadExecutionState` keeps the display on, instead of `caffeinate`. The responder exits by itself after `--seconds`.
- Event times are `GetMessageTime` widened against `GetTickCount64`, in seconds with millisecond units. Both clocks advance only on the system tick (10-16 ms), so `host.event_dispatch` is coarse on Windows.

The driver builds the responder on the PC with `cl /O2 /W4 /WX /EHsc` through `vcvars64` (found with `vswhere`) into `D:\rdx-work\latency\rdx-latency-responder-<source hash>.exe`. It is built once per source.

## Path classes on Windows

`WindowsEndSamples` gives `latency_path.path_hygiene` the two methods it reads, `summarized()` and `wifi_mb()`. The other end is sampled as on macOS, so a run gets a path class from both ends.

`watch.ps1` samples read-only in session 0, over one SSH connection per run:

- Every 3 s, `Get-NetUDPEndpoint -OwningProcess` (LocalAddress, LocalPort) for the sampled processes. They are found again on every sample, because a Windows host session runs in a child process.
- Once, `Get-NetAdapter` (ifIndex, InterfaceType, PhysicalMediaType, and whether InterfaceDescription names Tailscale) and `Get-NetIPAddress`.
- At start and end, the interface byte counters. The script reads them through .NET's `NetworkInterface.GetIPStatistics`, which also covers the Tailscale adapter.

Addresses travel over SSH and are parsed in memory only: never written, logged or passed on.

The kinds:

- An adapter that names Tailscale, or an address in Tailscale's ranges, is `tailscale`.
- InterfaceType 71, or 802.11 or wireless media, is `wifi`.
- InterfaceType 6, or 802.3 media, is `wired`.
- Anything else is `other`.

A virtual switch that reports InterfaceType 6 would read as wired; the PC has none.

The sockets:

- **Direct, host end.** The endpoint on local port 49379. The host binds its Direct socket to the exact target address, so the adapter that owns that address names the interface. The socket takes that adapter's kind and byte counts.
- **Direct, viewer end.** The addon's socket lives in the viewer's main process and is connected to the host without an explicit bind. Windows lists such a socket in its endpoint table under the wildcard address, although the socket has a specific local address, so the table cannot name its adapter.
  - Any UDP endpoint of the main process, wildcard included, shows that the socket exists. It is given remote port 49379.
  - Its kind is the adapter, among all adapters, that carried at least 90 % of the physical byte delta: the WebRTC rule below, without the address condition.
  - The route to the join target would not name it either. Direct media targets the host address of ICE's selected pair, which need not be the join target.
- **WebRTC.** Windows reports no per-socket bytes. So the media adapter is the one that carried at least 90 % of the physical (wired + Wi-Fi) byte delta, among the adapters owning an address of the process's UDP endpoints. At the viewer end, that is Chromium's network service process.
  - Tailscale is tested first. Its traffic also crosses a physical underlay, so as a share of wired + Wi-Fi + Tailscale it could never reach 90 %.
  - Without such an adapter the kind is `unknown`, and the run's path class is `unknown`.
  - Wildcard and loopback endpoints name no adapter.
  - The network service of the Windows viewer (Electron 44) lists its WebRTC sockets under the wildcard addresses only, as it does the Direct socket. When the network service has UDP endpoints and none of them names an adapter, every adapter is a candidate, as for the viewer's Direct socket. Before this, every WebRTC run read `unknown` at the viewer end.

Limits:

- This is an approximation from interface counters. Other traffic on the PC during a run lowers the share, and a busy second stream can make a run `unknown`. It names a wrong kind only if traffic on another adapter moved at least nine times the media's bytes.
- At the viewer end, the Direct socket's kind is a share of all the PC's traffic. If WebRTC still streams over another adapter during a Direct run, or other traffic on the PC is large, no adapter reaches 90 % and the run reads `unknown`. A Direct-arm run in which Direct media never presented names WebRTC's adapter instead, but the A/B driver's Direct arm sets `require_direct`, so such a run has no trials.
- `wifi_mb` sums the Wi-Fi adapters' counters. The PC has no Wi-Fi present, so it reads 0.

## CPU

Every second, `watch.ps1` reads `Win32_Process` CPU time (kernel plus user) for the sampled processes:

- At a Windows host: every `rdx-host.exe` whose executable lies under `%LOCALAPPDATA%\RDX\development\components`, as role `host`. `cpu.host_lookup` is `executable_path`.
- At a Windows viewer (the retired direction `viewer`): every `rdx-viewer-development.exe` or `rdx-viewer-bridge.exe` that appeared after the watcher started, as pid, ppid, CPU time and role. `watch.ps1` has the host role alone now.
  - The role comes from `--type=`: `main`, `renderer`, `gpu-process`, `utility`, `network` (the network service) or `other`, plus `bridge`.
  - The command line is read in PowerShell and never sent or stored.
  - The roles map onto latency_bench's `viewer_main`, `viewer_renderer`, `viewer_gpu` and `viewer_other`, with `viewer_total`.

Each line carries the watcher's own millisecond clock. SSH can deliver lines in bursts, so the rates are computed from that clock, not from arrival times. The other end is sampled by latency_bench's samplers, as usual.

## Commands

All commands run on this Mac.

```sh
# Read-only checks: names and numbers only.
python3 scripts/latency_windows.py preflight --component rdx-host-development-win32-x64-<archive sha256>
python3 scripts/latency_windows.py check-samplers --seconds 5      # runs the host sampler once in session 0
python3 scripts/latency_windows.py build-responder                 # cl /W4 /WX on the PC, cached by source hash

# A smoke: 5 trials with the RDX app as this Mac's viewer.
python3 scripts/latency_windows.py run --label wh-smoke-app \
    --viewer-bin '<absolute path of the app executable>' \
    --target <tailnet name> --pc-bin 'D:\rdx-work\<build>\bin' --component <component> --trials 5 --window 1280x800
```

`--direction host` is still accepted; it is the default and the only choice.

## Cleanup

Every run removes its own `D:\rdx-work\latency\run-<id>` directory and its task. The host's lifecycle directory is removed after `rdx host down`. Each cleanup step runs even when an earlier one failed, and the failures are listed in the report's `cleanup_errors`.

What stays on the PC is the responder executable, `D:\rdx-work\latency\rdx-latency-responder-<hash>.exe`, which caches the build. Delete it with the directory when a round is done:

```sh
ssh <pc alias> "rmdir /s /q D:\rdx-work\latency"
```

If the driver itself is cut off (this Mac asleep, the driver killed), a task may stay registered that no later run knows about, and the next run refuses to start. List and delete only ours:

```sh
ssh <pc alias> "schtasks /Query /FO LIST | findstr rdx-lat-"
ssh <pc alias> "schtasks /Delete /TN <rdx-lat-...> /F"
```

The driver never touches `%USERPROFILE%\rdx-client`, the installed components or the pairing store, and never prunes C:.
