"""scripts/package_linux_app.py: the Linux RDX app's component tree, its archive and the pin the CLI compiles for it,
the per-user cache it seeds, and the executables and options it refuses.

What the CLI does with the pin and the archive (reads the catalog, verifies the tree, installs it) is
crates/rdx's own tests; this holds the packager to the form the CLI reads."""

import json
import os
from pathlib import Path
import stat
import struct
import sys
import tarfile
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))

from package_linux_app import (  # noqa: E402
    PackageError, app_executable, cli_holds_pin, host_manifest, package_app, parse_args, pin_catalog, seed_cache,
)
from stage_component_fixture import tree_hash  # noqa: E402

sys.path.insert(0, str(Path(__file__).resolve().parent / "app"))
from bundle import component_manifest  # noqa: E402

X86_64, AARCH64 = 62, 183
MACHINE = {"x64": X86_64, "arm64": AARCH64}
TRIPLE = {"x64": "x86_64-unknown-linux-gnu", "arm64": "aarch64-unknown-linux-gnu"}
ARCHITECTURE = {"x64": "x86_64", "arm64": "aarch64"}


def elf(machine=X86_64, kind=3, elf_class=2):
    """The smallest ELF header the packager reads: a 64-bit little-endian executable (2) or PIE (3)."""
    header = bytearray(64)
    header[:7] = bytes([0x7F, 0x45, 0x4C, 0x46, elf_class, 1, 1])
    struct.pack_into("<HHI", header, 16, kind, machine, 1)
    struct.pack_into("<H", header, 52, 64)
    return bytes(header) + b"synthetic body"


class Scratch(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory(prefix="rdx-package-linux-app-test-")
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name).resolve()

    def app(self, data=None, name="rdx-app-linux"):
        path = self.root / name
        path.write_bytes(data if data is not None else elf())
        path.chmod(0o755)
        return path

    def interface(self, data=None):
        return self.app(data, "rdx-interface")

    def package(self, **options):
        """package_app, with a stand-in interface for the architecture unless the call names one: the app's tree
        always holds it, the host's never."""
        if options.get("component", "app") == "app" and "interface" not in options:
            options["interface"] = self.interface(elf(MACHINE[options["arch"]]))
        return package_app(**options)


class Arguments(unittest.TestCase):
    def test_staging_takes_the_development_channel_an_architecture_and_absolute_paths(self):
        stage = ["--channel", "development", "--arch", "x64", "--app", "/stage/rdx-app-linux",
                 "--interface", "/stage/rdx-interface", "--out", "/work/app"]
        self.assertEqual(parse_args(stage), {"mode": "stage", "component": "app", "channel": "development", "arch": "x64",
                                             "app": Path("/stage/rdx-app-linux"),
                                             "interface": Path("/stage/rdx-interface"), "out": Path("/work/app"),
                                             "base_url": None, "seed": False})
        self.assertEqual(parse_args([*stage, "--seed"])["seed"], True)
        self.assertEqual(parse_args([*stage, "--base-url", "https://dl.example/dev//"])["base_url"],
                         "https://dl.example/dev")
        self.assertEqual(parse_args(["--verify-cli", "/work/rdx", "--catalog", "/work/app-catalog.json"]),
                         {"mode": "verify-cli", "cli": Path("/work/rdx"), "catalog": Path("/work/app-catalog.json")})
        host = ["--component", "host", *stage[:4], "--app", "/stage/rdx-host", *stage[8:],
                "--base-url", "https://dl.example/dev"]
        self.assertEqual(parse_args(host)["component"], "host")
        self.assertEqual(parse_args(host)["app"], Path("/stage/rdx-host"))
        self.assertEqual(parse_args(host)["base_url"], "https://dl.example/dev")
        self.assertIsNone(parse_args(host)["interface"])
        refused = [
            [],
            ["--component", "viewer", *stage],
            ["--component", "host", *stage],
            ["--component", "host", *stage[:4], "--app", "/stage/rdx-host", *stage[8:]],
            ["--component", "app", "--component", "host", *stage],
            ["--channel", "release", *stage[2:]],
            [*stage[:2], "--arch", "x86", *stage[4:]],
            [*stage[:4], "--app", "rdx-app-linux", *stage[6:]],
            [*stage[:4], "--app", "/stage/rdx-app-windows.exe", *stage[6:]],
            [*stage[:8], "--out", "work/app"],
            stage[:8],
            # The app's tree always holds the interface, and the host's never does.
            [*stage[:6], *stage[8:]],
            [*stage[:6], "--interface", "rdx-interface", *stage[8:]],
            [*stage[:6], "--interface", "/stage/rdx-other", *stage[8:]],
            ["--component", "host", *stage[:4], "--app", "/stage/rdx-host", *stage[6:]],
            [*stage, "--channel", "development"],
            [*stage, "--base-url", "http://dl.example/dev"],
            [*stage, "--base-url", "https://user:secret@dl.example"],
            [*stage, "--base-url", "https://dl.example/a?b=1"],
            [*stage, "--base-url", "https://dl.example/a#f"],
            ["--verify-cli", "/work/rdx"],
            ["--verify-cli", "/work/rdx", "--catalog", "/work/app-catalog.json", "--seed"],
        ]
        for args in refused:
            with self.assertRaises(PackageError, msg=args):
                parse_args(args)


class Executable(unittest.TestCase):
    def test_the_executable_is_a_64_bit_linux_program_for_the_architecture_it_is_packaged_for(self):
        for arch, machine in MACHINE.items():
            app_executable(elf(machine, kind=2), arch)
            app_executable(elf(machine, kind=3), arch)
        for case, arch, data in (
            ("x86_64 as arm64", "arm64", elf(X86_64)),
            ("arm64 as x64", "x64", elf(AARCH64)),
            ("a relocatable object", "x64", elf(kind=1)),
            ("a 32-bit program", "x64", elf(elf_class=1)),
            ("a Mach-O program", "arm64", b"\xcf\xfa\xed\xfe" + bytes(60)),
            ("a script", "x64", b"#!/bin/sh\necho rdx\n"),
            ("nothing", "x64", b""),
        ):
            with self.assertRaises(PackageError, msg=case):
                app_executable(data, arch)


class Package(Scratch):
    def extracted(self, archive, label):
        directory = self.root / f"extracted-{label}"
        directory.mkdir()
        with tarfile.open(archive, "r:gz") as opened:
            opened.extractall(directory, filter="tar")
        return directory

    def test_the_archive_holds_the_app_the_interface_and_the_manifest_under_one_root_and_the_pin_describes_it(self):
        for arch in ("x64", "arm64"):
            with self.subTest(arch=arch):
                name = f"rdx-app-development-linux-{arch}"
                program = elf(MACHINE[arch])
                interface = elf(MACHINE[arch]) + b" the home window"
                out = self.root / f"out-{arch}"
                pin = self.package(app=self.app(program), interface=self.interface(interface), arch=arch, out=out,
                                   version="0.1.0")
                archive = out / "app.app.tar.gz"
                with tarfile.open(archive, "r:gz") as opened:
                    members = {member.name: member for member in opened.getmembers()}
                self.assertEqual(sorted(members), [name, f"{name}/rdx-app-linux", f"{name}/rdx-component.json",
                                                   f"{name}/rdx-interface"])
                self.assertEqual(members[f"{name}/rdx-app-linux"].mode, 0o755)
                self.assertEqual(members[f"{name}/rdx-interface"].mode, 0o755)
                self.assertEqual(members[f"{name}/rdx-component.json"].mode, 0o644)
                self.assertTrue(all(member.uid == 0 and member.mtime == 0 for member in members.values()))

                tree = self.extracted(archive, arch) / name
                self.assertEqual((tree / "rdx-app-linux").read_bytes(), program)
                self.assertEqual((tree / "rdx-interface").read_bytes(), interface)
                self.assertEqual(pin["max_entries"], 4)
                manifest = json.loads((tree / "rdx-component.json").read_text())
                # The protocols the macOS app's manifest carries, which the CLI compiles; the architecture is this one's.
                self.assertEqual(manifest, dict(component_manifest("0.1.0"), architecture=ARCHITECTURE[arch]))
                self.assertEqual(pin["tree_sha256"], tree_hash(tree, name))
                self.assertEqual(pin["compressed_bytes"], archive.stat().st_size)
                self.assertEqual([pin[key] for key in ("component", "app_name", "url", "rust_target",
                                                      "component_architecture", "version")],
                                 ["app", name, "", TRIPLE[arch], ARCHITECTURE[arch], "0.1.0"])
                for key in ("control_protocol", "owner_wire", "session_protocol", "direct_version"):
                    self.assertEqual(pin[key], manifest[key], key)
                self.assertNotIn("media_abi", pin)
                catalog = json.loads((out / "app-catalog.json").read_text())
                self.assertEqual(catalog, {"schema_version": 1, "channel": "development", "artifacts": [pin]})

    def test_the_host_archive_holds_its_program_and_resources_manifest_and_the_pin_names_its_media_abi(self):
        base = "https://dl.example/dev"
        for arch in ("x64", "arm64"):
            with self.subTest(arch=arch):
                name = f"rdx-host-development-linux-{arch}"
                program = elf(MACHINE[arch])
                out = self.root / f"host-{arch}"
                pin = self.package(app=self.app(program, "rdx-host"), arch=arch, out=out, version="0.1.0",
                                  base_url=base, component="host")
                archive = out / "host.app.tar.gz"
                with tarfile.open(archive, "r:gz") as opened:
                    members = sorted(member.name for member in opened.getmembers())
                self.assertEqual(members, [name, f"{name}/rdx-host", f"{name}/resources",
                                           f"{name}/resources/rdx-component.json"])
                tree = self.extracted(archive, f"host-{arch}") / name
                self.assertEqual((tree / "rdx-host").read_bytes(), program)
                manifest = json.loads((tree / "resources/rdx-component.json").read_text())
                self.assertEqual(manifest, host_manifest("0.1.0", arch))
                self.assertEqual(sorted(manifest), ["architecture", "channel", "component", "control_protocol",
                                                    "media_abi", "session_protocol", "version"])
                self.assertEqual(manifest["architecture"], ARCHITECTURE[arch])
                self.assertEqual([pin[key] for key in ("component", "app_name", "rust_target", "url")],
                                 ["host", name, TRIPLE[arch],
                                  f"{base}/components/archive-{pin['archive_sha256']}.tar.gz"])
                for key in ("control_protocol", "session_protocol", "media_abi"):
                    self.assertEqual(pin[key], manifest[key], key)
                self.assertNotIn("owner_wire", pin)
                self.assertNotIn("direct_version", pin)
                self.assertEqual(pin["max_entries"], 4)
                self.assertEqual(pin["tree_sha256"], tree_hash(tree, name))
                self.assertEqual(json.loads((out / "host-catalog.json").read_text())["artifacts"], [pin])
                self.assertFalse((out / "app.app.tar.gz").exists())
        # A sourceless development host pin is refused before creating out: Catalog::production() rejects empty host URLs.
        bare = self.root / "bare-dev-host"
        with self.assertRaises(PackageError):
            self.package(app=self.app(elf(), "rdx-host"), arch="x64", out=bare, version="0.1.0", component="host")
        self.assertFalse(bare.exists())

    def test_the_apps_tree_is_never_made_without_a_matching_interface_and_the_hosts_never_holds_one(self):
        for label, interface, component in (
            ("no interface", None, "app"),
            ("an interface of another architecture", elf(AARCH64), "app"),
            ("an interface that is no ELF", b"#!/bin/sh\n", "app"),
            ("an interface in the host's tree", elf(), "host"),
        ):
            with self.subTest(label):
                out = self.root / "refused"
                with self.assertRaises(PackageError):
                    package_app(app=self.app(name="rdx-host" if component == "host" else "rdx-app-linux"),
                                interface=self.interface(interface) if interface else None, arch="x64", out=out,
                                version="0.1.0", component=component)
                self.assertFalse(out.exists())

    def test_the_same_program_packages_to_the_same_bytes_and_an_existing_output_is_never_written_into(self):
        app = self.app()
        first = self.package(app=app, arch="x64", out=self.root / "first", version="0.1.0")
        second = self.package(app=app, arch="x64", out=self.root / "second", version="0.1.0")
        self.assertEqual((first["archive_sha256"], first["tree_sha256"]),
                         (second["archive_sha256"], second["tree_sha256"]))
        with self.assertRaises(FileExistsError):
            self.package(app=app, arch="x64", out=self.root / "second", version="0.1.0")
        with self.assertRaises(PackageError):
            self.package(app=self.app(elf(AARCH64), "arm-build"), arch="x64", out=self.root / "third",
                        version="0.1.0")
        self.assertFalse((self.root / "third").exists())

    def test_with_a_base_url_the_pin_names_where_its_archive_is_published_by_its_digest(self):
        pin = self.package(app=self.app(), arch="x64", out=self.root / "out", version="0.1.0",
                          base_url="https://dl.example/dev")
        self.assertEqual(pin["url"], f"https://dl.example/dev/components/archive-{pin['archive_sha256']}.tar.gz")
        self.assertEqual(json.loads((self.root / "out/app-catalog.json").read_text())["artifacts"], [pin])

    def test_a_release_component_is_named_for_the_release_channel_and_its_pin_names_its_source(self):
        base = "https://dl.example"
        for component, executable, archive in (("app", "rdx-app-linux", "app.app.tar.gz"),
                                               ("host", "rdx-host", "host.app.tar.gz")):
            with self.subTest(component=component):
                name = f"rdx-{component}-linux-x64"
                out = self.root / f"release-{component}"
                pin = self.package(app=self.app(elf(), executable), arch="x64", out=out, version="0.2.0",
                                  base_url=base, component=component, channel="release")
                with tarfile.open(out / archive, "r:gz") as opened:
                    roots = {member.name.split("/")[0] for member in opened.getmembers()}
                self.assertEqual(roots, {name})
                manifest_path = "rdx-component.json" if component == "app" else "resources/rdx-component.json"
                manifest = json.loads((self.extracted(out / archive, f"release-{component}") / name
                                       / manifest_path).read_text())
                self.assertEqual(manifest["channel"], "release")
                self.assertEqual(pin["app_name"], name)
                self.assertEqual(pin["url"], f"{base}/components/archive-{pin['archive_sha256']}.tar.gz")
                catalog = json.loads((out / f"{component}-catalog.json").read_text())
                self.assertEqual(catalog, {"schema_version": 1, "channel": "release", "artifacts": [pin]})
                # A release pin without a source is never made: the CLI could not install it.
                with self.assertRaises(PackageError):
                    self.package(app=self.app(elf(), executable), arch="x64", out=self.root / f"bare-{component}",
                                version="0.2.0", component=component, channel="release")
        stage = ["--channel", "release", "--arch", "arm64", "--app", "/stage/rdx-app-linux",
                 "--interface", "/stage/rdx-interface", "--out", "/work/app"]
        self.assertEqual(parse_args([*stage, "--base-url", base])["channel"], "release")
        with self.assertRaises(PackageError):
            parse_args(stage)
        gh_base = "https://github.com/GetRDX/rdx/releases"
        gh_pin = self.package(app=self.app(elf(), "rdx-app-linux"), arch="x64", out=self.root / "gh-release-app",
                              version="0.3.0", base_url=gh_base, component="app", channel="release")
        self.assertEqual(gh_pin["url"], f"{gh_base}/download/v0.3.0/update-component-{gh_pin['archive_sha256']}.tar.gz")

    def test_a_cli_holds_the_pin_only_if_it_was_compiled_with_this_apps_pin(self):
        current = self.package(app=self.app(elf(kind=3)), arch="x64", out=self.root / "a", version="0.1.0")
        earlier = self.package(app=self.app(elf(kind=2), "earlier"), arch="x64", out=self.root / "b",
                              version="0.1.0")
        self.assertNotEqual(current["tree_sha256"], earlier["tree_sha256"])
        compiled = b"\x7fELF cli " + (self.root / "a/app-catalog.json").read_bytes() + b" tail"
        self.assertEqual(pin_catalog(current).encode() + b"\n", (self.root / "a/app-catalog.json").read_bytes())
        cli_holds_pin(compiled, current)
        with self.assertRaises(PackageError):
            cli_holds_pin(compiled, earlier)
        with self.assertRaises(PackageError):
            cli_holds_pin(b"\x7fELF a CLI built without the catalog", current)


class Seed(Scratch):
    def channel_root(self, home):
        return home / ".local/share/rdx/development"

    def test_the_archive_is_seeded_where_the_cli_looks_for_it_privately_and_once(self):
        self.package(app=self.app(), arch="x64", out=self.root / "out", version="0.1.0")
        pin = json.loads((self.root / "out/app-catalog.json").read_text())["artifacts"][0]
        home = self.root / "home"
        home.mkdir(mode=0o755)
        seeded = seed_cache(self.root / "out/app.app.tar.gz", pin, home)
        root = self.channel_root(home)
        self.assertEqual(seeded, root / "cache" / pin["archive_sha256"] / "archive.app.tar.gz")
        self.assertEqual(seeded.read_bytes(), (self.root / "out/app.app.tar.gz").read_bytes())
        self.assertEqual(stat.S_IMODE(seeded.stat().st_mode), 0o600)
        for directory in (home / ".local", home / ".local/share", home / ".local/share/rdx", root, root / "cache",
                          seeded.parent):
            self.assertEqual(stat.S_IMODE(directory.stat().st_mode), 0o700, directory)
        # Seeding again leaves one copy, and nothing beside it.
        seed_cache(self.root / "out/app.app.tar.gz", pin, home)
        self.assertEqual([path.name for path in seeded.parent.iterdir()], ["archive.app.tar.gz"])

    def test_a_channel_root_others_could_write_or_an_archive_that_is_not_the_pins_is_never_seeded(self):
        self.package(app=self.app(), arch="x64", out=self.root / "out", version="0.1.0")
        pin = json.loads((self.root / "out/app-catalog.json").read_text())["artifacts"][0]
        home = self.root / "home"
        root = self.channel_root(home)
        root.mkdir(parents=True)
        os.chmod(root, 0o770)
        with self.assertRaises(PackageError):
            seed_cache(self.root / "out/app.app.tar.gz", pin, home)
        self.assertEqual(list(root.iterdir()), [])
        os.chmod(root, 0o700)
        other = self.root / "other.tar.gz"
        other.write_bytes(b"not the pinned archive")
        with self.assertRaises(PackageError):
            seed_cache(other, pin, home)
        self.assertFalse((root / "cache").exists())


if __name__ == "__main__":
    unittest.main()
