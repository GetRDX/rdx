#!/usr/bin/env python3
"""Keep the build account's home and the checkout's path out of shipped binaries.

A Rust panic message, a debug assertion and a C `__FILE__` each spell out the path of the source they come from,
and a published build is downloadable by anyone, so the build account's short name would travel with it. Two
halves, used by the build scripts of every channel:

  rust_environment   the environment of a cargo build: the home folder, the cargo registry and the checkout are
                     remapped (rustc's --remap-path-prefix, the C compilers' -ffile-prefix-map), on top of any
                     flags the shell already set, which cargo would otherwise drop once CARGO_ENCODED_RUSTFLAGS
                     is present.
  path_count         how often those paths are still spelled out in a file; `check FILE...` refuses a file that
                     holds any.

    build_paths.py check [--root DIR] FILE...
    eval "$(build_paths.py shell-env [--root DIR])"      # for a shell script that runs cargo
"""

import argparse
import mmap
import os
from pathlib import Path
import shlex
import sys

SEPARATOR = "\x1f"
C_FLAG_KEYS = ("CFLAGS", "CXXFLAGS")
# Where the remapped paths appear in a binary. They name no account and no machine.
HOME_AS, REGISTRY_AS, SOURCE_AS = "/rdx-home", "/rdx-registry", "/rdx-source"
PAIR_LABELS = ("home folder", "cargo registry", "checkout")


def remap_pairs(root, home, cargo_home):
    """(old, new) in the order rustc resolves them: it uses the last mapping that matches, so the registry, which
    lies under the home folder, and the checkout, which may, come after it."""
    return [(str(home), HOME_AS), (str(Path(cargo_home) / "registry"), REGISTRY_AS), (str(root), SOURCE_AS)]


def cargo_rustflags(environ):
    """The flags cargo would use for a host build, in cargo's own order of precedence, as a list.

    Cargo reads CARGO_ENCODED_RUSTFLAGS, else RUSTFLAGS, else the per-target variables, else
    CARGO_BUILD_RUSTFLAGS, and ignores the rest. A per-target variable is only for one triple, and
    CARGO_ENCODED_RUSTFLAGS is not, so it cannot be carried over faithfully: it is refused instead of dropped.
    Cargo splits RUSTFLAGS on whitespace and gives quotes no meaning, so this does too."""
    for key in sorted(environ):
        if key.startswith("CARGO_TARGET_") and key.endswith("_RUSTFLAGS") and environ[key]:
            raise ValueError(f"{key} is set, and its flags cannot be kept beside the path remapping; "
                             "unset it, or put its flags in RUSTFLAGS")
    if environ.get("CARGO_ENCODED_RUSTFLAGS"):
        return environ["CARGO_ENCODED_RUSTFLAGS"].split(SEPARATOR)
    if environ.get("RUSTFLAGS"):
        return environ["RUSTFLAGS"].split()
    return environ.get("CARGO_BUILD_RUSTFLAGS", "").split()


def rust_environment(environ, root, home=None):
    """`environ` with the paths remapped in what rustc and the C compilers write. Applying it twice changes nothing."""
    home = Path(home) if home is not None else Path.home()
    environment = dict(environ)
    pairs = remap_pairs(root, home, environ.get("CARGO_HOME") or home / ".cargo")
    remaps = [f"--remap-path-prefix={old}={new}" for old, new in pairs]
    flags = [flag for flag in cargo_rustflags(environ) if flag not in remaps]
    for key in ("RUSTFLAGS", "CARGO_BUILD_RUSTFLAGS"):
        environment.pop(key, None)
    environment["CARGO_ENCODED_RUSTFLAGS"] = SEPARATOR.join(flags + remaps)
    # cc and cmake hand these to the C and C++ compilers of the dependencies (ring, libopus), outside rustc's
    # remap. The flag cannot carry a path with whitespace, which cc would split.
    maps = [f"-ffile-prefix-map={old}={new}" for old, new in pairs if not any(c.isspace() for c in old)]
    unmapped = [label for (old, _), label in zip(pairs, PAIR_LABELS) if any(c.isspace() for c in old)]
    if unmapped:
        print(f"build_paths: the C compilers are not told to hide the {', '.join(unmapped)}: a path with whitespace "
              "cannot go in CFLAGS, so a later 'holds N build path occurrences' refusal may be about C code",
              file=sys.stderr)
    for key in C_FLAG_KEYS:
        present = environ.get(key, "").split()
        environment[key] = " ".join(present + [flag for flag in maps if flag not in present])
    return environment


def path_roots(root, home=None):
    """What must not be spelled out in a shipped file: the home folder, and the checkout unless it lies in it."""
    home, root = Path(home) if home is not None else Path.home(), Path(root)
    roots = [home] if home in root.parents else [home, root]
    texts = []
    for entry in roots:
        # A lone separator or drive root would match every path.
        if len(entry.parts) > 1:
            text = str(entry)
            texts += [text, text.replace("\\", "/")]
    texts = list(dict.fromkeys(texts))
    # MSVC writes wide strings (__FILEW__, wide assertion text) as UTF-16 beside the narrow ones.
    return [os.fsencode(text) for text in texts] + [text.encode("utf-16-le", "surrogatepass") for text in texts]


def path_count(path, roots):
    """How often any of `roots` (bytes) is spelled out in a file: a count, never the text."""
    path = Path(path)
    if not path.stat().st_size:
        return 0
    count = 0
    with open(path, "rb") as source, mmap.mmap(source.fileno(), 0, access=mmap.ACCESS_READ) as data:
        for root in roots:
            found = data.find(root)
            while found != -1:
                count += 1
                found = data.find(root, found + 1)
    return count


def check(paths, root, home=None):
    """(path, count) of each file that holds a build path."""
    roots = path_roots(root, home)
    return [(path, count) for path in paths if (count := path_count(path, roots))]


def shell_environment(environ, root):
    """Shell lines that give a script the environment of `rust_environment`: what it sets, and the variables
    cargo would otherwise read flags from, unset."""
    environment = rust_environment(environ, root)
    lines = [f"unset {key}" for key in ("RUSTFLAGS", "CARGO_BUILD_RUSTFLAGS")]
    keys = ("CARGO_ENCODED_RUSTFLAGS", *C_FLAG_KEYS)
    return lines + [f"export {key}={shlex.quote(environment[key])}" for key in keys]


def main(argv=None):
    parser = argparse.ArgumentParser(description="Keep the build account's home and checkout path out of binaries.")
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[1],
                        help="the checkout (default: the one this script is in)")
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("shell-env", help="print the shell lines of the remapping environment")
    checking = commands.add_parser("check", help="refuse files that hold the home folder or the checkout path")
    checking.add_argument("files", nargs="+", type=Path)
    arguments = parser.parse_args(argv)
    if arguments.command == "shell-env":
        try:
            print("\n".join(shell_environment(os.environ, arguments.root)))
        except ValueError as error:
            print(f"build_paths: {error}", file=sys.stderr)
            return 2
        return 0
    missing = [path for path in arguments.files if not path.is_file()]
    if missing:
        print("build_paths: no such file: " + ", ".join(path.name for path in missing), file=sys.stderr)
        return 2
    holding = check(arguments.files, arguments.root)
    for path, count in holding:
        print(f"build_paths: {path.name} holds {count} build path occurrences", file=sys.stderr)
    return 1 if holding else 0


if __name__ == "__main__":
    raise SystemExit(main())
