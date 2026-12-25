use crate::component::Component;
use rdx_control::{
    code_signing::{self, is_team_identifier},
    invalid, read_socket, write, Bootstrap, Message, StartupAction, StartupReport, CHANNEL,
    CONTROL_PROTOCOL, MEDIA_ABI, SESSION_PROTOCOL,
};
use serde::Deserialize;
use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    component: String,
    version: String,
    channel: String,
    architecture: String,
    control_protocol: u8,
    session_protocol: u8,
    #[serde(default, deserialize_with = "crate::component::version_field")]
    media_abi: Option<u8>,
    #[serde(default, deserialize_with = "crate::component::version_field")]
    owner_wire: Option<u8>,
    #[serde(default, deserialize_with = "crate::component::version_field")]
    direct_version: Option<u8>,
}

pub use crate::component::AppLookupError;

fn verification_error(component: Component, error: io::Error) -> io::Error {
    match component {
        Component::App => AppLookupError::Mismatch(error).into(),
        Component::Host => error,
    }
}

pub fn bundle(component: &str) -> io::Result<PathBuf> {
    let component = match component {
        "host" => Component::Host,
        "app" => Component::App,
        _ => return Err(invalid("unsupported installed component")),
    };
    bundle_component(component)
}

pub fn bundle_component(component: Component) -> io::Result<PathBuf> {
    #[cfg(feature = "in-app")]
    if component == Component::App {
        return Ok(crate::component::bundled_app()?.path().to_owned());
    }
    if CHANNEL == "release" || component == Component::App {
        return Ok(crate::component_install::existing_production(component)?
            .path()
            .to_owned());
    }
    let name = component.app_name()?;
    let path = rdx_control::account_home()?.join("Applications").join(name);
    validate_at(&path, component, None)?;
    Ok(path)
}

pub(crate) fn validate_at(
    path: &Path,
    component: Component,
    publisher: Option<(&str, &str)>,
) -> io::Result<()> {
    validate_manifest_at(path, component)?;
    verify_signature(path, component, publisher)?;
    if component == Component::Host {
        validate_permission_guide(&read_bounded_file(
            &path.join("Contents/Resources/rdx-permission-guide.json"),
            4096,
        )?)?;
    }
    Ok(())
}

/// The app an update of the rdx bundled with it downloaded, held to `validate_at`'s signature
/// rule and to a manifest of this channel and architecture that names the published
/// `version`. Its protocols are not compared with this build's: they are the new build's own,
/// which the rdx inside it speaks.
#[cfg(feature = "in-app")]
pub fn validate_new_app(path: &Path, version: &str) -> io::Result<()> {
    let manifest = read_manifest(path, Component::App)?;
    if manifest.component != Component::App.name()
        || manifest.channel != CHANNEL
        || manifest.version != version
        || manifest.architecture != std::env::consts::ARCH
    {
        return Err(verification_error(
            Component::App,
            invalid("the downloaded app is not the build the manifest names"),
        ));
    }
    verify_signature(path, Component::App, None)
}

/// The GPUI interface nested in an app an update of the rdx bundled with it downloaded
/// (`rdx_control::interface`): a bundle signed under the interface's own identifier of this
/// channel, by the channel's signature rule (`requirement_for`), and by the app's own team. The
/// app's own check already verifies it as nested code of the app's seal (`verify_signature`);
/// this holds it to its own identity as well, so a bundle signed as anything else is refused
/// even where the seal would take it.
#[cfg(feature = "in-app")]
pub fn validate_new_interface(app: &Path) -> io::Result<()> {
    let mismatch = |error| verification_error(Component::App, error);
    let place = rdx_control::interface::place_in_app(app)
        .ok_or_else(|| mismatch(invalid("this channel has no interface")))?;
    if !fs::symlink_metadata(&place)?.is_dir() {
        return Err(mismatch(invalid(
            "the downloaded app's interface is not a bundle",
        )));
    }
    let identifier = interface_identifier(CHANNEL);
    let requirement = requirement_for(CHANNEL, &identifier, RELEASE_TEAM_ID)?;
    signature_command(
        &place,
        Component::App,
        &["--verify", "--deep", "--strict", "-R", &requirement],
    )?;
    let read = |path: &Path| {
        let details = signature_command(path, Component::App, &["--display", "--verbose=4"])?;
        String::from_utf8(details).map_err(|_| mismatch(invalid("invalid signature metadata")))
    };
    interface_signature_matches(&read(app)?, &read(&place)?, CHANNEL, RELEASE_TEAM_ID)
        .map_err(mismatch)
}

/// The identifier the interface is signed with on `channel` (`scripts/app/bundle.py`,
/// `INTERFACE_IDENTITIES`).
#[cfg_attr(not(feature = "in-app"), allow(dead_code))]
fn interface_identifier(channel: &str) -> String {
    format!("dev.panicisreal.rdx.interface.{channel}")
}

/// Extracts the single valid 10-character Apple Team ID from `codesign --display` output,
/// rejecting missing, `"not set"`, duplicate, or malformed values.
fn single_team_identifier(details: &str) -> Option<&str> {
    let teams = details
        .lines()
        .filter_map(|line| line.strip_prefix("TeamIdentifier="))
        .collect::<Vec<_>>();
    match teams.as_slice() {
        [team] if is_team_identifier(team) => Some(*team),
        _ => None,
    }
}

/// Whether what codesign says of a nested interface (`interface`) is this channel's interface
/// signed by the team of the app it is in (`app`), each naming exactly one team.
#[cfg_attr(not(feature = "in-app"), allow(dead_code))]
fn interface_signature_matches(
    app: &str,
    interface: &str,
    channel: &str,
    release_team: Option<&str>,
) -> io::Result<()> {
    details_match(
        interface,
        channel,
        &interface_identifier(channel),
        release_team,
    )?;
    match (
        single_team_identifier(app),
        single_team_identifier(interface),
    ) {
        (Some(app), Some(interface)) if app == interface => Ok(()),
        _ => Err(invalid(
            "the downloaded app's interface is not signed by the app's team",
        )),
    }
}

pub(crate) fn validate_manifest_at(path: &Path, component: Component) -> io::Result<()> {
    let name = component.app_name()?;
    if !path.is_dir() {
        return Err(io::Error::new(io::ErrorKind::NotFound, format!("{name} is not installed in your Applications folder. Install the matching RDX components first.")));
    }
    let manifest = read_manifest(path, component)?;
    if manifest.component != component.name()
        || manifest.channel != CHANNEL
        || manifest.version != env!("CARGO_PKG_VERSION")
        || manifest.architecture != std::env::consts::ARCH
        || manifest.control_protocol != component.control_protocol()
        || manifest.session_protocol != SESSION_PROTOCOL
        || !match component {
            Component::Host => {
                manifest.media_abi == Some(MEDIA_ABI)
                    && manifest.owner_wire.is_none()
                    && manifest.direct_version.is_none()
            }
            Component::App => {
                manifest.media_abi.is_none()
                    && manifest.owner_wire == Some(rdx_control::client_owner::wire::PROTOCOL)
                    && manifest.direct_version == Some(crate::component::APP_DIRECT_VERSION)
            }
        }
    {
        return Err(verification_error(component, invalid(
            "installed RDX component is incompatible with this CLI. Update the matching RDX component before launching.",
        )));
    }
    Ok(())
}

/// Apple Team ID of the release publisher, fixed when the release CLI is compiled so no
/// file or environment on the user's Mac can change who is trusted.
const RELEASE_TEAM_ID: Option<&str> = option_env!("RDX_RELEASE_TEAM_ID");
const DEVELOPER_ID_CA_OID: &str = "1.2.840.113635.100.6.2.6";
const DEVELOPER_ID_APPLICATION_OID: &str = "1.2.840.113635.100.6.1.13";

fn bundle_identifier(component: Component, channel: &str) -> String {
    format!("dev.panicisreal.rdx.{}.{channel}", component.name())
}

/// The development channel deliberately has no team pin: local Apple Development
/// certificates rotate, and continuity with the installed app is enforced separately by
/// `require_continuity` when updating. A published development build is signed with a
/// Developer ID, and its CLI's compiled pins name that publisher's requirement and team. The release channel pins the exact identifier, the
/// Developer ID certificate chain markers, and the publisher's Team ID.
fn signing_requirement(
    channel: &str,
    component: Component,
    release_team: Option<&str>,
) -> io::Result<String> {
    requirement_for(
        channel,
        &bundle_identifier(component, channel),
        release_team,
    )
}

/// [`signing_requirement`] for the code signed as `identifier`.
fn requirement_for(
    channel: &str,
    identifier: &str,
    release_team: Option<&str>,
) -> io::Result<String> {
    match channel {
        "development" => Ok(format!(
            "=identifier \"{identifier}\" and anchor apple generic"
        )),
        "release" => {
            let team = release_team
                .filter(|team| is_team_identifier(team))
                .ok_or_else(|| {
                    invalid("this RDX build has no release publisher to verify against")
                })?;
            Ok(format!(
                "=identifier \"{identifier}\" and anchor apple generic and certificate 1[field.{DEVELOPER_ID_CA_OID}] and certificate leaf[field.{DEVELOPER_ID_APPLICATION_OID}] and certificate leaf[subject.OU] = \"{team}\""
            ))
        }
        _ => Err(invalid("unsupported signature channel")),
    }
}

/// Cross-checks `codesign --display` output against the channel, independently of the
/// requirement evaluation, so a certificate of the wrong kind or team never passes.
fn check_signature_details(
    details: &str,
    channel: &str,
    component: Component,
    release_team: Option<&str>,
) -> io::Result<()> {
    details_match(
        details,
        channel,
        &bundle_identifier(component, channel),
        release_team,
    )
}

/// [`check_signature_details`] for the code signed as `identifier`.
fn details_match(
    details: &str,
    channel: &str,
    identifier: &str,
    release_team: Option<&str>,
) -> io::Result<()> {
    // Development builds made on a developer's Mac are signed with Apple Development, the
    // published ones with Developer ID; a release only ever with Developer ID.
    let prefixes: &[&str] = match channel {
        "development" => &["Apple Development:", "Developer ID Application:"],
        "release" => &["Developer ID Application:"],
        _ => return Err(invalid("unsupported signature channel")),
    };
    let field = |name: &str| {
        details
            .lines()
            .filter_map(|line| line.strip_prefix(name))
            .collect::<Vec<_>>()
    };
    if field("Identifier=") != [identifier] {
        return Err(invalid(
            "installed component identifier does not match its channel",
        ));
    }
    if !field("Authority=")
        .first()
        .is_some_and(|authority| prefixes.iter().any(|prefix| authority.starts_with(prefix)))
    {
        return Err(invalid(
            "installed component signing identity does not match its channel",
        ));
    }
    if channel == "release" && field("TeamIdentifier=") != [release_team.unwrap_or_default()] {
        return Err(invalid(
            "installed component publisher does not match this release",
        ));
    }
    Ok(())
}

fn verify_signature(
    path: &Path,
    component: Component,
    publisher: Option<(&str, &str)>,
) -> io::Result<()> {
    let requirement = signing_requirement(CHANNEL, component, RELEASE_TEAM_ID)?;
    // `--deep` verifies the code nested in the bundle too, the interface in `Contents/Helpers`
    // included, and the bundle's seal records each nested bundle by its own designated
    // requirement, so a nested bundle replaced after signing breaks the app's seal.
    signature_command(
        path,
        component,
        &["--verify", "--deep", "--strict", "-R", &requirement],
    )?;
    if let Some((publisher_requirement, _)) = publisher {
        signature_command(
            path,
            component,
            &[
                "--verify",
                "--deep",
                "--strict",
                "-R",
                publisher_requirement,
            ],
        )?;
    }
    let details = signature_command(path, component, &["--display", "--verbose=4"])?;
    let details = String::from_utf8(details)
        .map_err(|_| verification_error(component, invalid("invalid signature metadata")))?;
    check_signature_details(&details, CHANNEL, component, RELEASE_TEAM_ID)
        .map_err(|error| verification_error(component, error))?;
    if let Some((_, team)) = publisher {
        let teams = details
            .lines()
            .filter_map(|line| line.strip_prefix("TeamIdentifier="))
            .collect::<Vec<_>>();
        if teams.as_slice() != [team] {
            return Err(verification_error(
                component,
                invalid("installed component publisher does not match the catalog"),
            ));
        }
    }
    Ok(())
}

fn signature_command(bundle: &Path, component: Component, args: &[&str]) -> io::Result<Vec<u8>> {
    let (status, bytes) = run_codesign(bundle, args)?;
    if !status.success() {
        return Err(verification_error(
            component,
            invalid("installed component signature verification failed"),
        ));
    }
    Ok(bytes)
}

fn verify_signed_driver_details(path: &Path, bundle_id: &str) -> io::Result<String> {
    let requirement = requirement_for(CHANNEL, bundle_id, RELEASE_TEAM_ID)?;
    let (status, _) = run_codesign(
        path,
        &["--verify", "--deep", "--strict", "-R", &requirement],
    )?;
    if !status.success() {
        return Err(invalid("microphone driver signature verification failed"));
    }
    let (status, details) = run_codesign(path, &["--display", "--verbose=4"])?;
    if !status.success() {
        return Err(invalid("microphone driver signature metadata unavailable"));
    }
    let details = String::from_utf8(details)
        .map_err(|_| invalid("invalid microphone driver signature metadata"))?;
    details_match(&details, CHANNEL, bundle_id, RELEASE_TEAM_ID)?;
    Ok(details)
}

/// Verifies a macOS CoreAudio HAL `.driver` bundle at `path` against this channel's signing
/// rule, bundle identifier `bundle_id`, and the zero-entitlement invariant
/// (`ALLOWED_ENTITLEMENTS["driver"] = {}`). Strictly read-only; never prompts.
pub fn verify_driver_signature(path: &Path, bundle_id: &str) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_dir() {
        return Err(invalid("microphone driver is not a bundle directory"));
    }
    match CHANNEL {
        "release" | "development" => {
            verify_signed_driver_details(path, bundle_id)?;
        }
        "adhoc" => {
            let (status, _) = run_codesign(path, &["--verify", "--deep", "--strict"])?;
            if !status.success() {
                return Err(invalid("microphone driver signature verification failed"));
            }
            let (status, details) = run_codesign(path, &["--display", "--verbose=4"])?;
            if !status.success() {
                return Err(invalid("microphone driver signature metadata unavailable"));
            }
            let details = String::from_utf8(details)
                .map_err(|_| invalid("invalid microphone driver signature metadata"))?;
            let identifiers: Vec<&str> = details
                .lines()
                .filter_map(|line| line.strip_prefix("Identifier="))
                .collect();
            if identifiers != [bundle_id] {
                return Err(invalid(
                    "microphone driver identifier does not match its channel",
                ));
            }
        }
        _ => return Err(invalid("unsupported microphone driver channel")),
    }
    verify_no_entitlements(path)
}

/// Verifies a bundled macOS CoreAudio HAL `.driver` before elevated installation and returns
/// the pinned `codesign -R` designated requirement that the elevated `root` script must
/// re-verify on the root-owned staged copy before swapping it into `/Library/Audio/Plug-Ins/HAL`.
/// Fails closed on `"adhoc"` and unknown channels so elevated installation never runs with an
/// identifier-only requirement.
pub(crate) fn verify_driver_for_install(
    path: &Path,
    bundle_id: &str,
) -> io::Result<crate::host_mic::MacosDriverRequirement> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_dir() {
        return Err(invalid("microphone driver is not a bundle directory"));
    }
    if !matches!(CHANNEL, "release" | "development") {
        return Err(invalid("unsupported microphone driver channel"));
    }
    let details = verify_signed_driver_details(path, bundle_id)?;
    verify_no_entitlements(path)?;
    let verified_team = single_team_identifier(&details);
    crate::host_mic::macos_driver_requirement(CHANNEL, bundle_id, RELEASE_TEAM_ID, verified_team)
        .map_err(invalid)
}

/// Ensures `bundle` carries zero entitlements (`codesign -d --entitlements - --xml` prints no
/// `<key>` element and emits only `Executable=...` lines on stderr, matching
/// `scripts/release/rc_verify.py`). `AudioServerPlugIn` `.driver` bundles must never carry
/// entitlements.
fn verify_no_entitlements(bundle: &Path) -> io::Result<()> {
    let (status, stdout, stderr) =
        run_codesign_streams(bundle, &["-d", "--entitlements", "-", "--xml"], true)?;
    if !status.success() || !entitlements_stderr_ok(&String::from_utf8_lossy(&stderr)) {
        return Err(invalid(
            "microphone driver entitlements could not be inspected",
        ));
    }
    let text = String::from_utf8_lossy(&stdout);
    if entitlements_has_keys(&text) {
        return Err(invalid("microphone driver must carry zero entitlements"));
    }
    Ok(())
}

fn entitlements_has_keys(plist: &str) -> bool {
    plist.contains("<key>")
}

fn entitlements_stderr_ok(stderr: &str) -> bool {
    let mut lines = stderr
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    lines
        .next()
        .is_some_and(|line| line.starts_with("Executable="))
        && lines.all(|line| line.starts_with("Executable="))
}

fn spawn_bounded_reader(
    stream: impl Read + Send + 'static,
) -> thread::JoinHandle<io::Result<Vec<u8>>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        stream.take(16384).read_to_end(&mut bytes).map(|_| bytes)
    })
}

/// Runs codesign on `bundle` within its deadline and returns how it exited and what it wrote
/// to its standard error, where it reports.
fn run_codesign(bundle: &Path, args: &[&str]) -> io::Result<(std::process::ExitStatus, Vec<u8>)> {
    let (status, _, stderr) = run_codesign_streams(bundle, args, false)?;
    Ok((status, stderr))
}

fn run_codesign_streams(
    bundle: &Path,
    args: &[&str],
    capture_stdout: bool,
) -> io::Result<(std::process::ExitStatus, Vec<u8>, Vec<u8>)> {
    let mut child = Command::new("/usr/bin/codesign")
        .args(args)
        .arg(bundle)
        .stdin(Stdio::null())
        .stdout(if capture_stdout {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout_reader = if capture_stdout {
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| invalid("entitlements output unavailable"))?;
        Some(spawn_bounded_reader(stdout))
    } else {
        None
    };
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| invalid("signature output unavailable"))?;
    let stderr_reader = spawn_bounded_reader(stderr);
    let deadline = Instant::now() + Duration::from_secs(10);
    let outcome = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                break Err(invalid(
                    "installed component signature verification timed out",
                ))
            }
            Err(error) => break Err(error),
        }
    };
    if outcome.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let stdout = match stdout_reader {
        Some(reader) => reader
            .join()
            .map_err(|_| invalid("entitlements output reader failed"))??,
        None => Vec::new(),
    };
    let stderr = stderr_reader
        .join()
        .map_err(|_| invalid("signature output reader failed"))??;
    Ok((outcome?, stdout, stderr))
}

/// Launches the host at `bundle` in the background for a CLI's bootstrap.
pub fn launch(bundle: &Path, bootstrap: &Bootstrap) -> io::Result<()> {
    launch_action(bundle, bootstrap, "public-host")
}

pub fn launch_resume(bundle: &Path, bootstrap: &Bootstrap) -> io::Result<()> {
    validate_at(bundle, Component::Host, None)?;
    launch_action(bundle, bootstrap, "public-host-resume")
}

pub fn launch_startup_control(bundle: &Path, bootstrap: &Bootstrap) -> io::Result<()> {
    launch_action(bundle, bootstrap, "startup-control")
}

/// The command that launches the RDX app at `bundle` for a CLI's bootstrap through
/// LaunchServices, as [`launch`] launches the host, and then waits for it: `/usr/bin/open -W`
/// ends when the launched process ends. It says 0 for any end, a crash included, and fails
/// only where it could not launch the app. It ends the app when it gets SIGINT or SIGQUIT,
/// so the caller runs it out of the terminal's process group; SIGKILL ends `open` alone.
pub fn watched_app_command(bundle: &Path, bootstrap: &Bootstrap) -> Command {
    open_command(bundle, bootstrap, "--rdx-public", &["-W", "-n"])
}

fn open_command(bundle: &Path, bootstrap: &Bootstrap, action: &str, options: &[&str]) -> Command {
    let mut command = Command::new("/usr/bin/open");
    command
        .args(options)
        .arg("-a")
        .arg(bundle)
        .arg("--args")
        .arg(action)
        .arg(&bootstrap.path)
        .arg(&bootstrap.nonce);
    command
}

fn launch_action(bundle: &Path, bootstrap: &Bootstrap, action: &str) -> io::Result<()> {
    let mut child = open_command(bundle, bootstrap, action, &["-n", "-g"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait()? {
            return if status.success() {
                Ok(())
            } else {
                Err(invalid("installed app launch failed"))
            };
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(invalid("installed app launch timed out"));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// How long the startup controller is given to answer `action`. Reading the registration
/// is one question to macOS and one to a running host, and it is asked by a command that
/// only reads. Every other action stops or starts a host and waits for it, for which the
/// controller gives itself 180 seconds.
fn reply_limit(action: StartupAction) -> Duration {
    use StartupAction::{Detach, Inspect, Install, Reset, Stop, Uninstall};
    match action {
        Inspect => Duration::from_secs(10),
        Install | Stop | Uninstall | Reset | Detach => Duration::from_secs(190),
    }
}

/// How long the startup controller is given to take this build's bootstrap before it is
/// launched once more with one where a build from before `rdx_control::runtime_dir`'s rule
/// looks (`startup_controller`). Such a controller refuses this build's at once.
const EARLIER_BUILD_PROBE: Duration = Duration::from_secs(3);

/// Asks the startup controller of the host at `bundle` to carry out `action`, and returns
/// what it reports.
pub fn startup_operation(bundle: &Path, action: StartupAction) -> io::Result<StartupReport> {
    let (mut stream, bootstrap) = startup_controller(bundle)?;
    match read_socket(&mut stream, Duration::from_secs(5))? {
        Message::StartupHello { nonce } if nonce == bootstrap.nonce => (),
        _ => return Err(invalid("startup controller identity mismatch")),
    }
    write(
        &mut stream,
        Message::StartupRequest {
            nonce: bootstrap.nonce.clone(),
            action,
        },
    )?;
    match read_socket(&mut stream, reply_limit(action))? {
        Message::StartupResult { nonce, report } if nonce == bootstrap.nonce => Ok(report),
        Message::Error { code } => Err(invalid(&code)),
        _ => Err(invalid("invalid startup controller response")),
    }
}

/// Launches the startup controller of the host at `bundle` and returns its connection, with
/// the bootstrap it took. A controller takes a bootstrap only in its own build's runtime
/// directory and refuses any other before it connects or does anything. One of a host that
/// a build from before `rdx_control::runtime_dir`'s rule installed looks only in
/// `/tmp/rdx-<euid>-<channel>` (`Bootstrap::for_earlier_build`): where no controller has taken
/// this build's bootstrap within `EARLIER_BUILD_PROBE`, it is launched once more with one
/// there, and whichever is taken first, within the same 15 seconds, is the one asked. At most
/// one is: each build's controller refuses the other's. Transitional, as
/// `crate::earlier_host`, and asked of nothing else: a controller that takes neither is not
/// heard, and its answer is not guessed.
fn startup_controller(bundle: &Path) -> io::Result<(std::os::unix::net::UnixStream, Bootstrap)> {
    let current = Bootstrap::new()?;
    launch_startup_control(bundle, &current)?;
    let launched = Instant::now();
    let deadline = launched + Duration::from_secs(15);
    match current.accept(launched + EARLIER_BUILD_PROBE) {
        Err(error) if error.kind() == io::ErrorKind::TimedOut => (),
        taken => return taken.map(|stream| (stream, current)),
    }
    let earlier = match Bootstrap::for_earlier_build() {
        Ok(earlier) => earlier,
        Err(refused) => return taken_late(current, deadline, &refused),
    };
    launch_startup_control(bundle, &earlier)?;
    let (index, stream) = Bootstrap::accept_any(&[&current, &earlier], deadline)?;
    Ok((stream, if index == 0 { current } else { earlier }))
}

/// Where no bootstrap can be made for an earlier build, a controller of this build that is slow
/// to start may still take its own, until `deadline`.
fn taken_late(
    current: Bootstrap,
    deadline: Instant,
    refused: &io::Error,
) -> io::Result<(std::os::unix::net::UnixStream, Bootstrap)> {
    match current.accept(deadline) {
        Ok(stream) => Ok((stream, current)),
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!("{error}; the runtime directory of earlier builds was refused: {refused}"),
        )),
    }
}

pub enum ShutdownHost {
    Current(PathBuf),
    Mismatched(MismatchedHost),
    Absent,
}

/// Launch compatibility is not required to stop a host; identity and the local protocol are.
#[derive(Deserialize)]
pub(crate) struct ManifestProfile {
    component: String,
    pub(crate) version: String,
    channel: String,
    architecture: String,
    pub(crate) control_protocol: u8,
    pub(crate) session_protocol: u8,
    pub(crate) media_abi: u8,
}

#[derive(Debug, PartialEq, Eq)]
enum ShutdownProfile {
    Current,
    Mismatched,
}

fn classify_shutdown(
    bytes: &[u8],
    channel: &str,
    architecture: &str,
) -> io::Result<ShutdownProfile> {
    let profile: ManifestProfile = serde_json::from_slice(bytes)?;
    if profile.component != "host"
        || profile.channel != channel
        || profile.architecture != architecture
    {
        return Err(invalid(
            "the installed host belongs to another channel or architecture",
        ));
    }
    if profile.control_protocol != CONTROL_PROTOCOL {
        return Err(invalid(&format!(
            "The installed host uses local control protocol {}, but this CLI uses {CONTROL_PROTOCOL}. Stop it with the RDX CLI that installed it, or quit RDX Host from its menu.",
            profile.control_protocol
        )));
    }
    let is_current = serde_json::from_slice::<Manifest>(bytes).is_ok_and(|manifest| {
        manifest.version == env!("CARGO_PKG_VERSION")
            && manifest.session_protocol == SESSION_PROTOCOL
            && manifest.media_abi == Some(MEDIA_ABI)
            && manifest.owner_wire.is_none()
            && manifest.direct_version.is_none()
    });
    Ok(if is_current {
        ShutdownProfile::Current
    } else {
        ShutdownProfile::Mismatched
    })
}

pub struct MismatchedHost {
    path: PathBuf,
    profile: ManifestProfile,
}

impl MismatchedHost {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn notice(&self) -> String {
        format!(
            "The installed host (version {}, session {}, media ABI {}) does not match this CLI (version {}, session {SESSION_PROTOCOL}, media ABI {MEDIA_ABI}). Using its compatible control-{CONTROL_PROTOCOL} shutdown path.",
            self.profile.version,
            self.profile.session_protocol,
            self.profile.media_abi,
            env!("CARGO_PKG_VERSION"),
        )
    }

    /// Accepts only a same-user peer whose running code satisfies the installed
    /// bundle's designated requirement.
    pub fn verify_peer(&self, stream: &std::os::unix::net::UnixStream) -> io::Result<()> {
        rdx_control::same_user(stream)?;
        code_signing::peer_meets_installed(&self.path, &code_signing::audit_token(stream)?)
    }
}

pub fn host_for_shutdown() -> io::Result<ShutdownHost> {
    shutdown_host_at(
        rdx_control::account_home()?
            .join("Applications")
            .join(Component::Host.app_name()?),
    )
}

fn shutdown_host_at(path: PathBuf) -> io::Result<ShutdownHost> {
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(ShutdownHost::Absent),
        Err(error) => return Err(error),
        Ok(_) => (),
    }
    let bytes = read_manifest_bytes(&path)?;
    if classify_shutdown(&bytes, CHANNEL, std::env::consts::ARCH)? == ShutdownProfile::Current {
        validate_at(&path, Component::Host, None)?;
        return Ok(ShutdownHost::Current(path));
    }
    let profile = owned_profile(&path, Component::Host, None)?;
    Ok(ShutdownHost::Mismatched(MismatchedHost { path, profile }))
}

/// Keeps macOS permission grants attached: an update must satisfy the full designated
/// requirement of the app it replaces, not only the catalog publisher requirement.
pub(crate) fn require_continuity(previous: &Path, candidate: &Path) -> io::Result<()> {
    code_signing::continuity(previous, candidate)
}

/// Whether `error` says another identity signed the component, and nothing else went wrong:
/// a candidate that does not satisfy the installed app's designated requirement, or an
/// installed app that does not satisfy its publisher's.
pub(crate) fn is_another_signer(error: &io::Error) -> bool {
    code_signing::is_another_signer(error)
}

/// Whether the installed component at `path` is this channel's, validly signed, but not by
/// `publisher` (its requirement and team). One that is not this channel's validly signed
/// component is not another publisher's either; a check that could not be made is an error.
pub(crate) fn signed_by_another_publisher(
    path: &Path,
    component: Component,
    (requirement, team): (&str, &str),
) -> io::Result<bool> {
    if owned_component_profile(path, component, None).is_err() {
        return Ok(false);
    }
    if !satisfies_requirement(path, component, requirement)? {
        return Ok(true);
    }
    let details = signature_command(path, component, &["--display", "--verbose=4"])?;
    let teams = String::from_utf8_lossy(&details)
        .lines()
        .filter_map(|line| line.strip_prefix("TeamIdentifier="))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    Ok(teams != [team])
}

/// Whether the component at `path` satisfies `requirement`: codesign says so by its exit
/// status, and any other failure (a broken seal, a timeout, an absent bundle) is an error.
fn satisfies_requirement(path: &Path, component: Component, requirement: &str) -> io::Result<bool> {
    const REQUIREMENT_UNSATISFIED: i32 = 3;
    let (status, _) = run_codesign(path, &["--verify", "--deep", "--strict", "-R", requirement])?;
    match status.code() {
        Some(0) => Ok(true),
        Some(REQUIREMENT_UNSATISFIED) => Ok(false),
        _ => Err(verification_error(
            component,
            invalid("installed component signature verification failed"),
        )),
    }
}

/// Every version an installed component's manifest gives, read as leniently as
/// `ManifestProfile`: a component of an earlier version may lack a field this one has.
#[derive(Deserialize)]
struct OwnedManifest {
    component: String,
    version: String,
    channel: String,
    architecture: String,
    control_protocol: u8,
    session_protocol: u8,
    #[serde(default, deserialize_with = "crate::component::version_field")]
    media_abi: Option<u8>,
    #[serde(default, deserialize_with = "crate::component::version_field")]
    owner_wire: Option<u8>,
    #[serde(default, deserialize_with = "crate::component::version_field")]
    direct_version: Option<u8>,
}

/// `owned_profile` for any component, the app included: what an update compares with its pin
/// before it may replace the component.
pub(crate) fn owned_component_profile(
    path: &Path,
    component: Component,
    publisher: Option<(&str, &str)>,
) -> io::Result<crate::component_install::ComponentProfile> {
    let manifest: OwnedManifest = serde_json::from_slice(&read_manifest_bytes(path)?)?;
    if manifest.component != component.name()
        || manifest.channel != CHANNEL
        || manifest.architecture != std::env::consts::ARCH
    {
        return Err(invalid(
            "installed component identity does not match this CLI",
        ));
    }
    verify_signature(path, component, publisher)?;
    Ok(crate::component_install::ComponentProfile {
        version: manifest.version,
        control_protocol: manifest.control_protocol,
        session_protocol: manifest.session_protocol,
        media_abi: manifest.media_abi,
        owner_wire: manifest.owner_wire,
        direct_version: manifest.direct_version,
    })
}

/// A host set to start at sign-in is not replaced: its sign-in job would go on naming a
/// bundle that changed under it. As `scripts/update_macos_host.py` does, the installed host
/// is asked, and only one that says it is not registered may be replaced. A host that cannot
/// start at sign-in is never registered; one that cannot be asked is not known to be free.
pub(crate) fn require_no_sign_in(bundle: &Path) -> io::Result<()> {
    use rdx_control::StartupRegistration::{NotFound, NotRegistered};
    let unread = |error: io::Error| {
        io::Error::other(format!(
            "destination_conflict: whether RDX Host is set to start at sign-in could not be read: {error}"
        ))
    };
    if rdx_control::startup_capability(bundle, CHANNEL)
        .map_err(unread)?
        .is_none()
    {
        return Ok(());
    }
    match startup_operation(bundle, StartupAction::Inspect)
        .map_err(unread)?
        .registration
    {
        NotRegistered | NotFound => Ok(()),
        _ => Err(io::Error::other(SIGN_IN_REFUSAL)),
    }
}

/// What `require_no_sign_in` refuses a registered host with. A host start reads it
/// (`is_sign_in_refusal`), removes the registration with the installed host's own startup
/// controller, replaces the host and registers it again, so nobody types the command it names.
const SIGN_IN_REFUSAL: &str = "destination_conflict: RDX Host is set to start at sign-in: run rdx host --daemon-remove before updating it, then rdx host --daemon again";

/// Whether `error` is the refusal of a host that is set to start at sign-in, and nothing else.
pub fn is_sign_in_refusal(error: &io::Error) -> bool {
    error.to_string() == SIGN_IN_REFUSAL
}

/// Whether `error` is the refusal to replace the host because one runs, and nothing else.
pub fn is_host_in_use(error: &io::Error) -> bool {
    crate::component_install::is_host_in_use(error)
}

/// Verifies that `path` is this channel's signed RDX component, whatever its version.
pub(crate) fn owned_profile(
    path: &Path,
    component: Component,
    publisher: Option<(&str, &str)>,
) -> io::Result<ManifestProfile> {
    let profile: ManifestProfile = serde_json::from_slice(&read_manifest_bytes(path)?)?;
    if profile.component != component.name()
        || profile.channel != CHANNEL
        || profile.architecture != std::env::consts::ARCH
    {
        return Err(invalid(
            "installed component identity does not match this CLI",
        ));
    }
    verify_signature(path, component, publisher)?;
    Ok(profile)
}

fn read_bounded_file(path: &Path, maximum: u64) -> io::Result<Vec<u8>> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid("component resource is not a regular file"));
    }
    let mut bytes = Vec::new();
    file.take(maximum + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > maximum {
        return Err(invalid("component resource too large"));
    }
    Ok(bytes)
}

fn read_manifest_bytes(path: &Path) -> io::Result<Vec<u8>> {
    read_bounded_file(&path.join("Contents/Resources/rdx-component.json"), 16384)
}

fn read_manifest(path: &Path, component: Component) -> io::Result<Manifest> {
    serde_json::from_slice(&read_manifest_bytes(path)?)
        .map_err(|error| verification_error(component, error.into()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PermissionGuideCapability {
    schema_version: u8,
    guide_api: u8,
    restart_once: bool,
    control_protocol: u8,
}

fn validate_permission_guide(bytes: &[u8]) -> io::Result<()> {
    let guide: PermissionGuideCapability = serde_json::from_slice(bytes)?;
    if guide.schema_version != 1
        || guide.guide_api != 1
        || !guide.restart_once
        || guide.control_protocol != CONTROL_PROTOCOL
    {
        return Err(invalid("installed host permission guide is incompatible"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const DETAILS: &str = "Executable=/x\nIdentifier=dev.panicisreal.rdx.host.release\nAuthority=Developer ID Application: Synthetic Publisher (ABCDE12345)\nAuthority=Developer ID Certification Authority\nTeamIdentifier=ABCDE12345\n";

    fn details(edit: impl Fn(&str) -> String) -> String {
        edit(DETAILS)
    }

    /// A stand-in host bundle whose startup controller is a script that answers one request
    /// with `registration`, through LaunchServices as the installed host's own would. As a
    /// real controller does, it takes a bootstrap only in its build's runtime directory,
    /// `runtime`, and otherwise ends without connecting; it takes `delay_secs` to connect.
    fn host_answering(
        root: &Path,
        registration: rdx_control::StartupRegistration,
        runtime: &Path,
        delay_secs: u64,
    ) -> io::Result<PathBuf> {
        let bundle = root.join("RDX Host.app");
        let contents = bundle.join("Contents");
        fs::create_dir_all(contents.join("MacOS"))?;
        fs::create_dir_all(contents.join("Resources"))?;
        fs::write(
            contents.join("Info.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>controller</string>
<key>CFBundleIdentifier</key><string>dev.panicisreal.rdx.test.startup-controller</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>LSUIElement</key><true/>
</dict></plist>
"#,
        )?;
        fs::write(
            contents.join("Resources/rdx-startup.json"),
            serde_json::to_vec(&serde_json::json!({
                "schema_version": 1, "startup_api": 1,
                "agent_plist": format!("dev.panicisreal.rdx.host.{CHANNEL}.startup.plist"),
                "lifetime_transfer": true, "minimum_os": "13.0",
            }))?,
        )?;
        let frame = |message| -> io::Result<String> {
            let mut bytes = Vec::new();
            write(&mut bytes, message)?;
            String::from_utf8(bytes.split_off(4)).map_err(|_| invalid("frame is not text"))
        };
        let placeholder = || "NONCE_PLACEHOLDER".to_owned();
        let hello = frame(Message::StartupHello {
            nonce: placeholder(),
        })?;
        let result = frame(Message::StartupResult {
            nonce: placeholder(),
            report: StartupReport {
                registration,
                hosting: rdx_control::StartupHosting::Absent {},
                recovery: None,
            },
        })?;
        let script = contents.join("MacOS/controller");
        let trace = root.join("controller-trace");
        let connection_errors = root.join("controller-connection-errors");
        fs::write(
            &script,
            format!(
                r#"#!/usr/bin/python3
import os, socket, stat, struct, sys, time
def mark(value):
    descriptor = os.open({trace:?}, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
    with os.fdopen(descriptor, "a", encoding="ascii") as output:
        output.write(value)
mark("E" if len(sys.argv) == 4 else "O")
mark("A" if len(sys.argv) > 1 and sys.argv[1] == "startup-control" else "a")
_, action, path, nonce = sys.argv
runtime_matches = os.path.dirname(path) == {runtime:?}
mark("R" if runtime_matches else "r")
if not runtime_matches:
    sys.exit(1)
time.sleep({delay_secs})
def send(connection, text):
    body = text.replace("NONCE_PLACEHOLDER", nonce).encode()
    connection.sendall(struct.pack(">I", len(body)) + body)
connection = socket.socket(socket.AF_UNIX)
runtime_kind = "legacy" if path.startswith("/tmp/") else "current"
try:
    connection.connect(path)
except OSError as error:
    parent = os.path.dirname(path)
    parent_visible = os.path.isdir(parent)
    socket_exists = os.path.exists(path)
    try:
        directory_owner = int(os.stat(parent).st_uid == os.geteuid())
    except OSError:
        directory_owner = -1
    try:
        socket_status = os.stat(path)
        socket_owner = int(socket_status.st_uid == os.geteuid())
        socket_type = int(stat.S_ISSOCK(socket_status.st_mode))
    except OSError:
        socket_owner = -1
        socket_type = -1
    descriptor = os.open({connection_errors:?}, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
    with os.fdopen(descriptor, "a", encoding="ascii") as output:
        output.write(f"{{runtime_kind}},{{error.errno if error.errno is not None else -1}},{{len(path.encode())}},{{int(parent_visible)}},{{int(socket_exists)}},{{directory_owner}},{{socket_owner}},{{socket_type}}\n")
    raise
mark("L" if runtime_kind == "legacy" else "C")
send(connection, {hello:?})
length = struct.unpack(">I", connection.recv(4, socket.MSG_WAITALL))[0]
connection.recv(length, socket.MSG_WAITALL)
send(connection, {result:?})
connection.recv(1)
"#,
                runtime = runtime
                    .to_str()
                    .ok_or_else(|| invalid("runtime is not text"))?,
                trace = trace.to_str().ok_or_else(|| invalid("trace is not text"))?,
                connection_errors = connection_errors
                    .to_str()
                    .ok_or_else(|| invalid("connection error trace is not text"))?,
            ),
        )?;
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
        Ok(bundle)
    }

    /// A host is replaced only where its own startup controller says it is not set to start at
    /// sign-in, whichever build installed it. A controller takes a bootstrap only in its own
    /// build's runtime directory: this build's, or `/tmp/rdx-<euid>-<channel>` for a host that
    /// a build from before that directory's rule installed, whose controller refuses this
    /// build's bootstrap and ends. One of this build that is slow to connect is still heard,
    /// and one that takes neither bootstrap is not known to be unregistered.
    #[test]
    fn a_host_is_replaced_only_when_it_is_not_set_to_start_at_sign_in() -> io::Result<()> {
        use rdx_control::StartupRegistration::{Enabled, NotRegistered};
        let root = std::env::temp_dir().join(format!("rdx-sign-in-{}", rdx_control::nonce()?));
        let resources = root.join("RDX Host.app/Contents/Resources");
        fs::create_dir_all(&resources)?;
        let bundle = root.join("RDX Host.app");
        // A host that cannot start at sign-in is never registered for it.
        require_no_sign_in(&bundle)?;
        // One whose startup support cannot be read is not known to be unregistered.
        fs::write(resources.join("rdx-startup.json"), b"{}")?;
        let unread = require_no_sign_in(&bundle).unwrap_err().to_string();
        fs::remove_dir_all(&bundle)?;
        let current = rdx_control::runtime_dir()?;
        let earlier = PathBuf::from(format!("/tmp/rdx-{}-{CHANNEL}", unsafe { libc::geteuid() }));
        let asked = |registration, runtime: &Path, delay_secs| -> io::Result<_> {
            let outcome =
                require_no_sign_in(&host_answering(&root, registration, runtime, delay_secs)?);
            fs::remove_dir_all(&bundle)?;
            Ok(outcome.map_err(|error| error.to_string()))
        };
        // One that its startup controller says is registered is refused; one it says is not
        // registered may be replaced.
        let mut answered = Vec::new();
        for (runtime_name, runtime) in [("current", &current), ("earlier", &earlier)] {
            answered.push((
                runtime_name,
                asked(Enabled, runtime, 0)?,
                asked(NotRegistered, runtime, 0)?,
            ));
        }
        let slow = asked(NotRegistered, &current, 5)?;
        let unanswered = asked(NotRegistered, &root, 0)?;
        let trace = fs::read(root.join("controller-trace")).unwrap_or_default();
        let markers = |marker| trace.iter().filter(|&&byte| byte == marker).count();
        eprintln!(
            "startup fixture diagnostics: argc_expected={} argc_other={} action_match={} action_other={} runtime_match={} runtime_mismatch={} current_connected={} legacy_connected={}",
            markers(b'E'),
            markers(b'O'),
            markers(b'A'),
            markers(b'a'),
            markers(b'R'),
            markers(b'r'),
            markers(b'C'),
            markers(b'L')
        );
        let mut connection_errors =
            fs::read(root.join("controller-connection-errors")).unwrap_or_default();
        connection_errors.truncate(2048);
        for line in String::from_utf8_lossy(&connection_errors).lines().take(16) {
            let fields: Vec<_> = line.split(',').collect();
            let kind = fields
                .first()
                .copied()
                .filter(|value| matches!(*value, "current" | "legacy"));
            let numbers: Option<Vec<i64>> = (fields.len() == 8)
                .then(|| fields[1..].iter().map(|value| value.parse().ok()).collect())
                .flatten();
            if let (Some(kind), Some(numbers)) = (kind, numbers) {
                eprintln!(
                    "startup connection diagnostic: runtime={kind} errno={} path_bytes={} parent_visible={} socket_exists={} directory_owned={} socket_owned={} socket_type={}",
                    numbers[0], numbers[1], numbers[2], numbers[3], numbers[4], numbers[5], numbers[6]
                );
            } else {
                eprintln!("startup connection diagnostic: malformed=true");
            }
        }
        fs::remove_dir_all(root)?;
        let is_unread = |error: &str| {
            error.starts_with(
                "destination_conflict: whether RDX Host is set to start at sign-in could not be read",
            )
        };
        assert!(is_unread(&unread), "{unread}");
        for (runtime, registered, unregistered) in answered {
            assert_eq!(
                registered,
                Err("destination_conflict: RDX Host is set to start at sign-in: run rdx host --daemon-remove before updating it, then rdx host --daemon again".to_owned()),
                "{runtime:?}"
            );
            assert!(is_sign_in_refusal(&io::Error::other(
                registered.unwrap_err()
            )));
            assert_eq!(unregistered, Ok(()), "{runtime:?}");
        }
        assert_eq!(slow, Ok(()));
        assert!(
            unanswered.as_ref().is_err_and(|error| is_unread(error)),
            "{unanswered:?}"
        );
        Ok(())
    }

    #[test]
    fn release_requirement_pins_identifier_team_and_developer_id_markers() {
        let requirement =
            signing_requirement("release", Component::Host, Some("ABCDE12345")).unwrap();
        for expected in [
            "=identifier \"dev.panicisreal.rdx.host.release\"",
            "anchor apple generic",
            "certificate 1[field.1.2.840.113635.100.6.2.6]",
            "certificate leaf[field.1.2.840.113635.100.6.1.13]",
            "certificate leaf[subject.OU] = \"ABCDE12345\"",
        ] {
            assert!(requirement.contains(expected), "{expected}");
        }
    }

    #[test]
    fn release_requirement_fails_closed_without_a_valid_team() {
        for team in [
            None,
            Some(""),
            Some("abcde12345"),
            Some("SHORT"),
            Some("ABCDE12345\" or anchor apple"),
        ] {
            assert!(
                signing_requirement("release", Component::App, team).is_err(),
                "{team:?}"
            );
        }
    }

    #[test]
    fn development_requirement_is_unchanged_and_ignores_the_release_team() {
        for team in [None, Some("ABCDE12345")] {
            assert_eq!(
                signing_requirement("development", Component::Host, team).unwrap(),
                "=identifier \"dev.panicisreal.rdx.host.development\" and anchor apple generic"
            );
        }
        assert!(signing_requirement("adhoc", Component::Host, None).is_err());
    }

    /// The interface nested in the app is held to the channel's rule under its own identifier
    /// and to the app's team: one signed as the app, as a host or as another channel's
    /// interface is refused, and so is one of another team or of none.
    #[test]
    fn a_nested_interface_must_be_this_channels_interface_of_the_apps_team() {
        let app = "Identifier=dev.panicisreal.rdx.app.development\nAuthority=Apple Development: Synthetic (ABCDE12345)\nTeamIdentifier=ABCDE12345\n";
        let interface = "Identifier=dev.panicisreal.rdx.interface.development\nAuthority=Apple Development: Synthetic (ABCDE12345)\nTeamIdentifier=ABCDE12345\n";
        assert!(interface_signature_matches(app, interface, "development", None).is_ok());
        assert_eq!(
            requirement_for("development", &interface_identifier("development"), None).unwrap(),
            "=identifier \"dev.panicisreal.rdx.interface.development\" and anchor apple generic"
        );
        let refused = [
            ("signed as the app", interface.replace("rdx.interface.", "rdx.app.")),
            ("signed as a host", interface.replace("rdx.interface.", "rdx.host.")),
            ("another channel's", interface.replace("interface.development", "interface.release")),
            ("another team", interface.replace("TeamIdentifier=ABCDE12345", "TeamIdentifier=ZZZZZ99999")),
            ("no team", interface.replace("TeamIdentifier=ABCDE12345", "TeamIdentifier=not set")),
            ("two teams", format!("{interface}TeamIdentifier=ABCDE12345\n")),
            ("ad hoc", "Identifier=dev.panicisreal.rdx.interface.development\nSignature=adhoc\nTeamIdentifier=not set\n".to_owned()),
        ];
        for (label, details) in refused {
            assert!(
                interface_signature_matches(app, &details, "development", None).is_err(),
                "{label}"
            );
        }
        let unread_app = app.replace("TeamIdentifier=ABCDE12345\n", "");
        assert!(interface_signature_matches(&unread_app, interface, "development", None).is_err());
    }

    #[test]
    fn release_details_accept_only_the_pinned_developer_id_team() {
        let team = Some("ABCDE12345");
        assert!(check_signature_details(DETAILS, "release", Component::Host, team).is_ok());
        let rejected = [
            ("wrong team", details(|d| d.replace("TeamIdentifier=ABCDE12345", "TeamIdentifier=ZZZZZ99999"))),
            ("missing team", details(|d| d.replace("TeamIdentifier=ABCDE12345\n", ""))),
            ("unset team", details(|d| d.replace("TeamIdentifier=ABCDE12345", "TeamIdentifier=not set"))),
            ("two teams", details(|d| format!("{d}TeamIdentifier=ABCDE12345\n"))),
            ("ad hoc", "Identifier=dev.panicisreal.rdx.host.release\nSignature=adhoc\nTeamIdentifier=not set\n".into()),
            ("apple development", details(|d| d.replace("Developer ID Application:", "Apple Development:"))),
            ("identifier mismatch", details(|d| d.replace("host.release", "host.development"))),
            ("other component", details(|d| d.replace("rdx.host.", "rdx.app."))),
            ("no identifier", details(|d| d.replace("Identifier=dev.panicisreal.rdx.host.release\n", ""))),
        ];
        for (label, value) in rejected {
            assert!(
                check_signature_details(&value, "release", Component::Host, team).is_err(),
                "{label}"
            );
        }
        assert!(check_signature_details(DETAILS, "release", Component::Host, None).is_err());
        assert!(
            check_signature_details(DETAILS, "release", Component::Host, Some("ZZZZZ99999"))
                .is_err()
        );
    }

    #[test]
    fn development_details_accept_apple_development_or_developer_id_and_reject_the_rest() {
        let development = "Identifier=dev.panicisreal.rdx.host.development\nAuthority=Apple Development: Synthetic (ABCDE12345)\nTeamIdentifier=ABCDE12345\n";
        // Local builds are signed with Apple Development, published ones with Developer ID.
        for accepted in [
            development.to_owned(),
            development.replace("Apple Development:", "Developer ID Application:"),
        ] {
            assert!(
                check_signature_details(&accepted, "development", Component::Host, None).is_ok(),
                "{accepted}"
            );
        }
        for value in [
            development.replace("host.development", "host.release"),
            development.replace(
                "Apple Development: Synthetic (ABCDE12345)",
                "Apple Distribution: Synthetic",
            ),
            development.replace(
                "Apple Development: Synthetic (ABCDE12345)",
                "Developer ID Installer: Synthetic",
            ),
            "Identifier=dev.panicisreal.rdx.host.development\nSignature=adhoc\n".to_owned(),
        ] {
            assert!(
                check_signature_details(&value, "development", Component::Host, None).is_err(),
                "{value}"
            );
        }
    }

    #[test]
    fn an_older_host_requires_update_before_signature_or_launch() -> io::Result<()> {
        let root =
            std::env::temp_dir().join(format!("rdx-host-mismatch-{}", rdx_control::nonce()?));
        let resources = root.join("Contents/Resources");
        fs::create_dir_all(&resources)?;
        let manifest = serde_json::json!({
            "component": "host", "version": env!("CARGO_PKG_VERSION"),
            "channel": CHANNEL, "architecture": std::env::consts::ARCH,
            "control_protocol": CONTROL_PROTOCOL - 1, "session_protocol": SESSION_PROTOCOL,
            "media_abi": MEDIA_ABI,
        });
        fs::write(
            resources.join("rdx-component.json"),
            serde_json::to_vec(&manifest)?,
        )?;
        let error = validate_at(&root, Component::Host, None).unwrap_err();
        fs::remove_dir_all(&root)?;
        assert!(error
            .to_string()
            .contains("Update the matching RDX component"));
        Ok(())
    }

    #[test]
    fn resource_handles_reject_symlinks_directories_and_overflow() {
        let directory = std::env::temp_dir().join(format!(
            "rdx-legacy-resource-{}",
            rdx_control::nonce().unwrap()
        ));
        fs::create_dir(&directory).unwrap();
        let file = directory.join("resource.json");
        fs::write(&file, b"1234").unwrap();
        assert_eq!(read_bounded_file(&file, 4).unwrap(), b"1234");
        assert!(read_bounded_file(&file, 3).is_err());
        assert!(read_bounded_file(&directory, 4096).is_err());
        let link = directory.join("link.json");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(read_bounded_file(&link, 4096).is_err());
        fs::remove_dir_all(directory).unwrap();
    }
    #[test]
    fn positive_host_requires_the_exact_guide_capability() {
        let base = serde_json::json!({"schema_version":1,"guide_api":1,"restart_once":true,"control_protocol":4});
        assert!(validate_permission_guide(&serde_json::to_vec(&base).unwrap()).is_ok());
        for protocol in [2, 3] {
            let mut legacy = base.clone();
            legacy["control_protocol"] = serde_json::json!(protocol);
            assert!(validate_permission_guide(&serde_json::to_vec(&legacy).unwrap()).is_err());
        }
        for (field, value) in [
            ("schema_version", serde_json::json!(2)),
            ("guide_api", serde_json::json!(2)),
            ("restart_once", serde_json::json!(false)),
            ("control_protocol", serde_json::json!(3)),
            ("unknown", serde_json::json!(true)),
        ] {
            let mut changed = base.clone();
            changed[field] = value;
            assert!(validate_permission_guide(&serde_json::to_vec(&changed).unwrap()).is_err());
        }
        assert!(validate_permission_guide(br#"{"schema_version":1,"guide_api":1,"restart_once":true,"control_protocol":4,"guide_api":1}"#).is_err());
    }

    #[test]
    fn continuity_refuses_another_signer_and_tells_it_from_an_app_that_cannot_be_checked(
    ) -> io::Result<()> {
        let calculator = Path::new("/System/Applications/Calculator.app");
        let text_edit = Path::new("/System/Applications/TextEdit.app");
        require_continuity(calculator, calculator)?;
        let another_signer = require_continuity(calculator, text_edit).unwrap_err();
        assert!(is_another_signer(&another_signer), "{another_signer}");
        let unsigned =
            std::env::temp_dir().join(format!("rdx-continuity-{}", rdx_control::nonce()?));
        fs::create_dir_all(unsigned.join("Contents"))?;
        let unchecked = [
            require_continuity(calculator, &unsigned).unwrap_err(),
            require_continuity(&unsigned, calculator).unwrap_err(),
            require_continuity(calculator, &unsigned.join("absent.app")).unwrap_err(),
        ];
        fs::remove_dir_all(unsigned)?;
        for error in unchecked {
            assert!(!is_another_signer(&error), "{error}");
        }
        Ok(())
    }

    #[test]
    fn a_requirement_another_signer_fails_is_told_from_a_check_that_could_not_run() -> io::Result<()>
    {
        let calculator = Path::new("/System/Applications/Calculator.app");
        assert!(satisfies_requirement(
            calculator,
            Component::Host,
            "=anchor apple"
        )?);
        assert!(!satisfies_requirement(
            calculator,
            Component::Host,
            "=identifier \"dev.panicisreal.rdx.none\" and anchor apple"
        )?);
        let absent =
            std::env::temp_dir().join(format!("rdx-requirement-{}.app", rdx_control::nonce()?));
        assert!(satisfies_requirement(&absent, Component::Host, "=anchor apple").is_err());
        Ok(())
    }

    fn host_manifest() -> serde_json::Value {
        serde_json::json!({
            "component": "host", "version": env!("CARGO_PKG_VERSION"),
            "channel": CHANNEL, "architecture": std::env::consts::ARCH,
            "control_protocol": CONTROL_PROTOCOL, "session_protocol": SESSION_PROTOCOL,
            "media_abi": MEDIA_ABI,
        })
    }

    fn classify(manifest: &serde_json::Value) -> io::Result<ShutdownProfile> {
        classify_shutdown(
            &serde_json::to_vec(manifest).unwrap(),
            CHANNEL,
            std::env::consts::ARCH,
        )
    }

    #[test]
    fn shutdown_accepts_launch_incompatible_hosts_that_share_the_control_protocol() {
        let base = host_manifest();
        assert_eq!(classify(&base).unwrap(), ShutdownProfile::Current);
        for (field, value) in [
            ("version", serde_json::json!("0.0.1")),
            ("session_protocol", serde_json::json!(SESSION_PROTOCOL - 1)),
            ("media_abi", serde_json::json!(MEDIA_ABI - 1)),
            ("media_abi", serde_json::json!(MEDIA_ABI + 1)),
            ("future_field", serde_json::json!(true)),
        ] {
            let mut changed = base.clone();
            changed[field] = value;
            assert_eq!(
                classify(&changed).unwrap(),
                ShutdownProfile::Mismatched,
                "{field}"
            );
        }
    }

    #[test]
    fn shutdown_rejects_other_identities_and_control_protocols() {
        let base = host_manifest();
        for (field, value) in [
            ("component", serde_json::json!("viewer")),
            ("channel", serde_json::json!("other")),
            ("architecture", serde_json::json!("other")),
            ("control_protocol", serde_json::json!(CONTROL_PROTOCOL - 1)),
            ("control_protocol", serde_json::json!(CONTROL_PROTOCOL + 1)),
            ("media_abi", serde_json::json!("six")),
        ] {
            let mut changed = base.clone();
            changed[field] = value;
            assert!(classify(&changed).is_err(), "{field}");
        }
        let mut older = base.clone();
        older["control_protocol"] = serde_json::json!(3);
        assert!(classify(&older)
            .unwrap_err()
            .to_string()
            .contains("local control protocol 3"));
        let mut missing = base;
        missing.as_object_mut().unwrap().remove("control_protocol");
        assert!(classify(&missing).is_err());
        assert!(classify_shutdown(
            br#"{"component":"host","component":"host"}"#,
            CHANNEL,
            std::env::consts::ARCH
        )
        .is_err());
    }

    #[test]
    fn mismatched_shutdown_target_still_requires_a_valid_signature() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("rdx-shutdown-{}", rdx_control::nonce()?));
        assert!(matches!(
            shutdown_host_at(root.join("RDX Host.app"))?,
            ShutdownHost::Absent
        ));
        let app = root.join("RDX Host.app");
        let resources = app.join("Contents/Resources");
        fs::create_dir_all(&resources)?;
        let mut manifest = host_manifest();
        manifest["media_abi"] = serde_json::json!(MEDIA_ABI - 1);
        fs::write(
            resources.join("rdx-component.json"),
            serde_json::to_vec(&manifest)?,
        )?;
        let error = shutdown_host_at(app.clone()).err().unwrap();
        // A release build without a pinned publisher refuses before checking the signature.
        let expected = match signing_requirement(CHANNEL, Component::Host, RELEASE_TEAM_ID) {
            Ok(_) => "signature",
            Err(_) => "no release publisher",
        };
        assert!(error.to_string().contains(expected), "{error}");
        assert_eq!(fs::read_dir(&resources)?.count(), 1);
        fs::remove_dir_all(&root)?;
        Ok(())
    }

    /// Protects macOS virtual microphone driver verification: symlinks in `/Library/Audio/Plug-Ins/HAL`
    /// are rejected before calling `codesign`, and entitlement XML inspection catches any non-empty
    /// entitlement keys (an AudioServerPlugIn must carry zero entitlements).
    #[test]
    fn verify_driver_signature_rejects_symlinks_and_entitlement_parser_detects_keys(
    ) -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("rdx-drv-sig-{}", rdx_control::nonce()?));
        let real_dir = root.join("Real.driver");
        fs::create_dir_all(&real_dir)?;
        let link = root.join("Link.driver");
        std::os::unix::fs::symlink(&real_dir, &link)?;

        let err = verify_driver_signature(&link, "dev.panicisreal.rdx.virtmic.development")
            .expect_err("symlink driver must be rejected");
        assert!(err.to_string().contains("directory"), "{err}");
        let install_err =
            verify_driver_for_install(&link, "dev.panicisreal.rdx.virtmic.development")
                .expect_err("symlink driver must be rejected for install");
        assert!(
            install_err.to_string().contains("directory"),
            "{install_err}"
        );

        let empty_entitlements = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict/></plist>"#;
        assert!(!entitlements_has_keys(empty_entitlements));
        assert!(!entitlements_has_keys(""));
        let non_empty = r#"<plist version="1.0"><dict><key>com.apple.security.get-task-allow</key><true/></dict></plist>"#;
        assert!(entitlements_has_keys(non_empty));
        assert!(entitlements_stderr_ok(
            "Executable=/path/to/RDXMicrophone\n"
        ));
        assert!(!entitlements_stderr_ok(""));
        assert!(!entitlements_stderr_ok(
            "Executable=/path/to/RDXMicrophone\nwarning: unable to build chain\n"
        ));

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    /// Prevents drift between preflight (`requirement_for`) and root-side elevated verification
    /// (`host_mic::macos_driver_requirement`) on release builds, and guards strict single-team
    /// extraction from `codesign --display` output.
    #[test]
    fn driver_install_requirement_matches_release_pin_and_extracts_single_team_id() {
        let bundle_id = "dev.panicisreal.rdx.audio.release";
        let release_req = crate::host_mic::macos_driver_requirement(
            "release",
            bundle_id,
            Some("ABCDE12345"),
            None,
        )
        .unwrap();
        assert_eq!(
            release_req.as_str(),
            requirement_for("release", bundle_id, Some("ABCDE12345")).unwrap()
        );

        assert_eq!(
            single_team_identifier("Identifier=x\nTeamIdentifier=ABCDE12345\n"),
            Some("ABCDE12345")
        );
        for invalid_details in [
            "Identifier=x\n",
            "TeamIdentifier=not set\n",
            "TeamIdentifier=abcde12345\n",
            "TeamIdentifier=SHORT\n",
            "TeamIdentifier=ABCDE12345\nTeamIdentifier=ABCDE12345\n",
            "TeamIdentifier=ABCDE12345\" or always\n",
        ] {
            assert_eq!(
                single_team_identifier(invalid_details),
                None,
                "{invalid_details:?}"
            );
        }
    }
}
