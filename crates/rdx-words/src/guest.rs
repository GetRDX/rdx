//! What a guest link's page says to the person who opened the link, and what a host says to
//! its owner about the links it holds. A link is named by its short id, which the caller puts
//! in; nothing here names the secret.

/// The one sentence a guest is told when a link does not open: an unknown id, an expired
/// link, a wrong secret and a failed handshake all read the same, so a guest cannot tell a
/// live link with a wrong fragment from a dead one.
pub const LINK_OPENS_NOTHING: &str = "This link opens nothing now.";

/// Said where a build was compiled without the key that guest plans are signed with.
pub const NO_PLAN_KEY: &str = "This build has no guest plan key, so it cannot mint a guest link.";

/// Said where a build's guest plan key is not an Ed25519 public key.
pub const PLAN_KEY_UNREADABLE: &str =
    "This build's guest plan key could not be read, so it cannot mint a guest link.";

/// Said where a build's channel has no guest plans.
pub const NO_PLAN_CHANNEL: &str = "This build's channel has no guest plans.";

/// Said where the plan file named could not be read from disk.
pub const PLAN_UNREADABLE: &str = "The plan file could not be read.";

/// Said, as a warning, where the plan file named can be read by other accounts or its group:
/// any program that can read a plan can ask this computer's host for a link with it.
pub const PLAN_READABLE_BY_OTHERS: &str = "Other accounts on this computer can read this plan file, and anything that can read it can ask for a guest link with it. Make it readable only by you (chmod 600).";

/// Said where a plan's signature, form or channel is not one this build accepts.
pub const PLAN_REJECTED: &str = "The plan file is not a guest plan this build accepts.";

/// Said where a plan's end has passed.
pub const PLAN_ENDED: &str = "The plan has ended, so it allows no new link.";

pub const LINK_EMPTY: &str = "A guest link must last at least one second.";

pub const LINK_TOO_LONG: &str = "A guest link cannot last that long.";

/// Said where the splice is not `wss://`, or `ws://` on a loopback address, or has a query or a
/// fragment of its own: the host dials a splice elsewhere only over TLS.
pub const SPLICE_ADDRESS: &str = "The splice address must start with wss://, or with ws:// on a loopback address such as 127.0.0.1, and have no query or fragment.";

/// Said where the page is not `https://`, or `http://` on a loopback address, or has a query or
/// a fragment of its own: the page reads the link's secret, so it comes elsewhere only over TLS.
pub const PAGE_ADDRESS: &str = "The page address must start with https://, or with http:// on a loopback address such as 127.0.0.1, and have no query or fragment.";

/// Said where the billing address is not `https://`, or `http://` on a loopback address: the
/// host's reports carry its links' tickets.
pub const BILLING_ADDRESS: &str = "The billing address must start with https://, or with http:// on a loopback address such as 127.0.0.1, and be at most 2048 bytes.";

/// Said where the splice address is longer than a guest link request carries.
pub const SPLICE_TOO_LONG: &str =
    "The splice address is too long for a guest link request: 2048 bytes at most.";

/// Said where the page address is longer than a guest link request carries.
pub const PAGE_TOO_LONG: &str =
    "The page address is too long for a guest link request: 2048 bytes at most.";

#[macro_export]
macro_rules! guest_bandwidth_help {
    () => {
        "Guest video adjusts automatically to the connection. Use the viewer's quality settings to set manual limits."
    };
}

/// How `rdx host guest` is run, said where its words do not parse. The services are this
/// build's own unless named.
pub const USAGE: &str = concat!(
    "Run rdx host guest [--seconds <n>] [--input] [--audio] [--splice <url>] [--page <url>] [--plan <file>] [--billing <url>], rdx host guest list, or rdx host guest revoke <id>.\n",
    crate::guest_bandwidth_help!(),
);

/// How `/host guest` is run in `rdx tui`, said where its words do not parse.
pub const TUI_USAGE: &str = concat!("Usage: /host guest [--seconds <n>] [--input] [--audio] [--splice <url>] [--page <url>] [--plan <file>] [--billing <url>], /host guest off, /host guest list, or /host guest revoke <id>.\n",
    crate::guest_bandwidth_help!(),
);

/// `rdx host guest list`: said where the account has no guest links.
pub const LINKS_NONE: &str = "You have no guest links.";

/// `rdx host guest revoke`: said where the id is not one a guest link has.
pub const REVOKE_BAD_ID: &str =
    "That isn't a guest link ID. List your guest links to find the ID, or paste the whole link.";

/// `rdx host guest revoke`: said when the link is revoked, or was already.
pub fn link_revoked(id: &str) -> String {
    format!("Revoked guest link {id}. Anyone using it is disconnected within a few seconds.")
}

/// `rdx host guest revoke`: said where the signed-in account holds no such link.
pub fn link_missing(id: &str) -> String {
    format!("No guest link {id} on your account.")
}

/// `rdx host guest list` and `revoke`: said where billing could not be reached or answered
/// in a way these commands cannot read.
pub const LINKS_UNREACHABLE: &str =
    "RDX couldn't reach your guest links just now. Check your connection and try again.";

/// Said where a service a link needs is not named and this build has none of its own: release
/// builds name none yet.
pub const NO_SERVICES: &str =
    "This build of RDX has no guest link service built in. Name --splice, --page and --plan.";

/// Said where more than a day is asked for: a plan lasts a day at most, and a link never
/// outlives its plan.
pub const LINK_PAST_A_DAY: &str = "A guest link can last a day at most, as its plan does.";

/// Said where `rdx host guest` could not take Ctrl+C for itself, before any link is minted.
pub const SIGNALS_FAILED: &str =
    "Ctrl+C could not be set to turn the link off, so no link was minted.";

/// Said where the part of the host that holds the link went away before the link closed.
pub const HOST_LOST: &str = "The guest link host stopped before the link closed.";

pub const RANDOM_FAILED: &str = "The system random source failed, so no link was minted.";

/// Said where the screen stopped being captured, so no further guest can see it.
pub const SCREEN_FAILED: &str = "This computer's screen can no longer be captured for a guest.";

/// Said where the screen could not be captured when the host started.
pub const SCREEN_UNAVAILABLE: &str = "This computer's screen could not be captured for a guest.";

/// Said where a Windows RDX Host that runs as administrator was asked for a link with input,
/// which it opens none of.
pub const ELEVATED_INPUT: &str = "This RDX Host runs as administrator, so it opens no guest link that lets the guest use the pointer and the keyboard. Ask without --input, or run RDX Host without administrator rights.";

/// Said where the running RDX Host was built without guest links.
pub const HOST_NOT_SERVED: &str = "This RDX Host was built without guest links.";

/// Said where the running RDX Host is stopping or restarting, and so mints no link.
pub const HOST_STOPPING: &str = "The RDX Host is stopping, so it mints no guest link.";

/// Said where a Mac's RDX Host refused the program that asked for a guest link: only the
/// RDX app or command-line tool signed by the host's own publisher may ask, and this one is not it
/// (a build of the source, for one, which the linker signs ad hoc).
pub const ASKER_NOT_RDX_CLI: &str = "Only the RDX app or command-line tool signed by the same publisher as this RDX Host can ask it for a guest link.";

/// Said where a Mac's RDX Host could not check the code of the program that asked for a guest
/// link, and so refused it: the Security framework gave an error, or the program's file was
/// replaced while it ran (a new build over a running `rdx`).
pub const ASKER_UNCHECKED: &str = "This RDX Host could not check the program that asked it for a guest link, so it opens none. If that rdx was replaced while it ran, run it again.";

/// Said where a Mac's RDX Host could not read its own publisher from its signature (one signed
/// ad hoc has none), so it cannot tell who may ask it for a guest link.
pub const HOST_TEAM_UNREADABLE: &str =
    "This RDX Host could not read its publisher from its own signature, so it opens no guest link.";

/// Said where the RDX Host could not take a guest-link request just now.
pub const HOST_UNAVAILABLE: &str =
    "The RDX Host could not take the guest link request just now. Try again.";

/// Said by `rdx host guest` on a Mac or on Windows where no RDX Host runs to share the screen
/// (on Windows, none in this sign-in session).
pub const NO_HOST: &str =
    "No RDX Host is running on this computer. Start it with rdx host, then try again.";

/// Said by `rdx host guest` on a Mac or on Windows while `RDX_STATE_DIR` is set: the running
/// host is the installed RDX's, which such a run does not ask.
pub const ISOLATED: &str =
    "The running RDX Host is not asked for a guest link while RDX_STATE_DIR is set.";

/// Said where the running RDX Host closed the request before any answer. A host from before
/// guest links does so every time, and a host at its limit of control connections once.
pub const HOST_UNANSWERED: &str = "The running RDX Host closed the guest link request without answering. Try again, and update RDX if it goes on.";

/// Said where the part of the host that holds guest links could not start.
pub const HOST_START_FAILED: &str = "The guest link host could not start.";

pub fn links_full(most: usize) -> String {
    format!("This host already holds {most} guest links. Turn one off first.")
}

pub fn dialing(link: &str) -> String {
    format!("Link {link} is dialing the splice.")
}

pub fn waiting(link: &str) -> String {
    format!("Link {link} reached the splice and waits for its guest.")
}

/// The splice could not be reached: `cause` is one of the `DIAL_*` words below.
pub fn unreachable(link: &str, cause: &str, retry_secs: u64) -> String {
    format!("Link {link} could not reach the splice: {cause}. It dials again in {retry_secs} s.")
}

pub const DIAL_ADDRESS: &str = "its address could not be read";
pub const DIAL_CONNECT: &str = "the connection failed";
pub const DIAL_TLS: &str = "TLS did not verify";
pub const DIAL_UPGRADE: &str = "it did not open a WebSocket";
pub const DIAL_TIMEOUT: &str = "it did not answer in time";

pub fn splice_closed(link: &str) -> String {
    format!("The splice closed link {link}'s dial before a guest came. It dials again.")
}

/// What a guest may do besides seeing the screen: use the pointer and the keyboard (its link was
/// minted with `--input`), and hear this computer's sound (its link was minted with `--audio` and
/// the host offered it sound). The host knows that it offered sound, not that the guest listens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GuestMay {
    pub input: bool,
    pub sound: bool,
}

/// What a guest does on this computer, by what it may do.
fn sees(may: GuestMay) -> &'static str {
    match (may.sound, may.input) {
        (false, false) => "sees this screen",
        (false, true) => "sees this screen and may use the pointer and the keyboard",
        (true, false) => "sees this screen and may hear its sound",
        (true, true) => {
            "sees this screen, may hear its sound and may use the pointer and the keyboard"
        }
    }
}

/// A guest is in: what it sees, whether the host offered it this computer's sound, and whether
/// it may use the pointer and the keyboard.
pub fn admitted(link: &str, may: GuestMay) -> String {
    format!("A guest opened link {link}. It {}.", sees(may))
}

/// Said after `admitted` where the link was minted with `--audio` and this host gave its guest
/// no sound to hear: a host that shares no sound with guests (Windows for now, Linux, or a Mac
/// built without Direct audio).
pub const NO_SOUND: &str =
    "Its link offers sound, but this computer shares no sound with guests, so the guest hears none.";

/// A dial named an id this host does not hold. Nothing more is known of who dialled.
pub fn refused_unknown(link: &str) -> String {
    format!("Link {link}'s dial carried an id this host does not hold, and was refused.")
}

/// Whoever dialled may have seen only the id in a path, so nothing more is said.
pub fn refused_unproven(link: &str) -> String {
    format!("A dial on link {link} did not prove it holds the link, and was refused.")
}

/// Message 1 opened under the link's key after the link expired.
pub fn refused_expired(link: &str) -> String {
    format!("A guest opened link {link} after it expired, and was refused.")
}

pub fn busy(link: &str) -> String {
    format!("A guest opened link {link} while another guest held the screen, and was told so.")
}

pub fn unavailable(link: &str) -> String {
    format!("A guest opened link {link}, but the screen can no longer be captured.")
}

/// The host was held for a session of its owner's: one being let in, open, or not yet
/// confirmed let go. No guest is let in beside it.
pub fn refused_owner_session(link: &str) -> String {
    format!(
        "A guest opened link {link} while this host was held for a session of your own, and was refused."
    )
}

pub fn unfinished(link: &str) -> String {
    format!("A guest on link {link} did not finish the handshake.")
}

pub fn guest_left(link: &str) -> String {
    format!("The guest on link {link} left.")
}

pub fn session_stale(link: &str) -> String {
    format!("The guest connection on link {link} stalled. It ended so the guest can reconnect.")
}

pub fn session_link_off(link: &str) -> String {
    format!("Link {link} was turned off, and its guest was disconnected.")
}

pub fn session_link_expired(link: &str) -> String {
    format!("Link {link} expired, and its guest was disconnected.")
}

pub fn session_screen_failed(link: &str) -> String {
    format!("The guest on link {link} was disconnected: the screen could not be captured.")
}

pub fn session_damaged(link: &str) -> String {
    format!("The guest on link {link} was disconnected: its connection was damaged.")
}

/// The host was taken for a session of its owner's, as one is let in, which may yet not
/// begin. It comes before a guest.
pub fn session_owner_session(link: &str) -> String {
    format!(
        "The guest on link {link} was disconnected: this host was taken for a session of your own, which comes before a guest."
    )
}

/// The guest-link host stopped (the RDX Host on a Mac), which ends every session it serves.
pub fn session_host_stopped(link: &str) -> String {
    format!("The guest on link {link} was disconnected: the guest link host stopped.")
}

pub fn closed_expired(link: &str) -> String {
    format!("Link {link} has expired and opens nothing now.")
}

pub fn closed_off(link: &str) -> String {
    format!("Link {link} is turned off and opens nothing now.")
}

pub fn closed_screen(link: &str) -> String {
    format!("Link {link} opens nothing now: the screen can no longer be captured.")
}

/// The guest-link host stopped before anyone turned the link off or it expired.
pub fn closed_host_stopped(link: &str) -> String {
    format!("Link {link} opens nothing now: the guest link host stopped.")
}

/// Billing registered the link, so it is shown next. A revoke where billing lists it reaches
/// this host only when it next asks, so the words say how long that can take.
pub fn registered(link: &str) -> String {
    format!(
        "Billing registered link {link}. Revoking it in your account turns it off here when this host next asks, within about a minute."
    )
}

/// The host could not ask billing whether the link was revoked. Said once until it can.
pub fn billing_unreachable(link: &str) -> String {
    format!(
        "This host could not ask billing whether link {link} was revoked. The link stays on until billing answers."
    )
}

/// The link was revoked where billing lists it, and this host has turned it off.
pub fn closed_revoked(link: &str) -> String {
    format!("Link {link} was revoked in your account, so this host turned it off. It opens nothing now.")
}

/// Billing would not register the link, so this host turned it off before showing it: `why`
/// is one of the `BILLING_*` words below.
pub fn closed_unbilled(link: &str, why: &str) -> String {
    format!(
        "Billing would not register link {link}: {why}. This host turned it off without showing it."
    )
}

pub const BILLING_FORBIDDEN: &str = "another plan already holds its id, so mint a new link";
pub const BILLING_CONFLICT: &str = "it is registered with another host name or control";
pub const BILLING_BAD_END: &str = "it would end after its plan does";
pub const BILLING_ENDED: &str = "the link or its plan has ended";
pub const BILLING_UNKNOWN_ISSUE: &str = "billing does not know this plan's usage key";
pub const BILLING_UNAVAILABLE: &str = "billing could not be reached or did not answer";

/// What billing lists a host by when the system gives it no name.
pub const UNNAMED_HOST: &str = "Unnamed computer";

/// Said where billing is asked of a bare plan file, which has no usage key to sign tickets with.
pub const NO_USAGE_KEY: &str =
    "Billing needs a plan bundle, which carries the plan's usage key. This plan file has none.";

/// Said where the guest link host was built without billing reports.
pub const BILLING_NOT_SERVED: &str = "This guest link host was built without billing reports.";

/// Said where the guest link host could not hand a link to its billing reports.
pub const BILLING_START_FAILED: &str =
    "The guest link host could not report the link to billing just now, so no link was minted.";

/// Said where the host sent a billed link before saying billing registered it: it is not shown.
pub const LINK_UNREGISTERED: &str =
    "The guest link host sent the link before billing registered it, so it is not shown.";

/// `rdx tui`: said while the interface asks its guest-link host for a link.
pub const TUI_MINTING: &str = "Minting a guest link…";

/// `rdx tui`: said where `/host guest` is asked while a link is live. The interface holds one.
pub const TUI_ONE_LINK: &str =
    "A guest link is live already. Turn it off first with /host guest off.";

/// `rdx tui`: said where `/host guest off` finds no link.
pub const TUI_NO_LINK: &str = "No guest link is live.";

/// `rdx tui`: said once the interface asked its host to turn the link off, until the host says
/// it is.
pub const TUI_TURNING_OFF: &str = "Turning the guest link off…";

/// `rdx tui`: the guest-link card, above the link.
pub const TUI_CARD_SEND: &str = "Send this link to the one person it is for:";

/// `rdx tui`: the guest-link card, under the link, by what the link allows. The card is drawn
/// before any host has said whether it gives sound, so a link that asked for sound says only that
/// its guest may be offered it (`sound` is the link's ask here, not the host's word).
pub fn tui_card_sees(may: GuestMay) -> String {
    let sees = match (may.sound, may.input) {
        (false, _) => sees(may),
        (true, false) => "sees this screen and may be offered its sound",
        (true, true) => {
            "sees this screen, may be offered its sound and may use the pointer and the keyboard"
        }
    };
    format!("Whoever opens it {sees}.")
}

/// `rdx tui`: the guest-link card's keys.
pub const TUI_CARD_KEYS: &str = "x turns the link off. Esc closes this card and forgets the link.";

/// `rdx tui`: said where the guest-link card is closed while its link stays live.
pub const TUI_FORGOTTEN: &str =
    "The guest link is no longer shown, and stays live until it ends. /host guest off turns it off.";

/// `rdx tui`: the quit card while a guest link is live.
pub const TUI_QUIT_LIVE: &str = "A guest link is live. Quitting turns it off.";

/// `rdx tui`: the quit card while a guest link is live and a guest is in.
pub const TUI_QUIT_GUEST_IN: &str = "A guest sees this screen now and is disconnected too.";

/// `rdx tui`: the quit card's choice that turns the link off and leaves.
pub const TUI_QUIT_TURN_OFF: &str = "Turn the link off and quit";

/// `rdx tui`: the host quit card's line while a guest link is live too.
pub const TUI_QUIT_HOST_TOO: &str = "The guest link is turned off too.";

/// `rdx tui`: said on the way out while the guest-link host is stopped.
pub const TUI_LEAVING: &str = "Turning off the guest link before exiting…";

/// RDX Host's menu-bar item while a guest is in.
pub const MENU_TITLE: &str = "RDX \u{25CF} Guest";

/// RDX Host's menu while a guest is in, by what the guest may do.
pub fn menu_guest(may: GuestMay) -> String {
    if may == GuestMay::default() {
        return "Guest connected: sees this screen only".to_owned();
    }
    format!("Guest connected: {}", sees(may))
}

/// Whether a guest is in on a host, by what the guest may do.
fn guest_in(guest: Option<GuestMay>) -> String {
    match guest {
        None => "no guest is in".to_owned(),
        Some(may) => format!("a guest {}", sees(may)),
    }
}

/// `rdx host status`: the guest links a running host says it holds, and whether a guest is in.
pub fn status_links(live: u8, guest: Option<GuestMay>) -> String {
    let links = match live {
        1 => "It holds 1 guest link".to_owned(),
        live => format!("It holds {live} guest links"),
    };
    format!("{links}; {}.", guest_in(guest))
}

/// `rdx tui`: the host card's Guest links row, saying what `status_links` says.
pub fn row_links(live: u8, guest: Option<GuestMay>) -> String {
    format!("{live} live; {}", guest_in(guest))
}

/// `rdx host guest` without `--plan`: said on standard error as the signed-in account is asked
/// for a plan for the link.
pub fn getting_plan(email: &str) -> String {
    format!("Getting a guest plan for {email}…")
}

/// No RDX account is signed in on this computer. `sign_in` is the command that signs in where
/// it is read: `rdx auth login` in a terminal, `/auth login` in the interface.
pub fn account_signed_out(sign_in: &str) -> String {
    format!("Guest links use your RDX account. Sign in first with {sign_in}, then try again.")
}

/// The saved sign-in was turned down when it was renewed, or cannot be read.
pub fn account_sign_in_ended(sign_in: &str) -> String {
    format!(
        "Your RDX sign-in on this computer has ended. Sign in again with {sign_in}, then try \
         again."
    )
}

/// A build made without the account service's address or the plan key.
pub const ACCOUNT_NO_SERVICE: &str = "This build of RDX can't sign in to an RDX account, so it \
    can't get a guest plan. Name a plan file with --plan.";

/// The account service could not be reached to renew the sign-in.
pub const ACCOUNT_UNREACHABLE: &str =
    "RDX couldn't reach your account just now. Check your connection and try again.";

/// The account service renewed the sign-in with an answer this build does not accept.
pub const ACCOUNT_UNCHECKED: &str = "RDX couldn't renew your sign-in: the answer it got isn't \
    one this build accepts. Try again later, or update rdx.";

/// The issuer's `unentitled`: the account has no entitled guest link subscription and no pass.
pub const PLAN_UNENTITLED: &str = "Your RDX account has no guest link plan or pass now. You can \
    get one on the pricing page, then try again.";

/// The issuer's `capped`: the subscription's data for this period is used up.
pub const PLAN_CAPPED: &str = "Your RDX account has used all the guest link data its plan \
    includes for now, so it can't get a guest plan.";

/// The issuer could not be reached, or answered with neither a plan nor a refusal.
pub const PLAN_UNREACHABLE: &str =
    "RDX couldn't get a guest plan just now. Check your connection and try again.";

/// The issuer refused by a code of its own (`unavailable`, `pass_duration`, ...).
/// Unknown codes map to a generic sentence so raw backend internals are never echoed.
pub fn plan_refused(code: &str) -> String {
    match code {
        "unentitled" => PLAN_UNENTITLED,
        "capped" => PLAN_CAPPED,
        "unavailable" => "RDX's guest plan service is temporarily unavailable. Try again later.",
        "pass_duration" => {
            "That guest link duration is not allowed by your pass. Try a shorter duration."
        }
        "rate_limited" => "Too many guest plan requests right now. Wait a moment and try again.",
        "unauthorized" | "forbidden" => {
            "Your RDX account is not authorized to request a guest plan right now. Sign in again and try again."
        }
        _ => "RDX's guest plan service could not issue a plan right now. Try again later.",
    }
    .to_owned()
}

/// `rdx-guest-plan`, the development plan issuer: how it is run, said where its words do not
/// parse.
pub const PLAN_TOOL_USAGE: &str = "Run rdx-guest-plan --generate-key --key <new private key file>, rdx-guest-plan --key <private key file> --end <unix seconds> --out <plan file> [--bundle], or rdx-guest-plan fetch --issuer <issue-plan url> --out <new plan bundle> [--token-file <file>]. Without --token-file, fetch reads the access token from RDX_GUEST_TOKEN.";

/// `rdx-guest-plan fetch`: said where no access token was given. The token is never said.
pub const PLAN_TOOL_TOKEN: &str =
    "No access token: set RDX_GUEST_TOKEN, or name a file that holds it with --token-file.";

/// `rdx-guest-plan fetch`: said where the issuer's address is not one a plan may come from.
pub const PLAN_TOOL_ISSUER_ADDRESS: &str = "The issuer address must start with https://, or with http:// on a loopback address such as 127.0.0.1.";

/// `rdx-guest-plan fetch`: said where the issuer could not be reached or answered no plan.
pub const PLAN_TOOL_ISSUE_FAILED: &str =
    "The issuer could not be reached, or did not answer with a plan. Nothing was written.";

/// `rdx-guest-plan fetch`: the issuer refused, by its own code (`unentitled`, `capped`, ...).
/// Unknown codes map to a generic sentence so raw backend internals are never echoed.
pub fn plan_tool_refused(code: &str) -> String {
    match code {
        "unentitled" => {
            "The issuer refused the plan because this account has no active guest link plan or pass. Nothing was written."
        }
        "capped" => {
            "The issuer refused the plan because this account reached its guest link data limit. Nothing was written."
        }
        "unavailable" => "The issuer is temporarily unavailable. Nothing was written.",
        "pass_duration" => "The issuer refused the requested plan duration. Nothing was written.",
        "rate_limited" => {
            "The issuer rate-limited this request. Wait a moment and try again. Nothing was written."
        }
        "unauthorized" | "forbidden" => {
            "The issuer did not accept this access token. Nothing was written."
        }
        _ => "The issuer refused the plan request. Nothing was written.",
    }
    .to_owned()
}

/// `rdx-guest-plan fetch`: said where the plan bundle file could not be made, which it never is
/// over an existing file.
pub const PLAN_TOOL_BUNDLE_EXISTS: &str =
    "The plan bundle file could not be created. It must not exist yet.";

/// `rdx-guest-plan fetch`: said where the plan bundle could not be written to its file.
pub const PLAN_TOOL_BUNDLE_UNWRITTEN: &str = "The plan bundle could not be written.";

/// `rdx-guest-plan`: said on Windows once a bundle is written, which holds a private key.
pub const PLAN_TOOL_BUNDLE_WINDOWS: &str = "On Windows the plan bundle file is not limited to its owner: it takes the permissions of its folder, so keep it in a folder only you can read.";

/// `rdx-guest-plan fetch`: said where this build cannot fetch plans.
pub const PLAN_TOOL_NO_FETCH: &str =
    "This rdx-guest-plan was built without fetch. Build it with the billing feature.";

/// `rdx-guest-plan fetch`: said once the bundle is written, by the kind the issuer named.
pub fn plan_tool_fetched(kind: &str) -> String {
    format!("Wrote a plan bundle for a {kind} plan. Pass it to --plan, with --billing.")
}

/// `rdx-guest-plan`: said where the private key file could not be read.
pub const PLAN_TOOL_KEY_UNREADABLE: &str = "The private key file could not be read.";

/// `rdx-guest-plan`: said where the private key file does not hold a 32-byte seed.
pub const PLAN_TOOL_KEY_SIZE: &str = "The private key file must hold exactly 32 bytes.";

/// `rdx-guest-plan`: said where a new private key file could not be made, which it never is
/// over an existing file.
pub const PLAN_TOOL_KEY_EXISTS: &str =
    "The private key file could not be created. It must not exist yet.";

/// `rdx-guest-plan`: said where the new private key could not be written to its file.
pub const PLAN_TOOL_KEY_UNWRITTEN: &str = "The private key could not be written.";

/// `rdx-guest-plan`: said where the signed plan could not be written to its file.
pub const PLAN_TOOL_PLAN_UNWRITTEN: &str = "The plan file could not be written.";

/// `rdx-guest-plan`: said where the system random source failed, before any file is written.
pub const PLAN_TOOL_RANDOM: &str = "The system random source failed, so nothing was written.";

/// `rdx-guest-splice`: how it is run, said where its words do not parse.
pub const SPLICE_TOOL_USAGE: &str = "Run rdx-guest-splice --bind <address:port> [--assets <dir>] [--meter <report-relay url> --secret-file <file> [--client-ip-header <name>]] [--webtransport-bind <address:port> --webtransport-url <https://host[:port]> (--webtransport-cert <pem> --webtransport-key <pem> | --rig --webtransport-self-signed) [--rig] | --handout-key <file> --handout-to <host[:port]> [--rig]]; rdx-guest-splice --unproxied --bind <address:port> --route-accept <64 hex> [--route-accept <64 hex>] [--meter <report-relay url> --secret-file <file> [--client-ip-header <name>]] [--webtransport-bind <address:port> --webtransport-url <https://host[:port]> (--webtransport-cert <pem> --webtransport-key <pem> | --webtransport-self-signed)] [--rig] for the direct machine; rdx-guest-splice --assets <dir> --check to check a page package and exit; or rdx-guest-splice --handout-key-new <file> to make a handout key, or --handout-key-public <file> to print its public half, and exit. Without --secret-file, the secret is read from GUEST_SPLICE_SECRET, or on the direct machine from GUEST_UNPROXIED_SPLICE_SECRET. Behind a reverse proxy, --client-ip-header names the header it puts the guest's address in. Never give --webtransport-bind to a splice behind a proxy: its UDP endpoint would publish the relay's own address. The handout flags go only with each other, never with --webtransport-bind or --unproxied. The direct machine meters unless it is a rig's (--rig), and takes neither --assets nor a handout flag.";

/// `rdx-guest-splice --unproxied`: said where it is started with `--assets` or a handout flag.
pub const SPLICE_TOOL_UNPROXIED_REFUSED: &str = "The direct machine (--unproxied) serves no page and hands out nothing, so it takes neither --assets nor any --handout flag.";

/// `rdx-guest-splice --unproxied`: said where it is started with neither `--meter` nor `--rig`.
pub const SPLICE_TOOL_UNPROXIED_METER: &str = "The direct machine (--unproxied) meters what it carries. Start it with --meter, or with --rig on a measurement rig.";

/// `rdx-guest-splice --unproxied`: said where no `--route-accept` is given.
pub const SPLICE_TOOL_ROUTE_ACCEPT_MISSING: &str = "The direct machine (--unproxied) needs the public half of the protected relay's handout key. Give it with --route-accept, as rdx-guest-splice --handout-key-public prints it.";

/// `rdx-guest-splice --unproxied`: said where `--route-accept` is given more than twice.
pub const SPLICE_TOOL_ROUTE_ACCEPT_TOO_MANY: &str = "The direct machine accepts at most two handout keys, the old one and the new one while a key is rotated. Give --route-accept once or twice.";

/// `rdx-guest-splice --unproxied`: said where a `--route-accept` value is not a key's one
/// spelling.
pub const SPLICE_TOOL_ROUTE_ACCEPT_SPELLING: &str = "Each --route-accept must be a public key in its one spelling, 64 lower-case hex digits, as rdx-guest-splice --handout-key-public prints it.";

/// `rdx-guest-splice --unproxied`: said where a `--route-accept` value is not a public key.
pub const SPLICE_TOOL_ROUTE_ACCEPT_NOT_A_KEY: &str = "A --route-accept value is not a public key. Copy it again from rdx-guest-splice --handout-key-public.";

/// `rdx-guest-splice --unproxied`: said where a `--route-accept` value is a weak key.
pub const SPLICE_TOOL_ROUTE_ACCEPT_WEAK: &str = "A --route-accept value is a weak key, under which a ticket could be forged, so it is never accepted. Make a new handout key with rdx-guest-splice --handout-key-new.";

/// `rdx-guest-splice --unproxied`: said where one key is given to `--route-accept` twice.
pub const SPLICE_TOOL_ROUTE_ACCEPT_DUPLICATE: &str =
    "The same key was given to --route-accept twice. Give each key once.";

/// `rdx-guest-splice`: what to do about a page package the splice will not serve.
const SPLICE_PACKAGE_REMEDY: &str = "Install the splice and its page package together, from one relay package (scripts/relay/package.sh, docs/relay.md).";

/// `rdx-guest-splice`: said where a splice built for the relay is started without `--assets`.
pub const SPLICE_TOOL_ASSETS_REQUIRED: &str = "This splice was built for the relay together with a page package. Start it with --assets naming that package's directory.";

/// `rdx-guest-splice --check`: said where the page package in `dir` has every file and export
/// the guest page needs and, for a splice with a relay build id, that same id.
pub fn splice_package_matches(dir: &str, build_id: Option<&str>) -> String {
    match build_id {
        Some(id) => format!("The page package in {dir} has every file and export the guest page needs, and this splice's relay build id {id}."),
        None => format!("The page package in {dir} has every file and export the guest page needs. This splice has no relay build id, so none was checked."),
    }
}

/// `rdx-guest-splice`: said where the page package directory `dir` could not be read.
pub fn splice_package_unreadable(dir: &str, cause: &str) -> String {
    format!("The splice could not read the page package in {dir}: {cause}. {SPLICE_PACKAGE_REMEDY}")
}

/// `rdx-guest-splice`: said where the page package in `dir` lacks `file`, which the guest page
/// loads.
pub fn splice_package_missing(dir: &str, file: &str) -> String {
    format!("The page package in {dir} has no {file}, which the guest page loads, so the splice will not serve it. {SPLICE_PACKAGE_REMEDY}")
}

/// `rdx-guest-splice`: said where `file` of the page package in `dir` does not export `names`,
/// which the guest page imports from it.
pub fn splice_package_exports(dir: &str, file: &str, names: &[String]) -> String {
    let names = names.join(", ");
    format!("{file} in the page package in {dir} does not export {names}, which the guest page imports, so the splice will not serve it. {SPLICE_PACKAGE_REMEDY}")
}

/// `rdx-guest-splice`: said where the page package in `dir` carries another relay build id than
/// the splice's `expected`, or none.
pub fn splice_package_build_id(dir: &str, expected: &str, found: Option<&str>) -> String {
    let found = package_build_id(found);
    format!("The page package in {dir} has {found}, not this splice's relay build id {expected}, so the splice will not serve it. {SPLICE_PACKAGE_REMEDY}")
}

/// `rdx-guest-splice`: said as it starts anyway on a page package in `dir` that has every file
/// and export the guest page needs but another relay build id than its `expected`, or none.
pub fn splice_package_build_id_warning(dir: &str, expected: &str, found: Option<&str>) -> String {
    let found = package_build_id(found);
    format!("Warning: the page package in {dir} has {found}, not this splice's relay build id {expected}. The splice starts, since the package has every file and export the guest page needs, but the two were not shipped together and rdx-guest-splice --check refuses them. {SPLICE_PACKAGE_REMEDY}")
}

fn package_build_id(found: Option<&str>) -> String {
    match found {
        Some(id) => format!("relay build id {id:?}"),
        None => "no build-id file".to_owned(),
    }
}

/// `rdx-guest-splice`: said where `--meter` is asked of a splice built without metering.
pub const SPLICE_TOOL_NO_METER: &str =
    "This splice was built without metering. Build it with the meter feature.";

/// `rdx-guest-splice`: said where the meter's address is not one billing may be reached at.
pub const SPLICE_TOOL_METER_ADDRESS: &str = "The meter address must start with https://, or with http:// on a loopback address such as 127.0.0.1.";

/// `rdx-guest-splice`: said where the splice secret is missing, unreadable, shorter than 32
/// characters or not printable. The secret itself is never said.
pub const SPLICE_TOOL_SECRET: &str =
    "The splice secret could not be read, or is shorter than 32 printable characters.";

/// `rdx-guest-splice`: said where `--client-ip-header` does not name an HTTP header.
pub const SPLICE_TOOL_CLIENT_IP_HEADER: &str =
    "The client address header must be an HTTP header name of at most 64 characters, such as CF-Connecting-IP.";

/// `rdx-guest-splice`: said where the HTTP client for the meter could not be built.
pub const SPLICE_TOOL_CLIENT: &str = "The splice could not build its connection to billing.";

/// `rdx-guest-splice`: said where it could not listen on the address asked.
pub const SPLICE_TOOL_BIND: &str = "The splice could not listen on that address.";

/// `rdx-guest-splice`: said where `--handout-to` is not an authority in a browser's one spelling.
pub const SPLICE_TOOL_HANDOUT_TO: &str = "The handout address must be host[:port] as a browser spells it, such as 192.0.2.7:4433: an IPv4 address, an IPv6 address in brackets or a lower-case name, with a port only if it is not 443.";

/// `rdx-guest-splice`: said where the handout key file is missing, cannot be read or is not a
/// regular file. The key itself is never said.
pub const SPLICE_TOOL_HANDOUT_KEY_UNREADABLE: &str =
    "The handout key file could not be read, or is not a regular file.";

/// `rdx-guest-splice`: said where the handout key file lets its group or others in.
pub const SPLICE_TOOL_HANDOUT_KEY_MODE: &str = "The handout key file gives others than its owner access to it. Make it readable by its owner only (chmod 600) and start again.";

/// `rdx-guest-splice`: said where the handout key file does not hold one key in its one form.
pub const SPLICE_TOOL_HANDOUT_KEY_FORM: &str = "The handout key file must hold exactly 64 lower-case hex digits, with at most one newline after them.";

/// `rdx-guest-splice --handout-key-new`: said where something is already at the path.
pub const SPLICE_TOOL_HANDOUT_KEY_EXISTS: &str = "Something is already at that path. A handout key is written only to a new file, never over another.";

/// `rdx-guest-splice --handout-key-new`: said where the new key could not be written whole.
pub const SPLICE_TOOL_HANDOUT_KEY_UNWRITTEN: &str = "The handout key file could not be written.";

/// `rdx-guest-splice --handout-key-new`: said where the system random source failed, before any
/// file is written.
pub const SPLICE_TOOL_HANDOUT_KEY_RANDOM: &str =
    "The system random source failed, so no handout key was written.";

/// `rdx-guest-splice`: said on a system where the splice cannot tell who may read a file, so it
/// neither makes nor reads a handout key there.
pub const SPLICE_TOOL_HANDOUT_KEY_UNCHECKED: &str = "This system cannot say who may read the handout key file, so the splice keeps no handout key here. Run it on Linux or macOS.";

/// `rdx-guest-splice`: said where a WebTransport flag is given to a splice built without it.
pub const SPLICE_TOOL_NO_WEBTRANSPORT: &str =
    "This splice was built without WebTransport. Build it with the webtransport feature.";

/// `rdx-guest-splice`: said where `--webtransport-url` is not an origin in its one spelling.
pub const SPLICE_TOOL_WEBTRANSPORT_URL: &str = "The WebTransport address must be https:// and a lower-case host, with a port only if it is not 443, and nothing after it, such as https://relay.example:4433.";

/// `rdx-guest-splice`: said where `--webtransport-cert` cannot be read as a PEM certificate chain.
pub const SPLICE_TOOL_WEBTRANSPORT_CERTIFICATE: &str =
    "The splice could not read a certificate chain from the WebTransport certificate file.";

/// `rdx-guest-splice`: said where `--webtransport-key` cannot be read, or is not the
/// certificate's key.
pub const SPLICE_TOOL_WEBTRANSPORT_KEY: &str =
    "The splice could not read the WebTransport key file, or the key is not the certificate's.";

/// `rdx-guest-splice`: said where the certificate does not cover the host of `--webtransport-url`.
pub const SPLICE_TOOL_WEBTRANSPORT_NAME: &str =
    "The WebTransport certificate does not cover the host of the WebTransport address.";

/// `rdx-guest-splice`: said where the rig's self-signed certificate could not be made.
pub const SPLICE_TOOL_WEBTRANSPORT_SELF_SIGNED: &str =
    "The splice could not make its self-signed WebTransport certificate.";

/// What the RDX app asks before it opens a guest link that goes anywhere but its channel's own
/// relay or this computer. `host` is where the link goes, as the app shows it: its host and
/// port, never its secret.
pub fn connect_to(host: &str) -> String {
    format!("Connect to {host}?")
}

/// The button of that question that opens the link.
pub const CONNECT: &str = "Connect";

/// Said where the RDX app was handed something it does not read as a guest link.
pub const NOT_A_GUEST_LINK: &str = "This is not an RDX guest link.";

/// The command in each RDX app that reads a guest link from the clipboard and opens it the way
/// a link handed to the app would be opened.
pub const PASTE_GUEST_LINK: &str = "Paste Guest Link";

/// Said where the guest ended the session from the RDX app.
pub const YOU_DISCONNECTED: &str = "You disconnected.";

pub const RECONNECTING: &str = "Reconnecting…";

/// Direct peer-to-peer upgrade copy shared across guest viewer surfaces and host settings.
pub const DIRECT_P2P_TITLE: &str = "Direct peer-to-peer connection";
pub const DIRECT_P2P_NOTICE: &str = "Connecting directly reveals your IP address to the other computer and skips the relay. Both computers must agree first, and you can switch back to Relayed at any time.";
pub const DIRECT_P2P_TRY: &str = "Use direct connection";
pub const DIRECT_P2P_SAVE: &str = "Save for later";
pub const DIRECT_P2P_REVERT: &str = "Switch back to Relayed";
pub const DIRECT_P2P_CONNECTING: &str = "Trying direct connection...";
pub const DIRECT_P2P_UNAVAILABLE: &str = "Direct connection unavailable; staying on Relayed.";
pub const DIRECT_P2P_HOST_SETTING_LABEL: &str = "Allow direct peer-to-peer";
pub const DIRECT_P2P_HOST_SETTING_NOTE: &str = "Off by default. When on, a Web Connect or guest-link viewer who also agrees can connect directly instead of through the relay, revealing IP addresses to both sides.";
pub const DIRECT_P2P_STATUS_DIRECT: &str = "Direct (P2P)";
pub const DIRECT_P2P_STATUS_RELAYED: &str = "Relayed";
pub const DIRECT_P2P_STATUS_WAITING_HOST: &str = "Waiting for host";
pub const DIRECT_P2P_STATUS_HOST_OFF: &str = "Off on host";
pub const DIRECT_P2P_STATUS_CONNECTING: &str = "Connecting…";
pub const DIRECT_P2P_STATUS_UNAVAILABLE: &str = "Unavailable";
pub const DIRECT_P2P_ENABLE: &str = "Direct P2P…";
pub const DIRECT_P2P_TURN_OFF: &str = "Turn off direct P2P";
pub const DIRECT_P2P_STAY_RELAYED: &str = "Stay relayed";
pub const DIRECT_P2P_ALLOW_ONCE: &str = "Allow for this session";
pub const DIRECT_P2P_ALLOW_AND_SAVE: &str = "Allow and save for later";
pub const DIRECT_P2P_DISCLOSURE_BODY: &str = "Connecting directly exchanges IP addresses between this device and the remote computer for lower latency. Video, audio, and input stay end-to-end encrypted. Both sides must agree first, and you can switch back to Relayed at any time.";

/// Formats a relayed guest status with a secondary reason (e.g. `Relayed · Off on host`).
pub fn direct_p2p_relayed_status(detail: &str) -> String {
    format!("{DIRECT_P2P_STATUS_RELAYED} · {detail}")
}

/// Help lines for `rdx host p2p`, expanded inside `concat!` in `rdx`'s CLI help.
#[macro_export]
macro_rules! host_p2p_help {
    () => {
        "  host p2p          Show whether direct peer-to-peer is allowed for Web Connect and guest links, saved and in the running host\n  host p2p on|off   Allow direct peer-to-peer when both sides agree (reveals IP addresses), or keep relayed; off unless saved\n"
    };
}

/// Sentences of `rdx host p2p [on|off]`, kept in `rdx-words` so no user-facing wording lives
/// outside the shared words crate.
pub mod host_p2p {
    /// What `rdx host p2p` answers to any words but the ones it takes.
    pub const USAGE: &str = "Run rdx host p2p to see whether direct peer-to-peer connections are allowed for Web Connect and guest links, or rdx host p2p on or rdx host p2p off.";

    /// What `rdx host p2p on|off` answers in a run that `RDX_STATE_DIR` isolates.
    pub const ISOLATED: &str = "Direct peer-to-peer is a setting of the installed RDX, so it is not changed while RDX_STATE_DIR is set.";

    /// What `rdx host p2p` answers in a run that `RDX_STATE_DIR` isolates.
    pub const ISOLATED_VIEW: &str = "Direct peer-to-peer is a setting of the installed RDX, so it is not read while RDX_STATE_DIR is set.";

    /// Linux has no host direct peer-to-peer setting yet: every form is turned away without
    /// saving anything.
    pub const NO_SETTING: &str =
        "Direct peer-to-peer host setting is macOS and Windows only for now.";

    /// Said after every saved line.
    pub const SCOPE: &str = "Who may join is unchanged: direct peer-to-peer still requires both sides to agree and reveals IP addresses between host and viewer when used.";

    pub const SAVED_ON: &str = "Saved: direct peer-to-peer is on. A host that goes by this setting allows direct connections for Web Connect and guest links when the viewer also agrees.";
    pub const SAVED_OFF: &str = "Saved: direct peer-to-peer is off. A host that goes by this setting keeps Web Connect and guest links relayed.";

    pub const FOLLOWED_ON: &str = "The running host reads this setting once a second, and its report now says direct peer-to-peer is allowed when the viewer also agrees.";
    pub const FOLLOWED_OFF: &str = "The running host reads this setting once a second, and its report now says direct peer-to-peer is off (relayed only).";

    pub const NOT_CONFIRMED: &str =
        "The running host has not confirmed the change. Run rdx host p2p to check.";
    pub const NOT_FOLLOWED: &str = "The running host does not follow this setting.";
    pub const OLDER_HOST: &str =
        "The host running now is an older RDX and does not follow this setting.";

    pub const SAVED_STATUS_ON: &str = "Direct peer-to-peer is saved as on.";
    pub const SAVED_STATUS_OFF: &str = "Direct peer-to-peer is saved as off.";
    pub const SAVED_STATUS_UNREADABLE: &str =
        "The saved direct peer-to-peer setting cannot be read, which a host takes for off.";

    pub const HOST_STATUS_ON: &str = "The running host allows direct peer-to-peer when the viewer also agrees, revealing IP addresses to both sides.";
    pub const HOST_STATUS_OFF: &str = "The running host keeps Web Connect and guest links relayed.";

    pub const SAVED_WORD_ON: &str = "on";
    pub const SAVED_WORD_OFF: &str = "off";
    pub const SAVED_WORD_UNREADABLE: &str = "not readable, which a host takes for off";

    pub fn save_failed(reason: &str, saved_now: &str) -> String {
        format!("Could not save direct peer-to-peer: {reason}. Saved now: {saved_now}.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A guest offered this computer's sound is said to hear it wherever what the guest may do
    /// is said, and only a guest that may do nothing but watch is said to see the screen "only".
    /// The link's card, drawn before any host has said whether it gives sound, says only that
    /// the guest may be offered it, never that it may hear it.
    #[test]
    fn a_guest_that_may_hear_sound_is_said_so_and_never_to_see_the_screen_only() {
        for (input, sound) in [(false, false), (true, false), (false, true), (true, true)] {
            let may = GuestMay { input, sound };
            let menu = menu_guest(may);
            assert_eq!(menu.contains("only"), !input && !sound, "{menu}");
            let card = tui_card_sees(may);
            assert!(!card.contains("may hear"), "{card}");
            assert_eq!(card.contains("may be offered its sound"), sound, "{card}");
            assert_eq!(
                card.contains("may use the pointer and the keyboard"),
                input,
                "{card}"
            );
            for said in [
                menu,
                status_links(1, Some(may)),
                row_links(1, Some(may)),
                admitted("ABCD", may),
            ] {
                assert_eq!(said.contains("may hear its sound"), sound, "{said}");
                assert_eq!(
                    said.contains("may use the pointer and the keyboard"),
                    input,
                    "{said}"
                );
            }
        }
    }

    #[test]
    fn plan_refusals_map_known_codes_and_never_echo_unknown_codes() {
        let raw = "pg_internal_detail_12345";
        let user_msg = plan_refused(raw);
        assert!(!user_msg.contains(raw), "{user_msg}");
        let tool_msg = plan_tool_refused(raw);
        assert!(!tool_msg.contains(raw), "{tool_msg}");

        assert_eq!(plan_refused("unentitled"), PLAN_UNENTITLED);
        assert_eq!(plan_refused("capped"), PLAN_CAPPED);
        assert!(plan_refused("unavailable").contains("temporarily unavailable"));
        assert!(plan_tool_refused("unavailable").contains("Nothing was written."));
    }
}
