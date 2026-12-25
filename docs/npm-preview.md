# Run the local npm preview

The preview packages the native CLI for Apple silicon macOS. It requires Node.js, npm, Python 3.12 or newer, and the repository's Rust toolchain. The npm packages remain private and unpublished. Public installation through `npx --yes @getrdx/rdx` is not available yet.

Run these commands from the repository's `.codex` directory. Choose a new evidence directory for each build.

```sh
python3 ../scripts/stage_npm_preview.py --output "$PWD/evidence/npm-preview-build"
python3 ../scripts/verify_npm_preview.py --stage "$PWD/evidence/npm-preview-build"
```

The stager builds a development-channel CLI with locked Rust dependencies. It writes the wrapper package, the matching native package, and a private build receipt. It does not publish either package.

For a local launcher check, `--prebuilt-cli /absolute/path/to/rdx` can stage a strictly verified ad hoc or Apple Development signed CLI without compiling it. The receipt labels its source attribution unverified; it is not a release build. Both paths still scan the packed native binary for embedded home-directory paths. A retained prebuilt candidate failed that privacy scan, so the passing active-session check used the normal source build with path remapping.

The verifier packs both packages and installs their local tarballs into an isolated npm prefix. It runs the CLI through `npm exec --offline`, compares results with direct native execution, and retains the package inventory and results. This proves local package execution only. It does not establish registry availability or publisher authenticity.

For the optional foreground lifecycle checks, install matching signed development components first and stop any existing RDX session. Then run:

```sh
python3 ../scripts/verify_npm_preview.py --stage "$PWD/evidence/npm-preview-build" --host-lifecycle
```

This workflow requires an absent host and absent startup registration. It starts only test-owned foreground processes. It must confirm cleanup and retain evidence before a run can pass. It does not request macOS permissions.

To verify a real direct session through the locally installed package, first run the package verifier and keep its `passed` evidence directory. Follow the signed direct-join workflow, adding `--npm-report "$NPM_VERIFICATION/report.json"` and using the staged native CLI as `--cli`. The verifier launches `npm exec --offline --ignore-scripts --yes=false -- rdx join` from the isolated installation, observes changing pixels in the installed viewer, clicks Disconnect, rejects an RDX code or approval prompt, and checks exact process cleanup. Its private geometry review only locates the viewer controls for the test.

## Package behavior

The wrapper depends on an exact-version native package selected for the current platform. Only `darwin-arm64` is included in this preview. Missing optional dependencies produce an error before execution. npm can omit optional dependencies even when installation succeeds. See [npm package metadata](https://docs.npmjs.com/cli/v11/configuring-npm/package-json/).

The wrapper verifies the native package's metadata and binary digest, then starts the CLI without a shell and forwards its arguments and terminal streams. An additional owner stream lets foreground hosting and listening detect when the JavaScript launcher exits. The wrapper also detects when its immediate parent exits. The installed service and a directly joined viewer retain their separate ownership rules.

The npm packages contain neither the RDX app nor the host application. The CLI locates the stable signed macOS components already installed on the machine. Their identifiers, installation paths, signatures, and macOS permission identity remain independent of npm's cache.

The manifest's digest detects a native payload that differs from the wrapper's expected bytes. It cannot authenticate a replaced wrapper or prevent every concurrent file-replacement race. Release authenticity, signed component downloads, notarization, automatic installation, and updates remain separate distribution work.

## Coverage limits

The verification map records passing offline package checks, five local lifecycle cases, and one active direct-join session between the two Macs. The live run used Node 24 and npm 11. This does not establish support for Intel macOS, Windows, or Linux. Startup adoption through npm, public registry installation, signed component downloads, and the effects of killing every ancestor process that npm may use remain unverified.

Keep build receipts, tarballs, binaries, machine observations, and raw output in ignored evidence. Do not add them to Git. No npm login or change to global npm configuration is needed for this workflow.
