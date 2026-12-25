import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
CHECK = ROOT / "scripts" / "check_viewer_dependencies.sh"


class ViewerDependencyCheckTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="rdx-viewer-dependencies-")
        self.root = Path(self.temp.name)
        (self.root / "scripts").mkdir()
        shutil.copy2(CHECK, self.root / "scripts" / CHECK.name)
        self.write(
            "Cargo.toml",
            """[workspace]
resolver = "2"
members = ["crates/rdx-session", "crates/rdx-app", "crates/rdx-viewer-core", "crates/rdx-media"]
""",
        )
        self.package("rdx-session", "[features]\nhost = []\n")
        self.package(
            "rdx-app",
            '[dependencies]\nrdx-session = { path = "../rdx-session", default-features = false }\n',
        )
        self.package("rdx-viewer-core", "[features]\nbindings = []\n")
        self.package("rdx-media", "")
        self.assertEqual(self.cargo("generate-lockfile").returncode, 0)

    def tearDown(self):
        self.temp.cleanup()

    def write(self, relative, contents):
        path = self.root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(contents)

    def package(self, name, extra):
        self.write(
            f"crates/{name}/Cargo.toml",
            f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2021"\n\n{extra}',
        )
        self.write(f"crates/{name}/src/lib.rs", "")

    def cargo(self, *args):
        return subprocess.run(
            ["cargo", *args], cwd=self.root, text=True, capture_output=True, check=False
        )

    def check(self, name):
        return subprocess.run(
            ["bash", f"scripts/{CHECK.name}", name],
            cwd=self.root,
            text=True,
            capture_output=True,
            check=False,
        )

    def test_rejects_host_feature_and_media_dependency_from_resolved_graphs(self):
        allowed = self.check("no-host-rdx-app")
        self.assertEqual(allowed.returncode, 0, allowed.stdout + allowed.stderr)

        self.package(
            "rdx-app",
            '[dependencies]\nrdx-session = { path = "../rdx-session", features = ["host"] }\n',
        )
        self.assertEqual(self.cargo("generate-lockfile").returncode, 0)
        host = self.check("no-host-rdx-app")
        self.assertNotEqual(host.returncode, 0, host.stdout + host.stderr)
        self.assertIn("rdx-app enables rdx-session's host feature", host.stderr)

        self.package(
            "rdx-viewer-core",
            '[features]\nbindings = []\n\n[dependencies]\nrdx-media = { path = "../rdx-media" }\n',
        )
        self.assertEqual(self.cargo("generate-lockfile").returncode, 0)
        media = self.check("viewer-core-default")
        self.assertNotEqual(media.returncode, 0, media.stdout + media.stderr)
        self.assertIn("rdx-viewer-core (default) depends on rdx-media", media.stderr)


if __name__ == "__main__":
    unittest.main()
