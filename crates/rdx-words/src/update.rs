//! What `rdx update <machine>`, `/update <machine>` and a join that failed over another
//! build say of a computer's build and of updating it from here (the remote update design,
//! §7). The caller puts in the name the person typed for the computer (`machine`), the word
//! that names it to `rdx update` (`target`: the same name, or the address or saved id that
//! reaches it) and the builds, described by [`build`] or [`brief`].
//!
//! A sentence that tells what to type says `rdx update`; the interface says it as `/update`.

/// The title of the card that asks before another computer is updated.
pub const CONFIRM_TITLE: &str = "Update that computer's rdx?";

/// What that card says. The computer it is about stands under the title.
pub const CONFIRM_BODY: &str = "Asks that computer's host to download the newest rdx of its channel and restart its host with it. A session open there ends while the host restarts. If the new host does not start, the one before is started again; if neither starts, no host runs there until someone starts one.";

/// How much of a commit's revision is said.
const REVISION_SHOWN: usize = 12;

/// `2026-10-19 09:30 UTC` for a time in Unix seconds.
pub fn utc(seconds: u64) -> String {
    let days = i64::try_from(seconds / 86_400).unwrap_or(i64::MAX / 2);
    let of_day = seconds % 86_400;
    let (year, month, day) = civil_date(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        of_day / 3_600,
        of_day % 3_600 / 60
    )
}

/// The calendar date of the day `days` after 1970-01-01 (proleptic Gregorian).
fn civil_date(days: i64) -> (i64, i64, i64) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let of_era = shifted.rem_euclid(146_097);
    let year_of_era = (of_era - of_era / 1_460 + of_era / 36_524 - of_era / 146_096) / 365;
    let day_of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_part = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_part + 2) / 5 + 1;
    let month = if month_part < 10 {
        month_part + 3
    } else {
        month_part - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

fn short(revision: &str) -> &str {
    revision.get(..REVISION_SHOWN).unwrap_or(revision)
}

/// A build in full, as `rdx --version` names it and with the time its commit was made:
/// `rdx 0.2.0 (development 0123456789ab, committed 2026-10-19 09:30 UTC)`, or `rdx 0.2.0`
/// for a release.
pub fn build(version: &str, revision: Option<&str>, committed: Option<u64>) -> String {
    match revision.filter(|revision| !revision.is_empty()) {
        None => format!("rdx {version}"),
        Some(revision) => match committed {
            Some(seconds) => format!(
                "rdx {version} (development {}, committed {})",
                short(revision),
                utc(seconds)
            ),
            None => format!("rdx {version} (development {})", short(revision)),
        },
    }
}

/// A build in a few words: `0123456789ab, 2026-10-19 09:30 UTC` for a development build,
/// the version for a release.
pub fn brief(version: &str, revision: Option<&str>, committed: Option<u64>) -> String {
    match revision.filter(|revision| !revision.is_empty()) {
        None => version.to_owned(),
        Some(revision) => match committed {
            Some(seconds) => format!("{}, {}", short(revision), utc(seconds)),
            None => short(revision).to_owned(),
        },
    }
}

/// Which build a host reported, for `rdx update <machine> --check`.
pub fn host_runs(machine: &str, build: &str) -> String {
    format!("{machine} runs {build}.")
}

/// This computer's build, beside the host's.
pub fn this_runs(build: &str) -> String {
    format!("This computer runs {build}.")
}

/// The newest build the channel publishes.
pub fn published_is(build: &str) -> String {
    format!("The newest published build is {build}.")
}

/// The channel's newest build could not be read; the two computers' builds are still said.
pub fn published_unread(reason: &str) -> String {
    format!("The newest published build could not be read: {reason}")
}

/// The host is on another channel than this computer's, so the builds are not compared.
pub fn other_channel(machine: &str, host_channel: &str, this_channel: &str) -> String {
    format!(
        "{machine} is on the {host_channel} channel and this computer is on the {this_channel} channel, so their builds are not compared."
    )
}

/// How one computer's build stands to the newest published one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// `rdx update` there would install a newer build.
    Behind,
    /// It is the published build, or later than it.
    NotBehind,
    /// The two cannot be compared.
    Unknown,
}

/// Which computer is out of date, in lines. `target` is what `rdx update` is given to reach
/// the host.
pub fn verdict(machine: &str, target: &str, host: Standing, this: Standing) -> Vec<String> {
    let mut lines = Vec::new();
    if host == Standing::Behind {
        lines.push(format!(
            "{machine} is out of date. Update it with `rdx update {target}`."
        ));
    }
    if this == Standing::Behind {
        lines.push("This computer is out of date. Update it with `rdx update`.".to_owned());
    }
    if host == Standing::Unknown {
        lines.push(format!(
            "Whether {machine} is behind could not be told: its build and the published one cannot be compared."
        ));
    }
    if this == Standing::Unknown {
        lines.push(
            "Whether this computer is behind could not be told: its build and the published one cannot be compared."
                .to_owned(),
        );
    }
    if lines.is_empty() {
        lines.push("Neither is behind the newest published build.".to_owned());
    }
    lines
}

/// A host that does not answer the build question: it is from before remote updates, and
/// they are begun on that computer once.
pub fn before_remote_updates(machine: &str) -> String {
    format!(
        "{machine} runs an RDX build from before remote updates; update it once on that computer with `rdx update`."
    )
}

/// Which side of a connection runs the older build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Older {
    /// The host.
    Host,
    /// This computer.
    This,
    /// The host does not answer the build question, so it is older than the exchange.
    HostBeforeRemoteUpdates,
}

/// What a join that failed over another build ends with, in place of the generic failure.
/// `host` and `this` are [`brief`] builds.
pub fn older_build(older: Older, machine: &str, target: &str, host: &str, this: &str) -> String {
    match older {
        Older::Host => format!(
            "{machine} runs an older RDX build ({host}) than this computer ({this}). Update it with `rdx update {target}`."
        ),
        Older::This => format!(
            "This computer runs an older RDX build ({this}) than {machine} ({host}). Run `rdx update`."
        ),
        Older::HostBeforeRemoteUpdates => format!(
            "{machine} runs an RDX build from before remote updates, so it is older than this computer's ({this}) and may not speak its protocol. Update it once on that computer with `rdx update`."
        ),
    }
}

/// What a join that failed over another build is told: the builds' protocol numbers differ
/// ([`Cause::Older`]) or they match and the builds themselves are far apart ([`Cause::Apart`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    Older(Older),
    Apart(Apart),
}

/// How two builds that report the same protocol numbers stand to each other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Apart {
    /// The host's build is the older one.
    HostOlder,
    /// This computer's build is the older one.
    ThisOlder,
    /// The host's build is the newer one and no published build is newer than this
    /// computer's.
    HostUnpublished,
    /// The host's build is the newer one, and whether a newer build is published could not
    /// be read: the channel's manifest was not fetched in time, or could not be compared.
    /// No command is given, since none is known to help.
    ThisOlderUnread,
    /// Which is older could not be told.
    Unordered,
}

/// The sentence that replaces a join's generic failure. `host` and `this` are [`brief`]
/// builds.
pub fn join_cause(cause: Cause, machine: &str, target: &str, host: &str, this: &str) -> String {
    match cause {
        Cause::Older(older) => older_build(older, machine, target, host, this),
        Cause::Apart(apart) => builds_apart(apart, machine, target, host, this),
    }
}

/// Builds that report the same protocol numbers can still be too far apart to connect, as
/// when an answer changed without the numbers moving.
fn builds_apart(apart: Apart, machine: &str, target: &str, host: &str, this: &str) -> String {
    match apart {
        Apart::HostOlder => format!(
            "{machine} runs an older RDX build ({host}) than this computer ({this}). Builds that differ may not connect. Update it with `rdx update {target}`."
        ),
        Apart::ThisOlder => format!(
            "This computer runs an older RDX build ({this}) than {machine} ({host}). Builds that differ may not connect. Run `rdx update`."
        ),
        Apart::ThisOlderUnread => format!(
            "This computer's RDX build ({this}) is older, by commit order, than {machine}'s ({host}), and whether a newer build is published could not be read. Builds that differ may not connect."
        ),
        Apart::HostUnpublished => format!(
            "{machine} runs a build that is not published ({host}), newer than this computer's ({this}) and than any published build. Builds that differ may not connect. Install the same build on both computers."
        ),
        Apart::Unordered => format!(
            "{machine} runs a different RDX build ({host}) than this computer ({this}), and which is older could not be told. Builds that differ may not connect. Run `rdx update` here and `rdx update {target}` there to bring both to the newest published build."
        ),
    }
}

/// The host took the update request and started its updater.
pub fn started(machine: &str) -> String {
    format!(
        "{machine} has started updating; its host may restart. This takes up to a couple of minutes."
    )
}

/// The host answered that it runs the newest build there is.
pub fn up_to_date(machine: &str) -> String {
    format!("{machine} already runs the newest rdx.")
}

/// Its own build report, asked after the update, names a build other than the one before.
pub fn now_runs(machine: &str, build: &str) -> String {
    format!("{machine} now runs {build}.")
}

/// The updater found nothing newer and left the host running.
pub fn found_nothing_newer(machine: &str, build: &str) -> String {
    format!("{machine} found no newer build and runs {build}. Its host was left running.")
}

/// The update ended in failure at `step`, one word of the host's own receipt. The words
/// with `_without_install` are those of an update that installed nothing: the host ran
/// another build than the rdx installed there, and was to be started again with that rdx.
/// `check_unreachable` (the details were not fetched: no connection, an error status, or a stopped fetch) and `check_refused` say why reading the channel's newest build failed;
/// `check` does not.
pub fn failed_at(machine: &str, step: Option<&str>) -> String {
    match step {
        Some("check") => format!(
            "{machine} could not read the channel's newest build, so nothing was installed and its host keeps running."
        ),
        Some("check_unreachable") => format!(
            "{machine} could not fetch the newest build's details from its update channel, so nothing was installed and its host keeps running."
        ),
        Some("check_refused") => format!(
            "{machine}'s rdx refused the channel's newest build (run `rdx update` on {machine} to see why), so nothing was installed and its host keeps running."
        ),
        Some("install") => format!(
            "{machine} could not install the newest build; its old rdx and its host are still in place."
        ),
        Some("stop") => format!(
            "{machine} installed the newest rdx but could not stop its host to start it with it, so its host still runs the build it ran. Restart the host on that computer."
        ),
        Some("stop_without_install") => format!(
            "{machine} found no newer build, but its host runs another build than its installed rdx and could not be stopped to start it with that rdx, so its host still runs. Restart the host on that computer."
        ),
        Some("start") => format!(
            "{machine} installed the newest rdx and stopped its host but could not start it again, with the new rdx or with the one installed before it. No host runs there until someone starts one."
        ),
        Some("start_without_install") => format!(
            "{machine} found no newer build and stopped its host to start it with its installed rdx, but could not start it again. No host runs there until someone starts one."
        ),
        Some("restart") => format!(
            "{machine} installed the newest rdx but its host did not start with it, so the rdx installed before it was started instead. Start the host on that computer to see why the new one does not start."
        ),
        Some(_) | None => format!("{machine} reports that the update failed."),
    }
}

/// The host has not reported a new build within the time this waits.
pub fn not_seen_yet(machine: &str, target: &str) -> String {
    format!(
        "{machine} has not reported a new build yet. It may still be updating; ask again with `rdx update {target} --check`."
    )
}

/// Why a host did not start an update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    Elevated,
    Foreground,
    NoCli,
    Running,
    UnknownStart,
    Failed,
    Other,
}

/// What a person does about a host that did not start an update. `last` is how the update
/// before it ended, from the host's receipt, where it reported one: its outcome and step.
pub fn refused(
    refusal: Refusal,
    machine: &str,
    target: &str,
    last: Option<(&str, Option<&str>)>,
) -> String {
    match refusal {
        Refusal::Elevated => format!(
            "{machine}'s host runs with administrator rights, so it cannot be updated from here. Someone at that computer has to run `rdx update` there and start the host again."
        ),
        Refusal::Foreground => format!(
            "{machine}'s host runs in a terminal there, and an update would end it for good. Stop it and start it again with `rdx host --detach` or `rdx host --daemon`, or run `rdx update` on that computer."
        ),
        Refusal::NoCli => format!(
            "{machine}'s host does not know which rdx started it, so it cannot hand an update over. On that computer, stop the host and start it again with `rdx host --detach` or `rdx host --daemon`, then try again."
        ),
        Refusal::Running => format!(
            "An update is already running on {machine}. Ask for its build in a minute with `rdx update {target} --check`."
        ),
        Refusal::UnknownStart => format!(
            "{machine}'s host could not tell how it was started, so it could not be started again after an update. Stop it and start it again with `rdx host --detach` or `rdx host --daemon`, or run `rdx update` on that computer."
        ),
        Refusal::Failed => {
            let earlier = match last {
                Some(("failed", step)) => {
                    format!(" Its last update failed: {}", failed_at(machine, step))
                }
                _ => String::new(),
            };
            format!(
                "{machine}'s host could not start its updater, or the updater did not answer in time.{earlier} Try again, or run `rdx update` on that computer."
            )
        }
        Refusal::Other => format!(
            "{machine}'s host turned the update down for a reason this rdx does not know. Run `rdx update` on that computer, or update this one."
        ),
    }
}

/// This computer's saved pairings hold none for a LAN address that was typed.
pub fn no_pairing(machine: &str) -> String {
    format!(
        "This computer has no saved pairing with {machine}, and a computer on this network is asked only through one. Join it once with `rdx join {machine}`, enter the code its rdx host shows, then try again."
    )
}

/// Two saved pairings answer at one LAN address.
pub fn several_pairings(machine: &str) -> String {
    format!(
        "More than one saved pairing is saved at {machine}. Use the id of the one you mean, as `rdx devices` lists it."
    )
}

/// The saved pairings are held by a viewer or another rdx.
pub const PAIRINGS_BUSY: &str =
    "This computer's saved pairings are in use right now. Try again in a moment.";

/// The saved pairings could not be read.
pub const PAIRINGS_UNAVAILABLE: &str = "This computer's saved pairings could not be read.";

/// The host of a saved pairing no longer accepts it.
pub fn pairing_not_accepted(machine: &str) -> String {
    format!(
        "{machine} no longer accepts this computer's saved pairing. Forget it here with `rdx devices forget`, then join {machine} again with the new code."
    )
}

/// Asking the host ended in `error`, said as the session library words it.
pub fn could_not_ask(machine: &str, error: &str) -> String {
    format!("Could not ask {machine}: {error}.")
}

/// No answer came within the time this waits for one.
pub fn no_answer_in_time(machine: &str) -> String {
    format!("{machine} did not answer in time.")
}

/// A name that is this computer: the update is made here instead.
pub fn this_computer(machine: &str) -> String {
    format!("{machine} is this computer, so it is updated here.")
}

/// A saved pairing's address is asked in an isolated run, whose pairings are not the
/// installed ones.
pub const ISOLATED: &str =
    "A computer on this network is not asked while RDX_STATE_DIR is set. Nothing was changed.";

/// What a local `rdx update` says as it moves this computer's running host onto the `rdx` it
/// installed, or finds that it cannot (`rdx update`'s `handover`).
pub mod moving {
    /// The move has begun: the host stops and starts again, so a session open in it ends.
    pub const MOVING: &str =
        "Restarting this computer's host with this build. A session open in it ends for a moment.";
    /// The host was started again with the new build.
    pub const MOVED: &str = "Hosting restarted with this build, set up as it was before.";
    /// The host could not be stopped and runs as it did.
    pub const NOT_STOPPED: &str = "The host could not be stopped, so it keeps running the build it started with. Run rdx update again to try once more.";
    /// The new build did not start, and the one before it was started again.
    pub const STARTED_EARLIER: &str = "Hosting did not start with this build, so the build before it was started again. Run rdx update again to try once more.";
    /// Neither build started: no host runs.
    pub const NOT_STARTED: &str = "Hosting stopped and did not start again. Start it with rdx host --daemon from this computer's desktop.";
    /// By the time the move looked, no host ran here any more.
    pub const NOTHING_RUNNING: &str =
        "No host was running here by the time it was to be restarted, so none was started.";
    /// The move did not report back within the wait. It may still be going on.
    pub const STILL_GOING: &str = "Restarting the host is taking longer than expected and goes on by itself. Run rdx host status to see how it stands.";
    /// The move could not be begun in the desktop session.
    pub const NOT_BEGUN: &str = "The host could not be restarted with this build, so it keeps running the build it started with. Run rdx update again to try once more.";
    /// No desktop session of this account to restart the host in (the host needs one).
    pub const NO_DESKTOP: &str = "The host keeps running the build it started with until it restarts: this account has no signed-in desktop session to restart it in now. Run rdx update again once you are signed in.";
    /// A host in a terminal is the terminal's to restart.
    pub const FOREGROUND: &str = "The host running in a terminal keeps the build it started with. Stop it there and start it again to use this build.";
    /// A Windows host with administrator rights needs Windows' approval to be replaced.
    pub const ELEVATED: &str = "The host runs with administrator rights, which Windows lets nothing replace without its approval prompt. At this PC, run rdx host --daemon --elevated to restart it with this build.";
    /// A host whose last background start was made by another copy of rdx is left to it.
    pub const ANOTHER_COPY: &str = "The host was started by another copy of rdx on this computer, so it was left running as it is. Run rdx update with that copy to restart it with the new build.";
    /// How the host was started, or whether it can be read at all, could not be told.
    pub const UNKNOWN: &str = "How this computer's host was started could not be read, so it was left running the build it started with. Run rdx host status to see it.";
}

/// What a local `rdx update` clears older copies of: the RDX app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Client {
    App,
}

impl Client {
    fn name(self) -> &'static str {
        match self {
            Self::App => "RDX app",
        }
    }
}

/// An older copy runs, and is asked to end before it is removed (macOS and Linux).
pub fn closing(client: Client) -> String {
    format!(
        "Closing the older {}. A session open in it ends.",
        client.name()
    )
}

/// The RDX window (the interface) of an older copy said it would quit, so it is closing: no
/// join was pending in it. Said before the copy's app is closed.
pub fn closing_window(client: Client) -> String {
    format!("Closing the RDX window of the older {}.", client.name())
}

/// Windows: the older copy is asked to quit, which one from before quit requests does not.
pub fn asking_to_quit(client: Client) -> String {
    format!(
        "Asking the older {} to quit. A session open in it may end.",
        client.name()
    )
}

/// An older copy was removed; the one this `rdx` pins comes with the next join.
pub fn removed(client: Client) -> String {
    format!(
        "Removed the older {}. The next rdx join installs the current one.",
        client.name()
    )
}

/// An older copy still runs, so it stays until a later update.
pub fn still_running(client: Client) -> String {
    format!(
        "An older {} is still running, so it was left. A later rdx update removes it once nothing runs from it.",
        client.name()
    )
}

/// A copy this `rdx` would not replace either: another publisher's, or a newer one.
pub fn left_as_it_is(client: Client) -> String {
    format!(
        "The installed {} is not one this rdx replaces, so it was left as it is.",
        client.name()
    )
}

/// What is installed could not be judged, so nothing was done to it.
pub fn not_checked(client: Client, reason: &str) -> String {
    format!(
        "The installed {} could not be checked, so it was left as it is ({reason}). The rdx program is already updated.",
        client.name()
    )
}

/// Removing an older copy that was found failed.
pub fn not_removed(client: Client, reason: &str) -> String {
    format!(
        "The older {} could not be removed ({reason}). The rdx program is already updated.",
        client.name()
    )
}

/// An older copy left its place, but some of its files could not be deleted yet.
pub fn removed_leaving_files(client: Client) -> String {
    format!(
        "Removed the older {}; some of its files could not be deleted yet, and a later install deletes them. The next rdx join installs the current one.",
        client.name()
    )
}

/// What is installed kept changing while an older copy was being removed, as a join that
/// installs does, so nothing more was asked to end or removed.
pub fn changed_meanwhile(client: Client) -> String {
    format!(
        "The installed {} changed while it was being checked, so nothing more was closed or removed. The rdx program is already updated; run rdx update again to remove an older one.",
        client.name()
    )
}

/// The `rdx` an update installed could not clear older copies: it did not start, failed or
/// did not end in time.
pub const CLEAN_FAILED: &str = "Older copies of the RDX app could not be checked. The rdx program is already updated; run rdx update again to remove them.";

/// The update of the rdx bundled with the app asked the RDX window of the app it replaces to
/// close, and the window kept running: it did not say it would close (a join it started is
/// pending in it, or no answer came in time), or it had not closed when the wait ended.
/// Nothing was replaced.
pub const WINDOW_BUSY: &str = "The RDX window is busy and did not close, so nothing was installed. Run rdx update again once it is done.";

pub const LOCAL_CONFIRM_TITLE: &str = "Update rdx?";

pub const LOCAL_CONFIRM_BODY: &str = "Downloads the newest rdx of this build's channel and puts it in place of this one. A host running here in the background restarts with it, set up as before, so a session open in it ends for a moment. It then removes older copies of the RDX app that rdx installed, closing one that is running, so a session open in an older app may end; the next join installs the current one. This window keeps running the current rdx until it is opened again. LAN discovery in this window stops if the app it was using is closed.";

/// Said where `rdx update` on a Mac downloaded an `rdx` that does not meet what the running
/// one holds it to: on the release channel its designated requirement, on the development
/// channel its own identifier and Team ID, so a build signed on this Mac (Apple Development)
/// and a published one (the same team's Developer ID) update each other. An update does not
/// cross teams or identifiers, so this says the two ways to move over by hand.
pub const OTHER_PUBLISHER: &str = "The downloaded rdx is not signed by the publisher of this rdx. Nothing was installed. If this rdx was signed by another team or under another identifier than the published one, put the published rdx in place of this one by hand, or run the install script again.";

#[cfg(test)]
mod tests {
    use super::*;

    /// Times are said in UTC to the minute, across the epoch, a leap day and a well-known
    /// instant, so that a commit's time reads the same on both computers.
    #[test]
    fn a_time_is_said_in_utc_to_the_minute() {
        assert_eq!(utc(0), "1970-01-01 00:00 UTC");
        assert_eq!(utc(86_400 * 365), "1971-01-01 00:00 UTC");
        assert_eq!(utc(951_782_400), "2000-02-29 00:00 UTC");
        assert_eq!(utc(1_000_000_000), "2001-09-09 01:46 UTC");
    }

    #[test]
    fn a_build_is_said_with_its_revision_cut_and_its_commit_time() {
        let revision = "0123456789abcdef0123";
        assert_eq!(
            build("0.2.0", Some(revision), Some(1_000_000_000)),
            "rdx 0.2.0 (development 0123456789ab, committed 2001-09-09 01:46 UTC)"
        );
        assert_eq!(
            build("0.2.0", Some(revision), None),
            "rdx 0.2.0 (development 0123456789ab)"
        );
        assert_eq!(build("1.0.0", None, None), "rdx 1.0.0");
        assert_eq!(build("1.0.0", Some(""), Some(5)), "rdx 1.0.0");
        assert_eq!(
            brief("0.2.0", Some(revision), Some(1_000_000_000)),
            "0123456789ab, 2001-09-09 01:46 UTC"
        );
        assert_eq!(brief("1.0.0", None, None), "1.0.0");
    }

    #[test]
    fn the_verdict_names_each_computer_that_is_behind_and_how_to_update_it() {
        use Standing::*;
        let said = |host, this| verdict("studio", "192.0.2.20", host, this);
        assert_eq!(
            said(Behind, NotBehind),
            ["studio is out of date. Update it with `rdx update 192.0.2.20`."]
        );
        assert_eq!(
            said(NotBehind, Behind),
            ["This computer is out of date. Update it with `rdx update`."]
        );
        assert_eq!(said(Behind, Behind).len(), 2);
        assert_eq!(
            said(NotBehind, NotBehind),
            ["Neither is behind the newest published build."]
        );
        let unknown = said(Unknown, NotBehind);
        assert_eq!(unknown.len(), 1);
        assert!(unknown[0].starts_with("Whether studio is behind could not be told"));
    }

    #[test]
    fn an_older_build_names_which_side_to_update() {
        let said = |older| older_build(older, "studio", "192.0.2.20", "abc, 2001", "def, 2002");
        assert_eq!(
            said(Older::Host),
            "studio runs an older RDX build (abc, 2001) than this computer (def, 2002). Update it with `rdx update 192.0.2.20`."
        );
        assert_eq!(
            said(Older::This),
            "This computer runs an older RDX build (def, 2002) than studio (abc, 2001). Run `rdx update`."
        );
        assert!(said(Older::HostBeforeRemoteUpdates).contains("once on that computer"));
    }

    /// Each refusal says what a person does about it, and a failed start adds how the
    /// host's last update ended where it reported that.
    #[test]
    fn each_refusal_says_what_to_do() {
        use Refusal::*;
        for refusal in [
            Elevated,
            Foreground,
            NoCli,
            Running,
            UnknownStart,
            Failed,
            Other,
        ] {
            let said = refused(refusal, "studio", "192.0.2.20", None);
            assert!(said.contains("studio"), "{refusal:?}: {said}");
            assert!(said.contains("rdx"), "{refusal:?}: {said}");
        }
        assert!(refused(Foreground, "studio", "x", None).contains("--detach"));
        assert!(refused(Foreground, "studio", "x", None).contains("--daemon"));
        let failed = refused(Failed, "studio", "x", Some(("failed", Some("install"))));
        assert!(failed.contains("could not install"), "{failed}");
        let plain = refused(Failed, "studio", "x", Some(("updated", None)));
        assert!(!plain.contains("Its last update"), "{plain}");
    }

    /// A failed update says whether a host runs there after it: none after a failed start,
    /// the rdx installed before after a failed restart, and the old one up to the stop. It
    /// says the newest rdx was installed, and that the one before was tried, only where the
    /// receipt's step says so: a host started again with the rdx already there installed
    /// nothing and had no other to fall back to.
    #[test]
    fn a_failed_update_says_whether_a_host_still_runs_and_only_what_was_done() {
        let said = |step| failed_at("studio", Some(step));
        for step in ["start", "start_without_install"] {
            assert!(said(step).contains("No host runs there"), "{}", said(step));
        }
        for step in [
            "stop",
            "stop_without_install",
            "restart",
            "install",
            "check",
        ] {
            assert!(!said(step).contains("No host runs"), "{}", said(step));
        }
        for step in ["stop", "start", "restart"] {
            assert!(
                said(step).contains("installed the newest rdx"),
                "{}",
                said(step)
            );
        }
        for step in [
            "stop_without_install",
            "start_without_install",
            "check",
            "install",
        ] {
            assert!(
                !said(step).contains("installed the newest"),
                "{}",
                said(step)
            );
        }
        assert!(said("start").contains("the one installed before it"));
        assert!(!said("start_without_install").contains("before"));
        assert!(said("restart").contains("the rdx installed before it was started"));
        assert!(!said("restart").contains("ran before"));
        assert!(said("install").contains("its host are still in place"));
        assert!(said("check").contains("its host keeps running"));
        for step in ["stop", "stop_without_install"] {
            assert!(said(step).contains("still runs"), "{}", said(step));
            assert!(said(step).contains("Restart the host"), "{}", said(step));
        }
        assert_eq!(
            failed_at("studio", Some("unpack")),
            "studio reports that the update failed."
        );
    }

    /// A check that failed says why in the words of the cause its step names, true of every
    /// cause it covers: an unreachable channel, a build the host's rdx refused (with where to
    /// see the reason), and, for a cause not told apart, only that the newest build could not
    /// be read. None installed anything and the host runs on.
    #[test]
    fn a_failed_check_says_why_it_failed() {
        assert_eq!(
            failed_at("studio", Some("check_unreachable")),
            "studio could not fetch the newest build's details from its update channel, so nothing was installed and its host keeps running."
        );
        assert_eq!(
            failed_at("studio", Some("check_refused")),
            "studio's rdx refused the channel's newest build (run `rdx update` on studio to see why), so nothing was installed and its host keeps running."
        );
        assert_eq!(
            failed_at("studio", Some("check")),
            "studio could not read the channel's newest build, so nothing was installed and its host keeps running."
        );
    }

    /// Builds that report the same protocol numbers are still said, both, with which is
    /// older, that builds that differ may not connect, and what to run on which side. A
    /// host build newer than anything published is not told to update, and one whose
    /// channel could not be read is not told to run a command at all.
    #[test]
    fn builds_with_the_same_protocol_numbers_are_still_told_apart() {
        let said = |apart| {
            join_cause(
                Cause::Apart(apart),
                "studio",
                "192.0.2.20",
                "abc, 2001",
                "def, 2002",
            )
        };
        let host_older = said(Apart::HostOlder);
        assert_eq!(
            host_older,
            "studio runs an older RDX build (abc, 2001) than this computer (def, 2002). Builds that differ may not connect. Update it with `rdx update 192.0.2.20`."
        );
        let this_older = said(Apart::ThisOlder);
        assert_eq!(
            this_older,
            "This computer runs an older RDX build (def, 2002) than studio (abc, 2001). Builds that differ may not connect. Run `rdx update`."
        );
        let unread = said(Apart::ThisOlderUnread);
        assert_eq!(
            unread,
            "This computer's RDX build (def, 2002) is older, by commit order, than studio's (abc, 2001), and whether a newer build is published could not be read. Builds that differ may not connect."
        );
        assert!(!unread.contains("rdx update"), "{unread}");
        let unpublished = said(Apart::HostUnpublished);
        assert!(unpublished.contains("abc, 2001") && unpublished.contains("def, 2002"));
        assert!(unpublished.contains("not published"), "{unpublished}");
        assert!(unpublished.contains("may not connect"), "{unpublished}");
        assert!(!unpublished.contains("rdx update"), "{unpublished}");
        let unordered = said(Apart::Unordered);
        assert!(unordered.contains("abc, 2001") && unordered.contains("def, 2002"));
        assert!(unordered.contains("could not be told"), "{unordered}");
        assert!(unordered.contains("`rdx update 192.0.2.20`"), "{unordered}");
    }

    /// The host took the request: the update has begun, and whether its host restarts
    /// depends on what the updater finds, so it is not promised.
    #[test]
    fn a_started_update_does_not_promise_a_restart() {
        assert_eq!(
            started("studio"),
            "studio has started updating; its host may restart. This takes up to a couple of minutes."
        );
    }
}
