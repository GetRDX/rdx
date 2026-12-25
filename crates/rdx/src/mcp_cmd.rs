//! `rdx mcp`: an MCP server on stdio that lets an agent operate a remote machine through an
//! RDX session (`docs/superpowers/specs/2026-10-17-agent-mcp-design.md`). The server itself
//! is the `rdx-agent` crate; this command hands it this computer's device list, the way to
//! turn a host an agent names into a join target, and the folder for its allowlist and log.
//! `rdx mcp --headed` hands it the windows the RDX app has open instead (`headed`).
//!
//! Only builds made with the `agent-mcp` feature carry it. In any other build the command
//! says so and does nothing. While it serves, standard output holds MCP
//! messages and nothing else.
//!
//! Agent control is the owner's switch for it (`rdx mcp on|off|status`, and the Settings card
//! of `rdx tui`), saved in `cli-settings.json` (`local_settings`). It is a security gate and
//! fails closed: `rdx mcp` reads it as it starts, before it reads a request or makes a
//! session, and refuses unless it is on; and the server asks it again before every tool
//! call, so turning it off stops a running agent at its next action and closes the session
//! the server held. A setting that cannot be read is off.
//!
//! The agent server is free: it needs no RDX account or plan (`docs/app-plans.md`).

use std::io::Write;

#[cfg(feature = "agent-mcp")]
mod headed;
#[cfg(feature = "agent-mcp")]
mod serve;
#[cfg(feature = "agent-mcp")]
mod stop;

/// The words after `rdx mcp` that save or show agent control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    /// `status`.
    Show,
    /// `on` or `off`.
    Set(bool),
}

/// `rdx mcp on|off|status`: saves or shows agent control. Only a build that serves agents
/// has it, and says so where it has not, as `rdx mcp` does. `on` needs a terminal on its
/// input and output: an agent runs commands in a shell without one, so it does not turn
/// itself back on by running `rdx mcp on`. That binds agents that work through `rdx mcp`,
/// not a program running as the same account, which can edit the switch file. `off` and
/// `status` run anywhere.
pub fn run_control(control: Control, output: &mut impl Write) -> Result<(), String> {
    control_here(control, output)
}

#[cfg(feature = "agent-mcp")]
fn is_in_a_terminal() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

#[cfg(feature = "agent-mcp")]
fn control_here(control: Control, output: &mut impl Write) -> Result<(), String> {
    if control == Control::Set(true) && !is_in_a_terminal() {
        return Err(rdx_words::agent::control::ON_NEEDS_A_TERMINAL.into());
    }
    let dir = crate::local_settings::folder()?;
    let line = control_in(&dir, control)?;
    writeln!(output, "{line}").map_err(|_| crate::OUTPUT_ERROR.to_string())
}

/// A build without the feature has no agent to control.
#[cfg(not(feature = "agent-mcp"))]
fn control_here(_control: Control, _output: &mut impl Write) -> Result<(), String> {
    Err(rdx_words::agent::MCP_NOT_BUILT.into())
}

/// What `control` says for the settings in `dir`, after saving what it saves.
#[cfg(feature = "agent-mcp")]
fn control_in(dir: &std::path::Path, control: Control) -> Result<String, String> {
    use crate::local_settings::{self, Change, Read};
    use rdx_words::agent::control as words;
    match control {
        Control::Show => {
            let status = match local_settings::read(dir) {
                Read::Unreadable(reason) => words::status_unreadable(&reason),
                read if read.agent_control().is_on() => words::STATUS_ON.into(),
                Read::Saved(_) => words::STATUS_OFF.into(),
            };
            let allowlist = rdx_agent::allowlist_path(dir);
            Ok(format!(
                "{status}\n{}\n{}",
                words::status_folder(&dir.display().to_string()),
                words::status_allowlist(&allowlist.display().to_string())
            ))
        }
        Control::Set(is_on) => {
            local_settings::save(dir, &Change::AgentControl(is_on))
                .map_err(|error| words::not_saved(&error.to_string()))?;
            Ok(if is_on {
                words::SAVED_ON
            } else {
                words::SAVED_OFF
            }
            .into())
        }
    }
}

/// Why agent control as `read` found it lets no agent act, or None where it is on. A setting
/// that cannot be read is off, and the sentence says why.
#[cfg(feature = "agent-mcp")]
pub(crate) fn control_refusal(read: &crate::local_settings::Read) -> Option<String> {
    use crate::local_settings::Read;
    use rdx_words::agent::control as words;
    match read {
        Read::Unreadable(reason) => Some(words::unreadable(reason)),
        Read::Saved(_) if read.agent_control().is_on() => None,
        Read::Saved(_) => Some(words::OFF.into()),
    }
}

#[cfg(feature = "agent-mcp")]
fn serve(output: &mut impl Write, is_headed: bool) -> Result<(), String> {
    serve::run(output, is_headed)
}

/// A build without the feature has no server to run.
#[cfg(not(feature = "agent-mcp"))]
fn serve(_output: &mut impl Write, _is_headed: bool) -> Result<(), String> {
    Err(rdx_words::agent::MCP_NOT_BUILT.into())
}

/// Serves an agent: with `is_headed`, through a window the RDX app has open, else through a
/// session of its own.
pub fn run(output: &mut impl Write, is_headed: bool) -> Result<(), String> {
    serve(output, is_headed)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `rdx mcp on` saves turns agent control back on for the start and every tool
    /// call. The binary's own test (`tests/cli.rs`) has `off`, `status` and the refusals, and
    /// cannot run `on`, which needs a terminal.
    #[cfg(feature = "agent-mcp")]
    #[test]
    fn rdx_mcp_on_turns_agent_control_back_on() {
        use crate::local_settings;
        use crate::state_file::test_support::TempDir;
        use rdx_words::agent::control as words;
        let dir = TempDir::new();
        local_settings::save(&dir.0, &local_settings::Change::AgentControl(false)).unwrap();
        assert_eq!(
            control_in(&dir.0, Control::Set(true)),
            Ok(words::SAVED_ON.into())
        );
        assert_eq!(control_refusal(&local_settings::read(&dir.0)), None);
    }

    #[cfg(not(feature = "agent-mcp"))]
    #[test]
    fn a_build_without_the_feature_refuses_agent_control_in_the_shared_words() {
        for control in [Control::Show, Control::Set(true), Control::Set(false)] {
            let mut output = Vec::new();
            assert_eq!(
                run_control(control, &mut output),
                Err(rdx_words::agent::MCP_NOT_BUILT.to_owned())
            );
            assert!(output.is_empty());
        }
    }

    #[cfg(not(feature = "agent-mcp"))]
    #[test]
    fn a_build_without_the_feature_refuses_in_the_shared_words() {
        for is_headed in [false, true] {
            let mut output = Vec::new();
            assert_eq!(
                run(&mut output, is_headed),
                Err(rdx_words::agent::MCP_NOT_BUILT.to_owned())
            );
            assert!(output.is_empty(), "nothing is printed to standard output");
        }
    }
}
