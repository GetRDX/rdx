//! A release macOS host reads none of the development user defaults of Direct media
//! (docs/direct.md §2.7; the release review's L2): the preference that turns it on or off, the
//! fault and the encoder's three knobs. A development host reads each.
//!
//! The test runs itself again with every default set in the argument domain, which
//! `NSUserDefaults` reads before every other domain and which writes nothing, and asks the
//! native host code it links what it read. It has no libtest harness (`harness = false`), so
//! that the arguments reach that second run as they are. The channel is the build's, read as the
//! build script reads it: anything but `development`, and none, is a release build.

// The native host code of a development build calls the clipboard's setup functions, which this
// crate defines in Rust; nothing else here names the crate, so it is named for the linker.
#[cfg(target_os = "macos")]
extern crate rdx_clipboard as _;

#[cfg(target_os = "macos")]
fn main() {
    macos::main();
}

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::c_char;
    use std::process::Command;

    extern "C" {
        fn rdx_video_direct_media_allowed() -> i32;
        fn rdx_video_direct_media_fault(out: *mut c_char, capacity: usize) -> usize;
        fn rdx_direct_encoder_low_latency_rc_preference() -> i32;
        fn rdx_direct_encoder_cavlc_preference() -> i32;
        fn rdx_direct_encoder_companion_preference() -> i32;
    }

    const CHILD: &str = "RDX_DEVELOPMENT_DEFAULTS_CHILD";

    /// One run's defaults: every one set to a value a development host acts on, and
    /// `RDXDirectMedia` to `direct_media`.
    fn arguments(direct_media: &str) -> Vec<String> {
        [
            ("RDXDirectMedia", direct_media),
            ("RDXDirectMediaFault", "encoder_fail:5"),
            ("RDXDirectMediaLowLatencyRC", "YES"),
            ("RDXDirectEncoderCAVLC", "1"),
            ("RDXDirectEncoderCompanion", "1"),
        ]
        .into_iter()
        .flat_map(|(key, value)| [format!("-{key}"), value.to_owned()])
        .collect()
    }

    fn text(read: unsafe extern "C" fn(*mut c_char, usize) -> usize) -> String {
        let mut buffer = [0u8; 64];
        // SAFETY: the buffer is writable for its whole length, which is the capacity given.
        let length = unsafe { read(buffer.as_mut_ptr().cast(), buffer.len()) };
        String::from_utf8_lossy(&buffer[..length.min(buffer.len())]).into_owned()
    }

    /// What the native host read, one `name=value` line each.
    fn report() -> String {
        // SAFETY: none of them takes an argument; each reads the user defaults only.
        let numbers = unsafe {
            [
                ("direct_media", rdx_video_direct_media_allowed()),
                (
                    "low_latency_rc",
                    rdx_direct_encoder_low_latency_rc_preference(),
                ),
                ("cavlc", rdx_direct_encoder_cavlc_preference()),
                ("companion", rdx_direct_encoder_companion_preference()),
            ]
        };
        let mut lines: Vec<String> = numbers
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect();
        lines.push(format!("fault={}", text(rdx_video_direct_media_fault)));
        lines.join("\n")
    }

    fn run_with(direct_media: &str) -> String {
        let me = std::env::current_exe().expect("the test's own path");
        let output = Command::new(me)
            .args(arguments(direct_media))
            .env(CHILD, "1")
            .output()
            .expect("the test runs itself");
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).expect("a UTF-8 report")
    }

    fn expected(is_development: bool, direct_media: &str) -> String {
        let read = |development: &str, release: &str| {
            if is_development {
                development.to_owned()
            } else {
                release.to_owned()
            }
        };
        let direct = if direct_media == "YES" { "1" } else { "0" };
        [
            format!("direct_media={}", read(direct, "0")),
            format!("low_latency_rc={}", read("1", "-1")),
            format!("cavlc={}", read("1", "-1")),
            format!("companion={}", read("1", "-1")),
            format!("fault={}", read("encoder_fail:5", "")),
        ]
        .join("\n")
    }

    pub fn main() {
        if std::env::var_os(CHILD).is_some() {
            print!("{}", report());
            return;
        }
        // Support `cargo nextest` test discovery (`--list --format terse` / `--ignored`) while
        // keeping `harness = false` so the re-executed child receives raw NSUserDefaults flags.
        if std::env::args().skip(1).any(|arg| arg == "--list") {
            if !std::env::args().skip(1).any(|arg| arg == "--ignored") {
                println!("development_defaults: test");
            }
            return;
        }
        let is_development = option_env!("RDX_BUILD_CHANNEL") == Some("development");
        for direct_media in ["YES", "NO"] {
            assert_eq!(
                run_with(direct_media),
                expected(is_development, direct_media),
                "RDXDirectMedia {direct_media}, development channel {is_development}"
            );
        }
        println!("development defaults: read on a development host only");
    }
}
