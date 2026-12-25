# rdx-term

`rdx-term tmux-rpc --protocol 2` is the Rust replacement for the phone app's Node helper
(`apps/ios/StdioHelper`, `stdio-helper tmux-rpc --protocol 2`). It drives the user's own
default tmux server and speaks the same "stdio-tmux" version 2 NDJSON frames over stdin and
stdout (`apps/ios/StdioHelper/PROTOCOL.md`), so the Swift client (`TmuxHelperClient.swift`)
does not change.

This is the first step of the port. The wire protocol and the pieces the runtime calls
are here and tested. The runtime serves discovery, pane capture and the two resizes.
**The current iOS app will not attach to it yet**: see "Gap against the Swift client" below.

## Use

```sh
rdx-term tmux-rpc --protocol 2
```

Any other command line exits with status 2. The binary runs on Unix hosts (macOS, Linux);
elsewhere it says so and exits 2. It finds `tmux` on `PATH`, or at `RDX_TERM_TMUX` (the
tests use this for a stand-in). `TMUX` and `TMUX_PANE` are removed from every tmux command,
so an inherited pane never chooses the server, and no socket path is taken from the client.

Diagnostics on stderr name an error code only, never pane bytes, paths, host or user names.
Error frames carry fixed sentences, not tmux's stderr.

## Layout

| Module | What it holds | Ported from |
| --- | --- | --- |
| `protocol` | Typed frames (serde), request parsing with the Node helper's codes, request ids and refusal order, limits | `tmuxProtocolV2.ts` |
| `version` | `tmux -V` parsing and the 3.6 floor | the Node helper's floor |
| `topology` | `list-panes -a` format and parser: workspaces, tabs, panes, linked tabs | `parseDefaultTopologyV2` |
| `replay` | Bounded `pane_capture` (newest rows within a byte bound) | `boundedPaneCapture` |
| `server` | Server identity and `server_epoch` (same SHA-256 construction) | `tmuxServerEpoch` |
| `command` | Octal-escaped guarded command lines, the server guard format | `encodeTmuxCommand`, `socketGuardFormat` |
| `tmux`, `socket` (Unix) | Bounded, timed tmux runner; default-server lookup and socket ownership checks | `runProcess`, `resolveDefaultTmuxServer`, `inspectOwnedTmuxSocket` |
| `runtime` (Unix) | The request loop and discovery session | `runTmuxRPCV2`, `DefaultTmuxRPCSession` (part) |

## What is ported

Requests the runtime serves, with the Node helper's frames and order:

| Request | Behaviour |
| --- | --- |
| `attach` | Ready frame first, then discovery: resolves the default server without starting one, validates the socket (owned, not world-accessible, private parent, unchanged while read), installs the lifetime and nonce options set-if-absent, and answers with a request-correlated snapshot. No server gives an empty snapshot. `accept_pane_reset_chunks` is parsed and has no effect yet. |
| `refresh` | Request-correlated snapshot within the current epoch. |
| polling | Every second; an unsolicited snapshot only when the topology changed. A server that ends or is replaced is announced with `server_ended` on its old epoch, then the epoch rotates. |
| `pane_capture` | `capture-pane -p -S -<line_count>`, bounded to 512 KiB of the newest rows. |
| `pane_resize` | `resize-pane -L/-R/-U/-D`, then a result and an authoritative snapshot. |
| `window_resize` | `resize-window` on the pane's tab, then a result and an authoritative snapshot. |

Every mutation and capture runs through tmux `if-shell -F` with a check of both server
options, and the default server is re-resolved before and after it, as the Node helper does.
Repeated request ids (last 4,096), requests before `attach`, a second `attach`, stale epochs,
an oversized or non-UTF-8 request line (fatal) are refused with the Node helper's codes.
A queue past 256 lines or 8 MiB ends the helper with fatal `too_many_requests` (an error
frame, then `rdx-term tmux-rpc: too_many_requests` on stderr, exit 1). A stdout write that
does not finish within 10 seconds ends it with `output_timeout` on stderr and exit 1, and
no frame, because stdout is the stream that stalled.

Every other known request type is refused as `unsupported_request` ("rdx-term does not serve
this request type yet"), with its request id.

## What is not ported

- **Pane streaming**: `pane_select`, `pane_deselect`, `pane_input`, `pane_paste`,
  `client_resize`, `client_resize_release`, pane resets (single and chunked), `pane_output`,
  subscriptions, pause recovery. The control-mode parser, the pane replay builder, UTF-8
  tail tracking and the reserved-sequence filter move to the pane-streaming PR. They are
  not in this crate.
- **Mutations**: workspace, tab and pane create, rename, close, close-others, zoom, layout,
  swap, move, break, link, respawn, synchronize, native title.
- **Agent bindings**: the Node helper's binding registry is not ported, so every pane has
  `"bindings": []` and no snapshot carries `orphaned_bindings`.
- **Durable revision ranges**: revisions start at the clock (milliseconds times 1,000) and
  never go below the previous revision in this process; the Node helper also reserved ranges
  in its runtime directory so a restart with a clock moved backwards cannot repeat revisions.

## Gap against the Swift client

`TmuxHelperClient.swift` refuses a helper at attach (`incompatibleProtocol`) unless the ready
frame lists every one of its `requiredFeatures`. The ready frame lists only what is served:

```
workspaces, tabs, panes, pane_resize, window_resize, pane_capture
```

| Required by the client | Served |
| --- | --- |
| `workspaces`, `tabs`, `panes`, `pane_resize`, `pane_capture` | yes |
| `pane_output`, `pane_deselect`, `pane_input`, `pane_paste` | no (pane streaming) |
| `agent_bindings` | no (binding registry) |
| `workspace_create`, `workspace_rename`, `workspace_close`, `tab_create`, `tab_rename`, `tab_close`, `pane_create`, `pane_rename`, `pane_close`, `pane_zoom_toggle`, `tab_layout`, `pane_swap`, `tab_swap`, `pane_move`, `pane_break`, `tab_move`, `tab_link`, `pane_respawn`, `pane_close_others`, `tab_close_others`, `workspace_close_others`, `tab_synchronize`, `pane_native_title` | no (mutations) |

5 of the client's 33 required features are served. Optional ones it reads when present
(`pane_reset_chunks`, `configurable_scrollback`, `client_resize`) are not advertised either.
The app pairs protocol v2 with an exact Node helper release (`PROTOCOL.md`, "Compatibility
policy"); this binary reports its crate version as `helper_version`, which no app build pins.

## tmux versions

The floor is **tmux 3.6**, the same minimum the Node helper required. A tmux below 3.6,
including 3.5a and 3.2, or output that is not a version, gets a ready frame with no
features and `tmux_version_unsupported` at attach. A missing tmux gets `tmux_not_found`.
`tmux X.Y`, an optional patch letter (`3.6a`), `next-X.Y` and `X.Y-rcN` are read. Other
forms (for example `openbsd-7.5`) are refused. Requests this binary serves (`list-panes`,
`capture-pane`, `resize-pane`, `resize-window`, `if-shell`) need no tmux newer than 3.6.

Control-mode flow control and the cursor formats `cursor_shape` and `cursor_blinking` are
not served. They move with pane streaming. The cursor formats are why the floor is 3.6.
A tmux that lacks them is refused. On tmux 3.5a those two formats expand to nothing. That
check was recorded earlier and was not rerun here.

## Other differences from the Node helper

- A `cwd` of `~` or `~/...` is refused when `HOME` is unset or relative (the Node helper fell
  back to the user database). No served request takes a `cwd`.
- `device` and `inode` enter the epoch as exact decimals; the Node helper used JavaScript
  numbers, which lose precision above 2^53, so the two helpers can give one server different
  epochs. A client treats that as a replaced server.
- A request holding a lone UTF-16 surrogate escape is refused as `invalid_json`; JavaScript
  accepted it.

## Tests

```sh
cargo test --locked -p rdx-term                       # everything but the live tmux tests
cargo test --locked -p rdx-term --test rpc -- --ignored  # live tmux tests
cargo clippy --locked -p rdx-term --all-targets -- -D warnings
```

`tests/fixtures/` holds frames and requests taken from `PROTOCOL.md`, plus the tmux stand-ins
the rpc tests spawn. Every fixture frame must read and write back byte for byte. The tests
do not write those programs. A file still open for write cannot be executed on Linux. The
live tests start their own tmux server under a private `TMUX_TMPDIR` in the system temporary
directory and kill it afterwards, so they never touch the user's default server. `cargo test`
leaves them ignored. Forcing them (`--ignored` or `--include-ignored`) fails each one when
tmux is missing or older than 3.6, saying which.
