#!/usr/bin/env bash
# Self-contained Python unit tests for the public getrdx/rdx repository.
#
#   scripts/python_tests.sh
#
# Environment:
#   RDX_GATE_PYTHON       Python 3.12+ interpreter (default: python3)
#   RDX_PYTHON_TEST_JOBS  Max parallel worker count (default: min(6, CPU count); 1 for serial)

set -euo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$ROOT"

PYTHON=${RDX_GATE_PYTHON:-python3}
# Opt-in graphical AppKit CLI harnesses or non-unittest helpers that require an interactive desktop.
PYTHON_EXCLUDED="test_clipboard_fixture_reconcile.py test_capture_termination.py test_permission_guide.py"
# Suites that invoke macOS-only tools (BSD ps, /bin/zsh, sysctl, Xcode/Swift bindings) run on macOS.
MACOS_SUITES=(test_host_process_observation.py test_latency_bench.py test_app_bindings.py test_input_target.py test_audio_lag.py test_latency_decide.py)
if [[ "$#" == 1 && "$1" == --macos-only && "$(uname -s)" == Darwin ]]; then
  for suite in "${MACOS_SUITES[@]}"; do
    [[ -f "scripts/$suite" ]] || { echo "missing macOS suite $suite"; exit 1; }
  done
elif [[ "$#" != 0 ]]; then
  echo "Use no arguments, or --macos-only on macOS." >&2
  exit 2
elif [[ "$(uname -s)" != Darwin ]]; then
  PYTHON_EXCLUDED="$PYTHON_EXCLUDED ${MACOS_SUITES[*]}"
fi
export PYTHONDONTWRITEBYTECODE=1

command -v "$PYTHON" >/dev/null || { echo "missing tool: $PYTHON"; exit 1; }
"$PYTHON" -c 'import sys; sys.exit(sys.version_info < (3, 12))' ||
  { echo "Python 3.12 or newer is required, found $("$PYTHON" -c 'import sys; print("%d.%d" % sys.version_info[:2])')"; exit 1; }

shopt -s nullglob
files=()
for file in scripts/test_*.py scripts/*_test.py scripts/app/test_*.py; do
  name=$(basename "$file")
  [[ " $PYTHON_EXCLUDED " == *" $name "* ]] && continue
  [[ "$#" == 0 || " ${MACOS_SUITES[*]} " == *" $name "* ]] || continue
  files+=("$file")
done

compile_only=()
if [ "$(uname -s)" = Darwin ] && command -v xcrun >/dev/null 2>&1 && xcrun --find clang >/dev/null 2>&1; then
  for opt_script in scripts/test_permission_guide.py scripts/test_capture_termination.py; do
    [ -f "$opt_script" ] && compile_only+=("$opt_script")
  done
fi

"$PYTHON" - "$PYTHON" "${#files[@]}" "${files[@]}" "${compile_only[@]}" <<'PY'
import concurrent.futures
import os
import shlex
import signal
import subprocess
import sys
import threading
import time

python_exe = sys.argv[1]
file_count = int(sys.argv[2])
test_files = sys.argv[3:3 + file_count]
compile_scripts = sys.argv[3 + file_count:]

PRIORITY = {
    path: index
    for index, path in enumerate((
        "scripts/test_windows_child_windows.py",
        "scripts/test_privacy_check.py",
        "scripts/test_gui_lock.py",
        "scripts/test_public_workflows.py",
    ))
}

tasks = []
for path in test_files:
    directory, name = os.path.split(path)
    tasks.append((
        PRIORITY.get(path, len(PRIORITY)),
        path,
        [python_exe, "-m", "unittest", "discover", "-s", directory, "-t", directory, "-p", name],
    ))
for script in compile_scripts:
    tasks.append((
        len(PRIORITY) + 1,
        f"{script} --compile-only",
        [python_exe, script, "--compile-only"],
    ))
tasks.sort(key=lambda item: (item[0], item[1]))

raw_jobs = os.environ.get("RDX_PYTHON_TEST_JOBS", "").strip()
if raw_jobs:
    try:
        jobs = int(raw_jobs)
    except ValueError:
        print(f"invalid RDX_PYTHON_TEST_JOBS: {raw_jobs!r}", file=sys.stderr)
        sys.exit(2)
    if jobs < 1:
        print(f"RDX_PYTHON_TEST_JOBS must be >= 1, got {jobs}", file=sys.stderr)
        sys.exit(2)
else:
    jobs = min(6, os.cpu_count() or 4)
jobs = max(1, min(jobs, len(tasks) or 1))

print_lock = threading.Lock()
proc_lock = threading.Lock()
active_procs: set[subprocess.Popen] = set()
cancelled = threading.Event()


def handle_signal(signum, _frame):
    cancelled.set()
    with proc_lock:
        for proc in list(active_procs):
            try:
                proc.terminate()
            except OSError:
                pass


signal.signal(signal.SIGINT, handle_signal)
signal.signal(signal.SIGTERM, handle_signal)


def run_one(item):
    _, label, cmd = item
    if cancelled.is_set():
        return label, 130
    started = time.monotonic()
    proc = subprocess.Popen(
        cmd,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    with proc_lock:
        active_procs.add(proc)
    try:
        output, _ = proc.communicate()
    finally:
        with proc_lock:
            active_procs.discard(proc)
    elapsed = int(time.monotonic() - started)
    with print_lock:
        print(f"+ {shlex.join(cmd)}")
        if output:
            sys.stdout.write(output)
            if not output.endswith("\n"):
                sys.stdout.write("\n")
        if proc.returncode != 0:
            print(f"FAILED: {label}")
        print(f"{label} {elapsed}s", flush=True)
    return label, proc.returncode


failed_labels = []
if jobs == 1:
    for item in tasks:
        label, rc = run_one(item)
        if rc != 0:
            failed_labels.append(label)
else:
    with concurrent.futures.ThreadPoolExecutor(max_workers=jobs) as pool:
        for label, rc in pool.map(run_one, tasks):
            if rc != 0:
                failed_labels.append(label)

if failed_labels:
    print("Failed suites:", ", ".join(failed_labels))
print(f"{len(tasks)} python test files, {len(failed_labels)} failed")
sys.exit(1 if failed_labels or cancelled.is_set() else 0)
PY
