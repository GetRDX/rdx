#!/usr/bin/env python3
import sys
from pathlib import Path
import stat
import tempfile
import unittest
from zipfile import ZipFile


sys.path.insert(0, str(Path(__file__).resolve().parent))
import ci_preview as MODULE


class PreviewPackagingContracts(unittest.TestCase):
    def test_archive_allowlist_preserves_cli_mode(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            files = {}
            for name in MODULE.ARCHIVE_FILES:
                path = root / Path(name).name
                path.write_bytes(b"synthetic")
                files[name] = path
            files[MODULE.ARCHIVE_FILES[0]].chmod(0o755)
            archive = root / "preview.zip"
            MODULE.write_zip(archive, files)
            self.assertEqual(MODULE.safe_archive_members(archive), list(MODULE.ARCHIVE_FILES))
            with ZipFile(archive) as zip_file:
                mode = zip_file.getinfo(MODULE.ARCHIVE_FILES[0]).external_attr >> 16
                self.assertEqual(stat.S_IMODE(mode), 0o755)

    def test_archive_rejects_unexpected_recursive_input(self):
        with tempfile.TemporaryDirectory() as directory:
            archive = Path(directory) / "bad.zip"
            with ZipFile(archive, "w") as zip_file:
                for name in MODULE.ARCHIVE_FILES:
                    zip_file.writestr(name, b"synthetic")
                zip_file.writestr("rdx-preview/../../private", b"secret")
            with self.assertRaises(MODULE.PreviewError):
                MODULE.safe_archive_members(archive)

    def test_binary_marker_check_rejects_absolute_workspace_path(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            binary = root / "rdx"
            binary.write_bytes(b"safe\x00" + str(root).encode() + b"\x00")
            with self.assertRaises(MODULE.PreviewError):
                MODULE.binary_markers(binary, root)


    def test_binary_marker_check_rejects_split_token(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            binary = root / "rdx"
            binary.write_bytes(b"data\x00" + b"ghp_" + b"X" * 27)
            with self.assertRaisesRegex(MODULE.PreviewError, "credential"):
                MODULE.binary_markers(binary, root)


if __name__ == "__main__":
    unittest.main()
