//! Saving one of the host's settings and reading what the running host did about it.

use crate::host_confirm::Heard;
use rdx_control::app_bridge::{HostSetting, HostTook, NotChanged};

/// Saves `setting` as `on` and reports what came back. Prints nothing.
///
/// Err(None) where this platform has no such setting.
pub fn set(setting: HostSetting, on: bool) -> Result<HostTook, Option<NotChanged>> {
    if crate::discovery::state_dir_override().is_some() {
        return Err(Some(NotChanged::Isolated));
    }
    let heard = match setting {
        HostSetting::Lan => crate::host_lan::change(on),
        HostSetting::Audio => crate::host_audio::change(on),
        HostSetting::Mic => mic(on).ok_or(None)?,
        HostSetting::MediaInsideTailscale => media(on).ok_or(None)?,
        HostSetting::Web => web(on).ok_or(None)?,
        HostSetting::GuestDirectP2p => guest_direct_p2p(on).ok_or(None)?,
        HostSetting::Elevated => return elevation(on),
    };
    heard.map(took).map_err(|_| Some(NotChanged::NotSaved))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn mic(on: bool) -> Option<Result<Heard, String>> {
    Some(crate::host_mic::change(on))
}

/// Windows has no host microphone forwarding setting yet.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn mic(_on: bool) -> Option<Result<Heard, String>> {
    None
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
fn media(on: bool) -> Option<Result<Heard, String>> {
    Some(crate::host_media::change(on))
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
fn media(_on: bool) -> Option<Result<Heard, String>> {
    None
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn web(on: bool) -> Option<Result<Heard, String>> {
    Some(crate::host_web::change(on))
}

/// Linux has no Web Connect host yet.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn web(_on: bool) -> Option<Result<Heard, String>> {
    None
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn guest_direct_p2p(on: bool) -> Option<Result<Heard, String>> {
    Some(crate::host_p2p::change(on))
}

/// Linux has no host direct peer-to-peer setting yet.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn guest_direct_p2p(_on: bool) -> Option<Result<Heard, String>> {
    None
}

#[cfg(target_os = "windows")]
fn elevation(on: bool) -> Result<HostTook, Option<NotChanged>> {
    rdx_session::access::elevation::set_installed(on).map_err(|_| Some(NotChanged::NotSaved))?;
    Ok(match live_elevation() {
        Ok(None) => HostTook::NoHost,
        Ok(Some(now)) if now == on => HostTook::Confirmed,
        Ok(Some(_)) => HostTook::NotFollowed,
        Err(()) => HostTook::Unchecked,
    })
}

#[cfg(not(target_os = "windows"))]
fn elevation(_on: bool) -> Result<HostTook, Option<NotChanged>> {
    Err(None)
}

#[cfg(target_os = "windows")]
fn live_elevation() -> Result<Option<bool>, ()> {
    use crate::own_host::{Elevation, Run};
    match crate::own_host::poll_run() {
        Run::No => Ok(None),
        Run::Unreadable => Err(()),
        Run::Yes(detail) => match detail.elevation {
            Some(Elevation::Elevated) => Ok(Some(true)),
            Some(Elevation::NotElevated) => Ok(Some(false)),
            Some(Elevation::Unread) | None => Err(()),
        },
    }
}

/// What the wait for the running host's word ended on, as the app is told it.
fn took(heard: Heard) -> HostTook {
    match heard {
        Heard::NoHost => HostTook::NoHost,
        Heard::Confirms => HostTook::Confirmed,
        Heard::Another => HostTook::NotConfirmed,
        Heard::Silent => HostTook::NotFollowed,
        Heard::Unknown => HostTook::Unchecked,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only the host's word that the saved setting is in effect is told as confirmed: a host
    /// that says another word, says none, or cannot be read is never.
    #[test]
    fn only_the_hosts_confirming_word_is_told_as_confirmed() {
        assert_eq!(took(Heard::Confirms), HostTook::Confirmed);
        assert_eq!(took(Heard::NoHost), HostTook::NoHost);
        for heard in [Heard::Another, Heard::Silent, Heard::Unknown] {
            assert_ne!(took(heard), HostTook::Confirmed, "{heard:?}");
            assert_ne!(took(heard), HostTook::NoHost, "{heard:?}");
        }
        assert_eq!(took(Heard::Silent), HostTook::NotFollowed);
        assert_eq!(took(Heard::Unknown), HostTook::Unchecked);
    }
}
