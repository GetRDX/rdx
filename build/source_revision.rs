// The commit a development build was made from, for every component that says which build it
// is: the CLI (`rdx --version`, `rdx update`) and the host (its answer to a build question).
// Each build script that needs it `include!`s this file and calls `emit_source_revision`, so
// that both read the revision the same way. Paths are spelled out in full, since the including
// script's own `use` lines are its own.

/// Sets `RDX_SOURCE_REVISION` (the commit, twelve hex digits) and `RDX_SOURCE_COMMITTED` (its
/// committer time in Unix seconds) for the crate being built. Both are empty outside the
/// development channel, and where Git gives no answer.
///
/// Non-publish CI builds may set `RDX_CI_SOURCE_REVISION` to twelve lowercase hexadecimal digits
/// (for example `000000000000`) to emit a fixed revision without reading `.git` or registering
/// `cargo:rerun-if-changed` on `.git/HEAD`, avoiding full recompilation and relinking on every
/// push. `RDX_CI_SOURCE_REVISION` is refused whenever `RDX_UPDATE_BASE_URL` is set so published
/// development builds always record the real Git commit.
fn emit_source_revision() {
    println!("cargo:rerun-if-env-changed=RDX_CI_SOURCE_REVISION");
    println!("cargo:rerun-if-env-changed=RDX_UPDATE_BASE_URL");
    let (revision, committed) =
        if std::env::var("RDX_BUILD_CHANNEL").as_deref() == Ok("development") {
            match ci_source_revision() {
                Some(revision) => (revision, String::new()),
                None => source_revision().unwrap_or_default(),
            }
        } else {
            Default::default()
        };
    println!("cargo:rustc-env=RDX_SOURCE_REVISION={revision}");
    // When that commit was made, in Unix seconds: a development build takes an update only
    // from a later commit. Empty where the revision is.
    println!("cargo:rustc-env=RDX_SOURCE_COMMITTED={committed}");
}

/// A CI-supplied fixed development revision, when `RDX_CI_SOURCE_REVISION` is set and non-empty.
fn ci_source_revision() -> Option<String> {
    let value = match std::env::var("RDX_CI_SOURCE_REVISION") {
        Ok(value) if !value.is_empty() => value,
        Ok(_) | Err(std::env::VarError::NotPresent) => return None,
        Err(std::env::VarError::NotUnicode(_)) => {
            panic!("RDX_CI_SOURCE_REVISION must be valid UTF-8");
        }
    };
    assert!(
        std::env::var_os("RDX_UPDATE_BASE_URL").is_none(),
        "RDX_CI_SOURCE_REVISION cannot be combined with RDX_UPDATE_BASE_URL: published builds must record the real Git commit"
    );
    let is_valid = value.len() == 12
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    assert!(
        is_valid,
        "RDX_CI_SOURCE_REVISION must be exactly twelve lowercase hexadecimal digits"
    );
    Some(value)
}

/// The checked-out commit, abbreviated to twelve hex digits (as build output directories name
/// it), with its committer time in Unix seconds (empty where Git gives none), and a rebuild
/// whenever it moves. None without Git or outside a Git checkout.
fn source_revision() -> Option<(String, String)> {
    let manifest = std::env::var("CARGO_MANIFEST_DIR").ok()?;
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&manifest)
            .args(args)
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
    };
    let revision = git(&["rev-parse", "--short=12", "HEAD"])?;
    let mut watched = vec!["HEAD".to_owned(), "packed-refs".to_owned()];
    watched.extend(git(&["symbolic-ref", "-q", "HEAD"]));
    for name in watched {
        // One `if let`, not two nested: the interface's workspace (edition 2024) includes this
        // file too, and its clippy would ask for a let chain, which edition 2021 cannot take.
        if let Some(path) = git(&["rev-parse", "--path-format=absolute", "--git-path", &name])
            .filter(|path| std::path::Path::new(path).exists())
        {
            println!("cargo:rerun-if-changed={path}");
        }
    }
    if !revision.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let committed = git(&["show", "-s", "--format=%ct", "HEAD"])
        .filter(|time| time.parse::<u64>().is_ok_and(|seconds| seconds > 0))
        .unwrap_or_default();
    Some((revision, committed))
}
