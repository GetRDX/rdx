//! Asking a host for the applications it can show alone, and settling a typed name against
//! them. Shared by `rdx stream` (a Mac or a Windows PC) and the agent's `list_apps` and
//! `connect` with `app` (`rdx mcp`, also on Linux), so nothing here prints or opens a window.

use super::{joined_for, this_computer, Typed};
use crate::stream_args::{is_bundle_identifier, pick, Pick};
use rdx_control::invalid;
use rdx_session::{AppsAnswer, HostApp};
use rdx_words::stream as words;
use std::io;

/// What the host a typed `value` names lists, with its refusals as the sentences an agent is
/// told. An apps request ends in `rdx_session::Error`, whose words are fixed
/// (`apps_failure`); a failure to resolve the host is `join_error`'s, which can name a
/// command line (the module doc of the agent's `serve/apps.rs` says what that leaves).
#[cfg(feature = "agent-mcp")]
pub fn listing_for_agent(value: &str) -> Result<Option<AppsAnswer>, String> {
    let joined = joined_of(value).map_err(|error| error.to_string())?;
    let Some(host) = joined.host.as_ref() else {
        return Ok(None);
    };
    let answer = query_apps(host).map_err(|error| error.to_string())?;
    answer
        .map(Some)
        .map_err(|error| apps_failure(error).to_string())
}

pub(super) fn joined_of(value: &str) -> io::Result<super::Joined> {
    let typed = Typed {
        value: value.to_owned(),
        saved: None,
    };
    joined_for(
        typed,
        &this_computer::lan_addresses(),
        this_computer::tailscale(),
    )
}

pub(super) fn query_apps(
    host: &rdx_session::PublicTarget,
) -> io::Result<Result<AppsAnswer, rdx_session::Error>> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(rdx_session::Session::query_apps(host)))
}

/// What a person is told of an apps request that ended in `error`. Only a host whose key this
/// computer saved ends one as closed.
pub(super) fn apps_failure(error: rdx_session::Error) -> io::Error {
    if error == rdx_session::Error::Closed {
        return invalid(&rdx_words::join::not_answered_as_saved("That computer"));
    }
    match crate::refusal::words(error) {
        Some(words) => invalid(words),
        None => invalid(&error.to_string()),
    }
}

/// The identifier the application `typed` settles to, given the host's `listing` (None where
/// it cannot be asked: the local network). A name the list does not hold, or holds twice,
/// opens nothing; a bundle identifier goes to the host as typed, which opens it or says it
/// cannot. `no_such` words the first refusal for whoever is told.
pub fn open_named(
    listing: Option<AppsAnswer>,
    typed: &str,
    no_such: fn(&str) -> String,
) -> io::Result<String> {
    match listing {
        Some(AppsAnswer::Listed { apps, .. }) => named(&apps, typed, false, no_such),
        Some(AppsAnswer::Unsupported) => {
            bundle_identifier(typed).ok_or_else(|| invalid(words::UNSUPPORTED))
        }
        None => bundle_identifier(typed).ok_or_else(|| invalid(words::LAN_NEEDS_BUNDLE)),
    }
}

fn bundle_identifier(typed: &str) -> Option<String> {
    is_bundle_identifier(typed).then(|| typed.to_owned())
}

/// The bundle identifier of what `typed` names among `apps`.
pub(super) fn named(
    apps: &[HostApp],
    typed: &str,
    takes_number: bool,
    no_such: fn(&str) -> String,
) -> io::Result<String> {
    match pick(apps, typed, takes_number) {
        Pick::One(app) => Ok(app.id.clone()),
        Pick::NoSuch if is_bundle_identifier(typed.trim()) => Ok(typed.trim().to_owned()),
        Pick::NoSuch => Err(invalid(&no_such(typed.trim()))),
        Pick::Many(apps) => {
            let names: Vec<&str> = apps.iter().map(|app| app.id.as_str()).collect();
            Err(invalid(&words::ambiguous(typed.trim(), &names)))
        }
    }
}
