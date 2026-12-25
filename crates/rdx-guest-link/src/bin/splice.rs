//! The development splice. With `--meter` (a build with the `meter` feature) it asks billing's
//! `report-relay` before it pairs a guest and reports what it copies, with the splice's secret
//! from `--secret-file` or `GUEST_SPLICE_SECRET`, never from the command line, and tells billing
//! the guest's address: its connection's peer, or behind a reverse proxy only the header
//! `--client-ip-header` names. Without, it copies unmetered and tells no one.
//!
//! It serves the page package in `--assets` only once it has every file and export the page
//! compiled in needs (`rdx_guest_link::check_page_package`). A package from another relay build
//! with all of them only draws a warning as it starts; `--assets <dir> --check` checks a package
//! with its build id too and exits. A build with `RDX_RELAY_BUILD_ID` does not start without
//! `--assets`.
//!
//! With `--webtransport-bind` (a build with the `webtransport` feature) it also serves the guest
//! datagram lane's WebTransport endpoint on that UDP address (`docs/relay.md`): `--webtransport-url`
//! names the origin the page dials, with `--webtransport-cert` and `--webtransport-key`, or on a
//! rig's splice (`--rig`) with `--webtransport-self-signed`. Without `--webtransport-bind` every
//! other of these flags is refused, and `--rig` too unless it comes with `--handout-to`. A splice
//! behind a proxy never takes it.
//!
//! With `--handout-key` and `--handout-to`, always together, it is a protected relay that hands
//! out the direct route (`docs/superpowers/specs/2026-11-23-guest-route-handout-design.md` §5):
//! it signs route tickets with the seed in the `--handout-key` file, read once at start and
//! refused unless only its owner may open it, and names the direct machine `--handout-to`. They
//! never go with `--webtransport-bind`. `--handout-key-new <file>` makes a seed in a new file of
//! mode 600 and `--handout-key-public <file>` reads one; each prints the public key in hex, the
//! only half that leaves the machine, and exits.
//!
//! With `--unproxied` it is the direct machine (§6 of the same spec): it seats a guest link's
//! host and guest only on route tickets signed by a key whose public half `--route-accept` names
//! (once, or twice while a key is rotated), and serves nothing else. It meters unless `--rig` is
//! given, with its own splice secret from `--secret-file` or `GUEST_UNPROXIED_SPLICE_SECRET`,
//! never `GUEST_SPLICE_SECRET` (§7), and may carry the lane's endpoint. It takes neither
//! `--assets` nor any handout flag, and a relay build starts it without a page package.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use rdx_guest_link::{
    built_in_relay_build_id, check_page_package, new_handout_key, read_handout_key,
    route::{AcceptError, AcceptedKeys, Authority, HandoutKey},
    HandoutKeyError, Handouts, PackageError, Splice,
};
use rdx_words::guest as words;

/// What only a protected relay takes: its page and its handouts.
const PROTECTED_FLAGS: [&str; 5] = [
    "--assets",
    "--handout-key",
    "--handout-to",
    "--handout-key-new",
    "--handout-key-public",
];

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let is_unproxied = args.iter().any(|arg| arg == "--unproxied");
    // Judged before any of them is acted on: a direct machine never makes or reads a handout key.
    if is_unproxied
        && args
            .iter()
            .any(|arg| PROTECTED_FLAGS.contains(&arg.as_str()))
    {
        eprintln!("{}", words::SPLICE_TOOL_UNPROXIED_REFUSED);
        return ExitCode::from(2);
    }
    if let Some(code) = handout_key_command(&args) {
        return code;
    }
    let Ok(assets) = named(&args, "--assets") else {
        eprintln!("{}", words::SPLICE_TOOL_USAGE);
        return ExitCode::from(2);
    };
    let assets = assets.map(PathBuf::from);
    if args.iter().any(|arg| arg == "--check") {
        return check(assets.as_deref());
    }
    // A relay build is installed with its page package and never runs without it; the direct
    // machine serves no page.
    if !is_unproxied && assets.is_none() && built_in_relay_build_id().is_some() {
        eprintln!("{}", words::SPLICE_TOOL_ASSETS_REQUIRED);
        return ExitCode::from(2);
    }
    if let Some(dir) = &assets {
        match check_page_package(dir) {
            Ok(()) => {}
            // The page runs on this package, and a splice that does not start stops every guest
            // it carries, app guests and Web Connect too, so a foreign build id only warns.
            Err(PackageError::BuildId {
                dir,
                expected,
                found,
            }) => eprintln!(
                "{}",
                words::splice_package_build_id_warning(
                    &dir.display().to_string(),
                    &expected,
                    found.as_deref()
                )
            ),
            Err(error) => {
                eprintln!("{error}");
                return ExitCode::FAILURE;
            }
        }
    }
    let Ok(bind) = named(&args, "--bind") else {
        eprintln!("{}", words::SPLICE_TOOL_USAGE);
        return ExitCode::from(2);
    };
    let bind = bind.unwrap_or_else(|| "127.0.0.1:0".to_string());
    let Ok(addr) = bind.parse::<SocketAddr>() else {
        eprintln!("{}", words::SPLICE_TOOL_USAGE);
        return ExitCode::from(2);
    };
    // A proxy's header asked for and not named is refused, never read as no proxy.
    let Ok(ip_header) = named(&args, "--client-ip-header") else {
        eprintln!("{}", words::SPLICE_TOOL_USAGE);
        return ExitCode::from(2);
    };
    // Trusting a client-IP header on a non-loopback listener requires explicit `--trust-proxy`,
    // otherwise direct clients could spoof the header.
    let trust_proxy = args.iter().any(|arg| arg == "--trust-proxy");
    if ip_header.is_some() && !addr.ip().to_canonical().is_loopback() && !trust_proxy {
        eprintln!("{}", words::SPLICE_TOOL_USAGE);
        return ExitCode::from(2);
    }
    let Ok(meter_url) = named(&args, "--meter") else {
        eprintln!("{}", words::SPLICE_TOOL_USAGE);
        return ExitCode::from(2);
    };
    let Ok(secret_file) = named(&args, "--secret-file") else {
        eprintln!("{}", words::SPLICE_TOOL_USAGE);
        return ExitCode::from(2);
    };
    let stun_addr = match stun_addr(&args) {
        Ok(stun_addr) => stun_addr,
        Err(code) => return code,
    };
    let handouts = match handouts(&args) {
        Ok(handouts) => handouts,
        Err(code) => return code,
    };
    let accepted = match route_accept(&args, is_unproxied) {
        Ok(accepted) => accepted,
        Err(code) => return code,
    };
    let is_rig_role = handouts.is_some() || accepted.is_some();
    let webtransport = match lanes::webtransport(&args, is_rig_role) {
        Ok(webtransport) => webtransport,
        Err(code) => return code,
    };
    let is_rig = args.iter().any(|arg| arg == "--rig");
    let is_metered = meter_url.is_some();
    // A direct machine without a meter would carry real guests for free (U1-14).
    if is_unproxied && !is_metered && !is_rig {
        eprintln!("{}", words::SPLICE_TOOL_UNPROXIED_METER);
        return ExitCode::from(2);
    }
    let serves = match (accepted, webtransport, handouts) {
        (Some(accepted), webtransport, _) => Serves::Unproxied(accepted, webtransport),
        (None, Some(webtransport), _) => Serves::Lane(webtransport),
        (None, None, Some(handouts)) => Serves::Handouts(handouts),
        (None, None, None) => Serves::Page,
    };
    let Ok(runtime) = tokio::runtime::Runtime::new() else {
        eprintln!("{}", words::SPLICE_TOOL_BIND);
        return ExitCode::FAILURE;
    };
    // The direct machine reports with its own secret, which billing can revoke apart (§7).
    let secret_variable = if is_unproxied {
        "GUEST_UNPROXIED_SPLICE_SECRET"
    } else {
        "GUEST_SPLICE_SECRET"
    };
    let meter = match meter_url {
        // Only a splice that meters tells anyone the guest's address.
        None if ip_header.is_some() => {
            eprintln!("{}", words::SPLICE_TOOL_USAGE);
            return ExitCode::from(2);
        }
        None => None,
        Some(url) => match metered::meter(&url, secret_file, secret_variable, ip_header) {
            Ok(meter) => Some(meter),
            Err(sentence) => {
                eprintln!("{sentence}");
                return ExitCode::FAILURE;
            }
        },
    };
    let has_webtransport = matches!(serves, Serves::Lane(_) | Serves::Unproxied(_, Some(_)));
    let splice = runtime.block_on(start(addr, assets, meter, serves, stun_addr));
    let mut splice = match splice {
        Ok(splice) => splice,
        // The splice reads the package again as it binds; one that changed since the check above
        // still says what is wrong with it.
        Err(error) => {
            match error
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<PackageError>())
            {
                Some(package) => eprintln!("{package}"),
                None => eprintln!("{}", words::SPLICE_TOOL_BIND),
            }
            return ExitCode::FAILURE;
        }
    };
    println!("{}", splice.local_addr());
    if has_webtransport {
        lanes::print_endpoint(&splice);
    }
    runtime.block_on(async {
        let exit_code = tokio::select! {
            () = shutdown_signal() => ExitCode::SUCCESS,
            () = splice.exited() => ExitCode::FAILURE,
        };
        // What the pipes copied is reported before the splice goes, for two seconds at most.
        splice.close().await;
        exit_code
    })
}

/// Waits for `SIGINT` (Ctrl+C) or, on Unix, `SIGTERM` so systemd/container stops run `splice.close()`
/// and flush metered reports.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = terminate.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// What a splice serves: a protected relay's page alone, with the datagram lane's endpoint or
/// with handouts (never both), or the direct machine's seats, with or without the endpoint.
enum Serves {
    Page,
    Lane(lanes::WebTransport),
    Handouts(Handouts),
    Unproxied(AcceptedKeys, Option<lanes::WebTransport>),
}

/// A splice with the meter and what it was asked to serve.
async fn start(
    addr: SocketAddr,
    assets: Option<PathBuf>,
    meter: Option<metered::Meter>,
    serves: Serves,
    stun_addr: Option<String>,
) -> std::io::Result<Splice> {
    match (meter, serves) {
        (None, Serves::Page) => Splice::bind_with_stun(addr, assets, stun_addr).await,
        (Some(meter), Serves::Page) => metered::bind(addr, assets, meter, stun_addr).await,
        (None, Serves::Lane(webtransport)) => {
            lanes::bind(addr, assets, webtransport, stun_addr).await
        }
        (Some(meter), Serves::Lane(webtransport)) => {
            lanes::metered(addr, assets, meter, webtransport, stun_addr).await
        }
        (None, Serves::Handouts(handouts)) => {
            Splice::bind_handouts_with_stun(addr, assets, handouts, stun_addr).await
        }
        (Some(meter), Serves::Handouts(handouts)) => {
            metered::handouts(addr, assets, meter, handouts, stun_addr).await
        }
        (None, Serves::Unproxied(accepted, None)) => {
            Splice::bind_unproxied_with_stun(addr, accepted, stun_addr).await
        }
        (None, Serves::Unproxied(accepted, Some(webtransport))) => {
            lanes::bind_unproxied(addr, accepted, webtransport, stun_addr).await
        }
        (Some(meter), Serves::Unproxied(accepted, None)) => {
            metered::unproxied(addr, meter, accepted, stun_addr).await
        }
        (Some(meter), Serves::Unproxied(accepted, Some(webtransport))) => {
            lanes::metered_unproxied(addr, meter, accepted, webtransport, stun_addr).await
        }
    }
}

/// Optional `--stun-addr <host:port>` (falling back to `RDX_STUN_ADDR` when the flag is omitted),
/// validated via [`rdx_guest_link::is_safe_stun_attr_addr`]. Refuses malformed addresses with usage.
fn stun_addr(args: &[String]) -> Result<Option<String>, ExitCode> {
    let usage = || {
        eprintln!("{}", words::SPLICE_TOOL_USAGE);
        ExitCode::from(2)
    };
    let cli = named(args, "--stun-addr").map_err(|()| usage())?;
    let raw = match cli {
        Some(value) => Some(value),
        None => std::env::var("RDX_STUN_ADDR")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty()),
    };
    let Some(addr) = raw else {
        return Ok(None);
    };
    if !rdx_guest_link::is_safe_stun_attr_addr(&addr) {
        return Err(usage());
    }
    Ok(Some(addr))
}

/// `--route-accept <64 hex>`, once or twice: the keys a direct machine accepts, `None` on a
/// splice that is not one, or the exit code of a refusal already said: the usage (2) for the
/// flag without `--unproxied` or without its value, its own sentence (2) for a direct machine
/// without it, and the reason (1) for keys it must not accept.
fn route_accept(args: &[String], is_unproxied: bool) -> Result<Option<AcceptedKeys>, ExitCode> {
    let usage = || {
        eprintln!("{}", words::SPLICE_TOOL_USAGE);
        ExitCode::from(2)
    };
    let values = every_named(args, "--route-accept").map_err(|()| usage())?;
    if !is_unproxied {
        return if values.is_empty() {
            Ok(None)
        } else {
            Err(usage())
        };
    }
    let keys: Vec<&str> = values.iter().map(String::as_str).collect();
    AcceptedKeys::parse(&keys).map(Some).map_err(|error| {
        let (sentence, code) = accept_refusal(error);
        eprintln!("{sentence}");
        ExitCode::from(code)
    })
}

/// What a direct machine says of keys it does not start on, and its exit code.
fn accept_refusal(error: AcceptError) -> (&'static str, u8) {
    match error {
        AcceptError::NoKey => (words::SPLICE_TOOL_ROUTE_ACCEPT_MISSING, 2),
        AcceptError::TooMany => (words::SPLICE_TOOL_ROUTE_ACCEPT_TOO_MANY, 1),
        AcceptError::Unreadable | AcceptError::NotCanonical => {
            (words::SPLICE_TOOL_ROUTE_ACCEPT_SPELLING, 1)
        }
        AcceptError::NotAPoint => (words::SPLICE_TOOL_ROUTE_ACCEPT_NOT_A_KEY, 1),
        AcceptError::Weak => (words::SPLICE_TOOL_ROUTE_ACCEPT_WEAK, 1),
        AcceptError::Duplicate => (words::SPLICE_TOOL_ROUTE_ACCEPT_DUPLICATE, 1),
    }
}

/// `--handout-key-new <file>` or `--handout-key-public <file>`: the one job done and its exit
/// code, or `None` without either. Both at once are the usage.
fn handout_key_command(args: &[String]) -> Option<ExitCode> {
    let usage = || {
        eprintln!("{}", words::SPLICE_TOOL_USAGE);
        ExitCode::from(2)
    };
    let (Ok(new), Ok(public)) = (
        named(args, "--handout-key-new"),
        named(args, "--handout-key-public"),
    ) else {
        return Some(usage());
    };
    let made = match (new, public) {
        (None, None) => return None,
        (Some(path), None) => new_handout_key(Path::new(&path)),
        (None, Some(path)) => read_handout_key(Path::new(&path)),
        (Some(_), Some(_)) => return Some(usage()),
    };
    Some(match made {
        Ok(key) => {
            println!("{}", public_hex(&key));
            ExitCode::SUCCESS
        }
        Err(error) => refused(error),
    })
}

fn public_hex(key: &HandoutKey) -> String {
    key.public()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn refused(error: HandoutKeyError) -> ExitCode {
    eprintln!("{error}");
    ExitCode::FAILURE
}

/// `--handout-key <file>` and `--handout-to <authority>`: the handouts they ask for, `None`
/// without either, or the exit code of a refusal already said: the usage (2) for one without
/// the other or either with `--webtransport-bind`, and the reason (1) for an authority not in
/// its one spelling or a seed file the relay does not trust.
fn handouts(args: &[String]) -> Result<Option<Handouts>, ExitCode> {
    let usage = || {
        eprintln!("{}", words::SPLICE_TOOL_USAGE);
        ExitCode::from(2)
    };
    let value = |name| named(args, name).map_err(|()| usage());
    let (key, to) = (value("--handout-key")?, value("--handout-to")?);
    let (key, to) = match (key, to) {
        (None, None) => return Ok(None),
        (Some(key), Some(to)) => (key, to),
        _ => return Err(usage()),
    };
    // A relay behind the proxy never has an endpoint (lane spec §11.1).
    if args.iter().any(|arg| arg == "--webtransport-bind") {
        return Err(usage());
    }
    let Some(authority) = Authority::parse(&to) else {
        eprintln!("{}", words::SPLICE_TOOL_HANDOUT_TO);
        return Err(ExitCode::FAILURE);
    };
    let key = read_handout_key(Path::new(&key)).map_err(refused)?;
    Ok(Some(Handouts {
        key,
        authority,
        is_rig: args.iter().any(|arg| arg == "--rig"),
    }))
}

/// `--check`: judges the page package as a starting splice does, and exits.
fn check(assets: Option<&Path>) -> ExitCode {
    let Some(dir) = assets else {
        eprintln!("{}", words::SPLICE_TOOL_USAGE);
        return ExitCode::from(2);
    };
    match check_page_package(dir) {
        Ok(()) => {
            let dir = dir.display().to_string();
            println!(
                "{}",
                words::splice_package_matches(&dir, built_in_relay_build_id())
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(feature = "meter")]
mod metered {
    use std::{io::Read, net::SocketAddr, path::PathBuf};

    pub(super) use rdx_guest_link::Meter;
    use rdx_guest_link::Splice;
    use rdx_words::guest as words;
    use zeroize::Zeroizing;

    /// The most of a secret file that is read.
    const SECRET_LIMIT: u64 = 4096;

    /// `variable` names where the secret is read from without `secret_file`.
    pub(super) fn meter(
        url: &str,
        secret_file: Option<String>,
        variable: &str,
        ip_header: Option<String>,
    ) -> Result<Meter, String> {
        let secret = secret(secret_file, variable).ok_or(words::SPLICE_TOOL_SECRET)?;
        let meter = Meter::new(url, &secret).map_err(|error| error.to_string())?;
        match ip_header {
            Some(name) => meter
                .client_ip_header(&name)
                .map_err(|error| error.to_string()),
            None => Ok(meter),
        }
    }

    /// The secret from its regular, non-world-accessible file, one line, or from the environment
    /// variable `variable`.
    fn secret(file: Option<String>, variable: &str) -> Option<Zeroizing<String>> {
        let Some(path) = file else {
            return std::env::var(variable).ok().map(Zeroizing::new);
        };
        let opened = std::fs::File::open(path).ok()?;
        let meta = opened.metadata().ok()?;
        if !meta.is_file() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o007 != 0 {
                return None;
            }
        }
        let mut text = Zeroizing::new(String::new());
        opened.take(SECRET_LIMIT).read_to_string(&mut text).ok()?;
        Some(Zeroizing::new(
            text.trim_end_matches(['\r', '\n']).to_owned(),
        ))
    }

    pub(super) async fn bind(
        addr: SocketAddr,
        assets: Option<PathBuf>,
        meter: Meter,
        stun_addr: Option<String>,
    ) -> std::io::Result<Splice> {
        Splice::metered_with_stun(addr, assets, meter, stun_addr).await
    }

    pub(super) async fn handouts(
        addr: SocketAddr,
        assets: Option<PathBuf>,
        meter: Meter,
        handouts: rdx_guest_link::Handouts,
        stun_addr: Option<String>,
    ) -> std::io::Result<Splice> {
        Splice::metered_handouts_with_stun(addr, assets, meter, handouts, stun_addr).await
    }

    pub(super) async fn unproxied(
        addr: SocketAddr,
        meter: Meter,
        accepted: rdx_guest_link::route::AcceptedKeys,
        stun_addr: Option<String>,
    ) -> std::io::Result<Splice> {
        Splice::metered_unproxied_with_stun(addr, meter, accepted, stun_addr).await
    }
}

#[cfg(not(feature = "meter"))]
mod metered {
    use std::{net::SocketAddr, path::PathBuf};

    use rdx_guest_link::Splice;

    pub(super) enum Meter {}

    pub(super) fn meter(
        _: &str,
        _: Option<String>,
        _: &str,
        _: Option<String>,
    ) -> Result<Meter, String> {
        Err(rdx_words::guest::SPLICE_TOOL_NO_METER.to_owned())
    }

    pub(super) async fn unproxied(
        _: SocketAddr,
        meter: Meter,
        _: rdx_guest_link::route::AcceptedKeys,
        _: Option<String>,
    ) -> std::io::Result<Splice> {
        match meter {}
    }

    pub(super) async fn bind(
        _: SocketAddr,
        _: Option<PathBuf>,
        meter: Meter,
        _: Option<String>,
    ) -> std::io::Result<Splice> {
        match meter {}
    }

    pub(super) async fn handouts(
        _: SocketAddr,
        _: Option<PathBuf>,
        meter: Meter,
        _: rdx_guest_link::Handouts,
        _: Option<String>,
    ) -> std::io::Result<Splice> {
        match meter {}
    }
}

/// The flags of the datagram lane's WebTransport endpoint. `--rig` goes with it, with
/// `--handout-to`, or with `--unproxied`.
const WEBTRANSPORT_FLAGS: [&str; 5] = [
    "--webtransport-bind",
    "--webtransport-url",
    "--webtransport-cert",
    "--webtransport-key",
    "--webtransport-self-signed",
];

/// `--rig` without the endpoint, the handouts or the direct machine's role (`is_rig_role`) that
/// a rig's relay serves.
fn is_lone_rig(args: &[String], is_rig_role: bool) -> bool {
    !is_rig_role && args.iter().any(|arg| arg == "--rig")
}

#[cfg(feature = "webtransport")]
mod lanes {
    use std::{net::SocketAddr, path::PathBuf, process::ExitCode};

    pub(super) use rdx_guest_link::WebTransport;
    use rdx_guest_link::{route::AcceptedKeys, Splice};
    use rdx_words::guest as words;

    use super::{is_lone_rig, named, WEBTRANSPORT_FLAGS};

    /// The endpoint the flags ask for, `None` without `--webtransport-bind`, or the exit code of
    /// a refusal already said: the usage (2) for flags that do not go together, and the reason
    /// (1) for a URL, certificate or key the endpoint cannot use. `is_rig_role`: `--rig` came
    /// with handouts or with `--unproxied`, either of which is enough for it.
    pub(super) fn webtransport(
        args: &[String],
        is_rig_role: bool,
    ) -> Result<Option<WebTransport>, ExitCode> {
        let usage = || {
            eprintln!("{}", words::SPLICE_TOOL_USAGE);
            ExitCode::from(2)
        };
        let value = |name| named(args, name).map_err(|()| usage());
        let (bind, url, cert, key) = (
            value("--webtransport-bind")?,
            value("--webtransport-url")?,
            value("--webtransport-cert")?,
            value("--webtransport-key")?,
        );
        let is_self_signed = args.iter().any(|arg| arg == "--webtransport-self-signed");
        let is_rig = args.iter().any(|arg| arg == "--rig");
        let Some(bind) = bind else {
            let is_any = args
                .iter()
                .any(|arg| WEBTRANSPORT_FLAGS.contains(&arg.as_str()));
            let is_refused = is_any || is_lone_rig(args, is_rig_role);
            return if is_refused { Err(usage()) } else { Ok(None) };
        };
        let (Ok(bind), Some(url)) = (bind.parse::<SocketAddr>(), url) else {
            return Err(usage());
        };
        let made = match (cert, key, is_self_signed) {
            (Some(cert), Some(key), false) => {
                WebTransport::with_certificate(bind, &url, cert.as_ref(), key.as_ref(), is_rig)
            }
            // A self-signed certificate is the rig's alone.
            (None, None, true) if is_rig => WebTransport::self_signed_rig(bind, &url),
            _ => return Err(usage()),
        };
        made.map(Some).map_err(|error| {
            eprintln!("{error}");
            ExitCode::FAILURE
        })
    }

    pub(super) fn print_endpoint(splice: &Splice) {
        if let Some(addr) = splice.webtransport_addr() {
            println!("{addr}");
        }
    }

    pub(super) async fn bind(
        addr: SocketAddr,
        assets: Option<PathBuf>,
        webtransport: WebTransport,
        stun_addr: Option<String>,
    ) -> std::io::Result<Splice> {
        Splice::bind_webtransport_with_stun(addr, assets, webtransport, stun_addr).await
    }

    #[cfg(feature = "meter")]
    pub(super) async fn metered(
        addr: SocketAddr,
        assets: Option<PathBuf>,
        meter: super::metered::Meter,
        webtransport: WebTransport,
        stun_addr: Option<String>,
    ) -> std::io::Result<Splice> {
        Splice::metered_webtransport_with_stun(addr, assets, meter, webtransport, stun_addr).await
    }

    #[cfg(not(feature = "meter"))]
    pub(super) async fn metered(
        _: SocketAddr,
        _: Option<PathBuf>,
        meter: super::metered::Meter,
        _: WebTransport,
        _: Option<String>,
    ) -> std::io::Result<Splice> {
        match meter {}
    }

    pub(super) async fn bind_unproxied(
        addr: SocketAddr,
        accepted: AcceptedKeys,
        webtransport: WebTransport,
        stun_addr: Option<String>,
    ) -> std::io::Result<Splice> {
        Splice::bind_unproxied_webtransport_with_stun(addr, accepted, webtransport, stun_addr).await
    }

    #[cfg(feature = "meter")]
    pub(super) async fn metered_unproxied(
        addr: SocketAddr,
        meter: super::metered::Meter,
        accepted: AcceptedKeys,
        webtransport: WebTransport,
        stun_addr: Option<String>,
    ) -> std::io::Result<Splice> {
        Splice::metered_unproxied_webtransport_with_stun(
            addr,
            meter,
            accepted,
            webtransport,
            stun_addr,
        )
        .await
    }

    #[cfg(not(feature = "meter"))]
    pub(super) async fn metered_unproxied(
        _: SocketAddr,
        meter: super::metered::Meter,
        _: AcceptedKeys,
        _: WebTransport,
        _: Option<String>,
    ) -> std::io::Result<Splice> {
        match meter {}
    }
}

#[cfg(not(feature = "webtransport"))]
mod lanes {
    use std::{net::SocketAddr, path::PathBuf, process::ExitCode};

    use rdx_guest_link::Splice;

    use super::{is_lone_rig, WEBTRANSPORT_FLAGS};

    pub(super) enum WebTransport {}

    /// A splice built without the endpoint refuses its flags rather than starting without it,
    /// and `--rig` unless it came with handouts or `--unproxied`.
    pub(super) fn webtransport(
        args: &[String],
        is_rig_role: bool,
    ) -> Result<Option<WebTransport>, ExitCode> {
        let is_any = args
            .iter()
            .any(|arg| WEBTRANSPORT_FLAGS.contains(&arg.as_str()));
        if is_any || is_lone_rig(args, is_rig_role) {
            eprintln!("{}", rdx_words::guest::SPLICE_TOOL_NO_WEBTRANSPORT);
            return Err(ExitCode::FAILURE);
        }
        Ok(None)
    }

    pub(super) fn print_endpoint(_: &Splice) {}

    pub(super) async fn bind(
        _: SocketAddr,
        _: Option<PathBuf>,
        webtransport: WebTransport,
        _: Option<String>,
    ) -> std::io::Result<Splice> {
        match webtransport {}
    }

    pub(super) async fn metered(
        _: SocketAddr,
        _: Option<PathBuf>,
        _: super::metered::Meter,
        webtransport: WebTransport,
        _: Option<String>,
    ) -> std::io::Result<Splice> {
        match webtransport {}
    }

    pub(super) async fn bind_unproxied(
        _: SocketAddr,
        _: rdx_guest_link::route::AcceptedKeys,
        webtransport: WebTransport,
        _: Option<String>,
    ) -> std::io::Result<Splice> {
        match webtransport {}
    }

    pub(super) async fn metered_unproxied(
        _: SocketAddr,
        _: super::metered::Meter,
        _: rdx_guest_link::route::AcceptedKeys,
        webtransport: WebTransport,
        _: Option<String>,
    ) -> std::io::Result<Splice> {
        match webtransport {}
    }
}

/// The value after `name`, or `None` without `name`; `Err` when `name` is the last word or the
/// word after it is another flag.
fn named(args: &[String], name: &str) -> Result<Option<String>, ()> {
    let Some(index) = args.iter().position(|arg| arg == name) else {
        return Ok(None);
    };
    match args.get(index + 1) {
        Some(value) if !value.starts_with("--") => Ok(Some(value.clone())),
        _ => Err(()),
    }
}

/// The value after each `name`, in order; `Err` when one of them is the last word or the word
/// after it is another flag.
fn every_named(args: &[String], name: &str) -> Result<Vec<String>, ()> {
    let mut values = Vec::new();
    for (index, _) in args.iter().enumerate().filter(|(_, arg)| *arg == name) {
        match args.get(index + 1) {
            Some(value) if !value.starts_with("--") => values.push(value.clone()),
            _ => return Err(()),
        }
    }
    Ok(values)
}
