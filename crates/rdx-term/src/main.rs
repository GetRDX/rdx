//! `rdx-term tmux-rpc --protocol 2`: the phone app's tmux helper over SSH stdin and stdout.

use std::process::ExitCode;

const USAGE: &str = "usage: rdx-term tmux-rpc --protocol 2";
/// A wrong command line.
const USAGE_EXIT: u8 = 2;

fn main() -> ExitCode {
    // `args_os`: `args` panics on an argument that is not UTF-8 instead of refusing it.
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if args != ["tmux-rpc", "--protocol", "2"] {
        eprintln!("{USAGE}");
        return ExitCode::from(USAGE_EXIT);
    }
    serve()
}

#[cfg(unix)]
fn serve() -> ExitCode {
    use std::path::PathBuf;
    use std::time::Duration;

    use rdx_term::runtime::{serve, Options};
    use rdx_term::tmux::Tmux;

    const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
    const POLL_INTERVAL: Duration = Duration::from_secs(1);

    // Tests point this at a stand-in; the default is the `tmux` on the account's PATH, as
    // the Node helper used.
    let program =
        std::env::var_os("RDX_TERM_TMUX").map_or_else(|| PathBuf::from("tmux"), PathBuf::from);
    let home = std::env::var("HOME")
        .ok()
        .filter(|home| home.starts_with('/'))
        .unwrap_or_default();
    let options = Options {
        tmux: Tmux::new(program, COMMAND_TIMEOUT),
        home,
        helper_version: env!("CARGO_PKG_VERSION").to_owned(),
        poll_interval: POLL_INTERVAL,
    };
    let code = serve(std::io::stdin(), std::io::stdout().lock(), options);
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}

#[cfg(not(unix))]
fn serve() -> ExitCode {
    eprintln!("rdx-term: tmux-rpc runs only on Unix hosts");
    ExitCode::from(USAGE_EXIT)
}
