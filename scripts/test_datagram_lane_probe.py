"""Focused regression tests for datagram_lane_probe.py and route_handout_probe.py gap checks."""
import asyncio
import json
import math
import sys
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import datagram_lane_probe as lane  # noqa: E402
import route_handout_probe as route  # noqa: E402


class FakeWatch(lane.Watch):
    """A Watch whose observation window advances a synthetic page clock without sleeping."""

    def __init__(self, events, *, now_ms, cdp=None):
        super().__init__(cdp=cdp, events=list(events))
        self._now_ms = float(now_ms)

    async def poll(self) -> None:
        return None

    async def now(self) -> float:
        return max(self._now_ms, self.events[-1][0]) if self.events else self._now_ms

    async def watch(self, seconds: float) -> float:
        self._now_ms += seconds * 1000
        return await self.now()


class FakeCdp:
    def __init__(self, values=None):
        self._values = values or {}

    async def evaluate(self, expression: str):
        for key, value in self._values.items():
            if key in expression:
                return value
        return None

    async def send(self, method: str, params=None, timeout: float = 30):
        return {}


class LargestGap(unittest.TestCase):
    def test_rejects_fewer_than_min_frames_even_when_window_collapses(self):
        self.assertTrue(math.isinf(lane.largest_gap([], 1000.0, 1000.0)))
        self.assertTrue(math.isinf(lane.largest_gap([1000.0], 1000.0, 1000.0)))
        self.assertTrue(math.isinf(lane.largest_gap([1000.0], 1000.0, 16_000.0)))
        self.assertIsNone(lane.gap_ms(lane.largest_gap([1000.0], 1000.0, 1000.0)))

    def test_measures_trailing_freeze_to_window_end_and_healthy_stream_gaps(self):
        # Two frames 16 ms apart followed by a 15 s freeze must report the ~15 s trailing gap.
        frozen = lane.largest_gap([1000.0, 1016.0], 1000.0, 16_000.0)
        self.assertAlmostEqual(frozen, 14_984.0)
        self.assertEqual(lane.gap_ms(frozen), 14_984)
        # Healthy 100 ms cadence passes.
        healthy = [1000.0 + step * 100.0 for step in range(101)]
        self.assertAlmostEqual(lane.largest_gap(healthy, 1000.0, 11_000.0), 100.0)


class FrozenStreamRuns(unittest.TestCase):
    def test_run_f_fails_when_stream_freezes_after_initial_frames(self):
        # One frame at t=1000, or two frames at t=1000, 1016, then nothing for 15 s.
        for events in (
            [[1000.0, "decoded", 1, None]],
            [[1000.0, "decoded", 1, None], [1016.0, "decoded", 2, None]],
        ):
            watch = FakeWatch(events, now_ms=1016.0, cdp=FakeCdp())
            numbers = {}
            with self.assertRaises(lane.RunFailed) as raised:
                asyncio.run(lane.run_f(watch, mock.Mock(), numbers))
            self.assertIn("fresh pictures on the stream", str(raised.exception))
            self.assertFalse(numbers["fresh pictures on the stream"])

    def test_route_fallen_back_fails_when_protected_stream_freezes(self):
        corner = json.dumps({"indicator": None, "switch": None, "notice": route.FALLBACK_NOTICE})
        cdp = FakeCdp({"route-on": corner})
        events = [
            [1000.0, "handout", "asked", "POST"],
            [1010.0, "handout", "answered", 200],
            [1020.0, "socket", 1, json.dumps(["127.0.0.1:8443", "guest"])],
            [1030.0, "socketClose", 1, 1006],
            [1040.0, "fallBack", None, None],
            [1050.0, "socket", 2, json.dumps(["127.0.0.1:9443", "guest"])],
            [1060.0, "socketOpen", 2, None],
            [1100.0, "decoded", 1, None],
            [1116.0, "decoded", 2, None],
        ]
        watch = FakeWatch(events, now_ms=1116.0, cdp=cdp)
        rig = mock.Mock(said={"direct": "127.0.0.1:8443", "page": "https://127.0.0.1:9443/g/abc#secret"})
        numbers = {}
        with self.assertRaises(lane.RunFailed) as raised:
            asyncio.run(route.fallen_back(watch, rig, numbers, chosen=990.0))
        self.assertIn("fresh pictures on the protected route", str(raised.exception))
        self.assertGreaterEqual(numbers["largest_picture_gap_ms"], 9000)


if __name__ == "__main__":
    unittest.main()
