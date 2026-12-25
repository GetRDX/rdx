//! Fault injection of the `development` feature (the standalone Direct session design,
//! "Debug controls").
//!
//! A fault is asked for as `<kind>[:after_ms[:param]]`, once per run and never saved: a
//! shell passes its `--fault` argument to [`crate::facade::ViewerSession::inject_fault`], so
//! none can be left set on a computer. The presenter's `decode_error` is the presenter's own
//! and not parsed here.
//!
//! | kind | param | effect |
//! | --- | --- | --- |
//! | `drop_all` | none | the Direct endpoint drops every datagram it receives |
//! | `drop_ratio` | percent, 0 to 100 | it drops that share of them |
//! | `size_ceiling` | bytes | it drops datagrams longer than that |
//! | `probe_fail` | path class code, 1 wired, 2 Wi-Fi, 3 Tailscale, 4 other | no address of that class is probed |
//! | `grant_drop` | none | the host's input grants are taken and never given to the input lane |
//! | `signal_stall` | none | the session stops reading what the host signals |
//! | `route` | `direct`, `relayed` or `peer_relay` | the session takes the tunnel to the host to run so |
//! | `impair` | a profile of the impairment simulator, as `loss5`, then `session` to clock it once per session | the Direct endpoint's link is impaired so |
//!
//! `route` takes its name where the others take `after_ms`, as `route:relayed`, or after it,
//! as `route:5000:relayed`: the quality controls' measurements give a relayed path this way,
//! since the session itself learns of none (`Session::tailscale_path`).
//!
//! The first three are the endpoint's own (`ViewerEndpoint::set_fault`), set on every
//! attempt, and count `after_ms` from that attempt's PRESENTING. `impair` is the endpoint's
//! too (`ViewerEndpoint::set_impair`, under Direct media's `impair` feature, which the
//! `development` feature turns on): it is set on every attempt as the attempt starts, and
//! counts `after_ms` from then, so a profile's own times (`ratestep`'s 20 s to 40 s) start
//! over with every attempt. With `session` as its last part (`impair:0:ratestep:session`)
//! the profile's clock begins once, when the first attempt is set up, and a later attempt
//! starts where it has got to (`ViewerEndpoint::set_impair_from`). The others are the
//! core's, and count `after_ms` from the call; once in effect they stay. The session's
//! thread looks at them at least every quarter second, so a core fault starts within that
//! of its time.

use crate::journal::locked;
use rdx_direct_media::viewer::ViewerEndpoint;
use rdx_direct_media::PathClass;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Past this, a fault is a typing mistake.
const MAX_AFTER_MS: u32 = 3_600_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    DropAll,
    DropRatio,
    SizeCeiling,
    ProbeFail,
    GrantDrop,
    SignalStall,
    Route,
    Impair,
}

impl Kind {
    fn named(name: &str) -> Option<Self> {
        Some(match name {
            "drop_all" => Self::DropAll,
            "drop_ratio" => Self::DropRatio,
            "size_ceiling" => Self::SizeCeiling,
            "probe_fail" => Self::ProbeFail,
            "grant_drop" => Self::GrantDrop,
            "signal_stall" => Self::SignalStall,
            "route" => Self::Route,
            "impair" => Self::Impair,
            _ => return None,
        })
    }

    /// The code `rdx_dm_viewer_set_fault` takes, for the endpoint's own kinds.
    fn endpoint_code(self) -> Option<u32> {
        match self {
            Self::DropAll => Some(1),
            Self::DropRatio => Some(2),
            Self::SizeCeiling => Some(3),
            Self::ProbeFail | Self::GrantDrop | Self::SignalStall | Self::Route | Self::Impair => {
                None
            }
        }
    }
}

/// The routes `route` takes, by the parameter it keeps of each.
const ROUTE_DIRECT: u32 = 1;
const ROUTE_RELAYED: u32 = 2;
const ROUTE_PEER_RELAY: u32 = 3;

fn route_named(name: &str) -> Option<u32> {
    match name {
        "direct" => Some(ROUTE_DIRECT),
        "relayed" => Some(ROUTE_RELAYED),
        "peer_relay" => Some(ROUTE_PEER_RELAY),
        _ => None,
    }
}

/// The route a `route` fault's parameter names, as a QUALITY_REQUEST's report carries it.
pub(crate) fn route_of(fault: Fault) -> rdx_input::quality::TailscaleRoute {
    use rdx_input::quality::TailscaleRoute;
    match fault.param {
        ROUTE_DIRECT => TailscaleRoute::Direct,
        ROUTE_RELAYED => TailscaleRoute::Relayed,
        ROUTE_PEER_RELAY => TailscaleRoute::PeerRelay,
        _ => TailscaleRoute::Unknown,
    }
}

/// Why a fault was not taken.
#[cfg_attr(feature = "bindings", derive(uniffi::Error))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FaultError {
    /// The kind is none of the core's.
    UnknownKind,
    /// `after_ms` is not a number of milliseconds up to an hour.
    InvalidTiming,
    /// The parameter is missing, out of range, or given to a kind that takes none.
    InvalidParameter,
}

/// A binding gives an error to the other language with its text.
impl std::fmt::Display for FaultError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(match self {
            Self::UnknownKind => "the kind is none of the core's",
            Self::InvalidTiming => "after_ms is not a number of milliseconds up to an hour",
            Self::InvalidParameter => "the parameter is missing, out of range or not taken",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Fault {
    pub kind: Kind,
    pub after_ms: u32,
    pub param: u32,
    /// The simulator's profile an `impair` fault names; None for every other kind.
    pub profile: Option<Profile>,
    /// Whether an `impair` fault's profile is clocked once for the session, not for each attempt.
    pub is_session_clocked: bool,
}

impl Fault {
    /// Whether the endpoint injects it, not the core.
    pub(crate) fn is_endpoint(self) -> bool {
        self.kind.endpoint_code().is_some() || self.kind == Kind::Impair
    }
}

/// The last part of an `impair` fault that clocks its profile once per session.
const SESSION_CLOCK: &str = "session";

/// The longest profile name kept: the simulator's are a few letters.
const MAX_PROFILE: usize = 16;

/// The name of a profile of the impairment simulator, kept by value so that a fault stays
/// one to copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Profile {
    bytes: [u8; MAX_PROFILE],
    len: usize,
}

impl Profile {
    /// `name`, when it is a profile the simulator knows.
    fn named(name: &str) -> Option<Self> {
        rdx_direct_media::sim::Impairment::named(name)?;
        let mut bytes = [0; MAX_PROFILE];
        bytes
            .get_mut(..name.len())?
            .copy_from_slice(name.as_bytes());
        Some(Self {
            bytes,
            len: name.len(),
        })
    }

    pub(crate) fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes[..self.len]).unwrap_or_default()
    }
}

/// Reads `<kind>[:after_ms[:param]]`.
pub(crate) fn parse(spec: &str) -> Result<Fault, FaultError> {
    let mut parts = spec.split(':');
    let kind = parts
        .next()
        .and_then(Kind::named)
        .ok_or(FaultError::UnknownKind)?;
    if kind == Kind::Route {
        return parse_route(parts.collect());
    }
    let after_ms = match parts.next() {
        None | Some("") => 0,
        Some(text) => parse_after(text)?,
    };
    let param = parts.next();
    let clock = parts.next();
    if parts.next().is_some() || (clock.is_some() && kind != Kind::Impair) {
        return Err(FaultError::InvalidParameter);
    }
    if kind == Kind::Impair {
        let profile = param.and_then(Profile::named);
        let is_session_clocked = match clock {
            None => false,
            Some(SESSION_CLOCK) => true,
            Some(_) => return Err(FaultError::InvalidParameter),
        };
        return Ok(Fault {
            kind,
            after_ms,
            param: 0,
            profile: Some(profile.ok_or(FaultError::InvalidParameter)?),
            is_session_clocked,
        });
    }
    let number = param.map(|text| {
        text.parse::<u32>()
            .map_err(|_| FaultError::InvalidParameter)
    });
    let param = match (kind, number) {
        (Kind::DropRatio, Some(Ok(percent @ 0..=100))) => percent,
        (Kind::SizeCeiling, Some(Ok(bytes @ 1..))) => bytes,
        (Kind::ProbeFail, Some(Ok(code)))
            if u8::try_from(code)
                .ok()
                .and_then(PathClass::from_code)
                .is_some() =>
        {
            code
        }
        (Kind::DropAll | Kind::GrantDrop | Kind::SignalStall, None) => 0,
        _ => return Err(FaultError::InvalidParameter),
    };
    Ok(Fault {
        kind,
        after_ms,
        param,
        profile: None,
        is_session_clocked: false,
    })
}

/// Reads what follows `route:`: `<name>` or `<after_ms>:<name>`.
fn parse_route(parts: Vec<&str>) -> Result<Fault, FaultError> {
    let (after_ms, name) = match parts[..] {
        [name] => (0, name),
        [after, name] => (parse_after(after)?, name),
        _ => return Err(FaultError::InvalidParameter),
    };
    let param = route_named(name).ok_or(FaultError::InvalidParameter)?;
    Ok(Fault {
        kind: Kind::Route,
        after_ms,
        param,
        profile: None,
        is_session_clocked: false,
    })
}

fn parse_after(text: &str) -> Result<u32, FaultError> {
    text.parse::<u32>()
        .ok()
        .filter(|after| *after <= MAX_AFTER_MS)
        .ok_or(FaultError::InvalidTiming)
}

struct Armed {
    fault: Fault,
    /// When the fault takes effect.
    onset: Instant,
    /// For a session-clocked `impair`: when its profile's clock began, which is when the first attempt was set
    /// up after the fault was armed. None until then.
    clock_began: Option<Instant>,
}

/// The faults of one session.
#[derive(Default)]
pub(crate) struct Faults {
    armed: Mutex<Vec<Armed>>,
}

impl Faults {
    /// Arms `fault`. A kind armed again is replaced.
    pub(crate) fn inject(&self, fault: Fault, now: Instant) {
        let onset = now + Duration::from_millis(fault.after_ms.into());
        let mut armed = locked(&self.armed);
        armed.retain(|other| other.fault.kind != fault.kind);
        armed.push(Armed {
            fault,
            onset,
            clock_began: None,
        });
    }

    /// The core's own fault of `kind`, once it is in effect.
    pub(crate) fn active(&self, kind: Kind, now: Instant) -> Option<Fault> {
        let armed = locked(&self.armed);
        armed
            .iter()
            .find(|other| other.fault.kind == kind && now >= other.onset)
            .map(|other| other.fault)
    }

    /// Sets the endpoint's faults that are armed on `endpoint`, an attempt's that starts.
    pub(crate) fn set_on(&self, endpoint: &ViewerEndpoint) {
        self.set_kinds_on(endpoint, |_| true);
    }

    /// Sets the endpoint's fault of `kind`, just armed, on the running `endpoint`: the
    /// others it holds are left as they are, so an impairment is not started over.
    pub(crate) fn set_kind_on(&self, endpoint: &ViewerEndpoint, kind: Kind) {
        self.set_kinds_on(endpoint, |other| other == kind);
    }

    fn set_kinds_on(&self, endpoint: &ViewerEndpoint, is_wanted: impl Fn(Kind) -> bool) {
        {
            let armed = locked(&self.armed);
            let wanted = armed.iter().filter(|other| is_wanted(other.fault.kind));
            let endpoint_fault = wanted
                .rev()
                .find_map(|other| Some((other.fault, other.fault.kind.endpoint_code()?)));
            // A refusal is a parameter the endpoint did not take, which `parse` kept out.
            if let Some((fault, code)) = endpoint_fault {
                let _ = endpoint.set_fault(code, fault.after_ms, fault.param);
            }
        }
        if !is_wanted(Kind::Impair) {
            return;
        }
        if let Some((profile, start_in_ms)) = self.impair_start(Instant::now()) {
            let _ = endpoint.set_impair_from(start_in_ms, profile.as_str());
        }
    }

    /// The armed `impair` fault's profile and when it starts on an endpoint set up at `now`, in milliseconds
    /// from `now` (negative: that long ago). A per-attempt fault starts `after_ms` from `now`, every time. A
    /// session-clocked one starts `after_ms` from when its clock began, which is the first time this is asked
    /// after the fault was armed, so an attempt set up later finds the profile part of the way through.
    pub(crate) fn impair_start(&self, now: Instant) -> Option<(Profile, i64)> {
        let mut armed = locked(&self.armed);
        let other = armed
            .iter_mut()
            .find(|other| other.fault.kind == Kind::Impair)?;
        let fault = other.fault;
        let after = Duration::from_millis(fault.after_ms.into());
        let start = if fault.is_session_clocked {
            *other.clock_began.get_or_insert(now) + after
        } else {
            now + after
        };
        let start_in_ms = if start >= now {
            (start - now).as_millis() as i64
        } else {
            -((now - start).as_millis() as i64)
        };
        Some((fault.profile?, start_in_ms))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(spec: &str) -> Result<(Kind, u32, u32), FaultError> {
        parse(spec).map(|fault| (fault.kind, fault.after_ms, fault.param))
    }

    /// The grammar of the shell's `--fault <kind>[:after_ms[:param]]`.
    #[test]
    fn a_fault_is_read_as_kind_after_and_parameter() {
        assert_eq!(parsed("drop_all"), Ok((Kind::DropAll, 0, 0)));
        assert_eq!(parsed("drop_all:1500"), Ok((Kind::DropAll, 1500, 0)));
        assert_eq!(parsed("drop_ratio:0:30"), Ok((Kind::DropRatio, 0, 30)));
        assert_eq!(
            parsed("size_ceiling:200:900"),
            Ok((Kind::SizeCeiling, 200, 900))
        );
        assert_eq!(parsed("probe_fail::3"), Ok((Kind::ProbeFail, 0, 3)));
        assert_eq!(parsed("grant_drop:10"), Ok((Kind::GrantDrop, 10, 0)));
        assert_eq!(parsed("signal_stall"), Ok((Kind::SignalStall, 0, 0)));
    }

    /// `impair` names a profile the simulator knows, and nothing else.
    #[test]
    fn an_impairment_names_a_profile_of_the_simulator() {
        let impair = parse("impair:0:loss5").unwrap();
        assert_eq!((impair.kind, impair.after_ms), (Kind::Impair, 0));
        assert_eq!(
            impair.profile.map(|profile| profile.as_str().to_owned()),
            Some("loss5".into())
        );
        assert!(impair.is_endpoint());
        let later = parse("impair:2500:relay").unwrap();
        assert_eq!(
            (later.after_ms, later.profile.unwrap().as_str()),
            (2500, "relay")
        );
        assert_eq!(
            parse("impair::rate8").unwrap().profile.unwrap().as_str(),
            "rate8"
        );
        for spec in [
            "impair",
            "impair:0",
            "impair:0:",
            "impair:0:loss50",
            "impair:0:LOSS5",
            "impair:0:a_name_longer_than_any_profile",
            "impair:0:loss5:1",
        ] {
            assert_eq!(parse(spec), Err(FaultError::InvalidParameter), "{spec:?}");
        }
        assert_eq!(parse("impair:x:loss5"), Err(FaultError::InvalidTiming));
        assert_eq!(parse("drop_all").unwrap().profile, None);
    }

    /// `impair` counts from each attempt's start unless its last part says `session`.
    #[test]
    fn an_impairment_is_clocked_per_attempt_unless_it_says_session() {
        assert!(!parse("impair:0:ratestep").unwrap().is_session_clocked);
        let session = parse("impair:1500:ratestep:session").unwrap();
        assert!(session.is_session_clocked);
        assert_eq!((session.after_ms, session.kind), (1500, Kind::Impair));
        assert_eq!(session.profile.unwrap().as_str(), "ratestep");
        assert!(parse("impair::rate8:session").unwrap().is_session_clocked);
        for spec in [
            "impair:0:ratestep:attempt",
            "impair:0:ratestep:Session",
            "impair:0:ratestep:session:1",
            "impair:0:ratestep:",
            "drop_all:0:0:session",
        ] {
            assert_eq!(parse(spec), Err(FaultError::InvalidParameter), "{spec:?}");
        }
    }

    /// The profile's clock of an attempt that starts later: a per-attempt one starts over, a session's has gone on
    /// since the first attempt, so a `ratestep` cut does not slip with every attempt that ends.
    #[test]
    fn a_session_clocked_impairment_goes_on_across_attempts_and_a_per_attempt_one_starts_over() {
        let first = Instant::now();
        let later = first + Duration::from_secs(30);
        let start_in_ms = |spec: &str, at: Instant| {
            let faults = Faults::default();
            faults.inject(parse(spec).unwrap(), first);
            let one = faults.impair_start(first).map(|(_, start)| start);
            (one, faults.impair_start(at).map(|(_, start)| start))
        };
        assert_eq!(
            start_in_ms("impair:5000:ratestep", later),
            (Some(5_000), Some(5_000)),
            "each attempt starts its profile 5 s in"
        );
        assert_eq!(
            start_in_ms("impair:5000:ratestep:session", later),
            (Some(5_000), Some(-25_000)),
            "the profile began 25 s ago when the later attempt starts"
        );
    }

    /// The clock begins with the first attempt the fault is set on, not at the call, and arming the kind again
    /// begins a new one.
    #[test]
    fn a_session_clock_begins_at_the_first_attempt_and_again_when_the_fault_is_armed_again() {
        let armed = Instant::now();
        let at = |seconds: u64| armed + Duration::from_secs(seconds);
        let faults = Faults::default();
        assert_eq!(faults.impair_start(at(1)), None, "nothing armed");
        faults.inject(parse("impair:0:ratestep:session").unwrap(), armed);
        assert_eq!(faults.impair_start(at(4)).map(|found| found.1), Some(0));
        assert_eq!(
            faults.impair_start(at(24)).map(|found| found.1),
            Some(-20_000)
        );
        faults.inject(parse("impair:0:ratestep:session").unwrap(), at(30));
        assert_eq!(faults.impair_start(at(31)).map(|found| found.1), Some(0));
    }

    #[test]
    fn a_fault_that_is_misspelled_or_out_of_range_is_refused_with_the_reason() {
        let unknown = ["", "decode_error", "DropAll", "drop_all ", "drop-all"];
        for spec in unknown {
            assert_eq!(parsed(spec), Err(FaultError::UnknownKind), "{spec:?}");
        }
        for spec in [
            "drop_all:x",
            "drop_all:-1",
            "drop_all:3600001",
            "drop_all:1.5",
        ] {
            assert_eq!(parsed(spec), Err(FaultError::InvalidTiming), "{spec:?}");
        }
        let bad_parameters = [
            "drop_ratio",
            "drop_ratio:0",
            "drop_ratio:0:101",
            "size_ceiling:0:0",
            "size_ceiling:0",
            "probe_fail:0",
            "probe_fail:0:0",
            "probe_fail:0:5",
            "probe_fail:0:wired",
            "drop_all:0:1",
            "grant_drop:0:1",
            "signal_stall:0:1",
            "drop_all:0:0:0",
        ];
        for spec in bad_parameters {
            assert_eq!(parsed(spec), Err(FaultError::InvalidParameter), "{spec:?}");
        }
    }

    /// `route` names the tunnel's route where the others take their delay, or after it.
    #[test]
    fn a_route_is_named_alone_or_after_its_delay() {
        assert_eq!(parsed("route:relayed"), Ok((Kind::Route, 0, ROUTE_RELAYED)));
        assert_eq!(parsed("route:direct"), Ok((Kind::Route, 0, ROUTE_DIRECT)));
        assert_eq!(
            parsed("route:2500:peer_relay"),
            Ok((Kind::Route, 2500, ROUTE_PEER_RELAY))
        );
        for spec in [
            "route",
            "route:",
            "route:0",
            "route:relay",
            "route:0:relayed:1",
        ] {
            assert_eq!(parsed(spec), Err(FaultError::InvalidParameter), "{spec:?}");
        }
        assert_eq!(parsed("route:x:relayed"), Err(FaultError::InvalidTiming));
        use rdx_input::quality::TailscaleRoute;
        let route = |spec| route_of(parse(spec).unwrap());
        assert_eq!(route("route:relayed"), TailscaleRoute::Relayed);
        assert_eq!(route("route:direct"), TailscaleRoute::Direct);
        assert_eq!(route("route:peer_relay"), TailscaleRoute::PeerRelay);
    }

    /// Counted from the call; once in effect it stays, and a kind armed again starts over.
    #[test]
    fn a_core_fault_takes_effect_after_its_delay_from_the_call_and_stays() {
        let faults = Faults::default();
        let start = Instant::now();
        let after = |ms: u64| start + Duration::from_millis(ms);
        let stall = parse("signal_stall:100").unwrap();
        faults.inject(stall, start);
        assert_eq!(faults.active(Kind::SignalStall, after(99)), None);
        assert_eq!(faults.active(Kind::SignalStall, after(100)), Some(stall));
        assert_eq!(
            faults.active(Kind::SignalStall, after(99_000)),
            Some(stall),
            "it stays"
        );
        assert_eq!(
            faults.active(Kind::GrantDrop, after(99_000)),
            None,
            "another kind"
        );

        let again = parse("signal_stall:500").unwrap();
        faults.inject(again, after(1000));
        assert_eq!(faults.active(Kind::SignalStall, after(1499)), None);
        assert_eq!(faults.active(Kind::SignalStall, after(1500)), Some(again));
    }
}
