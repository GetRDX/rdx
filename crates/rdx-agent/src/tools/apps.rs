//! One application's window instead of the desktop: the applications a host can show alone
//! (`list_apps`), and the application a `connect` names. Both admit the one device the agent's
//! host names first, as `connect` does, so a host that is not allowed is asked nothing, and
//! ask about applications at that device's join, never at the agent's text. The directory
//! decides the rest: what the host lists, and whether the host can be reached.

use serde::Deserialize;

use super::session::MAX_HOST_CHARS;
use super::{ToolOutput, ToolResult, Tools};

const HOST_HELP: &str = "host is a paired LAN host's row id, or a name or join target, from \
    list_hosts";
const APP_HELP: &str = "app is an id or a name that list_apps shows";
const APP_WITH_DISPLAY: &str = "An application's window is shown on whichever display it is on: \
    ask for a display or an app, not both.";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ListAppsArgs {
    host: String,
}

impl Tools {
    pub(super) fn list_apps(&mut self, args: ListAppsArgs) -> ToolResult {
        let host = args.host.trim().to_owned();
        if host.is_empty() || host.chars().count() > MAX_HOST_CHARS {
            return Err(HOST_HELP.into());
        }
        // The device the text names, asked at its join: the text may not name it to a lookup.
        let join = self.policy.admit(&host, self.hosts.as_ref())?;
        let apps = self.hosts.apps(&join)?;
        Ok(ToolOutput::json(&apps))
    }

    /// The application text `connect` was given, checked: None for the desktop. Nothing is
    /// asked of the host or the directory here.
    pub(super) fn typed_app(
        app: Option<&str>,
        display: Option<u8>,
    ) -> Result<Option<&str>, String> {
        let Some(typed) = app else {
            return Ok(None);
        };
        let typed = typed.trim();
        if typed.is_empty() || typed.chars().count() > MAX_HOST_CHARS {
            return Err(APP_HELP.into());
        }
        if display.is_some() {
            return Err(APP_WITH_DISPLAY.into());
        }
        Ok(Some(typed))
    }

    /// The identifier `connect` opens on the device admitted at `join` for the checked `app`
    /// the agent typed, None for the desktop. Asked last, after the allowlist and every
    /// argument check, and before anything of the host.
    pub(super) fn app_to_open(
        &self,
        join: &str,
        typed: Option<&str>,
    ) -> Result<Option<String>, String> {
        typed
            .map(|typed| self.hosts.app_to_open(join, typed))
            .transpose()
    }
}
