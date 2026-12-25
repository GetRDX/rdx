fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=native");
    // The capture size rules are rdx-host's one copy (the Windows Direct host design, §4.4).
    println!("cargo:rerun-if-changed=../rdx-host/native/capture_size_rules.h");
    // So is the H.264 level rule the Direct encoder holds its rate to (docs/direct.md §8.6).
    println!("cargo:rerun-if-changed=../rdx-host/native/capture_level.h");
    // Frozen IOCTL ABI shared with native/windows/virtmic (rdx_virtmic.sys).
    println!("cargo:rerun-if-changed=../../native/windows/virtmic/public_ioctl.h");
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        let mut build = cc::Build::new();
        build
            .cpp(true)
            .file("native/desktop.cpp")
            .file("native/cursor.cpp")
            .file("native/firewall.cpp")
            .file("native/nvenc_encoder.cpp")
            .file("native/direct_encoder.cpp")
            .file("native/direct_support.cpp")
            .file("native/audio_loopback.cpp")
            .file("native/virtual_mic.cpp")
            .file("native/app_window.cpp")
            .file("native/window_capture.cpp")
            .flag_if_supported("/std:c++17")
            .flag_if_supported("/EHsc");
        let has_fixture = std::env::var_os("CARGO_FEATURE_TEST_INPUT").is_some();
        if has_fixture {
            build.file("native/fixture.cpp");
        }
        build.compile("rdx_win_desktop");
        // Pure C with compound literals, which C++ does not have: compiled as C, on its own.
        cc::Build::new()
            .file("native/capture_size.c")
            .flag_if_supported("/std:c11")
            .compile("rdx_win_capture_size");
        println!("cargo:rustc-link-lib=d3d11");
        println!("cargo:rustc-link-lib=dxgi");
        println!("cargo:rustc-link-lib=user32");
        println!("cargo:rustc-link-lib=gdi32");
        println!("cargo:rustc-link-lib=wtsapi32");
        // GetDpiForMonitor, for the scale of each output a display list carries.
        println!("cargo:rustc-link-lib=shcore");
        // An application's window: its drawn frame and whether it is cloaked (app_window.cpp),
        // and the fixture's moving pattern, which waits for the compositor (DwmFlush).
        println!("cargo:rustc-link-lib=dwmapi");
        for library in [
            "advapi32",
            // The description in a program's version resource (app_window.cpp).
            "version",
            // Windows.Graphics.Capture's activation factories (window_capture.cpp).
            "runtimeobject",
            "ole32",
            "oleaut32",
            "iphlpapi",
            "shell32",
            "uuid",
            "wbemuuid",
            "mfuuid",
            "strmiids",
            "wmcodecdspuuid",
        ] {
            println!("cargo:rustc-link-lib={library}");
        }
    }
}
