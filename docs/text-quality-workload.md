# Text quality workload

`scripts/native/video_pattern.m` provides a synthetic full-screen desktop for comparing text in the installed viewer. `--content text` selects `static_text_v1`. The default `quadrants` mode retains its existing rotating colors and JSON events.

| Option | Values | Default |
| --- | --- | --- |
| `--content` | `quadrants`, `text` | `quadrants` |
| `--seconds` | Integer from 1 through 300 | `60` |

Options can appear in either order. Repeated options, missing values, unknown options and invalid values exit with code 2 before AppKit starts. Escape closes the window. Both modes use the same main-display selection, first-draw readiness check and bounded shutdown. Quadrants advance once per second. The text footer uses a 30 Hz timer.

## Text content

Both columns display `Abc 012345 Il1 O0` in regular system and monospaced system fonts at 10, 12, 14, 16 and 20 points. The left column uses black text on white. The right uses white text on black. `S` and `M` identify the font families. Font sizes and strings stay fixed across redraws. Font rendering depends on the host macOS version, so comparisons use the same host and display settings.

Each column includes an 8-point grid with one-backing-pixel lines and a 128-backing-pixel ruler of alternating dark and light stripes. The footer tick counter and orange marker advance at 30 Hz. The marker completes an eight-second round trip. Only the footer is invalidated by the timer; text stays still. The layout needs at least 720 by 640 logical points to show every row, grid and footer without clipping.

The text-mode ready record has these fields. Dimensions are the view's logical size; `backing_scale` comes from its window. These values describe the fixture and do not establish ScreenCaptureKit capture dimensions or decoded video dimensions.

```json
{"schema_version":1,"event":"ready","pattern":"static_text_v1","content":"text","animation_hz":30,"logical_width":1920.000,"logical_height":1080.000,"backing_scale":1.000}
```

Text mode reports timer ticks, actual `drawRect` calls and elapsed animation time when it stops. Draw calls include the first readiness draw and any OS-requested redraws. Timers can coalesce, so the counters report actual work rather than assuming the requested cadence occurred.

```json
{"schema_version":1,"event":"stopped","pattern":"static_text_v1","animation_ticks":1199,"draw_calls":1200,"elapsed_seconds":40.001000}
```

Quadrants retain the existing stopped record.

```json
{"schema_version":1,"event":"stopped"}
```

The default mode retains its exact three-field ready record for existing capture verifiers. Text-mode metadata does not change those consumers.

## Measurement scope

The fixture displays generated content only. It does not read user data, access the clipboard, inject input, capture the screen, use the network or request permissions. Source dimensions, installed session observations and viewer screenshots are separate evidence gathered by the verification workflow. The workload counters do not measure capture or network latency. The workload alone does not prove readable text, fidelity, latency or poor-network performance.

One drawing-mode enum selects the content within the existing window lifecycle. A separate text application would duplicate main-display selection, Escape handling, readiness and cleanup. Keeping these shared leaves the existing quadrant proof available and gives text comparisons a fixed workload.

## Installed baseline

The signed macOS viewer displayed this workload through a same-owner Tailscale direct join with no RDX approval prompt. The fixture completed 604 timer ticks and 605 draw calls in 20.19 seconds. The receiver journal contained 34 samples.

A central 13.04-second interval contained 14 valid samples at H.264 1112 × 720. The interval averaged 28.91 decoded frames per second and 136.85 kbps of received video RTP. It had no additional dropped frames, reported lost packets, or reported freezes. These rates describe fixed text with a moving footer over the tested route. They do not represent full-screen motion or an impaired network.

The comparison window excludes three seconds at either end of the fixture lifetime. A later SSH clock check bounded the host clock ahead of the viewer by 0.05 to 0.26 seconds. Window selection assumes neither clock stepped during the run. This method does not measure end-to-end latency.

The installed viewer exposed the fixture columns and moving footer. A pre-existing OS dialog partly covered the right column, so that column does not have complete visual coverage. The unoccluded small lettering and pixel ruler appeared softened. No objective character-recognition score was collected.

Toolbar Disconnect closed the attempt intentionally. The CLI and owned host exited with code 0. Process absence, request removal, and retained evidence were verified. An earlier run missed the operator's Disconnect deadline and remains failed, with its later cleanup recorded separately. No capture-policy change is included in this baseline.
