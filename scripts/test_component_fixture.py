import hashlib
import json
import os
from http.client import HTTPConnection
from pathlib import Path
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile
import threading
import unittest
from unittest import mock

import stage_component_fixture
import stage_npm_preview
import verify_component_fixture
from stage_component_fixture import archive_bundle, project_codex, run_recorded, signing_identity, tree_hash
from verify_component_fixture import Server, kill_during_download


class ComponentFixtureTests(unittest.TestCase):
    def test_project_codex_resolves_checkout_and_linked_worktree(self):
        with tempfile.TemporaryDirectory() as temporary:
            checkout = Path(temporary) / "checkout"
            worktree = Path(temporary) / "worktree"
            subprocess.run(["git", "init", "-q", str(checkout)], check=True)
            subprocess.run(["git", "-C", str(checkout), "-c", "user.name=Fixture",
                            "-c", "user.email=fixture@example.invalid", "-c", "commit.gpgsign=false",
                            "commit", "--allow-empty", "-q", "-m", "fixture"], check=True)
            subprocess.run(["git", "-C", str(checkout), "worktree", "add", "--detach",
                            "-q", str(worktree)], check=True)
            codex = (checkout / ".codex").resolve()
            codex.mkdir()
            for source in (checkout, worktree):
                with mock.patch.object(stage_npm_preview, "ROOT", source):
                    self.assertEqual(project_codex(), codex)
                    self.assertEqual(verify_component_fixture.project_codex(), codex)

    @unittest.skipUnless(
        (stage_npm_preview.ROOT / ".codex").is_dir(),
        "private .codex directory excluded from public export",
    )
    def test_entrypoints_accept_canonical_codex(self):
        codex = project_codex()
        receipt = codex / "evidence/component-fixture-test/receipt.json"
        with (mock.patch.object(Path, "cwd", return_value=codex),
              mock.patch.object(sys, "argv", ["stage_component_fixture.py", "--output", str(receipt.parent),
                                              "--port", "55555", "--host-app", "/nonexistent"]),
              mock.patch.object(stage_component_fixture, "stage", return_value=receipt),
              mock.patch("builtins.print")):
            stage_component_fixture.main()
        with (mock.patch.object(Path, "cwd", return_value=codex),
              mock.patch.object(sys, "argv", ["verify_component_fixture.py", "--stage", str(receipt.parent)]),
              mock.patch.object(verify_component_fixture, "verify", return_value=receipt.parent),
              mock.patch("builtins.print")):
            verify_component_fixture.main()

    @unittest.skipUnless(
        (stage_npm_preview.ROOT / ".codex").is_dir(),
        "private .codex directory excluded from public export",
    )
    def test_recorded_command_runs_from_canonical_codex(self):
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary)
            receipt = {"commands": []}
            run_recorded(output, receipt, "cwd", [sys.executable, "-c", "import os; print(os.getcwd())"],
                         os.environ.copy(), 10)
            self.assertEqual((output / "cwd.stdout").read_text().strip(), str(project_codex()))

    def test_codesign_requirement_is_assignment_from_stdout(self):
        completed = [
            mock.Mock(returncode=0, stdout=b"", stderr=b""),
            mock.Mock(returncode=0, stdout=b"designated => identifier fixture and anchor apple generic\n",
                      stderr=b"TeamIdentifier=FIXTURETEAM\n"),
        ]
        with mock.patch("stage_component_fixture.subprocess.run", side_effect=completed):
            team, requirement = signing_identity(Path("Fixture.app"))
        self.assertEqual(team, "FIXTURETEAM")
        self.assertEqual(requirement, "=identifier fixture and anchor apple generic")

    def bundle(self, root):
        bundle = root / "Fixture.app"
        (bundle / "Contents/Frameworks").mkdir(parents=True)
        binary = bundle / "Contents/tool"
        binary.write_bytes(b"fixture")
        binary.chmod(0o755)
        (bundle / "Contents/Frameworks/current").symlink_to("../tool")
        return bundle

    def test_tree_hash_uses_closed_binary_encoding(self):
        with tempfile.TemporaryDirectory() as temporary:
            bundle = self.bundle(Path(temporary))
            expected = hashlib.sha256()
            for kind, relative, body in [
                (b"D", "Fixture.app", b""),
                (b"D", "Fixture.app/Contents", b""),
                (b"D", "Fixture.app/Contents/Frameworks", b""),
                (b"L", "Fixture.app/Contents/Frameworks/current",
                 struct.pack(">I", len(b"../tool")) + b"../tool"),
                (b"F", "Fixture.app/Contents/tool",
                 struct.pack(">Q", len(b"fixture")) + b"fixture"),
            ]:
                path = relative.encode("ascii")
                mode = stat.S_IMODE((bundle.parent / relative).lstat().st_mode) & 0o777
                expected.update(kind + struct.pack(">I", len(path)) + path + struct.pack(">I", mode) + body)
            self.assertEqual(tree_hash(bundle), expected.hexdigest())
            self.assertNotEqual(tree_hash(bundle, "RDX Host Development.app"), tree_hash(bundle))

    def test_archive_is_deterministic_and_preserves_relative_link(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            bundle = self.bundle(root)
            first, second = root / "first.tgz", root / "second.tgz"
            archive_bundle(bundle, first)
            archive_bundle(bundle, second)
            self.assertEqual(first.read_bytes(), second.read_bytes())
            with tarfile.open(first, "r:gz") as archive:
                link = archive.getmember("Fixture.app/Contents/Frameworks/current")
                self.assertTrue(link.issym())
                self.assertEqual(link.linkname, "../tool")
                self.assertEqual(stat.S_IMODE(archive.getmember("Fixture.app/Contents/tool").mode), 0o755)

    def test_loopback_server_has_closed_paths_and_interrupts_body(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            archives = {"host": root / "host"}
            archives["host"].write_bytes(b"host archive")
            with Server(0, archives) as server:
                port = server.http.server_address[1]
                connection = HTTPConnection("127.0.0.1", port, timeout=3)
                connection.request("GET", "/unknown")
                response = connection.getresponse()
                self.assertEqual(response.status, 404)
                response.read()
                connection.close()
                server.mode = "interrupted"
                connection = HTTPConnection("127.0.0.1", port, timeout=3)
                connection.request("GET", "/host.app.tar.gz")
                response = connection.getresponse()
                self.assertEqual(response.status, 200)
                with self.assertRaises(Exception):
                    response.read()
                connection.close()

    def test_download_kill_timeout_retains_output_and_cleans_process_group(self):
        with tempfile.TemporaryDirectory() as temporary:
            binary = Path(temporary) / "never-downloads"
            binary.write_text(
                f"#!{sys.executable}\n"
                "import time\n"
                "print('waiting without HTTP', flush=True)\n"
                "time.sleep(30)\n"
            )
            binary.chmod(0o755)
            server = mock.Mock(requests=[], lock=threading.Lock())

            result = kill_during_download(binary, "host", server, timeout=2)

            self.assertEqual(result.failure, "download_did_not_start")
            self.assertTrue(result.cleanup_confirmed)
            self.assertEqual(result.stdout, b"waiting without HTTP\n")
            self.assertEqual(result.stderr, b"")
            self.assertEqual(result.returncode, -9)

    def test_refusing_existing_output_directory_preserves_its_receipt(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve()
            codex = root / ".codex"
            evidence = codex / "evidence"
            existing = evidence / "component-fixture-existing"
            existing.mkdir(parents=True)
            original = {"schemaVersion": 1, "result": "staged", "keep": True}
            receipt_path = existing / "receipt.json"
            receipt_text = json.dumps(original, indent=2) + "\n"
            receipt_path.write_text(receipt_text)
            with (mock.patch.object(stage_component_fixture, "project_codex", return_value=codex),
                  mock.patch.object(Path, "cwd", return_value=codex),
                  mock.patch.object(stage_component_fixture.sys, "platform", "darwin"),
                  mock.patch.object(sys, "argv", ["stage_component_fixture.py", "--output", str(existing),
                                                  "--port", "55555", "--host-app", "/nonexistent"])):
                with self.assertRaises(FileExistsError):
                    stage_component_fixture.main()
            self.assertEqual(receipt_path.read_text(), receipt_text)

            # A failure inside a newly created output directory still records result="failed".
            fresh = evidence / "component-fixture-fresh"
            with (mock.patch.object(stage_component_fixture, "project_codex", return_value=codex),
                  mock.patch.object(Path, "cwd", return_value=codex),
                  mock.patch.object(stage_component_fixture.sys, "platform", "darwin"),
                  mock.patch.object(sys, "argv", ["stage_component_fixture.py", "--output", str(fresh),
                                                  "--port", "55555", "--host-app", str(root / "missing.app")])):
                with self.assertRaises(FileNotFoundError):
                    stage_component_fixture.main()
            recorded = json.loads((fresh / "receipt.json").read_text())
            self.assertEqual(recorded["result"], "failed")
            self.assertIn("FileNotFoundError", recorded["error"])


if __name__ == "__main__":
    unittest.main()
