## Summary

- What user-visible or internal behavior does this pull request change?
- Link any related issue(s).

## Verification & Platform Coverage

List the exact commands you ran and state clearly which platforms or hardware paths were actually executed versus compile-checked or unit-tested only:

- [ ] `cargo fmt --all --check` and `cargo fmt --all --check --manifest-path apps/interface/Cargo.toml`
- [ ] `cargo clippy --locked --no-deps --workspace --all-targets -- -D warnings` (plus interface workspace if modified)
- [ ] `cargo test --locked` (list crates/features run)
- [ ] `scripts/python_tests.sh` and relevant `node --test` suites (if scripts, workflows, launcher, or guest page changed)
- [ ] `python3 scripts/privacy_check.py --worktree` and `python3 scripts/privacy_check.py --staged`
- [ ] Platform coverage stated honestly (macOS / Windows / Linux hardware runs vs. unit/compile checks)

## Security, Privacy & Licensing Checklist

- [ ] My commits use a single-token Git author name and GitHub noreply email, with reviewed privacy hooks installed via `scripts/install_privacy_hooks.py` (see `CONTRIBUTING.md`)
- [ ] This PR contains zero secrets, personal emails, real names, local home paths, machine hostnames, private IP addresses/prefixes, or real device inventories
- [ ] Host admission rules remain fail-closed without connect-time prompts, viewer/host dependency boundaries are preserved, and `deny.toml` / workflow security policies are intact
- [ ] I agree that my contribution to `getrdx/rdx` is dual-licensed under `MIT OR Apache-2.0` (see `CONTRIBUTING.md`, `LICENSE-MIT`, and `LICENSE-APACHE`)
