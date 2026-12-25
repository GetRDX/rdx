#!/bin/sh
# Builds the development-only look probe (docs/latency.md, docs/superpowers/specs/2026-11-15-guest-pointer-lock-scope.md,
# section 3.2) for the machine this runs on, into --out DIR:
#   macOS: DIR/RDXLookProbe.app, a minimal ad-hoc signed bundle; start it with `open -n DIR/RDXLookProbe.app --args --log PATH ...`
#   Linux: DIR/rdx-look-probe (needs libX11 and libXi headers)
# Windows has no script: look_probe_win.cpp's header gives the cl line. The probe is never shipped.
set -eu

here="$(cd "$(dirname "$0")" && pwd)"
out=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        --out)
            [ "$#" -ge 2 ] || { echo "usage: build_look_probe.sh --out DIR" >&2; exit 2; }
            out="$2"
            shift 2
            ;;
        *)
            echo "usage: build_look_probe.sh --out DIR" >&2
            exit 2
            ;;
    esac
done
[ -n "$out" ] || { echo "usage: build_look_probe.sh --out DIR" >&2; exit 2; }

case "$(uname -s)" in
    Darwin)
        app="$out/RDXLookProbe.app"
        rm -rf "$app"
        mkdir -p "$app/Contents/MacOS"
        cat > "$app/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>io.getrdx.development.look-probe</string>
<key>CFBundleName</key><string>RDX Look Probe</string>
<key>CFBundleExecutable</key><string>rdx-look-probe</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>1.0</string>
<key>LSUIElement</key><false/>
<key>NSHighResolutionCapable</key><true/>
</dict></plist>
PLIST
        # Plain SSH shells can resolve a Command Line Tools SDK the linker rejects; pin the macOS SDK.
        SDKROOT="$(xcrun --sdk macosx --show-sdk-path)" xcrun --sdk macosx clang -fobjc-arc -O2 -Wall -Wextra -Werror \
            -mmacosx-version-min=13.0 -framework AppKit -framework GameController -framework QuartzCore \
            "$here/look_probe.m" -o "$app/Contents/MacOS/rdx-look-probe"
        codesign -s - --force "$app"
        echo "$app"
        ;;
    Linux)
        mkdir -p "$out"
        cc -O2 -Wall -Wextra -Werror "$here/look_probe_x11.c" -o "$out/rdx-look-probe" -lX11 -lXi
        echo "$out/rdx-look-probe"
        ;;
    *)
        echo "the look probe is built on macOS and Linux only; on Windows see the header of look_probe_win.cpp" >&2
        exit 2
        ;;
esac
