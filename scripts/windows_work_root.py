"""Keeps the Windows work root private to its owner, SYSTEM and Administrators.

A folder made under a drive root inherits the drive's grants, and on a default Windows drive those let every
signed-in account change what is inside (Authenticated Users: modify). The work root holds the checkouts, the
build targets and the dist folders that the elevated SSH account then runs and publishes, so another account on
the PC could edit what is built from it. The first time the root is used it is made private; a later use refuses
a root that grants anyone else (security review 2026-10-20, #30). Used by scripts/remote_check.py and
scripts/latency_windows.py, which reach the PC one cmd line at a time.

A root that still inherits is the sign of one never set up: it is changed once. A root that was set up and then
widened is not repaired, because somebody did that, and the run stops and says how to undo it.
"""

import re

SYSTEM = 'NT AUTHORITY\\SYSTEM'
ADMINISTRATORS = 'BUILTIN\\Administrators'
# By SID, so the grants and lookups do not depend on the language of the machine.
SYSTEM_RAW_SID = 'S-1-5-18'
ADMINISTRATORS_RAW_SID = 'S-1-5-32-544'
MEDIUM_MANDATORY_SID = 'S-1-16-8192'
SYSTEM_SID = '*S-1-5-18'
ADMINISTRATORS_SID = '*S-1-5-32-544'
TRUSTED_OWNERS = (SYSTEM_RAW_SID, ADMINISTRATORS_RAW_SID)

PRIVATE = 'private'
INHERITING = 'inheriting'
SHARED = 'shared'
UNREADABLE = 'unreadable'

ENTRY = re.compile(r'^(?P<principal>.+?):(?P<rights>(?:\([^()]*\))+)$')
WHOAMI = re.compile(r'^"(?P<account>[^"]+)","(?P<sid>S-1-[0-9-]+)"$')
SID_LINE = re.compile(r'^S-1-[0-9-]+$')
WELL_KNOWN_SID_LINE = re.compile(r'^(S-1-[0-9-]+)=(.+)$')
UNSAFE_PATH_CHARS = frozenset('"%!|<>*?\r\n\0')


class RootRefused(Exception):
    """The root is not private and was not made so; the message says what to do, and names no account."""


def validate_windows_path(path):
    """Rejects characters that break cmd/PowerShell quoting or act as wildcards/env expansions."""
    if not isinstance(path, str) or not path or any(ord(ch) < 0x20 or ch in UNSAFE_PATH_CHARS for ch in path):
        raise ValueError('unsafe Windows path')
    clean = path
    while len(clean) > 3 and clean.endswith('\\'):
        clean = clean[:-1]
    return clean


def validate_sid(sid):
    if not isinstance(sid, str) or not SID_LINE.fullmatch(sid):
        raise ValueError('invalid Windows SID')
    return sid


def cmd_quote(path):
    """Quotes a validated Windows path for cmd.exe and CommandLineToArgvW."""
    clean = validate_windows_path(path)
    if clean.endswith('\\'):
        return f'"{clean}\\"'
    return f'"{clean}"'


def ps_single_quote(path):
    """Escapes a validated Windows path for use inside PowerShell single quotes inside cmd double quotes."""
    return validate_windows_path(path).replace("'", "''")


def parse_acl(text, root, *, mandatory_label_prefix=None):
    """(principal, rights) for each entry `icacls ROOT /L` prints. The first entry follows the path on its line."""
    prefixes = ['mandatory label\\']
    if mandatory_label_prefix:
        prefixes.append(mandatory_label_prefix.lower())
    clean_root = root.rstrip('\\') if len(root) > 3 else root
    entries = []
    for raw in text.splitlines():
        line = raw.strip()
        for prefix in (root, clean_root):
            if line.lower().startswith(prefix.lower()):
                line = line[len(prefix):].strip()
                break
        found = ENTRY.match(line)
        if not found:
            continue
        principal = found['principal']
        principal_lower = principal.lower()
        # An integrity label grants nothing (English, localized, or raw S-1-16-* SID).
        if (any(principal_lower.startswith(label) for label in prefixes)
                or principal_lower.startswith(('s-1-16-', '*s-1-16-'))):
            continue
        entries.append((principal, re.findall(r'\(([^()]*)\)', found['rights'])))
    return entries


def acl_state(entries, account, *, sid=None, trusted_principals=None):
    """INHERITING while any entry comes from the parent, else PRIVATE or SHARED by who is granted."""
    if not entries:
        return UNREADABLE
    if any('I' in rights for _, rights in entries):
        return INHERITING
    allowed = {
        *(trusted_principals if trusted_principals is not None else (SYSTEM, ADMINISTRATORS)),
        SYSTEM_RAW_SID, SYSTEM_SID,
        ADMINISTRATORS_RAW_SID, ADMINISTRATORS_SID,
        account,
    }
    if sid:
        allowed.update((sid, f'*{sid}'))
    allowed_lower = {item.lower() for item in allowed}
    # A deny entry takes rights away; only a grant counts.
    others = [principal for principal, rights in entries
              if 'DENY' not in rights and principal.lower() not in allowed_lower]
    return SHARED if others else PRIVATE


def parse_whoami(lines):
    """(account, SID) from the output of `whoami /user /fo csv /nh`; None when it printed something else."""
    for line in lines:
        found = WHOAMI.match(line.strip())
        if found:
            return found['account'], found['sid']
    return None


def parse_owner(lines):
    """The owner's SID from the output of `read_owner_line`; None when it printed something else."""
    for line in lines:
        if SID_LINE.match(line.strip()):
            return line.strip()
    return None


def parse_well_known_sids(lines):
    """{SID: localized NTAccount name} from `read_root_identity_line` output."""
    translated = {}
    for line in lines:
        found = WELL_KNOWN_SID_LINE.match(line.strip())
        if found:
            translated[found.group(1)] = found.group(2)
    return translated


def owner_is_trusted(owner, sid):
    """Whether the owner (a SID) is SYSTEM, Administrators or the account `sid`."""
    return owner is not None and owner in (*TRUSTED_OWNERS, sid)


def read_acl_line(root):
    return f'icacls {cmd_quote(root)} /L'


def read_owner_line(path):
    """The owner as a SID, refusing NTFS junctions/symlinks (reparse points). `dir /q` would print its name cut to
    23 characters, which reads a long DOMAIN\\name as someone else."""
    escaped = ps_single_quote(path)
    return (
        'powershell -NoProfile -NonInteractive -Command '
        f'"$ErrorActionPreference = \'Stop\'; '
        f'$i = Get-Item -LiteralPath \'{escaped}\' -Force; '
        'if ($i.Attributes -band [IO.FileAttributes]::ReparsePoint) { exit 2 }; '
        f'(Get-Acl -LiteralPath \'{escaped}\').GetOwner([System.Security.Principal.SecurityIdentifier]).Value"'
    )


def read_root_identity_line(path):
    """Owner SID (refusing reparse points) plus locale-independent SID->account translations for SYSTEM,
    Administrators, and Mandatory Label so `icacls` output is judged accurately on any Windows language."""
    escaped = ps_single_quote(path)
    return (
        'powershell -NoProfile -NonInteractive -Command '
        f'"$ErrorActionPreference = \'Stop\'; '
        f'$i = Get-Item -LiteralPath \'{escaped}\' -Force; '
        'if ($i.Attributes -band [IO.FileAttributes]::ReparsePoint) { exit 2 }; '
        f'(Get-Acl -LiteralPath \'{escaped}\').GetOwner([System.Security.Principal.SecurityIdentifier]).Value; '
        "foreach ($s in 'S-1-5-18','S-1-5-32-544') "
        "{ $s + '=' + ([System.Security.Principal.SecurityIdentifier]$s).Translate([System.Security.Principal.NTAccount]).Value }; "
        "try { 'S-1-16-8192=' + ([System.Security.Principal.SecurityIdentifier]'S-1-16-8192').Translate([System.Security.Principal.NTAccount]).Value } catch {}; "
        'exit 0"'
    )


def mkdir_line(root):
    clean = validate_windows_path(root)
    probe = clean if clean.endswith('\\') else clean + '\\'
    return f'(if not exist "{probe}" mkdir {cmd_quote(clean)})'


def whoami_line():
    return 'whoami /user /fo csv /nh'


def apply_line(root, sid):
    """Grants first, then the inheritance goes, so the account never has a moment without access. The account is
    named by its SID: %USERDOMAIN%\\%USERNAME% does not always resolve (a PC in a workgroup names its accounts by
    the computer's name). `/L` operates on the directory itself without following junctions."""
    sid = validate_sid(sid)
    return (f'icacls {cmd_quote(root)} /L /grant:r "{SYSTEM_SID}:(OI)(CI)F" "{ADMINISTRATORS_SID}:(OI)(CI)F"'
            f' "*{sid}:(OI)(CI)F" /inheritance:r')


def fix_for_sharing(root):
    return (f'{root} grants more than its owner, SYSTEM and Administrators: from an elevated prompt, with no check '
            f'running, remove the other entries (icacls {cmd_quote(root)} /L /remove:g <name>) and run again')


def fix_for_owner(root):
    return (f'{root} is owned by an account other than this one, SYSTEM and Administrators: from an elevated prompt, '
            f'run icacls {cmd_quote(root)} /L /setowner {ADMINISTRATORS_SID} and run again')


def secure_root(run, root):
    """Makes `root` and leaves it private, or raises RootRefused. Returns whether it changed the root.

    `run(line)` sends one cmd line to the machine and returns (exit status, output lines); the account that is
    kept is the one those lines run as."""
    try:
        root = validate_windows_path(root)
    except ValueError as error:
        raise RootRefused('unsafe Windows work root path') from error
    status, lines = run(whoami_line())
    who = parse_whoami(lines) if not status else None
    if who is None:
        raise RootRefused('could not tell which account runs the commands there')
    account, sid = who
    status, _ = run(mkdir_line(root))
    if status:
        raise RootRefused(f'could not make {root}')

    status, lines = run(read_root_identity_line(root))
    if status == 2:
        raise RootRefused(f'{root} is a reparse point or junction; remove it and run again')
    if status or not owner_is_trusted(parse_owner(lines), sid):
        raise RootRefused(fix_for_owner(root))
    translated = parse_well_known_sids(lines)
    trusted_principals = (
        (translated[SYSTEM_RAW_SID], translated[ADMINISTRATORS_RAW_SID])
        if SYSTEM_RAW_SID in translated and ADMINISTRATORS_RAW_SID in translated
        else None
    )
    mandatory_prefix = None
    mandatory_name = translated.get(MEDIUM_MANDATORY_SID)
    if mandatory_name and '\\' in mandatory_name:
        mandatory_prefix = mandatory_name.partition('\\')[0] + '\\'

    def state():
        status, lines = run(read_acl_line(root))
        if status:
            return UNREADABLE
        entries = parse_acl('\n'.join(lines), root, mandatory_label_prefix=mandatory_prefix)
        return acl_state(entries, account, sid=sid, trusted_principals=trusted_principals)

    current = state()
    changed = current == INHERITING
    if changed:
        status, _ = run(apply_line(root, sid))
        current = state() if not status else UNREADABLE
    if current == UNREADABLE:
        raise RootRefused(f'could not read the access list of {root}')
    if current != PRIVATE:
        raise RootRefused(fix_for_sharing(root))
    return changed


def path_owner_is_trusted(run, path):
    """Whether a file or folder is owned by SYSTEM, Administrators or the account the commands run as (and is not
    a reparse point). A file owned by anyone else can rewrite its own access list, so what it holds is not taken
    on trust."""
    try:
        owner_cmd = read_owner_line(path)
    except ValueError:
        return False
    status, lines = run(whoami_line())
    who = parse_whoami(lines) if not status else None
    status, answer = run(owner_cmd) if who else (1, [])
    return bool(who) and not status and owner_is_trusted(parse_owner(answer), who[1])
