#!/usr/bin/env python3
"""Drive the X11 desktop core under an owned Xvfb and observe native input."""

import argparse
import ctypes
import hashlib
import json
import os
import pathlib
import select
import signal
import subprocess
import time


class Observer:
    def __init__(self):
        self.x11 = ctypes.CDLL("libX11.so.6")
        self.x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
        self.x11.XOpenDisplay.restype = ctypes.c_void_p
        self.x11.XDefaultRootWindow.argtypes = [ctypes.c_void_p]
        self.x11.XDefaultRootWindow.restype = ctypes.c_ulong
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


def process_identity(pid):
    try:
        stat = pathlib.Path(f"/proc/{pid}/stat").read_bytes()
    except FileNotFoundError:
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


def check_frame(frame, stage="initial"):
    if (frame.get("event") != "frame"
            or (frame.get("width"), frame.get("height"), frame.get("bytes")) != (800, 600, 1_920_000)):
        raise RuntimeError(f"did not observe a real full-size X11 frame ({stage})")


def response(process, timeout=8):
    if not select.select([process.stdout], [], [], timeout)[0]:
        raise TimeoutError("desktop example did not answer")
    line = process.stdout.readline()
    if not line:
        raise RuntimeError("desktop example exited before response")
    value = json.loads(line)
    if value.get("event") in ("command_failed", "start_failed", "close_failed"):
        raise RuntimeError(f"desktop example reported {value.get('error')}")
    return value


def command(process, operation, **fields):
    process.stdin.write(json.dumps({"op": operation, **fields}) + "\n")
    process.stdin.flush()
    return response(process)


def until(check, timeout=2):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = check()
        if value:
            return value
        time.sleep(0.02)
    raise TimeoutError("native observation did not reach expected state")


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


def run(binary, evidence, revision):
    evidence.mkdir(mode=0o700)
    record = {
        "schema": 1,
        "result": "failed",
        "revision": revision,
        "verifier_sha256": hashlib.sha256(pathlib.Path(__file__).read_bytes()).hexdigest(),
        "events": [],
    }
    xvfb = example = observer = None
    owned = []
    workers = []

    def timed_out(_signal, _frame):
        raise TimeoutError("verification exceeded 45 seconds")

    signal.signal(signal.SIGALRM, timed_out)
    signal.alarm(45)
    try:
        if not binary.is_file() or not os.access(binary, os.X_OK):
            raise RuntimeError("native desktop example is missing or not executable")
        record["binary_sha256"] = hashlib.sha256(binary.read_bytes()).hexdigest()
        observer = Observer()
        number = next(n for n in range(210, 410)
                      if not pathlib.Path(f"/tmp/.X11-unix/X{n}").exists()
                      and not pathlib.Path(f"/tmp/.X{n}-lock").exists())
        display = f":{number}"
        xvfb = subprocess.Popen(
            ["Xvfb", display, "-screen", "0", "800x600x24", "-nolisten", "tcp"],
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL, start_new_session=True,
        )
        owned.append(process_identity(xvfb.pid))
        until(lambda: observer.connect(display))
        before = observer.pointer()
        env = dict(os.environ, DISPLAY=display)
        example = subprocess.Popen(
            [str(binary)], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL, text=True, bufsize=1, env=env,
            start_new_session=True,
        )
        owned.append(process_identity(example.pid))
        started = response(example)
        if started != {"event": "started", "phase": "waiting"}:
            raise RuntimeError("desktop did not begin in waiting state")
        ready = command(example, "connect")
        record["events"].append(ready)
        if ready.get("event") != "ready" or ready.get("phase") != "Ready(1)":
            raise RuntimeError("first control generation was not ready")
        first_epoch = ready["epoch"]
        first_children = children(example.pid)
        record["first_children_count"] = len(first_children)
        if len(first_children) != 2:
            raise RuntimeError("expected one capture and one input worker")
        first_identities = [process_identity(pid) for pid in first_children]
        if any(identity is None for identity in first_identities):
            raise RuntimeError("first worker identity disappeared")
        workers += first_identities
        frame = command(example, "frame")
        record["events"].append(frame)
        check_frame(frame, "initial")
        command(example, "reset")
        command(example, "move", x=16384, y=32768)
        moved = until(lambda: value if (value := observer.pointer())[:2] == (199, 299) else None)
        if before[:2] == moved[:2]:
            raise RuntimeError("pointer already occupied target before the move")
        record["pointer_after_move"] = list(moved[:2])
        command(example, "button", edge="down", x=16384, y=32768)
        until(lambda: value if (value := observer.pointer())[2] & 0x100 else None)
        record["button_held_observed"] = True
        disconnected = command(example, "disconnect")
        record["events"].append(disconnected)
        if disconnected.get("cleared") is not True:
            raise RuntimeError("disconnect retained a frame or grant")
        until(lambda: value if not (value := observer.pointer())[2] & 0x100 else None, 1.5)
        record["button_released_on_disconnect"] = True
        ready_again = command(example, "connect")
        record["events"].append(ready_again)
        if (ready_again.get("event") != "ready" or ready_again.get("epoch", 0) <= first_epoch
                or ready_again.get("phase") != "Ready(2)"):
            raise RuntimeError("reconnect did not publish a strictly newer grant")
        second_children = children(example.pid)
        new_children = second_children - first_children
        if len(second_children) != 2 or len(new_children) != 1:
            raise RuntimeError("reconnect did not replace exactly one input worker")
        second_identities = [process_identity(pid) for pid in new_children]
        if any(identity is None for identity in second_identities):
            raise RuntimeError("second worker identity disappeared")
        workers += second_identities
        command(example, "reset")
        reconnect_frame = command(example, "frame")
        record["events"].append(reconnect_frame)
        check_frame(reconnect_frame, "reconnect")
        example.stdin.write('{"op":"close"}\n')
        example.stdin.flush()
        closed = response(example)
        example.wait(timeout=6)
        record["events"].append(closed)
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
        if not all(absent(identity) for identity in workers):
            raise RuntimeError("a native capture or input worker survived close")
        record["result"] = "passed"
    except Exception as error:
        record["failure"] = str(error)
    finally:
        signal.alarm(0)
        cleanup_errors = []
        for action in (lambda: stop_desktop_example(example, workers),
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
    args = parser.parse_args()
    raise SystemExit(run(args.binary, args.evidence, args.revision))


if __name__ == "__main__":
    main()
