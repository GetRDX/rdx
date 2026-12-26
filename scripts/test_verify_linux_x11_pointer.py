#!/usr/bin/env python3
"""Check that the pointer verifier reads real `xinput test-xi2 --root` output."""

import os
import pathlib
import signal
import subprocess
import sys
import time
import unittest
from unittest import mock

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import verify_linux_x11_desktop as desktop_verifier  # noqa: E402
from verify_linux_x11_pointer import Xi2Parser, process_identity, stop_desktop_example  # noqa: E402

# The RawMotion, Motion and DeviceChanged blocks are copied from a real Xvfb run;
# the button blocks use the same layout (RawButtonPress 15, RawButtonRelease 16)
# and the last RawMotion comes from another source device.
OBSERVER_OUTPUT = """\
⎡ Virtual core pointer                    \tid=2\t[master pointer  (3)]
⎜   ↳ Virtual core XTEST pointer              \tid=4\t[slave  pointer  (2)]
EVENT type 1 (DeviceChanged)
    device: 2 (4)
    time: 410296972
    reason: SlaveSwitch
\tReporting 3 classes:
\t\tClass originated from: 4. Type: XIValuatorClass

EVENT type 17 (RawMotion)
    device: 2 (4)
    time:   410296972
    detail: 0
    flags:
    valuators:
          0: 100.00 (100.00)
          1: 0.00 (0.00)

EVENT type 6 (Motion)
    device: 4 (4)
    time: 410296972
    detail: 0
    flags:
    root: 700.00/400.00
    valuators:
        0: 800.00
    windows: root 0x1df event 0x1df child 0x400007
EVENT type 17 (RawMotion)
    device: 2 (4)
    time:   410297176
    detail: 0
    flags:
    valuators:
          1: -37.00 (-37.00)

EVENT type 15 (RawButtonPress)
    device: 2 (4)
    time:   410297300
    detail: 3
    flags:
    valuators:

EVENT type 16 (RawButtonRelease)
    device: 2 (4)
    time:   410297400
    detail: 3
    flags:
    valuators:

EVENT type 17 (RawMotion)
    device: 2 (6)
    time:   410297500
    detail: 0
    flags:
    valuators:
          0: 9.00 (9.00)

"""


class Xi2ParserTest(unittest.TestCase):
    def test_reads_raw_events_with_source_and_absent_valuators_as_zero(self):
        parser = Xi2Parser()
        for number, line in enumerate(OBSERVER_OUTPUT.splitlines(keepends=True)):
            parser.feed(line, float(number))
        parser.finish()
        seen = [(e["kind"], e["source"], e["detail"], e["dx"], e["dy"]) for e in parser.events]
        self.assertEqual(seen, [
            ("motion", 4, 0, 100.0, 0.0),
            ("motion", 4, 0, 0.0, -37.0),
            ("press", 4, 3, 0.0, 0.0),
            ("release", 4, 3, 0.0, 0.0),
            ("motion", 6, 0, 9.0, 0.0),
        ])


class ProcessIdentityTest(unittest.TestCase):
    def test_process_disappearing_during_stat_read_is_absent(self):
        with mock.patch.object(pathlib.Path, "read_bytes", side_effect=ProcessLookupError):
            self.assertIsNone(process_identity(123))

    def test_stat_read_permission_error_propagates(self):
        with mock.patch.object(pathlib.Path, "read_bytes", side_effect=PermissionError):
            with self.assertRaises(PermissionError):
                process_identity(123)


@unittest.skipUnless(os.name == "posix", "requires POSIX process groups and signals")
class WorkerTeardownAndFrameTests(unittest.TestCase):
    @staticmethod
    def _pid_alive(pid):
        try:
            os.kill(pid, 0)
            return True
        except ProcessLookupError:
            return False

    def _wait_pid_gone(self, pid, timeout=2.0):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if not self._pid_alive(pid):
                return True
            time.sleep(0.02)
        return not self._pid_alive(pid)

    def test_stop_desktop_example_gives_graceful_eof_shutdown_to_workers(self):
        script = (
            "import subprocess, sys;"
            "w = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)']);"
            "print(w.pid, flush=True);"
            "sys.stdin.read();"
            "w.terminate(); w.wait(timeout=2)"
        )
        process = subprocess.Popen(
            [sys.executable, "-c", script],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            text=True, bufsize=1, start_new_session=True,
        )
        worker_pid = int(process.stdout.readline().strip())
        try:
            stop_desktop_example(process, [])
            self.assertEqual(process.returncode, 0)
            self.assertTrue(self._wait_pid_gone(worker_pid))
        finally:
            if self._pid_alive(worker_pid):
                os.kill(worker_pid, signal.SIGKILL)

    def test_stop_desktop_example_kills_stuck_example_and_worker_process_group(self):
        # Parent spawns a worker and blocks forever ignoring EOF and SIGTERM,
        # simulating a wedged desktop example on timeout/failure.
        script = (
            "import signal, subprocess, sys, time;"
            "signal.signal(signal.SIGTERM, signal.SIG_IGN);"
            "w = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)']);"
            "print(w.pid, flush=True);"
            "time.sleep(30)"
        )
        process = subprocess.Popen(
            [sys.executable, "-c", script],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            text=True, bufsize=1, start_new_session=True,
        )
        worker_pid = int(process.stdout.readline().strip())
        try:
            stop_desktop_example(process, [])
            self.assertIsNotNone(process.poll())
            self.assertTrue(self._wait_pid_gone(worker_pid))
        finally:
            if self._pid_alive(worker_pid):
                os.kill(worker_pid, signal.SIGKILL)

    def test_desktop_reconnect_frame_validator_rejects_empty_or_wrong_frames(self):
        valid = {"event": "frame", "width": 800, "height": 600, "timestamp_us": 100, "bytes": 1_920_000}
        desktop_verifier.check_frame(valid, "reconnect")
        for bad in (
            {"event": "frame", "width": 0, "height": 0, "bytes": 0},
            {"event": "frame", "width": 800, "height": 600, "bytes": 100},
            {"event": "queued", "width": 800, "height": 600, "bytes": 1_920_000},
            {},
        ):
            with self.subTest(frame=bad), self.assertRaisesRegex(RuntimeError, "full-size X11 frame"):
                desktop_verifier.check_frame(bad, "reconnect")


if __name__ == "__main__":
    unittest.main()
