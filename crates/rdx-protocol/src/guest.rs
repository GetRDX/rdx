//! What every component agrees on about where a guest link goes: which authorities are this
//! computer's own, so that a page, a splice, billing or a guest may be reached there without
//! TLS, and which relay a build's channel trusts as its own.

use std::net::{Ipv4Addr, Ipv6Addr};

/// Whether the authority at the start of `rest` is a loopback IP address, with or without a
/// port. A name is not one, since it may resolve elsewhere, and neither is anything with user
/// information, whose host is what follows the `@`.
pub fn names_loopback(rest: &str) -> bool {
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.contains(['@', '\\']) {
        return false;
    }
    let (host, port, is_v6) = match authority.strip_prefix('[') {
        Some(bracketed) => match bracketed.split_once(']') {
            Some((host, "")) => (host, None, true),
            Some((host, after)) => match after.strip_prefix(':') {
                Some(port) => (host, Some(port), true),
                None => return false,
            },
            None => return false,
        },
        None => match authority.split_once(':') {
            Some((host, port)) => (host, Some(port), false),
            None => (authority, None, false),
        },
    };
    if let Some(port) = port {
        let valid_port = !port.is_empty()
            && port.bytes().all(|byte| byte.is_ascii_digit())
            && port.parse::<u16>().is_ok_and(|number| number != 0);
        if !valid_port {
            return false;
        }
    }
    if is_v6 {
        host.parse::<Ipv6Addr>()
            .is_ok_and(|address| address.is_loopback())
    } else {
        host.parse::<Ipv4Addr>()
            .is_ok_and(|address| address.is_loopback())
    }
}

/// The relay RDX runs for the development channel's guest links, where a development build
/// was compiled without `RDX_DEVELOPMENT_RELAY`. A link to it opens without asking the person
/// first.
pub const DEVELOPMENT_RELAY: &str = "relay.getrdx.io";

/// The relay a development build's guest links go through in place of [`DEVELOPMENT_RELAY`],
/// where it was compiled with `RDX_DEVELOPMENT_RELAY` (a host name, checked by the build
/// script): the staging stack's relay (`docs/staging.md`), so that development links are
/// metered by the staging account service and never by production's.
const DEVELOPMENT_RELAY_OVERRIDE: Option<&str> = option_env!("RDX_DEVELOPMENT_RELAY");

/// The relay a release build's guest links go through, where it was compiled with
/// `RDX_RELEASE_RELAY` (a host name, checked by the build script). Without it a release build
/// names no relay of its own.
const RELEASE_RELAY: Option<&str> = option_env!("RDX_RELEASE_RELAY");

/// The relay this build's channel trusts as its own, by host name and at any port, over TLS:
/// the relay a development build was compiled with, else [`DEVELOPMENT_RELAY`], on the
/// development channel, the relay a release build was compiled
/// with on the release channel, and none on any other. A link to anywhere else is opened only
/// once the person said where it goes is where they meant to connect.
pub fn built_in_relay() -> Option<&'static str> {
    relay_with(crate::CHANNEL, RELEASE_RELAY, DEVELOPMENT_RELAY_OVERRIDE)
}

fn relay_with(
    channel: &str,
    release: Option<&'static str>,
    development: Option<&'static str>,
) -> Option<&'static str> {
    match channel {
        "development" => Some(development.unwrap_or(DEVELOPMENT_RELAY)),
        "release" => release,
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each channel trusts its own relay: development the hosted one, release the one it was
    /// compiled with or none, and any other channel none.
    #[test]
    fn each_channel_trusts_only_its_own_relay() {
        let release = Some("relay.example.com");
        assert_eq!(
            relay_with("development", release, None),
            Some(DEVELOPMENT_RELAY)
        );
        assert_eq!(relay_with("release", release, None), release);
        assert_eq!(relay_with("release", None, None), None);
        assert_eq!(relay_with("beta", release, None), None);
        assert_eq!(relay_with("", release, None), None);
    }

    /// A development build compiled with its own relay (a staging one) trusts that relay and
    /// not the hosted default; the release channel never takes the development one.
    #[test]
    fn a_development_build_trusts_the_relay_it_was_compiled_with() {
        let staging = Some("relay-dev.example.com");
        assert_eq!(relay_with("development", None, staging), staging);
        assert_eq!(
            relay_with("development", None, None),
            Some(DEVELOPMENT_RELAY)
        );
        assert_eq!(relay_with("release", None, staging), None);
        assert_eq!(relay_with("beta", None, staging), None);
    }

    #[test]
    fn loopback_authority_validates_ip_port_and_delimiters() {
        for accepted in [
            "127.0.0.1",
            "127.0.0.1:9",
            "127.1.2.3/path?q=1#frag",
            "[::1]",
            "[::1]:49379/g/id",
        ] {
            assert!(names_loopback(accepted), "{accepted}");
        }
        for rejected in [
            "",
            "localhost:9",
            "192.0.2.1:9",
            "[2001:db8::1]:9",
            "[127.0.0.1]:9",
            "::1",
            "127.0.0.1:",
            "[::1]:",
            "127.0.0.1:0",
            "127.0.0.1:+80",
            "127.0.0.1:65536",
            "[::1]:garbage",
            r"127.0.0.1:80\evil",
            r"127.0.0.1\evil",
            "127.0.0.1@192.0.2.1",
        ] {
            assert!(!names_loopback(rejected), "{rejected}");
        }
    }
}
