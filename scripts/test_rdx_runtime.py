import os
from pathlib import Path
import stat
import sys
import tempfile
import unittest
from unittest.mock import patch

import rdx_runtime


def is_private(path):
    try:
        info = path.lstat()
    except FileNotFoundError:
        return False
    return stat.S_ISDIR(info.st_mode) and info.st_uid == os.geteuid() and stat.S_IMODE(info.st_mode) == 0o700


class RuntimeDirectoryTests(unittest.TestCase):
    def test_the_runtime_directory_is_in_a_folder_only_this_account_may_write_to(self):
        # Another account can make a directory of this account's name first in a folder every account may write
        # to, such as /tmp, and so lock it out of RDX. The scripts find RDX's sockets by the rule of
        # rdx_control::runtime_dir, whatever TMPDIR names.
        with tempfile.TemporaryDirectory() as elsewhere, patch.dict(os.environ, {'TMPDIR': elsewhere}):
            for channel in ('development', 'release'):
                directory = rdx_runtime.runtime_directory(channel)
                self.assertTrue(directory.is_absolute())
                self.assertFalse(directory.is_relative_to(elsewhere), directory)
                session = Path(f'/run/user/{os.geteuid()}')
                if sys.platform.startswith('linux') and not is_private(session):
                    # Linux without a session folder of its own keeps the shared /tmp, as rdx_control does.
                    self.assertEqual(directory, Path(f'/tmp/rdx-{os.geteuid()}-{channel}'))
                    continue
                parent = directory.parent.stat()
                self.assertTrue(stat.S_ISDIR(parent.st_mode))
                self.assertEqual(parent.st_uid, os.geteuid())
                self.assertEqual(parent.st_mode & 0o022, 0, f'others may write to {directory.parent}')
                self.assertEqual(directory.name, f'rdx-{channel}')


if __name__ == '__main__':
    unittest.main()
