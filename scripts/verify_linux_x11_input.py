#!/usr/bin/env python3
"""Verify local RDX X11 input under one owned Xvfb and an independent Xlib observer."""

import argparse
import ctypes
import hashlib
import json
import os
import pathlib
import select
import signal
import struct
import subprocess
import sys
import time


def xlib():
    library = ctypes.CDLL("libX11.so.6")
    library.XOpenDisplay.argtypes = [ctypes.c_char_p]
    library.XOpenDisplay.restype = ctypes.c_void_p
    library.XCloseDisplay.argtypes = [ctypes.c_void_p]
    library.XDefaultRootWindow.argtypes = [ctypes.c_void_p]
    library.XDefaultRootWindow.restype = ctypes.c_ulong
    library.XQueryPointer.argtypes = [
        ctypes.c_void_p,
        ctypes.c_ulong,
        ctypes.POINTER(ctypes.c_ulong),
        ctypes.POINTER(ctypes.c_ulong),
        ctypes.POINTER(ctypes.c_int),
        ctypes.POINTER(ctypes.c_int),
        ctypes.POINTER(ctypes.c_int),
        ctypes.POINTER(ctypes.c_int),
        ctypes.POINTER(ctypes.c_uint),
    ]
    library.XQueryPointer.restype = ctypes.c_int
    return library


def pointer(library, display):
    root = library.XDefaultRootWindow(display)
    root_return = ctypes.c_ulong()
    child_return = ctypes.c_ulong()
    root_x = ctypes.c_int()
    root_y = ctypes.c_int()
    window_x = ctypes.c_int()
    window_y = ctypes.c_int()
    mask = ctypes.c_uint()
    found = library.XQueryPointer(
        display,
        root,
        ctypes.byref(root_return),
        ctypes.byref(child_return),
        ctypes.byref(root_x),
        ctypes.byref(root_y),
        ctypes.byref(window_x),
        ctypes.byref(window_y),
        ctypes.byref(mask),
    )
    if not found:
        raise RuntimeError("XQueryPointer failed")
    return root_x.value, root_y.value, mask.value


def read_event(process, timeout=5):
    ready, _, _ = select.select([process.stdout], [], [], timeout)
    if not ready:
        raise TimeoutError("example did not answer")
    line = process.stdout.readline()
    if not line:
        raise RuntimeError("example exited before response")
    return json.loads(line)


def command(process, value):
    process.stdin.write(json.dumps(value) + "\n")
    process.stdin.flush()
    return read_event(process)


def packet(grant, sequence, kind, body=b""):
    wire = b"RDXI\x01" + bytes([kind])
    wire += struct.pack(">QQQ", grant["epoch"], grant["token"], sequence)
    return {"op": "packet", "bytes": list(wire + body)}


def start_ticks(pid):
    try:
        value = pathlib.Path(f"/proc/{pid}/stat").read_bytes()
    except FileNotFoundError:
        return None
    end = value.rfind(b")")
    if end < 0:
        raise RuntimeError("invalid process identity")
    return int(value[end + 1 :].split()[19])


def identity(pid):
    ticks = start_ticks(pid)
    if ticks is None:
        raise RuntimeError("worker disappeared before identity observation")
    return {"pid": pid, "start_ticks": ticks}


def absent(owned):
    return owned is None or start_ticks(owned["pid"]) != owned["start_ticks"]


def stop_worker(owned):
    if absent(owned):
        return
    for signal_number in (signal.SIGTERM, signal.SIGKILL):
        if absent(owned):
            return
        try:
            os.kill(owned["pid"], signal_number)
        except ProcessLookupError:
            return
        for _ in range(50):
            if absent(owned):
                return
            time.sleep(0.02)


def stop_exact(process):
    if process is None or process.poll() is not None:
        return
    process.terminate()
    try:
        process.wait(timeout=2)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait(timeout=2)


def run(binary, proof):
    proof.mkdir(mode=0o700)
    record = {
        "schema": 1,
        "result": "failed",
        "verifier_sha256": hashlib.sha256(pathlib.Path(__file__).read_bytes()).hexdigest(),
    }
    xvfb = None
    example = None
    display = None
    library = None
    checks_passed = False

    def timed_out(_signum, _frame):
        raise TimeoutError("verification exceeded its 35-second deadline")

    signal.signal(signal.SIGALRM, timed_out)
    signal.alarm(35)
    try:
        if not binary.is_file() or not os.access(binary, os.X_OK):
            raise RuntimeError("native example is missing or not executable")
        record["binary_sha256"] = hashlib.sha256(binary.read_bytes()).hexdigest()
        library = xlib()
        number = next(
            n
            for n in range(210, 410)
            if not pathlib.Path(f"/tmp/.X11-unix/X{n}").exists()
            and not pathlib.Path(f"/tmp/.X{n}-lock").exists()
        )
        name = f":{number}"
        env = dict(os.environ, DISPLAY=name)
        xvfb = subprocess.Popen(
            ["Xvfb", name, "-screen", "0", "800x600x24", "-nolisten", "tcp"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
        )
        record["xvfb_identity"] = identity(xvfb.pid)
        for _ in range(100):
            if xvfb.poll() is not None:
                raise RuntimeError("owned Xvfb exited")
            display = library.XOpenDisplay(name.encode())
            if display:
                break
            time.sleep(0.03)
        if not display:
            raise RuntimeError("owned Xvfb did not become available")
        before = pointer(library, display)
        example = subprocess.Popen(
            [str(binary), str(proof / "example-evidence")],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            bufsize=1,
            env=env,
        )
        record["example_identity"] = identity(example.pid)
        captured = read_event(example)
        if captured.get("event") != "capture_ready":
            raise RuntimeError(f"capture was not ready: {captured.get('event')}")
        record["capture_identity"] = identity(captured["capture_pid"])
        started = command(example, {"op": "start_input"})
        if started.get("event") != "input_started":
            raise RuntimeError(f"input did not start: {started.get('event')}")
        record["input_identity"] = identity(started["input_pid"])
        ready = command(example, {"op": "initialize"})
        if ready.get("event") != "ready" or not ready.get("grant"):
            raise RuntimeError(f"input was not ready: {ready.get('event')}")
        grant = ready["grant"]
        reset = command(example, packet(grant, 1, 1))
        if reset.get("result") != "applied":
            raise RuntimeError(f"reset failed: {reset.get('error')}")
        normalized = (16384, 32768)
        target = (799 * normalized[0] // 65535, 599 * normalized[1] // 65535)
        moved = command(example, packet(grant, 2, 4, struct.pack(">HH", *normalized)))
        after = pointer(library, display)
        record["pointer_before"] = list(before[:2])
        record["pointer_after"] = list(after[:2])
        record["move_result"] = moved.get("result")
        if moved.get("result") != "applied" or after[:2] != target or before[:2] == target:
            raise RuntimeError("independent XQueryPointer did not observe the move")
        down = command(example, packet(grant, 3, 5, bytes([0, 1]) + struct.pack(">HH", *normalized)))
        held = pointer(library, display)
        record["button_down_result"] = down.get("result")
        record["button_held_observed"] = bool(held[2] & 0x100)
        if down.get("result") != "applied" or not record["button_held_observed"]:
            raise RuntimeError("independent XQueryPointer did not observe held button")
        time.sleep(1.25)
        released = pointer(library, display)
        record["button_released_after_lease"] = not bool(released[2] & 0x100)
        if not record["button_released_after_lease"]:
            raise RuntimeError("button stayed held after the accepted lease expired")
        closed = command(example, {"op": "close"})
        record["close_event"] = closed.get("event")
        record["capture_reaped_reported"] = closed.get("capture_reaped")
        record["input_reaped_reported"] = closed.get("cleanup", {}).get("reaped")
        example.wait(timeout=5)
        record["example_exit"] = example.returncode
        record["capture_absent"] = absent(record["capture_identity"])
        record["input_absent"] = absent(record["input_identity"])
        if not (example.returncode == 0 and record["capture_reaped_reported"]
                and record["input_reaped_reported"] and record["capture_absent"]
                and record["input_absent"]):
            raise RuntimeError("worker cleanup was not confirmed")
        checks_passed = True
    except Exception as error:
        record["failure"] = str(error)
    finally:
        signal.alarm(0)
        cleanup_errors = []
        if display:
            try:
                library.XCloseDisplay(display)
            except Exception as error:
                cleanup_errors.append(f"observer: {error}")
        try:
            stop_exact(example)
        except Exception as error:
            cleanup_errors.append(f"example: {error}")
        for kind in ("capture", "input"):
            owned = record.get(f"{kind}_identity")
            if owned:
                try:
                    stop_worker(owned)
                    record[f"{kind}_absent"] = absent(owned)
                except Exception as error:
                    cleanup_errors.append(f"{kind}: {error}")
        try:
            stop_exact(xvfb)
        except Exception as error:
            cleanup_errors.append(f"xvfb: {error}")
        record["example_exit"] = example.returncode if example else None
        record["xvfb_exit"] = xvfb.returncode if xvfb else None
        for kind in ("example", "xvfb"):
            try:
                record[f"{kind}_absent"] = absent(record.get(f"{kind}_identity"))
            except Exception as error:
                cleanup_errors.append(f"{kind} identity: {error}")
        cleanup_ok = (
            not cleanup_errors
            and record.get("xvfb_absent")
            and record.get("example_absent")
            and all(record.get(f"{kind}_absent", True) for kind in ("capture", "input"))
        )
        if cleanup_errors:
            record["cleanup_failure"] = cleanup_errors
        record["cleanup_confirmed"] = cleanup_ok
        if checks_passed and cleanup_ok:
            record["result"] = "passed"
        (proof / "result.json").write_text(json.dumps(record, indent=2, sort_keys=True) + "\n")
        print(str(proof / "result.json"))
    return 0 if record["result"] == "passed" else 1


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=pathlib.Path, required=True)
    parser.add_argument("--evidence", type=pathlib.Path, required=True)
    args = parser.parse_args()
    if not args.binary.is_absolute() or not args.evidence.is_absolute():
        parser.error("--binary and --evidence require absolute paths")
    sys.exit(run(args.binary, args.evidence))
