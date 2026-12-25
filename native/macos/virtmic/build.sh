#!/usr/bin/env bash
# Build a channel-parameterized, zero-entitlement macOS CoreAudio HAL
# AudioServerPlugIn bundle (RDXMicrophone*.driver).
#
# Usage:
#   ./build.sh --channel release|development|adhoc --out <dir> \
#              [--arch arm64|x86_64|universal] [--team-id <TEAMID>] \
#              [--sign <identity|- >] [--short-version 1.0.0] [--bundle-version 1]
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../../.." && pwd)"

CHANNEL=""
OUT_DIR=""
ARCH="$(uname -m)"
TEAM_ID=""
SIGN_ID=""
SIGN_SET=0
SHORT_VERSION="1.0.0"
BUNDLE_VERSION="1"

usage() {
    cat <<'EOF'
Usage: build.sh --channel release|development|adhoc --out <dir> [options]

Options:
  --channel <ch>        Build channel: release, development, or adhoc (required)
  --out <dir>           Output directory for the .driver bundle (required)
  --arch <arch>         Target arch: arm64, x86_64, or universal (default: host arch)
  --team-id <id>        10-char Apple Team ID compiled into csops check (required for release)
  --sign <identity>     codesign identity (default: "-" for dev/adhoc; certificate required for release)
  --short-version <v>   CFBundleShortVersionString (default: 1.0.0)
  --bundle-version <n>  CFBundleVersion (default: 1)
  -h, --help            Show this help
EOF
}

need_value() {
    if [[ $2 -lt 2 ]]; then
        echo "error: option '$1' requires a value" >&2
        usage >&2
        exit 2
    fi
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --channel)        need_value "$1" "$#"; CHANNEL="$2"; shift 2 ;;
        --out)            need_value "$1" "$#"; OUT_DIR="$2"; shift 2 ;;
        --arch)           need_value "$1" "$#"; ARCH="$2"; shift 2 ;;
        --team-id)        need_value "$1" "$#"; TEAM_ID="$2"; shift 2 ;;
        --sign)           need_value "$1" "$#"; SIGN_ID="$2"; SIGN_SET=1; shift 2 ;;
        --short-version)  need_value "$1" "$#"; SHORT_VERSION="$2"; shift 2 ;;
        --bundle-version) need_value "$1" "$#"; BUNDLE_VERSION="$2"; shift 2 ;;
        -h|--help)        usage; exit 0 ;;
        *)                echo "error: unknown argument: $1" >&2; usage >&2; exit 2 ;;
    esac
done

if [[ -z "$CHANNEL" || -z "$OUT_DIR" ]]; then
    echo "error: --channel and --out are required" >&2
    usage >&2
    exit 2
fi

case "$CHANNEL" in
    release)
        DRIVER_NAME="RDXMicrophone.driver"
        EXEC_NAME="RDXMicrophone"
        BUNDLE_ID="dev.panicisreal.rdx.audio.release"
        DISPLAY_NAME="RDX Microphone"
        FACTORY_UUID="7A8E41C0-5F3B-4E1A-9D21-6C0B4E8A0001"
        CHANNEL_DEFINE="RDX_VIRTMIC_CHANNEL_RELEASE=1"
        ;;
    development)
        DRIVER_NAME="RDXMicrophoneDevelopment.driver"
        EXEC_NAME="RDXMicrophoneDevelopment"
        BUNDLE_ID="dev.panicisreal.rdx.audio.development"
        DISPLAY_NAME="RDX Microphone Development"
        FACTORY_UUID="7A8E41C0-5F3B-4E1A-9D21-6C0B4E8A0002"
        CHANNEL_DEFINE="RDX_VIRTMIC_CHANNEL_DEVELOPMENT=1"
        ;;
    adhoc)
        DRIVER_NAME="RDXMicrophoneAdHoc.driver"
        EXEC_NAME="RDXMicrophoneAdHoc"
        BUNDLE_ID="dev.panicisreal.rdx.audio.adhoc"
        DISPLAY_NAME="RDX Microphone Ad Hoc"
        FACTORY_UUID="7A8E41C0-5F3B-4E1A-9D21-6C0B4E8A0003"
        CHANNEL_DEFINE="RDX_VIRTMIC_CHANNEL_ADHOC=1"
        ;;
    *)
        echo "error: invalid --channel '$CHANNEL' (expected release, development, or adhoc)" >&2
        exit 2
        ;;
esac

ARCH_FLAGS=()
case "$ARCH" in
    arm64)     ARCH_FLAGS=(-arch arm64) ;;
    x86_64)    ARCH_FLAGS=(-arch x86_64) ;;
    universal) ARCH_FLAGS=(-arch arm64 -arch x86_64) ;;
    *)
        echo "error: invalid --arch '$ARCH' (expected arm64, x86_64, or universal)" >&2
        exit 2
        ;;
esac

# Enforce signing & Team ID policy (AGENTS.md: never silently ad-hoc sign release).
if [[ "$CHANNEL" == "release" ]]; then
    if [[ -z "$TEAM_ID" ]]; then
        echo "error: --channel release requires --team-id <10-char Apple Team ID>" >&2
        exit 2
    fi
    if [[ $SIGN_SET -eq 0 || -z "$SIGN_ID" || "$SIGN_ID" == "-" ]]; then
        echo "error: --channel release refuses ad-hoc signing; pass --sign \"<certificate identity>\"" >&2
        exit 2
    fi
else
    if [[ $SIGN_SET -eq 0 ]]; then
        SIGN_ID="-"
    elif [[ -z "$SIGN_ID" ]]; then
        echo "error: --sign must not be empty" >&2
        exit 2
    fi
fi

TEAM_DEFINE_FLAGS=()
if [[ -n "$TEAM_ID" ]]; then
    if [[ ! "$TEAM_ID" =~ ^[A-Za-z0-9]{10}$ ]]; then
        echo "error: --team-id must be a 10-character alphanumeric Apple Team ID" >&2
        exit 2
    fi
    TEAM_DEFINE_FLAGS=("-DRDX_VIRTMIC_TEAM_ID=\"${TEAM_ID}\"")
fi

# Preserve caller CFLAGS safely (no globbing) and remap host/checkout paths out of binaries.
EXTRA_CFLAGS=()
if [[ -n "${CFLAGS:-}" ]]; then
    read -r -a EXTRA_CFLAGS <<< "$CFLAGS"
fi

PREFIX_MAP_FLAGS=()
if [[ -n "${HOME:-}" ]]; then
    PREFIX_MAP_FLAGS+=("-ffile-prefix-map=${HOME}=/rdx-home")
fi
PREFIX_MAP_FLAGS+=("-ffile-prefix-map=${REPO_ROOT}=/rdx-source")
PREFIX_MAP_FLAGS+=("-ffile-prefix-map=${SCRIPT_DIR}=/rdx-source/native/macos/virtmic")

mkdir -p "$OUT_DIR"
BUNDLE_PATH="${OUT_DIR%/}/${DRIVER_NAME}"
MACOS_DIR="${BUNDLE_PATH}/Contents/MacOS"
EXEC_PATH="${MACOS_DIR}/${EXEC_NAME}"
PLIST_PATH="${BUNDLE_PATH}/Contents/Info.plist"

rm -rf "$BUNDLE_PATH"
mkdir -p "$MACOS_DIR"

# Compile pure C11 AudioServerPlugIn MH_BUNDLE linking ONLY CoreFoundation + libSystem
# (never CoreAudio client HAL APIs; zero ObjC/Swift; zero entitlements).
clang \
    -std=c11 \
    -O2 \
    -Wall -Wextra -Werror \
    -fvisibility=hidden \
    -mmacosx-version-min=13.0 \
    "${ARCH_FLAGS[@]}" \
    "-D${CHANNEL_DEFINE}" \
    ${TEAM_DEFINE_FLAGS[@]+"${TEAM_DEFINE_FLAGS[@]}"} \
    ${EXTRA_CFLAGS[@]+"${EXTRA_CFLAGS[@]}"} \
    ${PREFIX_MAP_FLAGS[@]+"${PREFIX_MAP_FLAGS[@]}"} \
    -bundle \
    -framework CoreFoundation \
    "${SCRIPT_DIR}/driver.c" \
    "${SCRIPT_DIR}/ringbuf.c" \
    "${SCRIPT_DIR}/clock.c" \
    -o "$EXEC_PATH"

chmod 0755 "$EXEC_PATH"

# Render Contents/Info.plist from Info.plist.in without shell interpolation hazards.
python3 - "$SCRIPT_DIR/Info.plist.in" "$PLIST_PATH" \
    "$EXEC_NAME" "$BUNDLE_ID" "$DISPLAY_NAME" "$SHORT_VERSION" "$BUNDLE_VERSION" "$FACTORY_UUID" <<'PY'
import sys
from pathlib import Path

tmpl_path, out_path, exec_name, bundle_id, display_name, short_ver, bundle_ver, factory_uuid = sys.argv[1:]
text = Path(tmpl_path).read_text(encoding="utf-8")
replacements = {
    "@EXECUTABLE_NAME@": exec_name,
    "@BUNDLE_ID@": bundle_id,
    "@DISPLAY_NAME@": display_name,
    "@SHORT_VERSION@": short_ver,
    "@BUNDLE_VERSION@": bundle_ver,
    "@FACTORY_UUID@": factory_uuid,
}
for k, v in replacements.items():
    text = text.replace(k, v)
Path(out_path).write_text(text, encoding="utf-8")
PY

plutil -lint "$PLIST_PATH" >/dev/null

# Sign the bundle cleanly with zero entitlements. Never fall back from cert signing to ad-hoc.
SIGN_OUT=""
SIGN_RC=0
if [[ "$SIGN_ID" == "-" ]]; then
    SIGN_OUT="$(codesign --force --sign - "$BUNDLE_PATH" 2>&1)" || SIGN_RC=$?
else
    SIGN_OUT="$(codesign --force --sign "$SIGN_ID" --options runtime --timestamp "$BUNDLE_PATH" 2>&1)" || SIGN_RC=$?
fi
if [[ $SIGN_RC -ne 0 ]]; then
    echo "error: codesign failed (exit ${SIGN_RC}):" >&2
    if [[ -n "$SIGN_OUT" ]]; then
        printf '%s\n' "$SIGN_OUT" >&2
    fi
    rm -rf "$BUNDLE_PATH"
    exit "$SIGN_RC"
fi

# Verify signature integrity.
codesign --verify --deep --strict "$BUNDLE_PATH"

# Verify zero entitlements.
ENTITLEMENTS="$(codesign -d --entitlements :- "$BUNDLE_PATH" 2>/dev/null || true)"
if [[ "$ENTITLEMENTS" == *"<key>"* ]]; then
    echo "error: built driver unexpectedly contains entitlements" >&2
    exit 1
fi

# Verify exported factory symbol (and ensure no unintended exports).
EXPORTS="$(nm -gU "$EXEC_PATH" | awk '{print $NF}' | sort -u)"
if [[ "$EXPORTS" != "_RDXMicrophonePlugInFactory" ]]; then
    echo "error: unexpected exported symbols in ${EXEC_PATH}:" >&2
    echo "$EXPORTS" >&2
    exit 1
fi

# Verify the driver does not link client CoreAudio.framework APIs.
if otool -L "$EXEC_PATH" | grep -q "CoreAudio.framework"; then
    echo "error: AudioServerPlugIn must not link client CoreAudio.framework" >&2
    exit 1
fi

echo "Built ${BUNDLE_PATH} (channel=${CHANNEL}, arch=${ARCH}, bundle_id=${BUNDLE_ID}, entitlements=0)"
