# Contributing to RDX (`getrdx/rdx`)

## Work on the public core

Open one pull request against `main` here for changes to the host, CLI, TUI, guest, and desktop viewers. Use a fork. You can contribute without Write access.

1. Open a [contributor access request](.github/ISSUE_TEMPLATE/contributor_access.md) with a short description of the change. Wait for a maintainer to confirm that your handle appears in the [approved contributor list](.github/allowed-contributors.json) on `main` and your account can run CI.
2. Prepare your branch with the privacy checks below. Review every commit before pushing it. Forks, branches, pull request text, comments, and CI logs may be visible immediately.
3. A maintainer checks the author, latest revision, and any workflow or dependency changes before allowing external CI to run. Updates and reruns must come from approved accounts. The [contributor gate](.github/workflows/pr-contributor-gate.yml) checks the author when a pull request opens, reopens, or changes. It closes requests from unlisted authors and requests for which it cannot verify the list.
4. Resolve review threads and keep the branch current. Permission to run CI and approval to merge are separate decisions.

## Approve a contributor

Maintainers review the account and proposed change first. Merge a pull request that adds the handle to the approved list, then add the same GitHub account to the repository’s Actions policy for code workflows. Keep approval for every external fork run enabled. Contributors do not need Write access.

Only the contributor gate may use `pull_request_target`. It reads the approved list from the default branch and never checks out the proposed code. If the gate fails to start, resolve the policy error and verify a successful gate run on the current revision before merging.

To revoke access, remove the account from the code workflow policy first. Cancel outstanding runs, review open pull requests and remove the handle from the list on `main`.

## CI and development builds

Four workflows run on pull requests and again after merge. The standard GitHub-hosted runners use synthetic inputs, public dependencies, and read-only repository access. Keep credentials, production data, customer traces, and personal account settings out of builds, tests, logs, and caches.

| Runner | Coverage |
| --- | --- |
| `ubuntu-latest` | Commit privacy, workflow policy, licenses, dependency advisories, access model, Python and Node tests, WebAssembly guest, relay, Linux build and tests |
| `macos-15` | Rust and interface workspaces, Swift bindings and tests, presenter and audio sanitizer tests, media simulation, unsigned interface bundle, host and viewer feature combinations, synthetic release catalog |
| `windows-latest` | Windows services and host sessions, core tests, desktop interface and package startup |

All three platforms build the development CLI, then run the archived executable's version and help commands. Only a push to protected `main` uploads the unsigned CLI previews. In **Actions**, select the successful platform run for your commit. Download the `unsigned-cli-` artifact for your platform and extract the outer archive. Verify `rdx-preview.zip` against `SHA256SUMS` with `shasum -a 256 -c SHA256SUMS` or `Get-FileHash rdx-preview.zip -Algorithm SHA256` in PowerShell. Check the full commit ID in `BUILD-METADATA.json` inside the ZIP. The checksum detects damage during transfer. Treat these one-day test builds as untrusted development software. Use the signed distribution for normal installations and updates.

## Development Environment

- **Rust:** Stable Rust `>= 1.88` (`Cargo.toml` sets `rust-version = "1.88"`). Do not build with nightly Rust (`RUSTSEC-2026-0620` is enforced at compile time unless `RDX_ALLOW_NIGHTLY_RUST=1` is explicitly set).
- **Python:** Python `>= 3.12` (standard library only; no third-party packages required).
- **Node.js:** Node `>= 22.12` for guest-page, presenter, and npm launcher tests.
- **Formatting & linting:** Run `cargo fmt --all --check` and `cargo clippy --locked --no-deps --workspace --all-targets -- -D warnings` before submitting changes.

## Privacy & Git Hygiene (Required)

Set a single-token handle and your GitHub noreply address in this clone before your first commit.

```sh
git config --local user.name "<handle>"
git config --local user.email "<id>+<handle>@users.noreply.github.com"
```

Start from a clean, reviewed copy of upstream `main`. Check the full commit ID against the version you reviewed. Inspect the installer and scanner, then replace the placeholder with that ID.

```sh
git rev-parse HEAD
python3 -I scripts/install_privacy_hooks.py --reviewed "<full-reviewed-commit-id>"
```

The installer keeps a snapshot in Git's private directory so switching branches leaves the scanner in place. Refresh it from a reviewed upstream commit when the checks change. If the installer reports a conflicting hook, inspect your existing setup before changing it.

Use synthetic data, documentation addresses such as `192.0.2.1`, and `example.com` or `example.supabase.co` in fixtures. Keep real names, personal email addresses, local paths, device names, private networks, pairing codes, credentials, environment files, and raw diagnostics off public branches. Check branch names, tag names, taggers, messages, screenshots, and attachments too.

```sh
python3 scripts/privacy_check.py --worktree
python3 scripts/privacy_check.py --staged
git diff --cached
```

The pre-push hook checks the outgoing history, including content a later commit removed. Automated checks cover common patterns. Read the full diff and commit messages yourself before pushing.

## Testing & Honest Verification

- Run the focused unit tests for every crate or script you modify (`cargo test --locked -p <crate>`, `scripts/python_tests.sh`, `node --test ...`).
- Keep tests focused on observable contracts and real boundaries rather than implementation trivia or test-only production seams.
- Be explicit in your PR description about which platforms and hardware paths you actually ran versus which were only compile-checked or covered by unit tests. Never claim macOS, Windows, or Linux hardware coverage from cross-compilation alone.

## Security Issues

Do **not** report security vulnerabilities in public issues or pull requests. Follow [SECURITY.md](SECURITY.md) to submit a private report.

## Licensing (Inbound = Outbound)

RDX is dual-licensed under `MIT OR Apache-2.0` (`Copyright 2026 Gacnt Software Inc.`). Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in `getrdx/rdx` shall be dual-licensed under the MIT License ([LICENSE-MIT](LICENSE-MIT)) and the Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE)), without any additional terms or conditions.
