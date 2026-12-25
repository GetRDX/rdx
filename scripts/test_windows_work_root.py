"""The decision whether the Windows work root is private to its owner, SYSTEM and Administrators (scripts/windows_work_root.py).

The fixtures have the shape of the real `icacls` and `dir /q` output of a drive-root folder; the accounts in them
are made up."""

from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))

import windows_work_root as work_root  # noqa: E402

ROOT = 'D:\\rdx-work'
ACCOUNT = 'WORKPC\\builder'
SID = 'S-1-5-21-1111111111-2222222222-3333333333-1001'
# What `whoami /user /fo csv /nh` prints: the account as the machine names it, and its SID.
WHOAMI = f'"workpc\\builder","{SID}"'

# A folder made under the drive root: everything it grants is inherited from the drive.
INHERITING = r'''D:\rdx-work BUILTIN\Administrators:(I)(F)
            BUILTIN\Administrators:(I)(OI)(CI)(IO)(F)
            NT AUTHORITY\SYSTEM:(I)(F)
            NT AUTHORITY\SYSTEM:(I)(OI)(CI)(IO)(F)
            NT AUTHORITY\Authenticated Users:(I)(M)
            NT AUTHORITY\Authenticated Users:(I)(OI)(CI)(IO)(M)
            BUILTIN\Users:(I)(RX)
            BUILTIN\Users:(I)(OI)(CI)(IO)(GR,GE)

Successfully processed 1 files; Failed processing 0 files
'''
PRIVATE = r'''D:\rdx-work NT AUTHORITY\SYSTEM:(OI)(CI)(F)
            BUILTIN\Administrators:(OI)(CI)(F)
            WORKPC\builder:(OI)(CI)(F)

Successfully processed 1 files; Failed processing 0 files
'''
PROTECTED_BUT_SHARED = PRIVATE.replace('\n\nSuccessfully', '\n            BUILTIN\\Users:(OI)(CI)(RX)\n\nSuccessfully')


class AclStateTests(unittest.TestCase):
    def state(self, text, account=ACCOUNT):
        return work_root.acl_state(work_root.parse_acl(text, ROOT), account)

    def test_a_folder_that_only_inherits_the_drives_grants_is_not_yet_private(self):
        self.assertEqual(self.state(INHERITING), work_root.INHERITING)

    def test_a_protected_folder_granting_only_the_account_system_and_administrators_is_private(self):
        self.assertEqual(self.state(PRIVATE), work_root.PRIVATE)
        self.assertEqual(self.state(PRIVATE, account='workpc\\BUILDER'), work_root.PRIVATE)

    def test_a_protected_folder_that_grants_anyone_else_is_shared(self):
        self.assertEqual(self.state(PROTECTED_BUT_SHARED), work_root.SHARED)
        # The same name in another domain is another account.
        self.assertEqual(self.state(PRIVATE, account='OTHERPC\\builder'), work_root.SHARED)

    def test_an_entry_that_only_denies_someone_grants_nothing(self):
        denied = PRIVATE.replace('\n\nSuccessfully', '\n            BUILTIN\\Guests:(DENY)(W)\n\nSuccessfully')
        self.assertEqual(self.state(denied), work_root.PRIVATE)

    def test_output_with_no_entry_at_all_is_not_taken_for_private(self):
        self.assertEqual(self.state('Access is denied.\n'), work_root.UNREADABLE)


class WhoamiTests(unittest.TestCase):
    def test_the_account_and_its_sid_are_read_from_whoami(self):
        self.assertEqual(work_root.parse_whoami([WHOAMI + '\r']), ('workpc\\builder', SID))

    def test_anything_else_is_not_an_account(self):
        self.assertIsNone(work_root.parse_whoami(['ERROR: Access is denied.']))


class OwnerTests(unittest.TestCase):
    def test_the_owner_is_the_sid_the_command_prints_whatever_the_length_of_its_name(self):
        self.assertEqual(work_root.parse_owner(['S-1-5-32-544\r']), 'S-1-5-32-544')
        self.assertIsNone(work_root.parse_owner(['Get-Acl : Access is denied.']))

    def test_only_the_account_administrators_and_system_may_own_it(self):
        self.assertTrue(all(work_root.owner_is_trusted(owner, SID) for owner in ('S-1-5-32-544', 'S-1-5-18', SID)))
        self.assertFalse(work_root.owner_is_trusted('S-1-5-21-9-9-9-1002', SID))
        self.assertFalse(work_root.owner_is_trusted(None, SID))

    def test_an_account_with_a_long_domain_and_name_is_read_whole(self):
        # `dir /q` cuts the owner column at 23 characters; nothing here goes through it.
        long_name = 'a-long-domain-name\\a.long.user.name.that.dir.would.cut'
        who = work_root.parse_whoami(['"' + long_name.lower() + '","' + SID + '"'])
        self.assertEqual(who, (long_name.lower(), SID))
        acl = PRIVATE.replace('WORKPC\\builder', long_name)
        self.assertEqual(work_root.acl_state(work_root.parse_acl(acl, ROOT), who[0]), work_root.PRIVATE)


class FakeMachine:
    """The commands secure_root sends, answered like a Windows machine whose root starts as `acl` and `owner`."""

    def __init__(self, acl, owner='S-1-5-32-544', apply_leaves=None, *,
                 well_known=None, reparse_point=False):
        self.acl, self.owner, self.apply_leaves, self.lines = acl, owner, apply_leaves, []
        self.well_known = well_known
        self.reparse_point = reparse_point

    def __call__(self, line):
        self.lines.append(line)
        if line.startswith('whoami'):
            return 0, [WHOAMI]
        if line.startswith('icacls') and '/grant' in line:
            self.acl = self.apply_leaves or PRIVATE
            return 0, []
        if line.startswith('icacls'):
            return 0, self.acl.splitlines()
        if 'GetOwner' in line:
            if self.reparse_point:
                return 2, []
            out = [self.owner]
            if self.well_known is not None and 'Translate(' in line:
                out.extend(f'{sid}={name}' for sid, name in self.well_known.items())
            return 0, out
        return 0, []

    def applied(self):
        return [line for line in self.lines if '/grant' in line]


class PathOwnerTests(unittest.TestCase):
    def test_a_file_is_trusted_by_its_owner_only(self):
        for owner, trusted in (('S-1-5-18', True), ('S-1-5-32-544', True), (SID, True), ('S-1-5-21-9-9-9-1002', False)):
            with self.subTest(owner=owner):
                self.assertEqual(work_root.path_owner_is_trusted(FakeMachine(PRIVATE, owner=owner), ROOT + '\\x.exe'),
                                 trusted)

    def test_a_file_whose_owner_cannot_be_read_is_not_trusted(self):
        self.assertFalse(work_root.path_owner_is_trusted(lambda line: (1, []), ROOT + '\\x.exe'))


class SecureRootTests(unittest.TestCase):
    def test_a_root_that_still_inherits_is_made_private_and_read_back(self):
        machine = FakeMachine(INHERITING)
        self.assertTrue(work_root.secure_root(machine, ROOT))
        self.assertIn('GetOwner', ' '.join(machine.lines))
        (applied,) = machine.applied()
        # The grants come before the inheritance goes, and the SYSTEM and Administrators are named by SID.
        self.assertLess(applied.index('/grant:r'), applied.index('/inheritance:r'))
        # The account is named by its SID too: %USERDOMAIN% is not always the domain its own name resolves in.
        for sid in ('*S-1-5-18', '*S-1-5-32-544', '*' + SID):
            self.assertIn(sid, applied)

    def test_a_root_that_is_already_private_is_left_alone(self):
        machine = FakeMachine(PRIVATE)
        self.assertFalse(work_root.secure_root(machine, ROOT))
        self.assertEqual(machine.applied(), [])

    def test_a_root_that_was_protected_and_then_widened_is_refused_not_repaired(self):
        machine = FakeMachine(PROTECTED_BUT_SHARED)
        with self.assertRaisesRegex(work_root.RootRefused, r'grants more than its owner, SYSTEM and Administrators') as stop:
            work_root.secure_root(machine, ROOT)
        self.assertEqual(machine.applied(), [])
        self.assertIn('icacls', str(stop.exception))

    def test_a_root_that_stays_open_after_the_change_is_refused(self):
        machine = FakeMachine(INHERITING, apply_leaves=PROTECTED_BUT_SHARED)
        with self.assertRaises(work_root.RootRefused):
            work_root.secure_root(machine, ROOT)

    def test_a_root_owned_by_someone_else_is_refused_before_anything_is_changed(self):
        machine = FakeMachine(INHERITING, owner='S-1-5-21-9-9-9-1002')
        with self.assertRaisesRegex(work_root.RootRefused, r'/setowner'):
            work_root.secure_root(machine, ROOT)
        self.assertEqual(machine.applied(), [])

    def test_the_refusal_names_neither_an_account_nor_a_machine(self):
        machine = FakeMachine(PROTECTED_BUT_SHARED, owner='S-1-5-21-9-9-9-1002')
        for refusal in (FakeMachine(PROTECTED_BUT_SHARED), machine):
            with self.assertRaises(work_root.RootRefused) as stop:
                work_root.secure_root(refusal, ROOT)
            self.assertNotIn('WORKPC', str(stop.exception))
            self.assertNotIn('builder', str(stop.exception))

    def test_non_english_locale_principals_and_raw_sids_are_recognized_without_english_names(self):
        german_private = (
            'D:\\rdx-work NT-AUTORITÄT\\SYSTEM:(OI)(CI)(F)\n'
            '            VORDEFINIERT\\Administratoren:(OI)(CI)(F)\n'
            '            WORKPC\\builder:(OI)(CI)(F)\n'
            '            Verbindliche Beschriftung\\Hohe verbindliche Ebene:(NW)\n'
        )
        well_known = {
            'S-1-5-18': 'NT-AUTORITÄT\\SYSTEM',
            'S-1-5-32-544': 'VORDEFINIERT\\Administratoren',
            'S-1-16-8192': 'Verbindliche Beschriftung\\Mittlere verbindliche Ebene',
        }
        machine = FakeMachine(german_private, well_known=well_known)
        self.assertFalse(work_root.secure_root(machine, ROOT))
        self.assertEqual(machine.applied(), [])
        # Adding a non-trusted localized group is still refused as shared.
        german_shared = german_private + '            VORDEFINIERT\\Benutzer:(OI)(CI)(RX)\n'
        with self.assertRaisesRegex(work_root.RootRefused, 'grants more'):
            work_root.secure_root(FakeMachine(german_shared, well_known=well_known), ROOT)
        # Raw SID entries are accepted directly too.
        sid_acl = (
            f'D:\\rdx-work *S-1-5-18:(OI)(CI)(F)\n'
            f'            *S-1-5-32-544:(OI)(CI)(F)\n'
            f'            *{SID}:(OI)(CI)(F)\n'
            f'            S-1-16-12288:(NW)\n'
        )
        self.assertEqual(work_root.acl_state(work_root.parse_acl(sid_acl, ROOT), ACCOUNT, sid=SID), work_root.PRIVATE)

    def test_icacls_uses_junction_safe_L_flag_and_reparse_points_are_refused(self):
        machine = FakeMachine(INHERITING)
        self.assertTrue(work_root.secure_root(machine, ROOT))
        icacls_lines = [line for line in machine.lines if line.startswith('icacls ')]
        self.assertTrue(icacls_lines)
        for line in icacls_lines:
            self.assertIn(' /L', line, line)
        # Fix instructions use locale-independent SID *S-1-5-32-544 and /L.
        self.assertIn('*S-1-5-32-544', work_root.fix_for_owner(ROOT))
        self.assertIn(' /L ', work_root.fix_for_owner(ROOT))
        self.assertIn(' /L ', work_root.fix_for_sharing(ROOT))
        # A junction/reparse point is refused before reading or changing ACLs.
        junction = FakeMachine(INHERITING, reparse_point=True)
        with self.assertRaisesRegex(work_root.RootRefused, 'reparse point|junction'):
            work_root.secure_root(junction, ROOT)
        self.assertEqual(junction.applied(), [])
        self.assertFalse(work_root.path_owner_is_trusted(FakeMachine(PRIVATE, reparse_point=True), ROOT + '\\x.exe'))

    def test_cmd_and_powershell_quoting_escapes_single_quotes_and_rejects_injection(self):
        quoted_path = "D:\\O'Brien\\rdx-work"
        owner_cmd = work_root.read_owner_line(quoted_path)
        self.assertIn("'D:\\O''Brien\\rdx-work'", owner_cmd)
        self.assertIn('ReparsePoint', owner_cmd)
        identity_cmd = work_root.read_root_identity_line(quoted_path)
        self.assertIn("$ErrorActionPreference = 'Stop'", identity_cmd)
        self.assertTrue(identity_cmd.endswith('exit 0"'), identity_cmd)
        for dangerous in (
            'D:\\rdx" & calc & "',
            'D:\\%COMSPEC%\\work',
            'D:\\!VAR!\\work',
            'D:\\work\ncalc',
            'D:\\work|calc',
            'D:\\work*\\a',
        ):
            with self.subTest(dangerous=dangerous):
                with self.assertRaises(ValueError):
                    work_root.read_acl_line(dangerous)
                with self.assertRaises(ValueError):
                    work_root.read_owner_line(dangerous)
                called = []
                with self.assertRaises(work_root.RootRefused):
                    work_root.secure_root(lambda line: (called.append(line) or (0, [])), dangerous)
                self.assertEqual(called, [])
                self.assertFalse(work_root.path_owner_is_trusted(lambda line: (called.append(line) or (0, [])), dangerous))
                self.assertEqual(called, [])


if __name__ == '__main__':
    unittest.main()
