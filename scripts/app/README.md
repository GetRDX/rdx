# Stage a macOS development app

Run the packaging script from the repository root on macOS with Xcode, Rust, and Python 3.12 or newer. Choose a new output directory outside the checkout.

```sh
python3 scripts/app/bundle.py --build --out "$HOME/rdx-build/app-build" --skip-signing
```

The script generates the Swift bindings, builds the Swift app and the GPUI interface, and stages the interface inside the app bundle. It reads the channel identity from [Identity.swift](../../apps/macos/Sources/RDXApp/Identity.swift).

Use the unsigned output to inspect the package and component manifest. It cannot run as a signed app. Staging does not install a host, grant permissions, or sign a release.

See [macOS host identity and permissions](../../docs/macos-host.md) for installation requirements. Run `python3 scripts/app/bundle.py --help` for packaging options.
