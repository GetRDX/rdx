import contextlib
import io
import json
import os
import signal
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import gui_lock  # noqa: E402

SCRIPT = Path(__file__).resolve().parent / 'gui_lock.py'


def owner_line(directory):
    return (Path(directory) / 'owner').read_text().strip()


def plant(directory, key, acquired, expires):
    """A lock left by another holder, written the way the protocol says: mkdir, then the owner line."""
    Path(directory).mkdir(parents=True)
    (Path(directory) / 'owner').write_text(f'{key} {acquired} {expires}\n')


class Owner(unittest.TestCase):
    def test_parses_the_three_field_owner_line(self):
        self.assertEqual(gui_lock.parse_owner('bench-12-ab 1000 1600\n'), ('bench-12-ab', 1000, 1600))

    def test_anything_else_is_unknown(self):
        for line in (None, '', 'bench', 'bench 1000', 'bench 1000 soon', 'two words 1000 1600', 'bench 1.5 1600'):
            self.assertIsNone(gui_lock.parse_owner(line), line)

    def test_only_an_expiry_more_than_five_minutes_past_may_be_broken(self):
        self.assertFalse(gui_lock.is_breakable(('a', 0, 1000), now=1300))
        self.assertTrue(gui_lock.is_breakable(('a', 0, 1000), now=1301))
        self.assertFalse(gui_lock.is_breakable(('a', 0, 5000), now=1301))
        # A missing, empty, or malformed owner line is never grounds for a break.
        self.assertFalse(gui_lock.is_breakable(None, now=10**12))

    def test_holder_keys_are_single_tokens(self):
        self.assertTrue(gui_lock.holder_key('latency-bench').startswith('latency-bench-'))
        self.assertEqual(len(gui_lock.holder_key('x').split()), 1)
        with self.assertRaises(ValueError):
            gui_lock.Lock('viewer-gui', '/tmp/x.d', holder='two words')


class LocalLock(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.path = Path(self.directory.name) / 'locks' / 'viewer-gui.d'
        self.addCleanup(self.directory.cleanup)

    def lock(self, holder='bench-1-aa'):
        return gui_lock.Lock('viewer-gui', str(self.path), holder=holder)

    def test_acquire_writes_the_owner_line_and_release_removes_it(self):
        lock = self.lock()
        record = lock.acquire(600, poll_seconds=0.05)
        key, acquired, expires = gui_lock.parse_owner(owner_line(self.path))
        self.assertEqual((key, expires - acquired), ('bench-1-aa', 600))
        self.assertAlmostEqual(acquired, time.time(), delta=5)
        self.assertEqual(record['broken'], [])
        lock.release()
        self.assertFalse(self.path.exists())
        self.assertEqual(os.listdir(self.path.parent), [])

    def test_a_hold_longer_than_an_hour_is_refused(self):
        with self.assertRaises(ValueError):
            self.lock().acquire(3601)

    def test_renew_keeps_the_acquired_time_and_leaves_no_temporary_files(self):
        lock = self.lock()
        lock.acquire(60, poll_seconds=0.05)
        _, acquired, _ = gui_lock.parse_owner(owner_line(self.path))
        lock.renew(1200)
        key, renewed_acquired, expires = gui_lock.parse_owner(owner_line(self.path))
        self.assertEqual((key, renewed_acquired), ('bench-1-aa', acquired))
        self.assertAlmostEqual(expires, time.time() + 1200, delta=5)
        self.assertEqual(os.listdir(self.path), ['owner'])
        self.assertEqual(sorted(os.listdir(self.path.parent)), ['viewer-gui.d'])
        lock.release()

    def test_only_the_holder_releases_or_renews(self):
        plant(self.path, 'someone-else', int(time.time()), int(time.time()) + 600)
        intruder = self.lock()
        with self.assertRaises(gui_lock.LockError):
            intruder.release()
        with self.assertRaises(gui_lock.LockError):
            intruder.renew(60)
        self.assertEqual(gui_lock.parse_owner(owner_line(self.path))[0], 'someone-else')

    def test_an_unexpired_lock_is_never_broken(self):
        now = int(time.time())
        # Expired, but by less than five minutes: still not breakable.
        plant(self.path, 'someone-else', now - 1000, now - 200)
        with self.assertRaises(gui_lock.LockTimeout):
            self.lock().acquire(60, poll_seconds=0.05, max_wait=0.3, log=lambda line: None)
        self.assertEqual(owner_line(self.path), f'someone-else {now - 1000} {now - 200}')

    def test_a_lock_with_no_owner_line_is_never_broken(self):
        self.path.mkdir(parents=True)
        os.utime(self.path, (0, 0))
        with self.assertRaises(gui_lock.LockTimeout):
            self.lock().acquire(60, poll_seconds=0.05, max_wait=0.3, log=lambda line: None)
        self.assertTrue(self.path.is_dir())

    def test_a_lock_expired_more_than_five_minutes_ago_is_broken_and_reported(self):
        now = int(time.time())
        plant(self.path, 'crashed-agent', now - 4000, now - 400)
        lines = []
        record = self.lock().acquire(60, poll_seconds=0.05, log=lines.append)
        self.assertEqual(len(record['broken']), 1)
        broken = record['broken'][0]
        self.assertEqual((broken['lock'], broken['holder']), ('viewer-gui', 'crashed-agent'))
        self.assertGreaterEqual(broken['expired_s'], 400)
        self.assertEqual(gui_lock.parse_owner(owner_line(self.path))[0], 'bench-1-aa')
        self.assertTrue(any('broke' in line and 'crashed-agent' in line for line in lines), lines)

    def test_waiting_prints_the_holder(self):
        now = int(time.time())
        plant(self.path, 'other-agent', now, now + 600)
        lines = []
        with self.assertRaises(gui_lock.LockTimeout):
            self.lock().acquire(60, poll_seconds=0.05, max_wait=0.2, log=lines.append)
        self.assertTrue(lines and 'other-agent' in lines[0], lines)

    def test_a_failing_lock_command_never_counts_as_acquired(self):
        calls = []

        def broken_runner(arguments):
            calls.append(arguments)
            raise gui_lock.LockError('ssh failed (255)')

        lock = gui_lock.Lock('build-gui', 'rdx-build/locks/gui.d', holder='bench-1-aa', runner=broken_runner)
        with self.assertRaises(gui_lock.LockTimeout):
            lock.acquire(60, poll_seconds=0.05, max_wait=0.2, log=lambda line: None)
        self.assertFalse(lock.held)
        self.assertGreaterEqual(len(calls), 2)


class Renewal(unittest.TestCase):
    def test_a_hold_longer_than_its_expiry_is_renewed_so_no_waiter_may_break_it(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / 'viewer-gui.d'
            lock = gui_lock.Lock('viewer-gui', str(path), holder='bench-4-dd')
            gui_lock.acquire_all([lock], 2, log=lambda line: None)
            first_expiry = gui_lock.parse_owner(owner_line(path))[2]
            with gui_lock.Renewer([lock], 2, margin=1, interval=0.1):
                time.sleep(3.5)
                renewed = gui_lock.parse_owner(owner_line(path))
            self.assertEqual(renewed[0], 'bench-4-dd')
            self.assertGreater(renewed[2], first_expiry + 1)
            self.assertGreaterEqual(renewed[2], int(time.time()))
            gui_lock.release_all([lock])

    def test_default_interval_scales_below_half_hold_for_short_holds(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / 'viewer-gui.d'
            lock = gui_lock.Lock('viewer-gui', str(path), holder='bench-short-aa')
            gui_lock.acquire_all([lock], 2, log=lambda line: None)
            first_expiry = gui_lock.parse_owner(owner_line(path))[2]
            renewer = gui_lock.Renewer([lock], 2)
            self.assertLess(renewer.interval, 1.0)
            with renewer:
                time.sleep(2.2)
                renewed = gui_lock.parse_owner(owner_line(path))
            self.assertEqual(renewed[0], 'bench-short-aa')
            self.assertGreater(renewed[2], first_expiry)
            gui_lock.release_all([lock])

    def test_renewal_failure_is_logged_and_surfaced_on_exit(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / 'viewer-gui.d'
            lock = gui_lock.Lock('viewer-gui', str(path), holder='bench-lost-aa')
            gui_lock.acquire_all([lock], 2, log=lambda line: None)
            logged = []
            with self.assertRaises(gui_lock.LockError):
                with gui_lock.Renewer([lock], 2, margin=2, interval=0.1, log=logged.append) as renewer:
                    # Simulate another holder taking over the lock directory.
                    (path / 'owner').write_text(f'new-holder {int(time.time())} {int(time.time()) + 600}\n')
                    self.assertTrue(renewer.failed.wait(3.0))
            self.assertTrue(any('Could not renew' in line for line in logged), logged)
            self.assertEqual(gui_lock.parse_owner(owner_line(path))[0], 'new-holder')

    def test_atomic_release_and_break_never_delete_a_live_reacquired_or_renewed_lock(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / 'viewer-gui.d'
            now = int(time.time())
            # A break using a stale owner line must not disturb a lock that renewed concurrently.
            plant(path, 'holder-a', now - 4000, now - 400)
            stale_line = owner_line(path)
            holder_a = gui_lock.Lock('viewer-gui', str(path), holder='holder-a')
            holder_a.held = True
            holder_a.renew(600)
            break_out = gui_lock._lines(holder_a.runner(['break', str(path), stale_line]))
            self.assertIn('changed', break_out)
            self.assertEqual(gui_lock.parse_owner(owner_line(path))[0], 'holder-a')
            holder_a.release()
            self.assertFalse(path.exists())
            self.assertEqual(os.listdir(directory), [])

            # Racing expired-holder release against a waiter breaking + acquiring must never delete the waiter's lock.
            for index in range(15):
                plant(path, f'old-{index}', now - 4000, now - 400)
                old_lock = gui_lock.Lock('viewer-gui', str(path), holder=f'old-{index}')
                old_lock.held = True
                new_lock = gui_lock.Lock('viewer-gui', str(path), holder=f'new-{index}')
                barrier = threading.Barrier(2)

                def old_release():
                    barrier.wait()
                    try:
                        old_lock.release()
                    except gui_lock.LockError:
                        pass

                def new_take():
                    barrier.wait()
                    new_lock.acquire(600, poll_seconds=0.02, max_wait=5, log=lambda _: None)

                t1 = threading.Thread(target=old_release)
                t2 = threading.Thread(target=new_take)
                t1.start()
                t2.start()
                t1.join(timeout=10)
                t2.join(timeout=10)
                self.assertTrue(new_lock.held)
                self.assertTrue(path.is_dir(), f'iteration {index}: new lock directory was deleted')
                self.assertEqual(gui_lock.parse_owner(owner_line(path))[0], f'new-{index}')
                new_lock.release()
                self.assertEqual(os.listdir(directory), [])


class RelativePaths(unittest.TestCase):
    def test_the_build_mac_script_resolves_paths_under_home(self):
        # The same script runs over SSH for the build Mac; a relative path lands under that account's home.
        with tempfile.TemporaryDirectory() as home:
            runner = gui_lock.shell_runner(env={**os.environ, 'HOME': home})
            lock = gui_lock.Lock('build-gui', 'rdx-build/locks/gui.d', holder='bench-2-bb', runner=runner)
            lock.acquire(60, poll_seconds=0.05)
            self.assertEqual(gui_lock.parse_owner(owner_line(Path(home) / 'rdx-build/locks/gui.d'))[0], 'bench-2-bb')
            lock.release()
            self.assertFalse((Path(home) / 'rdx-build/locks/gui.d').exists())

    def test_ssh_commands_quote_every_argument(self):
        command = gui_lock.ssh_command('build', ['acquire', 'rdx-build/locks/gui.d', 'k', '60'])
        self.assertEqual(command[:3], ['ssh', '-o', 'BatchMode=yes'])
        self.assertIn('build', command)
        self.assertTrue(command[-1].startswith('/bin/sh -s -- acquire '))


class AllOrNone(unittest.TestCase):
    def test_does_not_hold_one_lock_while_waiting_for_another(self):
        with tempfile.TemporaryDirectory() as directory:
            first, second = Path(directory) / 'a.d', Path(directory) / 'b.d'
            now = int(time.time())
            plant(second, 'other-agent', now, now + 600)
            locks = [gui_lock.Lock('viewer-gui', str(first), holder='bench-3-cc'),
                     gui_lock.Lock('build-gui', str(second), holder='bench-3-cc')]
            with self.assertRaises(gui_lock.LockTimeout):
                gui_lock.acquire_all(locks, 60, poll_seconds=0.05, max_wait=0.3, log=lambda line: None)
            self.assertFalse(first.exists())
            self.assertFalse(any(lock.held for lock in locks))
            (second / 'owner').unlink()
            second.rmdir()
            record = gui_lock.acquire_all(locks, 60, poll_seconds=0.05)
            self.assertTrue(first.is_dir() and second.is_dir())
            self.assertEqual(record['broken'], [])
            gui_lock.release_all(locks)
            self.assertFalse(first.exists() or second.exists())


class TwoProcesses(unittest.TestCase):
    def cli(self, *arguments, **kwargs):
        return subprocess.Popen([sys.executable, str(SCRIPT), *arguments], stdout=subprocess.PIPE,
                                stderr=subprocess.PIPE, text=True, **kwargs)

    def test_a_second_process_waits_for_the_first_to_release(self):
        with tempfile.TemporaryDirectory() as directory:
            path, finished = Path(directory) / 'viewer-gui.d', Path(directory) / 'finished'
            holder = self.cli('run', 'viewer-gui', '--local-dir', directory, '--holder', 'first-proc', '--seconds', '60',
                              '--', sys.executable, '-c', f'import time; time.sleep(2); open({str(finished)!r}, "w")')
            deadline = time.monotonic() + 10
            while not (path / 'owner').exists() and time.monotonic() < deadline:
                time.sleep(0.05)
            self.assertEqual(gui_lock.parse_owner(owner_line(path))[0], 'first-proc')
            lines = []
            lock = gui_lock.Lock('viewer-gui', str(path), holder='second-proc')
            lock.acquire(60, poll_seconds=0.1, log=lines.append)
            self.assertTrue(finished.exists(), 'the second process acquired while the first still ran its command')
            holder.communicate(timeout=30)
            self.assertEqual(holder.returncode, 0)
            self.assertTrue(any('first-proc' in line for line in lines), lines)
            self.assertEqual(gui_lock.parse_owner(owner_line(path))[0], 'second-proc')
            lock.release()

    def test_the_cli_reports_an_expiry_break_and_never_breaks_a_live_lock(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / 'viewer-gui.d'
            now = int(time.time())
            plant(path, 'crashed-agent', now - 4000, now - 301 - 60)
            acquired = self.cli('acquire', 'viewer-gui', '--local-dir', directory, '--holder', 'cli-proc', '--seconds', '120')
            out, err = acquired.communicate(timeout=30)
            self.assertEqual(acquired.returncode, 0, err)
            record = json.loads(out)
            self.assertEqual([entry['holder'] for entry in record['broken']], ['crashed-agent'])
            self.assertIn('crashed-agent', err)
            # The live lock the first CLI now holds survives another process's attempt.
            waiting = self.cli('acquire', 'viewer-gui', '--local-dir', directory, '--holder', 'late-proc', '--seconds', '60')
            time.sleep(1.5)
            self.assertIsNone(waiting.poll())
            waiting.terminate()
            waiting.communicate(timeout=10)
            self.assertEqual(gui_lock.parse_owner(owner_line(path))[0], 'cli-proc')
            released = self.cli('release', 'viewer-gui', '--local-dir', directory, '--holder', 'cli-proc')
            self.assertEqual(released.wait(timeout=30), 0)
            self.assertFalse(path.exists())

    def test_sigterm_in_run_mode_terminates_child_and_releases_lock(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / 'viewer-gui.d'
            pid_file = Path(directory) / 'child.pid'
            child_script = (
                f'import os, time; open({str(pid_file)!r}, "w").write(str(os.getpid())); time.sleep(60)'
            )
            runner = self.cli('run', 'viewer-gui', '--local-dir', directory, '--holder', 'sigterm-proc',
                              '--seconds', '60', '--', sys.executable, '-c', child_script)
            deadline = time.monotonic() + 10
            while not (pid_file.exists() and (path / 'owner').exists()) and time.monotonic() < deadline:
                time.sleep(0.05)
            self.assertTrue(pid_file.exists() and (path / 'owner').exists())
            child_pid = int(pid_file.read_text().strip())
            runner.send_signal(signal.SIGTERM)
            _, err = runner.communicate(timeout=15)
            self.assertEqual(runner.returncode, 128 + signal.SIGTERM, err)
            self.assertFalse(path.exists(), 'lock directory was leaked after SIGTERM')
            with self.assertRaises(ProcessLookupError):
                os.kill(child_pid, 0)

    def test_run_mode_terminates_child_and_fails_when_renewal_loses_lock(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / 'viewer-gui.d'
            pid_file = Path(directory) / 'child.pid'
            child_script = (
                f'import os, time; open({str(pid_file)!r}, "w").write(str(os.getpid())); time.sleep(60)'
            )
            runner = self.cli('run', 'viewer-gui', '--local-dir', directory, '--holder', 'lost-run',
                              '--seconds', '2', '--', sys.executable, '-c', child_script)
            deadline = time.monotonic() + 10
            while not (pid_file.exists() and (path / 'owner').exists()) and time.monotonic() < deadline:
                time.sleep(0.05)
            self.assertTrue(pid_file.exists() and (path / 'owner').exists())
            child_pid = int(pid_file.read_text().strip())
            (path / 'owner').write_text(f'other-holder {int(time.time())} {int(time.time()) + 600}\n')
            _, err = runner.communicate(timeout=15)
            self.assertEqual(runner.returncode, 1, err)
            self.assertIn('Could not renew', err)
            self.assertEqual(gui_lock.parse_owner(owner_line(path))[0], 'other-holder')
            with self.assertRaises(ProcessLookupError):
                os.kill(child_pid, 0)


class Status(unittest.TestCase):
    def test_status_prints_each_lock(self):
        with tempfile.TemporaryDirectory() as directory:
            now = int(time.time())
            plant(Path(directory) / 'viewer-gui.d', 'other-agent', now, now + 600)
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                code = gui_lock.main(['status', 'viewer-gui', '--local-dir', directory])
            self.assertEqual(code, 0)
            self.assertIn('viewer-gui', out.getvalue())
            self.assertIn('other-agent', out.getvalue())


class PcLock(unittest.TestCase):
    def test_the_pc_lock_lives_on_this_mac_beside_the_viewer_lock_and_excludes_a_second_holder(self):
        with tempfile.TemporaryDirectory() as directory:
            pc, viewer = gui_lock.make_locks(('pc-gui', 'viewer-gui'), holder='bench-pc-aa', local_dir=directory)
            self.assertEqual(Path(pc.directory), Path(directory) / 'pc-gui.d')
            self.assertNotEqual(pc.directory, viewer.directory)
            pc.acquire(60, poll_seconds=0.05)
            other = gui_lock.make_locks(('pc-gui',), holder='bench-pc-bb', local_dir=directory)[0]
            with self.assertRaises(gui_lock.LockTimeout):
                other.acquire(60, poll_seconds=0.05, max_wait=0.1, log=lambda line: None)
            pc.release()
            self.assertFalse((Path(directory) / 'pc-gui.d').exists())


if __name__ == '__main__':
    unittest.main()
