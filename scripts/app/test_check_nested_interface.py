"""The release gate's proof that the app carries the interface where the Rust locator looks for it."""

import contextlib
import io
import json
import os
from pathlib import Path
import plistlib
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check_nested_interface as check

ROOT = Path(__file__).resolve().parents[2]
VERSION = check.workspace_version(ROOT)
APP = "RDX Development.app"
LOCATOR_NAME = "RDX Interface Development"


def stage(directory, *, name=LOCATOR_NAME, channel="development", executable=None, manifest_path=None,
          component=None, outcome="staged_unsigned", present=True):
    """An output directory as bundle.assemble leaves it, with the interface nested under `name`."""
    out = Path(directory) / "out"
    nested = out / APP / "Contents/Helpers" / f"{name}.app"
    if present:
        (nested / "Contents/MacOS").mkdir(parents=True)
        (nested / "Contents/Resources").mkdir()
        (nested / "Contents/Info.plist").write_bytes(plistlib.dumps({"CFBundleExecutable": executable or name}))
        (nested / "Contents/MacOS" / (executable or name)).write_bytes(b"program")
        (nested / "Contents/Resources/rdx-component.json").write_text(json.dumps(
            component or {"component": "interface", "channel": channel, "version": VERSION}))
    else:
        (out / APP).mkdir(parents=True)
    record = {"path": APP, "interface": {"path": manifest_path or f"Contents/Helpers/{name}.app"}}
    (out / "manifest.json").write_text(json.dumps(
        {"outcome": outcome, "components": {"app": record}}))
    return out


class LocatorNameTests(unittest.TestCase):
    def test_the_names_are_read_from_the_rust_locator(self):
        self.assertEqual(check.locator_name(ROOT, "development"), LOCATOR_NAME)
        self.assertEqual(check.locator_name(ROOT, "release"), "RDX Interface")

    def test_a_locator_without_its_name_is_refused(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "crates/rdx-control/src").mkdir(parents=True)
            (root / "crates/rdx-control/src/interface.rs").write_text("pub const MAC_RELEASE_NAME: &str = \"X\";\n")
            with self.assertRaisesRegex(check.CheckError, "MAC_DEVELOPMENT_NAME"):
                check.locator_name(root, "development")


class NestingTests(unittest.TestCase):
    def verify(self, **options):
        with tempfile.TemporaryDirectory() as directory:
            check.verify_nesting(stage(directory, **options), ROOT, "development")

    def test_an_app_that_holds_the_interface_where_the_locator_looks_passes(self):
        self.verify()

    def test_an_app_without_the_interface_where_the_locator_looks_is_refused(self):
        for message, options in (
                ("holds no interface", {"present": False}),
                # Nested under a name the Rust locator does not look for: the app would never launch it.
                ("not where the locator looks", {"name": "RDX Interface Renamed"}),
                ("not where the locator looks", {"manifest_path": "Contents/Helpers/Elsewhere.app"}),
                ("component manifest", {"component": {"component": "app", "channel": "development",
                                                      "version": VERSION}}),
                ("component manifest", {"channel": "release"}),
                ("component manifest", {"component": {"component": "interface", "channel": "development",
                                                      "version": "0.0.0"}}),
                ("executable", {"executable": "Other"}),
                ("not an unsigned", {"outcome": "signed"})):
            with self.subTest(message=message, options=options), self.assertRaisesRegex(check.CheckError, message):
                self.verify(**options)


class MainTests(unittest.TestCase):
    def test_the_interface_is_built_and_nested_in_an_unsigned_app_whose_stand_in_is_that_same_program(self):
        with tempfile.TemporaryDirectory() as directory:
            out = Path(directory) / "result"
            built = Path(directory) / "target/interface-bundle/release/rdx-interface"
            staged = stage(directory)

            def assemble(executable, interface, destination, metadata, version, revision, identity, requirement,
                         skip_signing, channel):
                staged.rename(destination)
                return {}

            with mock.patch.object(check.bundle, "build_interface_executable", return_value=built) as build, \
                    mock.patch.object(check.bundle, "interface_executable", return_value=built), \
                    mock.patch.object(check.bundle, "assemble", side_effect=assemble) as assembled, \
                    mock.patch.dict(os.environ, {"RDX_BUILD_CHANNEL": "development"}), \
                    mock.patch.object(sys, "argv", ["check_nested_interface.py", "--out", str(out)]), \
                    contextlib.redirect_stdout(io.StringIO()):
                self.assertEqual(check.main(), 0)
            build.assert_called_once_with("development")
            (call,) = assembled.call_args_list
            executable, interface, destination = call.args[:3]
            self.assertEqual((executable, interface, destination), (built, built, out))
            # Unsigned and release-gate only: nothing is signed here, whatever the environment holds.
            self.assertEqual((call.args[7], call.args[8], call.args[9]), (None, True, "development"))

    def test_a_channel_other_than_development_is_refused_before_anything_is_built(self):
        with mock.patch.object(check.bundle, "build_interface_executable") as build, \
                mock.patch.dict(os.environ, {"RDX_BUILD_CHANNEL": "release"}), \
                mock.patch.object(sys, "argv", ["check_nested_interface.py", "--out", "/nowhere"]), \
                contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            check.main()
        build.assert_not_called()


if __name__ == "__main__":
    unittest.main()
