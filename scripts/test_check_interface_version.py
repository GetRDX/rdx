"""scripts/check_interface_version.py: the GPUI interface ships inside the RDX app's tree, so its workspace version and
the versions its lock holds for its own crates must equal the root workspace's, or the gate fails."""

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / 'check_interface_version.py'


def write_tree(root, root_version='1.2.3-rc.4', interface_version='1.2.3-rc.4', lock_version='1.2.3-rc.4'):
    (root / 'apps' / 'interface').mkdir(parents=True)
    (root / 'Cargo.toml').write_text(f'[workspace.package]\nversion = "{root_version}"\n')
    (root / 'apps' / 'interface' / 'Cargo.toml').write_text(f'[workspace.package]\nversion = "{interface_version}"\n')
    (root / 'apps' / 'interface' / 'Cargo.lock').write_text(
        'version = 4\n\n'
        '[[package]]\nname = "gpui-pre"\nversion = "0.3.11"\n\n'
        f'[[package]]\nname = "rdx-interface"\nversion = "{lock_version}"\n\n'
        f'[[package]]\nname = "rdx-interface-signals"\nversion = "{lock_version}"\n')


def run_check(root):
    return subprocess.run([sys.executable, str(SCRIPT), '--root', str(root)], capture_output=True, text=True)


class InterfaceVersionTest(unittest.TestCase):
    def check(self, **versions):
        with tempfile.TemporaryDirectory() as directory:
            write_tree(Path(directory), **versions)
            return run_check(Path(directory))

    def test_equal_versions_pass(self):
        result = self.check()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_a_workspace_version_that_differs_fails_naming_both(self):
        result = self.check(interface_version='0.0.0', lock_version='0.0.0')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('0.0.0', result.stderr)
        self.assertIn('1.2.3-rc.4', result.stderr)

    def test_a_stale_lock_fails_even_when_the_manifest_matches(self):
        result = self.check(lock_version='1.2.3-rc.3')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('1.2.3-rc.3', result.stderr)
        self.assertIn('1.2.3-rc.4', result.stderr)


if __name__ == '__main__':
    unittest.main()
