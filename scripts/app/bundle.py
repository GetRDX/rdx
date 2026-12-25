"""Assemble the standalone macOS app, with the GPUI interface nested inside it, without installing it.

The development channel's bundle is built and signed here. The release channel's (`--channel release`) is only staged
unsigned: scripts/release/build_rc.py signs the app with the Developer ID, notarizes and pins it."""

import argparse
import ast
import hashlib
import json
import os
from pathlib import Path
import plistlib
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[2]
# Pending hardware probe: signed Swift rebuild with a different linker UUID and Local Network permission.
pin_uuid = True
# The C and C++ flag variables cc reads for every dependency it or cmake builds.
C_FLAG_KEYS = ("CFLAGS", "CXXFLAGS")
CHANNELS = ("development", "release")
# The Swift options a release app is never built with: the development options (apps/macos/Package.swift),
# which call what only a development library exports. The headed agent (`RDX_APP_AGENT`) is built on every
# channel, and a release build never turns it off.
DEVELOPMENT_SWIFT_OPTIONS = ("RDX_APP_DEVELOPMENT", "RDX_APP_AGENT")
# The notices of the third-party code the app links (libopus, UniFFI, reed-solomon-simd and the rest the file names) and
# the license that file says is beside it, as each is named in the app's resources.
NOTICES = (("THIRD-PARTY-NOTICES.md", "THIRD-PARTY-NOTICES.md"), ("assets/licenses/MPL-2.0.txt", "MPL-2.0.txt"))
# How much of each output stream of a failed command is printed: its last lines, where a compiler's error ends.
OUTPUT_LINES = 80
COMPONENTS = ("app", "interface")
# The GPUI interface (apps/interface), a bundle of its own nested in the app's. Its names are placeholders until the
# owner names the interface, as its crate's is. They are checked as the app's are, and are never the app's, a host's
# or the retired viewer's: one would take over the other's install, Local Network grant and pins. The Rust that finds
# the nested bundle (`rdx_control::interface`, MAC_DEVELOPMENT_NAME and MAC_RELEASE_NAME) names it the same way.
INTERFACE_IDENTITIES = {
    "development": {"bundleIdentifier": "dev.panicisreal.rdx.interface.development",
                    "executableName": "RDX Interface Development"},
    "release": {"bundleIdentifier": "dev.panicisreal.rdx.interface.release", "executableName": "RDX Interface"},
}
# Where the app holds helper programs, and so the interface (`rdx_control::interface`).
HELPERS = "Contents/Helpers"
# Features a packaged release/development interface build may turn on (`rdx-ops` catalogs); never `development`.
ALLOWED_INTERFACE_FEATURES = frozenset({"macos-release-catalog", "development-catalog"})
APP_ENTITLEMENTS = "apps/macos/Bundle/Entitlements.plist"
# Standard Hardened Runtime capability for viewer microphone capture on RDX.app / RDX Development.app only
# (not a restricted Apple entitlement; nested interface, host, CLI, and HAL driver stay at zero entitlements).
EXPECTED_APP_ENTITLEMENTS = {"com.apple.security.device.audio-input": True}
INTERFACE_PLIST = "apps/interface/macos/Info.plist"
INTERFACE_MANIFEST = "apps/interface/Cargo.toml"
# The interface compiles in the JetBrains Mono font (apps/interface/rdx-interface/assets), whose licence asks to travel
# with it; besides that, the notices the app ships.
INTERFACE_NOTICES = (*NOTICES, ("apps/interface/rdx-interface/assets/OFL.txt", "JetBrainsMono-OFL.txt"))
# Beside each component's release build, the digest of the C flags its build scripts last saw.
APP_C_FLAGS_STAMP = ".rdx-app-c-flags"
INTERFACE_C_FLAGS_STAMP = ".rdx-interface-c-flags"


class BundleError(ValueError):
    """An assembly refusal with a message safe to print."""


def require_channel(channel):
    if channel not in CHANNELS:
        raise BundleError("unknown app channel")
    return channel


def swift_identity(root, channel="development"):
    """The identity Identity.swift compiles for `channel`: the release branch under RDX_RELEASE_CHANNEL, the
    development branch otherwise. Each channel's identifier ends with its own channel, the two never share an
    identifier or a name, and neither is a host's or the retired viewer's."""
    require_channel(channel)
    source = confined(root.resolve(), root / "apps/macos/Sources/RDXApp/Identity.swift", regular=True).read_text()
    declarations = re.findall(r"\benum\s+Identity\b", source)
    blocks = re.findall(r"^public enum Identity \{\n(.*?)^\}", source, re.MULTILINE | re.DOTALL)
    if len(declarations) != 1 or len(blocks) != 1:
        raise BundleError("app identity source is ambiguous")
    body = re.sub(r"^[ \t]*///[^\n]*\n", "", blocks[0], flags=re.MULTILINE)
    pair = (r'\s*public static let bundleIdentifier = "([^"\n]+)"\s*'
            r'public static let executableName = "([^"\n]+)"\s*')
    found = re.fullmatch(r"#if RDX_RELEASE_CHANNEL\n" + pair + r"#else\n" + pair + r"#endif\n", body)
    if found is None:
        raise BundleError("app identity declaration is invalid")
    keys = ("bundleIdentifier", "executableName")
    identities = {"release": dict(zip(keys, found.groups()[:2])), "development": dict(zip(keys, found.groups()[2:]))}
    check_identities("app", identities, reserved_identifiers(root), "collides with a host or retired viewer channel")
    return identities[channel]


def check_identities(component, identities, reserved, collision):
    """Each channel's identifier ends with its own channel and is none of `reserved`, and the two never share a name."""
    for name, identity in identities.items():
        if not re.fullmatch(r"[A-Za-z0-9.-]+", identity["bundleIdentifier"]) or not re.fullmatch(
            r"[A-Za-z0-9][A-Za-z0-9 _-]*", identity["executableName"]
        ):
            raise BundleError(f"{component} identity is invalid")
        if not identity["bundleIdentifier"].endswith("." + name):
            raise BundleError(f"{component} identity must belong to the {name} channel")
        if identity["bundleIdentifier"] in reserved:
            raise BundleError(f"{component} identity {collision}")
    if identities["release"]["executableName"] == identities["development"]["executableName"]:
        raise BundleError(f"{component} channels share a name")


def interface_identity(root, channel="development"):
    """The interface's identity for `channel`, checked as the app's is and against the app's own of both channels."""
    require_channel(channel)
    app = [swift_identity(root, name) for name in CHANNELS]
    check_identities("interface", INTERFACE_IDENTITIES,
                     reserved_identifiers(root) | {identity["bundleIdentifier"] for identity in app},
                     "collides with the app, a host or the retired viewer")
    names = {identity["executableName"] for identity in app}
    if any(identity["executableName"] in names for identity in INTERFACE_IDENTITIES.values()):
        raise BundleError("interface identity shares the app's name")
    return INTERFACE_IDENTITIES[channel]


def interface_place(channel):
    """The interface's bundle in the app, relative to it: where `rdx_control::interface` looks for it."""
    return f"{HELPERS}/{INTERFACE_IDENTITIES[require_channel(channel)]['executableName']}.app"


# The retired Electron viewer's identifiers. Macs that ran it keep its permissions under them, so the app never takes
# one over.
RETIRED_VIEWER_IDENTIFIERS = frozenset({"dev.panicisreal.rdx.viewer.development", "dev.panicisreal.rdx.viewer.release"})


def reserved_identifiers(root):
    host = ast.parse(confined(root.resolve(), root / "scripts/package_macos_host.py", regular=True).read_text())
    assignments = [node.value for node in host.body if isinstance(node, ast.Assign)
                   and any(isinstance(target, ast.Name) and target.id == "CHANNELS" for target in node.targets)]
    if len(assignments) != 1:
        raise BundleError("host channel identities are ambiguous")
    channels = ast.literal_eval(assignments[0])
    if not isinstance(channels, dict) or not channels or any(
            not isinstance(value, tuple) or len(value) != 3 or not isinstance(value[1], str)
            for value in channels.values()):
        raise BundleError("host channel identities are invalid")
    return {value[1] for value in channels.values()} | RETIRED_VIEWER_IDENTIFIERS


def build_plist(root, version, revision, channel="development", component="app"):
    if component not in COMPONENTS:
        raise BundleError("unknown component")
    identity = swift_identity(root, channel) if component == "app" else interface_identity(root, channel)
    app_template = confined(root.resolve(), root / "apps/macos/Bundle/Info.plist", regular=True)
    template = app_template if component == "app" else confined(root.resolve(), root / INTERFACE_PLIST, regular=True)
    metadata = plistlib.loads(template.read_bytes())
    fields = {
        "CFBundleIdentifier": ("__BUNDLE_IDENTIFIER__", identity["bundleIdentifier"]),
        "CFBundleExecutable": ("__EXECUTABLE_NAME__", identity["executableName"]),
        "CFBundleName": ("__EXECUTABLE_NAME__", identity["executableName"]),
        "CFBundleDisplayName": ("__EXECUTABLE_NAME__", identity["executableName"]),
    }
    for key, (placeholder, expected) in fields.items():
        if metadata.get(key) not in (placeholder, expected):
            raise BundleError("plist identity disagrees with Identity.swift")
        metadata[key] = expected
    if component == "app":
        # The app's one URL scheme, for guest links; the type's name is the channel's own identifier.
        url_types = [{"CFBundleURLName": identity["bundleIdentifier"], "CFBundleURLSchemes": ["rdx"]}]
        template_url_types = [{"CFBundleURLName": "__BUNDLE_IDENTIFIER__", "CFBundleURLSchemes": ["rdx"]}]
        if metadata.get("CFBundleURLTypes") not in (template_url_types, url_types):
            raise BundleError("plist URL scheme is not the guest link scheme")
        metadata["CFBundleURLTypes"] = url_types
    else:
        # Guest links open the viewer, so the interface takes no URL scheme. It browses the same services as the app,
        # through the same core, and asks for Local Network access in the app's words.
        if "CFBundleURLTypes" in metadata:
            raise BundleError("the interface declares no URL scheme")
        app_words = plistlib.loads(app_template.read_bytes()).get("NSLocalNetworkUsageDescription")
        if metadata.get("NSLocalNetworkUsageDescription") != app_words:
            raise BundleError("the interface's Local Network words differ from the app's")
    if not re.fullmatch(r"[0-9a-f]{40}", revision):
        raise BundleError("invalid build revision")
    sys.path.insert(0, str(ROOT / "scripts"))
    from package_macos_host import bundle_versions

    short, build = bundle_versions(version)
    metadata.update(CFBundleShortVersionString=short, CFBundleVersion=build, RDXGitRevision=revision)
    if (metadata.get("LSMinimumSystemVersion") != "14.0"
            or metadata.get("NSBonjourServices") != ["_rdx._tcp", "_rdx-lncheck._tcp"]
            or not metadata.get("NSLocalNetworkUsageDescription")
            or metadata.get("CFBundlePackageType") != "APPL"
            or (component == "app" and not metadata.get("NSMicrophoneUsageDescription"))
            or (component == "interface" and "NSMicrophoneUsageDescription" in metadata)
            or any(key in metadata for key in ("NSScreenCaptureUsageDescription", "NSAccessibilityUsageDescription"))):
        raise BundleError(f"invalid {component} permission declarations")
    return metadata


def app_entitlements(root):
    """The viewer app's explicit Hardened Runtime entitlements plist, verified to carry only audio-input."""
    path = confined(root.resolve(), root / APP_ENTITLEMENTS, regular=True)
    raw = path.read_bytes()
    try:
        parsed = plistlib.loads(raw)
    except Exception:
        raise BundleError("app entitlements plist is unreadable") from None
    if parsed != EXPECTED_APP_ENTITLEMENTS:
        raise BundleError("app entitlements must contain only com.apple.security.device.audio-input")
    return raw


def build_environment(root, environ, home, channel="development"):
    environment = dict(environ)
    if require_channel(channel) == "release":
        for key in DEVELOPMENT_SWIFT_OPTIONS:
            environment.pop(key, None)
    encoded = environment.get("CARGO_ENCODED_RUSTFLAGS")
    flags = encoded.split("\x1f") if encoded else shlex.split(environment.get("RUSTFLAGS", ""))
    retained = []
    iterator = iter(flags)
    for flag in iterator:
        if flag == "--remap-path-prefix":
            next(iterator, None)
        elif flag and not flag.startswith("--remap-path-prefix="):
            retained.append(flag)
    cargo_home = Path(environment.get("CARGO_HOME", home / ".cargo"))
    for key in list(environment):
        if (key in {"RUSTFLAGS", "CARGO_BUILD_RUSTFLAGS", "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER",
                    "RUSTC", "RUSTDOC", "CARGO_BUILD_TARGET"}
                or (key.startswith("CARGO_TARGET_") and key.endswith("_RUSTFLAGS"))):
            environment.pop(key)
    remaps = [(home, "/rdx-home"), (cargo_home / "registry", "/rdx-registry"), (root, "/rdx-source")]
    # C and C++ that dependencies build through cc or cmake (libopus's assertions name __FILE__) are
    # outside rustc's remap; cc hands these variables to the compiler and to CMake's flags.
    for key in C_FLAG_KEYS:
        maps = [f"-ffile-prefix-map={old}={new}" for old, new in remaps]
        environment[key] = " ".join([environment.get(key, ""), *maps]).strip()
    environment.update(
        CARGO_ENCODED_RUSTFLAGS="\x1f".join(retained + [f"--remap-path-prefix={old}={new}" for old, new in remaps]),
        MACOSX_DEPLOYMENT_TARGET="14.0", RDX_BUILD_CHANNEL=channel,
        CARGO_TARGET_DIR=str(root / "target"), RDX_RUST_PROFILE="release",
    )
    return environment


def c_flags_stamp(environment, stamp=APP_C_FLAGS_STAMP):
    """The stamp beside the release build and the digest of the C flags its build scripts must have seen."""
    digest = hashlib.sha256(json.dumps({key: environment.get(key, "") for key in C_FLAG_KEYS}).encode()).hexdigest()
    return Path(environment["CARGO_TARGET_DIR"]) / "release" / stamp, digest + "\n"


def clean_stale_c_builds(root, environment, manifest=None, stamp=APP_C_FLAGS_STAMP):
    # Cargo reruns a build script only for the inputs it names, and cc under cmake names none of the C
    # flags (opusic-sys names only ANDROID_NDK_HOME), so C built under other flags would be linked as it
    # is. Unless the stamp says the last build of this workspace (the checkout's, or `manifest`'s) saw these
    # flags, every package with a build script is cleaned first; a missing or unreadable stamp cleans too.
    stamp, digest = c_flags_stamp(environment, stamp)
    try:
        if stamp.read_text() == digest:
            return
    except OSError:
        pass
    workspace = [] if manifest is None else ["--manifest-path", manifest]
    metadata = json.loads(checked(["cargo", "metadata", "--format-version", "1", "--locked", "--offline", *workspace],
                                  cwd=root, env=environment, timeout=300))
    specs = [f"{package['name']}@{package['version']}" for package in metadata["packages"]
             if any("custom-build" in target["kind"] for target in package["targets"])]
    if specs:
        checked(["cargo", "clean", "--release", "--locked", "--offline", *workspace,
                 *(a for spec in specs for a in ("-p", spec))], cwd=root, env=environment, timeout=600)


def record_c_builds(environment, stamp=APP_C_FLAGS_STAMP):
    """Written only after the build those flags went into has succeeded."""
    stamp, digest = c_flags_stamp(environment, stamp)
    stamp.write_text(digest)


def checked(argv, **kwargs):
    argv = [str(value) for value in argv]
    try:
        result = subprocess.run(argv, capture_output=True, **kwargs)
    except subprocess.TimeoutExpired as error:
        report_output(error.stdout, error.stderr)
        raise BundleError(f"command_timed_out: {without_home(shlex.join(argv))} after {error.timeout} s") from None
    if result.returncode:
        report_output(result.stdout, result.stderr)
        raise BundleError(f"command_failed: {without_home(shlex.join(argv))} exited with {result.returncode}")
    return result.stdout


def without_home(text):
    # The build home is the one path this script keeps out of what it makes; its log names it as ~ too.
    return text.replace(str(Path.home()), "~")


def report_output(stdout, stderr):
    """The end of a failed command's output, on stderr: its error is what the log needs."""
    for name, data in (("stdout", stdout), ("stderr", stderr)):
        lines = without_home((data or b"").decode(errors="replace")).splitlines()
        if lines:
            omitted = f", the first {len(lines) - OUTPUT_LINES} omitted" if len(lines) > OUTPUT_LINES else ""
            print(f"--- the failed command's {name} ({len(lines)} lines{omitted}) ---", file=sys.stderr)
            print("\n".join(lines[-OUTPUT_LINES:]), file=sys.stderr)


def check_home_path(executable, home):
    # Every byte is read: `strings -a` looks only inside an object file's sections and so never saw the
    # symbol table, where the linker's debug map names each object and source directory by its full path.
    count = Path(executable).read_bytes().count(os.fsencode(home))
    if count:
        raise BundleError(f"final executable contains {count} build home path occurrences")
    return count


def confined(root, path, *, regular=False):
    path = path.absolute()
    resolved = path.resolve(strict=regular)
    if resolved != root and root not in resolved.parents:
        raise BundleError("path must stay inside the checkout")
    if regular and (not path.is_file() or path.is_symlink()):
        raise BundleError("input must be a regular file")
    return resolved


def output_directory(root, path):
    root = root.resolve()
    resolved = path.resolve()
    if resolved == root or root in resolved.parents:
        result = subprocess.run(["git", "-C", str(root), "check-ignore", "--quiet", "--", str(resolved)],
                                capture_output=True, timeout=10)
        if result.returncode != 0:
            raise BundleError("output inside the checkout must be under an ignored path")
    return resolved


def app_identity(bundle, metadata, action):
    if not pin_uuid:
        action = "inspect"
    output = checked(["node", ROOT / "scripts/app/identity.mjs", action, bundle,
                      metadata["CFBundleIdentifier"], metadata["CFBundleExecutable"]], timeout=60)
    report = json.loads(output)
    if len(report["executables"]) != 1 or report["executables"][0]["architecture"] != "arm64":
        raise BundleError("app executable must be macOS arm64")
    if pin_uuid and report["failures"]:
        raise BundleError("app executable UUID differs from its pinned identity")
    return report["executables"]


def component_manifest(version, channel="development"):
    require_channel(channel)

    def constant(relative, name):
        source = (ROOT / relative).read_text()
        found = re.findall(rf"^pub const {name}: u8 = ([0-9]+);[ \t]*$", source, re.MULTILINE)
        if len(found) != 1:
            raise BundleError("component protocol constant unavailable")
        return int(found[0])

    return {
        "component": "app", "version": version, "channel": channel, "architecture": "aarch64",
        "control_protocol": constant("crates/rdx-control/src/viewer.rs", "CONTROL_PROTOCOL"),
        "owner_wire": constant("crates/rdx-control/src/client_owner/wire.rs", "PROTOCOL"),
        "session_protocol": constant("crates/rdx-protocol/src/lib.rs", "SESSION_PROTOCOL"),
        "direct_version": constant("crates/rdx-direct-media/src/v2.rs", "DM_VERSION_2"),
    }


def previous_requirement(previous, metadata):
    sys.path.insert(0, str(ROOT / "scripts/beta"))
    from beta_common import designated_requirement

    previous_metadata = plistlib.loads((previous / "Contents/Info.plist").read_bytes())
    if any(previous_metadata.get(key) != metadata[key] for key in ("CFBundleIdentifier", "CFBundleExecutable")):
        raise BundleError("previous app identity differs")
    checked(["/usr/bin/codesign", "--verify", "--deep", "--strict", previous], timeout=120)
    architecture = checked(["/usr/bin/lipo", "-archs", previous / "Contents/MacOS" / metadata["CFBundleExecutable"]], timeout=60)
    if architecture.strip() != b"arm64":
        raise BundleError("previous app architecture differs")
    return designated_requirement(previous)


def sign_bundle(bundle, identity, requirement):
    entitlements_raw = app_entitlements(ROOT)
    scratch = Path(checked(["mktemp", "-d", "/private/tmp/rdx-signing.XXXXXXXX"], timeout=10).decode().strip()).resolve()
    if not re.fullmatch(r"/private/tmp/rdx-signing\.[A-Za-z0-9]{8}", str(scratch)):
        raise BundleError("invalid signing scratch")
    os.chmod(scratch, 0o700)
    shutil.copytree(bundle, scratch / "candidate.app", symlinks=True)
    shutil.copy2(ROOT / "scripts/beta/sign_host_job.py", scratch / "sign.py")
    with open(scratch / "identity.txt", "x", opener=lambda path, flags: os.open(path, flags, 0o600)) as file:
        file.write(identity)
    with open(scratch / "entitlements.plist", "xb", opener=lambda path, flags: os.open(path, flags, 0o600)) as file:
        file.write(entitlements_raw)
    if requirement is not None:
        (scratch / "continuity-requirement.txt").write_bytes(requirement)
    (scratch / "signing-policy.json").write_text(json.dumps({
        "continuity_requirement_sha256": hashlib.sha256(requirement).hexdigest() if requirement else None,
        "entitlements_sha256": hashlib.sha256(entitlements_raw).hexdigest(),
    }) + "\n")
    output = checked([sys.executable, ROOT / "scripts/macos_signing_session.py", scratch, "development"], timeout=600)
    session = json.loads(output)
    if (not session.get("passed") or not session.get("signing", {}).get("signed")
            or session.get("cleanup") != "verified_absent"):
        raise BundleError("signing_session_failed")
    signed = scratch / "candidate.app"
    checked(["/usr/bin/codesign", "--verify", "--deep", "--strict", signed], timeout=120)
    sys.path.insert(0, str(ROOT / "scripts/beta"))
    from beta_common import code_flags, designated_requirement, entitlements, leaf_certificate_sha1

    if leaf_certificate_sha1(signed) != identity.upper():
        raise BundleError("signing identity differs from requested identity")
    if "runtime" not in code_flags(signed):
        raise BundleError("the signed app does not run with hardened runtime")
    if entitlements(signed) != EXPECTED_APP_ENTITLEMENTS:
        raise BundleError("signed app entitlements differ from expected audio-input capability")
    current = designated_requirement(signed)
    if requirement is not None:
        checked(["/usr/bin/codesign", "--verify", "--deep", "--strict", "-R",
                 scratch / "continuity-requirement.txt", signed], timeout=120)
        if current != requirement:
            raise BundleError("signed app designated requirement differs from previous build")
    return signed, current


def build_executable(channel="development"):
    home = Path.home()
    environment = build_environment(ROOT, os.environ, home, channel)
    # `rdx-app` links `rdx-ops` without `macos-release-catalog`, whose build script refuses RDX_RELEASE_PINS unless
    # that feature is enabled; only the nested `rdx-interface` compiles the release host pin in.
    for key in ("RDX_RELEASE_PINS", "RDX_RELEASE_PINS_SHA256"):
        environment.pop(key, None)
    if not environment.get("SDKROOT"):
        environment["SDKROOT"] = checked(["xcrun", "--sdk", "macosx", "--show-sdk-path"], timeout=60).decode().strip()
    # The bindings script names no --offline of its own; Cargo reads this instead, so the build fetches nothing.
    environment["CARGO_NET_OFFLINE"] = "true"
    # Builds librdx_app.a with `bindings` and generates the Swift the package refuses to build without.
    # It hands this environment to Cargo, so the library Swift links carries the remapped paths.
    clean_stale_c_builds(ROOT, environment)
    checked([sys.executable, ROOT / "scripts/app_bindings.py", "--profile", "release"],
            cwd=ROOT, env=environment, timeout=1800)
    record_c_builds(environment)
    package = ROOT / "apps/macos"
    swift_remaps = [argument for option in ("-file-prefix-map", "-debug-prefix-map")
                    for source, destination in ((ROOT, "/rdx-source"), (home, "/rdx-home"))
                    for argument in ("-Xswiftc", option, "-Xswiftc", f"{source}={destination}")]
    # -S keeps the linker's debug map out of the executable: its entries are the full paths of every
    # object file and source directory, which no prefix map rewrites.
    checked(["xcrun", "swift", "build", "-c", "release", "--disable-automatic-resolution",
             *swift_remaps, "-Xlinker", "-S"],
            cwd=package, env=environment, timeout=1800)
    return package / ".build/release/RDXMain"


def interface_target(environ):
    """The target of the interface's packaged builds: a directory of the caller's target (or this checkout's) that only
    these remapped release builds use, so the C flags check cleans only them, and no other build of the interface (the
    gate's, a developer's, one with the `development` feature) is ever taken for what ships."""
    given = environ.get("CARGO_TARGET_DIR")
    return (Path(given).absolute() if given else ROOT / "target") / "interface-bundle"


def build_interface_executable(channel="development", features=()):
    """The interface's release build, without `development` (whose fault switches a shipped build must not have),
    optionally forwarding catalog features (such as `macos-release-catalog`) to `rdx-ops`. Built with the app's
    remaps, offline, in its own target."""
    for feature in features:
        if feature not in ALLOWED_INTERFACE_FEATURES:
            raise BundleError(f"unsupported interface feature: {feature}")
    environment = build_environment(ROOT, os.environ, Path.home(), channel)
    if "macos-release-catalog" not in features:
        for key in ("RDX_RELEASE_PINS", "RDX_RELEASE_PINS_SHA256"):
            environment.pop(key, None)
    environment["CARGO_TARGET_DIR"] = str(interface_target(os.environ))
    if not environment.get("SDKROOT"):
        environment["SDKROOT"] = checked(["xcrun", "--sdk", "macosx", "--show-sdk-path"], timeout=60).decode().strip()
    environment["CARGO_NET_OFFLINE"] = "true"
    manifest = ROOT / INTERFACE_MANIFEST
    clean_stale_c_builds(ROOT, environment, manifest=manifest, stamp=INTERFACE_C_FLAGS_STAMP)
    command = ["cargo", "build", "--release", "--locked", "--manifest-path", manifest, "-p", "rdx-interface"]
    if features:
        command += ["--features", ",".join(features)]
    checked(command, cwd=ROOT, env=environment, timeout=3600)
    record_c_builds(environment, stamp=INTERFACE_C_FLAGS_STAMP)
    return Path(environment["CARGO_TARGET_DIR"]) / "release/rdx-interface"


def interface_component_manifest(version, channel="development"):
    """What `rdx-component.json` says of the interface (which links `rdx-ops` directly in-process)."""
    require_channel(channel)
    return {"component": "interface", "version": version, "channel": channel, "architecture": "aarch64"}


def interface_shape(bundle, executable, signed):
    """The interface bundle holds its plist, its executable and its resources, and once signed its seal: no helper,
    no framework, no other code. It links `rdx-ops` directly in-process."""
    expected = {"Contents", "Contents/Info.plist", "Contents/MacOS", f"Contents/MacOS/{executable}",
                "Contents/Resources", "Contents/Resources/rdx.icns", "Contents/Resources/rdx-component.json",
                *(f"Contents/Resources/{name}" for _, name in INTERFACE_NOTICES)}
    if signed:
        expected |= {"Contents/_CodeSignature", "Contents/_CodeSignature/CodeResources"}
    found = {path.relative_to(bundle).as_posix(): path for path in bundle.rglob("*")}
    unexpected = sorted(set(found) - expected)
    missing = sorted(expected - set(found))
    links = sorted(relative for relative, path in found.items() if path.is_symlink())
    if unexpected or missing or links:
        raise BundleError(f"the interface bundle holds {', '.join(unexpected + links) or 'too little'}"
                          f"{'; missing ' + ', '.join(missing) if missing else ''}")


def check_hardened(bundle):
    """A signed interface runs with hardened runtime and no entitlements: it links only system frameworks, and
    get-task-allow would let a debugger of this account attach to it."""
    sys.path.insert(0, str(ROOT / "scripts/beta"))
    import beta_common

    if "runtime" not in beta_common.code_flags(bundle):
        raise BundleError("the signed interface does not run with hardened runtime")
    if beta_common.entitlements(bundle):
        raise BundleError("the signed interface carries entitlements")


def lay_out_bundle(bundle, executable, metadata, notices, versions):
    """One bundle's files: its executable, plist, icon, notices and component manifest. The executable's Mach-O UUID is
    pinned (Local Network permission follows it) and no build home path may be left in it. Returns the executables'
    pinned UUIDs."""
    resources = bundle / "Contents/Resources"
    resources.mkdir(parents=True)
    destination = bundle / "Contents/MacOS" / metadata["CFBundleExecutable"]
    destination.parent.mkdir()
    shutil.copyfile(executable, destination)
    destination.chmod(0o755)
    (bundle / "Contents/Info.plist").write_bytes(plistlib.dumps(metadata))
    icon = confined(ROOT.resolve(), ROOT / "assets/icon/rdx.icns", regular=True)
    shutil.copyfile(icon, resources / metadata["CFBundleIconFile"])
    for source, name in notices:
        if not (ROOT / source).is_file():
            raise BundleError("third-party notices missing")
        shutil.copyfile(confined(ROOT.resolve(), ROOT / source, regular=True), resources / name)
    (resources / "rdx-component.json").write_text(json.dumps(versions, indent=2) + "\n")
    uuids = app_identity(bundle, metadata, "stamp")
    check_home_path(destination, Path.home())
    return uuids


def nest_interface(app, interface_executable, version, revision, channel):
    """Lays the interface out inside `app` where `rdx_control::interface` looks for it, unsigned. Returns its plist
    metadata and the manifest record of it."""
    metadata = build_plist(ROOT, version, revision, channel, "interface")
    versions = interface_component_manifest(version, channel)
    bundle = app / interface_place(channel)
    uuids = lay_out_bundle(bundle, interface_executable, metadata, INTERFACE_NOTICES, versions)
    interface_shape(bundle, metadata["CFBundleExecutable"], signed=False)
    return metadata, {"path": interface_place(channel), "component": versions, "executables": uuids}


def check_signed_interface(app, metadata, channel):
    """The interface nested in a signed `app` was sealed by the signing job, which signs it before the app: it still
    holds only its own files and the seal, keeps its pinned UUID and runs hardened without entitlements."""
    bundle = app / interface_place(channel)
    app_identity(bundle, metadata, "check")
    check_home_path(bundle / "Contents/MacOS" / metadata["CFBundleExecutable"], Path.home())
    interface_shape(bundle, metadata["CFBundleExecutable"], signed=True)
    check_hardened(bundle)


def assemble(executable, interface_executable, out, metadata, version, revision, identity, requirement, skip_signing,
             channel="development"):
    out = output_directory(ROOT, out)
    if out.exists() or out.is_symlink():
        raise BundleError("output directory already exists")
    out.parent.mkdir(parents=True, exist_ok=True)
    scratch = None
    with tempfile.TemporaryDirectory(prefix=f".{out.name}-", dir=out.parent) as directory:
        staging = output_directory(ROOT, Path(directory))
        bundle = staging / (metadata["CFBundleExecutable"] + ".app")
        versions = component_manifest(version, channel)
        uuids = lay_out_bundle(bundle, executable, metadata, NOTICES, versions)
        interface_metadata, interface = nest_interface(bundle, interface_executable, version, revision, channel)
        record = {"path": bundle.name, "component": versions, "uuid_pinned": pin_uuid, "executables": uuids,
                  "interface": interface}
        if skip_signing:
            record.update(signing="not_performed", continuity="not_checked")
        else:
            signed, current = sign_bundle(bundle, identity, requirement)
            scratch = signed.parent
            app_identity(signed, metadata, "check")
            check_home_path(signed / "Contents/MacOS" / metadata["CFBundleExecutable"], Path.home())
            check_signed_interface(signed, interface_metadata, channel)
            checked(["ditto", signed, bundle], timeout=120)
            checked(["/usr/bin/codesign", "--verify", "--deep", "--strict", bundle], timeout=120)
            app_identity(bundle, metadata, "check")
            check_signed_interface(bundle, interface_metadata, channel)
            record.update(signing="certificate_signed", designated_requirement_sha256=hashlib.sha256(current).hexdigest(),
                          continuity="matches_previous_designated_requirement" if requirement else "fresh_install_not_checked")
        sys.path.insert(0, str(ROOT / "scripts"))
        from stage_component_fixture import tree_hash

        record["tree_sha256"] = tree_hash(bundle, bundle.name)
        dirty = bool(checked(["git", "-C", ROOT, "status", "--porcelain", "--untracked-files=no"], timeout=10).strip())
        manifest = {"schema_version": 1, "channel": channel, "version": version, "git_dirty": dirty,
                    "git_revision": revision, "outcome": "staged_unsigned" if skip_signing else "signed",
                    "components": {"app": record}, "notarization": "not_performed", "tcc_continuity": "not_verified"}
        (staging / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
        if out.exists() or out.is_symlink():
            raise BundleError("output directory already exists")
        staging.rename(out)
    if scratch is not None:
        shutil.rmtree(scratch)
    return manifest


def parse_arguments():
    parser = argparse.ArgumentParser(description=__doc__)
    inputs = parser.add_mutually_exclusive_group(required=True)
    inputs.add_argument("--executable", type=Path,
                        help="Built RDXMain, for unsigned assembly only; --interface-executable names the interface's")
    inputs.add_argument("--build", action="store_true",
                        help="Build release Rust and Swift, and the interface, offline before assembly")
    parser.add_argument("--interface-executable", type=Path,
                        help="With --executable: the interface's own release build, interface-bundle/release/rdx-interface "
                             "in the caller's CARGO_TARGET_DIR (or this checkout's target), which is nested in the app")
    parser.add_argument("--out", type=Path, required=True, help="New output directory outside the checkout or under an ignored path")
    parser.add_argument("--skip-signing", action="store_true", help="Explicitly stage an unsigned, non-runnable bundle")
    parser.add_argument("--channel", choices=CHANNELS, default="development",
                        help="The app's channel; a release app is only staged unsigned (scripts/release/build_rc.py signs it)")
    parser.add_argument("--features", default="",
                        help="With --build: comma-separated catalog features to pass to rdx-interface (e.g. macos-release-catalog)")
    continuity = parser.add_mutually_exclusive_group()
    continuity.add_argument("--previous", type=Path, help="Previous signed app whose full requirement must be preserved")
    continuity.add_argument("--fresh-install", action="store_true", help="Explicitly sign without a previous app")
    args = parser.parse_args()
    refuse_unsound(parser, args)
    return args


def refuse_unsound(parser, args):
    if sys.platform != "darwin":
        parser.error("app assembly requires macOS")
    if os.environ.get("RDX_BUILD_CHANNEL", args.channel) != args.channel:
        parser.error("RDX_BUILD_CHANNEL names another channel than --channel")
    if args.channel == "release" and not args.skip_signing:
        parser.error("a release app is only staged here (--skip-signing); scripts/release/build_rc.py signs it")
    if args.skip_signing and (args.previous or args.fresh_install):
        parser.error("unsigned assembly takes no signing continuity option")
    if args.executable and not args.skip_signing:
        parser.error("--executable requires --skip-signing; signed assembly requires --build")
    if bool(args.executable) != bool(args.interface_executable):
        parser.error("--executable and --interface-executable go together: every app carries the interface")
    features = tuple(item.strip() for item in args.features.split(",") if item.strip())
    if features and not args.build:
        parser.error("--features requires --build")
    for feature in features:
        if feature not in ALLOWED_INTERFACE_FEATURES:
            parser.error(f"unsupported interface feature: {feature}")
    args.interface_features = features
    identity = os.environ.get("RDX_SIGNING_IDENTITY", "")
    if not args.skip_signing and (not re.fullmatch(r"[A-Fa-f0-9]{40}", identity) or not (args.previous or args.fresh_install)):
        parser.error("signing needs RDX_SIGNING_IDENTITY and either --previous or --fresh-install")
    out = output_directory(ROOT, args.out)
    if out.exists() or out.is_symlink():
        parser.error("output directory already exists")


def workspace_version():
    return tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]


def main():
    args = parse_arguments()
    identity = os.environ.get("RDX_SIGNING_IDENTITY", "")
    version = workspace_version()
    revision = checked(["git", "-C", ROOT, "rev-parse", "HEAD"], timeout=10).decode().strip()
    metadata = build_plist(ROOT, version, revision, args.channel)
    requirement = previous_requirement(args.previous.resolve(strict=True), metadata) if args.previous else None
    if args.build:
        executable = confined(ROOT, build_executable(args.channel), regular=True)
        interface = interface_executable(build_interface_executable(args.channel, args.interface_features))
    else:
        executable = confined(ROOT, args.executable, regular=True)
        interface = interface_executable(args.interface_executable)
    if not any(parent in executable.parents for parent in (ROOT / "target", ROOT / "apps/macos/.build")):
        raise BundleError("executable must come from checkout build outputs")
    manifest = assemble(executable, interface, args.out, metadata, version, revision, identity, requirement,
                        args.skip_signing, args.channel)
    print(json.dumps({"outcome": manifest["outcome"]}))
    return 0


def interface_executable(path):
    """The interface ships only what its own release build made: the one file in its own target, never a debug build or
    one with the `development` feature from another target."""
    built = interface_target(os.environ) / "release/rdx-interface"
    if path.absolute() != built or path.is_symlink() or not path.is_file():
        raise BundleError("the interface executable must be the one its packaged release build leaves")
    return built.resolve(strict=True)


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except Exception as error:
        message = str(error) if isinstance(error, BundleError) else type(error).__name__
        print(f"app assembly failed: {message}", file=sys.stderr)
        raise SystemExit(1)
