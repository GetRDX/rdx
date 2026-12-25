#!/usr/bin/env python3
import json
from pathlib import Path
import secrets
import selectors
import subprocess
import tempfile
import unittest


SOURCE = Path(__file__).with_name('native') / 'clipboard_fixture.m'


class NativeFixture:
    def __init__(self, binary):
        self.process = subprocess.Popen([str(binary), '--unique'], stdin=subprocess.PIPE,
                                        stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        self.selector = selectors.DefaultSelector()
        self.selector.register(self.process.stdout, selectors.EVENT_READ)

    def command(self, **value):
        self.process.stdin.write((json.dumps(value) + '\n').encode())
        self.process.stdin.flush()
        return self.record()

    def record(self):
        if not self.selector.select(10):
            raise AssertionError('native fixture response timed out')
        line = self.process.stdout.readline()
        if not line:
            raise AssertionError('native fixture exited without a record')
        return json.loads(line)

    def close(self):
        if self.process.poll() is None:
            self.process.stdin.close()
            self.process.wait(timeout=10)
        else:
            self.process.stdin.close()
        self.process.stdout.close()
        self.process.stderr.close()
        self.selector.close()


class ReconciliationTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.directory = tempfile.TemporaryDirectory(prefix='rdx-clipboard-unique-', dir=Path.cwd() / 'evidence')
        cls.binary = Path(cls.directory.name) / 'clipboard_fixture'
        subprocess.run(['/usr/bin/xcrun', 'clang', '-fobjc-arc', '-framework', 'AppKit',
                        str(SOURCE), '-o', str(cls.binary)], check=True, capture_output=True, timeout=30)

    @classmethod
    def tearDownClass(cls):
        cls.directory.cleanup()

    def fixture(self):
        fixture = NativeFixture(self.binary)
        self.addCleanup(fixture.close)
        self.assertEqual(fixture.command(command='start', nonce=secrets.token_hex(32))['result'], 'captured')
        return fixture

    def test_changed_count_and_optional_marker_reconcile_then_restore(self):
        fixture = self.fixture()
        self.assertEqual(fixture.command(command='stage', payload='A')['result'], 'staged')
        self.assertEqual(fixture.command(command='defer_restore')['result'], 'restore_deferred')
        self.assertEqual(fixture.command(command='simulate', payload='A', marker=False)['result'], 'simulated')
        self.assertEqual(fixture.command(command='reconcile')['result'], 'synthetic_reconciled')
        self.assertEqual(fixture.command(command='check', payload='A')['result'], 'destination_observed')
        self.assertEqual(fixture.command(command='simulate', payload='B', marker=True)['result'], 'simulated')
        self.assertEqual(fixture.command(command='reconcile')['result'], 'synthetic_reconciled')
        self.assertEqual(fixture.command(command='check', payload='B')['result'], 'destination_observed')
        self.assertEqual(fixture.command(command='allow_restore')['result'], 'restore_allowed')
        self.assertEqual(fixture.command(command='restore')['result'], 'restored')
        self.assertEqual(fixture.record()['result'], 'restored')
        self.assertEqual(fixture.record()['result'], 'clean')
        self.assertEqual(fixture.process.wait(timeout=10), 0)

    def test_partial_transfer_reconciles_both_source_and_destination(self):
        source, destination = self.fixture(), self.fixture()
        for fixture, payload in ((source, 'A'), (destination, 'B')):
            self.assertEqual(fixture.command(command='stage', payload=payload)['result'], 'staged')
            self.assertEqual(fixture.command(command='defer_restore')['result'], 'restore_deferred')
        for fixture, marker in ((source, True), (destination, False)):
            self.assertEqual(fixture.command(command='simulate', payload='A', marker=marker)['result'], 'simulated')
            self.assertEqual(fixture.command(command='reconcile')['result'], 'synthetic_reconciled')
        self.assertEqual(destination.command(command='check', payload='A')['result'], 'destination_observed')
        for fixture in (source, destination):
            self.assertEqual(fixture.command(command='allow_restore')['result'], 'restore_allowed')
            self.assertEqual(fixture.command(command='restore')['result'], 'restored')
            self.assertEqual(fixture.record()['result'], 'restored')
            self.assertEqual(fixture.record()['result'], 'clean')
            self.assertEqual(fixture.process.wait(timeout=10), 0)

    def test_unrelated_content_refuses_restore(self):
        fixture = self.fixture()
        self.assertEqual(fixture.command(command='stage', payload='A')['result'], 'staged')
        self.assertEqual(fixture.command(command='defer_restore')['result'], 'restore_deferred')
        self.assertEqual(fixture.command(command='simulate', payload='unrelated', marker=False)['result'], 'simulated')
        self.assertEqual(fixture.command(command='reconcile')['result'], 'ownership_conflict')
        self.assertEqual(fixture.record()['result'], 'ownership_conflict_no_restore')
        self.assertEqual(fixture.record()['result'], 'incomplete')
        self.assertEqual(fixture.process.wait(timeout=10), 1)

    def test_wrong_marker_refuses_restore_even_with_exact_text(self):
        fixture = self.fixture()
        self.assertEqual(fixture.command(command='stage', payload='A')['result'], 'staged')
        self.assertEqual(fixture.command(command='defer_restore')['result'], 'restore_deferred')
        self.assertEqual(fixture.command(command='simulate', payload='A', marker='wrong')['result'], 'simulated')
        self.assertEqual(fixture.command(command='reconcile')['result'], 'ownership_conflict')
        self.assertEqual(fixture.record()['result'], 'ownership_conflict_no_restore')
        self.assertEqual(fixture.record()['result'], 'incomplete')
        self.assertEqual(fixture.process.wait(timeout=10), 1)

    def test_user_change_after_reconciliation_refuses_restore(self):
        fixture = self.fixture()
        self.assertEqual(fixture.command(command='stage', payload='A')['result'], 'staged')
        self.assertEqual(fixture.command(command='defer_restore')['result'], 'restore_deferred')
        self.assertEqual(fixture.command(command='simulate', payload='A', marker=False)['result'], 'simulated')
        self.assertEqual(fixture.command(command='reconcile')['result'], 'synthetic_reconciled')
        self.assertEqual(fixture.command(command='simulate', payload='unrelated', marker=False)['result'], 'simulated')
        self.assertEqual(fixture.command(command='allow_restore')['result'], 'restore_allowed')
        self.assertEqual(fixture.command(command='restore')['result'], 'ownership_conflict_no_restore')
        self.assertEqual(fixture.record()['result'], 'ownership_conflict_no_restore')
        self.assertEqual(fixture.record()['result'], 'incomplete')
        self.assertEqual(fixture.process.wait(timeout=10), 1)


if __name__ == '__main__':
    unittest.main()
