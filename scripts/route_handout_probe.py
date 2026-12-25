#!/usr/bin/env python3
"""The guest link's direct route in headless Chrome, on this machine only (docs/guest-latency.md, "Trying the direct
route locally"; docs/superpowers/specs/2026-11-23-guest-route-handout-design.md §9.9 and §14).

    python3 scripts/ci_heavy_lock.py --limit-minutes 60 python3 scripts/route_handout_probe.py [--runs csp]

It builds the page package and the `datagram_probe` example as scripts/datagram_lane_probe.py does, starts the
example's rig (`--route`: a protected relay that hands out the direct route, the direct machine it names, a plain relay,
a TLS front with a self-signed certificate for 127.0.0.1 before each, and a host with real H.264 video) and a headless
Chrome with a fresh profile that takes that one certificate's key (--ignore-certificate-errors-spki-list), nothing else.

The runs, each asserted:

- csp: §14 point 1 without the page's own code (the page's scripts are blocked, so nothing of it runs). The protected
  relay's page root is served with exactly the handout policy and says data-route="handout" data-rig="1"; from that
  document, the guest's handout is asked with fetch, a WebSocket to the IP-literal authority opens over wss, takes the
  guest's ticket as its first message and is not closed (no 4001, no 4004: the host's own dial sat down in the same
  handout), while a ticket of zeros is closed with 4001; a WebTransport session to the direct machine's IP-literal
  endpoint, with its self-signed certificate by serverCertificateHashes and a carrier token the probe's own guest was
  handed on the direct route, becomes ready, and a bogus token is refused by the endpoint with no policy violation.
  The control: from the plain relay's page (the same package, on https too, with today's policy) the same WebSocket
  and WebTransport are blocked by its connect-src, each with a securitypolicyviolation, and the direct machine's front
  sees no connection.

The page's own route (§9.9), each run checking first that nothing was asked or dialled before the choice:

- default: "Continue in browser": no handout asked, one socket, to the protected relay, no carrier? and no carrier,
  fresh pictures, no indicator; the host's line says route=proxied.
- direct: "Connect directly…" then "Connect directly": one POST ?side=handout answered 200, one socket, to the direct
  machine's authority, whose first message is 185 bytes; the session switches to datagrams and decodes them at half
  the frame rate or better for 10 s; "Connected directly" and "Use the protected route" are shown; route=unproxied,
  dg_carrier=wt.
- blocked (--block-direct): the direct socket never opens, the page falls back once to one protected socket, says W1,
  shows no indicator, asks no carrier? and makes no carrier, with fresh pictures; route=proxied.
- no-host (--no-direct-host): the direct socket opens and sends its ticket, is closed 4004 after NO_HOST_WAIT, and the
  page falls back as in blocked; route=proxied.
- reconnect: a dropped direct socket (closed under the page) and then Disconnect and Reconnect each ask a new handout
  and dial the direct machine with a different ticket; three sessions with route=unproxied.
- switch: "Use the protected route" in a direct session opens one socket to the protected relay without a handout,
  takes the indicator and the switch away, and its session asks no carrier?; route=unproxied, then route=proxied.
- shots, shots-fallback (only with --shots DIR): pictures at 1280x800 and 390x844 of the first card, the warning card,
  a direct session and a fallen-back one, and dialogs.json with what Chrome's accessibility tree says of each.

Run it under the heavy lock, as the lane's probe. It never shows a window, never touches an installed RDX, and reaches
nothing outside 127.0.0.1. Neither the link, which carries its secret, nor a ticket or token is printed or written.
"""

import argparse
import asyncio
import json
import os
import signal
import subprocess
import sys
import tempfile
import time
import shutil
from pathlib import Path

import datagram_lane_probe as lane
from datagram_lane_probe import RunFailed, check

HANDOUT_POLICY = ("default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; "
                  "img-src blob:; worker-src 'self'; connect-src 'self' wss: https:; "
                  "base-uri 'none'; form-action 'none'; frame-ancestors 'none'")
PLAIN_POLICY = HANDOUT_POLICY.replace("connect-src 'self' wss: https:", "connect-src 'self'")
HANDOUT_ROOT = '<html lang="en" data-route="handout" data-rig="1">'
PLAIN_ROOT = '<html lang="en">'
# Longer than the direct machine's NO_HOST_WAIT (5 s), which closes a guest whose host did not sit down in its
# handout with 4004: a socket still open after it was paired.
HOLD_MS = 7000
ROUTE_CLOSE_TICKET = 4001
TICKET_BYTES = 185
CARRIER_WAIT_S = 30
# A token of the right length that the endpoint never handed out.
BOGUS_TOKEN = "A" * 43


class RouteProbe:
    """The example's rig: its addresses, its link, its guest's carrier answer, and every other line it printed."""

    def __init__(self, binary: Path, assets: Path, extra: list[str]):
        self.process = subprocess.Popen(
            [str(binary), "--assets", str(assets), "--seconds", "600", "--route", *extra],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, bufsize=1,
            start_new_session=True)
        self.lines: list[str] = []
        self.said: dict[str, str] = {}
        self.carrier: dict | None = None
        self._reader = asyncio.get_running_loop().run_in_executor(None, self._read)

    def _read(self) -> None:
        for line in self.process.stdout:
            line = line.rstrip("\n")
            name, _, value = line.partition(": ")
            if name in ("page", "direct", "plain", "spki") and name not in self.said:
                self.said[name] = value
                line = f"{name}: <link>" if name == "page" else line
            elif name == "carrier" and self.carrier is None:
                self.carrier = json.loads(value)
                line = f"carrier: {self.carrier.get('t')}"
            self.lines.append(line)

    async def ready(self) -> None:
        deadline = time.monotonic() + lane.LINK_WAIT_S
        while "page" not in self.said:
            if time.monotonic() > deadline or self.process.poll() is not None:
                raise RunFailed(f"the rig printed no link; it said: {self.lines[-5:]}")
            await asyncio.sleep(0.1)

    def command(self, text: str) -> None:
        self.process.stdin.write(text + "\n")
        self.process.stdin.flush()

    def fronts(self, name: str, kind: str) -> int:
        return len([line for line in list(self.lines) if line.startswith(f"front: {name} {kind} ")])

    async def wait_carrier(self) -> dict:
        deadline = time.monotonic() + CARRIER_WAIT_S
        while self.carrier is None:
            failed = [line for line in self.lines if line.startswith("guest: failed")]
            if failed or time.monotonic() > deadline:
                raise RunFailed(f"the rig's guest was handed no carrier: {failed or self.lines[-5:]}")
            await asyncio.sleep(0.1)
        return self.carrier

    async def stop(self) -> None:
        if self.process.poll() is None:
            try:
                self.process.stdin.close()
            except BrokenPipeError:
                pass
            os.killpg(self.process.pid, signal.SIGINT)
            try:
                await asyncio.wait_for(asyncio.get_running_loop().run_in_executor(None, self.process.wait), 20)
            except asyncio.TimeoutError:
                os.killpg(self.process.pid, signal.SIGKILL)
                self.process.wait()
        await self._reader


async def evaluate(cdp: lane.Cdp, expression: str, timeout: float = 40):
    """An expression whose promise is awaited, by value."""
    result = await cdp.send("Runtime.evaluate", {"expression": expression, "awaitPromise": True,
                                                 "returnByValue": True}, timeout)
    if "exceptionDetails" in result:
        details = result["exceptionDetails"]
        raise RunFailed(f"page exception: {details.get('exception', {}).get('description') or details.get('text')}")
    return result.get("result", {}).get("value")


class Document:
    """A document loaded with every script of it blocked, and its own response: status, headers and root line."""

    def __init__(self, cdp: lane.Cdp):
        self.cdp = cdp
        self.response: dict | None = None
        self.blocked: list[str] = []
        self._request = None
        cdp.on("Network.responseReceived", self._received)
        cdp.on("Network.loadingFailed", self._failed)

    def _received(self, params: dict) -> None:
        if params.get("type") == "Document":
            self._request = params["requestId"]
            self.response = params["response"]

    def _failed(self, params: dict) -> None:
        if params.get("blockedReason"):
            self.blocked.append(params.get("type", "?"))

    @classmethod
    async def ready(cls, cdp: lane.Cdp) -> "Document":
        await cdp.send("Network.enable")
        await cdp.send("Page.enable")
        await cdp.send("Runtime.enable")
        await cdp.send("Network.setBlockedURLs", {"urls": ["*.js", "*.wasm"]})
        return cls(cdp)

    async def load(self, url: str) -> dict:
        """Loads `url` (never printed: the page's carries the link) and gives what it was served."""
        self.response, self.blocked = None, []
        await self.cdp.send("Page.navigate", {"url": url})
        deadline = time.monotonic() + 15
        while self.response is None or await self.cdp.evaluate("document.readyState") != "complete":
            if time.monotonic() > deadline:
                raise RunFailed("the document did not load")
            await asyncio.sleep(0.1)
        body = (await self.cdp.send("Network.getResponseBody", {"requestId": self._request}))["body"]
        headers = {name.lower(): value for name, value in self.response["headers"].items()}
        return {
            "status": self.response["status"],
            "csp": headers.get("content-security-policy"),
            "root": next((line for line in body.split("\n") if line.startswith("<html")), None),
            "protocol": self.response.get("protocol"),
            "secure": self.response.get("securityState"),
            "scripts_blocked": len(self.blocked),
        }


# Every connection's events in the document, and the policy violations it reported. `__u4` holds nothing of the page's.
WATCH = r"""(() => {
  if (globalThis.__u4) return;
  const store = { violations: [] };
  document.addEventListener("securitypolicyviolation", (e) => store.violations.push(
    { uri: e.blockedURI, directive: e.effectiveDirective, disposition: e.disposition }));
  Object.defineProperty(globalThis, "__u4", { value: store });
})()"""

# A WebSocket to `url`, sending `first` (bytes) once it opens, watched for `hold` ms; then closed.
SOCKET = r"""async (url, first, hold) => {
  const start = performance.now();
  const at = () => Math.round(performance.now() - start);
  const events = [];
  let ws;
  try { ws = new WebSocket(url); } catch (e) { return { threw: `${e.name}: ${e.message}`, events }; }
  ws.binaryType = "arraybuffer";
  ws.onopen = () => { events.push(["open", at()]); if (first) { ws.send(first); events.push(["sent", at(), first.length]); } };
  ws.onerror = () => events.push(["error", at()]);
  ws.onclose = (e) => events.push(["close", at(), e.code]);
  ws.onmessage = (e) => events.push(["message", at(), typeof e.data === "string" ? "text" : e.data.byteLength]);
  await new Promise((done) => setTimeout(done, hold));
  const state = ws.readyState;
  if (state === WebSocket.OPEN) ws.close(1000);
  return { state, events };
}"""

# A WebTransport session to `url`, with `hash` (hex) as its one certificate hash: whether it became ready.
TRANSPORT = r"""async (url, hash) => {
  const value = Uint8Array.from(hash.match(/../g), (pair) => parseInt(pair, 16));
  let wt;
  try {
    wt = new WebTransport(url, { serverCertificateHashes: [{ algorithm: "sha-256", value }] });
  } catch (e) { return { threw: `${e.name}: ${e.message}` }; }
  const said = (e) => `refused: ${e?.name} source=${e?.source ?? "-"} ${e?.message ?? ""}`.trim();
  const ready = await Promise.race([wt.ready.then(() => "ready", said),
                                   new Promise((done) => setTimeout(() => done("timeout"), 10000))]);
  if (ready === "ready") { wt.close({ closeCode: 0, reason: "" }); }
  return { ready };
}"""


def call(function: str, *arguments) -> str:
    return f"({function})({', '.join(json.dumps(argument) for argument in arguments)})"


async def connect(cdp: lane.Cdp, function: str, *arguments) -> dict:
    await cdp.evaluate(WATCH)
    before = len(await cdp.evaluate("globalThis.__u4.violations") or [])
    result = await evaluate(cdp, call(function, *arguments))
    after = await cdp.evaluate("globalThis.__u4.violations") or []
    result["violations"] = after[before:]
    return result


# The guest's handout, asked from the document as the page asks it (§9.3 step 1): the answer's form, and the guest's
# ticket as bytes, kept in the document and never returned.
ASK = r"""(async () => {
  const id = location.pathname.split("/")[2];
  const asked = await fetch(`/g/${id}?side=handout`, { method: "POST", headers: { "x-rdx-route": "1" },
    cache: "no-store", credentials: "omit", redirect: "error", referrerPolicy: "no-referrer" });
  const body = await asked.json();
  const text = String(body.ticket ?? "");
  const base64 = text.replace(/-/g, "+").replace(/_/g, "/") + "=".repeat((4 - (text.length % 4)) % 4);
  const ticket = Uint8Array.from(atob(base64), (c) => c.charCodeAt(0));
  globalThis.__u4.ticket = ticket;
  globalThis.__u4.id = id;
  return { status: asked.status, type: asked.headers.get("content-type"), t: body.t, authority: body.authority,
           ticket_chars: text.length, ticket_bytes: ticket.length, side: ticket[16] };
})()"""


async def run_csp(rig: RouteProbe, cdp: lane.Cdp, numbers: dict) -> None:
    numbers["chrome"] = (await cdp.send("Browser.getVersion"))["product"]
    direct = rig.said["direct"]
    document = await Document.ready(cdp)

    served = await document.load(rig.said["page"])
    numbers["handout_page"] = served
    check(served["status"] == 200, "the handout page is served", numbers)
    check(served["csp"] == HANDOUT_POLICY, "the handout page's policy is exactly the handout policy", numbers)
    check(served["root"] == HANDOUT_ROOT, "the handout page's root says data-route=handout data-rig=1", numbers)
    check(served["scripts_blocked"] >= 1, "the page's own scripts were blocked", numbers)
    check(await evaluate(cdp, "document.querySelectorAll('button').length") == 0, "none of the page's code ran",
          numbers)

    await cdp.evaluate(WATCH)
    # The host dials the direct machine as soon as the relay hands its ticket out, before the page's answer.
    plain_before = rig.fronts("direct", "plain")
    asked = await evaluate(cdp, ASK)
    numbers["ask"] = asked
    check(asked["status"] == 200 and asked["t"] == "handout", "the handout ask is answered with a handout", numbers)
    check(asked["authority"] == direct, "the authority is the direct machine's IP literal", numbers)
    check(asked["ticket_bytes"] == TICKET_BYTES and asked["side"] == 2, "the guest's ticket is 185 bytes, side 2",
          numbers)

    url = f"wss://{direct}/g/{{id}}?side=guest"
    tls_before = rig.fronts("direct", "tls")
    socket = await evaluate(cdp, f"({SOCKET})(`{url}`.replace('{{id}}', __u4.id), __u4.ticket, {HOLD_MS})")
    socket["violations"] = await cdp.evaluate("globalThis.__u4.violations")
    numbers["direct_socket"] = socket
    numbers["direct_front"] = {"tls": rig.fronts("direct", "tls") - tls_before,
                               "plain": rig.fronts("direct", "plain") - plain_before}
    kinds = [event[0] for event in socket["events"]]
    check(kinds[:2] == ["open", "sent"], "the WebSocket to the IP-literal authority opened and sent the ticket first",
          numbers)
    check(socket["state"] == 1 and "close" not in kinds,
          f"still open after {HOLD_MS} ms: neither 4001 nor 4004, so ticket and handout were taken", numbers)
    check(not socket["violations"], "no policy violation on the handout page", numbers)
    check(numbers["direct_front"]["tls"] >= 1, "the direct machine's front took the browser's TLS", numbers)
    check(numbers["direct_front"]["plain"] >= 1, "the host's own dial reached the direct machine", numbers)

    zeros = await evaluate(cdp, f"({SOCKET})(`{url}`.replace('{{id}}', __u4.id), new Uint8Array({TICKET_BYTES}), 3000)")
    numbers["zero_ticket_socket"] = zeros
    closes = [event for event in zeros["events"] if event[0] == "close"]
    check(bool(closes) and closes[0][2] == ROUTE_CLOSE_TICKET, "a ticket of zeros is closed with 4001", numbers)

    rig.command("carrier")
    carrier = await rig.wait_carrier()
    numbers["carrier_answer"] = {key: carrier.get(key) for key in ("t", "url", "max")} | {
        "cert_sha256": "cert_sha256" in carrier}
    check(carrier.get("t") == "carrier" and "cert_sha256" in carrier,
          "the rig's guest on the direct route was handed a carrier with the endpoint's certificate hash", numbers)
    check(carrier["url"].startswith("https://127.0.0.1:"), "the carrier is at an IP-literal https authority", numbers)
    transport = await connect(cdp, TRANSPORT, f"{carrier['url']}/{carrier['token']}", carrier["cert_sha256"])
    numbers["transport"] = transport
    check(transport.get("ready") == "ready", "the WebTransport session to the IP literal became ready", numbers)
    check(not transport["violations"], "no policy violation for the WebTransport session", numbers)
    bogus = await connect(cdp, TRANSPORT, f"{carrier['url']}/{BOGUS_TOKEN}", carrier["cert_sha256"])
    numbers["transport_bogus_token"] = bogus
    check(str(bogus.get("ready")).startswith("refused") and not bogus["violations"],
          "a bogus token is refused by the endpoint, not by the policy", numbers)
    rig.command("end")

    plain_served = await document.load(f"{rig.said['plain']}/g/{asked_id(rig)}")
    numbers["plain_page"] = plain_served
    check(plain_served["status"] == 200, "the plain page is served", numbers)
    check(plain_served["csp"] == PLAIN_POLICY, "the plain page's policy is today's", numbers)
    check(plain_served["root"] == PLAIN_ROOT, "the plain page's root names no route", numbers)
    tls_before = rig.fronts("direct", "tls")
    blocked_socket = await connect(cdp, SOCKET, url.replace("{id}", asked_id(rig)), None, 3000)
    numbers["plain_socket"] = blocked_socket
    numbers["plain_socket_front_tls"] = rig.fronts("direct", "tls") - tls_before
    check("open" not in [event[0] for event in blocked_socket.get("events", [])], "the plain page's WebSocket never opened",
          numbers)
    check([v["directive"] for v in blocked_socket["violations"]] == ["connect-src"]
          and blocked_socket["violations"][0]["uri"].startswith(f"wss://{direct}"),
          "the plain page's WebSocket was blocked by connect-src", numbers)
    check(numbers["plain_socket_front_tls"] == 0, "and never reached the direct machine", numbers)
    blocked_transport = await connect(cdp, TRANSPORT, f"{carrier['url']}/{BOGUS_TOKEN}", carrier["cert_sha256"])
    numbers["plain_transport"] = blocked_transport
    check(blocked_transport.get("ready") != "ready", "the plain page's WebTransport never became ready", numbers)
    check([v["directive"] for v in blocked_transport["violations"]] == ["connect-src"]
          and blocked_transport["violations"][0]["uri"].startswith(carrier["url"].rsplit("/", 1)[0]),
          "the plain page's WebTransport was blocked by connect-src", numbers)


def asked_id(rig: RouteProbe) -> str:
    """The link's id: its page's last path segment, never its secret."""
    return rig.said["page"].split("#", 1)[0].rsplit("/", 1)[-1]


# ---------------------------------------------------------------------------------------------
# The page's own direct route (§9.9's end-to-end runs), watched from outside it as the lane's probe watches.

FALLBACK_NOTICE = "Connecting directly didn't work, so this session uses the protected route."
DIRECT_INDICATOR = "Connected directly"
SWITCH_LABEL = "Use the protected route"
ROUTE_LOGPOINTS = [
    *lane.LOGPOINTS,
    ("guest.js", "function fallBack(session) {", 1, 'ev("fallBack")'),
    ("guest.js", "function showDirectRoute(session) {", 1, 'ev("indicator")'),
    ("guest.js", "function useProtectedRoute(session) {", 1, 'ev("switchPressed")'),
]
# After the lane probe's OBSERVER: every WebSocket the page makes (its host and side, never its id), when it opens and
# the code it closes with, its first message's length and a digest of its bytes (a ticket's, told apart from the next
# without being kept), the kind of every text it sends; and the page's handout asks with their answers' status.
ROUTE_OBSERVER = r"""(() => {
  const store = globalThis.__ddlProbe;
  if (!store) return;
  const sockets = [];
  Object.defineProperty(store, "sockets", { value: sockets });
  const digest = (bytes) => {
    let hash = 0x811c9dc5;
    for (const byte of bytes) hash = Math.imul(hash ^ byte, 0x01000193) >>> 0;
    return hash.toString(16);
  };
  const Socket = globalThis.WebSocket;
  globalThis.WebSocket = class extends Socket {
    constructor(url, ...rest) {
      super(url, ...rest);
      sockets.push(this);
      const n = sockets.length;
      const where = new URL(String(url));
      store.ev("socket", n, JSON.stringify([where.host, where.searchParams.get("side")]));
      let sent = 0;
      const send = this.send;
      this.send = (data) => {
        if (typeof data === "string") {
          let kind = "?";
          try { kind = JSON.parse(data).t; } catch (_e) {}
          store.ev("socketText", n, kind);
        }
        if (sent++ === 0) {
          const bytes = typeof data === "string" ? null
            : data instanceof ArrayBuffer ? new Uint8Array(data) : new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
          store.ev("socketFirst", n, JSON.stringify(bytes ? [bytes.length, digest(bytes)] : ["text"]));
        }
        return send.call(this, data);
      };
      this.addEventListener("open", () => store.ev("socketOpen", n));
      this.addEventListener("close", (e) => store.ev("socketClose", n, e.code));
    }
  };
  const fetch = globalThis.fetch;
  globalThis.fetch = (input, init) => {
    if (!String(input?.url ?? input).includes("side=handout")) return fetch(input, init);
    store.ev("handout", "asked", init?.method ?? "GET");
    return fetch(input, init).then((response) => { store.ev("handout", "answered", response.status); return response; },
                                   (error) => { store.ev("handout", "failed", String(error?.name)); throw error; });
  };
})();"""
# What the corner shows of the route: the indicator and the switch only when drawn, and the notice's line.
ROUTE_STATE = ("(() => { const drawn = (e) => e && !e.hidden && e.getClientRects().length > 0 ? e.textContent.trim() : null; "
               "return JSON.stringify({ indicator: drawn(document.querySelector('p.route-on')), "
               "switch: drawn(document.querySelector('button.route-switch')), "
               "notice: document.querySelector('div.notice')?.textContent.trim() ?? null }); })()")
SWITCH_BUTTON = "document.querySelector('button.route-switch')"
DISCONNECT_BUTTON = "document.querySelector('button[aria-label=\"Disconnect\"]')"
RECONNECT_BUTTON = "Reconnect"


class Page:
    """One tab, armed once: logpoints and observers stand for every document it loads."""

    def __init__(self, cdp: lane.Cdp):
        self.cdp = cdp
        self.points = None
        self.parsed: dict = {}

    async def load(self, link: str) -> lane.Watch:
        """Opens `link` (never printed) at its first card, the scripts as served checked against the checkout."""
        if self.points is None:
            await self.cdp.send("Page.enable")
            await self.cdp.send("Runtime.enable")
            await self.cdp.send("Accessibility.enable")
            self.points = await lane.arm(self.cdp, ROUTE_LOGPOINTS, (ROUTE_OBSERVER,))
            self.cdp.on("Debugger.scriptParsed", lambda params: self.parsed.__setitem__(
                params["url"].split("?")[0].rsplit("/", 1)[-1], params["scriptId"]))
        await self.cdp.send("Page.navigate", {"url": link})
        await lane.wait_for_button(self.cdp, lane.PROTECTED_BUTTON)
        for script, line, text, _condition in self.points:
            source = (await self.cdp.send("Debugger.getScriptSource", {"scriptId": self.parsed[script]}))["scriptSource"]
            if source.split("\n")[line] != text:
                raise RunFailed(f"{script} as served differs from the checkout at line {line + 1}")
        return lane.Watch(self.cdp)

    async def leave(self) -> None:
        await self.cdp.send("Page.navigate", {"url": "about:blank"})


def sockets(watch: lane.Watch) -> list[dict]:
    """Every WebSocket the page made, in order."""
    made: dict[int, dict] = {}
    for at, kind, n, value in watch.events:
        if kind == "socket":
            host, side = json.loads(value)
            made[n] = {"host": host, "side": side, "at": at, "opened": None, "first": None, "closed": None, "texts": []}
        elif kind == "socketOpen" and n in made:
            made[n]["opened"] = at
        elif kind == "socketFirst" and n in made:
            made[n]["first"] = json.loads(value)
        elif kind == "socketClose" and n in made:
            made[n]["closed"] = [value, at]
        elif kind == "socketText" and n in made:
            made[n]["texts"].append(value)
    return [made[n] for n in sorted(made)]


def described(found: list[dict]) -> list[dict]:
    """The sockets as a report shows them: when each was made after the first, its other times after its making,
    digests left out."""
    shown = []
    for socket in found:
        start = socket["at"]
        shown.append({"host": socket["host"], "side": socket["side"], "made_ms": round(start - found[0]["at"]),
                      "open_ms": None if socket["opened"] is None else round(socket["opened"] - start),
                      "first_bytes": None if socket["first"] is None else socket["first"][0],
                      "close": None if socket["closed"] is None else [socket["closed"][0], round(socket["closed"][1] - start)],
                      "texts": socket["texts"]})
    return shown


def asks(watch: lane.Watch) -> list:
    return [event[2:] for event in watch.kind("handout")]


async def route_state(cdp: lane.Cdp) -> dict:
    return json.loads(await cdp.evaluate(ROUTE_STATE))


async def choose(watch: lane.Watch, route: str, numbers: dict) -> float:
    """Checks that nothing was asked or dialled before the choice, makes it, and gives when it was made."""
    await watch.poll()
    check(not watch.kind("handout") and not watch.kind("socket"), "nothing asked or dialled before the choice", numbers)
    chosen = time.time() * 1000
    if route == lane.DIRECT:
        await watch.cdp.evaluate(f"({lane.button_with(lane.UNPROXIED_BUTTON)}).click()")
        confirm = await lane.wait_for_button(watch.cdp, lane.CONFIRM_BUTTON)
        await watch.cdp.evaluate(f"({confirm}).click()")
    else:
        await watch.cdp.evaluate(f"({lane.button_with(lane.PROTECTED_BUTTON)}).click()")
    return chosen


def stream_pictures(watch: lane.Watch, after: float, before: float = float("inf")) -> list[float]:
    return [at for at, _frame, path in watch.decoded(after, before) if path != "datagram"]


async def summaries(rig: RouteProbe, count: int, seconds: float = lane.SUMMARY_WAIT_S) -> list[dict]:
    """The host's first `count` guest_session lines, once it has printed that many."""
    deadline = time.monotonic() + seconds
    while len(found := [line for line in list(rig.lines) if line.startswith("guest_session ")]) < count:
        if time.monotonic() > deadline:
            raise RunFailed(f"the host printed {len(found)} of {count} guest_session lines")
        await asyncio.sleep(0.1)
    return [lane.fields(line) for line in found[:count]]


def check_route_line(summary: dict, route: str, numbers: dict, which: str = "") -> None:
    numbers[f"e{which}:route"] = summary.get("route")
    check(summary.get("route") == route, f"e{which}: the host's line says route={route}", numbers)


async def wait_direct_session(watch: lane.Watch, after: float, numbers: dict, what: str) -> None:
    """A picture decoded after `after`, and the indicator drawn."""
    await watch.until(lambda: watch.decoded(after), 30, f"{what}: a picture")
    deadline = time.monotonic() + 5
    while (state := await route_state(watch.cdp))["indicator"] is None:
        if time.monotonic() > deadline:
            raise RunFailed(f"{what}: no indicator; the page's last steps: {watch.summary_of_steps()}")
        await asyncio.sleep(0.2)
    numbers[f"{what}:corner"] = state


async def run_default(rig: RouteProbe, cdp: lane.Cdp, numbers: dict) -> None:
    page = Page(cdp)
    watch = await page.load(rig.said["page"])
    chosen = await choose(watch, lane.PROTECTED, numbers)
    first = (await watch.until(lambda: watch.decoded(chosen), 30, "picture"))[0][0]
    end = await watch.watch(10)
    pictures = stream_pictures(watch, first)
    found = sockets(watch)
    gap = lane.largest_gap(pictures, first, end)
    numbers["sockets"] = described(found)
    numbers["asks"] = asks(watch)
    numbers["stream_pictures"] = len(pictures)
    numbers["largest_picture_gap_ms"] = lane.gap_ms(gap)
    numbers["corner"] = await route_state(cdp)
    check(not watch.kind("handout"), "no handout was asked", numbers)
    check(len(found) == 1 and found[0]["host"] == page_host(rig) and found[0]["side"] == "guest",
          "one socket, to the protected relay", numbers)
    check(not watch.kind("ask") and not watch.kind("wt"), "no carrier? asked and no WebTransport made", numbers)
    check(gap < 1000, "fresh pictures", numbers)
    check(numbers["corner"]["indicator"] is None and numbers["corner"]["switch"] is None, "no indicator, no switch",
          numbers)
    lane.assert_session_alive(watch, numbers, 0)
    await page.leave()
    check_route_line((await summaries(rig, 1))[0], "proxied", numbers)


def page_host(rig: RouteProbe) -> str:
    return rig.said["page"].split("/")[2]


async def run_direct(rig: RouteProbe, cdp: lane.Cdp, numbers: dict) -> None:
    page = Page(cdp)
    watch = await page.load(rig.said["page"])
    chosen = await choose(watch, lane.DIRECT, numbers)
    await wait_direct_session(watch, chosen, numbers, "direct")
    switched = await watch.until(lambda: watch.kind("switched", chosen), 20, "SWITCH to datagrams")
    start = (await watch.until(lambda: [d for d in watch.decoded(switched[0][0]) if d[2] == "datagram"], 10,
                               "picture decoded from datagrams"))[0][0]
    await watch.watch(11)
    window = [at for at, _frame, path in watch.decoded(start, start + 10_000) if path == "datagram"]
    found = sockets(watch)
    gap = lane.largest_gap(window, start, start + 10_000)
    numbers["sockets"] = described(found)
    numbers["asks"] = asks(watch)
    numbers["datagram_pictures_10s"] = len(window)
    numbers["largest_datagram_gap_ms"] = lane.gap_ms(gap)
    numbers["carriers_ready"] = len([e for e in watch.kind("wt") if e[2] == "ready"])
    check(asks(watch) == [["asked", "POST"], ["answered", 200]], "one POST ?side=handout, answered 200", numbers)
    check(len(found) == 1 and found[0]["host"] == rig.said["direct"] and found[0]["side"] == "guest",
          "one socket, to the direct machine's authority", numbers)
    check(found[0]["first"] is not None and found[0]["first"][0] == TICKET_BYTES, "its first message is 185 bytes",
          numbers)
    check(numbers["carriers_ready"] >= 1, "a carrier opened", numbers)
    check(numbers["datagram_pictures_10s"] >= 10 * lane.FPS // 2, "half the frame rate or better by datagram for 10 s",
          numbers)
    check(gap < 1000, "no second without a datagram picture", numbers)
    check(numbers["direct:corner"] == {"indicator": DIRECT_INDICATOR, "switch": SWITCH_LABEL, "notice": ""},
          "the indicator and the switch are shown, and no notice", numbers)
    check(not watch.kind("fallBack") and not watch.kind("laneEnded"), "no fallback", numbers)
    lane.assert_session_alive(watch, numbers, 0)
    await page.leave()
    summary = (await summaries(rig, 1))[0]
    check_route_line(summary, "unproxied", numbers)
    numbers["e:dg_carrier"] = summary.get("dg_carrier")
    check(summary.get("dg_carrier") == "wt", "e: dg_carrier=wt", numbers)


async def fallen_back(watch: lane.Watch, rig: RouteProbe, numbers: dict, chosen: float) -> list[dict]:
    """What every fallback shares: one ask, the direct socket then the protected one, W1 at once, no indicator, and
    the protected session's pictures with no carrier? and no carrier."""
    fell = (await watch.until(lambda: watch.kind("fallBack", chosen), 30, "fallback"))[0][0]
    first = (await watch.until(lambda: watch.decoded(fell), 30, "picture after the fallback"))[0][0]
    corner = await route_state(watch.cdp)
    numbers["corner_after_fallback"] = corner
    numbers["fallback_to_picture_ms"] = round(first - fell)
    check(corner["notice"] == FALLBACK_NOTICE, "W1 is shown", numbers)
    check(corner["indicator"] is None and corner["switch"] is None, "no indicator, no switch", numbers)
    end = await watch.watch(10)
    pictures = stream_pictures(watch, first)
    found = sockets(watch)
    gap = lane.largest_gap(pictures, first, end)
    numbers["sockets"] = described(found)
    numbers["asks"] = asks(watch)
    numbers["stream_pictures"] = len(pictures)
    numbers["largest_picture_gap_ms"] = lane.gap_ms(gap)
    check(len(watch.kind("fallBack")) == 1, "one fallback", numbers)
    check(asks(watch) == [["asked", "POST"], ["answered", 200]], "one handout asked", numbers)
    check(len(found) == 2 and found[0]["host"] == rig.said["direct"] and found[1]["host"] == page_host(rig),
          "the direct socket, then one to the protected relay", numbers)
    check(found[1]["opened"] is not None and found[1]["closed"] is None, "the protected socket is open", numbers)
    check(not watch.kind("ask") and not any(s["texts"] for s in found), "no carrier? was asked", numbers)
    check(not watch.kind("wt"), "no WebTransport was made", numbers)
    check(gap < 1000, "fresh pictures on the protected route", numbers)
    numbers["corner_10s_after"] = await route_state(watch.cdp)
    check(numbers["corner_10s_after"]["indicator"] is None, "still no indicator", numbers)
    return found


async def run_blocked(rig: RouteProbe, cdp: lane.Cdp, numbers: dict) -> None:
    page = Page(cdp)
    watch = await page.load(rig.said["page"])
    chosen = await choose(watch, lane.DIRECT, numbers)
    found = await fallen_back(watch, rig, numbers, chosen)
    check(found[0]["opened"] is None and found[0]["closed"] is not None, "the direct socket never opened", numbers)
    check(rig.fronts("direct", "tls") >= 1 and all(line.endswith("dropped") for line in rig.lines
                                                   if line.startswith("front: direct tls")),
          "the direct machine's front dropped the browser", numbers)
    lane.assert_session_alive(watch, numbers, watch.kind("fallBack")[0][0] + 1)
    await page.leave()
    check_route_line((await summaries(rig, 1))[0], "proxied", numbers)


async def run_no_host(rig: RouteProbe, cdp: lane.Cdp, numbers: dict) -> None:
    page = Page(cdp)
    watch = await page.load(rig.said["page"])
    chosen = await choose(watch, lane.DIRECT, numbers)
    found = await fallen_back(watch, rig, numbers, chosen)
    direct = found[0]
    check(direct["opened"] is not None and direct["first"] is not None and direct["first"][0] == TICKET_BYTES,
          "the direct socket opened and sent the ticket first", numbers)
    check(direct["closed"] is not None and direct["closed"][0] == 4004, "the direct machine closed it with 4004", numbers)
    numbers["open_to_4004_ms"] = round(direct["closed"][1] - direct["opened"])
    check(4500 <= numbers["open_to_4004_ms"] <= 7000, "after NO_HOST_WAIT (5 s)", numbers)
    check(rig.fronts("direct", "plain") >= 1 and all(line.endswith("dropped") for line in rig.lines
                                                     if line.startswith("front: direct plain")),
          "the host's dial was dropped at the direct machine's front", numbers)
    await page.leave()
    check_route_line((await summaries(rig, 1))[0], "proxied", numbers)


async def run_reconnect(rig: RouteProbe, cdp: lane.Cdp, numbers: dict) -> None:
    page = Page(cdp)
    watch = await page.load(rig.said["page"])
    chosen = await choose(watch, lane.DIRECT, numbers)
    await wait_direct_session(watch, chosen, numbers, "first")
    await watch.watch(3)
    # The connection drops under the page: its socket closes, as a dropped one does.
    dropped = time.time() * 1000
    await cdp.evaluate("globalThis.__ddlProbe.sockets.at(-1).close()")
    await watch.until(lambda: len(sockets(watch)) >= 2 and sockets(watch)[1]["opened"], 30, "a second direct socket")
    await wait_direct_session(watch, dropped, numbers, "recovered")
    check_route_line((await summaries(rig, 1))[0], "unproxied", numbers, "1")
    # Disconnect, then Reconnect.
    await cdp.evaluate(f"({DISCONNECT_BUTTON}).click()")
    reconnect = await lane.wait_for_button(cdp, RECONNECT_BUTTON)
    pressed = time.time() * 1000
    await cdp.evaluate(f"({reconnect}).click()")
    await watch.until(lambda: len(sockets(watch)) >= 3 and sockets(watch)[2]["opened"], 30, "a third direct socket")
    await wait_direct_session(watch, pressed, numbers, "reconnected")
    check_route_line((await summaries(rig, 2))[1], "unproxied", numbers, "2")
    found = sockets(watch)
    numbers["sockets"] = described(found)
    numbers["asks"] = asks(watch)
    tickets = [socket["first"] for socket in found]
    check(asks(watch).count(["asked", "POST"]) == 3 and asks(watch).count(["answered", 200]) == 3,
          "three handouts asked, one a session", numbers)
    check(len(found) == 3 and all(s["host"] == rig.said["direct"] for s in found), "three sockets, each to the direct "
          "machine", numbers)
    check(all(ticket and ticket[0] == TICKET_BYTES for ticket in tickets) and len({t[1] for t in tickets}) == 3,
          "each first message is 185 bytes and a different ticket", numbers)
    check(not watch.kind("fallBack"), "no fallback", numbers)
    await page.leave()
    check_route_line((await summaries(rig, 3))[2], "unproxied", numbers, "3")


async def run_switch(rig: RouteProbe, cdp: lane.Cdp, numbers: dict) -> None:
    page = Page(cdp)
    watch = await page.load(rig.said["page"])
    chosen = await choose(watch, lane.DIRECT, numbers)
    await wait_direct_session(watch, chosen, numbers, "direct")
    await watch.watch(3)
    pressed = time.time() * 1000
    await cdp.evaluate(f"({SWITCH_BUTTON}).click()")
    await watch.until(lambda: len(sockets(watch)) >= 2 and sockets(watch)[1]["opened"], 30, "a protected socket")
    first = (await watch.until(lambda: watch.decoded(sockets(watch)[1]["opened"]), 30, "a picture after the switch"))
    end = await watch.watch(8)
    found = sockets(watch)
    numbers["sockets"] = described(found)
    numbers["asks"] = asks(watch)
    numbers["corner_after"] = await route_state(cdp)
    # Every picture since the protected socket opened: the Watch keys a frame's path by its number, which the new
    # session counts from the start again, so the path is judged by the frame logpoints after that moment instead.
    opened = found[1]["opened"]
    pictures = [at for at, _frame, _path in watch.decoded(first[0][0])]
    gap = lane.largest_gap(pictures, first[0][0], end)
    numbers["stream_pictures"] = len(pictures)
    numbers["largest_picture_gap_ms"] = lane.gap_ms(gap)
    numbers["frames_after_switch"] = sorted({event[2] for event in watch.kind("frame", opened)})
    check(numbers["frames_after_switch"] and "datagram" not in numbers["frames_after_switch"],
          "every frame after the switch came on the stream", numbers)
    check(len(watch.kind("switchPressed", pressed)) == 1, "the switch was pressed once", numbers)
    check(len(found) == 2 and found[0]["host"] == rig.said["direct"] and found[1]["host"] == page_host(rig),
          "the direct socket, then one to the protected relay", numbers)
    check(found[0]["closed"] is not None, "the direct socket closed", numbers)
    check(asks(watch) == [["asked", "POST"], ["answered", 200]], "no handout asked for the switch", numbers)
    check(numbers["corner_after"] == {"indicator": None, "switch": None, "notice": ""},
          "the indicator and the switch went, and no notice", numbers)
    check(not found[1]["texts"] and not [e for e in watch.kind("wt", pressed) if e[2] == "made"],
          "the protected session asks no carrier? and makes no WebTransport", numbers)
    check(gap < 1000, "fresh pictures on the protected route", numbers)
    check(not watch.kind("fallBack"), "no fallback", numbers)
    check_route_line((await summaries(rig, 1))[0], "unproxied", numbers, "1")
    await page.leave()
    check_route_line((await summaries(rig, 2))[1], "proxied", numbers, "2")


# ---------------------------------------------------------------------------------------------
# Pictures for Design.

VIEWPORTS = {
    "desktop": {"width": 1280, "height": 800, "deviceScaleFactor": 1, "mobile": False},
    "phone": {"width": 390, "height": 844, "deviceScaleFactor": 3, "mobile": True},
}
SHOTS: Path | None = None


async def viewport(cdp: lane.Cdp, name: str) -> None:
    await cdp.send("Emulation.setDeviceMetricsOverride", VIEWPORTS[name])
    await cdp.send("Emulation.setTouchEmulationEnabled", {"enabled": VIEWPORTS[name]["mobile"]})


async def shoot(cdp: lane.Cdp, name: str) -> str:
    """A picture of the page alone (headless Chrome draws nothing else) into SHOTS."""
    shot = await cdp.send("Page.captureScreenshot", {"format": "png"})
    path = SHOTS / f"{name}.png"
    path.write_bytes(__import__("base64").b64decode(shot["data"]))
    return path.name


async def accessibility(cdp: lane.Cdp) -> dict:
    """The dialogs, status regions and focus as Chrome's accessibility tree has them."""
    nodes = (await cdp.send("Accessibility.getFullAXTree"))["nodes"]
    by_id = {node["nodeId"]: node for node in nodes}

    def value(node, key):
        return (node.get(key) or {}).get("value")

    def below(node):
        queue = list(node.get("childIds", []))
        while queue:
            child = by_id.get(queue.pop(0))
            if child:
                yield child
                queue.extend(child.get("childIds", []))

    def text(node):
        return " ".join(value(n, "name") for n in below(node) if value(n, "role") == "StaticText" and value(n, "name"))

    def is_focused(node):
        return any(p["name"] == "focused" and p["value"].get("value") for p in node.get("properties", []))

    shown = [node for node in nodes if not node.get("ignored")]
    return {
        "dialogs": [{"name": value(n, "name"), "description": value(n, "description"),
                     "buttons": [value(b, "name") for b in below(n) if value(b, "role") == "button"]}
                    for n in shown if value(n, "role") == "dialog"],
        "status": [{"role": "status", "name": value(n, "name"), "text": text(n),
                    "live": next((p["value"].get("value") for p in n.get("properties", []) if p["name"] == "live"), None)}
                   for n in shown if value(n, "role") == "status"],
        "switch": [{"role": value(n, "role"), "name": value(n, "name")} for n in shown
                   if value(n, "role") == "button" and value(n, "name") == SWITCH_LABEL],
        "focus": [{"role": value(n, "role"), "name": value(n, "name")} for n in shown if is_focused(n)],
    }


def record(name: str, entry: dict) -> None:
    path = SHOTS / "dialogs.json"
    held = json.loads(path.read_text()) if path.exists() else {}
    held[name] = entry
    path.write_text(json.dumps(held, indent=2) + "\n")


async def settle_picture(watch: lane.Watch, after: float) -> None:
    """Until a few pictures have been drawn since `after`, so a picture shows the session and not its start."""
    await watch.until(lambda: len(watch.decoded(after)) >= 30, 30, "pictures")


async def run_shots(rig: RouteProbe, cdp: lane.Cdp, numbers: dict) -> None:
    page = Page(cdp)
    record("chrome", {"version": (await cdp.send("Browser.getVersion"))["product"]})
    for name in VIEWPORTS:
        await viewport(cdp, name)
        watch = await page.load(rig.said["page"])
        await asyncio.sleep(0.5)
        entry = {"card": {"shot": await shoot(cdp, f"{name}-1-card"), "ax": await accessibility(cdp)}}
        await cdp.evaluate(f"({lane.button_with(lane.UNPROXIED_BUTTON)}).click()")
        confirm = await lane.wait_for_button(cdp, lane.CONFIRM_BUTTON)
        await asyncio.sleep(0.5)
        entry["warning"] = {"shot": await shoot(cdp, f"{name}-2-warning"), "ax": await accessibility(cdp)}
        chosen = time.time() * 1000
        await cdp.evaluate(f"({confirm}).click()")
        await wait_direct_session(watch, chosen, numbers, f"{name}")
        await settle_picture(watch, chosen)
        entry["direct"] = {"shot": await shoot(cdp, f"{name}-3-direct"), "ax": await accessibility(cdp)}
        check(entry["direct"]["ax"]["switch"] != [], f"{name}: the switch is in the accessibility tree", numbers)
        record(name, entry)
        numbers[name] = [part["shot"] for part in entry.values()]
        await page.leave()
        await asyncio.sleep(1)


async def run_shots_fallback(rig: RouteProbe, cdp: lane.Cdp, numbers: dict) -> None:
    page = Page(cdp)
    for name in VIEWPORTS:
        await viewport(cdp, name)
        watch = await page.load(rig.said["page"])
        chosen = await choose(watch, lane.DIRECT, numbers)
        fell = (await watch.until(lambda: watch.kind("fallBack", chosen), 30, "fallback"))[0][0]
        await watch.until(lambda: len(watch.decoded(fell)) >= 30, 8, "pictures after the fallback")
        corner = await route_state(cdp)
        check(corner["notice"] == FALLBACK_NOTICE, f"{name}: W1 is still shown", numbers)
        entry = {"fallback": {"shot": await shoot(cdp, f"{name}-4-fallback"), "ax": await accessibility(cdp)}}
        path = SHOTS / "dialogs.json"
        held = json.loads(path.read_text()) if path.exists() else {}
        held.setdefault(name, {}).update(entry)
        path.write_text(json.dumps(held, indent=2) + "\n")
        numbers[name] = entry["fallback"]["shot"]
        await page.leave()
        await asyncio.sleep(1)


RUNS = {
    "csp": ([], run_csp),
    "default": ([], run_default),
    "direct": ([], run_direct),
    "blocked": (["--block-direct"], run_blocked),
    "no-host": (["--no-direct-host"], run_no_host),
    "reconnect": ([], run_reconnect),
    "switch": ([], run_switch),
    "shots": ([], run_shots),
    "shots-fallback": (["--block-direct"], run_shots_fallback),
}
# Pictures are taken only when asked for (--shots).
DEFAULT_RUNS = [name for name in RUNS if not name.startswith("shots")]


async def one_run(name: str, binary: Path, assets: Path, scratch: Path) -> tuple[bool, dict]:
    extra, body = RUNS[name]
    numbers: dict = {}
    rig = RouteProbe(binary, assets, extra)
    chrome = None
    cdp = None
    try:
        await rig.ready()
        chrome = lane.Chrome(scratch, (f"--ignore-certificate-errors-spki-list={rig.said['spki']}",))
        cdp = await chrome.page()
        await body(rig, cdp, numbers)
        return True, numbers
    except RunFailed as failure:
        numbers["failed"] = str(failure)
        # The host's events as well, for what the failure leaves to explain.
        numbers["rig_tail"] = [line[:160] for line in rig.lines if not line.startswith("front: page")][-20:]
        return False, numbers
    finally:
        if cdp:
            cdp.close()
        if chrome:
            chrome.stop()
        await rig.stop()
        numbers["rig_lines"] = [line for line in rig.lines if line.startswith(("guest_session", "guest:", "front:"))]


async def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--runs", default=",".join(DEFAULT_RUNS), help=f"which runs, of {', '.join(RUNS)}")
    parser.add_argument("--scratch", type=Path, help="a folder for the build and Chrome's profiles (default: a new "
                                                     "temporary one, removed afterwards)")
    parser.add_argument("--shots", type=Path, help="where the shots runs put their pictures and dialogs.json")
    args = parser.parse_args()
    names = [name.strip() for name in args.runs.split(",") if name.strip()]
    if not names or any(name not in RUNS for name in names):
        parser.error(f"--runs takes a list of {', '.join(RUNS)}")
    if any(name.startswith("shots") for name in names):
        if args.shots is None:
            parser.error("the shots runs need --shots")
        global SHOTS
        SHOTS = args.shots
        SHOTS.mkdir(parents=True, exist_ok=True)
    if not Path(lane.CHROME).exists():
        parser.error(f"{lane.CHROME} is not installed")
    made_scratch = args.scratch is None
    scratch = Path(tempfile.mkdtemp(prefix="route-handout-")) if made_scratch else args.scratch
    scratch.mkdir(parents=True, exist_ok=True)
    results = {}
    try:
        binary, assets = lane.build(scratch)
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
