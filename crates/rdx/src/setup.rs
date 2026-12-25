//! `RDX-Setup-windows-x64.exe` (feature `setup`): installs the self-contained RDX app for
//! this account, with no administrator prompt and nothing else to install
//! (`docs/superpowers/specs/2026-10-28-self-contained-app-design.md`, "What is published").
//!
//! It carries the app's folder archive (`RDX-App-windows-x64.zip`, the file `rdx update` of the
//! rdx bundled with the app also reads), compiled in from `RDX_SETUP_PAYLOAD` with its SHA-256
//! in `RDX_SETUP_PAYLOAD_SHA256`, and checks that digest before anything is written. It
//! unpacks the archive beside the app's folder in this account's own programs folder
//! (`%LOCALAPPDATA%\Programs\RDX`), asks a running copy of the app and of the interface to
//! end, puts each file in place (a file in use is renamed aside first, as `rdx update` does),
//! adds a Start menu shortcut to the interface and opens it. It changes nothing else: no
//! registry, no service, no firewall.
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(not(windows))]
fn main() {
    eprintln!("The RDX setup program runs on Windows only.");
    std::process::exit(2);
}

#[cfg(windows)]
fn main() {
    let outcome = windows::install();
    if let Err(error) = &outcome {
        windows::tell(&format!("RDX could not be installed.\n\n{error}"), true);
    }
    std::process::exit(i32::from(outcome.is_err()));
}

/// The relative path of an archive member, or None where it would leave the folder.
#[cfg_attr(not(windows), allow(dead_code))]
fn member_path(name: &[u8]) -> Option<std::path::PathBuf> {
    let text = std::str::from_utf8(name).ok()?;
    if text.starts_with(['/', '\\']) || text.contains([':', '\0']) {
        return None;
    }
    let parts: Vec<&str> = text
        .split(['/', '\\'])
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    (!parts.contains(&"..")).then(|| parts.iter().collect())
}

/// Whether the unpacked payload holds the programs an install needs: the app and the interface
/// beside it (what a launch opens). No bundled `rdx.exe` CLI is required.
#[cfg_attr(not(windows), allow(dead_code))]
fn payload_holds_programs(files: &[std::path::PathBuf]) -> bool {
    let holds = |name: &std::path::Path| files.iter().any(|file| file == name);
    let interface = rdx_control::interface::place_in_app(std::path::Path::new(""));
    holds(std::path::Path::new("rdx-app-windows.exe"))
        && interface.is_some_and(|interface| holds(&interface))
}

/// The static PowerShell command that makes the Start menu shortcut from environment variables
/// (`RDX_LNK`, `RDX_TARGET`, `RDX_WORKDIR`, `RDX_ICON`). Paths are passed through the
/// environment rather than interpolated into the script string so PowerShell never parses
/// special characters or Unicode quote equivalents inside a path.
#[cfg_attr(not(windows), allow(dead_code))]
const SHORTCUT_SCRIPT: &str = "$s = (New-Object -ComObject WScript.Shell).CreateShortcut($env:RDX_LNK); $s.TargetPath = $env:RDX_TARGET; $s.WorkingDirectory = $env:RDX_WORKDIR; $s.IconLocation = $env:RDX_ICON; $s.Save()";

/// The environment variables supplied to [`SHORTCUT_SCRIPT`] to make the Start menu shortcut
/// `link` to `target`, started from `folder`. The interface carries no icon of its own, so
/// the shortcut shows the first icon of `icon_program`, the app's.
#[cfg_attr(not(windows), allow(dead_code))]
fn shortcut_env(
    link: &std::path::Path,
    target: &std::path::Path,
    folder: &std::path::Path,
    icon_program: &std::path::Path,
) -> [(&'static str, std::ffi::OsString); 4] {
    let mut icon = icon_program.as_os_str().to_os_string();
    icon.push(",0");
    [
        ("RDX_LNK", link.as_os_str().to_os_string()),
        ("RDX_TARGET", target.as_os_str().to_os_string()),
        ("RDX_WORKDIR", folder.as_os_str().to_os_string()),
        ("RDX_ICON", icon),
    ]
}

#[cfg(windows)]
mod windows {
    use sha2::{Digest, Sha256};
    use std::{
        fs, io,
        io::Read,
        path::{Path, PathBuf},
        time::{Duration, Instant},
    };

    const PAYLOAD: &[u8] = include_bytes!(env!("RDX_SETUP_PAYLOAD"));
    const PAYLOAD_SHA256: &str = env!("RDX_SETUP_PAYLOAD_SHA256");
    const FOLDER: &str = "RDX";
    const APP: &str = "rdx-app-windows.exe";
    const SHORTCUT: &str = "RDX.lnk";
    const MAX_FILES: usize = 10_000;

    pub fn tell(text: &str, is_error: bool) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            MessageBoxW, MB_ICONERROR, MB_ICONINFORMATION, MB_OK,
        };
        let wide = |text: &str| text.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
        let (body, title) = (wide(text), wide("RDX Setup"));
        let icon = if is_error {
            MB_ICONERROR
        } else {
            MB_ICONINFORMATION
        };
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                body.as_ptr(),
                title.as_ptr(),
                MB_OK | icon,
            )
        };
    }

    pub fn install() -> Result<(), String> {
        let digest = format!("{:x}", Sha256::digest(PAYLOAD));
        if digest != PAYLOAD_SHA256 {
            return Err("This setup program is damaged. Download it again from getrdx.io.".into());
        }
        let programs = rdx_control::user_programs_folder().map_err(|error| {
            format!("This account's programs folder could not be found ({error}).")
        })?;
        fs::create_dir_all(&programs)
            .map_err(|error| format!("Could not make {} ({error}).", programs.display()))?;
        let app = programs.join(FOLDER);
        let stage = programs.join(format!(".RDX-setup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&stage);
        rdx_ops::update::create_windows_private_folder(&stage)
            .map_err(|error| format!("Could not make {} ({error}).", stage.display()))?;
        let new_dir = stage.join("new");
        rdx_ops::update::create_windows_private_folder(&new_dir)
            .map_err(|error| format!("Could not make {} ({error}).", new_dir.display()))?;
        let result = (|| {
            let files = unpack(&new_dir)?;
            if !super::payload_holds_programs(&files) {
                return Err(
                    "This setup program holds no RDX app. Download it again from getrdx.io."
                        .to_owned(),
                );
            }
            ask_running_programs_to_end(&app);
            // When `app` does not exist yet, `new_dir` already carries our private ACL so the
            // atomic rename puts `%LOCALAPPDATA%\Programs\RDX` in place with that private ACL.
            // When `app` already exists, swap atomically with 2-rename (falling back to
            // manifest-last file swap only on persistent external lock).
            rdx_ops::update::dir_swap::swap_directory_or_files(&new_dir, &app, &stage).map_err(
                |error| {
                    format!(
                        "Could not put RDX in {} ({}). Close RDX and run setup again.",
                        app.display(),
                        error.source
                    )
                },
            )?;
            Ok(())
        })();
        let _ = fs::remove_dir_all(&stage);
        result?;
        let interface = interface_program(&app)?;
        // A shortcut that could not be made leaves the app installed and opened.
        let _ = shortcut(&interface, &app.join(APP));
        rdx_windows_lifetime::windowless_command(&interface)
            .current_dir(&app)
            .spawn()
            .map_err(|error| {
                format!(
                    "RDX is installed in {}, but it did not open ({error}).",
                    app.display()
                )
            })?;
        Ok(())
    }

    /// The interface's program in the app folder `app`: what the shortcut and the launch open.
    fn interface_program(app: &Path) -> Result<PathBuf, String> {
        rdx_control::interface::place_in_app(app)
            .ok_or_else(|| "This setup program holds no RDX interface.".to_owned())
    }

    /// Writes every file of the payload under `into` and returns their relative paths. Every
    /// member is checked before anything is written.
    fn unpack(into: &Path) -> Result<Vec<PathBuf>, String> {
        let damaged = |error: &dyn std::fmt::Display| {
            format!(
                "This setup program could not be read ({error}). Download it again from getrdx.io."
            )
        };
        let mut archive =
            zip::ZipArchive::new(io::Cursor::new(PAYLOAD)).map_err(|error| damaged(&error))?;
        let mut files = Vec::new();
        for index in 0..archive.len() {
            let file = archive.by_index(index).map_err(|error| damaged(&error))?;
            let path = super::member_path(file.name_raw())
                .filter(|_| !file.is_symlink())
                .ok_or_else(|| damaged(&"a member leaves the folder"))?;
            if !file.is_dir() && !path.as_os_str().is_empty() {
                files.push(path);
            }
        }
        if files.len() > MAX_FILES {
            return Err(damaged(&"too many files"));
        }
        for index in 0..archive.len() {
            let mut file = archive.by_index(index).map_err(|error| damaged(&error))?;
            let Some(path) = super::member_path(file.name_raw()) else {
                continue;
            };
            if file.is_dir() || path.as_os_str().is_empty() {
                continue;
            }
            let target = into.join(&path);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|error| damaged(&error))?;
            }
            let mut out = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&target)
                .map_err(|error| damaged(&error))?;
            let size = file.size();
            let copied = io::copy(&mut (&mut file).take(size + 1), &mut out)
                .map_err(|error| damaged(&error))?;
            if copied != size {
                return Err(damaged(&"a file is not the size its header says"));
            }
        }
        Ok(files)
    }

    /// Asks the app and the interface already installed there to end, and waits a little for
    /// both. Each is asked by its own program from the installed folder: the interface ends
    /// only one of its own build, and a copy that is not installed is not asked.
    fn ask_running_programs_to_end(app: &Path) {
        let mut asks = vec![(app.join(APP), "--rdx-quit")];
        asks.extend(
            rdx_control::interface::place_in_app(app).map(|program| (program, "--ask-quit")),
        );
        let mut children: Vec<_> = asks
            .into_iter()
            .filter(|(program, _)| program.is_file())
            .filter_map(|(program, argument)| {
                rdx_windows_lifetime::windowless_command(program)
                    .arg(argument)
                    .spawn()
                    .ok()
            })
            .collect();
        if children.is_empty() {
            return;
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline
            && children
                .iter_mut()
                .any(|child| !matches!(child.try_wait(), Ok(Some(_))))
        {
            std::thread::sleep(Duration::from_millis(100));
        }
        // A question that is still open at the deadline ends here, and none is left behind.
        for child in &mut children {
            let _ = child.kill();
            let _ = child.wait();
        }
        // The programs take a moment to let their files go once they were asked.
        std::thread::sleep(Duration::from_secs(1));
    }

    /// A Start menu shortcut to the interface, made by the shell's own scripting object, with
    /// the app's icon.
    fn shortcut(interface: &Path, app: &Path) -> io::Result<()> {
        let start = known_start_menu()?;
        let link = start.join(SHORTCUT);
        let folder = app.parent().unwrap_or(app);
        let status = rdx_windows_lifetime::windowless_command(system_powershell()?)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                super::SHORTCUT_SCRIPT,
            ])
            .envs(super::shortcut_env(&link, interface, folder, app))
            .status()?;
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::other("the shortcut was not made"))
        }
    }

    fn known_start_menu() -> io::Result<PathBuf> {
        rdx_control::start_menu_programs_folder()
    }

    /// PowerShell from the system folder, never from `PATH`.
    fn system_powershell() -> io::Result<PathBuf> {
        let system = rdx_control::system_folder()?;
        Ok(system.join(r"WindowsPowerShell\v1.0\powershell.exe"))
    }
}

#[cfg(test)]
mod tests {
    use super::{member_path, payload_holds_programs, shortcut_env, SHORTCUT_SCRIPT};
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    #[test]
    fn a_member_is_taken_only_inside_the_folder() {
        assert_eq!(
            member_path(b"Components/a.tar.gz").as_deref(),
            Some(Path::new("Components/a.tar.gz"))
        );
        assert_eq!(
            member_path(b"./rdx.exe").as_deref(),
            Some(Path::new("rdx.exe"))
        );
        for refused in [&b"../x"[..], b"/x", b"\\x", b"C:x", b"a/../../x", b"\xff"] {
            assert_eq!(member_path(refused), None, "{refused:?}");
        }
    }

    /// The interface's relative place in a payload, as the setup program looks for it.
    fn interface_in_payload() -> PathBuf {
        rdx_control::interface::place_in_app(Path::new(""))
            .expect("this build's channel has an interface")
    }

    #[test]
    fn a_payload_is_installable_with_the_app_and_its_interface_without_rdx_exe() {
        let app = PathBuf::from("rdx-app-windows.exe");
        let interface = interface_in_payload();
        let component = PathBuf::from("rdx-component.json");
        assert!(payload_holds_programs(&[
            app.clone(),
            interface.clone(),
            component.clone()
        ]));
        for (missing, files) in [
            ("the interface", vec![app, component.clone()]),
            ("the app", vec![interface, component]),
        ] {
            assert!(
                !payload_holds_programs(&files),
                "a payload without {missing}"
            );
        }
    }

    #[test]
    fn the_shortcut_passes_paths_through_env_vars_to_a_static_script() {
        assert!(
            SHORTCUT_SCRIPT.contains("CreateShortcut($env:RDX_LNK)"),
            "{SHORTCUT_SCRIPT}"
        );
        assert!(
            SHORTCUT_SCRIPT.contains("$s.TargetPath = $env:RDX_TARGET;"),
            "{SHORTCUT_SCRIPT}"
        );
        assert!(
            SHORTCUT_SCRIPT.contains("$s.WorkingDirectory = $env:RDX_WORKDIR;"),
            "{SHORTCUT_SCRIPT}"
        );
        assert!(
            SHORTCUT_SCRIPT.contains("$s.IconLocation = $env:RDX_ICON;"),
            "{SHORTCUT_SCRIPT}"
        );
        let envs = shortcut_env(
            Path::new("/start/RDX.lnk"),
            Path::new("/o'app\u{2019}dir/interface"),
            Path::new("/o'app\u{2019}dir"),
            Path::new("/o'app\u{2019}dir/app-program"),
        );
        assert_eq!(
            envs,
            [
                ("RDX_LNK", OsString::from("/start/RDX.lnk")),
                ("RDX_TARGET", OsString::from("/o'app\u{2019}dir/interface")),
                ("RDX_WORKDIR", OsString::from("/o'app\u{2019}dir")),
                (
                    "RDX_ICON",
                    OsString::from("/o'app\u{2019}dir/app-program,0")
                ),
            ]
        );
    }
}
