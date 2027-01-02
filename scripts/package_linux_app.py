#!/usr/bin/env python3
"""Stage the Linux RDX app or host as a component archive and write the pin the CLI compiles for it.

    package_linux_app.py --channel development|release --arch x64|arm64 --app /absolute/rdx-app-linux
                         --interface /absolute/rdx-interface --out /absolute/new-dir [--base-url https://host/path]
                         [--seed]
    package_linux_app.py --component host --channel development|release --arch x64|arm64 --app /absolute/rdx-host
                         --out /absolute/new-dir --base-url https://host/path [--seed]
    package_linux_app.py --verify-cli /absolute/rdx --catalog /absolute/app-catalog.json

The channel is the one the program and the CLI that pins it were built for (RDX_BUILD_CHANNEL). A development tree is
named rdx-<component>-development-linux-<arch>/, a release one rdx-<component>-linux-<arch>/, as the CLI's
Component::app_name has them. Every release pin and every host pin (development or release) must name its source
(--base-url): Catalog::production() refuses a sourceless host or release pin.

With --component host the program is rdx-host (cargo build -p rdx-host --features linux-direct-session,direct-audio), the tree is
rdx-host-<channel part>linux-<arch>/ holding rdx-host and resources/rdx-component.json (the host's manifest, which its
own --component-info prints), and --out receives host.app.tar.gz and host-catalog.json, which the CLI compiles in
with --features linux-host-catalog and RDX_LINUX_HOST_CATALOG. Everything else is as for the app.

The executable must be a 64-bit Linux program for ARCH (cargo build -p rdx-app-linux in a Linux machine of that
architecture, which needs GTK 4's development files). The app's tree also holds the GPUI interface, the home window
(--interface: `cargo build --release --manifest-path apps/interface/Cargo.toml -p rdx-interface`, a program for ARCH
named rdx-interface), beside the app, so the tree the CLI pins and installs is the one its own folder's programs trust
each other in; the host's tree holds none. The archive holds those programs and rdx-component.json under the tree's
name and nothing else. --out must not exist; it receives app.app.tar.gz,
app-catalog.json (the pin, in the form the CLI compiles in with --features linux-app-catalog and
RDX_LINUX_APP_CATALOG), report.json and the staged tree. The app is unsigned, so the pin is the archive's digest and
its tree's: the archive's digest of the file written, the tree's of the staged tree it was made from.

Without --base-url the pin names no source and the CLI installs the app only from this account's component cache;
with it the pin names <base>/components/archive-<sha256>.tar.gz, where publish_dev_build.sh uploads the archive, and
the CLI downloads it from there and verifies it against the pin. --seed puts the archive into this account's cache
(~/.local/share/rdx/<channel>/cache/<sha256>/archive.app.tar.gz), where a join finds it without downloading.
--verify-cli checks that a CLI holds this pin: the whole pin, as app-catalog.json holds it, was compiled in.
Staging does not install, launch or qualify a release.

This is Python, not Node like scripts/package_windows_app.mjs, because the Linux machines that build and publish
the CLI have Python and no Node; the tree digest is stage_component_fixture.tree_hash, the one the CLI's own Linux
pins are made with."""

import argparse
import gzip
import hashlib
import json
import os
from pathlib import Path
import pwd
import re
import shutil
import stat
import struct
import sys
import tempfile
import tomllib
from urllib.parse import urlsplit

sys.path.insert(0, str(Path(__file__).resolve().parent))
sys.path.insert(0, str(Path(__file__).resolve().parent / "app"))

from bundle import component_manifest  # noqa: E402
from stage_component_fixture import archive_bundle, entries, sha256, tree_hash  # noqa: E402

ROOT = Path(__file__).resolve().parents[1]
CHANNELS = ("development", "release")
EXECUTABLE = "rdx-app-linux"
INTERFACE = "rdx-interface"
MANIFEST = "rdx-component.json"
ARCHIVE = "app.app.tar.gz"
CATALOG = "app-catalog.json"
# What differs for each component: its program, where its manifest sits in the tree, its archive and its catalog.
COMPONENTS = {
    "app": {"executable": EXECUTABLE, "manifest": MANIFEST, "archive": ARCHIVE, "catalog": CATALOG},
    "host": {"executable": "rdx-host", "manifest": "resources/rdx-component.json", "archive": "host.app.tar.gz",
             "catalog": "host-catalog.json"},
}
# By the suffix `rdx update` and the component names use: e_machine, Rust's target, and the manifest's word.
ARCHITECTURES = {
    "x64": (62, "x86_64-unknown-linux-gnu", "x86_64"),
    "arm64": (183, "aarch64-unknown-linux-gnu", "aarch64"),
}
MAX_EXECUTABLE_BYTES = 1024 ** 3


class PackageError(Exception):
    """A refusal with a message safe to print."""


def require(condition, message):
    if not condition:
        raise PackageError(message)


def root_name(arch, component="app", channel="development"):
    """The tree's name, as the CLI's Component::app_name has it: the development channel's carries the channel."""
    return f"rdx-{component}-development-linux-{arch}" if channel == "development" else f"rdx-{component}-linux-{arch}"


def component_base_url(text):
    """A base the CLI would download from: HTTPS with a host and no credentials, query, fragment or blanks, without
    a trailing slash."""
    parts = urlsplit(text)
    require(parts.scheme == "https" and parts.hostname and parts.username is None and parts.password is None
            and not parts.query and not parts.fragment and "?" not in text and "#" not in text
            and not any(character.isspace() for character in text),
            "--base-url must be an absolute https URL without credentials, query, fragment or spaces")
    return text.rstrip("/")


def parse_args(argv):
    parser = argparse.ArgumentParser(add_help=False, exit_on_error=False)
    for option in ("--component", "--channel", "--arch", "--app", "--interface", "--out", "--base-url", "--verify-cli",
                   "--catalog"):
        parser.add_argument(option, action="append")
    parser.add_argument("--seed", action="store_true")
    try:
        parsed, extra = parser.parse_known_args(argv)
    except argparse.ArgumentError as error:
        raise PackageError(f"{error}; see --help") from error
    require(not extra, "unexpected arguments; see --help")
    given = {key: value for key, value in vars(parsed).items() if value not in (None, False)}
    require(all(value is True or len(value) == 1 for value in given.values()), "provide each option once")
    one = {key: (value if value is True else value[0]) for key, value in given.items()}

    def absolute(key, name=None):
        value = one.get(key)
        require(value and Path(value).is_absolute() and (name is None or Path(value).name == name),
                f"--{key.replace('_', '-')} must be an absolute path{f' to {name}' if name else ''}")
        return Path(value)

    if "verify_cli" in one:
        require(set(one) == {"verify_cli", "catalog"}, "--verify-cli takes only --catalog")
        return {"mode": "verify-cli", "cli": absolute("verify_cli"), "catalog": absolute("catalog")}
    component = one.get("component", "app")
    require(component in COMPONENTS, "--component is app or host")
    require(one.get("channel") in CHANNELS, "--channel is development or release")
    # A release CLI and any host catalog (development or release) must name a download source:
    # Catalog::production() treats an empty host or release URL as fatal (component_catalog.rs).
    require((one.get("channel") == "development" and component == "app") or "base_url" in one,
            "a release or host component needs --base-url")
    require(one.get("arch") in ARCHITECTURES, "--arch is x64 or arm64")
    require(set(one) <= {"component", "channel", "arch", "app", "interface", "out", "base_url", "seed"},
            "unexpected options; see --help")
    # Only the app's tree holds the interface, and it always does.
    require(("interface" in one) == (component == "app"),
            "--interface goes with the app, whose tree holds the interface, and not with the host")
    return {"mode": "stage", "component": component, "channel": one["channel"], "arch": one["arch"],
            "app": absolute("app", COMPONENTS[component]["executable"]),
            "interface": absolute("interface", INTERFACE) if component == "app" else None,
            "out": absolute("out"),
            "base_url": component_base_url(one["base_url"]) if "base_url" in one else None,
            "seed": one.get("seed", False)}


def app_executable(data, arch, component="app"):
    """A 64-bit little-endian ELF executable or position-independent executable for ARCH."""
    machine = ARCHITECTURES[arch][0]
    is_elf = len(data) >= 64 and data[:7] == b"\x7fELF\x02\x01\x01"
    kind, found = struct.unpack_from("<HH", data, 16) if is_elf else (0, 0)
    require(is_elf and kind in (2, 3) and found == machine, f"the {component} must be a 64-bit Linux {arch} program")


def host_manifest(version, arch, channel="development"):
    """The manifest the host's own --component-info prints, from the constants it is built with."""
    def constant(relative, name):
        found = re.findall(rf"^pub const {name}: u8 = ([0-9]+);[ \t]*$", (ROOT / relative).read_text(), re.MULTILINE)
        require(len(found) == 1, "component protocol constant unavailable")
        return int(found[0])

    return {"component": "host", "version": version, "channel": channel, "architecture": ARCHITECTURES[arch][2],
            "control_protocol": constant("crates/rdx-control/src/lib.rs", "CONTROL_PROTOCOL"),
            "session_protocol": constant("crates/rdx-protocol/src/lib.rs", "SESSION_PROTOCOL"),
            "media_abi": constant("crates/rdx-control/src/lib.rs", "MEDIA_ABI")}


def workspace_version():
    return tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]


def app_pin(manifest, arch, tree, archive, base_url, component="app", channel="development"):
    """The one pin the CLI compiles for the component, in the shape of its ArtifactPin."""
    _, triple, _ = ARCHITECTURES[arch]
    listed = entries(tree, root_name(arch, component, channel))
    digest = sha256(archive)
    versions = ({"media_abi": manifest["media_abi"]} if component == "host" else
                {"owner_wire": manifest["owner_wire"], "direct_version": manifest["direct_version"]})
    require((channel == "development" and component == "app") or bool(base_url),
            "a release or host component needs a base URL")
    is_github_releases = bool(
        base_url and re.fullmatch(r"https://github\.com/[A-Za-z0-9._-]+/[A-Za-z0-9._-]+/releases", base_url)
    )
    archive_url = (
        f"{base_url}/download/v{manifest['version']}/update-component-{digest}.tar.gz"
        if is_github_releases
        else f"{base_url}/components/archive-{digest}.tar.gz"
        if base_url
        else ""
    )
    return {
        "component": component, "version": manifest["version"], "rust_target": triple,
        "component_architecture": manifest["architecture"], "control_protocol": manifest["control_protocol"],
        **({"owner_wire": versions["owner_wire"]} if component == "app" else {}),
        "session_protocol": manifest["session_protocol"],
        **({"direct_version": versions["direct_version"]} if component == "app" else {}),
        **({"media_abi": versions["media_abi"]} if component == "host" else {}),
        "app_name": root_name(arch, component, channel),
        "url": archive_url,
        "compressed_bytes": archive.stat().st_size, "archive_sha256": digest,
        "tree_sha256": tree_hash(tree, root_name(arch, component, channel)),
        "max_expanded_bytes": len(gzip.decompress(archive.read_bytes())),
        "max_entries": len(listed), "max_file_bytes": max(path.stat().st_size for _, path in listed if path.is_file()),
        "max_path_bytes": 255, "max_depth": 16,
    }


def pin_catalog(pin, channel="development"):
    """The catalog file's text, compact, so that the CLI that compiles it holds the pin's exact bytes."""
    return json.dumps({"schema_version": 1, "channel": channel, "artifacts": [pin]}, separators=(",", ":"))


def cli_holds_pin(cli_bytes, pin):
    require(json.dumps(pin, separators=(",", ":")).encode() in cli_bytes,
            f"the CLI was not compiled with this {pin['component']}'s pin")


def ordinary(path):
    metadata = path.lstat()
    require(stat.S_ISREG(metadata.st_mode) and 0 < metadata.st_size <= MAX_EXECUTABLE_BYTES,
            f"{path} is not a bounded ordinary file")


def package_app(*, app, arch, out, interface=None, version=None, base_url=None, component="app",
                channel="development"):
    """Stages the tree in OUT/bundle, archives it and writes the catalog; the pin. The app's tree holds `interface`
    beside the app, and the host's holds none."""
    names = COMPONENTS[component]
    require((interface is not None) == (component == "app"),
            "the app's tree holds the interface and the host's holds none")
    ordinary(app)
    data = app.read_bytes()
    app_executable(data, arch, component)
    if interface is not None:
        ordinary(interface)
        interface_data = interface.read_bytes()
        app_executable(interface_data, arch, "interface")
    version = version or workspace_version()
    require(channel in CHANNELS, "the channel is development or release")
    require((channel == "development" and component == "app") or bool(base_url),
            "a release or host component needs a base URL")
    if component == "host":
        manifest = host_manifest(version, arch, channel)
    else:
        manifest = dict(component_manifest(version, channel), architecture=ARCHITECTURES[arch][2])
    out.parent.mkdir(parents=True, exist_ok=True)
    out.mkdir()
    report = {"schema_version": 1, "outcome": "in_progress", "component": component, "channel": channel,
              "target": f"linux-{arch}", "signing": "not_performed", "installation": "not_performed"}
    try:
        tree = out / "bundle" / root_name(arch, component, channel)
        tree.mkdir(parents=True)
        tree.chmod(0o755)
        program = tree / names["executable"]
        program.write_bytes(data)
        program.chmod(0o755)
        if interface is not None:
            (tree / INTERFACE).write_bytes(interface_data)
            (tree / INTERFACE).chmod(0o755)
        manifest_path = tree / names["manifest"]
        if manifest_path.parent != tree:
            manifest_path.parent.mkdir()
            manifest_path.parent.chmod(0o755)
        manifest_path.write_text(json.dumps(manifest, indent=2) + "\n")
        manifest_path.chmod(0o644)
        inventory = sorted(path.relative_to(tree).as_posix() for path in tree.rglob("*") if path.is_file())
        expected = [names["executable"], names["manifest"], *([INTERFACE] if interface is not None else [])]
        require(inventory == sorted(expected), f"unexpected {component} package inventory")
        require(program.read_bytes() == data, "the packaged program differs from its source")
        archive = out / names["archive"]
        archive_bundle(tree, archive, root_name(arch, component, channel))
        pin = app_pin(manifest, arch, tree, archive, base_url, component, channel)
        (out / names["catalog"]).write_text(pin_catalog(pin, channel) + "\n")
        report.update(outcome="staged_unauthenticated", component=manifest, pin=pin)
        return pin
    except BaseException as error:
        report.update(outcome="failed", failure=str(error))
        raise
    finally:
        (out / "report.json").write_text(json.dumps(report, indent=2) + "\n")


def private_directory(path):
    """Makes PATH as the CLI makes the folders of its component root: this account's, and only its."""
    try:
        path.mkdir(mode=0o700)
    except FileExistsError:
        pass
    metadata = path.lstat()
    require(stat.S_ISDIR(metadata.st_mode) and metadata.st_uid == os.geteuid()
            and stat.S_IMODE(metadata.st_mode) & 0o7022 == 0,
            f"{path} is not a folder that only this account can write")


def seed_cache(archive, pin, home, channel="development"):
    """Puts ARCHIVE where the CLI looks for the pinned archive in HOME's development component root, and returns
    where. The archive must be the pin's; the channel root must be private, as the CLI requires."""
    require(archive.stat().st_size == pin["compressed_bytes"] and sha256(archive) == pin["archive_sha256"],
            "the archive is not the one the pin names")
    folder = home
    for name in (".local", "share", "rdx", channel):
        folder = folder / name
        private_directory(folder)
    require(stat.S_IMODE(folder.lstat().st_mode) & 0o077 == 0, f"{folder} must be private to this account")
    for name in ("cache", pin["archive_sha256"]):
        folder = folder / name
        private_directory(folder)
        require(stat.S_IMODE(folder.lstat().st_mode) & 0o077 == 0, f"{folder} must be private to this account")
    seeded = folder / "archive.app.tar.gz"
    descriptor, partial = tempfile.mkstemp(prefix=".seed-", dir=folder)
    try:
        with os.fdopen(descriptor, "wb") as target, archive.open("rb") as source:
            shutil.copyfileobj(source, target)
            target.flush()
            os.fsync(target.fileno())
        os.chmod(partial, 0o600)
        os.replace(partial, seeded)
    except BaseException:
        Path(partial).unlink(missing_ok=True)
        raise
    return seeded


def account_home():
    """The home the CLI uses: the account's, from the password database, not $HOME."""
    return Path(pwd.getpwuid(os.geteuid()).pw_dir)


def main(argv):
    if argv == ["--help"]:
        print(__doc__)
        return 0
    options = parse_args(argv)
    if options["mode"] == "verify-cli":
        pin = json.loads(options["catalog"].read_text())["artifacts"][0]
        cli_holds_pin(options["cli"].read_bytes(), pin)
        print(f"The CLI holds the {pin['component']}'s pin.")
        return 0
    component = options["component"]
    require(sys.platform == "linux", f"the Linux {component} is packaged on Linux")
    pin = package_app(app=options["app"], arch=options["arch"], out=options["out"], interface=options["interface"],
                      base_url=options["base_url"], component=component, channel=options["channel"])
    print(f"Linux {component} staged ({pin['compressed_bytes']} bytes, tree {pin['tree_sha256']}).")
    if options["seed"]:
        archive = options["out"] / COMPONENTS[component]["archive"]
        print(f"Seeded {seed_cache(archive, pin, account_home(), options['channel'])}.")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main(sys.argv[1:]))
    except (PackageError, OSError, ValueError, KeyError) as error:
        print(f"package_linux_app: {error}", file=sys.stderr)
        raise SystemExit(1)
