#!/usr/bin/env python3
"""The guest datagram lane end to end in headless Chrome, on this machine only (docs/guest-latency.md,
"Trying the datagram lane locally").

    python3 scripts/ci_heavy_lock.py --limit-minutes 60 python3 scripts/datagram_lane_probe.py [--runs a,b,c,d,f,g,h]

It builds the page package (scripts/guest_pkg.sh) and the `datagram_probe` example, then for each run starts the
probe (a splice with a rig's WebTransport endpoint and a host with real H.264 video, all on 127.0.0.1) and a headless
Chrome with a fresh profile, opens the link, chooses the route on the card (runs a to d connect directly,
behind the warning; f, g and h continue in the browser, the protected route) and watches the page from outside it:

- the page's own steps through DevTools logpoints on lines of page/datagram.js and page/guest.js (found by their
  text, checked against the scripts Chrome parsed), which add nothing to the page and change none of its state;
- the decoder's outputs, the carrier's opening and closing, and the sockets the page opens, through wrappers of
  VideoDecoder, Worker, WebTransport and WebSocket installed before the page's scripts run.

The runs, each asserted:

- a: the session switches to datagrams and decodes frames that came by datagram for at least 20 s, and the host's
     guest_session line counts them (e);
- b: a carrier that cannot be reached (the probe's UDP forwarder carries nothing) leaves the session on the stream
     with fresh pictures and nothing visible changed;
- c: a 5 s UDP cut while video is on datagrams: a fresh picture on the stream within 2 s of the cut, the session
     alive, and datagrams again after the retry wait; the host's line counts the fallback (e);
- d: an older host (its seat's x-rdx-lane header dropped): today's session, and no carrier? answered with a carrier;
- f: the protected route (the default) with a lane on offer: the page never asks carrier?, makes no WebTransport,
     keeps fresh pictures on the stream, and the host's line counts no attempt;
- g: the protected route, with the host's bytes toward the splice paused mid-frame by the probe's --stall (a
     stalling network): the page offers "Connect directly…" only after two stalls (never before the second, within
     a few seconds of the last), asks nothing and makes no WebTransport until it is pressed, shows the warning card
     with "Use the protected route" focused, and on "Connect directly" asks carrier? on the same, only WebSocket,
     switches to datagrams and decodes only them for 10 s; the host's line counts the attempt (e);
- h: the same stalls, the offer pressed and then declined with Escape: the card and the control go and the control
     does not return through the stalls that follow; carrier? is never asked, no WebTransport is made, the page
     keeps its one WebSocket and fresh pictures, and the host's line counts no attempt.

Run it under the heavy lock: Chrome, the probe and the builds load the Mac, and this script runs its builds itself,
so it must not take the lock again. It never shows a window, never touches an installed RDX, and reaches nothing
outside 127.0.0.1. The link it opens carries its secret: it is never printed or written anywhere.
"""

import argparse
import asyncio
import base64
import json
import math
import os
import re
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import time
import urllib.request
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PAGE = ROOT / "crates" / "rdx-guest-link" / "page"
CHROME = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
WINDOW = "1280,800"
PROTECTED_BUTTON = "Continue in browser"
UNPROXIED_BUTTON = "Connect directly…"
CONFIRM_BUTTON = "Connect directly"
DIRECT, PROTECTED = "direct", "protected"
FPS = 60
# The page's retry wait after a fallback (page/datagram.js RETRY_FIRST_MS).
RETRY_FIRST_S = 10
LINK_WAIT_S = 30
SUMMARY_WAIT_S = 15
# The page's wait between two chunks of a frame that makes a stall (the mid-session offer's rule), and how soon after
# the last stall the offer must show: the page only has to count the stalls it was shown and draw the control.
PAGE_STALL_MS = 500
OFFER_LAG_MS = 4000
OFFER_LABEL = "Connect directly…"
DIALOG_NAME = "Connect directly?"
DECLINE_BUTTON = "Use the protected route"
# The control, only when it is drawn (inside the chrome, with a box), else null.
OFFER_BUTTON = ("(() => { const b = document.querySelector('div.chrome button.route-offer'); "
                "return b && b.getClientRects().length > 0 ? b : null; })()")
# The card the page shows, as a person meets it: its accessible name, its buttons in order, and what has focus.
DIALOG = ("(() => { const d = [...document.querySelectorAll('[role=\"dialog\"]')]"
          ".find((e) => e.getClientRects().length > 0); if (!d) return null; "
          "const labelled = (d.getAttribute('aria-labelledby') || '').split(/\\s+/)"
          ".map((id) => document.getElementById(id)?.textContent.trim()).filter(Boolean).join(' '); "
          "return JSON.stringify({ name: d.getAttribute('aria-label') || labelled, "
          "buttons: [...d.querySelectorAll('button')].map((b) => b.textContent.trim()), "
          "focus: document.activeElement?.textContent.trim() ?? null }); })()")


@dataclass(frozen=True)
class Stall:
    """The probe's --stall: pauses of the host's bytes toward the splice, each landing inside a frame."""
    at_s: float
    length_ms: int
    count: int
    every_ms: int

    def flags(self) -> list[str]:
        return ["--stall", f"{self.at_s},{self.length_ms},{self.count},{self.every_ms}"]


# The first stall is due 14 s after the host's seat connects, which is before Chrome has the page up (a few seconds)
# plus the session's own start (a few more): a stall inside the first second of a session says nothing, and the run
# checks the session was already showing. 800 ms is over the page's 500 ms with room for the proxy's own delay and
# short enough that nothing else (the session's silence watch) takes it for a dead link. Stalls are 3 s apart, so
# two of them fall well inside the page's 60 s.
# g: five stalls, all over by 14 + 12 s, so that the lane that follows the press runs on a network that has stopped
# stalling. Each begins after a whole chunk message of a frame (the probe reads the WebSocket framing), so the page
# sees a frame stop between two chunks every time; the page needs two, and three more are margin.
G_STALL = Stall(at_s=14, length_ms=800, count=5, every_ms=3000)
# h: seven, the last at 14 + 18 s, so that at least four come after the offer is shown and declined (about 17.5 s).
H_STALL = Stall(at_s=14, length_ms=800, count=7, every_ms=3000)


class RunFailed(AssertionError):
    pass


# ---------------------------------------------------------------------------------------------
# A WebSocket client for DevTools, on asyncio and nothing else.

class Socket:
    def __init__(self, reader, writer):
        self._reader = reader
        self._writer = writer

    @classmethod
    async def connect(cls, url: str) -> "Socket":
        match = re.fullmatch(r"ws://127\.0\.0\.1:(\d+)(/.*)", url)
        if not match:
            raise RunFailed("DevTools offered a socket that is not on 127.0.0.1")
        reader, writer = await asyncio.open_connection("127.0.0.1", int(match.group(1)), limit=1 << 26)
        key = base64.b64encode(os.urandom(16)).decode()
        writer.write((f"GET {match.group(2)} HTTP/1.1\r\nHost: 127.0.0.1:{match.group(1)}\r\nUpgrade: websocket\r\n"
                      f"Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n").encode())
        await writer.drain()
        head = await reader.readuntil(b"\r\n\r\n")
        if b" 101 " not in head.split(b"\r\n", 1)[0]:
            raise RunFailed("DevTools refused the socket")
        return cls(reader, writer)

    async def send(self, text: str) -> None:
        payload = text.encode()
        mask = os.urandom(4)
        length = len(payload)
        if length < 126:
            head = struct.pack("!BB", 0x81, 0x80 | length)
        elif length < 1 << 16:
            head = struct.pack("!BBH", 0x81, 0x80 | 126, length)
        else:
            head = struct.pack("!BBQ", 0x81, 0x80 | 127, length)
        masked = bytes(byte ^ mask[at % 4] for at, byte in enumerate(payload))
        self._writer.write(head + mask + masked)
        await self._writer.drain()

    async def receive(self) -> str:
        """The next whole text message; pings are answered, a close ends the socket."""
        parts = []
        while True:
            first, second = await self._reader.readexactly(2)
            length = second & 0x7F
            if length == 126:
                (length,) = struct.unpack("!H", await self._reader.readexactly(2))
            elif length == 127:
                (length,) = struct.unpack("!Q", await self._reader.readexactly(8))
            payload = await self._reader.readexactly(length)
            opcode = first & 0x0F
            if opcode == 0x8:
                raise ConnectionError("DevTools closed the socket")
            if opcode == 0x9:
                self._writer.write(struct.pack("!BB", 0x8A, 0x80 | len(payload)) + b"\0\0\0\0" + payload)
                continue
            if opcode in (0x1, 0x0):
                parts.append(payload)
            if first & 0x80 and opcode in (0x1, 0x0):
                return b"".join(parts).decode()

    def close(self) -> None:
        self._writer.close()


class Cdp:
    def __init__(self, socket: Socket):
        self._socket = socket
        self._ident = 0
        self._pending = {}
        self._handlers = {}
        self._reader = asyncio.create_task(self._read())

    def on(self, method: str, handler) -> None:
        self._handlers.setdefault(method, []).append(handler)

    async def _read(self) -> None:
        try:
            while True:
                message = json.loads(await self._socket.receive())
                if "id" in message:
                    future = self._pending.pop(message["id"], None)
                    if future and not future.done():
                        if "error" in message:
                            future.set_exception(RunFailed(f"DevTools: {message['error'].get('message')}"))
                        else:
                            future.set_result(message.get("result", {}))
                for handler in self._handlers.get(message.get("method"), []):
                    handler(message.get("params", {}))
        except (ConnectionError, asyncio.IncompleteReadError):
            pass
        finally:
            for future in self._pending.values():
                if not future.done():
                    future.set_exception(RunFailed("the DevTools connection closed"))

    async def send(self, method: str, params: dict | None = None, timeout: float = 30) -> dict:
        self._ident += 1
        future = asyncio.get_running_loop().create_future()
        self._pending[self._ident] = future
        await self._socket.send(json.dumps({"id": self._ident, "method": method, "params": params or {}}))
        try:
            return await asyncio.wait_for(future, timeout)
        except asyncio.TimeoutError:
            # Never the parameters: a navigation's carries the link.
            raise RunFailed(f"{method} timed out") from None

    async def evaluate(self, expression: str):
        result = await self.send("Runtime.evaluate", {"expression": expression, "returnByValue": True})
        if "exceptionDetails" in result:
            raise RunFailed(f"page exception: {result['exceptionDetails'].get('text', '?')}")
        return result.get("result", {}).get("value")

    def close(self) -> None:
        self._reader.cancel()
        self._socket.close()


# ---------------------------------------------------------------------------------------------
# What is watched in the page.

# Installed before the page's scripts: a store of events no page code reads, and wrappers of the decoder and the
# carrier that record and pass everything on unchanged.
OBSERVER = r"""(() => {
  const events = [];
  const at = () => performance.timeOrigin + performance.now();
  const store = {
    ev(kind, a = null, b = null) { events.push([at(), kind, a, b]); return false; },
    drain() { return events.splice(0); },
  };
  Object.defineProperty(globalThis, "__ddlProbe", { value: store, enumerable: false });
  const Decoder = globalThis.VideoDecoder;
  if (typeof Decoder === "function") {
    globalThis.VideoDecoder = class extends Decoder {
      constructor(init) {
        super({
          output: (frame) => { store.ev("decoded", frame.timestamp); init.output(frame); },
          error: (error) => { store.ev("decodeError", String(error && error.name)); init.error(error); },
        });
      }
    };
  }
  const OrigWorker = globalThis.Worker;
  if (typeof OrigWorker === "function") {
    globalThis.Worker = class extends OrigWorker {
      constructor(...args) {
        super(...args);
        if (String(args[0] ?? "").includes("video-worker")) {
          this.addEventListener("message", (event) => {
            const data = event && event.data;
            if (!data) return;
            if (data.type === "painted" && typeof data.frame === "number") store.ev("decoded", data.frame);
            else if (data.type === "decodeFailed") store.ev("decodeError", String(data.frame));
          });
        }
      }
    };
  }
  const Transport = globalThis.WebTransport;
  if (typeof Transport === "function") {
    globalThis.WebTransport = class extends Transport {
      constructor(url, options) {
        super(url, options);
        store.ev("wt", "made");
        this.ready.then(() => store.ev("wt", "ready"), () => store.ev("wt", "refused"));
        this.closed.then(() => store.ev("wt", "closed"), () => store.ev("wt", "failed"));
      }
    };
  }
  const Socket = globalThis.WebSocket;
  if (typeof Socket === "function") {
    globalThis.WebSocket = class extends Socket {
      constructor(...args) {
        super(...args);
        store.ev("ws", "made");
      }
    };
  }
})();"""

# (script, the line's text, lines after it, the event's expression). Each line's text is unique in its file.
LOGPOINTS = [
    ("datagram.js", "  function ask() {", 1, 'ev("ask")'),
    ("datagram.js", "  function text(data) {", 1,
     'ev("text", (() => { try { return JSON.parse(data).t; } catch (_e) { return "?"; } })())'),
    ("datagram.js", "  function opened(mine) {", 1, 'ev("opened")'),
    ("datagram.js", "  function failOpening() {", 1, 'ev("failOpening")'),
    ("datagram.js", "  function sendHello() {", 1, 'ev("hello")'),
    ("datagram.js", "  function lost(mine) {", 1, 'ev("lost", phase)'),
    ("datagram.js", "  function sendSilent(bytes) {", 1, 'ev("silent", phase)'),
    ("datagram.js", "  function endHello() {", 1, 'ev("endHello")'),
    ("datagram.js", "  function refused(reason) {", 1, 'ev("refused", reason)'),
    ("datagram.js", "  function fallback() {", 1, 'ev("fallback", counts.fallbacks + 1)'),
    ("datagram.js", "          video(frame);", 0, 'ev("frame", "datagram", frame.frame)'),
    ("guest.js", "      handOnVideo(session, step);", 0, 'ev("frame", "stream", step.frame)'),
    ("guest.js", "      session.ledger.received(number);", 0, 'ev("frame", "jpeg", number ?? null)'),
    ("guest.js", "      session.lane.answered();", 0, 'ev("answered")'),
    ("guest.js", "      session.lane.switched();", 0, 'ev("switched", step.laneFrom)'),
    ("guest.js", "      session.lane.ended(step.laneFrom !== undefined, step.laneReason);", 0,
     'ev("laneEnded", step.laneReason, step.laneFrom ?? null)'),
    ("guest.js", "function show(next) {", 1, 'ev("show", next)'),
    ("guest.js", "function transportClosed(session, event) {", 1, 'ev("transportClosed", event?.code ?? null)'),
    ("guest.js", "function startSession(replacement = false, handout = null) {", 1, 'ev("startSession", replacement)'),
]


def logpoint_lines(points=LOGPOINTS) -> list[tuple[str, int, str, str]]:
    """Each logpoint's script, 0-based line, that line's text and its condition, from the page as built."""
    found = []
    for script, text, after, expression in points:
        lines = (PAGE / script).read_text().split("\n")
        at = [number for number, line in enumerate(lines) if line == text]
        if len(at) != 1:
            raise RunFailed(f"{script}: {text.strip()!r} is on {len(at)} lines, not one")
        line = at[0] + after
        found.append((script, line, lines[line], f"globalThis.__ddlProbe?.{expression} ?? false"))
    return found


async def arm(cdp: Cdp, logpoints=LOGPOINTS, observers: tuple[str, ...] = ()) -> list[tuple[str, int, str, str]]:
    """Sets `logpoints` and installs OBSERVER, then each of `observers` after it (scripts/route_handout_probe.py's)."""
    points = logpoint_lines(logpoints)
    await cdp.send("Debugger.enable")
    for script, line, _text, condition in points:
        await cdp.send("Debugger.setBreakpointByUrl", {
            "urlRegex": rf"/{re.escape(script)}(\?.*)?$", "lineNumber": line, "condition": condition})
    for source in (OBSERVER, *observers):
        await cdp.send("Page.addScriptToEvaluateOnNewDocument", {"source": source})
    return points


# ---------------------------------------------------------------------------------------------
# The processes.

class Probe:
    """The `datagram_probe` example: its link, and every line it printed."""

    def __init__(self, binary: Path, assets: Path, extra: list[str]):
        self.process = subprocess.Popen(
            [str(binary), "--assets", str(assets), "--seconds", "600", *extra],
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, bufsize=1, start_new_session=True)
        self.lines: list[str] = []
        self.link: str | None = None
        self._reader = asyncio.get_running_loop().run_in_executor(None, self._read)

    def _read(self) -> None:
        for line in self.process.stdout:
            line = line.rstrip("\n")
            if line.startswith("page: ") and self.link is None:
                self.link = line[len("page: "):]
                line = "page: <link>"
            self.lines.append(line)

    async def wait_link(self) -> str:
        deadline = time.monotonic() + LINK_WAIT_S
        while self.link is None:
            if time.monotonic() > deadline or self.process.poll() is not None:
                raise RunFailed(f"the probe printed no link; it said: {self.lines[-5:]}")
            await asyncio.sleep(0.1)
        return self.link

    def line(self, prefix: str) -> str | None:
        return next((line for line in self.lines if line.startswith(prefix)), None)

    def stalls(self) -> list[tuple[float, float]]:
        """(from, to) in Unix ms of every stall the probe has begun."""
        return [(float(parts[2]), float(parts[3])) for parts in (line.split() for line in list(self.lines))
                if parts[:2] == ["tcp:", "stall"]]

    async def wait_line(self, prefix: str, seconds: float) -> str:
        deadline = time.monotonic() + seconds
        while (found := self.line(prefix)) is None:
            if time.monotonic() > deadline:
                raise RunFailed(f"the probe printed no {prefix.strip()!r} line in {seconds} s")
            await asyncio.sleep(0.1)
        return found

    async def stop(self) -> None:
        if self.process.poll() is None:
            os.killpg(self.process.pid, signal.SIGINT)
            try:
                await asyncio.wait_for(asyncio.get_running_loop().run_in_executor(None, self.process.wait), 20)
            except asyncio.TimeoutError:
                os.killpg(self.process.pid, signal.SIGKILL)
                self.process.wait()
        await self._reader


class Chrome:
    """Headless Chrome with a profile of its own, and DevTools on a port only it knows; `flags` go on its command
    line (scripts/route_handout_probe.py passes the one certificate key it may take)."""

    def __init__(self, scratch: Path, flags: tuple[str, ...] = ()):
        self.profile = Path(tempfile.mkdtemp(prefix="chrome-", dir=scratch))
        self.process = subprocess.Popen(
            [CHROME, "--headless=new", f"--user-data-dir={self.profile}", "--remote-debugging-port=0",
             f"--window-size={WINDOW}", "--no-first-run", "--no-default-browser-check", "--disable-sync",
             "--disable-background-networking", "--disable-component-update", "--disable-extensions",
             "--disable-background-timer-throttling", "--disable-renderer-backgrounding",
             "--disable-backgrounding-occluded-windows", "--mute-audio", *flags, "about:blank"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)

    async def page(self) -> Cdp:
        active = self.profile / "DevToolsActivePort"
        deadline = time.monotonic() + 30
        while not active.exists() or len(active.read_text().split("\n")) < 2:
            if time.monotonic() > deadline or self.process.poll() is not None:
                raise RunFailed("Chrome did not open DevTools")
            await asyncio.sleep(0.1)
        port = int(active.read_text().split("\n")[0])
        with urllib.request.urlopen(f"http://127.0.0.1:{port}/json/list", timeout=5) as reply:
            pages = [target for target in json.load(reply) if target.get("type") == "page"]
        if not pages:
            raise RunFailed("Chrome has no page")
        return Cdp(await Socket.connect(pages[0]["webSocketDebuggerUrl"]))

    def stop(self) -> None:
        if self.process.poll() is None:
            os.killpg(self.process.pid, signal.SIGTERM)
            try:
                self.process.wait(10)
            except subprocess.TimeoutExpired:
                os.killpg(self.process.pid, signal.SIGKILL)
                self.process.wait()
        shutil.rmtree(self.profile, ignore_errors=True)


# ---------------------------------------------------------------------------------------------
# One session, watched.

@dataclass
class Watch:
    cdp: Cdp
    events: list = field(default_factory=list)
    paths: dict = field(default_factory=dict)

    async def poll(self) -> None:
        for event in await self.cdp.evaluate("globalThis.__ddlProbe ? globalThis.__ddlProbe.drain() : []") or []:
            self.events.append(event)
            if event[1] == "frame" and isinstance(event[3], (int, float)):
                self.paths.setdefault(int(event[3]), event[2])

    async def until(self, test, seconds: float, what: str):
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            await self.poll()
            found = test()
            if found:
                return found
            await asyncio.sleep(0.25)
        raise RunFailed(f"no {what} within {seconds} s; the page's last steps: {self.summary_of_steps()}")

    async def now(self) -> float:
        """The page's clock (Unix ms), matching event timestamps."""
        at = await self.cdp.evaluate("performance.timeOrigin + performance.now()")
        current = float(at) if isinstance(at, (int, float)) else time.time() * 1000
        return max(current, self.events[-1][0]) if self.events else current

    async def watch(self, seconds: float) -> float:
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            await self.poll()
            await asyncio.sleep(0.25)
        await self.poll()
        return await self.now()

    def kind(self, kind: str, after: float = 0) -> list:
        return [event for event in self.events if event[1] == kind and event[0] >= after]

    def decoded(self, after: float = 0, before: float = float("inf")) -> list[tuple[float, int, str]]:
        """(time, frame, path) of every decoded picture in the window."""
        return [(at, int(frame), self.paths.get(int(frame), "?"))
                for at, kind, frame, _ in self.events if kind == "decoded" and after <= at < before]

    def summary_of_steps(self) -> list:
        return [event[1:] for event in self.events if event[1] not in ("decoded", "frame")][-12:]


def largest_gap(times: list[float], start: float, end: float, *, min_frames: int = 2) -> float:
    """Largest gap (ms) across [start, end] among frames in `times`, or inf if fewer than `min_frames`
    frames fell inside [start, end] (so a frozen 0- or 1-frame stream fails even on a short window)."""
    if end < start:
        return float("inf")
    in_window = sorted(at for at in times if start <= at <= end)
    if len(in_window) < min_frames:
        return float("inf")
    marks = [start, *in_window, end]
    return max(later - earlier for earlier, later in zip(marks, marks[1:]))


def gap_ms(gap: float) -> int | None:
    """Rounded ms for JSON reporting, or None when no finite gap was measured."""
    return round(gap) if math.isfinite(gap) else None


def check(condition: bool, what: str, numbers: dict) -> None:
    numbers[what] = bool(condition)
    if not condition:
        raise RunFailed(what)


def fields(line: str) -> dict[str, str]:
    return dict(part.split("=", 1) for part in line.split()[1:] if "=" in part)


def button_with(label: str) -> str:
    return (f"[...document.querySelectorAll('button')].find((b) => b.textContent.trim() === {json.dumps(label)} "
            "&& b.getClientRects().length > 0)")


async def wait_for_button(cdp: Cdp, label: str) -> str:
    button = button_with(label)
    deadline = time.monotonic() + 30
    while not await cdp.evaluate(f"!!({button})"):
        if time.monotonic() > deadline:
            raise RunFailed(f"no {label!r} button")
        await asyncio.sleep(0.25)
    return button


async def open_session(cdp: Cdp, link: str, route: str) -> Watch:
    watch = Watch(cdp)
    await cdp.send("Page.enable")
    await cdp.send("Runtime.enable")
    points = await arm(cdp)
    parsed = {}
    cdp.on("Debugger.scriptParsed", lambda params: parsed.setdefault(params["url"].split("?")[0].rsplit("/", 1)[-1],
                                                                       params["scriptId"]))
    await cdp.send("Page.navigate", {"url": link})
    await wait_for_button(cdp, PROTECTED_BUTTON)
    # The logpoints stand on the lines this script read; the scripts Chrome runs must have them there too.
    for script, line, text, _condition in points:
        source = (await cdp.send("Debugger.getScriptSource", {"scriptId": parsed[script]}))["scriptSource"]
        if source.split("\n")[line] != text:
            raise RunFailed(f"{script} as served differs from the checkout at line {line + 1}")
    if route == DIRECT:
        await cdp.evaluate(f"({button_with(UNPROXIED_BUTTON)}).click()")
        confirm = await wait_for_button(cdp, CONFIRM_BUTTON)
        await cdp.evaluate(f"({confirm}).click()")
    else:
        await cdp.evaluate(f"({button_with(PROTECTED_BUTTON)}).click()")
    await watch.until(lambda: watch.kind("decoded"), 30, "decoded picture")
    return watch


async def end_session(cdp: Cdp, probe: Probe) -> dict[str, str]:
    """Leaves the page, so the host's session ends, and gives its guest_session line."""
    await cdp.send("Page.navigate", {"url": "about:blank"})
    return fields(await probe.wait_line("guest_session ", SUMMARY_WAIT_S))


def visible(cdp: Cdp):
    """What the lane could change that a person sees: the page's sentence, whether the picture shows, and a card's
    buttons (which carry words; the toolbar's icon buttons carry none, and the toolbar hides itself on a timer)."""
    return cdp.evaluate("JSON.stringify({ m: document.getElementById('m')?.textContent ?? null, "
                        "picture: document.getElementById('c')?.style.visibility ?? null, "
                        "cards: [...document.querySelectorAll('button')].filter((b) => b.getClientRects().length > 0)"
                        ".map((b) => b.textContent.trim()).filter(Boolean) })")


def assert_session_alive(watch: Watch, numbers: dict, after: float) -> None:
    check(not watch.kind("transportClosed", after), "no reconnect", numbers)
    check(not [e for e in watch.kind("startSession", after) if e[2]], "no new session", numbers)
    check(not [e for e in watch.kind("show", after) if e[2] in ("ended", "refused", "reconnecting")],
          "the session was not ended", numbers)
    check(not watch.kind("decodeError"), "no decoder error", numbers)


# ---------------------------------------------------------------------------------------------
# The runs.

async def run_a(watch: Watch, probe: Probe, numbers: dict) -> None:
    switched = await watch.until(lambda: watch.kind("switched"), 20, "SWITCH to datagrams")
    switch_at, from_frame = switched[0][0], switched[0][2]
    numbers["switch_from"] = from_frame
    first = await watch.until(lambda: [d for d in watch.decoded(switch_at) if d[2] == "datagram"], 10,
                              "picture decoded from datagrams")
    start = first[0][0]
    await watch.watch(22)
    window = [at for at, _frame, path in watch.decoded(start, start + 20_000) if path == "datagram"]
    gap = largest_gap(window, start, start + 20_000)
    numbers["datagram_pictures_20s"] = len(window)
    numbers["largest_datagram_gap_ms"] = gap_ms(gap)
    numbers["stream_pictures_after_switch"] = len([d for d in watch.decoded(start) if d[2] == "stream"])
    # Item 5 of the integration notes: frame F, the SWITCH's own, reaches the decoder by datagram.
    numbers["frame_F_by_datagram"] = watch.paths.get(int(from_frame)) == "datagram"
    numbers["frame_F_decoded"] = any(frame == int(from_frame) for _at, frame, _path in watch.decoded())
    check(numbers["datagram_pictures_20s"] >= 20 * FPS // 2, "half the frame rate or better by datagram for 20 s",
          numbers)
    check(gap < 1000, "no second without a datagram picture", numbers)
    check(not watch.kind("laneEnded"), "no fallback", numbers)
    assert_session_alive(watch, numbers, 0)
    summary = await end_session(watch.cdp, probe)
    check_summary_a(summary, numbers)


def check_summary_a(summary: dict, numbers: dict) -> None:
    for name in ("dg_carrier", "dg_attempts", "dg_seconds", "dg_bytes", "dg_parity_bytes", "dg_fallbacks", "frames"):
        numbers[f"e:{name}"] = summary.get(name)
    check(summary.get("dg_carrier") == "wt", "e: dg_carrier=wt", numbers)
    check(int(summary.get("dg_attempts", 0)) >= 1, "e: dg_attempts at least 1", numbers)
    check(float(summary.get("dg_seconds", 0)) >= 20, "e: dg_seconds at least 20", numbers)
    check(int(summary.get("dg_bytes", 0)) > 0 and int(summary.get("dg_parity_bytes", 0)) > 0,
          "e: dg_bytes and dg_parity_bytes counted", numbers)


async def run_b(watch: Watch, probe: Probe, numbers: dict) -> None:
    before = await visible(watch.cdp)
    start = watch.kind("decoded")[0][0]
    await watch.until(lambda: watch.kind("failOpening"), 20, "carrier that failed to open")
    end = await watch.watch(18)
    pictures = [at for at, _frame, path in watch.decoded(start) if path in ("stream", "jpeg", "?")]
    gap = largest_gap(pictures, start, end)
    numbers["carriers_made"] = len([e for e in watch.kind("wt") if e[2] == "made"])
    numbers["carriers_ready"] = len([e for e in watch.kind("wt") if e[2] == "ready"])
    numbers["failed_opens"] = len(watch.kind("failOpening"))
    numbers["stream_pictures"] = len(pictures)
    numbers["seconds_watched"] = round((end - start) / 1000, 1)
    numbers["largest_picture_gap_ms"] = gap_ms(gap)
    check(numbers["carriers_made"] >= 1 and numbers["carriers_ready"] == 0, "a carrier was tried and never opened",
          numbers)
    check(not watch.kind("switched"), "video never left the stream", numbers)
    check(gap < 1000, "fresh pictures on the stream throughout", numbers)
    check(not [d for d in watch.decoded() if d[2] == "datagram"], "no picture by datagram", numbers)
    assert_session_alive(watch, numbers, 0)
    after = await visible(watch.cdp)
    numbers["visible_before"], numbers["visible_after"] = before, after
    check(after == before, "nothing visible changed", numbers)
    summary = await end_session(watch.cdp, probe)
    numbers["e:dg_attempts"] = summary.get("dg_attempts")
    numbers["e:dg_carrier"] = summary.get("dg_carrier")


async def run_c(watch: Watch, probe: Probe, numbers: dict) -> None:
    await watch.until(lambda: watch.kind("switched"), 20, "SWITCH to datagrams")
    cut = (await probe.wait_line("udp: cut ", 20)).split()
    begins, ends = float(cut[2]), float(cut[3])
    remaining = (begins - time.time() * 1000) / 1000
    if remaining < 2:
        raise RunFailed("the cut began before the page was on datagrams long enough to judge it")
    await watch.watch(remaining + 0.5)
    before = [d for d in watch.decoded(begins - 2000, begins) if d[2] == "datagram"]
    numbers["datagram_pictures_2s_before_cut"] = len(before)
    check(len(before) > 0, "video was on datagrams when the cut began", numbers)
    back = await watch.until(lambda: [d for d in watch.decoded(begins) if d[2] == "stream"], 10,
                             "picture on the stream after the cut")
    numbers["stream_picture_after_cut_ms"] = round(back[0][0] - begins)
    check(numbers["stream_picture_after_cut_ms"] <= 2000, "a fresh picture on the stream within 2 s of the cut",
          numbers)
    again = await watch.until(lambda: [e for e in watch.kind("switched", ends)], RETRY_FIRST_S + 20,
                              "SWITCH to datagrams again after the cut")
    numbers["switched_again_after_cut_end_ms"] = round(again[0][0] - ends)
    await watch.until(lambda: [d for d in watch.decoded(again[0][0]) if d[2] == "datagram"], 10,
                      "picture by datagram again")
    numbers["lane_ended"] = [e[2:] for e in watch.kind("laneEnded")]
    numbers["silents"] = [e[2] for e in watch.kind("silent")]
    assert_session_alive(watch, numbers, 0)
    summary = await end_session(watch.cdp, probe)
    for name in ("dg_attempts", "dg_fallbacks", "dg_seconds"):
        numbers[f"e:{name}"] = summary.get(name)
    quiet, page_quiet = (int(count) for count in summary.get("dg_fallbacks", "0/0").split("/")[:2])
    check(quiet + page_quiet >= 1, "e: the cut counted as a quiet fallback", numbers)
    check(int(summary.get("dg_attempts", 0)) >= 2, "e: at least two attempts", numbers)


async def run_d(watch: Watch, probe: Probe, numbers: dict) -> None:
    start = watch.kind("decoded")[0][0]
    await watch.until(lambda: watch.kind("text"), 15, "answer to carrier?")
    end = await watch.watch(15)
    pictures = [at for at, _frame, path in watch.decoded(start)]
    gap = largest_gap(pictures, start, end)
    numbers["asks"] = len(watch.kind("ask"))
    numbers["answers"] = [e[2] for e in watch.kind("text")]
    numbers["carriers_made"] = len([e for e in watch.kind("wt") if e[2] == "made"])
    numbers["stream_pictures"] = len(pictures)
    numbers["largest_picture_gap_ms"] = gap_ms(gap)
    check(numbers["asks"] >= 1, "the page asked carrier?", numbers)
    check("carrier" not in numbers["answers"] and "no-carrier" in numbers["answers"],
          "the relay answered no-carrier, never a carrier", numbers)
    check(numbers["carriers_made"] == 0, "no carrier opened", numbers)
    check(gap < 1000, "fresh pictures on the stream", numbers)
    assert_session_alive(watch, numbers, 0)
    summary = await end_session(watch.cdp, probe)
    numbers["e:dg_attempts"] = summary.get("dg_attempts")
    check(summary.get("dg_attempts") == "0" and summary.get("dg_carrier") == "none", "e: no attempt counted", numbers)


async def run_f(watch: Watch, probe: Probe, numbers: dict) -> None:
    start = watch.kind("decoded")[0][0]
    end = await watch.watch(15)
    pictures = [at for at, _frame, path in watch.decoded(start)]
    gap = largest_gap(pictures, start, end)
    numbers["asks"] = len(watch.kind("ask"))
    numbers["carriers_made"] = len([e for e in watch.kind("wt") if e[2] == "made"])
    numbers["stream_pictures"] = len(pictures)
    numbers["largest_picture_gap_ms"] = gap_ms(gap)
    check(numbers["asks"] == 0, "the page never asked carrier?", numbers)
    check(numbers["carriers_made"] == 0, "no WebTransport was made", numbers)
    check(gap < 1000, "fresh pictures on the stream", numbers)
    assert_session_alive(watch, numbers, 0)
    summary = await end_session(watch.cdp, probe)
    numbers["e:dg_attempts"] = summary.get("dg_attempts")
    check(summary.get("dg_attempts") == "0" and summary.get("dg_carrier") == "none", "e: no attempt counted", numbers)


async def wait_for_offer(watch: Watch, probe: Probe, numbers: dict, stall: Stall) -> float:
    """When the control first shows (Unix ms). It must not show before the first stall, nor before the second has run
    for the page's 500 ms (the page needs two), and must show within OFFER_LAG_MS of the last."""
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        await watch.poll()
        stalls = probe.stalls()  # read before the control is, so a stall seen here came first
        shown = await watch.cdp.evaluate(f"!!({OFFER_BUTTON})")
        now = time.time() * 1000
        if shown:
            check(len(stalls) >= 1, "the control did not show before the first stall", numbers)
            check(len(stalls) >= 2 and now >= stalls[1][0] + PAGE_STALL_MS - 100,
                  "the control did not show before the second stall had run", numbers)
            numbers["offer_after_second_stall_ms"] = round(now - stalls[1][0])
            return now
        if len(stalls) >= stall.count and now > stalls[-1][1] + OFFER_LAG_MS:
            raise RunFailed(f"no control within {OFFER_LAG_MS} ms of the last of {stall.count} stalls")
        await asyncio.sleep(0.25)
    raise RunFailed("no control within 60 s")


async def wait_for_stalls(watch: Watch, probe: Probe, count: int, tick=None) -> list[tuple[float, float]]:
    """Polls until the probe has begun `count` stalls, calling `tick` between polls; gives them."""
    deadline = time.monotonic() + 60
    while len(stalls := probe.stalls()) < count:
        if time.monotonic() > deadline:
            raise RunFailed(f"the probe began {len(stalls)} of {count} stalls in 60 s")
        await watch.poll()
        if tick:
            await tick()
        await asyncio.sleep(0.25)
    return stalls


async def watch_until(watch: Watch, end_ms: float, tick=None) -> float:
    while time.time() * 1000 < end_ms:
        await watch.poll()
        if tick:
            await tick()
        await asyncio.sleep(0.25)
    await watch.poll()
    return max(end_ms, await watch.now())


async def dialog(cdp: Cdp, seconds: float = 5) -> dict | None:
    """The card the page shows, once it does (None if it does not within `seconds`)."""
    deadline = time.monotonic() + seconds
    while True:
        text = await cdp.evaluate(DIALOG)
        if text or time.monotonic() > deadline:
            return json.loads(text) if text else None
        await asyncio.sleep(0.1)


async def dialog_gone(cdp: Cdp, seconds: float = 2) -> bool:
    deadline = time.monotonic() + seconds
    while await cdp.evaluate(DIALOG):
        if time.monotonic() > deadline:
            return False
        await asyncio.sleep(0.1)
    return True


async def press_escape(cdp: Cdp) -> None:
    for kind in ("keyDown", "keyUp"):
        await cdp.send("Input.dispatchKeyEvent", {"type": kind, "key": "Escape", "code": "Escape",
                                                  "windowsVirtualKeyCode": 27})


async def open_offer(watch: Watch, probe: Probe, numbers: dict, stall: Stall) -> None:
    """Both g and h: the session is showing before the first stall, the control shows as the page's rule says, nothing
    was asked or made until now, and pressing the control brings the warning card with the right name and focus."""
    first_picture = watch.kind("decoded")[0][0]
    await wait_for_offer(watch, probe, numbers, stall)
    numbers["first_stall_after_first_picture_ms"] = round(probe.stalls()[0][0] - first_picture)
    check(probe.stalls()[0][0] - first_picture >= 1000, "the session was showing before the first stall", numbers)
    control = await watch.cdp.evaluate(f"(() => {{ const b = {OFFER_BUTTON}; return b && JSON.stringify("
                                       "{ text: b.textContent.trim(), popup: b.getAttribute('aria-haspopup') }); })()")
    check(control is not None and json.loads(control) == {"text": OFFER_LABEL, "popup": "dialog"},
          f"the control reads {OFFER_LABEL!r} and has aria-haspopup=dialog", numbers)


async def press_offer(watch: Watch, numbers: dict) -> None:
    await watch.poll()
    check(not watch.kind("ask"), "carrier? was not asked before the control was pressed", numbers)
    check(not watch.kind("wt"), "no WebTransport was made before the control was pressed", numbers)
    await watch.cdp.evaluate(f"({OFFER_BUTTON}).click()")
    card = await dialog(watch.cdp)
    numbers["card"] = card
    check(card is not None and card["name"] == DIALOG_NAME, f"the card is named {DIALOG_NAME!r}", numbers)
    check(card["buttons"] == [DECLINE_BUTTON, CONFIRM_BUTTON], "the card's buttons, protected route first", numbers)
    check(card["focus"] == DECLINE_BUTTON, f"{DECLINE_BUTTON!r} has focus", numbers)
    await watch.poll()
    check(not watch.kind("ask") and not watch.kind("wt"), "opening the card asked and made nothing", numbers)


async def run_g(watch: Watch, probe: Probe, numbers: dict) -> None:
    await open_offer(watch, probe, numbers, G_STALL)
    # Leave the control unpressed until the network has stopped stalling, so the lane runs on a quiet one.
    stalls = await wait_for_stalls(watch, probe, G_STALL.count)
    await watch_until(watch, stalls[-1][1] + 1000)
    check(await watch.cdp.evaluate(f"!!({OFFER_BUTTON})"), "the control stays until it is pressed", numbers)
    await press_offer(watch, numbers)
    pressed = time.time() * 1000
    await watch.cdp.evaluate(f"({button_with(CONFIRM_BUTTON)}).click()")
    await watch.until(lambda: watch.kind("ask", pressed), 5, "carrier? asked")
    switched = await watch.until(lambda: watch.kind("switched", pressed), 20, "SWITCH to datagrams")
    first = await watch.until(lambda: [d for d in watch.decoded(switched[0][0]) if d[2] == "datagram"], 10,
                              "picture decoded from datagrams")
    start = first[0][0]
    await watch.watch(11)
    window = [at for at, _frame, path in watch.decoded(start, start + 10_000) if path == "datagram"]
    gap = largest_gap(window, start, start + 10_000)
    numbers["datagram_pictures_10s"] = len(window)
    numbers["largest_datagram_gap_ms"] = gap_ms(gap)
    numbers["carriers_ready"] = len([e for e in watch.kind("wt") if e[2] == "ready"])
    numbers["websockets"] = len(watch.kind("ws"))
    check(await dialog_gone(watch.cdp), "the card went on Connect directly", numbers)
    check(numbers["carriers_ready"] >= 1, "a carrier opened", numbers)
    numbers["stream_pictures_in_window"] = len([d for d in watch.decoded(start, start + 10_000) if d[2] != "datagram"])
    check(numbers["datagram_pictures_10s"] >= 10 * FPS // 2, "half the frame rate or better by datagram for 10 s",
          numbers)
    check(gap < 1000, "no second without a datagram picture", numbers)
    check(numbers["stream_pictures_in_window"] == 0, "every picture of the window came by datagram", numbers)
    check(not watch.kind("laneEnded"), "no fallback", numbers)
    check(numbers["websockets"] == 1, "exactly one WebSocket was opened", numbers)
    assert_session_alive(watch, numbers, 0)
    summary = await end_session(watch.cdp, probe)
    for name in ("dg_carrier", "dg_attempts", "dg_seconds"):
        numbers[f"e:{name}"] = summary.get(name)
    check(summary.get("dg_carrier") == "wt", "e: dg_carrier=wt", numbers)
    check(int(summary.get("dg_attempts", 0)) >= 1, "e: dg_attempts at least 1", numbers)


async def run_h(watch: Watch, probe: Probe, numbers: dict) -> None:
    await open_offer(watch, probe, numbers, H_STALL)
    await press_offer(watch, numbers)
    await press_escape(watch.cdp)
    declined = time.time() * 1000
    check(await dialog_gone(watch.cdp), "the card went on Escape", numbers)
    numbers["stalls_after_decline"] = H_STALL.count - len([s for s in probe.stalls() if s[0] <= declined])
    check(numbers["stalls_after_decline"] >= 2, "at least two stalls come after the decline", numbers)

    async def never_again() -> None:
        check(not await watch.cdp.evaluate(f"!!({OFFER_BUTTON})"), "the control did not return after the decline",
              numbers)

    await never_again()
    stalls = await wait_for_stalls(watch, probe, H_STALL.count, never_again)
    end = await watch_until(watch, stalls[-1][1] + OFFER_LAG_MS, never_again)
    pictures = [at for at, _frame, _path in watch.decoded(declined)]
    gap = largest_gap(pictures, declined, end)
    numbers["stream_pictures"] = len(pictures)
    numbers["largest_picture_gap_ms"] = gap_ms(gap)
    numbers["asks"] = len(watch.kind("ask"))
    numbers["carriers_made"] = len([e for e in watch.kind("wt") if e[2] == "made"])
    numbers["websockets"] = len(watch.kind("ws"))
    # A stall holds the picture for its length, and the pictures come on after it.
    check(gap < H_STALL.length_ms + 1500, "fresh pictures through the stalls", numbers)
    check(len([at for at in pictures if at > end - 2000]) > 0, "fresh pictures after the last stall", numbers)
    check(numbers["asks"] == 0, "the page never asked carrier?", numbers)
    check(numbers["carriers_made"] == 0, "no WebTransport was made", numbers)
    check(numbers["websockets"] == 1, "exactly one WebSocket was opened", numbers)
    assert_session_alive(watch, numbers, 0)
    summary = await end_session(watch.cdp, probe)
    numbers["e:dg_attempts"] = summary.get("dg_attempts")
    check(summary.get("dg_attempts") == "0" and summary.get("dg_carrier") == "none", "e: no attempt counted", numbers)


# Each run's probe flags, the route it chooses on the card, and its checks.
RUNS = {
    "a": ([], DIRECT, run_a),
    "b": (["--block-udp"], DIRECT, run_b),
    "c": (["--cut", "12,5"], DIRECT, run_c),
    "d": (["--no-lane"], DIRECT, run_d),
    "f": ([], PROTECTED, run_f),
    "g": (G_STALL.flags(), PROTECTED, run_g),
    "h": (H_STALL.flags(), PROTECTED, run_h),
}


async def one_run(name: str, binary: Path, assets: Path, scratch: Path) -> tuple[bool, dict]:
    extra, route, body = RUNS[name]
    numbers: dict = {}
    probe = Probe(binary, assets, extra)
    chrome = None
    cdp = None
    try:
        link = await probe.wait_link()
        chrome = Chrome(scratch)
        cdp = await chrome.page()
        watch = await open_session(cdp, link, route)
        await body(watch, probe, numbers)
        return True, numbers
    except RunFailed as failure:
        numbers["failed"] = str(failure)
        return False, numbers
    finally:
        if cdp:
            cdp.close()
        if chrome:
            chrome.stop()
        await probe.stop()
        numbers["probe_lines"] = [line for line in probe.lines if line.startswith(("guest_session", "udp:", "tcp:"))]


def build(scratch: Path) -> tuple[Path, Path]:
    assets = scratch / "pkg"
    subprocess.run(["scripts/guest_pkg.sh", str(assets)], cwd=ROOT, check=True)
    subprocess.run(["cargo", "build", "--locked", "-p", "rdx-guest-link", "--features", "webtransport",
                    "--example", "datagram_probe"], cwd=ROOT, check=True)
    metadata = subprocess.run(["cargo", "metadata", "--format-version", "1", "--no-deps"], cwd=ROOT, check=True,
                              capture_output=True, text=True)
    target = Path(json.loads(metadata.stdout)["target_directory"])
    return target / "debug" / "examples" / "datagram_probe", assets


async def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--runs", default="a,b,c,d,f,g,h", help="which runs, of a, b, c, d, f, g and h (e rides on a and c)")
    parser.add_argument("--scratch", type=Path, help="a folder for the build and Chrome's profiles (default: a new "
                                                     "temporary one, removed afterwards)")
    args = parser.parse_args()
    names = [name.strip() for name in args.runs.split(",") if name.strip()]
    if not names or any(name not in RUNS for name in names):
        parser.error("--runs takes a list of a, b, c, d, f, g and h")
    if not Path(CHROME).exists():
        parser.error(f"{CHROME} is not installed")
    made_scratch = args.scratch is None
    scratch = Path(tempfile.mkdtemp(prefix="datagram-lane-")) if made_scratch else args.scratch
    scratch.mkdir(parents=True, exist_ok=True)
    results = {}
    try:
        binary, assets = build(scratch)
        for name in names:
            passed, numbers = await one_run(name, binary, assets, scratch)
            results[name] = passed
            print(f"run {name}: {'PASS' if passed else 'FAIL'} {json.dumps(numbers)}", flush=True)
    finally:
        if made_scratch:
            shutil.rmtree(scratch, ignore_errors=True)
    return 0 if results and all(results.values()) else 1


if __name__ == "__main__":
    sys.exit(asyncio.run(main()))
