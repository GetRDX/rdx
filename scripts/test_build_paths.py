#!/usr/bin/env python3
"""The build environment that keeps the build account's paths out of shipped binaries (scripts/build_paths.py)."""

import contextlib
import io
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))

import build_paths  # noqa: E402

HOME = Path("/home/builder")
ROOT = HOME / "work/rdx"
SEP = build_paths.SEPARATOR


def encoded(environment):
    return environment["CARGO_ENCODED_RUSTFLAGS"].split(SEP)


class RustEnvironmentTests(unittest.TestCase):
    def test_home_registry_and_checkout_are_remapped_with_the_most_specific_last(self):
        flags = encoded(build_paths.rust_environment({}, ROOT, HOME))
        self.assertEqual(flags, [
            f"--remap-path-prefix={HOME}=/rdx-home",
            f"--remap-path-prefix={HOME}/.cargo/registry=/rdx-registry",
            f"--remap-path-prefix={ROOT}=/rdx-source",
        ])

    def test_a_cargo_home_elsewhere_names_where_the_registry_is(self):
        flags = encoded(build_paths.rust_environment({"CARGO_HOME": "/opt/cargo"}, ROOT, HOME))
        self.assertIn("--remap-path-prefix=/opt/cargo/registry=/rdx-registry", flags)

    def test_flags_the_shell_already_set_are_kept_whichever_variable_holds_them(self):
        for name, value, expected in (
            ("RUSTFLAGS", "-C target-cpu=native -C link-arg=-fuse-ld=lld", ["-C", "target-cpu=native", "-C", "link-arg=-fuse-ld=lld"]),
            ("CARGO_BUILD_RUSTFLAGS", "-D warnings", ["-D", "warnings"]),
            ("CARGO_ENCODED_RUSTFLAGS", SEP.join(["-C", "link-arg=-Wl,-rpath,/a b"]), ["-C", "link-arg=-Wl,-rpath,/a b"]),
        ):
            with self.subTest(name):
                environment = build_paths.rust_environment({name: value}, ROOT, HOME)
                self.assertEqual(encoded(environment)[:len(expected)], expected)
                self.assertEqual(len(encoded(environment)), len(expected) + 3)
                # Cargo would ignore these once the encoded variable is there, so they are not left to mislead.
                self.assertNotIn("RUSTFLAGS", environment)
                self.assertNotIn("CARGO_BUILD_RUSTFLAGS", environment)

    def test_rustflags_is_split_as_cargo_splits_it_on_whitespace_with_quotes_meaning_nothing(self):
        environment = build_paths.rust_environment({"RUSTFLAGS": "-C link-arg='a b'  -D warnings"}, ROOT, HOME)
        self.assertEqual(encoded(environment)[:5], ["-C", "link-arg='a", "b'", "-D", "warnings"])

    def test_applying_it_twice_changes_nothing(self):
        once = build_paths.rust_environment({"RUSTFLAGS": "-D warnings", "CFLAGS": "-O2"}, ROOT, HOME)
        self.assertEqual(build_paths.rust_environment(once, ROOT, HOME), once)

    def test_a_per_target_flag_variable_is_refused_not_silently_dropped(self):
        with self.assertRaisesRegex(ValueError, "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS"):
            build_paths.rust_environment({"CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS": "-C a"}, ROOT, HOME)

    def test_the_c_compilers_are_told_the_same_maps_and_keep_their_own_flags(self):
        environment = build_paths.rust_environment({"CFLAGS": "-O2"}, ROOT, HOME)
        self.assertEqual(environment["CFLAGS"].split()[0], "-O2")
        self.assertIn(f"-ffile-prefix-map={ROOT}=/rdx-source", environment["CFLAGS"].split())
        self.assertEqual(environment["CXXFLAGS"].split()[0], f"-ffile-prefix-map={HOME}=/rdx-home")

    def test_a_path_with_a_space_is_left_out_of_the_c_flags_which_cc_would_split_and_the_build_says_so(self):
        told = io.StringIO()
        with contextlib.redirect_stderr(told):
            environment = build_paths.rust_environment({}, Path("/home/a b/rdx"), Path("/home/a b"))
        lines = told.getvalue().splitlines()
        self.assertEqual(len(lines), 1)
        self.assertIn("home folder, cargo registry, checkout", lines[0])
        self.assertNotIn("a b", lines[0])
        with contextlib.redirect_stderr(io.StringIO()) as quiet:
            build_paths.rust_environment({}, ROOT, HOME)
        self.assertEqual(quiet.getvalue(), "")
        self.assertNotIn("a b", environment["CFLAGS"])
        self.assertIn("--remap-path-prefix=/home/a b=/rdx-home", encoded(environment))


class PathCountTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.directory = Path(directory.name)

    def binary(self, content):
        path = self.directory / "binary"
        path.write_bytes(content)
        return path

    def test_every_occurrence_of_the_home_folder_and_the_checkout_is_counted(self):
        path = self.binary(b"\0panicked at /elsewhere/work/rdx/src/lib.rs\0/home/builder/.cargo/registry/src/x.rs\0")
        roots = build_paths.path_roots(Path("/elsewhere/work/rdx"), HOME)
        self.assertEqual(build_paths.path_count(path, roots), 2)

    def test_a_path_spelled_as_wide_characters_is_found_too(self):
        # MSVC's __FILEW__ and wide assertion strings are UTF-16 in the binary.
        path = self.binary(b"\0" + "/home/builder/.cargo/x.c".encode("utf-16-le") + b"\0")
        self.assertEqual(build_paths.path_count(path, build_paths.path_roots(ROOT, HOME)), 1)

    def test_a_remapped_binary_and_an_empty_file_hold_none(self):
        roots = build_paths.path_roots(ROOT, HOME)
        self.assertEqual(build_paths.path_count(self.binary(b"/rdx-home/x /rdx-source/y /rdx-registry/z"), roots), 0)
        self.assertEqual(build_paths.path_count(self.binary(b""), roots), 0)

    def test_a_checkout_inside_the_home_folder_is_covered_by_it_and_not_counted_twice(self):
        path = self.binary(b"/home/builder/work/rdx/src/lib.rs")
        self.assertEqual(build_paths.path_count(path, build_paths.path_roots(ROOT, HOME)), 1)

    def test_a_root_that_would_match_every_path_is_not_searched_for(self):
        self.assertEqual(build_paths.path_roots(Path("/work"), Path("/")), [])


class CheckCommandTests(unittest.TestCase):
    def run_check(self, *contents, root=ROOT):
        with tempfile.TemporaryDirectory() as directory:
            paths = []
            for index, content in enumerate(contents):
                paths.append(Path(directory) / f"binary{index}")
                paths[-1].write_bytes(content)
            error = io.StringIO()
            with contextlib.redirect_stderr(error):
                status = build_paths.main(["--root", str(root), "check", *map(str, paths)])
            return status, error.getvalue()

    def test_a_file_holding_the_checkout_path_is_refused_by_name_and_count_without_the_path(self):
        status, message = self.run_check(b"clean", f"at {ROOT}/src/a.rs {ROOT}/src/b.rs".encode())
        self.assertEqual(status, 1)
        self.assertEqual(message, "build_paths: binary1 holds 2 build path occurrences\n")

    def test_clean_files_pass_and_a_missing_one_is_an_error_not_a_pass(self):
        self.assertEqual(self.run_check(b"clean", b"/rdx-home/x")[0], 0)
        error = io.StringIO()
        with contextlib.redirect_stderr(error):
            self.assertEqual(build_paths.main(["check", "/nonexistent/binary"]), 2)


class ShellEnvironmentTests(unittest.TestCase):
    """What linux_ci_build.sh does with the command: a bash that evals its lines, then runs cargo."""

    def environment_seen_by_bash(self, environ):
        script = ('lines=$("$PYTHON" "$1" --root "$2" shell-env) || exit 9; eval "$lines"; '
                  'printf "%s" "$CARGO_ENCODED_RUSTFLAGS"; printf "|%s|%s" "${RUSTFLAGS-unset}" "${CFLAGS-unset}"')
        return subprocess.run(["bash", "-c", script, "bash", str(Path(build_paths.__file__)), str(ROOT)],
                              env={"PATH": os.environ["PATH"], "HOME": str(HOME), "PYTHON": sys.executable, **environ},
                              capture_output=True, text=True)

    def test_the_lines_remap_the_paths_keep_the_shells_flags_and_unset_the_variables_cargo_would_prefer(self):
        done = self.environment_seen_by_bash({"RUSTFLAGS": "-D warnings", "CFLAGS": "-O2"})
        self.assertEqual(done.returncode, 0, done.stderr)
        flags, rustflags, cflags = done.stdout.split("|")
        self.assertEqual(flags.split(SEP), ["-D", "warnings", f"--remap-path-prefix={HOME}=/rdx-home",
                                            f"--remap-path-prefix={HOME}/.cargo/registry=/rdx-registry",
                                            f"--remap-path-prefix={ROOT}=/rdx-source"])
        self.assertEqual(rustflags, "unset")
        self.assertTrue(cflags.startswith("-O2 -ffile-prefix-map="))

    def test_a_flag_that_cannot_be_kept_stops_the_script_with_the_reason(self):
        done = self.environment_seen_by_bash({"CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS": "-C a"})
        self.assertEqual(done.returncode, 9)
        self.assertIn("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS", done.stderr)


if __name__ == "__main__":
    unittest.main()
