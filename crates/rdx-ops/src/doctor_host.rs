//! What `rdx doctor` and the interface's Doctor tab say of this computer's host: whether one
//! runs and what is known of the access rule it keeps, by the three cases every surface
//! tells a running host by (`host_access::rule`), where the host goes by the setting that
//! keeps media inside Tailscale, the route its own report says it gives, and where its report
//! says its lookup found no Tailscale program to ask, that.
//!
//! Nothing here is said of a host on any other ground than its own report for the hosting
//! instance it answers with. Doctor reads the host as `rdx host access` does and asks it
//! nothing more; it starts nothing and prompts for nothing.
use crate::host_access::rule::{self, Standing};
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
use crate::host_media::{self, Answer};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::host_mic::{self, Answer as MicAnswer};
use rdx_session::access::HostLookup;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use rdx_session::access::HostMic;
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
use rdx_session::access::MediaState;
use serde::Serialize;

/// The route the host's report gives for the media of Tailscale sessions.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct MediaReport {
    /// `inside`, `any` or `not_followed`.
    pub route: &'static str,
    pub note: &'static str,
}

/// What the running host's own report says of microphone forwarding.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct MicReport {
    /// `on`, `off` or `not_followed`.
    pub policy: &'static str,
    pub note: &'static str,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct FirewallReport {
    pub state: &'static str,
    pub lan_profile: &'static str,
    pub note: String,
}

pub fn lan_profile_label(profiles: u32) -> &'static str {
    match profiles & 7 {
        1 => "Domain",
        2 => "Private",
        3 => "Domain, Private",
        4 => "Public",
        5 => "Domain, Public",
        6 => "Private, Public",
        7 => "Domain, Private, Public",
        _ => "unknown",
    }
}

pub fn firewall_of(state: &'static str, lan_profiles: u32, lines: &[String]) -> FirewallReport {
    let lan_profile = lan_profile_label(lan_profiles);
    let detail = lines
        .iter()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let note = if detail.is_empty() {
        format!("Windows Defender Firewall ({state}; LAN profile: {lan_profile}).")
    } else {
        format!("Windows Defender Firewall ({state}; LAN profile: {lan_profile}): {detail}")
    };
    FirewallReport {
        state,
        lan_profile,
        note,
    }
}

/// The case a host is told by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    NoHost,
    Confirmed,
    Older,
    Unchecked,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct HostReport {
    pub access: Access,
    /// What the text report says, a line each.
    pub notes: Vec<String>,
    /// Said only of a host that answered with a report that names it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media: Option<MediaReport>,
    /// Said only of a host that answered with a report that names it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mic: Option<MicReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub firewall: Option<FirewallReport>,
    /// `not_found` or `refused`, where the report that names the host says its lookup found
    /// no Tailscale program to ask, and so that it lets nobody in over Tailscale.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tailscale_program: Option<&'static str>,
}

/// What the host's own report says of the route, where it says one. Another answer says
/// nothing here: no host has no route, and an older or unchecked host is already said by the
/// lines about its access.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
fn media_of(answer: Answer) -> Option<MediaReport> {
    let route = match answer {
        Answer::Follows(MediaState::Inside) => "inside",
        Answer::Follows(MediaState::Any) => "any",
        Answer::NotFollowed => "not_followed",
        Answer::NoHost | Answer::Older | Answer::Unknown => return None,
    };
    let note = host_media::host_sentence(answer)?;
    Some(MediaReport { route, note })
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn mic_of(answer: MicAnswer) -> Option<MicReport> {
    let policy = match answer {
        MicAnswer::Follows(HostMic::On) => "on",
        MicAnswer::Follows(HostMic::Off) => "off",
        MicAnswer::NotFollowed => "not_followed",
        MicAnswer::NoHost | MicAnswer::Older | MicAnswer::Unknown => return None,
    };
    let note = host_mic::host_sentence(answer)?;
    Some(MicReport { policy, note })
}

impl HostReport {
    pub fn of(standing: Standing) -> Self {
        let (access, first) = match standing {
            Standing::NoHost => (Access::NoHost, Some("No host is running.")),
            Standing::Confirmed => (
                Access::Confirmed,
                Some("A host is running and its report names it."),
            ),
            Standing::Older => (Access::Older, None),
            Standing::Unchecked => (Access::Unchecked, None),
        };
        // An older or unchecked host is said by the first line of the rule itself.
        let notes = first
            .map(str::to_owned)
            .into_iter()
            .chain(rule::of_host(standing));
        Self {
            access,
            notes: notes.collect(),
            media: None,
            mic: None,
            firewall: None,
            tailscale_program: None,
        }
    }

    /// The report as it is with what the host's own report says its lookup gave
    /// (`rule::host_lookup`), which only a host that the report names says.
    fn with_lookup(mut self, lookup: Option<HostLookup>) -> Self {
        let Some(lookup) = lookup else {
            return self;
        };
        self.tailscale_program = Some(match lookup {
            HostLookup::NotFound => "not_found",
            HostLookup::Refused { .. } => "refused",
        });
        let lines = rule::lookup_lines(&lookup);
        self.notes.extend(lines.into_iter().map(str::to_owned));
        self
    }

    /// The lines of the text report: what is known of the host and the access rule, then
    /// the route its media takes and its microphone policy where its report says them.
    pub fn lines(&self) -> impl Iterator<Item = &str> {
        let media = self.media.iter().map(|media| media.note);
        let mic = self.mic.iter().map(|mic| mic.note);
        let firewall = self.firewall.iter().map(|firewall| firewall.note.as_str());
        self.notes
            .iter()
            .map(String::as_str)
            .chain(media)
            .chain(mic)
            .chain(firewall)
    }

    /// What the host on this computer says now, read as `rdx host access` reads it.
    pub fn read() -> Self {
        let running = crate::host_access::running_host();
        let (standing, report) = Standing::read_with_report(&running);
        #[cfg_attr(
            not(any(target_os = "macos", target_os = "windows", target_os = "linux")),
            allow(unused_mut)
        )]
        let mut read = Self::of(standing).with_lookup(rule::host_lookup(&running, &report));
        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        {
            read.media = media_of(Answer::of(&running, &report));
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            read.mic = mic_of(MicAnswer::of(&running, &report));
        }
        #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
        {
            let status = crate::windows_firewall::status();
            read.firewall = Some(firewall_of(
                status.state,
                status.lan_profiles,
                &status.lines,
            ));
        }
        read
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_access_rule_is_stated_for_a_host_only_where_its_report_names_it() {
        let granted = "only devices granted RDX access in the Tailscale admin console.";
        for (standing, access, notes) in [
            (
                Standing::NoHost,
                Access::NoHost,
                vec![
                    "No host is running.".to_owned(),
                    format!("Tailscale access: {granted}"),
                ],
            ),
            (
                Standing::Confirmed,
                Access::Confirmed,
                vec![
                    "A host is running and its report names it.".to_owned(),
                    format!("Tailscale access: {granted}"),
                ],
            ),
            (
                Standing::Older,
                Access::Older,
                vec![
                    rule::OLDER_HOST.to_owned(),
                    format!("Tailscale access after that: {granted}"),
                ],
            ),
            (
                Standing::Unchecked,
                Access::Unchecked,
                vec![
                    rule::UNCHECKED_HOST.to_owned(),
                    format!("Tailscale access in a host of this version: {granted}"),
                ],
            ),
        ] {
            let report = HostReport::of(standing);
            assert_eq!(report.access, access, "{standing:?}");
            assert_eq!(report.notes, notes, "{standing:?}");
            assert_eq!(report.media, None);
            assert_eq!(report.firewall, None);
        }
    }

    /// Doctor without elevation can find a Tailscale program that an elevated Windows host
    /// refuses, and then says that Tailscale runs. Where the host's own report says it found
    /// none to ask, doctor says that of the host, in the words `rdx host access` uses, and
    /// names the case for a reader of its JSON.
    #[test]
    fn doctor_says_that_the_running_host_found_no_tailscale_where_its_report_says_so() {
        const LINE: &str = r"RDX does not use ~\scoop\apps\tailscale\current\tailscale.exe: an elevated RDX does not run a program from the account's own folders. Tailscale stays unavailable to it until Tailscale is installed with its own installer.";
        let confirmed = || HostReport::of(Standing::Confirmed);
        let rule = confirmed().notes;
        let refused = HostLookup::Refused { line: LINE.into() };
        for (lookup, word, said) in [
            (refused, "refused", vec![rule::HOST_REFUSED_PROGRAM, LINE]),
            (
                HostLookup::NotFound,
                "not_found",
                vec![rule::HOST_NO_PROGRAM],
            ),
        ] {
            let report = confirmed().with_lookup(Some(lookup));
            assert_eq!(report.notes[..rule.len()], rule[..]);
            assert_eq!(report.notes[rule.len()..], said[..]);
            let json = serde_json::to_value(&report).unwrap();
            assert_eq!(json["tailscale_program"], word, "{json}");
        }
        let unsaid = confirmed().with_lookup(None);
        assert_eq!(unsaid, confirmed());
        let json = serde_json::to_value(&unsaid).unwrap();
        assert!(json.get("tailscale_program").is_none(), "{json}");
    }

    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    #[test]
    fn the_media_route_is_said_only_from_a_report_that_names_the_host_and_says_it() {
        use rdx_session::access::MediaState::{Any, Inside};
        let inside = "The running host keeps the media of Tailscale sessions inside Tailscale.";
        let wide = "The running host lets the media of Tailscale sessions use its LAN addresses.";
        let said = |route, note| Some(MediaReport { route, note });
        for (answer, expected) in [
            (Answer::NoHost, None),
            (Answer::Follows(Inside), said("inside", inside)),
            (Answer::Follows(Any), said("any", wide)),
            (
                Answer::NotFollowed,
                said("not_followed", host_media::NOT_FOLLOWED),
            ),
            (Answer::Older, None),
            (Answer::Unknown, None),
        ] {
            let label = format!("{answer:?}");
            assert_eq!(media_of(answer), expected, "{label}");
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn the_mic_policy_is_said_only_from_a_report_that_names_the_host_and_says_it() {
        use rdx_words::mic::cli as words;
        let said = |policy, note| Some(MicReport { policy, note });
        for (answer, expected) in [
            (MicAnswer::NoHost, None),
            (
                MicAnswer::Follows(HostMic::On),
                said("on", words::HOST_FOLLOWS_ON),
            ),
            (
                MicAnswer::Follows(HostMic::Off),
                said("off", words::HOST_FOLLOWS_OFF),
            ),
            (
                MicAnswer::NotFollowed,
                said("not_followed", words::HOST_DOES_NOT_FOLLOW),
            ),
            (MicAnswer::Older, None),
            (MicAnswer::Unknown, None),
        ] {
            assert_eq!(mic_of(answer), expected, "{answer:?}");
        }
        let mut report = HostReport::of(Standing::Confirmed);
        report.mic = mic_of(MicAnswer::Follows(HostMic::On));
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["mic"]["policy"], "on", "{json}");
        assert_eq!(json["mic"]["note"], words::HOST_FOLLOWS_ON, "{json}");
    }

    #[test]
    fn firewall_report_formats_lan_profile_and_serializes_cleanly() {
        for (bits, label) in [
            (0, "unknown"),
            (1, "Domain"),
            (2, "Private"),
            (3, "Domain, Private"),
            (4, "Public"),
            (5, "Domain, Public"),
            (6, "Private, Public"),
            (7, "Domain, Private, Public"),
        ] {
            assert_eq!(lan_profile_label(bits), label, "bits={bits}");
        }

        let public = firewall_of(
            "public network",
            4,
            &[rdx_words::FIREWALL_PUBLIC_NETWORK.to_owned()],
        );
        assert_eq!(public.state, "public network");
        assert_eq!(public.lan_profile, "Public");
        assert!(public.note.contains("LAN profile: Public"));
        assert!(public.note.contains(rdx_words::FIREWALL_PUBLIC_NETWORK));

        let mut report = HostReport::of(Standing::Confirmed);
        let without_json = serde_json::to_value(&report).unwrap();
        assert!(without_json.get("firewall").is_none());

        report.firewall = Some(public);
        let lines: Vec<&str> = report.lines().collect();
        assert!(lines.last().unwrap().contains("public network"));
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["firewall"]["state"], "public network");
        assert_eq!(json["firewall"]["lan_profile"], "Public");
    }
}
