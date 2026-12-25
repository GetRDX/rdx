"""The release gate's proof that the RDX app carries the GPUI interface where the Rust locator looks for it.

    check_nested_interface.py --out NEW_DIRECTORY

Builds the interface as the packaged builds do (`bundle.build_interface_executable`, development channel), assembles an
unsigned RDX Development.app through `bundle.assemble` around it and checks the result against the names in
crates/rdx-control/src/interface.rs, the Rust that finds the interface, not against bundle.py's own spelling of them.
The Swift app is not built here (it takes the Swift toolchain and a release build of the app's library): the interface's
own program stands in for the app's executable, which only has to be an arm64 Mach-O for the identity stamp. Signs
nothing."""

import argparse
import json
import os
from pathlib import Path
import plistlib
import re
import sys
import tomllib

sys.path.insert(0, str(Path(__file__).resolve().parent))
import bundle

ROOT = Path(__file__).resolve().parents[2]
LOCATOR = "crates/rdx-control/src/interface.rs"
CHANNEL = "development"


class CheckError(ValueError):
    """A way the nesting is wrong, in words safe to print."""


def locator_name(root, channel):
    """The interface's macOS name for `channel`, as the Rust locator spells it."""
    constant = f"MAC_{channel.upper()}_NAME"
    found = re.findall(rf'^pub const {constant}: &str = "([^"\n]+)";$', (root / LOCATOR).read_text(), re.MULTILINE)
    if len(found) != 1:
        raise CheckError(f"{LOCATOR} does not declare {constant} once")
    return found[0]


def workspace_version(root):
    return tomllib.loads((root / "Cargo.toml").read_text())["workspace"]["package"]["version"]


def verify_nesting(out, root, channel):
    """`out` holds an unsigned app whose interface lies at `Contents/Helpers/<name>.app`, `name` being the locator's,
    with the plist, executable and component manifest of the channel's interface at the workspace's version."""
    manifest = json.loads((out / "manifest.json").read_text())
    if manifest.get("outcome") != "staged_unsigned" or list(manifest.get("components", {})) != ["app"]:
        raise CheckError("manifest.json is not an unsigned app: outcome "
                         f"{manifest.get('outcome')}, components {sorted(manifest.get('components', {}))}")
    record = manifest["components"]["app"]
    name = locator_name(root, channel)
    place = f"Contents/Helpers/{name}.app"
    if record.get("interface", {}).get("path") != place:
        raise CheckError(f"manifest.json names the interface at {record.get('interface', {}).get('path')}, "
                         f"not where the locator looks ({place})")
    nested = out / record["path"] / place
    if not nested.is_dir():
        raise CheckError(f"the app holds no interface at {place}")
    plist = plistlib.loads((nested / "Contents/Info.plist").read_bytes())
    if plist.get("CFBundleExecutable") != name or not (nested / "Contents/MacOS" / name).is_file():
        raise CheckError(f"the interface's executable is not {name}")
    component = json.loads((nested / "Contents/Resources/rdx-component.json").read_text())
    expected = {"component": "interface", "channel": channel, "version": workspace_version(root)}
    if {key: component.get(key) for key in expected} != expected:
        raise CheckError("the nested interface's component manifest is not the "
                         f"{channel} interface of version {expected['version']}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, required=True, help="New output directory")
    args = parser.parse_args()
    if os.environ.get("RDX_BUILD_CHANNEL", CHANNEL) != CHANNEL:
        parser.error(f"this check runs on the {CHANNEL} channel only")
    interface = bundle.interface_executable(bundle.build_interface_executable(CHANNEL))
    version = workspace_version(ROOT)
    revision = bundle.checked(["git", "-C", ROOT, "rev-parse", "HEAD"], timeout=10).decode().strip()
    metadata = bundle.build_plist(ROOT, version, revision, CHANNEL)
    bundle.assemble(interface, interface, args.out, metadata, version, revision, "", None, True, CHANNEL)
    verify_nesting(args.out, ROOT, CHANNEL)
    print(f"the app holds the interface at {bundle.interface_place(CHANNEL)}")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except Exception as error:
        message = str(error) if isinstance(error, (CheckError, bundle.BundleError)) else type(error).__name__
        print(f"nested interface check failed: {message}", file=sys.stderr)
        raise SystemExit(1)
