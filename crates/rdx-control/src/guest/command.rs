//! `rdx host guest` and `/host guest`: the one parser of their words, and the rules every
//! host applies again to a request it mints for, wherever the request came from.

use std::path::PathBuf;

use super::GuestOpenRefusal;
use rdx_words::guest as words;

pub const USAGE: &str = words::USAGE;

/// How long a link lasts unless `--seconds` says otherwise.
const DEFAULT_SECONDS: u64 = 60 * 60;
/// The longest a link may be asked to last. The issuer signs a plan for a day at most
/// (`supabase/functions/issue-plan/end.ts`), and the host never lets a link outlive its plan,
/// so a longer link could not be had.
const MOST_SECONDS: u64 = 24 * 60 * 60;

/// `rdx host guest`. A service the flags do not name is this build's own (`Services`); a
/// build of a channel that has none refuses to guess one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    pub splice: String,
    pub page: String,
    pub plan: PlanSource,
    pub seconds: u64,
    pub input: bool,
    /// `--audio`: the link's guest may be offered this computer's sound. Without it the host
    /// offers that guest none, whatever its own sound setting.
    pub audio: bool,
    /// `--mic`: the link's guest may forward microphone audio. Requires `--input`; view-only
    /// guest links never allow microphone forwarding.
    pub mic: bool,
    /// Billing's `guest-links`, for a link it should know of.
    pub billing: Option<String>,
}

/// Where a link's plan comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanSource {
    /// The plan file or plan bundle `--plan` names.
    File(PathBuf),
    /// A plan bundle asked of `issuer` (`issue-plan`) with the signed-in RDX account's access
    /// token, a new one for each link. It is held in memory only.
    Account { issuer: String },
}

/// The guest-link services a build names itself, for the flags left out.
#[derive(Debug, PartialEq, Eq)]
struct Services {
    splice: String,
    /// Served from the splice's own origin.
    page: String,
    /// Billing's `guest-links`.
    billing: String,
    /// Billing's `issue-plan`.
    issuer: String,
}

impl Services {
    /// The services of `relay` (a host name: the splice and its page) and of the billing
    /// project at `account` (its `https://` address with no path, whose functions bill).
    fn of(relay: &str, account: &str) -> Self {
        let account = account.trim_end_matches('/');
        Self {
            splice: format!("wss://{relay}"),
            page: format!("https://{relay}"),
            billing: format!("{account}/functions/v1/guest-links"),
            issuer: format!("{account}/functions/v1/issue-plan"),
        }
    }
}

/// The account service a build was compiled with (`RDX_ACCOUNT_URL`, checked by
/// `rdx-account`'s build script): a build of either channel bills its guest links there.
const BUILT_IN_ACCOUNT: Option<&str> = option_env!("RDX_ACCOUNT_URL");

/// The services a build of `channel` names: on the development channel the relay it was
/// compiled with (else the hosted development relay) and the account service it was compiled
/// with; on the release channel the relay and account service it was compiled with; and none
/// where a required service was not compiled in.
fn built_in(channel: &str) -> Option<Services> {
    built_in_with(
        channel,
        rdx_protocol::guest::built_in_relay(),
        BUILT_IN_ACCOUNT,
    )
}

fn valid_account(value: &str) -> Option<&str> {
    if value.is_empty()
        || value
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return None;
    }
    let trimmed = value.trim_end_matches('/');
    if trimmed.is_empty() || trimmed.contains(['?', '#']) {
        return None;
    }
    let billing = format!("{trimmed}/functions/v1/guest-links");
    billing_address(&billing).ok()?;
    Some(trimmed)
}

/// Plain DNS host name matching `rdx-protocol`'s build-time relay check (`RDX_RELEASE_RELAY` /
/// `RDX_DEVELOPMENT_RELAY`), with no scheme, whitespace, path, or control characters.
fn valid_relay(value: &str) -> Option<&str> {
    let is_host = value.len() <= 253
        && value.contains('.')
        && value.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        });
    is_host.then_some(value)
}

fn built_in_with(channel: &str, relay: Option<&str>, account: Option<&str>) -> Option<Services> {
    let account = valid_account(account?)?;
    match channel {
        "development" => {
            let relay = match relay {
                Some(value) => valid_relay(value)?,
                None => rdx_protocol::guest::DEVELOPMENT_RELAY,
            };
            Some(Services::of(relay, account))
        }
        "release" => Some(Services::of(valid_relay(relay?)?, account)),
        _ => None,
    }
}

/// Billing's `guest-links` of this build's own services, where the owner's links are listed
/// and revoked. None for a build that names none.
pub fn built_in_billing() -> Option<String> {
    built_in(crate::CHANNEL).map(|services| services.billing)
}

pub fn parse(words: &[&str]) -> Result<Command, &'static str> {
    parse_with(words, built_in(crate::CHANNEL).as_ref())
}

/// `words` read with `services` filling in what they leave out. A plan file is billed only
/// where `--billing` says; a plan asked of the account always is, at this build's billing
/// unless `--billing` names another.
fn parse_with(words: &[&str], services: Option<&Services>) -> Result<Command, &'static str> {
    let mut splice = None;
    let mut page = None;
    let mut plan = None;
    let mut seconds = None;
    let mut billing = None;
    let mut input = false;
    let mut audio = false;
    let mut mic = false;
    let mut index = 0;
    while index < words.len() {
        let word = words[index];
        let switch = match word {
            "--input" => Some(&mut input),
            "--audio" => Some(&mut audio),
            "--mic" => Some(&mut mic),
            _ => None,
        };
        if let Some(switch) = switch {
            if std::mem::replace(switch, true) {
                return Err(USAGE);
            }
            index += 1;
            continue;
        }
        let Some(value) = words.get(index + 1).filter(|value| !value.starts_with('-')) else {
            return Err(USAGE);
        };
        match word {
            "--splice" if splice.is_none() => {
                fits(value, words::SPLICE_TOO_LONG)?;
                splice = Some(said(splice_address(value))?);
            }
            "--page" if page.is_none() => {
                fits(value, words::PAGE_TOO_LONG)?;
                page = Some(said(page_address(value))?);
            }
            "--plan" if plan.is_none() => plan = Some(value),
            "--billing" if billing.is_none() => {
                billing = Some(said(billing_address(value).map(|()| value.to_string()))?);
            }
            "--seconds" if seconds.is_none() => {
                let asked = value.parse::<u64>().map_err(|_| USAGE)?;
                seconds = Some(said(link_seconds(asked))?);
            }
            _ => return Err(USAGE),
        }
        index += 2;
    }
    if mic && !input {
        return Err(rdx_words::mic::cli::GUEST_MIC_NEEDS_INPUT);
    }
    let own = |pick: fn(&Services) -> &str| {
        services
            .map(|services| pick(services).to_owned())
            .ok_or(words::NO_SERVICES)
    };
    let plan = match plan {
        Some(path) => PlanSource::File(PathBuf::from(path)),
        None => {
            let issuer = own(|services| &services.issuer)?;
            if billing.is_none() {
                billing = Some(own(|services| &services.billing)?);
            }
            PlanSource::Account { issuer }
        }
    };
    let splice = match splice {
        Some(splice) => splice,
        None => own(|services| &services.splice)?,
    };
    let page = match page {
        Some(page) => page,
        None => own(|services| &services.page)?,
    };
    Ok(Command {
        splice,
        page,
        plan,
        seconds: seconds.unwrap_or(DEFAULT_SECONDS),
        input,
        audio,
        mic,
        billing,
    })
}

/// What a host checks of every request before it reads the plan or starts anything: the
/// rules of the parser, so a request that did not come through it is held to them too.
pub fn check(
    splice: &str,
    page: &str,
    seconds: u64,
    billing: Option<&str>,
) -> Result<(), GuestOpenRefusal> {
    link_seconds(seconds)?;
    splice_address(splice)?;
    page_address(page)?;
    billing.map_or(Ok(()), billing_address)
}

/// A host reads no request with a longer address, so one is refused here in `sentence`.
fn fits(address: &str, sentence: &'static str) -> Result<(), &'static str> {
    if address.len() > super::MAX_ADDRESS {
        Err(sentence)
    } else {
        Ok(())
    }
}

/// The parser's sentence for a refusal of the rules.
fn said<T>(checked: Result<T, GuestOpenRefusal>) -> Result<T, &'static str> {
    checked.map_err(|refusal| match refusal {
        GuestOpenRefusal::Empty => words::LINK_EMPTY,
        GuestOpenRefusal::PastADay => words::LINK_PAST_A_DAY,
        GuestOpenRefusal::SpliceAddress => words::SPLICE_ADDRESS,
        GuestOpenRefusal::PageAddress => words::PAGE_ADDRESS,
        GuestOpenRefusal::BillingAddress => words::BILLING_ADDRESS,
        _ => USAGE,
    })
}

fn link_seconds(seconds: u64) -> Result<u64, GuestOpenRefusal> {
    match seconds {
        0 => Err(GuestOpenRefusal::Empty),
        seconds if seconds > MOST_SECONDS => Err(GuestOpenRefusal::PastADay),
        seconds => Ok(seconds),
    }
}

/// Billing is reached over TLS, unless it is on this computer: the host's reports carry its
/// links' tickets, and the splice's carry its secret.
pub fn billing_address(value: &str) -> Result<(), GuestOpenRefusal> {
    if value.len() <= super::MAX_ADDRESS && secure_or_loopback(value, "https://", "http://") {
        Ok(())
    } else {
        Err(GuestOpenRefusal::BillingAddress)
    }
}

/// The host dials a splice over TLS, unless the splice is on this computer.
fn splice_address(value: &str) -> Result<String, GuestOpenRefusal> {
    (value.len() <= super::MAX_ADDRESS && secure_or_loopback(value, "wss://", "ws://"))
        .then(|| value.to_string())
        .ok_or(GuestOpenRefusal::SpliceAddress)
}

/// The page reads the link's secret from the fragment, so it comes over TLS, unless it is
/// served from this computer.
fn page_address(value: &str) -> Result<String, GuestOpenRefusal> {
    (value.len() <= super::MAX_ADDRESS && secure_or_loopback(value, "https://", "http://"))
        .then(|| value.to_string())
        .ok_or(GuestOpenRefusal::PageAddress)
}

fn secure_or_loopback(value: &str, secure: &str, plain: &str) -> bool {
    if value
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return false;
    }
    if let Some(rest) = value.strip_prefix(secure) {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        return !authority.is_empty() && !authority.contains(['\\', '@']);
    }
    value
        .strip_prefix(plain)
        .is_some_and(rdx_protocol::guest::names_loopback)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = "http://127.0.0.1:9";
    const SPLICE: &str = "ws://127.0.0.1:9";
    const RELAY: &str = "relay.example.com";
    const ACCOUNT: &str = "https://example.supabase.co";

    /// A release build compiled with a relay and an account service shares through that relay
    /// and bills that account's functions, as a development build does its own.
    #[test]
    fn a_release_build_uses_the_relay_and_account_service_it_was_compiled_with() {
        let own = built_in_with("release", Some(RELAY), Some(ACCOUNT));
        let plain = parse_with(&["--seconds", "60"], own.as_ref()).expect("its own services");
        assert_eq!(plain.splice, "wss://relay.example.com");
        assert_eq!(plain.page, "https://relay.example.com");
        assert_eq!(
            plain.plan,
            PlanSource::Account {
                issuer: "https://example.supabase.co/functions/v1/issue-plan".into()
            }
        );
        assert_eq!(
            plain.billing.as_deref(),
            Some("https://example.supabase.co/functions/v1/guest-links")
        );
        let billing = plain.billing.as_deref();
        assert_eq!(check(&plain.splice, &plain.page, 60, billing), Ok(()));
    }

    fn parsed(extra: &[&str]) -> Result<Command, &'static str> {
        let mut words = vec!["--page", PAGE, "--splice", SPLICE, "--plan", "plan.bin"];
        words.extend_from_slice(extra);
        parse(&words)
    }

    fn with_addresses(page: &str, splice: &str) -> Result<Command, &'static str> {
        parse(&["--page", page, "--splice", splice, "--plan", "plan.bin"])
    }

    /// Billing is reached over TLS, or on a loopback address, and only when asked: a link
    /// without `--billing` is reported nowhere.
    #[test]
    fn billing_is_asked_by_its_address_and_reached_over_tls_or_on_loopback() {
        assert_eq!(parsed(&[]).map(|command| command.billing), Ok(None));
        for address in ["https://billing.example.test/fn", "http://127.0.0.1:9/fn"] {
            assert_eq!(
                parsed(&["--billing", address]).map(|command| command.billing),
                Ok(Some(address.to_owned())),
            );
        }
        for address in [
            "http://192.0.2.1/fn",
            "http://localhost:9",
            "ftp://127.0.0.1",
        ] {
            assert_eq!(
                parsed(&["--billing", address]),
                Err(words::BILLING_ADDRESS),
                "{address}"
            );
        }
        let long = format!("https://{}", "a".repeat(2048));
        assert_eq!(parsed(&["--billing", &long]), Err(words::BILLING_ADDRESS));
        assert_eq!(
            check(SPLICE, PAGE, 60, Some("http://192.0.2.1")),
            Err(GuestOpenRefusal::BillingAddress)
        );
    }

    /// With no flags a development build compiled with an account service shares through its
    /// development relay, asks the signed-in account for each link's plan, and bills the link:
    /// addresses a host takes.
    #[test]
    fn a_development_build_needs_no_flags_and_bills_an_account_plan() {
        let own = built_in_with("development", None, Some(ACCOUNT));
        let own = own.as_ref();
        let plain = parse_with(&["--seconds", "60", "--input"], own).expect("no services named");
        let issuer = "https://example.supabase.co/functions/v1/issue-plan";
        let billing = "https://example.supabase.co/functions/v1/guest-links";
        assert_eq!(
            plain,
            Command {
                splice: "wss://relay.getrdx.io".into(),
                page: "https://relay.getrdx.io".into(),
                plan: PlanSource::Account {
                    issuer: issuer.into()
                },
                seconds: 60,
                input: true,
                audio: false,
                mic: false,
                billing: Some(billing.into()),
            }
        );
        let billing = plain.billing.as_deref();
        assert_eq!(check(&plain.splice, &plain.page, 60, billing), Ok(()));
    }

    /// A flag names its service in place of the build's own. A plan file is billed only with
    /// `--billing`, as before there were services of a build's own.
    #[test]
    fn flags_override_the_built_in_services_and_a_plan_file_is_billed_only_when_asked() {
        let own = built_in_with("development", None, Some(ACCOUNT));
        let own = own.as_ref();
        let named = parse_with(&["--splice", SPLICE, "--page", PAGE], own).expect("flags");
        assert_eq!((named.splice.as_str(), named.page.as_str()), (SPLICE, PAGE));
        assert!(matches!(named.plan, PlanSource::Account { .. }));
        let billing = "http://127.0.0.1:9/fn";
        let rebilled = parse_with(&["--billing", billing], own).expect("flags");
        assert_eq!(rebilled.billing.as_deref(), Some(billing));
        let file = parse_with(&["--plan", "plan.bin"], own).expect("a plan file");
        assert_eq!(file.plan, PlanSource::File("plan.bin".into()));
        assert_eq!(file.billing, None);
        let billed = parse_with(&["--plan", "plan.bin", "--billing", billing], own);
        assert_eq!(
            billed.map(|command| command.billing),
            Ok(Some(billing.into()))
        );
    }

    /// A development build compiled with an account service and a relay (a staging or self-hosted
    /// stack) asks for plans, bills and shares there, so a build signed in to one project is
    /// never billed by another.
    #[test]
    fn a_development_build_uses_the_staging_services_it_was_compiled_with() {
        let own = built_in_with("development", Some(RELAY), Some(ACCOUNT));
        let plain = parse_with(&["--seconds", "60"], own.as_ref()).expect("its own services");
        assert_eq!(plain.splice, "wss://relay.example.com");
        assert_eq!(
            plain.plan,
            PlanSource::Account {
                issuer: "https://example.supabase.co/functions/v1/issue-plan".into()
            }
        );
        assert_eq!(
            plain.billing.as_deref(),
            Some("https://example.supabase.co/functions/v1/guest-links")
        );
    }

    /// A build without compiled-in services of its own (including a development or release build
    /// with no `RDX_ACCOUNT_URL`) runs only with every service named, and says so rather than
    /// guess one.
    #[test]
    fn a_build_without_services_of_its_own_needs_them_named() {
        assert_eq!(built_in_with("development", None, None), None);
        assert_eq!(built_in_with("development", Some(RELAY), None), None);
        assert_eq!(built_in_with("release", None, Some(ACCOUNT)), None);
        assert_eq!(built_in_with("release", Some(RELAY), None), None);
        assert_eq!(built_in_with("beta", Some(RELAY), Some(ACCOUNT)), None);
        for bad_account in [
            "",
            "   ",
            "/",
            "///",
            "http://evil.test",
            "https://",
            "https://example.supabase.co ",
            " https://example.supabase.co",
            "https://example.supabase.co?x=1",
            "https://example.supabase.co#frag",
        ] {
            assert_eq!(
                built_in_with("development", None, Some(bad_account)),
                None,
                "development bad_account={bad_account:?}"
            );
            assert_eq!(
                built_in_with("release", Some(RELAY), Some(bad_account)),
                None,
                "release bad_account={bad_account:?}"
            );
        }
        for bad_relay in [
            "",
            "   ",
            "relay.example.com ",
            "wss://relay.example.com",
            "https://relay.example.com",
            "relay.example.com/path",
            "localhost",
        ] {
            assert_eq!(
                built_in_with("development", Some(bad_relay), Some(ACCOUNT)),
                None,
                "development bad_relay={bad_relay:?}"
            );
            assert_eq!(
                built_in_with("release", Some(bad_relay), Some(ACCOUNT)),
                None,
                "release bad_relay={bad_relay:?}"
            );
        }
        assert_eq!(
            built_in_with("development", None, Some("https://example.supabase.co/")),
            built_in_with("development", None, Some(ACCOUNT))
        );
        for flags in [
            &[][..],
            &["--splice", SPLICE, "--page", PAGE],
            &["--page", PAGE, "--plan", "plan.bin"],
            &["--splice", SPLICE, "--plan", "plan.bin"],
        ] {
            assert_eq!(
                parse_with(flags, None),
                Err(words::NO_SERVICES),
                "{flags:?}"
            );
        }
        let named = ["--splice", SPLICE, "--page", PAGE, "--plan", "plan.bin"];
        assert_eq!(
            parse_with(&named, None).map(|command| command.billing),
            Ok(None)
        );
    }

    /// A link lasts an hour unless told otherwise, and never no time or longer than the day
    /// its plan lasts at most.
    #[test]
    fn a_link_lasts_an_hour_unless_asked_and_never_nothing_or_past_a_day() {
        let plain = parsed(&[]).expect("no --seconds");
        assert_eq!((plain.seconds, plain.input), (3600, false));
        assert_eq!(parsed(&["--seconds", "0"]), Err(words::LINK_EMPTY));
        assert_eq!(parsed(&["--seconds", "86401"]), Err(words::LINK_PAST_A_DAY));
        assert_eq!(
            parsed(&["--seconds", "86400"]).map(|c| c.seconds),
            Ok(86400)
        );
    }

    /// A link carries sound only when `--audio` asks, once: the host offers its guest none
    /// otherwise.
    #[test]
    fn a_link_carries_sound_only_when_asked_once() {
        assert_eq!(parsed(&[]).map(|command| command.audio), Ok(false));
        assert_eq!(
            parsed(&["--audio", "--input"]).map(|command| (command.audio, command.input)),
            Ok((true, true))
        );
        assert_eq!(parsed(&["--audio", "--audio"]), Err(USAGE));
    }

    /// `--mic` is opt-in, accepted at most once, and strictly refused without `--input` so
    /// view-only guest links can never ask for reverse microphone audio.
    #[test]
    fn guest_mic_requires_input_and_defaults_off() {
        assert_eq!(parsed(&[]).map(|command| command.mic), Ok(false));
        assert_eq!(parsed(&["--input"]).map(|command| command.mic), Ok(false));
        assert_eq!(
            parsed(&["--mic"]),
            Err(rdx_words::mic::cli::GUEST_MIC_NEEDS_INPUT)
        );
        assert_eq!(
            parsed(&["--audio", "--mic"]),
            Err(rdx_words::mic::cli::GUEST_MIC_NEEDS_INPUT)
        );
        assert_eq!(
            parsed(&["--input", "--mic"]).map(|command| (command.input, command.mic)),
            Ok((true, true))
        );
        assert_eq!(
            parsed(&["--mic", "--input"]).map(|command| (command.input, command.mic)),
            Ok((true, true))
        );
        assert_eq!(parsed(&["--input", "--mic", "--mic"]), Err(USAGE));
    }

    /// A host reads no request whose address is longer than it takes, so an address that long
    /// is refused here, in its own words, rather than by a host that closes the request.
    #[test]
    fn an_address_longer_than_a_request_carries_is_refused_in_its_own_words() {
        let longest = |scheme: &str| format!("{scheme}{}", "a".repeat(2048 - scheme.len()));
        let (page, splice) = (longest("https://"), longest("wss://"));
        assert!(with_addresses(&page, &splice).is_ok());
        assert_eq!(
            with_addresses(&format!("{page}a"), SPLICE),
            Err(words::PAGE_TOO_LONG)
        );
        assert_eq!(
            with_addresses(PAGE, &format!("{splice}a")),
            Err(words::SPLICE_TOO_LONG)
        );
        assert_eq!(
            check(&format!("{splice}a"), PAGE, 60, None),
            Err(GuestOpenRefusal::SpliceAddress)
        );
        assert_eq!(
            check(SPLICE, &format!("{page}a"), 60, None),
            Err(GuestOpenRefusal::PageAddress)
        );
    }

    /// The page reads the link's secret and the host dials the splice, so either goes without
    /// TLS only to this computer's own loopback address, never to a name or another address.
    #[test]
    fn the_page_and_the_splice_go_without_tls_only_to_a_loopback_address() {
        let tls = with_addresses("https://guest.example.test", "wss://splice.example.test/x");
        assert!(tls.is_ok());
        for (page, splice) in [
            ("http://[::1]:8", "ws://[::1]:9"),
            ("http://127.1.2.3/", SPLICE),
        ] {
            assert!(with_addresses(page, splice).is_ok(), "{page} {splice}");
        }
        for page in [
            "http://192.0.2.1:9",
            "http://localhost:9",
            "http://127.0.0.1.example.test",
            "http://127.0.0.1@192.0.2.1",
            "ftp://127.0.0.1",
            "https://",
            "https://guest.example.test/a b",
            "https://guest.example.test/\n",
            r"http://127.0.0.1:80\evil",
            "http://[::1]:garbage",
        ] {
            assert_eq!(
                with_addresses(page, SPLICE),
                Err(words::PAGE_ADDRESS),
                "{page}"
            );
        }
        for splice in [
            "ws://192.0.2.1:9",
            "ws://[2001:db8::1]:9",
            "ws://127.0.0.1@192.0.2.1",
            "wss://",
            "wss://splice.example.test/a b",
            r"ws://127.0.0.1:80\evil",
            "ws://[::1]:garbage",
        ] {
            assert_eq!(
                with_addresses(PAGE, splice),
                Err(words::SPLICE_ADDRESS),
                "{splice}"
            );
        }
    }
}
