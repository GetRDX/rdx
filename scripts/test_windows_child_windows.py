"""Every child process RDX starts on Windows is started without a console window.

A console program started by a process that has no console of its own (the RDX app, the sign-in startup owner) gets
a new console window, which shows over the desktop and takes the keyboard focus for as long as the child runs. The
retired Electron viewer asked its local Tailscale that way at every join and every few seconds of a session (issue
207). `rdx_windows_lifetime::windowless_command` is the one way production code makes such a child: this reads every
module a Windows build of a workspace crate compiles, outside its tests, and names every `Command::new` that is not
the helper's own.

The module tree is walked from each crate's roots. A `cfg` that cannot hold on Windows outside tests leaves out what it
covers (a module, an item, a block or a statement); one that may hold, such as a feature, keeps it, so the walk reads
more than a build compiles and never less. A module whose file cannot be found stops the check.
"""

import bisect
import re
import tempfile
import tomllib
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
HELPER = ROOT / 'crates/rdx-windows-lifetime/src/windowless.rs'
WINDOWS_JOB = ROOT / 'crates/rdx-windows-lifetime/src/windows_job.rs'
# Files a Windows build reaches only through `#[path]` or `include!`, which the walk must therefore follow.
REACHED = [ROOT / 'crates/rdx-ops/src/owner_client_windows.rs', ROOT / 'crates/rdx/src/join_terminal_windows.rs',
           ROOT / 'crates/rdx-session/src/lan/store/inbound_execute.rs']
TEST_ATTRIBUTES = {'test', 'tokio::test', 'bench'}
RAW_STRING = re.compile(r'b?r(#*)"')
# What starts an item, which ends at its block or its `;`, never at a comma (one may stand between `<` and `>`).
ITEM_WORDS = {'fn', 'impl', 'struct', 'enum', 'mod', 'trait', 'use', 'static', 'const', 'type', 'union',
              'macro_rules', 'extern', 'unsafe', 'async', 'pub', 'let'}


def is_word(char):
    return char.isalnum() or char == '_'


def blanked(text):
    """`text` with the insides of comments and string and character literals turned to spaces (line breaks kept),
    so that a brace, a bracket or a `Command::new` found in what is left is code. Offsets are unchanged."""
    out = list(text)
    i, n = 0, len(text)

    def blank(start, end):
        for k in range(start, end):
            if out[k] != '\n':
                out[k] = ' '

    while i < n:
        c = text[i]
        if text.startswith('//', i):
            end = text.find('\n', i)
            end = n if end < 0 else end
            blank(i, end)
            i = end
        elif text.startswith('/*', i):
            depth, j = 1, i + 2
            while j < n and depth:
                if text.startswith('/*', j):
                    depth, j = depth + 1, j + 2
                elif text.startswith('*/', j):
                    depth, j = depth - 1, j + 2
                else:
                    j += 1
            blank(i, j)
            i = j
        elif c in 'br' and (i == 0 or not is_word(text[i - 1])) and RAW_STRING.match(text, i):
            raw = RAW_STRING.match(text, i)
            hashes = raw.group(1)
            end = text.find('"' + hashes, raw.end())
            end = n if end < 0 else end
            blank(raw.end(), end)
            i = end + 1 + len(hashes)
        elif c == '"':
            j = i + 1
            while j < n and text[j] != '"':
                j += 2 if text[j] == '\\' else 1
            blank(i + 1, j)
            i = j + 1
        elif c == "'":
            if i + 1 < n and text[i + 1] == '\\':
                end = text.find("'", i + 3)
                blank(i + 1, end)
                i = end + 1
            elif i + 2 < n and text[i + 2] == "'":
                blank(i + 1, i + 2)
                i += 3
            else:
                i += 1
        else:
            i += 1
    return ''.join(out)


class Cfg:
    """A `cfg` predicate read as it holds on Windows outside tests: True, False, or None where it may go either way."""

    TOKEN = re.compile(r'\s*(?:([A-Za-z_][A-Za-z0-9_:]*)|("(?:[^"\\]|\\.)*")|(.))')

    def __init__(self, text):
        self.tokens = [match.group(match.lastindex) for match in self.TOKEN.finditer(text) if match.lastindex]
        self.at = 0

    def next(self):
        token = self.tokens[self.at]
        self.at += 1
        return token

    def predicate(self):
        name = self.next()
        if name in ('all', 'any', 'not'):
            assert self.next() == '('
            values = []
            while self.tokens[self.at] != ')':
                values.append(self.predicate())
                if self.tokens[self.at] == ',':
                    self.at += 1
            self.at += 1
            return self.combine(name, values)
        if self.at < len(self.tokens) and self.tokens[self.at] == '=':
            self.at += 1
            return self.value(name, self.next().strip('"'))
        return {'windows': True, 'unix': False, 'test': False, 'doc': False, 'miri': False}.get(name)

    @staticmethod
    def value(name, value):
        if name == 'target_os':
            return value == 'windows'
        if name == 'target_family':
            return value == 'windows'
        return None

    @staticmethod
    def combine(name, values):
        if name == 'not':
            return None if values[0] is None else not values[0]
        if name == 'all':
            return False if False in values else (None if None in values else True)
        return True if True in values else (None if None in values else False)


class Source:
    """One Rust file: its text, the same text with literals and comments blanked, and the spans a Windows build outside
    tests leaves out."""

    def __init__(self, path):
        self.path = path
        self.text = path.read_text(encoding='utf-8')
        self.code = blanked(self.text)
        self.closing = self.pairs()
        self.dropped = []
        self.find_dropped()
        self.lines = [index for index, char in enumerate(self.text) if char == '\n']

    def pairs(self):
        closing, stack = {}, []
        for index, char in enumerate(self.code):
            if char in '([{':
                stack.append(index)
            elif char in ')]}' and stack:
                closing[stack.pop()] = index
        return closing

    def line(self, offset):
        return bisect.bisect_left(self.lines, offset) + 1

    def is_kept(self, offset):
        return not any(start <= offset < end for start, end in self.dropped)

    def attributes(self, start):
        """The attributes of the group that begins at `start`, each as (inner text, is_inner), and where the group
        ends."""
        found, at = [], start
        while True:
            match = re.compile(r'\s*#(!?)\[').match(self.code, at)
            if not match:
                return found, at
            opened = match.end() - 1
            end = self.closing.get(opened)
            if end is None:
                return found, at
            found.append((self.text[opened + 1:end].strip(), match.group(1) == '!'))
            at = end + 1

    @staticmethod
    def leaves_out(attribute):
        # A macro's `#[$meta]` names no attribute.
        name = re.match(r'[A-Za-z_][\w:]*', attribute)
        if name is None:
            return False
        if name.group(0) in TEST_ATTRIBUTES:
            return True
        match = re.fullmatch(r'cfg\s*\((.*)\)', attribute, re.S)
        return bool(match) and Cfg(match.group(1)).predicate() is False

    def end_of_item(self, at):
        """Where the item, statement, field or arm that starts at `at` ends: after its block where a brace comes
        first, else at the first `;` (or, for what is not an item or a `let`, `,`) outside brackets, or before the
        bracket that closes around it."""
        word = re.match(r'\s*([A-Za-z_]\w*)', self.code[at:at + 80])
        ends_at = ';' if word and word.group(1) in ITEM_WORDS else ';,'
        depth = 0
        for index in range(at, len(self.code)):
            char = self.code[index]
            if char in '([':
                depth += 1
            elif char in ')]':
                if depth == 0:
                    return index
                depth -= 1
            elif char == '{' and depth == 0:
                return self.closing.get(index, len(self.code) - 1) + 1
            elif char == '}' and depth == 0:
                return index
            elif char in ends_at and depth == 0:
                return index + 1
        return len(self.code)

    def find_dropped(self):
        at = 0
        while True:
            start = self.code.find('#', at)
            if start < 0:
                return
            found, end = self.attributes(start)
            if not found:
                at = start + 1
                continue
            if any(self.leaves_out(text) for text, is_inner in found if is_inner) and self.code[:start].count('{') == \
                    self.code[:start].count('}'):
                self.dropped.append((0, len(self.code)))
                return
            if any(self.leaves_out(text) for text, is_inner in found if not is_inner):
                item_end = self.end_of_item(end)
                self.dropped.append((start, item_end))
                at = item_end
            else:
                at = end

    def inline_modules(self, offset):
        """The names of the inline modules around `offset`, outermost first."""
        names = []
        for match in re.finditer(r'\bmod\s+(?:r#)?([A-Za-z_][A-Za-z0-9_]*)\s*\{', self.code):
            opened = match.end() - 1
            if opened < offset < self.closing.get(opened, -1):
                names.append(match.group(1))
        return names

    def path_attribute(self, offset):
        """The `#[path]` of the declaration at `offset`, if it has one."""
        code, at = self.code, offset
        while True:
            while at > 0 and code[at - 1].isspace():
                at -= 1
            if at == 0 or code[at - 1] != ']':
                return None
            closed = at - 1
            opened = next((start for start, end in self.closing.items() if end == closed), None)
            if opened is None or code[opened - 1] not in '#!':
                return None
            match = re.fullmatch(r'path\s*=\s*"([^"]*)"', self.text[opened + 1:closed].strip())
            if match:
                return match.group(1)
            if re.search(r'\bpath\s*=', self.text[opened + 1:closed]):
                raise AssertionError(f'{self.path}: a conditional #[path] is not read by this check')
            at = opened - 1 if code[opened - 1] == '#' else opened - 2

    def modules(self, is_mod_rs):
        """The files of the modules this file declares and a Windows build keeps."""
        here = self.path.parent if is_mod_rs else self.path.parent / self.path.stem
        declared = r'(?:\bpub(?:\s*\([^)]*\))?\s+)?\bmod\s+(?:r#)?([A-Za-z_][A-Za-z0-9_]*)\s*;'
        for match in re.finditer(declared, self.code):
            if not self.is_kept(match.start()):
                continue
            nesting = self.inline_modules(match.start())
            named = self.path_attribute(match.start())
            if named is not None:
                if nesting:
                    raise AssertionError(f'{self.path}: #[path] inside an inline module is not read by this check')
                # A file named by `#[path]` declares its own modules beside itself, as a `mod.rs` does.
                yield (self.path.parent / named).resolve(), True
                continue
            directory = here.joinpath(*nesting)
            name = match.group(1)
            for candidate, is_dir_module in ((directory / f'{name}.rs', False), (directory / name / 'mod.rs', True)):
                if candidate.is_file():
                    yield candidate.resolve(), is_dir_module
                    break
            else:
                raise AssertionError(f'{self.path}:{self.line(match.start())}: no file for module {name}')

    def findings(self):
        """(line, what) for each way to start a process with a console window that this file keeps: a
        `Command::new`, a process `Command` brought in under another name (which `Command::new` would not find), and
        creation flags set by hand (which replace `CREATE_NO_WINDOW`)."""
        patterns = [
            (r'\bCommand::new\s*\(', 'Command::new'),
            (r'\bprocess::(?:Command|\{[^}]*\bCommand)\s+as\b', 'Command alias'),
            (r'\.creation_flags\s*\(', 'creation_flags'),
        ]
        return [(self.line(match.start()), what) for pattern, what in patterns
                for match in re.finditer(pattern, self.code) if self.is_kept(match.start())]

    def included(self):
        """The files this file's kept `include!`s read, which are compiled as part of it."""
        for match in re.finditer(r'\binclude!\s*\(', self.code):
            if not self.is_kept(match.start()):
                continue
            opened = match.end() - 1
            named = re.fullmatch(r'\s*"([^"]+)"\s*', self.text[opened + 1:self.closing.get(opened, opened)])
            if named is None:
                raise AssertionError(f'{self.path}:{self.line(match.start())}: an include! this check cannot follow')
            yield (self.path.parent / named.group(1)).resolve()


def crate_roots(member):
    manifest = tomllib.loads((member / 'Cargo.toml').read_text(encoding='utf-8'))
    roots = [member / 'src/lib.rs', member / 'src/main.rs', *sorted((member / 'src/bin').glob('*.rs'))]
    roots += [member / entry['path'] for entry in manifest.get('bin', []) if 'path' in entry]
    if 'path' in manifest.get('lib', {}):
        roots.append(member / manifest['lib']['path'])
    return [root.resolve() for root in roots if root.is_file()]


def walk(roots):
    """Every file a Windows build outside tests compiles from `roots`, with what `Source.findings` found in it."""
    pending = [(root, True) for root in roots]
    seen = {}
    while pending:
        path, is_mod_rs = pending.pop()
        if path in seen:
            continue
        source = Source(path)
        seen[path] = source.findings()
        if is_mod_rs is None:
            # An included file is code of the file that includes it; a module it declared would be looked for there.
            if re.search(r'\bmod\s+\w+\s*;', source.code):
                raise AssertionError(f'{path}: a module declared in an included file is not read by this check')
        else:
            pending.extend(source.modules(is_mod_rs or path.name == 'mod.rs'))
        pending.extend((included, None) for included in source.included())
    return seen


def windows_rust():
    members = tomllib.loads((ROOT / 'Cargo.toml').read_text(encoding='utf-8'))['workspace']['members']
    return walk([root for member in members for root in crate_roots(ROOT / member)])


def unhidden(files):
    """What `files` holds outside the places allowed it: the helper makes the command, and `windows_job.rs` passes
    its flags to `CreateProcessW` itself, with `CREATE_NO_WINDOW` where no console is wanted."""
    allowed = {HELPER: {'Command::new', 'creation_flags'}, WINDOWS_JOB: {'creation_flags'}}
    return [f'{path.relative_to(ROOT) if path.is_relative_to(ROOT) else path}:{line}: {what}'
            for path, found in sorted(files.items()) for line, what in found if what not in allowed.get(path, ())]


class WindowsChildWindows(unittest.TestCase):
    def test_every_child_process_is_made_without_a_console_window(self):
        files = windows_rust()
        self.assertEqual(unhidden(files), [], 'start these through rdx_windows_lifetime::windowless_command')
        # The walk reached the Windows-only modules and the included files, and the helper is where it says: a walk
        # that read nothing would find nothing to name.
        for path in REACHED:
            self.assertIn(path.resolve(), files)
        self.assertIn('Command::new', [what for _, what in files.get(HELPER, [])], 'the helper is not where it says')


class Walk(unittest.TestCase):
    """What the walk finds in a crate of its own, made in a temporary folder."""

    def found(self, files):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder).resolve()
            for name, text in files.items():
                (root / name).parent.mkdir(parents=True, exist_ok=True)
                (root / name).write_text(text, encoding='utf-8')
            return sorted((path.name, line, what) for path, found in walk([root / 'lib.rs']).items()
                          for line, what in found)

    def test_a_process_command_under_another_name_is_found_and_another_command_is_not(self):
        self.assertEqual(self.found({'lib.rs': 'use std::process::{Command as Spawn, Stdio};\n'
                                               'use tokio::process::Command as Child;\n'
                                               'use crate::wire::Command as Wire;\n'
                                               'use crate::wire::{TerminalCommand as Command};\n'}),
                         [('lib.rs', 1, 'Command alias'), ('lib.rs', 2, 'Command alias')])

    def test_creation_flags_are_found_outside_tests_and_what_windows_does_not_build(self):
        text = ('fn hidden(c: &mut Command) { c.creation_flags(0x10); }\n'
                '#[cfg(unix)]\nfn other(c: &mut Command) { c.creation_flags(0x10); }\n'
                '#[cfg(test)]\nmod tests {\n    fn shown(c: &mut Command) { c.creation_flags(0x10); }\n}\n')
        self.assertEqual(self.found({'lib.rs': text}), [('lib.rs', 1, 'creation_flags')])

    def test_an_included_file_is_read_and_one_that_cannot_be_followed_stops_the_check(self):
        files = {'lib.rs': 'include!("parts/spawn.rs");\n', 'parts/spawn.rs': 'fn f() { Command::new("x"); }\n'}
        self.assertEqual(self.found(files), [('spawn.rs', 1, 'Command::new')])
        with self.assertRaises(AssertionError):
            self.found({'lib.rs': 'include!(concat!(env!("OUT_DIR"), "/spawn.rs"));\n'})


if __name__ == '__main__':
    unittest.main()
