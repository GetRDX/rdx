import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import ci_scope


class CiScopeTests(unittest.TestCase):
    def test_non_pr_events_always_run(self):
        for event in ("push", "workflow_dispatch", ""):
            for platform in ci_scope.PLATFORMS:
                self.assertTrue(ci_scope.should_run(platform, event, ["README.md"]))
                self.assertTrue(ci_scope.should_run_preview(platform, event, ["README.md"]))

    def test_empty_diff_fails_closed(self):
        for platform in ci_scope.PLATFORMS:
            self.assertTrue(ci_scope.should_run(platform, "pull_request", []))
            self.assertTrue(ci_scope.should_run_preview(platform, "pull_request", []))

    def test_docs_and_release_workflow_skip_all_native_platforms(self):
        non_native = [
            "README.md",
            "AGENTS.md",
            "docs/cli.md",
            ".github/workflows/release.yml",
            "scripts/release/publish_github.py",
            "scripts/test_release_scripts.py",
            "scripts/public_workflow_policy.py",
            "scripts/test_public_workflows.py",
            "formal/access-rule/AccessRule.tla",
        ]
        for platform in ci_scope.PLATFORMS:
            self.assertFalse(ci_scope.should_run(platform, "pull_request", non_native), platform)
            self.assertFalse(ci_scope.should_run_preview(platform, "pull_request", non_native), platform)

    def test_third_party_notices_is_exempt_from_markdown_skip(self):
        for platform in ci_scope.PLATFORMS:
            self.assertTrue(ci_scope.should_run(platform, "pull_request", ["THIRD-PARTY-NOTICES.md"]), platform)
            self.assertTrue(ci_scope.should_run_preview(platform, "pull_request", ["THIRD-PARTY-NOTICES.md"]), platform)

    def test_platform_specific_isolation(self):
        self.assertFalse(ci_scope.should_run("macos", "pull_request", ["crates/rdx-x11/src/lib.rs", "scripts/windows/build_interface.ps1"]))
        self.assertTrue(ci_scope.should_run("linux", "pull_request", ["crates/rdx-x11/src/lib.rs"]))
        self.assertTrue(ci_scope.should_run("windows", "pull_request", ["scripts/windows/build_interface.ps1"]))

        self.assertFalse(ci_scope.should_run("linux", "pull_request", ["apps/macos/Package.swift"]))
        self.assertFalse(ci_scope.should_run("windows", "pull_request", ["apps/macos/Package.swift"]))
        self.assertTrue(ci_scope.should_run("macos", "pull_request", ["apps/macos/Package.swift"]))

    def test_shared_code_and_unknown_files_always_run_every_platform(self):
        for path in (
            "Cargo.toml",
            "Cargo.lock",
            "crates/rdx-guest-page/src/lib.rs",
            "crates/rdx-host/src/direct_audio.rs",
            "crates/rdx-openh264/src/lib.rs",
            "native/presenter/test-presenter.mjs",
            "apps/interface/rdx-interface/src/main.rs",
            "scripts/ci_scope.py",
            "scripts/ci_preview.py",
            "THIRD-PARTY-NOTICES.md",
            "new_unclassified_file.rs",
        ):
            for platform in ci_scope.PLATFORMS:
                self.assertTrue(ci_scope.should_run(platform, "pull_request", [path]), (platform, path))

    def test_workflow_self_change_triggers_only_own_platform(self):
        self.assertTrue(ci_scope.should_run("macos", "pull_request", [".github/workflows/ci-macos.yml"]))
        self.assertFalse(ci_scope.should_run("linux", "pull_request", [".github/workflows/ci-macos.yml"]))
        self.assertFalse(ci_scope.should_run("windows", "pull_request", [".github/workflows/ci-macos.yml"]))

    def test_preview_skips_regular_pr_code_changes(self):
        for path in (
            "Cargo.toml",
            "Cargo.lock",
            "crates/rdx-host/src/direct_audio.rs",
            "apps/macos/Package.swift",
            "crates/rdx-x11/src/lib.rs",
            "scripts/windows/build_interface.ps1",
        ):
            for platform in ci_scope.PLATFORMS:
                self.assertFalse(ci_scope.should_run_preview(platform, "pull_request", [path]), (platform, path))

    def test_preview_triggers_on_preview_paths_and_own_workflow(self):
        for path in ("scripts/ci_preview.py", "THIRD-PARTY-NOTICES.md", "scripts/ci_scope.py"):
            for platform in ci_scope.PLATFORMS:
                self.assertTrue(ci_scope.should_run_preview(platform, "pull_request", [path]), (platform, path))

        for target in ci_scope.PLATFORMS:
            workflow = f".github/workflows/ci-{target}.yml"
            for platform in ci_scope.PLATFORMS:
                self.assertEqual(
                    ci_scope.should_run_preview(platform, "pull_request", [workflow]),
                    platform == target,
                    (platform, workflow),
                )

    def test_git_changed_files_reports_deleted_rename_sources_and_unquoted_paths(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            env = dict(os.environ, GIT_AUTHOR_NAME="Fixture", GIT_AUTHOR_EMAIL="fixture@example.invalid",
                       GIT_COMMITTER_NAME="Fixture", GIT_COMMITTER_EMAIL="fixture@example.invalid")

            def git(*args):
                return subprocess.check_output(["git", *args], cwd=repo, env=env, text=True).strip()

            git("init", "-qb", "main")
            source = repo / "crates" / "sample.rs"
            source.parent.mkdir(parents=True)
            source.write_text("fn sample() -> i32 {\n    42\n}\n", encoding="utf-8")
            git("add", ".")
            git("commit", "-qm", "base")
            base = git("rev-parse", "HEAD")
            git("update-ref", "refs/remotes/origin/main", base)

            git("checkout", "-qb", "rename-test")
            moved = repo / "docs" / "caf\u00e9.md"
            moved.parent.mkdir(parents=True)
            source.rename(moved)
            git("add", "-A")
            git("commit", "-qm", "rename source to markdown")

            old_cwd = os.getcwd()
            try:
                os.chdir(repo)
                changed = ci_scope.git_changed_files()
            finally:
                os.chdir(old_cwd)

            self.assertIn("crates/sample.rs", changed)
            self.assertIn("docs/caf\u00e9.md", changed)
            for platform in ci_scope.PLATFORMS:
                self.assertTrue(ci_scope.should_run(platform, "pull_request", changed), platform)

    def test_main_writes_run_and_preview_outputs(self):
        with tempfile.TemporaryDirectory() as tmp:
            out_path = Path(tmp) / "github_output"
            with mock.patch.object(ci_scope, "git_changed_files", return_value=["crates/rdx-host/src/direct_audio.rs"]):
                rc = ci_scope.main(["--platform", "macos", "--event", "pull_request", "--github-output", str(out_path)])
            self.assertEqual(rc, 0)
            self.assertEqual(out_path.read_text(encoding="utf-8").splitlines(), ["run=true", "preview=false"])

            out_path.write_text("", encoding="utf-8")
            with mock.patch.object(ci_scope, "git_changed_files", return_value=["scripts/ci_preview.py"]):
                rc = ci_scope.main(["--platform", "linux", "--event", "pull_request", "--github-output", str(out_path)])
            self.assertEqual(rc, 0)
            self.assertEqual(out_path.read_text(encoding="utf-8").splitlines(), ["run=true", "preview=true"])

            out_path.write_text("", encoding="utf-8")
            rc = ci_scope.main(["--platform", "windows", "--event", "push", "--github-output", str(out_path)])
            self.assertEqual(rc, 0)
            self.assertEqual(out_path.read_text(encoding="utf-8").splitlines(), ["run=true", "preview=true"])


if __name__ == "__main__":
    unittest.main()
