#!/usr/bin/env python3
"""Build a channel-specific native host bundle without requesting permissions."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import plistlib
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import tomllib
from xml.parsers.expat import ExpatError

ROOT = Path(__file__).resolve().parents[1]
LOCAL_NETWORK_USAGE_DESCRIPTION = "RDX connects to your devices on the local network to share your desktop."
# A development host captures this Mac's sound with a Core Audio process tap (issue 171), which macOS lets an app use
# only with this text; release hosts keep ScreenCaptureKit's sound and do not carry it.
AUDIO_CAPTURE_USAGE_DESCRIPTION = "RDX shares this Mac's sound with the device you are sharing your desktop with."
BONJOUR_SERVICE = "_rdx._tcp"
# One icon for every RDX bundle; System Settings lists the host and its input helper by it.
ICON_FILE = "rdx.icns"
ICON_SOURCE = ROOT / "assets/icon" / ICON_FILE
# What each app's own Local Network check announces for a moment and browses for
# (`rdx_session::lan::discovery::CHECK_SERVICE`). macOS refuses a browse of a type the app does not declare.
CHECK_SERVICE = "_rdx-lncheck._tcp"
CHANNELS = {
    "adhoc": ("RDX Host Ad Hoc", "dev.panicisreal.rdx.host.adhoc", None),
    "development": ("RDX Host Development", "dev.panicisreal.rdx.host.development", "Apple Development:"),
    "release": ("RDX Host", "dev.panicisreal.rdx.host.release", "Developer ID Application:"),
}
VIRTMIC_HAL_DIR = "Contents/Library/Audio/Plug-Ins/HAL"
VIRTMIC_DRIVERS = {
    "adhoc": ("RDXMicrophoneAdHoc.driver", "dev.panicisreal.rdx.audio.adhoc"),
    "development": ("RDXMicrophoneDevelopment.driver", "dev.panicisreal.rdx.audio.development"),
    "release": ("RDXMicrophone.driver", "dev.panicisreal.rdx.audio.release"),
}


def run(args, **kwargs):
    result = subprocess.run(args, capture_output=True, timeout=300, **kwargs)
    if result.returncode:
        raise RuntimeError(f"{Path(args[0]).name} failed (exit {result.returncode}); no private signing output was printed")
    return result


def signing_identity(channel):
    prefix = CHANNELS[channel][2]
    if prefix is None:
        return "-"
    value = os.environ.get("RDX_SIGNING_IDENTITY", "")
    if not re.fullmatch(r"[A-Fa-f0-9]{40}", value):
        raise ValueError("Set RDX_SIGNING_IDENTITY locally to the selected certificate's SHA-1 fingerprint")
    identities = run(["security", "find-identity", "-v", "-p", "codesigning"]).stdout.decode()
    matches = re.findall(r'\b([A-Fa-f0-9]{40})\s+"([^"\n]+)"', identities)
    if not any(key.lower() == value.lower() and label.startswith(prefix) for key, label in matches):
        raise ValueError("The selected identity is unavailable or does not match the signing channel")
    return value


def stage_icon(bundle):
    destination = bundle / "Contents/Resources" / ICON_FILE
    destination.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(ICON_SOURCE, destination)


def stage_input_target(bundle, source):
    binary = source.read_bytes()
    if binary[:4] != b"\xcf\xfa\xed\xfe":
        raise ValueError("Input target must be a native Mach-O executable")
    target = bundle / "Contents/Helpers/RDX Input Target.app"
    executable = target / "Contents/MacOS/rdx-input-target"
    executable.parent.mkdir(parents=True)
    executable.write_bytes(binary)
    executable.chmod(0o755)
    metadata = {
        "CFBundleExecutable": "rdx-input-target",
        "CFBundleIdentifier": "dev.panicisreal.rdx.input-target",
        "CFBundleName": "RDX Input Target",
        "CFBundleIconFile": ICON_FILE,
        "CFBundlePackageType": "APPL",
        "CFBundleVersion": "1",
        "LSMinimumSystemVersion": "13.0",
        "NSHighResolutionCapable": True,
        "NSPrincipalClass": "NSApplication",
    }
    (target / "Contents/Info.plist").write_bytes(plistlib.dumps(metadata))
    stage_icon(target)
    return target


def stage_media_library(bundle, source, host):
    if not source.is_absolute() or source.name != "librdx_media.dylib":
        raise ValueError("Media library must be an absolute path to librdx_media.dylib")
    binary = source.read_bytes()
    host_binary = host.read_bytes()
    if len(binary) < 32 or binary[:4] != b"\xcf\xfa\xed\xfe":
        raise ValueError("Media library must be a thin 64-bit Mach-O dylib")
    _, cpu, _, kind = struct.unpack_from("<IIII", binary)
    if kind != 6 or cpu not in (0x100000c, 0x1000007):
        raise ValueError("Media library must be a native Mach-O dylib")
    if (
        len(host_binary) < 32
        or host_binary[:4] != binary[:4]
        or struct.unpack_from("<I", host_binary, 4)[0] != cpu
    ):
        raise ValueError("Media library architecture must match the host")
    identity = run(["/usr/bin/otool", "-D", str(source)]).stdout.decode().splitlines()[1:]
    if identity != ["@rpath/librdx_media.dylib"]:
        raise ValueError("Media library install name must be @rpath/librdx_media.dylib")
    dependencies = run(["/usr/bin/otool", "-L", str(source)]).stdout.decode().splitlines()[1:]
    names = [line.strip().split(" (", 1)[0] for line in dependencies]
    if not names or names[0] != identity[0] or any(
        not name.startswith(("/usr/lib/", "/System/Library/")) or ".." in Path(name).parts
        for name in names[1:]
    ):
        raise ValueError("Media library has unexpected non-system dependencies")
    destination = bundle / "Contents/Frameworks/librdx_media.dylib"
    destination.parent.mkdir(parents=True, exist_ok=True)
    destination.write_bytes(binary)
    destination.chmod(0o755)
    return destination


def stage_component_manifest(bundle, version, channel, architecture):
    if not isinstance(version, str) or not re.fullmatch(
        r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)"
        r"(?:-(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)"
        r"(?:\.(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*))*)?"
        r"(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?", version
    ):
        raise ValueError("Component version must be a valid workspace semantic version")
    if not isinstance(channel, str) or channel not in CHANNELS:
        raise ValueError("Unsupported component channel")
    if architecture not in ("aarch64", "x86_64"):
        raise ValueError("Unsupported component architecture")
    manifest = {
        "component": "host",
        "version": version,
        "channel": channel,
        "architecture": architecture,
        "control_protocol": 4,
        "session_protocol": 4,
        "media_abi": 6,
    }
    destination = bundle / "Contents/Resources/rdx-component.json"
    destination.parent.mkdir(parents=True, exist_ok=True)
    destination.write_text(json.dumps(manifest, indent=2) + "\n")
    return destination


def stage_permission_guide_capability(bundle):
    capability = {
        "schema_version": 1,
        "guide_api": 1,
        "restart_once": True,
        "control_protocol": 4,
    }
    destination = bundle / "Contents/Resources/rdx-permission-guide.json"
    destination.parent.mkdir(parents=True, exist_ok=True)
    destination.write_text(json.dumps(capability, indent=2) + "\n")
    return destination


def stage_startup_capability(bundle, identifier):
    if identifier not in {values[1] for values in CHANNELS.values()}:
        raise ValueError("Unsupported startup bundle identifier")
    agent_name = f"{identifier}.startup.plist"
    agent = {
        "Label": f"{identifier}.startup",
        "BundleProgram": "Contents/MacOS/rdx-host",
        "ProgramArguments": ["rdx-host", "startup-service"],
        "LimitLoadToSessionType": "Aqua",
        "RunAtLoad": True,
        "KeepAlive": False,
        "ExitTimeOut": 60,
    }
    agent_path = bundle / "Contents/Library/LaunchAgents" / agent_name
    agent_path.parent.mkdir(parents=True, exist_ok=True)
    agent_path.write_bytes(plistlib.dumps(agent, sort_keys=True))
    capability = {
        "schema_version": 1,
        "startup_api": 1,
        "agent_plist": agent_name,
        "lifetime_transfer": True,
        "minimum_os": "13.0",
    }
    capability_path = bundle / "Contents/Resources/rdx-startup.json"
    capability_path.parent.mkdir(parents=True, exist_ok=True)
    capability_path.write_text(json.dumps(capability, indent=2) + "\n")
    return capability_path, agent_path


def host_architecture(binary):
    if len(binary) < 32 or binary[:4] != b"\xcf\xfa\xed\xfe":
        raise ValueError("Host must be a thin 64-bit Mach-O executable")
    _, cpu, _, kind = struct.unpack_from("<IIII", binary)
    if kind != 2 or cpu not in (0x100000c, 0x1000007):
        raise ValueError("Host must be a supported Mach-O executable")
    return {0x100000c: "aarch64", 0x1000007: "x86_64"}[cpu]


STABLE_BUILD_NUMBER = 10000
MAX_RC_NUMBER = STABLE_BUILD_NUMBER - 1
_BUNDLE_VERSION = re.compile(r"([0-9]+\.[0-9]+\.[0-9]+)(?:-rc\.([1-9][0-9]*))?(?:\+[0-9A-Za-z.-]+)?\Z")


def bundle_versions(version):
    """Return (CFBundleShortVersionString, CFBundleVersion) for a semver product version.

    Apple accepts only digits and dots, so the short version is the numeric core and the
    build version appends a fourth component. Ordering stays monotonic per core:
    X.Y.Z-rc.N -> X.Y.Z.N (1..9999) and stable X.Y.Z -> X.Y.Z.10000, so every release
    candidate sorts below its stable release. Other prerelease labels are rejected because
    they have no defined position in that order. The app's bundle step (scripts/app/bundle.py)
    takes its versions from here."""
    match = _BUNDLE_VERSION.match(version) if isinstance(version, str) else None
    if match is None or (match[2] is not None and int(match[2]) > MAX_RC_NUMBER):
        raise ValueError("Unsupported product version for bundle metadata")
    build = int(match[2]) if match[2] is not None else STABLE_BUILD_NUMBER
    return match[1], f"{match[1]}.{build}"


def host_metadata(channel, version):
    """The host's Info.plist, one definition for every route that stages a host bundle.

    The signing verifier once kept its own copy, without the Bonjour service, and a host it signed was installed."""
    name, identifier, _ = CHANNELS[channel]
    short_version, build_version = bundle_versions(version)
    metadata = {
        "CFBundleExecutable": "rdx-host",
        "CFBundleIdentifier": identifier,
        "CFBundleName": name,
        "CFBundleDisplayName": name,
        "CFBundleIconFile": ICON_FILE,
        "CFBundlePackageType": "APPL",
        "CFBundleVersion": build_version,
        "CFBundleShortVersionString": short_version,
        "LSMinimumSystemVersion": "13.0",
        "NSHighResolutionCapable": True,
        "NSPrincipalClass": "NSApplication",
        "NSLocalNetworkUsageDescription": LOCAL_NETWORK_USAGE_DESCRIPTION,
        "NSBonjourServices": [BONJOUR_SERVICE, CHECK_SERVICE],
    }
    if channel == "release":
        metadata["LSUIElement"] = True  # menu-bar agent: no Dock icon or main window
    else:
        metadata["NSAudioCaptureUsageDescription"] = AUDIO_CAPTURE_USAGE_DESCRIPTION
    return metadata


def local_network_failures(bundle):
    """Failure codes unless a host or app bundle declares what Local Network permission needs.

    macOS asks for, and remembers, Local Network access only for an app whose Info.plist carries the usage text
    and names the Bonjour services it browses or advertises: the one hosts announce, and the one its own Local
    Network check uses."""
    try:
        metadata = plistlib.loads((Path(bundle) / "Contents/Info.plist").read_bytes())
    except (OSError, ValueError, ExpatError, plistlib.InvalidFileException):
        return ["info_plist_unreadable"]
    if not isinstance(metadata, dict):
        return ["info_plist_unreadable"]
    usage, services = metadata.get("NSLocalNetworkUsageDescription"), metadata.get("NSBonjourServices")
    failures = []
    if not isinstance(usage, str) or not usage.strip():
        failures.append("local_network_usage_description_missing")
    if not isinstance(services, list) or BONJOUR_SERVICE not in services:
        failures.append("bonjour_service_missing")
    if not isinstance(services, list) or CHECK_SERVICE not in services:
        failures.append("local_network_check_service_missing")
    return failures


def stage_virtmic_driver(bundle, channel, version, architecture, team_id=None, sign_identity=None, build_script=None):
    """Build and stage the channel's virtual microphone AudioServerPlugIn inside the host bundle.

    Release builds refuse ad-hoc signing and require a 10-character Apple Team ID so the driver's
    csops check and signature match the release host."""
    if channel not in VIRTMIC_DRIVERS:
        raise ValueError("Unsupported virtual microphone channel")
    arch_map = {"aarch64": "arm64", "x86_64": "x86_64"}
    if architecture not in arch_map:
        raise ValueError("Unsupported virtual microphone architecture")
    short_version, build_version = bundle_versions(version)
    if channel == "release":
        if not isinstance(team_id, str) or not re.fullmatch(r"[A-Z0-9]{10}", team_id):
            raise ValueError("Release virtual microphone driver requires a 10-character Apple Team ID (RDX_RELEASE_TEAM_ID)")
        if not isinstance(sign_identity, str) or not sign_identity.strip() or sign_identity.strip() == "-":
            raise ValueError("Release virtual microphone driver refuses ad-hoc signing; provide a Developer ID identity")
    else:
        if team_id is not None and team_id != "":
            if not isinstance(team_id, str) or not re.fullmatch(r"[A-Z0-9]{10}", team_id):
                raise ValueError("Virtual microphone Team ID must be a 10-character alphanumeric Apple Team ID")
        if sign_identity is None:
            sign_identity = "-"
        elif not isinstance(sign_identity, str) or not sign_identity.strip():
            raise ValueError("Virtual microphone signing identity must not be empty")
    script = Path(build_script) if build_script is not None else ROOT / "native/macos/virtmic/build.sh"
    hal_dir = bundle / VIRTMIC_HAL_DIR
    hal_dir.mkdir(parents=True, exist_ok=True)
    argv = [
        str(script),
        "--channel", channel,
        "--out", str(hal_dir),
        "--arch", arch_map[architecture],
        "--short-version", short_version,
        "--bundle-version", build_version,
    ]
    if team_id:
        argv += ["--team-id", team_id]
    argv += ["--sign", sign_identity]
    run(argv)
    return hal_dir / VIRTMIC_DRIVERS[channel][0]


def stage_host_bundle(
    build, channel, version, host, input_target=None, media_library=None, public_session=False,
    virtmic=False, team_id=None, sign_identity=None,
):
    """Stage an unsigned host bundle; nested code must be signed before the bundle.

    The keyboard-verification helper is a development fixture and never ships in release."""
    name, identifier, _ = CHANNELS[channel]
    bundle = build / (name + ".app")
    executable = bundle / "Contents" / "MacOS" / "rdx-host"
    executable.parent.mkdir(parents=True)
    shutil.copy2(host, executable)
    (bundle / "Contents" / "Info.plist").write_bytes(plistlib.dumps(host_metadata(channel, version)))
    stage_icon(bundle)
    architecture = host_architecture(executable.read_bytes()) if (public_session or virtmic) else None
    if public_session:
        stage_component_manifest(bundle, version, channel, architecture)
        stage_permission_guide_capability(bundle)
        stage_startup_capability(bundle, identifier)
    if media_library is not None:
        stage_media_library(bundle, media_library, executable)
    if virtmic:
        stage_virtmic_driver(bundle, channel, version, architecture, team_id=team_id, sign_identity=sign_identity)
    if channel != "release" and input_target is not None:
        stage_input_target(bundle, input_target)
    return bundle


def package(channel, install, media_library=None, public_session=False):
    if public_session and media_library is None:
        raise ValueError("--public-session requires --media-library")
    if channel == "release" and not public_session:
        raise ValueError("Release requires --public-session")
    name, identifier, _ = CHANNELS[channel]
    identity = signing_identity(channel)
    team_id = os.environ.get("RDX_RELEASE_TEAM_ID") or None
    if channel == "release":
        if not team_id or not re.fullmatch(r"[A-Z0-9]{10}", team_id):
            raise ValueError("Set RDX_RELEASE_TEAM_ID locally to the 10-character Apple Team ID for release builds")
        if identity == "-":
            raise ValueError("Release packaging refuses ad-hoc signing")
    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
    destination = Path.home() / "Applications" / (name + ".app") if install else None
    if destination is not None and destination.exists():
        raise ValueError("This channel is already installed; replacement requires the update verification workflow")
    environment = dict(os.environ, MACOSX_DEPLOYMENT_TARGET="13.0", CARGO_TARGET_DIR=str(ROOT / "target"))
    has_input_target = channel != "release"
    packages = ["-p", "rdx-host"] + (["-p", "rdx-input-target"] if has_input_target else [])
    build_args = ["cargo", "build", "--manifest-path", str(ROOT / "Cargo.toml"), *packages, "--release", "--locked"]
    if media_library is not None:
        if not media_library.is_absolute() or media_library.name != "librdx_media.dylib":
            raise ValueError("Media library must be an absolute path to librdx_media.dylib")
        environment["RDX_MEDIA_LIB_DIR"] = str(media_library.parent)
        build_args += ["--features", "rdx-host/public-session" if public_session else "rdx-host/development-session"]
    if public_session:
        environment["RDX_BUILD_CHANNEL"] = channel
    run(build_args, env=environment)
    output = ROOT / "target" / "macos" / channel
    output.mkdir(parents=True, exist_ok=True)
    build = Path(tempfile.mkdtemp(prefix="build-", dir=output))
    release = ROOT / "target" / "release"
    bundle = stage_host_bundle(
        build, channel, version, release / "rdx-host",
        release / "rdx-input-target" if has_input_target else None, media_library, public_session,
        virtmic=True, team_id=team_id, sign_identity=identity,
    )
    executable = bundle / "Contents" / "MacOS" / "rdx-host"
    args = ["codesign", "--force", "--sign", identity]
    if channel != "adhoc":
        args += ["--options", "runtime"]
    if channel == "release":
        args += ["--timestamp"]
    driver = bundle / VIRTMIC_HAL_DIR / VIRTMIC_DRIVERS[channel][0]
    for nested in (
        bundle / "Contents/Frameworks/librdx_media.dylib",
        driver,
        bundle / "Contents/Helpers/RDX Input Target.app",
    ):
        if nested.exists():
            run([*args, str(nested)])
            run(["codesign", "--verify", "--strict", str(nested)])
    run([*args, str(bundle)])
    run(["codesign", "--verify", "--strict", str(bundle)])
    requirement = run(["codesign", "--display", "-r-", str(bundle)]).stdout
    if b"designated =>" not in requirement:
        raise RuntimeError("The signed bundle did not report a designated requirement")
    if destination is not None:
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copytree(bundle, destination)
        run(["codesign", "--verify", "--strict", str(destination)])
    report = {
        "schema_version": 1,
        "channel": channel,
        "bundle_identifier": identifier,
        "version": version,
        "executable_sha256": hashlib.sha256(executable.read_bytes()).hexdigest(),
        "requirement_sha256": hashlib.sha256(requirement).hexdigest(),
        "signature_valid": True,
        "notarization": "not_performed",
        "tcc_continuity": "not_verified",
        "distribution_ready": False,
    }
    (build / "build.json").write_text(json.dumps(report, indent=2) + "\n")
    print(destination or bundle)
    print("Signature verified. Permission behavior and distribution approval remain separate checks.")
    if channel == "adhoc":
        print("Ad-hoc development build. Permission grants may not survive rebuilds.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--channel", required=True, choices=CHANNELS)
    parser.add_argument("--install", action="store_true", help="Install this channel at its stable user Applications path; never replace an existing installation")
    parser.add_argument("--media-library", type=Path, help="Embed the reviewed native media dylib and enable development sessions")
    parser.add_argument("--public-session", action="store_true", help="Build the public-session host and advertise its component manifest; requires --media-library")
    args = parser.parse_args()
    if sys.platform != "darwin":
        parser.error("Native host packaging requires macOS")
    if Path.cwd().resolve() != ROOT / ".codex":
        parser.error("Run from the project's .codex directory")
    try:
        package(args.channel, args.install, args.media_library, args.public_session)
    except (OSError, ValueError, RuntimeError, subprocess.TimeoutExpired) as error:
        print(str(error) if isinstance(error, (ValueError, RuntimeError)) else type(error).__name__, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
