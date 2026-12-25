#!/usr/bin/env python3
"""Exercise native input protocol validation without launching a GUI or posting events."""
from concurrent.futures import ThreadPoolExecutor
import json
import pathlib
import subprocess
import sys
import tempfile
import unittest

SHARED_OBJC_UNITS = ("app_window.m", "viewing_notice.m", "tap_blocks.m", "audio_tap.m", "desktop_capture.m")


def app_window_sources(objs):
    """What a development build of desktop_capture.m and desktop_input.m links for the single-app window."""
    return [str(objs["app_window.m"]), "-framework", "AppKit", "-framework", "ApplicationServices"]


def capture_sources(objs):
    """What a development build of desktop_capture.m links besides it: the Core Audio tap, the single-app window and the
    viewing notice, whose window every display filter leaves out."""
    return [str(objs["audio_tap.m"]), str(objs["tap_blocks.m"]), str(objs["viewing_notice.m"]),
            "-framework", "CoreAudio", "-framework", "AudioToolbox", *app_window_sources(objs)]


@unittest.skipUnless(sys.platform == "darwin", "native AppKit protocol test requires macOS")
class InputProtocolTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls._shared_dir = tempfile.TemporaryDirectory(prefix="rdx-input-shared-objs-")
        native = pathlib.Path(__file__).resolve().parents[1] / "crates/rdx-host/native"
        cls.shared_objs = {}

        def compile_unit(name):
            out = pathlib.Path(cls._shared_dir.name) / (pathlib.Path(name).stem + ".o")
            subprocess.run([
                "xcrun", "clang", "-fobjc-arc", "-Wall", "-Wextra", "-Werror",
                "-mmacosx-version-min=13.0", "-c", str(native / name), "-o", str(out),
            ], check=True, capture_output=True, timeout=60)
            return name, out

        with ThreadPoolExecutor(max_workers=len(SHARED_OBJC_UNITS)) as pool:
            for name, out in pool.map(compile_unit, SHARED_OBJC_UNITS):
                cls.shared_objs[name] = out

    @classmethod
    def tearDownClass(cls):
        cls._shared_dir.cleanup()
    def test_input_polling_continues_in_termination_modal_mode(self):
        source = pathlib.Path(__file__).resolve().parents[1] / "crates/rdx-host/native/input_timer_test.m"
        with tempfile.TemporaryDirectory(prefix="rdx-input-timer-") as directory:
            binary = pathlib.Path(directory) / "timer-test"
            subprocess.run([
                "xcrun", "clang", "-fobjc-arc", "-Wall", "-Wextra", "-Werror",
                "-mmacosx-version-min=13.0", str(source), "-framework", "AppKit",
                "-framework", "CoreGraphics", "-framework", "ApplicationServices",
                "-framework", "Security", "-o", str(binary),
            ], check=True, capture_output=True, timeout=60)
            subprocess.run([str(binary)], check=True, capture_output=True, timeout=10)

    def test_input_wake_source_runs_promptly_in_default_and_modal_modes(self):
        source = pathlib.Path(__file__).resolve().parents[1] / "crates/rdx-host/native/input_wake_test.m"
        with tempfile.TemporaryDirectory(prefix="rdx-input-wake-") as directory:
            binary = pathlib.Path(directory) / "wake-test"
            subprocess.run([
                "xcrun", "clang", "-fobjc-arc", "-Wall", "-Wextra", "-Werror",
                "-mmacosx-version-min=13.0", str(source), "-framework", "AppKit",
                "-o", str(binary),
            ], check=True, capture_output=True, timeout=60)
            result = subprocess.run([str(binary)], check=True, capture_output=True, text=True, timeout=60)
            reports = [json.loads(line) for line in result.stdout.splitlines()]
            self.assertIn({"invalidated_source_fired": False, "coalesced_signals": 5, "performs": 1}, reports)
            modes = {report["mode"]: report for report in reports if "mode" in report}
            self.assertEqual(set(modes), {"default", "modal_panel"})
            for report in modes.values():
                self.assertGreaterEqual(report["signals"], 200)
                self.assertLess(report["p50_us"], 1000)
            print(result.stdout, end="", file=sys.stderr)

    def test_input_checks_permission_first_and_measures_the_per_event_checks(self):
        native = pathlib.Path(__file__).resolve().parents[1] / "crates/rdx-host/native"
        with tempfile.TemporaryDirectory(prefix="rdx-input-geometry-") as directory:
            binary = pathlib.Path(directory) / "geometry-test"
            subprocess.run([
                "xcrun", "clang", "-fobjc-arc", "-Wall", "-Wextra", "-Werror",
                "-mmacosx-version-min=13.0",
                str(native / "desktop_input_geometry_test.m"), str(self.shared_objs["desktop_capture.m"]),
                *capture_sources(self.shared_objs), "-framework", "AppKit", "-framework", "ApplicationServices",
                "-framework", "ScreenCaptureKit", "-framework", "CoreGraphics",
                "-framework", "CoreMedia", "-framework", "CoreVideo", "-o", str(binary),
            ], check=True, capture_output=True, timeout=60)
            result = subprocess.run([str(binary)], check=True, capture_output=True, text=True, timeout=300)
            reports = [json.loads(line) for line in result.stdout.splitlines()]
            self.assertTrue(any(report.get("permission_first") for report in reports))
            checks = {report["checks"]: report for report in reports if "checks" in report}
            self.assertEqual(set(checks), {"every_event", "gated_simulated"})
            for report in checks.values():
                self.assertEqual(report["iterations"], 10000)
            print(result.stdout, end="", file=sys.stderr)

    def test_viewer_sized_capture_keeps_input_geometry(self):
        native = pathlib.Path(__file__).resolve().parents[1] / "crates/rdx-host/native"
        source = native / "capture_viewport_test.m"
        with tempfile.TemporaryDirectory(prefix="rdx-capture-viewport-") as directory:
            binary = pathlib.Path(directory) / "viewport-test"
            subprocess.run([
                "xcrun", "clang", "-fobjc-arc", "-Wall", "-Wextra", "-Werror",
                "-mmacosx-version-min=13.0", str(source), *capture_sources(self.shared_objs), "-framework", "Foundation",
                "-framework", "ScreenCaptureKit", "-framework", "CoreGraphics",
                "-framework", "CoreMedia", "-framework", "CoreVideo", "-o", str(binary),
            ], check=True, capture_output=True, timeout=60)
            result = subprocess.run([str(binary)], check=True, capture_output=True, text=True, timeout=10)
            self.assertIn('"geometry_revision_kept":true', result.stdout)

    def test_a_still_reads_displays_on_the_main_thread_and_answers_capture_errors(self):
        native = pathlib.Path(__file__).resolve().parents[1] / "crates/rdx-host/native"
        with tempfile.TemporaryDirectory(prefix="rdx-still-capture-") as directory:
            binary = pathlib.Path(directory) / "still-capture-test"
            subprocess.run([
                "xcrun", "clang", "-fobjc-arc", "-Wall", "-Wextra", "-Werror",
                "-mmacosx-version-min=13.0", str(native / "still_capture_test.m"), str(self.shared_objs["desktop_capture.m"]),
                *capture_sources(self.shared_objs), "-framework", "Foundation", "-framework", "ScreenCaptureKit",
                "-framework", "CoreGraphics", "-framework", "CoreMedia", "-framework", "CoreVideo",
                "-framework", "ImageIO", "-o", str(binary),
            ], check=True, capture_output=True, timeout=120)
            result = subprocess.run([str(binary)], check=True, capture_output=True, text=True, timeout=30)
            self.assertIn("still capture checks passed", result.stdout)

    def test_capture_samples_fast_displays_at_the_library_rate(self):
        native = pathlib.Path(__file__).resolve().parents[1] / "crates/rdx-host/native"
        with tempfile.TemporaryDirectory(prefix="rdx-capture-rate-") as directory:
            binary = pathlib.Path(directory) / "rate-test"
            subprocess.run([
                "xcrun", "clang", "-std=c11", "-Wall", "-Wextra", "-Werror",
                str(native / "capture_rate_test.c"), "-o", str(binary),
            ], check=True, capture_output=True, timeout=60)
            result = subprocess.run([str(binary)], check=True, capture_output=True, text=True, timeout=10)
            self.assertIn("capture rate checks passed", result.stdout)
            binary = pathlib.Path(directory) / "frame-rate-test"
            subprocess.run([
                "xcrun", "clang", "-fobjc-arc", "-Wall", "-Wextra", "-Werror",
                "-mmacosx-version-min=13.0", str(native / "capture_frame_rate_test.m"),
                *capture_sources(self.shared_objs), "-framework", "Foundation", "-framework", "ScreenCaptureKit",
                "-framework", "CoreGraphics", "-framework", "CoreMedia", "-framework", "CoreVideo",
                "-o", str(binary),
            ], check=True, capture_output=True, timeout=60)
            result = subprocess.run([str(binary)], check=True, capture_output=True, text=True, timeout=10)
            self.assertIn('"capture_frame_rate_checked":true', result.stdout)

    def test_the_level_lowers_the_rate_and_compiles_for_both_encoders(self):
        native = pathlib.Path(__file__).resolve().parents[1] / "crates/rdx-host/native"
        with tempfile.TemporaryDirectory(prefix="rdx-capture-level-") as directory:
            binary = pathlib.Path(directory) / "level-test"
            subprocess.run([
                "xcrun", "clang", "-std=c11", "-Wall", "-Wextra", "-Werror",
                str(native / "capture_level_test.c"), "-o", str(binary),
            ], check=True, capture_output=True, timeout=60)
            result = subprocess.run([str(binary)], check=True, capture_output=True, text=True, timeout=10)
            self.assertIn("capture level checks passed", result.stdout)
            # The Windows encoder (direct_encoder.cpp) includes the rule as C++.
            subprocess.run([
                "xcrun", "clang++", "-std=c++17", "-Wall", "-Wextra", "-Werror", "-fsyntax-only",
                "-I", str(native), "-x", "c++", "-",
            ], input='#include "capture_level.h"\nint main() { return rdx_capture_level_fps(16, 16, 1) != 1; }\n',
                check=True, capture_output=True, text=True, timeout=60)

    def test_capture_stop_is_serialized_with_updates_and_bounded(self):
        source = pathlib.Path(__file__).resolve().parents[1] / "crates/rdx-host/native/capture_stop_test.c"
        with tempfile.TemporaryDirectory(prefix="rdx-capture-stop-") as directory:
            binary = pathlib.Path(directory) / "stop-test"
            subprocess.run([
                "xcrun", "clang", "-std=c11", "-Wall", "-Wextra", "-Werror", str(source),
                "-o", str(binary),
            ], check=True, capture_output=True, timeout=60)
            result = subprocess.run([str(binary)], check=True, capture_output=True, text=True, timeout=10)
            self.assertIn("capture stop checks passed", result.stdout)

    def test_tap_sound_is_cut_into_stamped_48_khz_blocks(self):
        native = pathlib.Path(__file__).resolve().parents[1] / "crates/rdx-host/native"
        with tempfile.TemporaryDirectory(prefix="rdx-tap-blocks-") as directory:
            binary = pathlib.Path(directory) / "tap-blocks-test"
            subprocess.run([
                "xcrun", "clang", "-fobjc-arc", "-Wall", "-Wextra", "-Werror",
                str(native / "tap_blocks_test.m"), str(native / "tap_blocks.m"),
                "-framework", "AudioToolbox", "-o", str(binary),
            ], check=True, capture_output=True, timeout=60)
            result = subprocess.run([str(binary)], check=True, capture_output=True, text=True, timeout=10)
            self.assertIn("tap blocks checks passed", result.stdout)

    def test_capture_repoint_passes_only_the_new_displays_samples(self):
        source = pathlib.Path(__file__).resolve().parents[1] / "crates/rdx-host/native/capture_repoint_test.c"
        with tempfile.TemporaryDirectory(prefix="rdx-capture-repoint-") as directory:
            binary = pathlib.Path(directory) / "repoint-test"
            subprocess.run([
                "xcrun", "clang", "-std=c11", "-Wall", "-Wextra", "-Werror", str(source),
                "-o", str(binary),
            ], check=True, capture_output=True, timeout=60)
            result = subprocess.run([str(binary)], check=True, capture_output=True, text=True, timeout=10)
            self.assertIn("capture repoint checks passed", result.stdout)

    def test_development_stop_fault_wedges_the_capture_stop(self):
        native = pathlib.Path(__file__).resolve().parents[1] / "crates/rdx-host/native"
        with tempfile.TemporaryDirectory(prefix="rdx-capture-stop-fault-") as directory:
            binary = pathlib.Path(directory) / "stop-fault-test"
            subprocess.run([
                "xcrun", "clang", "-fobjc-arc", "-Wall", "-Wextra", "-Werror",
                "-mmacosx-version-min=13.0", "-DRDX_RELEASE_HOST=0",
                str(native / "capture_stop_fault_test.m"), *capture_sources(self.shared_objs), "-framework", "Foundation",
                "-framework", "ScreenCaptureKit", "-framework", "CoreGraphics",
                "-framework", "CoreMedia", "-framework", "CoreVideo", "-o", str(binary),
            ], check=True, capture_output=True, timeout=60)
            # The wedged stops run through both deadlines (3 s, then 2 s).
            result = subprocess.run([str(binary)], check=True, capture_output=True, text=True, timeout=30)
            self.assertIn('"capture_stop_fault":"wedge"', result.stdout)

    def test_a_lost_stream_waits_only_for_a_lost_display_and_a_repoint_shows_once_delivered(self):
        native = pathlib.Path(__file__).resolve().parents[1] / "crates/rdx-host/native"
        with tempfile.TemporaryDirectory(prefix="rdx-capture-repoint-loss-") as directory:
            binary = pathlib.Path(directory) / "repoint-loss-test"
            subprocess.run([
                "xcrun", "clang", "-fobjc-arc", "-Wall", "-Wextra", "-Werror",
                "-mmacosx-version-min=13.0", "-DRDX_DESKTOP_CAPTURE_TESTING=1",
                str(native / "capture_repoint_loss_test.m"), *capture_sources(self.shared_objs), "-framework", "Foundation",
                "-framework", "ScreenCaptureKit", "-framework", "CoreGraphics",
                "-framework", "CoreMedia", "-framework", "CoreVideo", "-o", str(binary),
            ], check=True, capture_output=True, timeout=60)
            # The lost display's wait runs out after 2 s.
            result = subprocess.run([str(binary)], check=True, capture_output=True, text=True, timeout=30)
            self.assertIn('"capture_repoint_loss":"ok"', result.stdout)

    def test_capture_takes_the_tap_in_time_or_screen_capture_kit_and_closes_the_tap_first(self):
        native = pathlib.Path(__file__).resolve().parents[1] / "crates/rdx-host/native"
        with tempfile.TemporaryDirectory(prefix="rdx-capture-tap-") as directory:
            binary = pathlib.Path(directory) / "capture-tap-test"
            # The test stands in for audio_tap.m, so it is linked without it.
            subprocess.run([
                "xcrun", "clang", "-fobjc-arc", "-Wall", "-Wextra", "-Werror",
                "-mmacosx-version-min=13.0", str(native / "capture_tap_test.m"),
                str(self.shared_objs["viewing_notice.m"]), *app_window_sources(self.shared_objs), "-framework", "Foundation", "-framework", "ScreenCaptureKit",
                "-framework", "CoreGraphics", "-framework", "CoreMedia", "-framework", "CoreVideo",
                "-o", str(binary),
            ], check=True, capture_output=True, timeout=60)
            # The tap that starts too late waits out the 2 s start deadline.
            result = subprocess.run([str(binary)], check=True, capture_output=True, text=True, timeout=30)
            self.assertIn('"capture_tap":"ok"', result.stdout)

    def test_release_hosts_do_not_contain_the_stop_fault(self):
        source = pathlib.Path(__file__).resolve().parents[1] / "crates/rdx-host/native/desktop_capture.m"
        with tempfile.TemporaryDirectory(prefix="rdx-capture-release-") as directory:
            contents = {}
            for release in (0, 1):
                objects = pathlib.Path(directory) / f"desktop_capture_{release}.o"
                subprocess.run([
                    "xcrun", "clang", "-fobjc-arc", "-Wall", "-Wextra", "-Werror",
                    "-mmacosx-version-min=13.0", f"-DRDX_RELEASE_HOST={release}", "-c",
                    str(source), "-o", str(objects),
                ], check=True, capture_output=True, timeout=60)
                contents[release] = objects.read_bytes()
            self.assertIn(b"RDXDevelopmentCaptureStopFault", contents[0])
            self.assertNotIn(b"RDXDevelopmentCaptureStopFault", contents[1])
            self.assertNotIn(b"fault=wedge", contents[1])
            # Nor the Core Audio tap of the system sound (issue 171), nor its default.
            for development_only in (b"audio_capture source=tap", b"RDXDirectAudioTap"):
                self.assertIn(development_only, contents[0])
                self.assertNotIn(development_only, contents[1])
            # The single-app window is in both: the account's plan unlocks it, not the channel.
            for release in (0, 1):
                self.assertIn(b"capture_app_window requested", contents[release])
            # Both say why they took ScreenCaptureKit's sound in the line's one format.
            for release in (0, 1):
                self.assertIn(b"source=screencapturekit reason=not_requested status=0", contents[release])

    def test_app_window_shows_maps_and_sizes_only_the_window(self):
        source = pathlib.Path(__file__).resolve().parents[1] / "crates/rdx-host/native/app_window_rules_test.c"
        with tempfile.TemporaryDirectory(prefix="rdx-app-window-") as directory:
            binary = pathlib.Path(directory) / "app-window-test"
            subprocess.run([
                "xcrun", "clang", "-std=c11", "-Wall", "-Wextra", "-Werror", str(source),
                "-o", str(binary),
            ], check=True, capture_output=True, timeout=60)
            result = subprocess.run([str(binary)], check=True, capture_output=True, text=True, timeout=10)
            self.assertIn("app window checks passed", result.stdout)

    def test_an_app_window_release_off_the_window_lets_go_where_the_pointer_was(self):
        native = pathlib.Path(__file__).resolve().parents[1] / "crates/rdx-host/native"
        with tempfile.TemporaryDirectory(prefix="rdx-app-release-") as directory:
            binary = pathlib.Path(directory) / "app-release-test"
            subprocess.run([
                "xcrun", "clang", "-fobjc-arc", "-Wall", "-Wextra", "-Werror",
                "-mmacosx-version-min=13.0", str(native / "desktop_input_app_release_test.m"),
                str(self.shared_objs["desktop_capture.m"]), *capture_sources(self.shared_objs),
                "-framework", "ScreenCaptureKit", "-framework", "CoreGraphics",
                "-framework", "CoreMedia", "-framework", "CoreVideo", "-o", str(binary),
            ], check=True, capture_output=True, timeout=60)
            result = subprocess.run([str(binary)], check=True, capture_output=True, text=True, timeout=10)
            self.assertIn("app window release checks passed", result.stdout)

    def test_a_motion_moves_from_the_last_point_with_its_whole_movement_as_deltas(self):
        native = pathlib.Path(__file__).resolve().parents[1] / "crates/rdx-host/native"
        with tempfile.TemporaryDirectory(prefix="rdx-input-motion-") as directory:
            binary = pathlib.Path(directory) / "input-motion-test"
            subprocess.run([
                "xcrun", "clang", "-fobjc-arc", "-Wall", "-Wextra", "-Werror",
                "-mmacosx-version-min=13.0", str(native / "desktop_input_motion_test.m"),
                str(self.shared_objs["desktop_capture.m"]), *capture_sources(self.shared_objs),
                "-framework", "ScreenCaptureKit", "-framework", "CoreGraphics",
                "-framework", "CoreMedia", "-framework", "CoreVideo", "-o", str(binary),
            ], check=True, capture_output=True, timeout=60)
            result = subprocess.run([str(binary)], check=True, capture_output=True, text=True, timeout=10)
            self.assertIn("desktop input motion checks passed", result.stdout)

    def test_permission_reset_and_drag_panel_placement(self):
        source = pathlib.Path(__file__).resolve().parents[1] / "crates/rdx-host/native/permission_drag_rules_test.c"
        with tempfile.TemporaryDirectory(prefix="rdx-permission-drag-") as directory:
            binary = pathlib.Path(directory) / "permission-drag-test"
            subprocess.run([
                "xcrun", "clang", "-std=c11", "-Wall", "-Wextra", "-Werror", str(source),
                "-o", str(binary),
            ], check=True, capture_output=True, timeout=60)
            result = subprocess.run([str(binary)], check=True, capture_output=True, text=True, timeout=10)
            self.assertIn("permission drag checks passed", result.stdout)

    def test_stage_latency_histogram_summarizes_percentiles(self):
        source = pathlib.Path(__file__).resolve().parents[1] / "crates/rdx-host/native/stage_latency_test.c"
        with tempfile.TemporaryDirectory(prefix="rdx-stage-latency-") as directory:
            binary = pathlib.Path(directory) / "latency-test"
            subprocess.run([
                "xcrun", "clang", "-std=c11", "-Wall", "-Wextra", "-Werror", str(source),
                "-o", str(binary),
            ], check=True, capture_output=True, timeout=60)
            result = subprocess.run([str(binary)], check=True, capture_output=True, text=True, timeout=10)
            self.assertIn("stage latency checks passed", result.stdout)

    def test_balanced_release_uses_keycode_not_translated_text(self):
        source = pathlib.Path(__file__).resolve().parents[1] / "crates/rdx-input-target/native/protocol_test.m"
        with tempfile.TemporaryDirectory(prefix="rdx-input-protocol-") as directory:
            binary = pathlib.Path(directory) / "protocol-test"
            subprocess.run([
                "xcrun", "clang", "-fobjc-arc", "-Wall", "-Wextra", "-Werror",
                "-mmacosx-version-min=13.0", str(source), "-framework", "AppKit",
                "-framework", "CoreGraphics", "-o", str(binary),
            ], check=True, capture_output=True, timeout=60)
            result = subprocess.run([str(binary)], check=True, capture_output=True, text=True, timeout=10)
            self.assertEqual(result.stdout.count('"event":"received"'), 1)
            self.assertIn('"reason":"character_mismatch"', result.stdout)
            self.assertIn('"reason":"keycode_mismatch"', result.stdout)


if __name__ == "__main__":
    unittest.main()
