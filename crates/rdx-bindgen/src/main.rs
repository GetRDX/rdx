//! The bindings generator for the viewer core's facade: UniFFI's own, in library mode. It
//! reads a library built with the `bindings` feature and writes Swift, which is build output
//! under `target/` and is never checked in. Linking the output into the macOS app's package
//! is `scripts/app_bindings.py`'s work, not this program's.

fn main() {
    uniffi::uniffi_bindgen_main();
}
