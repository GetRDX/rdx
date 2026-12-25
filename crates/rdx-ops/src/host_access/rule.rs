//! What a command on this computer can say of who its host lets in over Tailscale.
//!
//! A host of this build lets in only a device that holds the grant, and nothing on this
//! computer changes that. Whether the host that runs is such a host cannot be asked of it:
//! one from before the access rule speaks the same control protocol and lets in every device
//! of the owner. A host of this build therefore saves a report that names its hosting
//! instance as it starts. So three cases are told apart, and only the first states the rule
//! for the running host: its report names it, it is proven older, or nothing can be said of
//! it.
use rdx_session::access::{self, HostLookup, Report};
use std::time::{Duration, Instant};

/// How long a host that answered is given to save its report before it is taken for an older
/// one: a host answers on its control channel a moment before it has saved its report.
pub const REPORT_WAIT: Duration = Duration::from_secs(2);
const REPORT_POLL: Duration = Duration::from_millis(100);

use rdx_words::GRANTED_ONLY;
pub use rdx_words::{
    HOST_NO_PROGRAM, HOST_REFUSED_PROGRAM, OF_THIS_VERSION, OLDER_HOST, UNCHECKED_HOST,
};

/// Whether a host runs on this computer, as its control channel answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Running {
    No,
    /// A host answered with this hosting instance.
    Instance(String),
    /// A host is there and could not be read: its answer was none or not one, or it was busy
    /// with other clients for as long as it was asked.
    Unreadable,
}

/// What is known of the host on this computer and the access rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// No host runs. The next one is a host of this build, which keeps to the rule.
    NoHost,
    /// The running host's report names it, so it keeps to the rule.
    Confirmed,
    /// A host runs that saved no report where it would have: one from before the rule.
    Older,
    /// A host runs and nothing says which kind it is.
    Unchecked,
}

impl Standing {
    pub fn of(running: &Running, report: &Report) -> Self {
        let instance = match running {
            Running::No => return Self::NoHost,
            Running::Unreadable => return Self::Unchecked,
            Running::Instance(instance) => instance,
        };
        match report {
            Report::Present(saved) if saved.instance.as_str() == instance => Self::Confirmed,
            Report::Present(_) | Report::Absent => Self::Older,
            Report::Unreadable => Self::Unchecked,
        }
    }

    /// What `running` is taken for by `report`, `waited` after the host was first found
    /// without a report that names it. None while a host that answered may still be saving
    /// its report: it is asked about again.
    pub fn settled(running: &Running, report: &Report, waited: Duration) -> Option<Self> {
        let standing = Self::of(running, report);
        let may_be_saving = matches!(running, Running::Instance(_)) && standing != Self::Confirmed;
        (!may_be_saving || waited >= REPORT_WAIT).then_some(standing)
    }

    /// Reads the installed report for `running`, again and again for `REPORT_WAIT` when it
    /// does not name the host that answered. Not for a thread that has to stay awake, such
    /// as the one that renews a host's lease: that one asks `settled` each time it comes by.
    pub fn read(running: &Running) -> Self {
        Self::read_with_report(running).0
    }

    /// The same, with the report the host is judged by: one that names it, or what is there
    /// once that host had the time to save one.
    pub fn read_with_report(running: &Running) -> (Self, Report) {
        let asked = Instant::now();
        loop {
            let report = access::report();
            if let Some(standing) = Self::settled(running, &report, asked.elapsed()) {
                return (standing, report);
            }
            std::thread::sleep(REPORT_POLL);
        }
    }
}

/// What `rdx host access` says of the rule. Only a host that is confirmed, or none at all,
/// has the rule stated as its own. For any other host the first line says what is known of
/// it, and the rule is named as that of a host of this version. Where access is given, and
/// what a host without the grant means for its owner, are said in every case.
pub fn lines(standing: Standing) -> Vec<String> {
    let mut lines = of_host(standing);
    lines.extend(OF_THIS_VERSION.map(String::from));
    lines
}

/// The first part of [`lines`]: what is known of the host and the rule as it is stated for
/// it. `rdx doctor` says these and leaves the sentences about this version to the command
/// that is about access.
pub fn of_host(standing: Standing) -> Vec<String> {
    match standing {
        Standing::NoHost | Standing::Confirmed => vec![format!("Tailscale access: {GRANTED_ONLY}")],
        Standing::Older => vec![
            OLDER_HOST.into(),
            format!("Tailscale access after that: {GRANTED_ONLY}"),
        ],
        Standing::Unchecked => vec![
            UNCHECKED_HOST.into(),
            format!("Tailscale access in a host of this version: {GRANTED_ONLY}"),
        ],
    }
}

/// What the running host's own report says its lookup gave it, where it gave no Tailscale
/// program to ask. It is said only of the host that the report names, which says it only
/// while it does not listen on Tailscale. The line in it is cleaned as any text that this
/// computer did not word itself: whoever may write in a folder on its path can name it.
/// None from a host that found one, or does not say, and of any host the report does not
/// name: what the command finds for itself is then all that is said.
pub fn host_lookup(running: &Running, report: &Report) -> Option<HostLookup> {
    let Report::Present(saved) = report else {
        return None;
    };
    if Standing::of(running, report) != Standing::Confirmed {
        return None;
    }
    saved.tailscale_program.as_ref().map(|lookup| match lookup {
        HostLookup::NotFound => HostLookup::NotFound,
        HostLookup::Refused { line } => HostLookup::Refused {
            line: crate::discovery::safe_line(line),
        },
    })
}

/// The same for a command that did not ask the host: the report is read first, and only a
/// report that says a word sends the question to the host, after which the report is read
/// again, so that the word is said of the host as it answers now. A run that
/// `RDX_STATE_DIR` isolates reads neither.
pub fn host_lookup_now() -> Option<HostLookup> {
    if crate::discovery::state_dir_override().is_some() {
        return None;
    }
    let says_a_word = |report: &Report| matches!(report, Report::Present(saved) if saved.tailscale_program.is_some());
    if !says_a_word(&access::report()) {
        return None;
    }
    let running = super::running_host();
    host_lookup(&running, &access::report())
}

/// What is said of the running host's lookup, in the same words wherever it is said: one
/// line where it found no program, and two where it found one it does not ask, the second
/// the host's own.
pub fn lookup_lines(lookup: &HostLookup) -> Vec<&str> {
    match lookup {
        HostLookup::NotFound => vec![HOST_NO_PROGRAM],
        HostLookup::Refused { line } => vec![HOST_REFUSED_PROGRAM, line],
    }
}

/// The line a host start prints under its Tailscale join line.
pub fn banner(standing: Standing) -> &'static str {
    match standing {
        Standing::Older => OLDER_HOST,
        Standing::Unchecked => rdx_words::UNCHECKED_HOST_BANNER,
        Standing::NoHost | Standing::Confirmed => rdx_words::GRANTED_ONLY_BANNER,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_session::access::HostReport;

    fn report(seed: char) -> Report {
        saying(seed, None)
    }

    /// The report of the host `seed` names, with what it says its lookup gave.
    fn saying(seed: char, tailscale_program: Option<HostLookup>) -> Report {
        Report::Present(HostReport {
            instance: seed.to_string().repeat(64).parse().unwrap(),
            lan_hosting: None,
            tailscale_media: None,
            host_audio: None,
            web_hosting: None,
            guest_direct_p2p: None,
            tailscale_program,
            host_mic: None,
        })
    }

    /// What a host's report says of its lookup is said only of the host it names, and only
    /// as that host says it: a report of another instance, or none, leaves the command to say
    /// what it finds itself. The host's line is said cleaned, as a command repeats any line
    /// another program may have put words in.
    #[test]
    fn the_hosts_word_on_its_tailscale_is_said_only_of_the_host_its_report_names() {
        const LINE: &str = r"RDX does not use ~\scoop\apps\tailscale\current\tailscale.exe: an elevated RDX does not run a program from the account's own folders. Tailscale stays unavailable to it until Tailscale is installed with its own installer.";
        let running = Running::Instance("a".repeat(64));
        let refused = |line: &str| Some(HostLookup::Refused { line: line.into() });
        let not_found = Some(HostLookup::NotFound);
        for (running, report, expected) in [
            (&running, saying('a', not_found.clone()), not_found.clone()),
            (&running, saying('a', refused(LINE)), refused(LINE)),
            (
                &running,
                saying('a', refused("a\u{1b}[2Jb")),
                refused("a[2Jb"),
            ),
            (&running, saying('a', None), None),
            (&running, saying('b', not_found.clone()), None),
            (&running, Report::Absent, None),
            (&running, Report::Unreadable, None),
            (&Running::Unreadable, saying('a', not_found.clone()), None),
            (&Running::No, saying('a', not_found.clone()), None),
        ] {
            let said = host_lookup(running, &report);
            assert_eq!(said, expected, "{running:?} {report:?}");
        }
        let lines = |lookup| lookup_lines(&lookup).join("\n");
        assert_eq!(lines(HostLookup::NotFound), HOST_NO_PROGRAM);
        let refused = HostLookup::Refused { line: LINE.into() };
        assert_eq!(lines(refused), format!("{HOST_REFUSED_PROGRAM}\n{LINE}"));
        // The words speak of the host that runs, never of a host that starts now.
        for said in [HOST_NO_PROGRAM, HOST_REFUSED_PROGRAM] {
            assert!(said.starts_with("This computer's running host "), "{said}");
            assert!(said.contains("lets nobody in over Tailscale"), "{said}");
        }
    }

    #[test]
    fn only_a_report_that_names_the_running_host_confirms_it() {
        let running = Running::Instance("a".repeat(64));
        for (running, report, expected) in [
            (&running, report('a'), Standing::Confirmed),
            (&running, report('b'), Standing::Older),
            (&running, Report::Absent, Standing::Older),
            (&running, Report::Unreadable, Standing::Unchecked),
            (&Running::Unreadable, report('a'), Standing::Unchecked),
            (&Running::Unreadable, Report::Absent, Standing::Unchecked),
            (&Running::No, report('a'), Standing::NoHost),
            (&Running::No, Report::Unreadable, Standing::NoHost),
        ] {
            assert_eq!(
                Standing::of(running, &report),
                expected,
                "{running:?} {report:?}"
            );
        }
    }

    /// A host that answered is called older, or unchecked for its report, only once it had
    /// the time to save one. What needs no report is said at once.
    #[test]
    fn a_host_that_answered_is_given_time_to_save_its_report() {
        let running = Running::Instance("a".repeat(64));
        let almost = REPORT_WAIT - Duration::from_millis(1);
        for (running, report, is_said_at_once, expected) in [
            (&running, report('a'), true, Standing::Confirmed),
            (&running, Report::Absent, false, Standing::Older),
            (&running, report('b'), false, Standing::Older),
            (&running, Report::Unreadable, false, Standing::Unchecked),
            (
                &Running::Unreadable,
                Report::Absent,
                true,
                Standing::Unchecked,
            ),
            (&Running::No, Report::Absent, true, Standing::NoHost),
        ] {
            let early = is_said_at_once.then_some(expected);
            for waited in [Duration::ZERO, almost] {
                let settled = Standing::settled(running, &report, waited);
                assert_eq!(settled, early, "{running:?} {report:?} {waited:?}");
            }
            let settled = Standing::settled(running, &report, REPORT_WAIT);
            assert_eq!(settled, Some(expected), "{running:?} {report:?}");
        }
    }

    /// The rule is the running host's own only where that host is confirmed to keep to it,
    /// or where none runs. An older host admits every device and is said to, and of a host
    /// that could not be checked the rule is said only as that of this version. Every case
    /// goes on to say that the admin console is the only place access is given, and what a
    /// host without its grant means: that the grant comes first, and how the computer is
    /// reached without it.
    #[test]
    fn the_rule_is_stated_only_for_a_confirmed_host_or_none() {
        const RULE: &str =
            "Tailscale access: only devices granted RDX access in the Tailscale admin console.";
        let after = "Tailscale access after that: only devices granted RDX access in the Tailscale admin console.";
        let version = "Tailscale access in a host of this version: only devices granted RDX access in the Tailscale admin console.";
        for (standing, first) in [
            (Standing::NoHost, vec![RULE]),
            (Standing::Confirmed, vec![RULE]),
            (Standing::Older, vec![OLDER_HOST, after]),
            (Standing::Unchecked, vec![UNCHECKED_HOST, version]),
        ] {
            let said = lines(standing);
            let (rule, rest) = said.split_at(first.len());
            assert_eq!(rule, first, "{standing:?}");
            let [only_place, lockout] = rest else {
                panic!("{standing:?}: {rest:?}");
            };
            let where_given = "the Tailscale admin console is the only place access is given";
            assert!(only_place.contains(where_given), "{standing:?}: {rest:?}");
            for said in [
                "put the grant in place first",
                "saved LAN pairing or at the computer itself",
            ] {
                assert!(lockout.contains(said), "{standing:?}: {rest:?}");
            }
        }
    }

    /// The banner says of an older or unchecked host nothing that only a host of this build
    /// does.
    #[test]
    fn a_host_start_states_the_rule_only_for_a_confirmed_host() {
        assert_eq!(banner(Standing::Older), OLDER_HOST);
        let unchecked = banner(Standing::Unchecked);
        assert!(unchecked.starts_with(UNCHECKED_HOST), "{unchecked}");
        let granted = "Only devices granted RDX access in the Tailscale admin console can join over Tailscale. Run rdx host access.";
        assert_eq!(banner(Standing::Confirmed), granted);
        assert_eq!(banner(Standing::NoHost), granted);
    }
}
