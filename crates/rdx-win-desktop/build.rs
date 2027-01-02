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
        let has_capture = std::env::var_os("CARGO_FEATURE_CAPTURE").is_some();
        let mut build = cc::Build::new();
        build
            .cpp(true)
            .file("native/firewall.cpp")
            .flag_if_supported("/std:c++17")
            .flag_if_supported("/EHsc");
        if has_capture {
            build
                .file("native/desktop.cpp")
                .file("native/cursor.cpp")
                .file("native/nvenc_encoder.cpp")
                .file("native/direct_encoder.cpp")
                .file("native/direct_support.cpp")
                .file("native/audio_loopback.cpp")
                .file("native/virtual_mic.cpp")
                .file("native/app_window.cpp")
                .file("native/window_capture.cpp");
            if std::env::var_os("CARGO_FEATURE_TEST_INPUT").is_some() {
                build.file("native/fixture.cpp");
            }
        }
        build.compile("rdx_win_desktop");
        for library in [
            "advapi32", "iphlpapi", "ole32", "oleaut32", "shell32", "uuid", "wbemuuid",
        ] {
            println!("cargo:rustc-link-lib={library}");
        }
        if has_capture {
            cc::Build::new()
                .file("native/capture_size.c")
                .flag_if_supported("/std:c11")
                .compile("rdx_win_capture_size");
            for library in [
                "d3d11",
                "dxgi",
                "user32",
                "gdi32",
                "wtsapi32",
                "shcore",
                "dwmapi",
                "version",
                "runtimeobject",
                "mfuuid",
                "strmiids",
                "wmcodecdspuuid",
            ] {
                println!("cargo:rustc-link-lib={library}");
            }
        }
    }
}
