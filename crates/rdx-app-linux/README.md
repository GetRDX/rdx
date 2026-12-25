# rdx-app-linux

The RDX app for Linux: one executable on GTK 4 over `rdx-app` and the viewer core, which it calls as Rust. It runs one Direct session in one window. A development `rdx join` or `rdx tui` built with its pin installs, verifies and starts it (`docs/native-viewer.md`, "Packaging, pins and signing"). With no arguments it hands over to the GPUI interface, which is RDX's home window (devices, pairing, This Computer, Account, Settings); this shell has no home window of its own. A session window has the pill (`src/linux/pill.rs`): the buttons and popovers of `rdx-app-chrome`'s session model, drawn with GTK, with the clipboard actions, Send Keys, quality, sound and displays, plus the state card's buttons, the toasts and the statistics; the pill's display chords are not built yet. Sound plays through the PulseAudio simple API (`src/linux/sound.rs`).

## Running it

```sh
rdx-app-linux [options] [--inside-tailscale] <device>
rdx-app-linux [options] --lan <address>
rdx-app-linux --rdx-public <socket> <nonce>     # what the CLI starts for a join
rdx-app-linux --version
```

The options are the other shells': `--stats`, `--window <W>x<H>`, `--display <n>` and the quality flags (`--help` lists them). A hand form runs one session in one window as a process of its own and ends with the window. `--rdx-public` goes to the channel's single instance (`rdx_app::instance`), as on Windows. With no arguments it goes to the channel's single instance, as the Windows app does, and starts the GPUI interface beside the app (`rdx_app::interface_launch`); it watches every launch until the interface's window opens, and where the interface is not there, does not start or ends before its window, it shows one system alert (a GTK message dialog, `src/linux/launch_alert.rs`) with Repair and Quit in `rdx_words::app_shell`'s words, runs the repair through the bridge behind a progress window when asked, and offers the alert once more if the repair failed (`rdx_app::interface_launch::Recovery`). The app ends where no window keeps it, and not while a watch, the alert or a repair is up. The home window's files (`home.rs`, `grid.rs`, `welcome.rs`) are gone. What a session window and the pill show and decide is `rdx-app-chrome`'s, shared with the Windows app; this shell draws it with GTK's own widgets. The settings thread a session window saves its choices on is `src/linux/writer.rs`.

- Closing the window disconnects. The window waits at most 5 s for the core to report the end, then quits with a line that says so and status 1.
- A set-up failure says one line on standard error and exits 1. That covers no display, no decoder, and a session that could not start.
- `--stats` prints the documented `rdx-viewer: stats ...` line once a second on standard error (`docs/native-viewer.md`, "Statistics and diagnostics").
- The core's log lines, and the shell's own decoder choice, go to syslog under `rdx-app`. Only errors and notices are logged.
- The window shows the core's card title and sentence over the picture: connecting, reconnecting (its sentence after 2 s), failed and ended. There are no buttons; close the window instead.
- SIGTERM is Quit, as on macOS: an instance's windows close as Quit closes them and its owner drains, and a hand form closes its session. `rdx update` sends it to an older copy it is about to remove.

On any other platform the executable says in one line that it runs on Linux only and exits with a failing status.

## How it is built

- **Toolkit.** GTK 4.8 or later, through `gtk4` 0.10.3. That is the last line of the bindings whose Rust version is within the workspace's; 0.11 needs Rust 1.92. GTK, GLib and their libraries are LGPL system libraries and are linked dynamically from the system. The Rust bindings are MIT. Nothing of GTK is shipped or linked statically. Every dependency is under `cfg(target_os = "linux")`, so other platforms pull none of it.
- **Frame sink** (`src/linux/sink.rs`, `src/feed.rs`). The core's `rdx_frame_sink.h`, in Rust:
  - The attempt's receive thread copies each access unit into a bounded queue and returns at once. A sink call held for 3 s ends the attempt.
  - The window's own decode thread decodes, and leaves the newest picture for GTK's thread.
  - The decoder is behind when its oldest unit has waited 100 ms or more than 16 wait. It then drops to the next key frame and asks the host for one, once per resync (`decode_backlog`, as the macOS presenter does).
  - A decoder that cannot go on without a key frame asks for one once (`stream_error`). A failed decode is reported as `decode_failed`, and the endpoint asks for a key frame itself.
  - A decode call that has not returned after 500 ms is reported `decode_stalled`, once an attempt, as the macOS presenter does. The header names the report and leaves its bound to the presenter.
  - A picture larger than the GL context's textures take (`GL_MAX_TEXTURE_SIZE`) is reported `decode_failed` and never drawn or reported presented.
  - Closing waits at most 1 s for a decoder call to return. A decode thread still held then is let go of, says so in syslog, and reports nothing when it ends.
  - It reports decoded, presented, decode_failed, decode_stalled, request_keyframe and the display's refresh rate.
- **Decoders** (`src/decode.rs`), tried in this order:
  1. VA-API through `rdx-vaapi`, on the GPU.
  2. The Cisco openh264 the user installed through their OS, opened at run time by `rdx-openh264` (`libopenh264.so.8`, then `libopenh264.so.7`: openh264 2.6.0, and 2.3.1, 2.4.0, 2.4.1 and 2.5.0). RDX never downloads or bundles Cisco's binary. FFmpeg is deliberately not used: distributions build their `libavcodec` with GPL code (libx264), and RDX keeps out of that licence.
  3. Neither: the session is refused with a sentence that says what to install (`rdx_words::app::NO_VIDEO_DECODER`).

  A window that started on VA-API goes on in openh264 for the rest of the window when VA-API gives up: at once for a stream it does not take, and at the second VA-API error in a row with no picture between them (the endpoint ends an attempt at its third `decode_failed` in a row, so the switch comes first and is not reported as one). The switch asks the host for a key frame and is logged. With no openh264 to go to, VA-API keeps the window.

  Both decode H.264, which every attempt offers. The sink therefore advertises no `decoders` bit, so no host is asked for HEVC or AV1.
- **openh264's ABI** (`crates/rdx-openh264`). No codec is shipped or linked, and the FFI is hand-written.
  - `WelsGetCodecVersionEx` must name a release whose own tagged headers were checked for that file name (`rdx_openh264::abi::KNOWN`): 2.6.0 in `libopenh264.so.8`; 2.3.1, 2.4.0, 2.4.1 and 2.5.0 in `libopenh264.so.7`. Any other version is refused, a patch release of a checked line included.
  - A stand-in without the codec is refused: Fedora's `noopenh264`, which makes no decoder, and a library whose decoder decodes no picture from a key frame of RDX's own, so the window says there is no decoder rather than stay black.
  - Where no openh264 was taken, the next session window looks again: openh264 installed while the app runs is found without restarting it.
  - The structures' sizes and offsets are asserted at compile time from a dump of the real headers (`abi/offsets.c`); the crate does not build for a 32-bit target.
  - A picture larger than H.264 allows (level 6.2, as the VA-API decoder's SPS reader takes it) is a failed decode, refused before its planes are read.
  - Each picture comes out at once (`DecodeFrameNoDelay`) as I420; its planes and strides are checked against its size before a byte is read and copied into the presenter's NV12. openh264 reports no colour, so it is read from the stream's last SPS (`rdx_vaapi::sps_colour`); one RDX cannot read is drawn untagged.
  - A decoder that lost its parameter sets or references asks for a key frame; any other error is a failed decode.
- **Presenter** (`src/linux/presenter.rs`):
  - A `GtkGLArea` draws NV12 from two textures, luma as R8 and chroma as RG8. The shader applies BT.709 or BT.601, in video or full range, as the stream's VUI says.
  - The picture is aspect-fit on #0B0C0E.
  - GL is called through libepoxy, which GTK already loads. Shaders are GLSL 150, or 300 es on a GLES context.
  - The planes are uploaded from the CPU. The seam for a VA-API dmabuf import is `rdx_vaapi::Decoder::decode`, where the picture leaves its surface.
  - Presented times come from GDK's frame clock (`presentation_time` where the compositor gives one), on the same monotonic clock as the core. The refresh rate is the window's monitor's.
- **Input** (`src/keys.rs`, `src/pointer.rs`):
  - Keys go to `platform_key` as evdev codes, which are GDK's hardware keycode less 8.
  - Pointer moves, the three buttons and the wheel go in the wire's coordinates across the picture. A notch is 100 wire pixels, and a touchpad's pixels pass as they are. The core coalesces moves and wheel steps to one packet per 16 ms; the shell adds no second layer.
  - Losing the window's focus gives input up (`focus(false)`). Getting it back takes input again, unless the release chord gave it up.
  - Ctrl+Alt+Shift+Escape, or the session's own chord modifiers with Escape, is the release chord. After it, a click or Tab takes input back, and that click or Tab is not sent. Escape alone goes to the host.
  - There is no keyboard grab yet, so the desktop's own shortcuts stay the desktop's.
- **Cursor.** A host shape becomes a `GdkCursor` from a texture. Over the picture while input is held, the host's shape shows when this computer draws the cursor. Where the host draws its own into the picture, no local cursor shows. A shape is shown at its pixel size, whatever its scale says.
- **Clipboard.** `rdx_app::platform` gives the core `rdx-clipboard`'s X11 worker (`docs/native-viewer.md`, "Linux"). The pill's Clipboard popover calls its actions.

## Packaging

`scripts/package_linux_app.py` stages the executable as `rdx-app-development-linux-<arch>` with its `rdx-component.json` (and, with `--interface`, `rdx-interface` beside it), archives it and writes the pin a CLI compiles with `linux-app-catalog`; `--seed` puts the archive in this account's component cache. `scripts/release/linux_ci_build.sh` does all of it for a published build.

## Tests

```sh
cargo test -p rdx-app-linux        # on macOS: the platform-free rules only
```

Tested everywhere:

- the command line;
- the frame queue's backlog and key-frame rules;
- the decoders' order, and the switch from VA-API to openh264;
- the colour matrices;
- the picture's fit and the pointer's mapping;
- buttons, the wheel and the cursor rule;
- the key and release-chord rules;
- closing and the presented-time reports.

On Linux the tests also check the `--stats` line, drive the frame sink through its C functions with a scripted decoder (reports per attempt, nothing after close, a held decoder never holding the receive thread, the stall report, the bounded close, the picture limit), and, as an ignored test, decode an H.264 stream encoded with the `openh264` crate's own build and tagged BT.709 full range through the system's openh264 (`cargo test -p rdx-app-linux -- --ignored the_systems_openh264`, which needs `libopenh264-7` or `openh264` installed). Building on Linux needs GTK 4's development files (`libgtk-4-dev` on Debian and Ubuntu).

## Not verified

- **Where it has run.** Only on arm64 Ubuntu 24.04 in a virtual machine with no GPU. Its tests and clippy passed there, and openh264 2.4.1 (`libopenh264-7`) decoded. Under Xvfb, a hand form opened its window, drew the background and the card's sentence through OpenGL (Mesa's software renderer), and closed on a window manager's close request. A CLI built with its pin installed it from the cache, verified it and started it for `rdx join` there; its owner ended that join with a pairing-store failure, as a hand form's join does in that machine. SIGTERM ended a hand form with status 0. On 2026-10-23 a hand form (`--lan <address> --stats`) joined a development Linux host under Xvfb in the same machine, both on openh264 2.4.1, and presented its picture at 1280x720 for 30 s (decode 0.6 to 2.9 ms).
- **Not run:**
  - a Wayland session;
  - VA-API decoding in this shell;
  - Linux hardware;
  - x86_64;
  - the 5 s close bound, because every smoke session failed before it could wait;
  - a terminal's join through the instance against a host;
  - keyboard and pointer input.
