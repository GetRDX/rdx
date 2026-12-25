//! `rdx mcp`: an MCP server on stdio that lets an agent operate a remote machine through an
//! RDX session (`docs/superpowers/specs/2026-10-17-agent-mcp-design.md`).
//!
//! [`mcp`] speaks JSON-RPC 2.0, one message per line; [`tools`] holds the tool table and
//! turns screenshot pixels and key names into what a [`Driver`] sends; [`policy`] decides
//! which hosts an agent may connect to and keeps the action log. [`HeadlessDriver`] answers
//! the trait with a viewer core session of its own.

mod clock;
pub mod driver;
mod headless;
mod held_keys;
pub mod input_note;
mod mcp;
pub mod nv12;
mod policy;
mod tools;

#[cfg(test)]
mod tests;

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

pub use driver::{
    AppWindowInfo, Button, ConnectInfo, ConnectRequest, DisplayInfo, Driver, DriverError,
    DriverErrorKind, Frame, HostDirectory, HostPlatformKind, HostView, LeaseView, NamedDevice,
    SessionInfo, Still, StillTarget, Stills, Unnamed,
};
pub use headless::{default_resolve, HeadlessDriver, HeadlessOptions, Resolve, Target};
pub use held_keys::HeldKeys;
pub use input_note::{input_note, InputPhase, SessionPhase};

/// Asked before every tool call whether the owner lets an agent act now: `rdx mcp`'s agent
/// control. An error is the sentence the agent is refused with; the call then runs not at
/// all, and the session the server holds is closed.
pub type Permit = Box<dyn Fn() -> Result<(), String>>;

/// Serves one agent until its input ends, then closes the session. `settings_dir` is the
/// CLI's settings folder, which holds the allowlist and the action log. `permit` is asked
/// before every tool call.
pub fn serve(
    input: impl BufRead,
    output: impl Write,
    driver: Box<dyn Driver>,
    hosts: Box<dyn HostDirectory>,
    settings_dir: PathBuf,
    permit: Permit,
) -> io::Result<()> {
    let clock = Box::new(clock::SystemClock);
    let tools = tools::Tools::new(driver, hosts, settings_dir, clock, permit);
    mcp::run(input, output, tools)
}

/// The file in `settings_dir` that names the hosts an agent may connect to, as `rdx mcp`
/// reads it.
pub fn allowlist_path(settings_dir: &Path) -> PathBuf {
    policy::allowlist_path(settings_dir)
}
