#!/usr/bin/env python3
"""Drive the X11 desktop core's in-place pointer input and observe XInput 2 raw events.

The observers are independent of the host: `xinput test-xi2 --root` (raw events
from the XTEST pointer) and ctypes XQueryPointer (position and button mask).
Without --display the script owns an Xvfb; with it, it uses that display and
starts and stops no X server.
"""

import argparse
import ctypes
import hashlib
import json
import os
import pathlib
import re
import select
import shutil
import signal
import subprocess
import threading
import time

OVERALL_DEADLINE_SECONDS = 90
LEASE_QUIET_SECONDS = 0.2
XTEST_POINTER_NAME = "Virtual core XTEST pointer"
RAW_KINDS = {15: "press", 16: "release", 17: "motion"}
BUTTON_MASKS = {1: 0x100, 2: 0x200, 3: 0x400}
ALL_BUTTON_MASK = 0x700
CENTRE_TOLERANCE_PIXELS = 2
MOTION_DELTAS = [
    (120, 0), (0, -45), (-300, 17), (5, 5), (2000, -300), (-1, 1), (3000, 40),
    (-2500, -900), (777, 333), (16, -16), (9000, 0), (-9000, 250), (1, 0), (0, 1),
    (-64, -64), (400, -1200), (-15000, 4000), (15000, -4000), (321, -123), (-7, 7),
]
# Wheel steps at the pointer: (horizontal, vertical, expected raw button, count).
WHEEL_CASES = [(0, 120, 5, 3), (0, -80, 4, 2), (-40, 0, 6, 1), (40, 0, 7, 1)]

EVENT_HEADER = re.compile(r"EVENT type (\d+) \(")
DEVICE_LINE = re.compile(r"device:\s*(\d+)\s*\((\d+)\)")
VALUATOR_LINE = re.compile(r"^\s*(\d+):\s*(-?[\d.]+)\s*\((-?[\d.]+)\)")


class Xi2Parser:
    """Turns `xinput test-xi2 --root` text into raw press, release and motion events."""

    def __init__(self):
        self.events = []
        self.current = None
        self.in_valuators = False

    def feed(self, line, stamp):
        header = EVENT_HEADER.match(line)
        if header:
            self.finish()
            kind = RAW_KINDS.get(int(header.group(1)))
            self.in_valuators = False
            if kind:
                self.current = {"kind": kind, "t": stamp, "source": None,
                                "detail": 0, "dx": 0.0, "dy": 0.0}
            return
        if self.current is None:
            return
        text = line.strip()
        if not text:
            self.finish()
        elif text.startswith("device:"):
            self.current["source"] = int(DEVICE_LINE.match(text).group(2))
        elif text.startswith("detail:"):
            self.current["detail"] = int(text.split(":", 1)[1])
        elif text.startswith("valuators:"):
            self.in_valuators = True
        elif self.in_valuators and (match := VALUATOR_LINE.match(line)):
            axis, raw = int(match.group(1)), float(match.group(3))
            if axis in (0, 1):
                self.current["dx" if axis == 0 else "dy"] = raw

    def finish(self):
        if self.current is not None:
            self.events.append(self.current)
        self.current = None
        self.in_valuators = False


class Observer:
    def __init__(self):
        self.x11 = ctypes.CDLL("libX11.so.6")
        self.x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
        self.x11.XOpenDisplay.restype = ctypes.c_void_p
        self.x11.XDefaultRootWindow.argtypes = [ctypes.c_void_p]
        self.x11.XDefaultRootWindow.restype = ctypes.c_ulong
        self.x11.XDisplayWidth.argtypes = [ctypes.c_void_p, ctypes.c_int]
        self.x11.XDisplayWidth.restype = ctypes.c_int
        self.x11.XDisplayHeight.argtypes = [ctypes.c_void_p, ctypes.c_int]
        self.x11.XDisplayHeight.restype = ctypes.c_int
        self.x11.XQueryPointer.argtypes = [
            ctypes.c_void_p, ctypes.c_ulong, ctypes.POINTER(ctypes.c_ulong),
            ctypes.POINTER(ctypes.c_ulong), ctypes.POINTER(ctypes.c_int),
            ctypes.POINTER(ctypes.c_int), ctypes.POINTER(ctypes.c_int),
            ctypes.POINTER(ctypes.c_int), ctypes.POINTER(ctypes.c_uint),
        ]
        self.x11.XQueryPointer.restype = ctypes.c_int
        self.x11.XCloseDisplay.argtypes = [ctypes.c_void_p]
        self.connection = None

    def connect(self, display):
        self.connection = self.x11.XOpenDisplay(display.encode())
        return self.connection

    def root_size(self):
        return (self.x11.XDisplayWidth(self.connection, 0),
                self.x11.XDisplayHeight(self.connection, 0))

    def pointer(self):
        root = self.x11.XDefaultRootWindow(self.connection)
        fields = [ctypes.c_ulong(), ctypes.c_ulong(), ctypes.c_int(),
                  ctypes.c_int(), ctypes.c_int(), ctypes.c_int(), ctypes.c_uint()]
        if not self.x11.XQueryPointer(
            self.connection, root, *[ctypes.byref(field) for field in fields]
        ):
            raise RuntimeError("XQueryPointer failed")
        return fields[2].value, fields[3].value, fields[6].value

    def close(self):
        if self.connection:
            self.x11.XCloseDisplay(self.connection)
            self.connection = None


class RawStream:
    """Runs `xinput test-xi2 --root` and keeps its parsed raw events in arrival order."""

    def __init__(self, env):
        command = ["xinput", "test-xi2", "--root"]
        if shutil.which("stdbuf"):
            command = ["stdbuf", "-oL"] + command
        self.process = subprocess.Popen(
            command, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL, text=True, env=env, start_new_session=True,
        )
        self.identity = process_identity(self.process.pid)
        self.parser = Xi2Parser()
        self.lock = threading.Lock()
        self.device_list_seen = threading.Event()
        self.reader = threading.Thread(target=self.read, daemon=True)
        self.reader.start()

    def read(self):
        for line in self.process.stdout:
            stamp = time.monotonic()
            with self.lock:
                self.parser.feed(line, stamp)
            if "Virtual core pointer" in line:
                self.device_list_seen.set()
        with self.lock:
            self.parser.finish()

    def snapshot(self):
        with self.lock:
            return list(self.parser.events)

    def stop(self):
        stop_exact(self.process)
        self.reader.join(timeout=2)


def process_identity(pid):
    try:
        stat = pathlib.Path(f"/proc/{pid}/stat").read_bytes()
    except (FileNotFoundError, ProcessLookupError):
        return None
    fields = stat[stat.rfind(b")") + 2:].split()
    return {"pid": pid, "start_ticks": int(fields[19])}


def children(pid):
    descendants = set()
    task_dir = pathlib.Path(f"/proc/{pid}/task")
    try:
        entries = list(task_dir.glob("*/children"))
    except OSError:
        return descendants
    for path in entries:
        try:
            descendants.update(int(child) for child in path.read_text().split())
        except (FileNotFoundError, ProcessLookupError, OSError, ValueError):
            continue
    return descendants


def absent(identity):
    return identity is None or process_identity(identity["pid"]) != identity


def close_streams(process):
    for name in ("stdin", "stdout", "stderr"):
        stream = getattr(process, name, None)
        if stream is not None and not stream.closed:
            try:
                stream.close()
            except OSError:
                pass


def signal_process_group(process, sig):
    try:
        os.killpg(process.pid, sig)
    except ProcessLookupError:
        pass
    except PermissionError:
        try:
            process.send_signal(sig)
        except ProcessLookupError:
            pass


def stop_exact(process):
    if process is None:
        return
    try:
        if process.poll() is None:
            signal_process_group(process, signal.SIGTERM)
            try:
                process.wait(timeout=2)
            except subprocess.TimeoutExpired:
                signal_process_group(process, signal.SIGKILL)
                process.wait(timeout=2)
    finally:
        close_streams(process)


def stop_identity(identity):
    if absent(identity):
        return
    pid = identity["pid"]
    try:
        os.kill(pid, signal.SIGTERM)
    except ProcessLookupError:
        return
    deadline = time.monotonic() + 2
    while time.monotonic() < deadline:
        if absent(identity):
            return
        time.sleep(0.02)
    if not absent(identity):
        try:
            os.kill(pid, signal.SIGKILL)
        except ProcessLookupError:
            return
        deadline = time.monotonic() + 2
        while time.monotonic() < deadline:
            if absent(identity):
                return
            time.sleep(0.02)


def record_live_children(process, tracked):
    if process is None or process.poll() is not None:
        return
    known = {(item["pid"], item["start_ticks"]) for item in tracked if item is not None}
    for pid in children(process.pid):
        identity = process_identity(pid)
        if identity is not None and (identity["pid"], identity["start_ticks"]) not in known:
            tracked.append(identity)
            known.add((identity["pid"], identity["start_ticks"]))


def stop_desktop_example(process, tracked):
    try:
        if process is not None:
            record_live_children(process, tracked)
            if process.poll() is None:
                if process.stdin is not None and not process.stdin.closed:
                    try:
                        process.stdin.close()
                    except OSError:
                        pass
                try:
                    process.wait(timeout=4)
                except subprocess.TimeoutExpired:
                    record_live_children(process, tracked)
                    signal_process_group(process, signal.SIGTERM)
                    try:
                        process.wait(timeout=2)
                    except subprocess.TimeoutExpired:
                        signal_process_group(process, signal.SIGKILL)
                        process.wait(timeout=2)
            else:
                process.wait(timeout=2)
    finally:
        if process is not None:
            close_streams(process)
        for identity in tracked:
            stop_identity(identity)


def response(process, timeout=8):
    if not select.select([process.stdout], [], [], timeout)[0]:
        raise TimeoutError("desktop example did not answer")
    line = process.stdout.readline()
    if not line:
        raise RuntimeError("desktop example exited before response")
    value = json.loads(line)
    if value.get("event") in ("start_failed", "close_failed"):
        raise RuntimeError(f"desktop example reported {value.get('error')}")
    return value


def sums(events):
    return (sum(event["dx"] for event in events if event["kind"] == "motion"),
            sum(event["dy"] for event in events if event["kind"] == "motion"))


def same_sums(seen, expected):
    return abs(seen[0] - expected[0]) < 1e-6 and abs(seen[1] - expected[1]) < 1e-6


class Scenario:
    def __init__(self, example, observer, stream, xtest_id, record):
        self.example = example
        self.observer = observer
        self.stream = stream
        self.xtest_id = xtest_id
        self.record = record
        self.lease_active = False
        self.last_packet = time.monotonic()
        self.root = observer.root_size()

    def send(self, operation, **fields):
        self.example.stdin.write(json.dumps({"op": operation, **fields}) + "\n")
        self.example.stdin.flush()
        value = response(self.example)
        self.last_packet = time.monotonic()
        return value

    def command(self, operation, **fields):
        value = self.send(operation, **fields)
        if value.get("event") == "command_failed":
            raise RuntimeError(f"{operation} failed: {value.get('error')}")
        return value

    def keep_lease(self):
        if self.lease_active and time.monotonic() - self.last_packet > LEASE_QUIET_SECONDS:
            self.command("renew")
            self.command("heartbeat")

    def wait_until(self, check, timeout, what):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            self.keep_lease()
            value = check()
            if value:
                return value
            time.sleep(0.02)
        raise TimeoutError(f"did not observe {what} within {timeout} s")

    def hold_for(self, seconds):
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            self.keep_lease()
            time.sleep(0.02)

    def mark(self):
        return len(self.stream.snapshot())

    def xtest_since(self, mark):
        return [event for event in self.stream.snapshot()[mark:]
                if event["source"] == self.xtest_id]

    def buttons_since(self, mark, kind):
        return [event["detail"] for event in self.xtest_since(mark) if event["kind"] == kind]

    def motion_since(self, mark):
        return [event for event in self.xtest_since(mark) if event["kind"] == "motion"]

    def mask(self):
        return self.observer.pointer()[2] & ALL_BUTTON_MASK

    def step(self, name, body):
        info = {}
        self.record["steps"][name] = info
        try:
            body(info)
            info["pass"] = True
        except Exception as error:
            info["pass"] = False
            info["error"] = str(error)
            raise

    def sums_settle_to(self, mark, expected, what):
        self.wait_until(lambda: same_sums(sums(self.motion_since(mark)), expected),
                        3, f"{what} summing to {expected}")
        self.hold_for(0.3)
        seen = sums(self.motion_since(mark))
        if not same_sums(seen, expected):
            raise RuntimeError(f"{what} overshot: saw {seen}, expected {expected}")
        return seen

    def centre(self, info):
        self.command("move", x=16384, y=16384)
        mark = self.mark()
        self.command("move", x=32768, y=32768)
        self.wait_until(lambda: self.motion_since(mark), 3, "the observer's first XTEST motion")
        width, height = self.root
        # The displays this runs on have one output, which is the whole root.
        self.record["output_size"] = [width, height]
        target = ((width - 1) / 2, (height - 1) / 2)
        def at_centre():
            p = self.observer.pointer()
            near = (abs(p[0] - target[0]) <= CENTRE_TOLERANCE_PIXELS
                    and abs(p[1] - target[1]) <= CENTRE_TOLERANCE_PIXELS)
            return p if near else None

        position = self.wait_until(at_centre, 3, "the pointer at the output centre")
        self.hold_for(0.2)
        info["pointer"] = list(position[:2])
        info["target"] = list(target)

    def press_without_motion(self, info):
        mark = self.mark()
        self.command("hold", buttons=["secondary"])
        self.wait_until(lambda: 3 in self.buttons_since(mark, "press"), 2, "button 3 press")
        self.wait_until(lambda: self.mask() & BUTTON_MASKS[3], 2, "mask 0x400")
        info["motion_events_before_or_at_press"] = len(self.motion_since(mark))
        if self.motion_since(mark):
            raise RuntimeError("the button press moved the pointer")

    def conservation(self, info):
        expected = (sum(dx for dx, _ in MOTION_DELTAS), sum(dy for _, dy in MOTION_DELTAS))
        mark = self.mark()
        extremes = [self.root[0], self.root[1], -1, -1]
        for dx, dy in MOTION_DELTAS:
            self.keep_lease()
            self.command("move_by", dx=dx, dy=dy)
            x, y, _ = self.observer.pointer()
            if not (0 <= x < self.root[0] and 0 <= y < self.root[1]):
                raise RuntimeError(f"pointer left the root at {x},{y}")
            extremes = [min(extremes[0], x), min(extremes[1], y),
                        max(extremes[2], x), max(extremes[3], y)]
        seen = self.sums_settle_to(mark, expected, "relative motion")
        # The queries above race the worker, so look again once the motion has landed.
        x, y, _ = self.observer.pointer()
        if not (0 <= x < self.root[0] and 0 <= y < self.root[1]):
            raise RuntimeError(f"pointer left the root at {x},{y}")
        extremes = [min(extremes[0], x), min(extremes[1], y),
                    max(extremes[2], x), max(extremes[3], y)]
        count = len(self.motion_since(mark))
        info.update({"expected": list(expected), "seen": list(seen), "motion_events": count,
                     "pointer_extremes_min_max": extremes})
        if count > len(MOTION_DELTAS):
            raise RuntimeError(f"{count} raw motions for {len(MOTION_DELTAS)} deltas")

    def buttons_two_and_three(self, info):
        mark = self.mark()
        self.command("hold", buttons=["secondary", "middle"])
        self.wait_until(lambda: self.mask() == 0x600, 2, "mask 0x600")
        self.wait_until(lambda: 2 in self.buttons_since(mark, "press"), 2, "button 2 press")
        presses = self.buttons_since(mark, "press")
        info["presses"] = presses
        if presses != [2]:
            raise RuntimeError(f"expected only button 2 to be pressed, saw {presses}")
        mark = self.mark()
        self.command("hold", buttons=[])
        self.wait_until(lambda: len(self.buttons_since(mark, "release")) >= 2, 2,
                        "releases of buttons 2 and 3")
        self.wait_until(lambda: self.mask() == 0, 2, "button mask clear")
        releases = self.buttons_since(mark, "release")
        info["release_order"] = releases
        if sorted(releases) != [2, 3]:
            raise RuntimeError(f"expected releases of 2 and 3, saw {releases}")

    def wheel(self, info):
        position = self.observer.pointer()[:2]
        outer_mark = self.mark()
        info["pointer"] = list(position)
        for horizontal, vertical, button, count in WHEEL_CASES:
            mark = self.mark()
            self.command("scroll_here", horizontal=horizontal, vertical=vertical)
            self.wait_until(lambda: len(self.buttons_since(mark, "release")) >= count, 2,
                            f"{count} wheel steps of button {button}")
            self.hold_for(0.2)
            sequence = [(e["kind"], e["detail"]) for e in self.xtest_since(mark)
                        if e["kind"] != "motion"]
            expected = [("press", button), ("release", button)] * count
            info[f"scroll_{horizontal}_{vertical}"] = sequence
            if sequence != expected:
                raise RuntimeError(
                    f"wheel ({horizontal},{vertical}): saw {sequence}, expected {expected}")
        if self.motion_since(outer_mark):
            raise RuntimeError("wheel steps produced raw motion")
        if self.observer.pointer()[:2] != position:
            raise RuntimeError("wheel steps moved the pointer")

    def release_on_disconnect(self, info):
        mark = self.mark()
        self.command("hold", buttons=["secondary"])
        self.wait_until(lambda: 3 in self.buttons_since(mark, "press"), 2, "button 3 press")
        self.wait_until(lambda: self.mask() & BUTTON_MASKS[3], 2, "mask 0x400")
        mark = self.mark()
        self.lease_active = False
        started = time.monotonic()
        disconnected = self.command("disconnect")
        self.record["events"].append(disconnected)
        self.wait_until(lambda: 3 in self.buttons_since(mark, "release"), 1.5,
                        "button 3 release after disconnect")
        info["release_seconds"] = round(time.monotonic() - started, 3)
        self.wait_until(lambda: self.mask() == 0, 1.5, "button mask clear after disconnect")
        if disconnected.get("cleared") is not True:
            raise RuntimeError("disconnect retained a frame or grant")

    def no_lease_no_effect(self, info, first_epoch):
        ready = self.command("connect")
        self.record["events"].append(ready)
        if (ready.get("event") != "ready" or ready.get("phase") != "Ready(2)"
                or ready.get("epoch", 0) <= first_epoch):
            raise RuntimeError("reconnect did not publish a strictly newer grant")
        mark = self.mark()
        reply = self.send("move_by", dx=50, dy=0)
        info["reply_without_reset"] = reply
        if reply != {"event": "queued", "op": "move_by"}:
            raise RuntimeError(f"move_by before reset was not queued: {reply}")
        time.sleep(0.6)
        unarmed = len(self.motion_since(mark))
        info["motion_events_without_reset"] = unarmed
        if unarmed:
            raise RuntimeError("in-place input applied before an RDXI reset")
        self.command("reset")
        self.lease_active = True
        self.hold_for(0.15)
        mark = self.mark()
        self.command("move_by", dx=50, dy=0)
        info["seen_after_reset"] = list(self.sums_settle_to(mark, (50, 0), "move_by after reset"))
        count = len(self.motion_since(mark))
        info["motion_events_after_reset"] = count
        if count != 1:
            raise RuntimeError(f"expected one raw motion after reset, saw {count}")


def free_display():
    return next(f":{n}" for n in range(210, 410)
                if not pathlib.Path(f"/tmp/.X11-unix/X{n}").exists()
                and not pathlib.Path(f"/tmp/.X{n}-lock").exists())


def xtest_device_id(env):
    result = subprocess.run(["xinput", "list", "--id-only", XTEST_POINTER_NAME],
                            capture_output=True, text=True, env=env, timeout=5, check=True)
    return int(result.stdout.split()[0])


def check_close(example, closed, first_children, second_children, owned):
    example.wait(timeout=6)
    if (example.returncode != 0 or closed.get("event") != "closed"
            or closed.get("clean") is not True or len(closed.get("inputs", [])) != 2
            or not all(item.get("reaped") and item.get("controller_closed")
                       for item in closed["inputs"])):
        raise RuntimeError("native worker cleanup was not clean")
    capture_pid = closed["capture_pid"]
    input_pids = [item["worker_pid"] for item in closed["inputs"]]
    if ([item["generation"] for item in closed["inputs"]] != [1, 2]
            or first_children != {capture_pid, input_pids[0]}
            or second_children != {capture_pid, input_pids[1]}
            or input_pids[0] == input_pids[1]):
        raise RuntimeError("reported workers did not match observed process identities")
    if not all(absent(identity) for identity in owned):
        raise RuntimeError("a native capture or input worker survived close")


def run(binary, evidence, revision, display_arg):
    evidence.mkdir(mode=0o700)
    record = {
        "schema": 1,
        "result": "failed",
        "revision": revision,
        "verifier_sha256": hashlib.sha256(pathlib.Path(__file__).read_bytes()).hexdigest(),
        "display_mode": "existing" if display_arg else "owned_xvfb",
        "events": [],
        "steps": {},
    }
    xvfb = example = stream = observer = None
    owned = []
    workers = []

    def timed_out(_signal, _frame):
        raise TimeoutError(f"verification exceeded {OVERALL_DEADLINE_SECONDS} seconds")

    signal.signal(signal.SIGALRM, timed_out)
    signal.alarm(OVERALL_DEADLINE_SECONDS)
    try:
        if not binary.is_file() or not os.access(binary, os.X_OK):
            raise RuntimeError("native desktop example is missing or not executable")
        if shutil.which("xinput") is None:
            raise RuntimeError("xinput is required as the independent observer")
        record["binary_sha256"] = hashlib.sha256(binary.read_bytes()).hexdigest()
        observer = Observer()
        if display_arg:
            display = display_arg
            env = dict(os.environ, DISPLAY=display)
        else:
            display = free_display()
            xvfb = subprocess.Popen(
                ["Xvfb", display, "-screen", "0", "1024x768x24", "-nolisten", "tcp"],
                stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL, start_new_session=True,
            )
            owned.append(process_identity(xvfb.pid))
            env = dict(os.environ, DISPLAY=display)
        record["display"] = display
        deadline = time.monotonic() + 5
        while not observer.connect(display):
            if time.monotonic() > deadline:
                raise RuntimeError(f"cannot open display {display}")
            time.sleep(0.02)
        xtest_id = xtest_device_id(env)
        record["xtest_pointer_id"] = xtest_id
        stream = RawStream(env)
        owned.append(stream.identity)
        if not stream.device_list_seen.wait(timeout=5):
            raise RuntimeError("xinput observer did not print its device list")
        time.sleep(0.3)
        example = subprocess.Popen(
            [str(binary)], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL, text=True, bufsize=1, env=env,
            start_new_session=True,
        )
        owned.append(process_identity(example.pid))
        if response(example) != {"event": "started", "phase": "waiting"}:
            raise RuntimeError("desktop did not begin in waiting state")
        scenario = Scenario(example, observer, stream, xtest_id, record)

        ready = scenario.command("connect")
        record["events"].append(ready)
        if ready.get("event") != "ready" or ready.get("phase") != "Ready(1)":
            raise RuntimeError("first control generation was not ready")
        first_epoch = ready["epoch"]
        first_children = children(example.pid)
        if len(first_children) != 2:
            raise RuntimeError("expected one capture and one input worker")
        workers += [process_identity(pid) for pid in first_children]
        if any(identity is None for identity in workers):
            raise RuntimeError("first worker identity disappeared")
        scenario.command("reset")
        scenario.lease_active = True

        scenario.step("1_centre", scenario.centre)
        scenario.step("3_press_without_motion", scenario.press_without_motion)
        scenario.step("4_conservation", scenario.conservation)
        scenario.step("5_buttons_two_and_three", scenario.buttons_two_and_three)
        scenario.step("6_wheel", scenario.wheel)
        scenario.step("7_release_on_disconnect", scenario.release_on_disconnect)
        scenario.step("8_no_lease_no_effect",
                      lambda info: scenario.no_lease_no_effect(info, first_epoch))

        second_children = children(example.pid)
        new_children = second_children - first_children
        if len(second_children) != 2 or len(new_children) != 1:
            raise RuntimeError("reconnect did not replace exactly one input worker")
        workers += [process_identity(pid) for pid in new_children]
        if any(identity is None for identity in workers):
            raise RuntimeError("second worker identity disappeared")
        scenario.lease_active = False
        example.stdin.write('{"op":"close"}\n')
        example.stdin.flush()
        closed = response(example)
        record["events"].append(closed)
        check_close(example, closed, first_children, second_children, workers)
        record["xtest_events"] = [
            {key: event[key] for key in ("kind", "detail", "dx", "dy")}
            for event in stream.snapshot() if event["source"] == xtest_id
        ]
        record["result"] = "passed"
    except Exception as error:
        record["failure"] = str(error)
    finally:
        signal.alarm(0)
        cleanup_errors = []
        for action in (lambda: stop_desktop_example(example, workers),
                       lambda: stream.stop() if stream else None,
                       lambda: observer.close() if observer else None,
                       lambda: stop_exact(xvfb)):
            try:
                action()
            except Exception as error:
                cleanup_errors.append(str(error))
        if cleanup_errors:
            record["cleanup_errors"] = cleanup_errors
            record["result"] = "failed"
        record["owned_processes_absent"] = all(absent(identity) for identity in owned + workers)
        if not record["owned_processes_absent"]:
            record["result"] = "failed"
        (evidence / "result.json").write_text(json.dumps(record, indent=2) + "\n")
    return 0 if record["result"] == "passed" else 1


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=pathlib.Path)
    parser.add_argument("--evidence", required=True, type=pathlib.Path)
    parser.add_argument("--revision", required=True)
    parser.add_argument("--display", help="use this existing X display instead of an owned Xvfb")
    args = parser.parse_args()
    raise SystemExit(run(args.binary, args.evidence, args.revision, args.display))


if __name__ == "__main__":
    main()
