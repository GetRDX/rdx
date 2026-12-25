#!/usr/bin/env python3

import importlib.util
import json
import os
from pathlib import Path
import selectors
import signal
import subprocess
import sys
import time
import unittest
from unittest import mock


SCRIPT = Path(__file__).with_name("verify_lan_discovery.py")
SPEC = importlib.util.spec_from_file_location("verify_lan_discovery", SCRIPT)
verifier = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(verifier)


@unittest.skipUnless(os.name == "posix", "requires POSIX pipes and signals")
class ProbeTests(unittest.TestCase):
    def run_owned(self, code, *, timeout=2, output_limit=None, patches=()):
        children = []
        real_popen = subprocess.Popen

        def tracked(*args, **kwargs):
            child = real_popen(*args, **kwargs)
            children.append(child)
            return child

        active = [mock.patch.object(verifier.subprocess, "Popen", side_effect=tracked)]
        active.append(mock.patch.object(verifier, "WATCHDOG_SECONDS", timeout))
        if output_limit is not None:
            active.append(mock.patch.object(verifier, "OUTPUT_LIMIT", output_limit))
        active.extend(patches)
        try:
            with active[0]:
                with active[1]:
                    entered = []
                    try:
                        for patcher in active[2:]:
                            entered.append(patcher)
                            patcher.start()
                        result = verifier.run_probe([sys.executable, "-c", code])
                        self.assertEqual(len(children), 1)
                        self.assertIsNotNone(children[0].poll())
                        return result
                    finally:
                        for patcher in reversed(entered):
                            patcher.stop()
        finally:
            for child in children:
                if child.poll() is None:
                    child.terminate()
                    try:
                        child.wait(timeout=1)
                    except subprocess.TimeoutExpired:
                        child.kill()
                        child.wait(timeout=1)

    def test_natural_nonzero_retains_streams_and_reaps(self):
        result = self.run_owned(
            "import sys; print('out', flush=True); print('err', file=sys.stderr, flush=True); raise SystemExit(7)"
        )
        self.assertEqual(result["exit_code"], 7)
        self.assertEqual(result["watchdog"], "natural_exit")
        self.assertTrue(result["reaped"])
        self.assertEqual(result["streams"]["stdout"], b"out\n")
        self.assertEqual(result["streams"]["stderr"], b"err\n")

    @unittest.skipUnless(hasattr(signal, "SIGTERM"), "requires POSIX signals")
    def test_timeout_terminates_and_reaps(self):
        result = self.run_owned("import time; time.sleep(10)", timeout=0.15)
        self.assertEqual(result["watchdog"], "sigterm")
        self.assertTrue(result["reaped"])
        self.assertIn("deadline exceeded", result["error"])
        self.assertLess(result["exit_code"], 0)

    @unittest.skipUnless(hasattr(signal, "SIGKILL"), "requires POSIX signals")
    def test_ignored_term_is_killed_and_reaped(self):
        code = (
            "import signal,time;"
            "signal.signal(signal.SIGTERM,signal.SIG_IGN);"
            "print('ready',flush=True);"
            "time.sleep(10)"
        )
        started = time.monotonic()
        result = self.run_owned(code, timeout=0.4)
        self.assertEqual(result["streams"]["stdout"], b"ready\n")
        self.assertEqual(result["watchdog"], "sigkill")
        self.assertTrue(result["reaped"])
        self.assertLess(time.monotonic() - started, 4)

    def test_output_cap_retains_prefix_and_reaps(self):
        result = self.run_owned(
            "import os,time; os.write(1,b'x'*8192); time.sleep(10)",
            timeout=2,
            output_limit=1024,
        )
        self.assertEqual(result["streams"]["stdout"], b"x" * 1024)
        self.assertIn("exceeded limit", result["error"])
        self.assertTrue(result["reaped"])

    def test_healthy_slow_teardown_after_closing_pipes_is_not_killed(self):
        code = (
            "import os, time;"
            "os.write(1, b'done\\n');"
            "os.close(1); os.close(2);"
            "time.sleep(0.35)"
        )
        result = self.run_owned(code, timeout=3)
        self.assertEqual(result["exit_code"], 0)
        self.assertEqual(result["watchdog"], "natural_exit")
        self.assertIsNone(result["error"])
        self.assertTrue(result["reaped"])
        self.assertEqual(result["streams"]["stdout"], b"done\n")

    @unittest.skipUnless(hasattr(signal, "SIGKILL"), "requires POSIX signals")
    def test_output_cap_with_ignored_sigterm_escalates_cleanly_to_sigkill(self):
        for close_pipes in (False, True):
            with self.subTest(close_pipes=close_pipes):
                close_snippet = "os.close(1); os.close(2);" if close_pipes else ""
                code = (
                    "import os, signal, time;"
                    "signal.signal(signal.SIGTERM, signal.SIG_IGN);"
                    "os.write(1, b'x' * 8192);"
                    f"{close_snippet}"
                    "time.sleep(10)"
                )
                started = time.monotonic()
                result = self.run_owned(code, timeout=6, output_limit=1024)
                elapsed = time.monotonic() - started
                self.assertEqual(result["streams"]["stdout"], b"x" * 1024)
                self.assertEqual(result["watchdog"], "sigkill")
                self.assertEqual(result["error"], "probe stdout exceeded limit")
                self.assertTrue(result["reaped"])
                self.assertLess(elapsed, 3.5)

    def test_selector_interrupt_returns_failure_and_reaps(self):
        class InterruptingSelector(selectors.DefaultSelector):
            def select(self, timeout=None):
                raise KeyboardInterrupt

        result = self.run_owned(
            "import time; time.sleep(10)",
            patches=(mock.patch.object(verifier.selectors, "DefaultSelector", InterruptingSelector),),
        )
        self.assertIn("KeyboardInterrupt", result["error"])
        self.assertTrue(result["reaped"])

    def test_selector_setup_failure_reaps_created_child(self):
        children = []
        real_popen = subprocess.Popen

        def tracked(*args, **kwargs):
            child = real_popen(*args, **kwargs)
            children.append(child)
            return child

        try:
            with mock.patch.object(verifier.subprocess, "Popen", side_effect=tracked):
                with mock.patch.object(
                    verifier.selectors, "DefaultSelector", side_effect=RuntimeError("selector failed")
                ):
                    result = verifier.run_probe([sys.executable, "-c", "import time; time.sleep(10)"])
            self.assertIn("selector failed", result["error"])
            self.assertTrue(result["reaped"])
            self.assertIsNotNone(children[0].returncode)
        finally:
            for child in children:
                if child.poll() is None:
                    child.kill()
                    child.wait(timeout=1)


class ParserTests(unittest.TestCase):
    def event(self, phase):
        return json.dumps({"event": "phase", "phase": phase})

    def final(self):
        return json.dumps(
            {
                "event": "final",
                "report": {
                    "schema_version": 1,
                    "result": "passed",
                    "port": verifier.PUBLIC_PORT,
                    "scope": "same_mac_native_lan_discovery",
                },
            }
        )

    def test_missing_or_reordered_lifecycle_is_rejected(self):
        phases = [
            "browser_started",
            "store_opened",
            "publication_available",
            "record_available",
            "withdrawn",
            "record_removed",
            "record_remained_absent",
            "publication_available",
            "record_republished",
            "final_withdrawn",
            "final_record_removed",
            "endpoint_rebound",
        ]
        for altered in (phases[:-1], [phases[1], phases[0], *phases[2:]]):
            with self.subTest(phases=altered):
                stdout = "\n".join([*(self.event(phase) for phase in altered), self.final()])
                with self.assertRaisesRegex(ValueError, "unexpected lifecycle"):
                    verifier.parse_events(stdout)


if __name__ == "__main__":
    unittest.main()
