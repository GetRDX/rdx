//! `rdx host guest list` and `rdx host guest revoke <id>`: the signed-in account's guest links,
//! asked of billing's `guest-links` with the account's access token. Nothing here touches a
//! screen or a host: a link revoked is turned off by the host that serves it at its next ask.

use std::io::Write;
use std::time::SystemTime;

use rdx_account::{Account, Feature, Lock};
use rdx_guest_link::{Control, LinkStatus, LinksError, OwnedLink};
use rdx_words::guest as words;
use zeroize::Zeroizing;

use super::LinksCommand;
use crate::owner_table::{lines, now, printable, when};

/// The longest computer name the table shows.
const NAME_WIDTH: usize = 24;
const COLUMNS: [&str; 7] = [
    "ID",
    "COMPUTER",
    "ACCESS",
    "MADE",
    "EXPIRES",
    "LAST USED",
    "STATUS",
];

/// Lists the account's links, or revokes one. Blocks.
pub fn run_links(command: &LinksCommand, output: &mut impl Write) -> Result<(), String> {
    let billing = rdx_control::guest::built_in_billing().ok_or(words::NO_SERVICES)?;
    let sign_in = crate::auth_cmd::LOGIN;
    let account = crate::auth_cmd::account()
        .map_err(|lock| lock.owner_sentence(Feature::GuestLinks, sign_in))?;
    let lines = match command {
        LinksCommand::List => {
            let links = authorised(&account, sign_in, |token| {
                rdx_guest_link::list_links(&billing, token)
            })?
            .map_err(|error| sentence(error, sign_in, ""))?;
            table(&links, now())
        }
        LinksCommand::Revoke { id } => {
            authorised(&account, sign_in, |token| {
                rdx_guest_link::revoke_link(&billing, token, id)
            })?
            .map_err(|error| sentence(error, sign_in, id))?;
            vec![words::link_revoked(id)]
        }
    };
    for line in lines {
        writeln!(output, "{line}").map_err(|error| error.to_string())?;
    }
    output.flush().map_err(|error| error.to_string())
}

/// The account's links as billing lists them, newest first, each with its row as
/// `rdx host guest list` prints it (without the header), for the RDX app (`app_bridge`).
/// Blocks.
pub fn owned() -> Result<Vec<(OwnedLink, [String; 7])>, String> {
    let billing = rdx_control::guest::built_in_billing().ok_or(words::NO_SERVICES)?;
    let sign_in = rdx_words::app_bridge::SIGN_IN_PLACE;
    let account = crate::auth_cmd::account()
        .map_err(|lock| lock.owner_sentence(Feature::GuestLinks, sign_in))?;
    let mut links = authorised(&account, sign_in, |token| {
        rdx_guest_link::list_links(&billing, token)
    })?
    .map_err(|error| sentence(error, sign_in, ""))?;
    links.sort_by_key(|link| std::cmp::Reverse(link.created));
    let now = now();
    Ok(links
        .into_iter()
        .map(|link| {
            let row = row(&link, now);
            (link, row)
        })
        .collect())
}

/// `call` with the account's access token, asked again with a renewed one where billing turns
/// the saved one down. The outer error is the sentence of an account that cannot give a token.
fn authorised<T>(
    account: &Account,
    sign_in: &str,
    call: impl Fn(&Zeroizing<String>) -> Result<T, LinksError>,
) -> Result<Result<T, LinksError>, String> {
    let locked = |lock: Lock| lock.owner_sentence(Feature::GuestLinks, sign_in);
    let token = account.access_token(SystemTime::now()).map_err(locked)?;
    Ok(match call(&token) {
        Err(LinksError::SignedOut) => {
            let token = account
                .renewed_access_token(SystemTime::now())
                .map_err(locked)?;
            call(&token)
        }
        first => first,
    })
}

/// The owner's sentence for billing's answer, where `id` is the link a revoke named.
fn sentence(error: LinksError, sign_in: &str, id: &str) -> String {
    match error {
        LinksError::SignedOut => words::account_sign_in_ended(sign_in),
        LinksError::Missing => words::link_missing(id),
        LinksError::BadId => words::REVOKE_BAD_ID.to_owned(),
        LinksError::Address | LinksError::Unreachable | LinksError::Unexpected => {
            words::LINKS_UNREACHABLE.to_owned()
        }
    }
}

/// The links as a table, newest first, one line each under a header; the sentence for none.
fn table(links: &[OwnedLink], now: i64) -> Vec<String> {
    if links.is_empty() {
        return vec![words::LINKS_NONE.to_owned()];
    }
    let mut sorted: Vec<&OwnedLink> = links.iter().collect();
    sorted.sort_by_key(|link| std::cmp::Reverse(link.created));
    let mut rows = vec![COLUMNS.map(str::to_owned)];
    rows.extend(sorted.into_iter().map(|link| row(link, now)));
    lines(&rows)
}

fn row(link: &OwnedLink, now: i64) -> [String; 7] {
    let access = match link.control {
        Some(Control::ViewOnly) => "View",
        Some(Control::Input) => "Control",
        None => "-",
    };
    let status = match link.status(now) {
        LinkStatus::Active => "Active",
        LinkStatus::InUse => "In use",
        LinkStatus::Ended => "Ended",
        LinkStatus::Revoked => "Revoked",
        LinkStatus::Expired => "Expired",
    };
    [
        link.id.clone(),
        printable(
            link.host_name.as_deref().unwrap_or(words::UNNAMED_HOST),
            NAME_WIDTH,
        ),
        access.to_owned(),
        when(link.created, now),
        link.expires
            .map_or_else(|| "-".to_owned(), |at| when(at, now)),
        link.last_seen
            .map_or_else(|| "never".to_owned(), |at| when(at, now)),
        status.to_owned(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_792_663_200;

    fn link(id: char, patch: impl FnOnce(&mut OwnedLink)) -> OwnedLink {
        let mut link = OwnedLink {
            id: id.to_string().repeat(26),
            created: NOW - 300,
            expires: Some(NOW + 3300),
            control: Some(Control::ViewOnly),
            host_name: Some("Studio".into()),
            is_paired: false,
            last_seen: None,
            is_ended: false,
            is_revoked: false,
        };
        patch(&mut link);
        link
    }

    /// The owner's list: newest first, one line a link, a name that is not given as the
    /// fixed "Unnamed computer", and the status the link has now.
    #[test]
    fn the_table_lists_links_newest_first_with_their_status_and_times() {
        let older = link('A', |l| {
            l.created = NOW - 3 * 86_400;
            l.expires = Some(NOW - 2 * 86_400);
            l.host_name = None;
            l.control = Some(Control::Input);
            l.is_revoked = true;
        });
        let newer = link('B', |l| {
            l.is_paired = true;
            l.last_seen = Some(NOW - 120);
        });
        let lines = table(&[older, newer], NOW);
        let a = "A".repeat(26);
        let b = "B".repeat(26);
        assert_eq!(
            lines,
            [
                "ID                          COMPUTER          ACCESS   MADE        EXPIRES     LAST USED  STATUS".to_owned(),
                format!("{b}  Studio            View     5 min ago   in 55 min   2 min ago  In use"),
                format!("{a}  Unnamed computer  Control  3 days ago  2 days ago  never      Revoked"),
            ]
        );
        assert_eq!(table(&[], NOW), [words::LINKS_NONE]);
    }

    /// Each answer billing gives is said in the owner's words, a missing link by its id.
    #[test]
    fn billings_answers_are_said_in_the_owners_words() {
        let id = "A".repeat(26);
        assert_eq!(
            sentence(LinksError::Missing, "sign-in", &id),
            format!("No guest link {id} on your account.")
        );
        assert_eq!(
            sentence(LinksError::SignedOut, "rdx auth login", &id),
            words::account_sign_in_ended("rdx auth login")
        );
        assert_eq!(
            sentence(LinksError::Unexpected, "sign-in", &id),
            words::LINKS_UNREACHABLE
        );
        assert_eq!(
            words::link_revoked(&id),
            format!(
                "Revoked guest link {id}. Anyone using it is disconnected within a few seconds."
            )
        );
    }
}
