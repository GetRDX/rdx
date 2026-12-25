## Summary

- What user-visible or internal behavior does this pull request change?
- Link any related issue(s).

## Verification & Platform Coverage

List the exact commands you ran and state clearly which platforms or hardware paths were actually executed versus compile-checked or unit-tested only:

- [ ] `cargo test --locked` (list crates/features run)
- [ ] `cargo clippy --locked --no-deps --workspace --all-targets -- -D warnings` (or target crates)
- [ ] `python3 scripts/privacy_check.py --worktree` and `python3 scripts/privacy_check.py --staged`
- [ ] Platform coverage stated honestly (macOS / Windows / Linux hardware runs vs. unit/compile checks)

## Privacy & Licensing Checklist

- [ ] My commits use a pseudonymous Git author name and GitHub noreply email (`git config core.hooksPath .githooks` enabled)
- [ ] This PR contains zero secrets, personal emails, real names, local home paths, machine hostnames, private RFC 1918 IP addresses/prefixes, or real device inventories
- [ ] I agree that my contribution to `getrdx/rdx` is dual-licensed under `MIT OR Apache-2.0` (see `CONTRIBUTING.md`, `LICENSE-MIT`, and `LICENSE-APACHE`)
