//! A guest link as an app is handed it: the page's own address, `https://<authority>/g/<id>#<secret>`
//! (`http://` only to a loopback IP address), or the app's scheme,
//! `rdx://guest/<authority>/g/<id>#<secret>`. Either is read into the WebSocket address the
//! guest's side of the splice is dialled at, `wss://<authority>/g/<id>?side=guest`, and the
//! link. The app's scheme carries no `http` or `https`, so it is dialled over TLS unless its
//! authority is a loopback IP address, where a page and a splice run without it.
//!
//! Nothing here keeps or prints the fragment: [`GuestUrl`]'s `Debug` names the authority and
//! the link's short id, and an error is [`LinkParseError`], which says nothing of the text.

use std::{
    fmt,
    net::{Ipv4Addr, Ipv6Addr},
};

use crate::{GuestLink, LinkParseError};

/// The longest text read as a link. A link is far shorter: an authority, 26 characters of id
/// and 52 of secret.
const MOST: usize = 512;
/// The longest host name, and the longest label of one.
const NAME_MOST: usize = 253;
const LABEL_MOST: usize = 63;

pub struct GuestUrl {
    /// The host as it is compared, in lower case, an IPv6 address without its brackets.
    host: String,
    /// The host and the port as written, the host in lower case: what is dialled and shown.
    authority: String,
    secure: bool,
    loopback: bool,
    link: GuestLink,
}

impl GuestUrl {
    /// Reads a link of exactly one of the two shapes above, with nothing else in it: no user
    /// information, no query, no other path, no space and no escape. The scheme and the word
    /// `guest` are read in either case, the id and the secret only as the host wrote them.
    pub fn parse(text: &str) -> Result<Self, LinkParseError> {
        if text.len() > MOST {
            return Err(LinkParseError);
        }
        let (address, fragment) = text.split_once('#').ok_or(LinkParseError)?;
        let (scheme, rest) = address.split_once("://").ok_or(LinkParseError)?;
        let (rest, written_secure) = match scheme.to_ascii_lowercase().as_str() {
            "https" => (rest, Some(true)),
            "http" => (rest, Some(false)),
            "rdx" => (app_scheme_rest(rest)?, None),
            _ => return Err(LinkParseError),
        };
        let (authority, id) = rest.split_once("/g/").ok_or(LinkParseError)?;
        let Authority { host, authority } = Authority::read(authority).ok_or(LinkParseError)?;
        let loopback = rdx_protocol::guest::names_loopback(&authority);
        let secure = match written_secure {
            Some(false) if !loopback => return Err(LinkParseError),
            Some(secure) => secure,
            None => !loopback,
        };
        let link = GuestLink::parse(id.as_bytes(), fragment.as_bytes())?;
        Ok(Self {
            host,
            authority,
            secure,
            loopback,
            link,
        })
    }

    /// The guest's side of the splice: `wss://`, or `ws://` to a loopback IP address written
    /// with `http://` or the app's scheme.
    pub fn dial(&self) -> String {
        let scheme = if self.secure { "wss" } else { "ws" };
        format!(
            "{scheme}://{}/g/{}?side=guest",
            self.authority,
            self.link.id().text()
        )
    }

    /// Where the link goes, to show the person: the host in lower case, and the port when one
    /// was written. It never holds the secret.
    pub fn authority(&self) -> &str {
        &self.authority
    }

    pub fn link(&self) -> &GuestLink {
        &self.link
    }

    /// Whether the person is asked before the link is opened: always, unless it goes over TLS
    /// to this build's own relay (`rdx_protocol::guest::built_in_relay`) or to this computer
    /// at a loopback IP address.
    pub fn needs_confirmation(&self) -> bool {
        let is_relay = self.secure && rdx_protocol::guest::built_in_relay() == Some(&*self.host);
        !(self.loopback || is_relay)
    }
}

impl fmt::Debug for GuestUrl {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("GuestUrl")
            .field("authority", &self.authority)
            .field("secure", &self.secure)
            .field("id", &self.link.id())
            .finish()
    }
}

/// What follows `rdx://`: the word `guest` and a slash, then the authority.
fn app_scheme_rest(rest: &str) -> Result<&str, LinkParseError> {
    const WORD: &str = "guest/";
    match rest.get(..WORD.len()) {
        Some(word) if word.eq_ignore_ascii_case(WORD) => Ok(&rest[WORD.len()..]),
        _ => Err(LinkParseError),
    }
}

struct Authority {
    host: String,
    authority: String,
}

impl Authority {
    /// A host name, an IPv4 address or a bracketed IPv6 address, then at most a port of 1 to
    /// 65535 written without a sign or a leading zero.
    fn read(text: &str) -> Option<Self> {
        let (host, shown, port) = match text.strip_prefix('[') {
            Some(bracketed) => {
                let (address, after) = bracketed.split_once(']')?;
                address.parse::<Ipv6Addr>().ok()?;
                let port = match after {
                    "" => None,
                    after => Some(after.strip_prefix(':')?),
                };
                let host = address.to_ascii_lowercase();
                (host.clone(), format!("[{host}]"), port)
            }
            None => {
                let (host, port) = match text.split_once(':') {
                    Some((host, port)) => (host, Some(port)),
                    None => (text, None),
                };
                if host.parse::<Ipv4Addr>().is_err() && !is_host_name(host) {
                    return None;
                }
                let host = host.to_ascii_lowercase();
                (host.clone(), host, port)
            }
        };
        let authority = match port {
            Some(port) if is_port(port) => format!("{shown}:{port}"),
            Some(_) => return None,
            None => shown,
        };
        Some(Self { host, authority })
    }
}

/// Letters, digits and inner hyphens in labels of 1 to 63, 253 at most in all, without a
/// trailing dot. A last label of digits only is refused, so that something read as an address
/// elsewhere (`127.1`) is never dialled as a name.
fn is_host_name(host: &str) -> bool {
    let is_label = |label: &str| {
        (1..=LABEL_MOST).contains(&label.len())
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            && !label.starts_with('-')
            && !label.ends_with('-')
    };
    let last_is_number = host
        .rsplit('.')
        .next()
        .is_some_and(|last| last.bytes().all(|byte| byte.is_ascii_digit()));
    (1..=NAME_MOST).contains(&host.len()) && host.split('.').all(is_label) && !last_is_number
}

/// Digits only, 1 to 65535, as the number is written.
fn is_port(port: &str) -> bool {
    port.bytes().all(|byte| byte.is_ascii_digit())
        && port
            .parse::<u16>()
            .is_ok_and(|number| number != 0 && number.to_string() == port)
}
