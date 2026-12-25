// Modified for gpui-pre (snapshot of zed@f816e1f): the gpui sources it reads are vendored under `vendor/gpui`.
#![allow(clippy::disallowed_methods, reason = "build scripts are exempt")]

fn main() {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    apple_build::run();
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod apple_build {
    #[cfg(not(feature = "runtime_shaders"))]
    use std::ffi::OsString;
    use std::{
        env,
        path::{Path, PathBuf},
    };

    use cbindgen::Config;

    pub fn run() {
        let header_path = generate_shader_bindings();

        #[cfg(feature = "runtime_shaders")]
        emit_stitched_shaders(&header_path);
        #[cfg(not(feature = "runtime_shaders"))]
        compile_metal_shaders(&header_path);
    }

    fn generate_shader_bindings() -> PathBuf {
        let output_path = PathBuf::from(env::var("OUT_DIR").unwrap()).join("scene.h");

        let gpui_dir = find_gpui_crate_dir();

        let mut config = Config {
            include_guard: Some("SCENE_H".into()),
            language: cbindgen::Language::C,
            no_includes: true,
            ..Default::default()
        };
        config.export.include.extend([
            "Bounds".into(),
            "Corners".into(),
            "Edges".into(),
            "Size".into(),
            "Pixels".into(),
            "PointF".into(),
            "Hsla".into(),
            "ContentMask".into(),
            "Uniforms".into(),
            "AtlasTile".into(),
            "PathRasterizationInputIndex".into(),
            "PathVertex_ScaledPixels".into(),
            "PathRasterizationVertex".into(),
            "ShadowInputIndex".into(),
            "Shadow".into(),
            "QuadInputIndex".into(),
            "Underline".into(),
            "UnderlineInputIndex".into(),
            "Quad".into(),
            "BorderStyle".into(),
            "SpriteInputIndex".into(),
            "MonochromeSprite".into(),
            "PolychromeSprite".into(),
            "PathSprite".into(),
            "SurfaceInputIndex".into(),
            "SurfaceBounds".into(),
            "TransformationMatrix".into(),
        ]);
        config.no_includes = true;
        config.enumeration.prefix_with_name = true;

        let mut builder = cbindgen::Builder::new();

        let crate_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());

        // Source files from gpui that define types used in shaders
        let gpui_src_paths = [
            gpui_dir.join("src/scene.rs"),
            gpui_dir.join("src/geometry.rs"),
            gpui_dir.join("src/color.rs"),
            gpui_dir.join("src/window.rs"),
            gpui_dir.join("src/platform.rs"),
        ];

        // Source files from this crate
        let local_src_paths = [crate_dir.join("src/metal_renderer.rs")];

        for src_path in gpui_src_paths.iter().chain(local_src_paths.iter()) {
            println!("cargo:rerun-if-changed={}", src_path.display());
            builder = builder.with_src(src_path);
        }

        builder
            .with_config(config)
            .generate()
            .expect("Unable to generate bindings")
            .write_to_file(&output_path);

        output_path
    }

    /// Locate the gpui crate directory relative to this crate. Resolved at
    /// build-script runtime against this crate's manifest dir, so no checkout
    /// path is baked into a compiled artifact (which corgi rejects).
    fn find_gpui_crate_dir() -> PathBuf {
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("vendor/gpui")
    }

    /// To enable runtime compilation, we need to "stitch" the shaders file with the generated header
    /// so that it is self-contained.
    #[cfg(feature = "runtime_shaders")]
    fn emit_stitched_shaders(header_path: &Path) {
        fn stitch_header(header: &Path, shader_path: &Path) -> std::io::Result<PathBuf> {
            let header_contents = std::fs::read_to_string(header)?;
            let shader_contents = std::fs::read_to_string(shader_path)?;
            let stitched_contents = format!("{header_contents}\n{shader_contents}");
            let out_path =
                PathBuf::from(env::var("OUT_DIR").unwrap()).join("stitched_shaders.metal");
            std::fs::write(&out_path, stitched_contents)?;
            Ok(out_path)
        }
        let shader_source_path = "./src/shaders.metal";
        let shader_path = PathBuf::from(shader_source_path);
        stitch_header(header_path, &shader_path).unwrap();
        println!("cargo:rerun-if-changed={shader_source_path}");
    }

    #[cfg(not(feature = "runtime_shaders"))]
    fn compile_metal_shaders(header_path: &Path) {
        use std::process::{self, Command};

        println!("cargo:rerun-if-env-changed=SDKROOT");
        println!("cargo:rerun-if-env-changed=DEVELOPER_DIR");

        // Build scripts run on the host, so the target platform must come from
        // Cargo's environment rather than `cfg!`. The target environment, not the
        // target name, identifies simulators: `x86_64-apple-ios` has no `-sim` suffix.
        let target_os = env::var("CARGO_CFG_TARGET_OS")
            .expect("Cargo sets CARGO_CFG_TARGET_OS for build scripts");
        let target_env = env::var("CARGO_CFG_TARGET_ENV")
            .expect("Cargo sets CARGO_CFG_TARGET_ENV for build scripts");
        let (sdk, minimum_version_argument) = match (target_os.as_str(), target_env.as_str()) {
            ("macos", _) => ("macosx", "-mmacosx-version-min=12.0"),
            ("ios", "sim") => ("iphonesimulator", "-mios-simulator-version-min=15.0"),
            ("ios", "") => ("iphoneos", "-mios-version-min=15.0"),
            _ => {
                println!(
                    "cargo::error=unsupported Metal shader target: target_os={target_os}, target_env={target_env}"
                );
                process::exit(1);
            }
        };

        let sdk = if target_os == "macos" {
            env::var_os("SDKROOT").unwrap_or_else(|| OsString::from(sdk))
        } else {
            OsString::from(sdk)
        };

        let shader_path = "./src/shaders.metal";
        let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
        let air_output_path = out_dir.join("shaders.air");
        let metallib_output_path = out_dir.join("shaders.metallib");
        println!("cargo:rerun-if-changed={}", shader_path);

        // The metal compiler records the resolved absolute path of its input
        // unconditionally. Compile a copy staged in OUT_DIR so the recorded
        // location is the build's canonical output directory, never the
        // checkout (corgi rejects artifacts that embed the build path).
        let staged_shader_path = out_dir.join("shaders.metal");
        std::fs::copy(shader_path, &staged_shader_path).unwrap();

        // When targeting macOS 12+, both `metal` and `metallib` also record
        // their working directory in the metallib. Run them from OUT_DIR so
        // that path isn't the checkout either.
        //
        // RDX patch (packaging PK1): OUT_DIR is still in the Cargo target, under
        // the home folder of whoever built it, and the library is compiled into
        // the shipped binary (`include_bytes!` in `src/metal_renderer.rs`). The
        // compile records OUT_DIR in its debug information, so it is mapped to a
        // fixed name, as given and canonicalised. The linker always records its
        // working directory and its command line, so it runs on relative names in
        // a private directory of its own outside OUT_DIR (`link_metallib`).
        let mut out_dir_names = vec![out_dir.clone()];
        if let Ok(canonical) = std::fs::canonicalize(&out_dir) {
            if canonical != out_dir {
                out_dir_names.push(canonical);
            }
        }
        let mut compile = Command::new("xcrun");
        compile.current_dir(&out_dir).arg("-sdk").arg(&sdk).args([
            "metal",
            "-gline-tables-only",
            minimum_version_argument,
            "-MO",
        ]);
        for name in &out_dir_names {
            let mut map = OsString::from("-ffile-prefix-map=");
            map.push(name);
            map.push(format!("={SHADER_BUILD_NAME}"));
            compile.arg(map);
        }
        let output = compile
            .arg(format!("-fdebug-compilation-dir={SHADER_BUILD_NAME}"))
            .arg("-c")
            .arg(&staged_shader_path)
            .args(["-include", header_path.to_str().unwrap(), "-o"])
            .arg(&air_output_path)
            .output()
            .unwrap();

        if !output.status.success() {
            println!(
                "cargo::error=metal shader compilation failed:\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            process::exit(1);
        }

        if let Err(message) = link_metallib(&sdk, &air_output_path, &metallib_output_path) {
            println!("cargo::error={message}");
            process::exit(1);
        }

        // Nothing reads the .air intermediate after this point.
        std::fs::remove_file(&air_output_path).unwrap();
    }

    /// RDX patch (packaging PK1): the name the shader compile records in place of OUT_DIR.
    #[cfg(not(feature = "runtime_shaders"))]
    const SHADER_BUILD_NAME: &str = "/gpui-shaders";

    /// RDX patch (packaging PK1): links `air` into `metallib` in a new directory under the
    /// system's temporary folder, readable only by this account, on the relative names
    /// `shaders.air` and `shaders.metallib`, so the working directory and command line the
    /// linker records name neither OUT_DIR nor anything else in the Cargo target. The directory
    /// is created, never reused, and removed whether the link succeeded or not.
    #[cfg(not(feature = "runtime_shaders"))]
    fn link_metallib(sdk: &OsString, air: &Path, metallib: &Path) -> Result<(), String> {
        use std::os::unix::fs::DirBuilderExt;
        use std::time::{SystemTime, UNIX_EPOCH};

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let directory =
            env::temp_dir().join(format!("gpui-shaders-{}-{nanos}", std::process::id()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .map_err(|error| format!("metallib link directory could not be created: {error}"))?;
        let linked = link_in(&directory, sdk, air, metallib);
        let removed = std::fs::remove_dir_all(&directory)
            .map_err(|error| format!("metallib link directory could not be removed: {error}"));
        linked.and(removed)
    }

    #[cfg(not(feature = "runtime_shaders"))]
    fn link_in(
        directory: &Path,
        sdk: &OsString,
        air: &Path,
        metallib: &Path,
    ) -> Result<(), String> {
        use std::process::Command;

        std::fs::copy(air, directory.join("shaders.air"))
            .map_err(|error| format!("shaders.air could not be copied to link: {error}"))?;
        let output = Command::new("xcrun")
            .current_dir(directory)
            .arg("-sdk")
            .arg(sdk)
            .args(["metallib", "shaders.air", "-o", "shaders.metallib"])
            .output()
            .map_err(|error| format!("metallib could not be started: {error}"))?;
        if !output.status.success() {
            return Err(format!(
                "metallib compilation failed:\n{}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        std::fs::copy(directory.join("shaders.metallib"), metallib)
            .map_err(|error| format!("shaders.metallib could not be copied back: {error}"))?;
        Ok(())
    }
}
