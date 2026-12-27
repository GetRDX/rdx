import argparse
import os
from pathlib import PurePosixPath
import subprocess

PLATFORMS = ("macos", "linux", "windows")

COMMON_SKIP_EXACT = frozenset({
    ".github/CODEOWNERS",
    ".github/PULL_REQUEST_TEMPLATE.md",
    ".github/allowed-contributors.json",
    ".github/workflows/check.yml",
    ".github/workflows/pr-contributor-gate.yml",
    ".github/workflows/release.yml",
    "scripts/check_access_model.sh",
    "scripts/check_guest_package.sh",
    "scripts/check_interface_version.py",
    "scripts/check_release_dependencies.sh",
    "scripts/check_viewer_dependencies.sh",
    "scripts/install_privacy_hooks.py",
    "scripts/privacy_check.py",
    "scripts/public_workflow_policy.py",
    "scripts/test_install_privacy_hooks.py",
    "scripts/test_privacy_check.py",
    "scripts/test_public_workflows.py",
    "scripts/test_release_scripts.py",
})

COMMON_SKIP_PREFIXES = (
    ".github/ISSUE_TEMPLATE/",
    "docs/",
    "formal/",
    "npm/",
    "scripts/release/",
)

MACOS_ONLY_EXACT = frozenset({
    ".github/workflows/ci-macos.yml",
    "scripts/app_bindings.py",
    "scripts/check_macos_continuity.py",
    "scripts/check_macos_features.sh",
    "scripts/macos_signing_session.py",
    "scripts/macos_startup_control.py",
    "scripts/package_macos_host.py",
    "scripts/test_app_bindings.py",
    "scripts/test_macos_continuity.py",
    "scripts/test_macos_continuity_boundary.py",
    "scripts/test_macos_launch.py",
    "scripts/test_macos_signing_session.py",
    "scripts/test_macos_startup_control.py",
    "scripts/update_macos_host.py",
    "scripts/verify_macos_launch.py",
    "scripts/verify_macos_signing.py",
})

MACOS_ONLY_PREFIXES = (
    "apps/macos/",
    "native/macos/",
    "scripts/app/",
)

LINUX_ONLY_EXACT = frozenset({
    ".github/workflows/ci-linux.yml",
    "scripts/check_linux_codecs.sh",
    "scripts/ci_linux_tool.sh",
    "scripts/package_linux_app.py",
    "scripts/test_package_linux_app.py",
    "scripts/test_verify_linux_x11_pointer.py",
    "scripts/verify_linux_lan_installed.py",
    "scripts/verify_linux_x11_desktop.py",
    "scripts/verify_linux_x11_input.py",
    "scripts/verify_linux_x11_pointer.py",
})

LINUX_ONLY_PREFIXES = (
    "crates/rdx-app-linux/",
    "crates/rdx-linux-sound/",
    "crates/rdx-vaapi/",
    "crates/rdx-wayland/",
    "crates/rdx-x11/",
)

WINDOWS_ONLY_EXACT = frozenset({
    ".github/workflows/ci-windows.yml",
    "scripts/package_windows_app.mjs",
    "scripts/package_windows_app.test.mjs",
    "scripts/package_windows_host.mjs",
    "scripts/package_windows_host.test.mjs",
    "scripts/test_windows_child_windows.py",
    "scripts/test_windows_work_root.py",
    "scripts/windows_component_archive.mjs",
    "scripts/windows_component_archive.test.mjs",
    "scripts/windows_work_root.py",
})

WINDOWS_ONLY_PREFIXES = (
    "crates/rdx-app-windows/",
    "crates/rdx-win-desktop/",
    "crates/rdx-windows-lifetime/",
    "crates/rdx-windows-task/",
    "native/windows/",
    "scripts/windows/",
)


MARKDOWN_EXEMPT = frozenset({
    "THIRD-PARTY-NOTICES.md",
})

PREVIEW_TRIGGER_EXACT = frozenset({
    "scripts/ci_preview.py",
    "THIRD-PARTY-NOTICES.md",
    "scripts/ci_scope.py",
})


def _matches_any(path, exact, prefixes):
    return path in exact or any(path.startswith(prefix) for prefix in prefixes)


def is_skippable(path, platform):
    norm = PurePosixPath(path).as_posix()
    if norm.endswith(".md") and norm not in MARKDOWN_EXEMPT:
        return True
    if _matches_any(norm, COMMON_SKIP_EXACT, COMMON_SKIP_PREFIXES):
        return True
    if platform == "macos":
        return _matches_any(norm, LINUX_ONLY_EXACT | WINDOWS_ONLY_EXACT, LINUX_ONLY_PREFIXES + WINDOWS_ONLY_PREFIXES)
    if platform == "linux":
        return _matches_any(norm, MACOS_ONLY_EXACT | WINDOWS_ONLY_EXACT, MACOS_ONLY_PREFIXES + WINDOWS_ONLY_PREFIXES)
    if platform == "windows":
        return _matches_any(norm, MACOS_ONLY_EXACT | LINUX_ONLY_EXACT, MACOS_ONLY_PREFIXES + LINUX_ONLY_PREFIXES)
    return False


def should_run(platform, event_name, changed_files):
    if platform not in PLATFORMS:
        return True
    if event_name != "pull_request":
        return True
    if not changed_files:
        return True
    return any(not is_skippable(path, platform) for path in changed_files)


def should_run_preview(platform, event_name, changed_files):
    if platform not in PLATFORMS:
        return True
    if event_name != "pull_request":
        return True
    if not changed_files:
        return True
    triggers = PREVIEW_TRIGGER_EXACT | {f".github/workflows/ci-{platform}.yml"}
    return any(PurePosixPath(path).as_posix() in triggers for path in changed_files)


def git_changed_files():
    try:
        base = subprocess.check_output(["git", "merge-base", "origin/main", "HEAD"], text=True).strip()
        if not base:
            return []
        output = subprocess.check_output(
            ["git", "-c", "core.quotepath=false", "diff", "--no-renames", "--name-only", base, "HEAD"],
            text=True,
        )
        return [line.strip() for line in output.splitlines() if line.strip()]
    except (OSError, subprocess.CalledProcessError):
        return []


def main(argv=None):
    parser = argparse.ArgumentParser()
    parser.add_argument("--platform", required=True, choices=PLATFORMS)
    parser.add_argument("--event", default=os.environ.get("GITHUB_EVENT_NAME", ""))
    parser.add_argument("--github-output", default=os.environ.get("GITHUB_OUTPUT", ""))
    args = parser.parse_args(argv)

    changed = git_changed_files() if args.event == "pull_request" else []
    run = should_run(args.platform, args.event, changed)
    preview = should_run_preview(args.platform, args.event, changed)
    run_value = "true" if run else "false"
    preview_value = "true" if preview else "false"
    print(f"platform={args.platform} event={args.event} changed={len(changed)} run={run_value} preview={preview_value}")
    if args.github_output:
        with open(args.github_output, "a", encoding="utf-8") as handle:
            handle.write(f"run={run_value}\n")
            handle.write(f"preview={preview_value}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
