//! Windows Defender Firewall policy for the host program: what admits or blocks its TCP and
//! UDP traffic on the networks it serves, and the one change RDX makes to that policy.
//!
//! Inspection is read-only. A read reports, per protocol and network, one [`State`]; a
//! [`Plan`] names the only changes RDX makes: adding or re-pointing its own rules (fixed names
//! that the caller computes), turning them back on when asked explicitly, and removing the block
//! rules Windows itself added from its own prompt for this exact program on the Private profile.
//! [`change_script`] carries out exactly that plan in an elevated PowerShell, started by
//! [`start_powershell`] on the [`Route`] this process has: directly when it is already elevated,
//! after the UAC consent prompt otherwise. Nothing else ever changes, so the reader and the
//! script cannot disagree: user block rules, turned-off rules and "block all incoming
//! connections" are reported and left alone.

pub const PROFILE_DOMAIN: u32 = 1;
pub const PROFILE_PRIVATE: u32 = 2;
pub const PROFILE_PUBLIC: u32 = 4;

/// Conditions that narrow a rule beyond profile, interface, program, protocol and local port,
/// as `RuleFact::scope` bits (set by `native/firewall.cpp`). Windows applies a rule only when
/// all of its conditions hold, and RDX cannot show that any of these hold for every viewer
/// of an unpackaged, non-service `rdx-host.exe`, so a rule with any of them set is not
/// counted, neither as admitting the host nor as blocking it. One exception fails closed: a
/// block rule whose only bit is [`UNREADABLE`](scope::UNREADABLE) may still apply to every
/// viewer, so the host is never reported admitted beside it.
pub mod scope {
    /// `PackageFamilyName` or an application filter's `Package`: the rule belongs to one app
    /// package.
    pub const PACKAGE: u32 = 1 << 0;
    /// `Owner`: the rule belongs to one local user's app. Store and system app rules carry an
    /// owner, and also a package family (counted as [`PACKAGE`]).
    pub const OWNER: u32 = 1 << 1;
    /// `ServiceName`, including `*` (every service, but no ordinary program).
    pub const SERVICE: u32 = 1 << 2;
    /// Local or remote addresses other than Any.
    pub const ADDRESSES: u32 = 1 << 3;
    /// Remote ports other than Any; a viewer's source port is not known in advance.
    pub const REMOTE_PORTS: u32 = 1 << 4;
    /// Interface types other than All.
    pub const INTERFACE_TYPES: u32 = 1 << 5;
    /// Authorized local users, remote users or remote machines, or IPsec requirements.
    pub const AUTHENTICATION: u32 = 1 << 6;
    /// A condition could not be read.
    pub const UNREADABLE: u32 = 1 << 7;
}

/// One inbound rule for traffic of one protocol to the host program (or any program) and
/// port. Enabled rules are facts; a disabled rule is one only when Windows added it from its
/// own prompt for this exact program.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct RuleFact {
    pub allow: u32,
    pub profiles: u32,
    pub interface_scoped: u32,
    pub includes_tailscale: u32,
    /// [`scope`] bits; 0 when the rule applies to the host program on its profiles.
    pub scope: u32,
    /// 1 for a turned-off rule (only ever a prompt rule).
    pub disabled: u32,
    /// 1 when Windows added the rule from its own prompt ("TCP Query User{…}" or
    /// "UDP Query User{…}") for this exact program.
    pub prompt: u32,
}

/// Distinct rule shapes kept; the native side stores each shape once.
const MAX_RULES: usize = 128;

/// `Facts::rdx_private` and `Facts::rdx_tailscale` values: the state of RDX's own rule.
const RDX_ABSENT: u32 = 0;
const RDX_ON: u32 = 1;
const RDX_OFF: u32 = 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(C)]
pub struct Facts {
    pub enabled_profiles: u32,
    /// Profiles with "Block all incoming connections, including those in the list of allowed
    /// apps" on, where no allow rule takes effect.
    pub shielded_profiles: u32,
    /// Firewall profile of the Tailscale adapter, or 0 when none was found.
    pub tailscale_profile: u32,
    pub lan_profiles: u32,
    pub rule_count: u32,
    pub truncated: u32,
    /// RDX's Private rule for this protocol: 0 absent, 1 on, 2 off. Kept outside `rules`, so a
    /// truncated read never hides it.
    pub rdx_private: u32,
    pub rdx_domain: u32,
    /// RDX's Tailscale rule for this protocol: 0 absent, 1 on and bound to the Tailscale
    /// adapter this read found, 2 off, 3 on but bound elsewhere (or no adapter found). A rule
    /// in state 3 is never a fact.
    pub rdx_tailscale: u32,
    pub rules: [RuleFact; MAX_RULES],
}

impl Default for Facts {
    fn default() -> Self {
        Self {
            enabled_profiles: 0,
            shielded_profiles: 0,
            tailscale_profile: 0,
            lan_profiles: 0,
            rule_count: 0,
            truncated: 0,
            rdx_private: RDX_ABSENT,
            rdx_domain: RDX_ABSENT,
            rdx_tailscale: RDX_ABSENT,
            rules: [RuleFact::default(); MAX_RULES],
        }
    }
}

/// Windows' own prompt blocks listed by ID; more set `prompt_block_overflow`.
const MAX_PROMPT_BLOCKS: usize = 4;
/// Longest prompt-rule ID listed, in UTF-16 code units, plus its NUL.
const PROMPT_ID_UNITS: usize = 512;
/// Longest Tailscale adapter alias, in UTF-16 code units, plus its NUL.
const ALIAS_UNITS: usize = 257;

/// The policy for one port of the host program: TCP (the listener, ICE over TCP) and UDP
/// (ICE, Direct media), plus what the change script needs from the same read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(C)]
pub struct PortFacts {
    pub tcp: Facts,
    pub udp: Facts,
    /// IDs listed in `prompt_blocks`: enabled block rules Windows added from its own prompt
    /// for this exact program whose profiles are exactly Private.
    pub prompt_block_count: u32,
    /// 1 when more such rules exist than are listed (or one has too long an ID).
    pub prompt_block_overflow: u32,
    /// The alias of the Tailscale adapter the read found, NUL-terminated; empty for none.
    pub tailscale_alias: [u16; ALIAS_UNITS],
    pub prompt_blocks: [[u16; PROMPT_ID_UNITS]; MAX_PROMPT_BLOCKS],
}

// Keep in step with `RdxPortFacts` in native/firewall.cpp, which asserts the same size.
const _: () = assert!(std::mem::size_of::<PortFacts>() == 11_860);

impl Default for PortFacts {
    fn default() -> Self {
        Self {
            tcp: Facts::default(),
            udp: Facts::default(),
            prompt_block_count: 0,
            prompt_block_overflow: 0,
            tailscale_alias: [0; ALIAS_UNITS],
            prompt_blocks: [[0; PROMPT_ID_UNITS]; MAX_PROMPT_BLOCKS],
        }
    }
}

/// How the rules that count judge one network, before RDX's own rules are considered.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Coverage {
    /// An allow rule admits the host and no block rule applies.
    Allowed,
    /// A block rule applies; block rules win over any allow rule.
    Blocked,
    /// The firewall is enabled and no rule is shown to admit the host, or a block rule that
    /// could not be read fully may apply.
    Missing,
    /// The firewall is turned off for this network's profile.
    NotEnforced,
    /// The profile blocks all incoming connections, whatever the rules say.
    Shielded,
    /// The network is absent (for example Tailscale is not connected).
    Unknown,
}

/// What other devices on one network get from the firewall for one protocol.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum State {
    /// Admitted, not enforced, or the network is absent.
    Admitted,
    PublicNetwork,
    /// The profile blocks all incoming connections.
    Shielded,
    /// A block rule RDX leaves in place applies.
    Blocked,
    /// RDX's rule, or the allow rule Windows added from its prompt, is turned off.
    TurnedOff,
    /// Only block rules Windows added from its own prompt on the Private profile apply.
    PromptBlocked,
    /// RDX's rule is on, or the read was truncated, and still nothing is shown to admit the
    /// host.
    Unconfirmed,
    /// No rule admits the host and RDX's rule is absent (or bound to another adapter).
    NoRule,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Network {
    /// Private networks: LAN hosting is offered only there.
    Lan,
    /// The Tailscale adapter, on whatever profile Windows gives it.
    Tailscale,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Protocol {
    Tcp,
    Udp,
}

impl Protocol {
    pub fn name(self) -> &'static str {
        match self {
            Self::Tcp => "TCP",
            Self::Udp => "UDP",
        }
    }
}

/// One value per network the host serves.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Networks<T> {
    pub lan: T,
    pub tailscale: T,
}

impl<T: Copy> Networks<T> {
    pub fn get(&self, network: Network) -> T {
        match network {
            Network::Lan => self.lan,
            Network::Tailscale => self.tailscale,
        }
    }
}

pub type Inbound = Networks<State>;

/// Which of RDX's rules serves a network: the Private rule, or the rule bound to the Tailscale
/// adapter when that adapter is not on the Private profile.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Slot {
    Private,
    Domain,
    Tailscale,
}

/// RDX's rule in one slot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Own {
    Absent,
    On,
    Off,
    /// On but bound to another adapter, or no Tailscale adapter was found.
    Elsewhere,
}

impl Own {
    fn read(value: u32) -> Self {
        match value {
            RDX_ABSENT => Self::Absent,
            RDX_ON => Self::On,
            RDX_OFF => Self::Off,
            _ => Self::Elsewhere,
        }
    }
}

const PROTOCOLS: [Protocol; 2] = [Protocol::Tcp, Protocol::Udp];
const LAN_PROFILES: [u32; 3] = [PROFILE_PRIVATE, PROFILE_DOMAIN, PROFILE_PUBLIC];

fn coverage_rank(coverage: Coverage) -> u8 {
    match coverage {
        Coverage::Shielded => 5,
        Coverage::Blocked => 4,
        Coverage::Missing => 3,
        Coverage::Allowed => 2,
        Coverage::NotEnforced => 1,
        Coverage::Unknown => 0,
    }
}

fn state_rank(state: State) -> u8 {
    match state {
        State::PublicNetwork => 7,
        State::Shielded => 6,
        State::Blocked => 5,
        State::TurnedOff => 4,
        State::PromptBlocked => 3,
        State::Unconfirmed => 2,
        State::NoRule => 1,
        State::Admitted => 0,
    }
}

impl RuleFact {
    fn on(&self, network: Network) -> bool {
        match network {
            Network::Lan => self.interface_scoped == 0,
            Network::Tailscale => self.interface_scoped == 0 || self.includes_tailscale != 0,
        }
    }

    /// A block rule Windows added from its own prompt for this program, on Private only: the
    /// only block rule RDX ever replaces.
    fn private_prompt_block(&self) -> bool {
        self.prompt != 0
            && self.allow == 0
            && self.profiles == PROFILE_PRIVATE
            && self.interface_scoped == 0
            && self.scope == 0
    }
}

impl Facts {
    fn rules(&self) -> &[RuleFact] {
        &self.rules[..(self.rule_count as usize).min(MAX_RULES)]
    }

    pub fn active_lan_profiles(&self) -> u32 {
        let known = self.lan_profiles & (PROFILE_DOMAIN | PROFILE_PRIVATE | PROFILE_PUBLIC);
        if known == 0 {
            PROFILE_PRIVATE
        } else {
            known
        }
    }

    pub fn is_public_network(&self) -> bool {
        self.lan_profiles & PROFILE_PUBLIC != 0
            && !matches!(
                self.coverage_on(Network::Lan, PROFILE_PUBLIC),
                Coverage::Allowed | Coverage::NotEnforced
            )
    }

    fn on_network_profile(
        &self,
        network: Network,
        profile: u32,
    ) -> impl Iterator<Item = &RuleFact> {
        self.rules()
            .iter()
            .filter(move |rule| rule.profiles & profile != 0 && rule.on(network))
    }

    fn coverage_on(&self, network: Network, profile: u32) -> Coverage {
        if profile == 0 {
            return Coverage::Unknown;
        }
        if self.enabled_profiles & profile == 0 {
            return Coverage::NotEnforced;
        }
        if self.shielded_profiles & profile != 0 {
            return Coverage::Shielded;
        }
        let enabled = || {
            self.on_network_profile(network, profile)
                .filter(|rule| rule.disabled == 0)
        };
        let counted = || enabled().filter(|rule| rule.scope == 0);
        let unread_block = enabled().any(|rule| rule.allow == 0 && rule.scope == scope::UNREADABLE);
        if counted().any(|rule| rule.allow == 0) {
            Coverage::Blocked
        } else if self.truncated == 0 && !unread_block && counted().any(|rule| rule.allow != 0) {
            Coverage::Allowed
        } else {
            Coverage::Missing
        }
    }

    fn coverage(&self, network: Network) -> Coverage {
        match network {
            Network::Tailscale => self.coverage_on(Network::Tailscale, self.tailscale_profile),
            Network::Lan => {
                let active = self.active_lan_profiles();
                LAN_PROFILES
                    .into_iter()
                    .filter(|profile| active & profile != 0)
                    .map(|profile| self.coverage_on(Network::Lan, profile))
                    .max_by_key(|coverage| coverage_rank(*coverage))
                    .unwrap_or(Coverage::Unknown)
            }
        }
    }

    pub fn evaluate(&self) -> Networks<Coverage> {
        Networks {
            lan: self.coverage(Network::Lan),
            tailscale: self.coverage(Network::Tailscale),
        }
    }

    fn tailscale_slot(&self) -> Slot {
        if self.tailscale_profile != PROFILE_PRIVATE {
            Slot::Tailscale
        } else {
            Slot::Private
        }
    }

    fn own(&self, slot: Slot) -> Own {
        match slot {
            Slot::Private => Own::read(self.rdx_private),
            Slot::Domain => Own::read(self.rdx_domain),
            Slot::Tailscale => Own::read(self.rdx_tailscale),
        }
    }

    fn state_on(&self, network: Network, profile: u32, slot: Slot, overflow: bool) -> State {
        let blocked = match self.coverage_on(network, profile) {
            Coverage::Allowed | Coverage::NotEnforced | Coverage::Unknown => {
                return State::Admitted
            }
            Coverage::Shielded => return State::Shielded,
            Coverage::Blocked => true,
            Coverage::Missing => false,
        };
        if blocked
            && (self.truncated != 0
                || overflow
                || self.on_network_profile(network, profile).any(|rule| {
                    rule.disabled == 0
                        && rule.scope == 0
                        && rule.allow == 0
                        && !rule.private_prompt_block()
                }))
        {
            return State::Blocked;
        }
        let own = self.own(slot);
        let windows_allow_off = self.on_network_profile(network, profile).any(|rule| {
            rule.disabled != 0 && rule.prompt != 0 && rule.allow != 0 && rule.scope == 0
        });
        if own == Own::Off || windows_allow_off {
            State::TurnedOff
        } else if blocked {
            State::PromptBlocked
        } else if self.truncated != 0 || own == Own::On {
            State::Unconfirmed
        } else {
            State::NoRule
        }
    }

    fn state(&self, network: Network, overflow: bool) -> State {
        match network {
            Network::Tailscale => self.state_on(
                Network::Tailscale,
                self.tailscale_profile,
                self.tailscale_slot(),
                overflow,
            ),
            Network::Lan => {
                if self.is_public_network() {
                    return State::PublicNetwork;
                }
                let active = self.active_lan_profiles();
                let mut worst = State::Admitted;
                for (profile, slot) in [
                    (PROFILE_PRIVATE, Slot::Private),
                    (PROFILE_DOMAIN, Slot::Domain),
                ] {
                    if active & profile != 0 {
                        let candidate = self.state_on(Network::Lan, profile, slot, overflow);
                        if state_rank(candidate) > state_rank(worst) {
                            worst = candidate;
                        }
                    }
                }
                worst
            }
        }
    }
}

/// Which changes a plan may make.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode {
    /// Before a host listens: add or re-point RDX's rule where it is missing, and replace
    /// Windows' Private prompt blocks.
    Automatic,
    /// `rdx host allow-firewall`: also turn RDX's rule back on, or add it where only Windows'
    /// own allow rule is turned off.
    Explicit,
}

/// One of RDX's rules: its protocol and slot.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Shape {
    pub protocol: Protocol,
    pub slot: Slot,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Change {
    Add(Shape),
    /// Bind RDX's Tailscale rule to the adapter this read found.
    Repoint(Shape),
    Enable(Shape),
}

/// The changes one read calls for, and the networks they concern.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Plan {
    pub changes: Vec<Change>,
    /// IDs of Windows' Private prompt blocks for this program, all of them.
    pub removals: Vec<String>,
    pub lan: bool,
    pub tailscale: bool,
    /// The Tailscale adapter the read found, which a Tailscale rule is bound to.
    pub tailscale_alias: Option<String>,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty() && self.removals.is_empty()
    }

    pub fn adds(&self) -> bool {
        self.changes
            .iter()
            .any(|change| matches!(change, Change::Add(_) | Change::Repoint(_)))
    }

    pub fn enables(&self) -> bool {
        self.changes
            .iter()
            .any(|change| matches!(change, Change::Enable(_)))
    }
}

fn utf16_text(units: &[u16]) -> String {
    let end = units
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
}

impl PortFacts {
    pub fn facts(&self, protocol: Protocol) -> &Facts {
        match protocol {
            Protocol::Tcp => &self.tcp,
            Protocol::Udp => &self.udp,
        }
    }

    pub fn is_public_network(&self) -> bool {
        self.tcp.is_public_network() || self.udp.is_public_network()
    }

    pub fn only_public_network_blocking(&self) -> bool {
        if !self.is_public_network() {
            return false;
        }
        let overflow = self.prompt_block_overflow != 0;
        PROTOCOLS.into_iter().all(|protocol| {
            let facts = self.facts(protocol);
            let tailscale_ok = facts.state(Network::Tailscale, overflow) == State::Admitted;
            let private_ok = facts.state_on(Network::Lan, PROFILE_PRIVATE, Slot::Private, overflow)
                == State::Admitted;
            let domain_ok = facts.active_lan_profiles() & PROFILE_DOMAIN == 0
                || facts.state_on(Network::Lan, PROFILE_DOMAIN, Slot::Domain, overflow)
                    == State::Admitted;
            tailscale_ok && private_ok && domain_ok
        })
    }

    pub fn lan_profiles(&self) -> u32 {
        self.tcp.lan_profiles
    }

    pub fn state(&self, protocol: Protocol, network: Network) -> State {
        self.facts(protocol)
            .state(network, self.prompt_block_overflow != 0)
    }

    pub fn states(&self, protocol: Protocol) -> Inbound {
        Networks {
            lan: self.state(protocol, Network::Lan),
            tailscale: self.state(protocol, Network::Tailscale),
        }
    }

    pub fn tailscale_alias(&self) -> Option<String> {
        Some(utf16_text(&self.tailscale_alias)).filter(|alias| !alias.is_empty())
    }

    fn prompt_blocks(&self) -> Vec<String> {
        let count = (self.prompt_block_count as usize).min(MAX_PROMPT_BLOCKS);
        self.prompt_blocks[..count]
            .iter()
            .map(|id| utf16_text(id))
            .filter(|id| !id.is_empty())
            .collect()
    }

    /// The change for `shape` when RDX's rule there is `own` and should admit the host.
    fn admit(&self, shape: Shape, own: Own) -> Option<Change> {
        if shape.slot == Slot::Tailscale && self.tailscale_alias().is_none() {
            return None;
        }
        match own {
            Own::Absent => Some(Change::Add(shape)),
            Own::Elsewhere => Some(Change::Repoint(shape)),
            Own::On | Own::Off => None,
        }
    }

    fn record_plan(
        &self,
        plan: &mut Plan,
        mode: Mode,
        protocol: Protocol,
        network: Network,
        slot: Slot,
        state: State,
    ) {
        let facts = self.facts(protocol);
        let shape = Shape { protocol, slot };
        let own = facts.own(slot);
        let (change, remove) = match state {
            State::NoRule => (self.admit(shape, own), false),
            State::PromptBlocked => (self.admit(shape, own), true),
            State::TurnedOff if mode == Mode::Explicit => match own {
                Own::Off => (Some(Change::Enable(shape)), false),
                own => (self.admit(shape, own), false),
            },
            _ => (None, false),
        };
        if remove && plan.removals.is_empty() {
            plan.removals = self.prompt_blocks();
        }
        if let Some(change) = change {
            if !plan.changes.contains(&change) {
                plan.changes.push(change);
            }
        }
        if change.is_some() || remove {
            match network {
                Network::Lan => plan.lan = true,
                Network::Tailscale => plan.tailscale = true,
            }
        }
    }

    /// The changes `mode` makes for this read; nothing else is ever changed.
    pub fn plan(&self, mode: Mode) -> Plan {
        let mut plan = Plan {
            tailscale_alias: self.tailscale_alias(),
            ..Plan::default()
        };
        let overflow = self.prompt_block_overflow != 0;
        for protocol in PROTOCOLS {
            let facts = self.facts(protocol);
            let active = facts.active_lan_profiles();
            if active & PROFILE_PRIVATE != 0 || self.is_public_network() {
                let state = facts.state_on(Network::Lan, PROFILE_PRIVATE, Slot::Private, overflow);
                self.record_plan(
                    &mut plan,
                    mode,
                    protocol,
                    Network::Lan,
                    Slot::Private,
                    state,
                );
            }
            if active & PROFILE_DOMAIN != 0 {
                let state = facts.state_on(Network::Lan, PROFILE_DOMAIN, Slot::Domain, overflow);
                self.record_plan(&mut plan, mode, protocol, Network::Lan, Slot::Domain, state);
            }
            let tailscale_slot = facts.tailscale_slot();
            let tailscale_state = facts.state(Network::Tailscale, overflow);
            self.record_plan(
                &mut plan,
                mode,
                protocol,
                Network::Tailscale,
                tailscale_slot,
                tailscale_state,
            );
        }
        plan
    }
}

pub fn direct_media_channel(_channel: &str) -> bool {
    true
}

/// Longest program path a rule accepts, in UTF-16 code units: `MAX_PATH` less the terminating NUL.
const MAX_RULE_PROGRAM: usize = 259;

/// A host program path in the plain Win32 form a firewall rule accepts: `C:\…` or
/// `\\server\share\…`. Canonical paths carry the extended-length prefix (`\\?\C:\…`,
/// `\\?\UNC\server\share\…`), which `New-NetFirewallRule` rejects ("The application contains
/// invalid characters, or is an invalid length") although `-WhatIf` accepts it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuleProgram(String);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuleProgramError {
    /// Not a drive or network path to a file, or one whose plain form names another file
    /// (a `.` or `..` component, or a name ending in a dot or space).
    NotPlain,
    /// Longer than a rule accepts; the plain form's length in UTF-16 code units.
    TooLong(usize),
}

impl std::fmt::Display for RuleProgramError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotPlain => f.write_str(
                "it has no plain drive or network path form, the only form a firewall rule accepts",
            ),
            Self::TooLong(length) => write!(
                f,
                "it is {length} characters long, and a firewall rule accepts at most {MAX_RULE_PROGRAM}"
            ),
        }
    }
}

impl std::error::Error for RuleProgramError {}

/// `path` without an extended-length prefix: `\\?\UNC\server\…` becomes `\\server\…` and
/// `\\?\X` becomes `X`. `native/firewall.cpp` (`plain_path`) maps rules the same way.
fn without_extended_prefix(path: &str) -> String {
    let Some(rest) = path.strip_prefix(r"\\?\") else {
        return path.to_owned();
    };
    match rest.get(..4) {
        Some(unc) if unc.eq_ignore_ascii_case(r"UNC\") => format!(r"\\{}", &rest[4..]),
        _ => rest.to_owned(),
    }
}

/// A file or directory name that Win32 path parsing keeps as it is.
fn plain_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.ends_with(['.', ' '])
        && !name
            .chars()
            .any(|c| c < ' ' || matches!(c, '<' | '>' | ':' | '"' | '/' | '|' | '?' | '*'))
}

/// The names after a drive (`X:\`) or a share (`\\server\share\`), ending in a file name.
fn plain_names(path: &str) -> Option<std::str::Split<'_, char>> {
    if let Some(rest) = path.strip_prefix(r"\\") {
        let mut names = rest.splitn(3, '\\');
        let (server, share) = (names.next()?, names.next()?);
        let rest = names.next()?;
        (plain_name(server) && plain_name(share)).then(|| rest.split('\\'))
    } else {
        let rest = path.strip_prefix(|c: char| c.is_ascii_alphabetic())?;
        Some(rest.strip_prefix(r":\")?.split('\\'))
    }
}

impl RuleProgram {
    pub fn new(path: &str) -> Result<Self, RuleProgramError> {
        let plain = without_extended_prefix(path);
        if !plain_names(&plain).is_some_and(|mut names| names.all(plain_name)) {
            return Err(RuleProgramError::NotPlain);
        }
        let length = plain.encode_utf16().count();
        if length > MAX_RULE_PROGRAM {
            return Err(RuleProgramError::TooLong(length));
        }
        Ok(Self(plain))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The name (InstanceID) and display name of one of RDX's rules.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuleName {
    pub name: String,
    pub display: String,
}

/// RDX's four rules for one program; the caller derives them from the program path, so the
/// same path always gets the same rules.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuleNames {
    pub tcp_private: RuleName,
    pub tcp_domain: RuleName,
    pub tcp_tailscale: RuleName,
    pub udp_private: RuleName,
    pub udp_domain: RuleName,
    pub udp_tailscale: RuleName,
}

impl RuleNames {
    pub fn get(&self, shape: Shape) -> &RuleName {
        match (shape.protocol, shape.slot) {
            (Protocol::Tcp, Slot::Private) => &self.tcp_private,
            (Protocol::Tcp, Slot::Domain) => &self.tcp_domain,
            (Protocol::Tcp, Slot::Tailscale) => &self.tcp_tailscale,
            (Protocol::Udp, Slot::Private) => &self.udp_private,
            (Protocol::Udp, Slot::Domain) => &self.udp_domain,
            (Protocol::Udp, Slot::Tailscale) => &self.udp_tailscale,
        }
    }
}

/// The plan for one program, with what its rules are called.
pub struct ProgramChanges<'a> {
    pub plan: &'a Plan,
    pub program: &'a RuleProgram,
    pub names: &'a RuleNames,
}

/// The first lines of every change script. Elevated PowerShell would otherwise load commands
/// from the user's module path (Documents comes first), so the script loads NetSecurity from
/// `$PSHOME` with autoloading off, and uses nothing but the language, `Where-Object` and the
/// NetSecurity rule and filter cmdlets after it. `Unconditioned` reads a rule's ports,
/// addresses, interfaces and interface types again, elevated: the reader lists a prompt block
/// only when all of them are Any, and a rule changed since the read is left alone.
const PREAMBLE: &str = "$ErrorActionPreference = 'Stop'\n\
$ProgressPreference = 'SilentlyContinue'\n\
$PSModuleAutoLoadingPreference = 'None'\n\
$env:PSModulePath = [IO.Path]::Combine($PSHOME, 'Modules')\n\
Import-Module ([IO.Path]::Combine($PSHOME, 'Modules\\NetSecurity\\NetSecurity.psd1'))\n\
function Text($value) { [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($value)) }\n\
function Literal($value) { [Management.Automation.WildcardPattern]::Escape($value) }\n\
function Unconditioned($rule) {\n\
\x20 $port = $rule | Get-NetFirewallPortFilter\n\
\x20 $address = $rule | Get-NetFirewallAddressFilter\n\
\x20 $interface = $rule | Get-NetFirewallInterfaceFilter\n\
\x20 $type = $rule | Get-NetFirewallInterfaceTypeFilter\n\
\x20 \"$($port.LocalPort)|$($port.RemotePort)|$($address.LocalAddress)|$($address.RemoteAddress)|$($interface.InterfaceAlias)|$($type.InterfaceType)\" -ceq 'Any|Any|Any|Any|Any|Any'\n\
}\n";

/// `value` as a PowerShell expression that never ends a quoted string early: base64 of its
/// UTF-8 bytes, decoded in the script by its `Text` function, which every change script
/// defines (and any other script that uses this must define alike). PowerShell also ends a
/// single-quoted string at U+2018 to U+201B, which a profile name may contain.
pub fn text(value: &str) -> String {
    format!("(Text '{}')", base64(value.as_bytes()))
}

fn change_lines(entry: &ProgramChanges<'_>, script: &mut String) {
    use std::fmt::Write;
    let ProgramChanges {
        plan,
        program,
        names,
    } = entry;
    let _ = writeln!(script, "$program = {}", text(program.as_str()));
    if let Some(alias) = &plan.tailscale_alias {
        let _ = writeln!(script, "$alias = {}", text(alias));
    }
    for change in &plan.changes {
        let (Change::Add(shape) | Change::Repoint(shape) | Change::Enable(shape)) = change;
        let rule = names.get(*shape);
        let name = text(&rule.name);
        let _ = match change {
            Change::Add(_) => {
                let scope = match shape.slot {
                    Slot::Private => "-Profile Private".to_owned(),
                    Slot::Domain => "-Profile Domain".to_owned(),
                    Slot::Tailscale => "-InterfaceAlias (Literal $alias) -Profile Any".to_owned(),
                };
                writeln!(
                    script,
                    "if (-not (Get-NetFirewallRule -Name (Literal {name}) -ErrorAction SilentlyContinue)) {{\n\
                     \x20 $null = New-NetFirewallRule -Name {name} -DisplayName {} -Group 'RDX' -Direction Inbound -Action Allow -Program $program -Protocol {} {scope}\n\
                     }}",
                    text(&rule.display),
                    shape.protocol.name(),
                )
            }
            Change::Repoint(_) => writeln!(
                script,
                "$null = Set-NetFirewallRule -Name (Literal {name}) -InterfaceAlias (Literal $alias)"
            ),
            Change::Enable(_) => writeln!(
                script,
                "$null = Enable-NetFirewallRule -Name (Literal {name})"
            ),
        };
    }
    for id in &plan.removals {
        let _ = writeln!(
            script,
            "$id = {}\n\
             $rule = Get-NetFirewallRule -Name (Literal $id) -ErrorAction SilentlyContinue | Where-Object {{ $_.Name -ceq $id -and $_.Action -eq 'Block' -and $_.Enabled -eq 'True' -and $_.Profile -eq 'Private' }}\n\
             if ($rule -and (Unconditioned $rule)) {{ $null = Remove-NetFirewallRule -InputObject $rule }}",
            text(id)
        );
    }
}

/// PowerShell that makes exactly the planned changes for each program, and nothing else. An
/// add first checks for the exact name, so a concurrent start costs nothing; a prompt block is
/// removed only when the rule under its listed ID is still an enabled block rule on exactly
/// the Private profile with no other condition, as the elevated script itself reads it.
pub fn change_script(entries: &[ProgramChanges<'_>]) -> String {
    let mut script = PREAMBLE.to_owned();
    for entry in entries {
        change_lines(entry, &mut script);
    }
    script
}

/// Encodes a script for `powershell -EncodedCommand` (UTF-16LE, then base64), which
/// keeps the program path out of command-line quoting entirely.
pub fn encode_command(script: &str) -> String {
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    base64(&bytes)
}

/// Standard base64 with padding.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let value = chunk.iter().enumerate().fold(0u32, |value, (index, byte)| {
            value | u32::from(*byte) << (16 - 8 * index)
        });
        for index in 0..4 {
            if index <= chunk.len() {
                encoded.push(char::from(
                    ALPHABET[(value >> (18 - 6 * index)) as usize & 63],
                ));
            } else {
                encoded.push('=');
            }
        }
    }
    encoded
}

/// How a change script ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Elevation {
    Exited(u32),
    Declined,
    TimedOut,
    /// PowerShell did not start: nothing it would change has changed.
    Failed,
    /// PowerShell started (or may have), but how it ended cannot be read: what it changed
    /// must be read back.
    Unknown,
}

/// How this process can run an elevated change.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Route {
    /// Already elevated: PowerShell starts directly, with no prompt.
    Elevated,
    /// Not elevated, in a desktop session: Windows asks for consent (UAC).
    Uac,
    /// Not elevated in session 0, where Windows cannot show the consent prompt.
    NoDesktop,
}

#[cfg(windows)]
mod native {
    use super::{Elevation, PortFacts, Route, RuleNames};
    use std::{
        ffi::OsStr, os::windows::ffi::OsStrExt, path::Path, ptr::null, thread::JoinHandle,
        time::Duration,
    };

    /// RDX's rule names for one read; null for none.
    #[repr(C)]
    struct Names {
        tcp_private: *const u16,
        tcp_domain: *const u16,
        tcp_tailscale: *const u16,
        udp_private: *const u16,
        udp_domain: *const u16,
        udp_tailscale: *const u16,
    }

    unsafe extern "C" {
        fn rdx_firewall_inspect(
            program: *const u16,
            port: u16,
            names: *const Names,
            facts: *mut PortFacts,
        ) -> i32;
        fn rdx_firewall_route() -> i32;
        fn rdx_run_direct_powershell(
            encoded_command: *const u16,
            timeout_ms: u32,
            exit_code: *mut u32,
        ) -> i32;
        fn rdx_run_elevated_powershell(
            encoded_command: *const u16,
            timeout_ms: u32,
            exit_code: *mut u32,
        ) -> i32;
    }

    fn wide(value: &OsStr) -> Vec<u16> {
        value.encode_wide().chain(Some(0)).collect()
    }

    /// Reads the firewall policy for `port` of `program`, both protocols at once, with the
    /// states of RDX's rules named `names`. Runs on its own thread because the WMI and network
    /// objects need a private COM apartment.
    pub fn inspect(program: &Path, port: u16, names: Option<&RuleNames>) -> Option<PortFacts> {
        let program = wide(program.as_os_str());
        let names = names.map(|names| {
            [
                &names.tcp_private,
                &names.tcp_domain,
                &names.tcp_tailscale,
                &names.udp_private,
                &names.udp_domain,
                &names.udp_tailscale,
            ]
            .map(|rule| wide(OsStr::new(&rule.name)))
        });
        std::thread::spawn(move || {
            let pointers = names.as_ref().map(|names| Names {
                tcp_private: names[0].as_ptr(),
                tcp_domain: names[1].as_ptr(),
                tcp_tailscale: names[2].as_ptr(),
                udp_private: names[3].as_ptr(),
                udp_domain: names[4].as_ptr(),
                udp_tailscale: names[5].as_ptr(),
            });
            let mut facts = Box::<PortFacts>::default();
            // SAFETY: all pointers are valid and NUL-terminated for the call; native code
            // fills `facts` only.
            (unsafe {
                rdx_firewall_inspect(
                    program.as_ptr(),
                    port,
                    pointers
                        .as_ref()
                        .map_or(null(), |names| names as *const Names),
                    &mut *facts,
                )
            } == 1)
                .then_some(*facts)
        })
        .join()
        .ok()
        .flatten()
    }

    pub fn route() -> Route {
        // SAFETY: no arguments.
        match unsafe { rdx_firewall_route() } {
            0 => Route::Elevated,
            1 => Route::Uac,
            _ => Route::NoDesktop,
        }
    }

    /// Starts the system PowerShell with `encoded_command` on its own thread: directly on the
    /// Elevated route, after Windows' consent prompt on the Uac route. No limit applies while
    /// consent is pending; `limit` applies once PowerShell runs.
    pub fn start_powershell(
        encoded_command: &str,
        limit: Duration,
        route: Route,
    ) -> JoinHandle<Elevation> {
        let command = wide(OsStr::new(encoded_command));
        let timeout = u32::try_from(limit.as_millis()).unwrap_or(u32::MAX);
        std::thread::spawn(move || {
            let run = match route {
                Route::Elevated => rdx_run_direct_powershell,
                Route::Uac => rdx_run_elevated_powershell,
                Route::NoDesktop => return Elevation::Failed,
            };
            let mut code = 0u32;
            // SAFETY: the command is NUL-terminated and `code` outlives the call.
            match unsafe { run(command.as_ptr(), timeout, &mut code) } {
                0 => Elevation::Exited(code),
                1 => Elevation::Declined,
                2 => Elevation::TimedOut,
                3 => Elevation::Failed,
                _ => Elevation::Unknown,
            }
        })
    }
}

#[cfg(windows)]
pub use native::{inspect, route, start_powershell};

/// Extended-length paths and the plain paths they name, shared by the rule-writing and
/// rule-reading tests so both sides map the prefix alike.
#[cfg(test)]
const EXTENDED_LENGTH_FORMS: &[(&str, &str)] = &[
    (r"\\?\C:\RDX\rdx-host.exe", r"C:\RDX\rdx-host.exe"),
    (
        r"\\?\UNC\server\share\RDX\rdx-host.exe",
        r"\\server\share\RDX\rdx-host.exe",
    ),
    (
        r"\\?\unc\server\share\RDX\rdx-host.exe",
        r"\\server\share\RDX\rdx-host.exe",
    ),
];

#[cfg(all(windows, test))]
mod native_tests {
    use super::{
        change_script, encode_command, inspect, route, start_powershell, Elevation, Facts, Mode,
        Network, Plan, ProgramChanges, Protocol, Route, RuleFact, RuleName, RuleNames, RuleProgram,
        State, EXTENDED_LENGTH_FORMS, PREAMBLE,
    };
    use std::{ffi::OsStr, os::windows::ffi::OsStrExt, path::Path, time::Duration};

    unsafe extern "C" {
        fn rdx_firewall_ports_include(ports: *const u16, port: u16) -> i32;
        fn rdx_firewall_same_program(application: *const u16, program: *const u16) -> i32;
    }

    fn wide(value: &str) -> Vec<u16> {
        OsStr::new(value).encode_wide().chain(Some(0)).collect()
    }

    fn includes(ports: &str, port: u16) -> bool {
        let wide = wide(ports);
        // SAFETY: `wide` is NUL-terminated and outlives the call.
        unsafe { rdx_firewall_ports_include(wide.as_ptr(), port) == 1 }
    }

    /// Whether a rule whose program is `application` names the host at `program`.
    fn names(application: &str, program: &str) -> bool {
        let (application, program) = (wide(application), wide(program));
        // SAFETY: both are NUL-terminated and outlive the call.
        unsafe { rdx_firewall_same_program(application.as_ptr(), program.as_ptr()) == 1 }
    }

    #[test]
    fn rules_name_the_host_with_or_without_the_extended_length_prefix() {
        for (extended, plain) in EXTENDED_LENGTH_FORMS {
            assert!(names(plain, extended), "{plain} for {extended}");
            assert!(names(extended, plain), "{extended} for {plain}");
            assert!(names(extended, extended), "{extended}");
        }
        let host = r"\\?\C:\RDX\host-a\rdx-host.exe";
        assert!(!names(r"C:\RDX\host-b\rdx-host.exe", host));
        assert!(!names(r"C:\RDX\host-a\rdx-host.exe.old", host));
        assert!(!names(
            r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\RDX\host-a\rdx-host.exe",
            host
        ));
    }

    #[test]
    fn rules_name_the_host_in_any_letter_case_as_file_names_do() {
        let host = r"\\?\C:\Profiles\Zoë Ångström\AppData\Local\RDX\rdx-host.exe";
        assert!(names(
            r"c:\profiles\zoë ångström\appdata\local\rdx\rdx-host.exe",
            host
        ));
        assert!(names(
            r"C:\PROFILES\ZOË ÅNGSTRÖM\APPDATA\LOCAL\RDX\RDX-HOST.EXE",
            host
        ));
        assert!(!names(
            r"C:\Profiles\Zoe Angstrom\AppData\Local\RDX\rdx-host.exe",
            host
        ));
    }

    #[test]
    fn rules_name_the_host_through_machine_wide_environment_variables() {
        let root = std::env::var("SystemRoot").expect("SystemRoot is set on Windows");
        let host = format!(r"\\?\{root}\RDX\rdx-host.exe");
        assert!(names(r"%SystemRoot%\RDX\rdx-host.exe", &host));
        assert!(names(r"%systemroot%\rdx\RDX-HOST.EXE", &host));
        assert!(!names(r"%SystemRoot%\Other\rdx-host.exe", &host));
        for variable in ["ProgramFiles", "ProgramFiles(x86)"] {
            let directory = std::env::var(variable).expect("set on Windows x64");
            let host = format!(r"\\?\{directory}\RDX\rdx-host.exe");
            assert!(
                names(&format!(r"%{variable}%\RDX\rdx-host.exe"), &host),
                "{variable}"
            );
        }
    }

    /// A per-user variable in a rule's stored program takes a value that depends on the account
    /// expanding it, so it never names this user's host, whether the rule allows or blocks. The
    /// policy read hands these raw stored forms over: WMI's default store keeps a rule's `%…%`
    /// variables, where INetFwPolicy2 and the ActiveStore return them expanded.
    #[test]
    fn rules_never_name_the_host_through_per_user_or_unknown_variables() {
        for variable in ["LOCALAPPDATA", "USERPROFILE", "APPDATA", "TEMP"] {
            let directory = std::env::var(variable).expect("set for a signed-in user");
            let host = format!(r"\\?\{directory}\RDX\rdx-host.exe");
            // Written out, the same path names the host; no path in the messages, which would
            // carry the user name.
            assert!(
                names(&format!(r"{directory}\RDX\rdx-host.exe"), &host),
                "{variable}"
            );
            assert!(
                !names(&format!(r"%{variable}%\RDX\rdx-host.exe"), &host),
                "{variable}"
            );
        }
        let root = std::env::var("SystemRoot").expect("SystemRoot is set on Windows");
        let user = std::env::var("USERNAME").expect("USERNAME is set for a user");
        let host = format!(r"\\?\{root}\{user}\rdx-host.exe");
        assert!(!names(r"%SystemRoot%\%USERNAME%\rdx-host.exe", &host));
        // A lone percent sign is part of the name; a pair, even an empty one, is a variable.
        assert!(names(
            r"C:\RDX 100%\rdx-host.exe",
            r"\\?\C:\RDX 100%\rdx-host.exe"
        ));
        assert!(!names(
            r"C:\RDX\%%\rdx-host.exe",
            r"\\?\C:\RDX\%%\rdx-host.exe"
        ));
    }

    #[test]
    fn rules_count_only_when_their_local_ports_name_the_port() {
        assert!(includes("49379", 49379));
        assert!(includes("80,49379", 49379));
        assert!(includes("49000-49999", 49379));
        assert!(includes("*", 49379));
        assert!(includes("", 49379));
        assert!(!includes("49380", 49379));
        assert!(!includes("443,49000-49378", 49379));
        assert!(!includes("x49379", 49379));
    }

    /// Enabled inbound TCP rules for a program under `%SystemRoot%` on one local port, as
    /// `(program as stored, port)`, listed by PowerShell's NetSecurity module from the same
    /// stored policy. Windows' own rules write their programs this way.
    fn system_root_rules() -> Vec<(String, u16)> {
        let script = r#"$ProgressPreference = 'SilentlyContinue'
$ports = @{}; foreach ($filter in Get-NetFirewallPortFilter) { $ports[$filter.InstanceID] = $filter }
$rules = @{}; foreach ($rule in Get-NetFirewallRule -Enabled True -Direction Inbound) { $rules[$rule.InstanceID] = $rule }
foreach ($filter in Get-NetFirewallApplicationFilter) {
    $port = $ports[$filter.InstanceID]
    if ($rules.ContainsKey($filter.InstanceID) -and $filter.Program -like '%SystemRoot%\*' -and
        $port.Protocol -eq 'TCP' -and @($port.LocalPort).Count -eq 1 -and "$($port.LocalPort)" -match '^\d+$') {
        "$($filter.Program)|$($port.LocalPort)"
    }
}"#;
        let output = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .output()
            .expect("PowerShell runs");
        assert!(output.status.success(), "PowerShell lists the rules");
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| {
                let (program, port) = line.trim().rsplit_once('|')?;
                Some((program.to_owned(), port.parse().ok()?))
            })
            .collect()
    }

    /// Rules name programs in the policy as written, here through `%SystemRoot%`; the read
    /// must join each rule to its program, find it for the program it names and read every
    /// one of its conditions, so that it can count (scope 0). A condition read under a name
    /// the class does not define leaves every rule unreadable, and then no rule ever counts.
    #[test]
    fn the_policy_read_finds_rules_by_the_program_they_store() {
        let root = std::env::var("SystemRoot").expect("SystemRoot is set on Windows");
        let candidates = system_root_rules();
        assert!(!candidates.is_empty(), "Windows ships such rules");
        let absent = Path::new(r"C:\RDX\absent\rdx-host.exe");
        let found = candidates.iter().any(|(stored, port)| {
            let program = format!("{root}{}", &stored["%SystemRoot%".len()..]);
            let named = inspect(Path::new(&program), *port, None).expect("readable");
            let other = inspect(absent, *port, None).expect("readable");
            named
                .tcp
                .rules()
                .iter()
                .any(|rule| rule.scope == 0 && !other.tcp.rules().contains(rule))
        });
        assert!(found, "no counting rule found for the program it names");
    }

    /// One enabled inbound rule as PowerShell's NetSecurity module reports it, with the
    /// [`scope`](super::scope) bits its conditions should map to, worked out by the script
    /// from the cmdlets' own properties rather than the WMI rows `inspect` reads.
    struct OracleRule {
        fact: RuleFact,
        protocol: String,
        local_port: String,
        program: String,
    }

    /// Enabled inbound rules without an interface alias (so no interface or Tailscale fact),
    /// from the stored policy `inspect` reads. Read only.
    fn oracle_rules() -> Vec<OracleRule> {
        let script = r#"$ProgressPreference = 'SilentlyContinue'
function Index($items) { $map = @{}; foreach ($item in $items) { $map[$item.InstanceID] = $item }; $map }
function Narrows($values) { foreach ($value in @($values)) { if ($value -and "$value" -ne 'Any' -and "$value" -ne '*') { return $true } }; return $false }
$apps = Index (Get-NetFirewallApplicationFilter); $ports = Index (Get-NetFirewallPortFilter)
$addresses = Index (Get-NetFirewallAddressFilter); $interfaces = Index (Get-NetFirewallInterfaceFilter)
$types = Index (Get-NetFirewallInterfaceTypeFilter); $security = Index (Get-NetFirewallSecurityFilter)
$services = Index (Get-NetFirewallServiceFilter)
foreach ($rule in Get-NetFirewallRule -Enabled True -Direction Inbound) {
    $id = $rule.InstanceID; $app = $apps[$id]; $port = $ports[$id]; $address = $addresses[$id]
    $type = $types[$id]; $secure = $security[$id]; $service = $services[$id]
    if (-not ($app -and $port -and $address -and $interfaces[$id] -and $type -and $secure -and $service)) { continue }
    if (Narrows $interfaces[$id].InterfaceAlias) { continue }
    $scope = 0
    if ($rule.PackageFamilyName -or $app.Package) { $scope = $scope -bor 1 }
    if ($rule.Owner) { $scope = $scope -bor 2 }
    if ($service.Service -and $service.Service -ne 'Any') { $scope = $scope -bor 4 }
    if ((Narrows $address.LocalAddress) -or (Narrows $address.RemoteAddress) -or (Narrows $rule.RemoteDynamicKeywordAddresses)) { $scope = $scope -bor 8 }
    if (Narrows $port.RemotePort) { $scope = $scope -bor 16 }
    if ([int]$type.InterfaceType -ne 0) { $scope = $scope -bor 32 }
    if ([int]$rule.Action -eq 3 -or [int]$secure.Authentication -ne 0 -or [int]$secure.Encryption -ne 0 -or $secure.OverrideBlockRules -or
        (Narrows $secure.LocalUser) -or (Narrows $secure.RemoteUser) -or (Narrows $secure.RemoteMachine)) { $scope = $scope -bor 64 }
    $profiles = [int]$rule.Profile; if ($profiles -eq 0) { $profiles = 7 }
    $allow = if ([int]$rule.Action -eq 4) { 0 } else { 1 }
    $prompt = if ($app.Program -ne 'Any' -and ($id.StartsWith('TCP Query User{') -or $id.StartsWith('UDP Query User{'))) { 1 } else { 0 }
    "$allow|$profiles|$scope|$prompt|$($port.Protocol)|$(@($port.LocalPort) -join ',')|$($app.Program)"
}"#;
        let output = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .output()
            .expect("PowerShell runs");
        assert!(output.status.success(), "PowerShell lists the rules");
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| {
                let mut fields = line.trim().splitn(7, '|');
                let mut number = || fields.next()?.parse::<u32>().ok();
                let (allow, profiles, scope, prompt) = (number()?, number()?, number()?, number()?);
                let fact = RuleFact {
                    allow,
                    profiles,
                    scope,
                    prompt,
                    ..RuleFact::default()
                };
                Some(OracleRule {
                    fact,
                    protocol: fields.next()?.to_owned(),
                    local_port: fields.next()?.to_owned(),
                    program: fields.next()?.to_owned(),
                })
            })
            .collect()
    }

    /// The program path `inspect` can be asked about for a rule's stored program: any path for
    /// a rule on every program, a machine-wide variable expanded, or the path itself.
    fn askable_program(stored: &str) -> Option<String> {
        if stored.eq_ignore_ascii_case("Any") {
            return Some(r"C:\RDX\absent\rdx-host.exe".to_owned());
        }
        if let Some(rest) = stored.strip_prefix('%') {
            let (name, path) = rest.split_once('%')?;
            let known = ["SystemRoot", "windir", "ProgramFiles", "ProgramFiles(x86)"];
            if !known.iter().any(|known| known.eq_ignore_ascii_case(name)) {
                return None;
            }
            return Some(format!("{}{path}", std::env::var(name).ok()?));
        }
        let bytes = stored.as_bytes();
        (bytes.len() > 3 && bytes[1] == b':' && bytes[2] == b'\\').then(|| stored.to_owned())
    }

    /// The protocol's facts `inspect` reports for the rule's program and port, when the rule
    /// is for TCP or UDP (or any protocol) on one port or every port.
    fn inspect_rule(rule: &OracleRule) -> Option<Facts> {
        let program = askable_program(&rule.program)?;
        let port = match rule.local_port.as_str() {
            "" | "Any" => 49379,
            port => port.parse().ok()?,
        };
        let facts = inspect(Path::new(&program), port, None).expect("readable");
        match rule.protocol.as_str() {
            "TCP" | "Any" => Some(facts.tcp),
            "UDP" => Some(facts.udp),
            _ => None,
        }
    }

    /// Each narrowing condition is classified as PowerShell's NetSecurity cmdlets report it on
    /// this computer's own rules: for a rule showing it, `inspect` reports that rule's fact with
    /// exactly the oracle's bits, and a rule without any reports scope 0. A condition no rule
    /// here shows is skipped with a note. Nothing is printed about the rules themselves.
    #[test]
    fn the_policy_read_classifies_conditions_as_the_cmdlets_report_them() {
        use super::scope::*;
        let rules = oracle_rules();
        assert!(!rules.is_empty(), "Windows ships enabled inbound rules");
        let conditions = [
            ("package", PACKAGE),
            ("owner", OWNER),
            ("service", SERVICE),
            ("addresses", ADDRESSES),
            ("remote ports", REMOTE_PORTS),
            ("interface types", INTERFACE_TYPES),
            ("authentication", AUTHENTICATION),
            ("none", 0),
        ];
        let mut checked = 0;
        for (name, bit) in conditions {
            let shows = |rule: &&OracleRule| match bit {
                0 => rule.fact.scope == 0 && !rule.program.eq_ignore_ascii_case("Any"),
                bit => rule.fact.scope & bit != 0,
            };
            let Some((rule, facts)) = rules
                .iter()
                .filter(shows)
                .find_map(|rule| Some((rule, inspect_rule(rule)?)))
            else {
                println!("skipped: no enabled inbound rule here shows condition {name}");
                continue;
            };
            assert_eq!(facts.truncated, 0, "{name}");
            assert!(
                facts.rules().contains(&rule.fact),
                "{name}: expected {:?} among {:?}",
                rule.fact,
                facts.rules()
            );
            println!("checked: condition {name}");
            if bit != 0 {
                checked += 1;
            }
        }
        assert!(checked >= 4, "only {checked} conditions checked");
    }

    /// Variables the direct launch gives PowerShell (design: only these, built from Windows
    /// APIs), plus the one PowerShell adds itself.
    const LAUNCH_VARIABLES: &[&str] = &[
        "SystemRoot",
        "windir",
        "SystemDrive",
        "ComSpec",
        "Path",
        "PATHEXT",
        "PSModulePath",
        "TEMP",
        "TMP",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "ProgramData",
        "ALLUSERSPROFILE",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
        "CommonProgramFiles",
        "CommonProgramFiles(x86)",
        "CommonProgramW6432",
        "PROCESSOR_ARCHITECTURE",
        "NUMBER_OF_PROCESSORS",
        "PSExecutionPolicyPreference",
    ];

    fn run_direct(script: &str) -> Elevation {
        start_powershell(
            &encode_command(script),
            Duration::from_secs(60),
            Route::Elevated,
        )
        .join()
        .expect("the launch thread returns")
    }

    /// The direct launch (used when RDX is already elevated) gets System32 code only: after
    /// the preamble the NetSecurity cmdlets come from `$PSHOME`, no CLR or .NET variable and no
    /// variable outside the built environment reaches PowerShell, it runs in System32, and the
    /// rule cmdlets still work there (an environment missing something CIM needs breaks them).
    /// Exits 0 only if every check holds; each failure has its own exit code.
    #[test]
    fn a_direct_launch_loads_only_system_code() {
        let allowed = LAUNCH_VARIABLES
            .iter()
            .map(|name| format!("'{name}'"))
            .collect::<Vec<_>>()
            .join(", ");
        let script = format!(
            "{PREAMBLE}\
             $allowed = @({allowed})\n\
             $command = Get-Command Get-NetFirewallRule\n\
             if (-not $command.Module.Path.StartsWith([IO.Path]::Combine($PSHOME, 'Modules'), [StringComparison]::OrdinalIgnoreCase)) {{ exit 11 }}\n\
             foreach ($name in [Environment]::GetEnvironmentVariables().Keys) {{\n\
             \x20 if ($name -like 'COR_*' -or $name -like 'COMPlus_*' -or $name -like 'DOTNET_*' -or $name -eq '__PSLockdownPolicy') {{ exit 12 }}\n\
             \x20 if ($allowed -notcontains $name) {{ exit 13 }}\n\
             }}\n\
             if ([Environment]::CurrentDirectory.TrimEnd('\\') -ne [Environment]::SystemDirectory.TrimEnd('\\')) {{ exit 14 }}\n\
             $null = Get-NetFirewallRule -Name 'RDX-absent-rule-for-a-test' -ErrorAction SilentlyContinue\n\
             exit 0\n"
        );
        assert_eq!(run_direct(&script), Elevation::Exited(0));
    }

    #[test]
    fn a_direct_launch_reports_the_script_exit_code() {
        assert_eq!(run_direct("exit 3"), Elevation::Exited(3));
    }

    fn absent_names(tag: &str) -> RuleNames {
        let name = |protocol: &str, slot: &str| RuleName {
            name: format!("RDX-test-host-{protocol}-{tag}-{slot}"),
            display: format!("RDX host (test) {protocol} {tag} {slot}"),
        };
        RuleNames {
            tcp_private: name("TCP", "private"),
            tcp_domain: name("TCP", "domain"),
            tcp_tailscale: name("TCP", "tailscale"),
            udp_private: name("UDP", "private"),
            udp_domain: name("UDP", "domain"),
            udp_tailscale: name("UDP", "tailscale"),
        }
    }

    /// The read now includes turned-off rules (this PC has many, Windows' own among them), and
    /// only Windows' prompt rules for the program asked about may become facts from them.
    #[test]
    fn disabled_rules_never_become_facts() {
        let names = absent_names("absent000000");
        let read = inspect(
            Path::new(r"C:\RDX\absent\rdx-host.exe"),
            49379,
            Some(&names),
        )
        .expect("readable");
        for facts in [&read.tcp, &read.udp] {
            assert!(facts.rules().iter().all(|rule| rule.disabled == 0));
            assert!(facts.rules().iter().all(|rule| rule.prompt == 0));
            assert_eq!(
                (facts.rdx_private, facts.rdx_domain, facts.rdx_tailscale),
                (0, 0, 0)
            );
        }
        assert_eq!(read.prompt_block_count, 0);
    }

    fn powershell(script: &str) -> String {
        let output = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .output()
            .expect("PowerShell runs");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn quoted(value: &str) -> String {
        format!("'{}'", value.replace('\'', "''"))
    }

    /// A program path under this test's TMP that no real program uses, and a guard that
    /// removes every rule naming it, whatever the test added.
    struct Disposable {
        path: String,
        tag: String,
    }

    impl Disposable {
        fn new() -> Self {
            let tag = format!(
                "{:08x}{:04x}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .subsec_nanos()
                    & 0xffff
            );
            let path = std::env::temp_dir()
                .join(format!("rdx-firewall-test-{tag}"))
                .join("rdx-host.exe");
            Self {
                path: RuleProgram::new(path.to_str().unwrap())
                    .unwrap()
                    .as_str()
                    .to_owned(),
                tag,
            }
        }

        fn names(&self) -> RuleNames {
            absent_names(&self.tag)
        }

        fn read(&self) -> super::PortFacts {
            inspect(Path::new(&self.path), 49379, Some(&self.names())).expect("readable")
        }

        fn run(&self, plan: &Plan) -> Elevation {
            let script = change_script(&[ProgramChanges {
                plan,
                program: &RuleProgram::new(&self.path).unwrap(),
                names: &self.names(),
            }]);
            start_powershell(&encode_command(&script), Duration::from_secs(120), route())
                .join()
                .unwrap()
        }

        fn prompt_id(&self, protocol: &str) -> String {
            format!(
                "{protocol} Query User{{{}-0000-4000-8000-{}}}{}",
                &self.tag[..8],
                self.tag,
                self.path
            )
        }
    }

    impl Drop for Disposable {
        fn drop(&mut self) {
            let _ = admin(&format!(
                "$null = Get-NetFirewallApplicationFilter -Program {} | Get-NetFirewallRule | Remove-NetFirewallRule",
                quoted(&self.path)
            ));
        }
    }

    /// Runs `script` elevated on this process' route, so that a test running without
    /// elevation (through UAC) can still add and remove its disposable rules.
    fn admin(script: &str) -> Elevation {
        start_powershell(
            &encode_command(&format!("{PREAMBLE}{script}")),
            Duration::from_secs(120),
            route(),
        )
        .join()
        .expect("the launch thread returns")
    }

    #[test]
    #[ignore = "adds and removes Windows Defender Firewall rules for a disposable program path; run elevated, with the owner's approval"]
    fn a_windows_prompt_block_on_a_private_network_is_replaced() {
        let program = Disposable::new();
        for protocol in ["TCP", "UDP"] {
            powershell(&format!(
                "$null = New-NetFirewallRule -Name {} -DisplayName 'rdx-test prompt block' -Direction Inbound -Action Block -Program {} -Protocol {protocol} -Profile Private",
                quoted(&program.prompt_id(protocol)),
                quoted(&program.path)
            ));
        }
        let before = program.read();
        assert_eq!(
            before.state(Protocol::Tcp, Network::Lan),
            State::PromptBlocked
        );
        let plan = before.plan(Mode::Automatic);
        let mut removals = plan.removals.clone();
        removals.sort();
        assert_eq!(
            removals,
            vec![program.prompt_id("TCP"), program.prompt_id("UDP")]
        );
        assert_eq!(program.run(&plan), Elevation::Exited(0));
        let after = program.read();
        assert_eq!(after.prompt_block_count, 0);
        assert_eq!((after.tcp.rdx_private, after.udp.rdx_private), (1, 1));
        assert_eq!(after.state(Protocol::Tcp, Network::Lan), State::Admitted);
        assert_eq!(after.state(Protocol::Udp, Network::Lan), State::Admitted);
    }

    /// A prompt block that someone narrowed afterwards (local port, remote address, interface
    /// or interface type) is no longer Windows' pending all-port block, and the change script
    /// never removes it. So no read, elevated or not, may list it for removal: a start would
    /// otherwise ask for approval on every start and change nothing. Whatever one start
    /// changes, the next start's read plans nothing. Run it both elevated and from a
    /// least-privilege desktop task (each rule change then goes through UAC).
    #[test]
    #[ignore = "adds and removes Windows Defender Firewall rules for disposable program paths, with the owner's approval; run elevated and from a least-privilege interactive scheduled task, on a computer whose Tailscale adapter is up and Private"]
    fn a_narrowed_prompt_block_is_left_in_place_and_asks_at_most_once() {
        let alias = Disposable::new()
            .read()
            .tailscale_alias()
            .expect("a Tailscale adapter is up");
        // How the pair was narrowed, and the LAN and Tailscale states an elevated read gives it.
        let narrowings = [
            (
                "-LocalPort 49379".to_owned(),
                State::Blocked,
                State::Blocked,
            ),
            (
                "-RemoteAddress 192.0.2.0/24".to_owned(),
                State::Admitted,
                State::Admitted,
            ),
            (
                "-InterfaceType Wireless".to_owned(),
                State::Admitted,
                State::Admitted,
            ),
            (
                format!("-InterfaceAlias {}", quoted(&alias)),
                State::Admitted,
                State::Blocked,
            ),
        ];
        let mut wrong = Vec::new();
        for (condition, lan, tailscale) in narrowings {
            let program = Disposable::new();
            for protocol in ["TCP", "UDP"] {
                assert_eq!(
                    admin(&format!(
                        "$null = New-NetFirewallRule -Name {} -DisplayName 'rdx-test prompt block' -Direction Inbound -Action Block -Program {} -Protocol {protocol} -Profile Private {condition}",
                        quoted(&program.prompt_id(protocol)),
                        quoted(&program.path)
                    )),
                    Elevation::Exited(0),
                    "{condition}"
                );
            }
            let plan = program.read().plan(Mode::Automatic);
            if !plan.removals.is_empty() {
                wrong.push(format!("{condition}: lists {:?}", plan.removals));
                continue;
            }
            if !plan.is_empty() {
                assert_eq!(program.run(&plan), Elevation::Exited(0), "{condition}");
            }
            let after = program.read();
            let again = after.plan(Mode::Automatic);
            if !again.is_empty() {
                wrong.push(format!("{condition}: plans again {again:?}"));
            }
            let expected = super::Networks { lan, tailscale };
            for protocol in [Protocol::Tcp, Protocol::Udp] {
                if after.states(protocol) != expected {
                    wrong.push(format!(
                        "{condition}: {protocol:?} reads {:?}",
                        after.states(protocol)
                    ));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    #[ignore = "adds and removes Windows Defender Firewall rules for a disposable program path; run elevated, with the owner's approval"]
    fn a_turned_off_rdx_rule_is_reported_and_left_off() {
        let program = Disposable::new();
        let names = program.names();
        for rule in [&names.tcp_private, &names.udp_private] {
            powershell(&format!(
                "$null = New-NetFirewallRule -Name {} -DisplayName 'rdx-test turned off' -Enabled False -Direction Inbound -Action Allow -Program {} -Profile Private",
                quoted(&rule.name),
                quoted(&program.path)
            ));
        }
        let read = program.read();
        assert_eq!((read.tcp.rdx_private, read.udp.rdx_private), (2, 2));
        assert_eq!(read.state(Protocol::Tcp, Network::Lan), State::TurnedOff);
        assert!(read.plan(Mode::Automatic).is_empty());
        assert_eq!(
            program.run(&read.plan(Mode::Explicit)),
            Elevation::Exited(0)
        );
        assert_eq!(
            program.read().state(Protocol::Tcp, Network::Lan),
            State::Admitted
        );
    }

    #[test]
    #[ignore = "adds and removes Windows Defender Firewall rules for a disposable program path; run elevated, with the owner's approval"]
    fn the_tailscale_rule_binds_the_adapter_the_reader_found() {
        let program = Disposable::new();
        let read = program.read();
        let alias = read.tailscale_alias().expect("a Tailscale adapter is up");
        let plan = Plan {
            changes: vec![super::Change::Add(super::Shape {
                protocol: Protocol::Tcp,
                slot: super::Slot::Tailscale,
            })],
            tailscale_alias: Some(alias),
            ..Plan::default()
        };
        assert_eq!(program.run(&plan), Elevation::Exited(0));
        assert_eq!(program.read().tcp.rdx_tailscale, 1);
    }

    #[test]
    #[ignore = "run from an elevated SSH session"]
    fn an_elevated_ssh_session_changes_the_firewall_without_asking() {
        assert_eq!(route(), Route::Elevated);
    }

    #[test]
    #[ignore = "run from a least-privilege interactive scheduled task in the desktop session"]
    fn a_least_privilege_desktop_task_goes_through_uac() {
        assert_eq!(route(), Route::Uac);
    }

    /// Enabled inbound Private-only rules Windows added from its own prompt, as `(ID, program
    /// as stored, action)`, listed through the classes a normal user can read. Read only.
    fn private_prompt_rules() -> Vec<(String, String, String)> {
        powershell(
            r#"$ProgressPreference = 'SilentlyContinue'
foreach ($rule in Get-NetFirewallRule -Name 'TCP Query User{*', 'UDP Query User{*' -ErrorAction SilentlyContinue) {
    if ($rule.Enabled -eq 'True' -and $rule.Direction -eq 'Inbound' -and $rule.Profile -eq 'Private') {
        "$($rule.Name)|$(($rule | Get-NetFirewallApplicationFilter).Program)|$($rule.Action)"
    }
}"#,
        )
        .lines()
        .filter_map(|line| {
            let mut fields = line.trim().rsplitn(3, '|');
            let (action, program, id) = (fields.next()?, fields.next()?, fields.next()?);
            Some((id.to_owned(), program.to_owned(), action.to_owned()))
        })
        .collect()
    }

    /// A normal user's token cannot read the classes that hold a rule's ports, addresses and
    /// interfaces ("Access is denied"), yet a start must still see RDX's own rules and the
    /// block rules Windows added from its prompt, or it listens without a rule. This computer
    /// must already have such a block rule pair (TCP and UDP, Private only) for one program,
    /// and a Private allow rule Windows added for another. Nothing is changed and no path is
    /// printed. RDX's own rules are found by name, so an existing allow rule's ID stands in
    /// for one.
    #[test]
    #[ignore = "run from a least-privilege interactive scheduled task in the desktop session, on a computer with Windows prompt rules"]
    fn a_normal_user_reads_rdx_rules_and_windows_prompt_blocks() {
        assert_eq!(route(), Route::Uac, "not elevated");
        let rules = private_prompt_rules();
        let (tcp, udp, blocked) = rules
            .iter()
            .filter(|(id, _, action)| action == "Block" && id.starts_with("TCP"))
            .find_map(|(tcp, program, _)| {
                let (udp, ..) = rules.iter().find(|(id, other, action)| {
                    action == "Block" && id.starts_with("UDP") && other == program
                })?;
                Some((tcp.clone(), udp.clone(), program.clone()))
            })
            .expect("a TCP and UDP prompt block pair");
        let read = inspect(Path::new(&blocked), 49379, None).expect("readable without elevation");
        let mut listed = read.plan(Mode::Automatic).removals;
        listed.sort();
        let mut expected = vec![tcp, udp];
        expected.sort();
        assert!(listed == expected, "the two prompt blocks are listed");
        for protocol in [Protocol::Tcp, Protocol::Udp] {
            assert_eq!(read.state(protocol, Network::Lan), State::PromptBlocked);
        }

        let (allow, allowed, _) = rules
            .iter()
            .find(|(id, program, action)| {
                action == "Allow"
                    && id.starts_with("TCP")
                    && !program.eq_ignore_ascii_case(&blocked)
            })
            .expect("a TCP prompt allow rule for another program");
        let mut names = absent_names("absent000000");
        names.tcp_private.name = allow.clone();
        let read = inspect(Path::new(allowed), 49379, Some(&names)).expect("readable");
        assert_eq!(read.tcp.rdx_private, 1, "the named rule reads as on");
        assert_eq!(read.state(Protocol::Tcp, Network::Lan), State::Admitted);
    }

    /// The elevated script reads, itself, the conditions a normal user's read could not see
    /// before it removes a listed prompt block. Read only: the removal is replaced by an exit
    /// code, so the script reports whether it would remove the rule.
    #[test]
    #[ignore = "run elevated, on a computer with a Windows prompt block rule (Private only) and a prompt allow rule"]
    fn the_elevated_script_confirms_a_prompt_block_before_removing_it() {
        const WOULD_REMOVE: u32 = 7;
        let rules = private_prompt_rules();
        let would_remove = |id: &str, program: &str| {
            let plan = Plan {
                removals: vec![id.to_owned()],
                ..Plan::default()
            };
            let script = change_script(&[ProgramChanges {
                plan: &plan,
                program: &RuleProgram::new(program).expect("a plain path"),
                names: &absent_names("absent000000"),
            }]);
            let removal = "$null = Remove-NetFirewallRule -InputObject $rule";
            assert_eq!(script.matches(removal).count(), 1);
            run_direct(&script.replace(removal, &format!("exit {WOULD_REMOVE}")))
        };
        let (block, program, _) = rules
            .iter()
            .find(|(_, _, action)| action == "Block")
            .expect("a prompt block rule");
        assert_eq!(
            would_remove(block, program),
            Elevation::Exited(WOULD_REMOVE)
        );
        let (allow, program, _) = rules
            .iter()
            .find(|(_, _, action)| action == "Allow")
            .expect("a prompt allow rule");
        assert_eq!(would_remove(allow, program), Elevation::Exited(0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(enabled: u32, tailscale: u32, rules: &[RuleFact]) -> Facts {
        let mut facts = Facts {
            enabled_profiles: enabled,
            tailscale_profile: tailscale,
            rule_count: rules.len() as u32,
            ..Facts::default()
        };
        facts.rules[..rules.len()].copy_from_slice(rules);
        facts
    }

    fn rule(allow: bool, profiles: u32, scoped: bool, tailscale: bool) -> RuleFact {
        RuleFact {
            allow: allow.into(),
            profiles,
            interface_scoped: scoped.into(),
            includes_tailscale: tailscale.into(),
            ..RuleFact::default()
        }
    }

    /// An Any-program, any-port rule narrowed by `bits`.
    fn narrowed(allow: bool, profiles: u32, bits: u32) -> RuleFact {
        RuleFact {
            scope: bits,
            ..rule(allow, profiles, false, false)
        }
    }

    /// A rule Windows added from its own prompt for the host program.
    fn prompt(allow: bool, profiles: u32) -> RuleFact {
        RuleFact {
            prompt: 1,
            ..rule(allow, profiles, false, false)
        }
    }

    fn turned_off(rule: RuleFact) -> RuleFact {
        RuleFact {
            disabled: 1,
            ..rule
        }
    }

    const ALL: u32 = PROFILE_DOMAIN | PROFILE_PRIVATE | PROFILE_PUBLIC;
    const TAILSCALE: &str = "Tailscale";

    fn lan_and_tailscale(lan: Coverage, tailscale: Coverage) -> Networks<Coverage> {
        Networks { lan, tailscale }
    }

    const NARROWING: [u32; 8] = [
        scope::PACKAGE,
        scope::OWNER,
        scope::SERVICE,
        scope::ADDRESSES,
        scope::REMOTE_PORTS,
        scope::INTERFACE_TYPES,
        scope::AUTHENTICATION,
        scope::UNREADABLE,
    ];

    /// The enabled inbound Any-program rules of a Windows 11 PC with Store and system apps:
    /// app rules owned by the signed-in user on Domain and Private, the same on every profile,
    /// and rules for one local address.
    fn store_app_rules() -> Vec<RuleFact> {
        let mut rules = vec![narrowed(true, PROFILE_DOMAIN | PROFILE_PRIVATE, scope::OWNER); 20];
        rules.extend([narrowed(true, ALL, scope::OWNER); 7]);
        rules.extend([narrowed(true, PROFILE_DOMAIN | PROFILE_PRIVATE, scope::ADDRESSES); 2]);
        rules
    }

    #[test]
    fn app_rules_owned_by_a_user_do_not_admit_a_host_without_its_own_rule() {
        let inbound = facts(ALL, PROFILE_PRIVATE, &store_app_rules()).evaluate();
        assert_eq!(
            inbound,
            lan_and_tailscale(Coverage::Missing, Coverage::Missing)
        );
    }

    #[test]
    fn the_hosts_own_rule_still_admits_it_next_to_app_rules() {
        let mut rules = store_app_rules();
        rules.push(rule(true, PROFILE_PRIVATE, false, false));
        let inbound = facts(ALL, PROFILE_PRIVATE, &rules).evaluate();
        assert_eq!(
            inbound,
            lan_and_tailscale(Coverage::Allowed, Coverage::Allowed)
        );
    }

    /// The host's own allow rule next to `block`.
    fn beside_allow(block: RuleFact) -> Networks<Coverage> {
        facts(
            ALL,
            PROFILE_PRIVATE,
            &[rule(true, PROFILE_PRIVATE, false, false), block],
        )
        .evaluate()
    }

    #[test]
    fn a_narrowed_rule_neither_admits_nor_blocks_the_host() {
        for bits in NARROWING {
            let allow = facts(ALL, PROFILE_PRIVATE, &[narrowed(true, ALL, bits)]).evaluate();
            assert_eq!(allow.lan, Coverage::Missing, "allow scope {bits:#x}");
            assert_eq!(allow.tailscale, Coverage::Missing, "allow scope {bits:#x}");
            if bits != scope::UNREADABLE {
                let block = beside_allow(narrowed(false, ALL, bits));
                assert_eq!(block.lan, Coverage::Allowed, "block scope {bits:#x}");
            }
        }
    }

    /// A block rule for the host whose only unknown is a condition that could not be read may
    /// apply to every viewer, so the host is never reported admitted beside it. A condition
    /// that was read and narrows the rule still keeps it from counting: unread conditions can
    /// only narrow it further.
    #[test]
    fn an_unreadable_block_rule_keeps_the_host_from_reading_as_admitted() {
        let unreadable = beside_allow(narrowed(false, ALL, scope::UNREADABLE));
        assert_eq!(unreadable.lan, Coverage::Missing);
        assert_eq!(unreadable.tailscale, Coverage::Missing);
        let owned = beside_allow(narrowed(false, ALL, scope::OWNER | scope::UNREADABLE));
        assert_eq!(owned.lan, Coverage::Allowed);
        let elsewhere = beside_allow(narrowed(false, PROFILE_PUBLIC, scope::UNREADABLE));
        assert_eq!(elsewhere.lan, Coverage::Allowed);
    }

    #[test]
    fn a_truncated_read_never_reports_the_host_admitted() {
        let mut truncated = facts(ALL, PROFILE_PRIVATE, &[rule(true, ALL, false, false)]);
        truncated.truncated = 1;
        assert_eq!(truncated.evaluate().lan, Coverage::Missing);
        truncated.rules[1] = rule(false, ALL, false, false);
        truncated.rule_count = 2;
        assert_eq!(truncated.evaluate().lan, Coverage::Blocked);
    }

    #[test]
    fn blocking_all_incoming_connections_overrides_allow_rules() {
        let mut shielded = facts(ALL, PROFILE_PUBLIC, &[rule(true, ALL, false, false)]);
        shielded.shielded_profiles = PROFILE_PUBLIC;
        let inbound = shielded.evaluate();
        assert_eq!(inbound.lan, Coverage::Allowed);
        assert_eq!(inbound.tailscale, Coverage::Shielded);
        shielded.enabled_profiles = PROFILE_PRIVATE;
        assert_eq!(shielded.evaluate().tailscale, Coverage::NotEnforced);
    }

    #[test]
    fn a_block_rule_wins_over_allow_rules() {
        let inbound = facts(
            ALL,
            PROFILE_PRIVATE,
            &[
                rule(true, PROFILE_PRIVATE, false, false),
                rule(false, ALL, false, false),
            ],
        )
        .evaluate();
        assert_eq!(
            inbound,
            lan_and_tailscale(Coverage::Blocked, Coverage::Blocked)
        );
    }

    #[test]
    fn the_rules_rdx_adds_cover_lan_and_a_public_tailscale_adapter() {
        let added = [
            rule(true, PROFILE_PRIVATE, false, false),
            rule(true, ALL, true, true),
        ];
        let inbound = facts(ALL, PROFILE_PUBLIC, &added).evaluate();
        assert_eq!(
            inbound,
            lan_and_tailscale(Coverage::Allowed, Coverage::Allowed)
        );
    }

    #[test]
    fn a_rule_for_another_interface_does_not_cover_tailscale_or_lan() {
        let inbound = facts(ALL, PROFILE_PUBLIC, &[rule(true, ALL, true, false)]).evaluate();
        assert_eq!(
            inbound,
            lan_and_tailscale(Coverage::Missing, Coverage::Missing)
        );
    }

    #[test]
    fn disabled_profiles_and_absent_tailscale_are_reported_as_such() {
        let inbound = facts(PROFILE_PUBLIC, 0, &[]).evaluate();
        assert_eq!(
            inbound,
            lan_and_tailscale(Coverage::NotEnforced, Coverage::Unknown)
        );
    }

    /// A read where both protocols have `rules`, the Tailscale adapter (named "Tailscale") is
    /// on `tailscale`, and RDX's rules are in `private` and `bound` (the `rdx_*` states).
    fn read(tailscale: u32, rules: &[RuleFact], private: u32, bound: u32) -> PortFacts {
        let mut read = PortFacts::default();
        for facts in [&mut read.tcp, &mut read.udp] {
            *facts = super::tests::facts(ALL, tailscale, rules);
            facts.rdx_private = private;
            facts.rdx_tailscale = bound;
        }
        if tailscale != 0 {
            for (unit, value) in read
                .tailscale_alias
                .iter_mut()
                .zip(TAILSCALE.encode_utf16())
            {
                *unit = value;
            }
        }
        read
    }

    fn list_prompt_blocks(read: &mut PortFacts, ids: &[&str]) {
        for (slot, id) in read.prompt_blocks.iter_mut().zip(ids) {
            for (unit, value) in slot.iter_mut().zip(id.encode_utf16()) {
                *unit = value;
            }
        }
        read.prompt_block_count = ids.len() as u32;
    }

    fn both(state: State) -> Inbound {
        Networks {
            lan: state,
            tailscale: state,
        }
    }

    fn private(protocol: Protocol) -> Shape {
        Shape {
            protocol,
            slot: Slot::Private,
        }
    }

    fn bound(protocol: Protocol) -> Shape {
        Shape {
            protocol,
            slot: Slot::Tailscale,
        }
    }

    fn adds(shapes: &[Shape]) -> Vec<Change> {
        shapes.iter().map(|shape| Change::Add(*shape)).collect()
    }

    #[test]
    fn a_missing_rule_is_added_only_where_rdx_has_none() {
        let absent = read(PROFILE_PRIVATE, &store_app_rules(), RDX_ABSENT, RDX_ABSENT);
        assert_eq!(absent.states(Protocol::Tcp), both(State::NoRule));
        let plan = absent.plan(Mode::Automatic);
        assert_eq!(
            plan.changes,
            adds(&[private(Protocol::Tcp), private(Protocol::Udp)])
        );
        assert!(plan.lan && plan.tailscale && plan.removals.is_empty());

        // RDX's rule is on, yet nothing shows the host admitted: asking again would not help.
        let on = read(PROFILE_PRIVATE, &[], RDX_ON, RDX_ABSENT);
        assert_eq!(on.states(Protocol::Udp), both(State::Unconfirmed));
        assert!(on.plan(Mode::Automatic).is_empty());
        assert!(on.plan(Mode::Explicit).is_empty());

        let mut truncated = read(PROFILE_PRIVATE, &[], RDX_ABSENT, RDX_ABSENT);
        truncated.tcp.truncated = 1;
        truncated.udp.truncated = 1;
        assert_eq!(truncated.states(Protocol::Tcp), both(State::Unconfirmed));
        assert!(truncated.plan(Mode::Automatic).is_empty());

        let unreadable = [narrowed(false, ALL, scope::UNREADABLE)];
        let first = read(PROFILE_PRIVATE, &unreadable, RDX_ABSENT, RDX_ABSENT);
        assert_eq!(first.states(Protocol::Tcp), both(State::NoRule));
        assert!(!first.plan(Mode::Automatic).is_empty());
        let after = read(PROFILE_PRIVATE, &unreadable, RDX_ON, RDX_ABSENT);
        assert_eq!(after.states(Protocol::Tcp), both(State::Unconfirmed));
        assert!(after.plan(Mode::Automatic).is_empty());

        let admitted = read(
            PROFILE_PRIVATE,
            &[rule(true, PROFILE_PRIVATE, false, false)],
            RDX_ON,
            RDX_ABSENT,
        );
        assert_eq!(admitted.states(Protocol::Tcp), both(State::Admitted));
        assert!(admitted.plan(Mode::Explicit).is_empty());
    }

    #[test]
    fn a_turned_off_rule_is_left_off() {
        let rdx_off = read(PROFILE_PRIVATE, &[], RDX_OFF, RDX_ABSENT);
        assert_eq!(rdx_off.states(Protocol::Tcp), both(State::TurnedOff));
        assert!(rdx_off.plan(Mode::Automatic).is_empty());
        let explicit = rdx_off.plan(Mode::Explicit);
        assert_eq!(
            explicit.changes,
            vec![
                Change::Enable(private(Protocol::Tcp)),
                Change::Enable(private(Protocol::Udp))
            ]
        );
        assert!(explicit.enables() && !explicit.adds());

        // Windows' own allow rule from its prompt, turned off: it never admits the host.
        let windows_off = read(
            PROFILE_PRIVATE,
            &[turned_off(prompt(true, PROFILE_PRIVATE))],
            RDX_ABSENT,
            RDX_ABSENT,
        );
        assert_eq!(windows_off.states(Protocol::Tcp), both(State::TurnedOff));
        assert!(windows_off.plan(Mode::Automatic).is_empty());
        assert_eq!(
            windows_off.plan(Mode::Explicit).changes,
            adds(&[private(Protocol::Tcp), private(Protocol::Udp)])
        );
        // A turned-off rule that is not Windows' own is no fact at all.
        let other_off = read(
            PROFILE_PRIVATE,
            &[turned_off(rule(true, PROFILE_PRIVATE, false, false))],
            RDX_ABSENT,
            RDX_ABSENT,
        );
        assert_eq!(other_off.states(Protocol::Tcp), both(State::NoRule));
    }

    const TCP_PROMPT: &str =
        r"TCP Query User{0A1B2C3D-0000-4000-8000-000000000001}C:\RDX\rdx-host.exe";
    const UDP_PROMPT: &str =
        r"UDP Query User{0A1B2C3D-0000-4000-8000-000000000002}C:\RDX\rdx-host.exe";

    fn prompt_blocked(tailscale: u32, extra: &[RuleFact]) -> PortFacts {
        let mut rules = vec![prompt(false, PROFILE_PRIVATE)];
        rules.extend_from_slice(extra);
        let mut read = read(tailscale, &rules, RDX_ABSENT, RDX_ABSENT);
        list_prompt_blocks(&mut read, &[TCP_PROMPT, UDP_PROMPT]);
        read
    }

    #[test]
    fn only_windows_private_prompt_blocks_are_replaced() {
        let replaced = prompt_blocked(PROFILE_PRIVATE, &[]);
        assert_eq!(replaced.states(Protocol::Tcp), both(State::PromptBlocked));
        let plan = replaced.plan(Mode::Automatic);
        assert_eq!(plan.removals, vec![TCP_PROMPT, UDP_PROMPT]);
        assert_eq!(
            plan.changes,
            adds(&[private(Protocol::Tcp), private(Protocol::Udp)])
        );
        // With RDX's rule already on, only the block goes.
        let mut on = replaced;
        on.tcp.rdx_private = RDX_ON;
        on.udp.rdx_private = RDX_ON;
        let plan = on.plan(Mode::Automatic);
        assert!(plan.changes.is_empty());
        assert_eq!(plan.removals.len(), 2);

        let user_block = prompt_blocked(
            PROFILE_PRIVATE,
            &[rule(false, PROFILE_PRIVATE, false, false)],
        );
        assert_eq!(user_block.states(Protocol::Tcp), both(State::Blocked));
        assert!(user_block.plan(Mode::Explicit).is_empty());

        // On a Public Tailscale adapter, Windows' Public prompt block is left in place, while
        // the Private one on the LAN is still replaced.
        let mut public = read(
            PROFILE_PUBLIC,
            &[
                prompt(false, PROFILE_PRIVATE),
                prompt(false, PROFILE_PUBLIC),
            ],
            RDX_ABSENT,
            RDX_ABSENT,
        );
        list_prompt_blocks(&mut public, &[TCP_PROMPT]);
        assert_eq!(
            public.state(Protocol::Tcp, Network::Lan),
            State::PromptBlocked
        );
        assert_eq!(
            public.state(Protocol::Tcp, Network::Tailscale),
            State::Blocked
        );
        let plan = public.plan(Mode::Automatic);
        assert!(plan.lan && !plan.tailscale);
        assert!(!plan
            .changes
            .iter()
            .any(|change| matches!(change, Change::Add(shape) if shape.slot == Slot::Tailscale)));

        let mut truncated = prompt_blocked(PROFILE_PRIVATE, &[]);
        truncated.tcp.truncated = 1;
        truncated.udp.truncated = 1;
        assert_eq!(truncated.states(Protocol::Tcp), both(State::Blocked));
        assert!(truncated.plan(Mode::Automatic).is_empty());

        let mut overflow = prompt_blocked(PROFILE_PRIVATE, &[]);
        overflow.prompt_block_overflow = 1;
        assert_eq!(overflow.states(Protocol::Udp), both(State::Blocked));
        assert!(overflow.plan(Mode::Automatic).is_empty());
    }

    #[test]
    fn tailscale_needs_its_own_rule_only_off_the_private_profile() {
        let private_adapter = read(PROFILE_PRIVATE, &[], RDX_ABSENT, RDX_ABSENT);
        assert!(!private_adapter
            .plan(Mode::Automatic)
            .changes
            .iter()
            .any(|change| matches!(change, Change::Add(shape) if shape.slot == Slot::Tailscale)));

        let public_adapter = read(PROFILE_PUBLIC, &[], RDX_ABSENT, RDX_ABSENT);
        let plan = public_adapter.plan(Mode::Automatic);
        assert_eq!(
            plan.changes,
            adds(&[
                private(Protocol::Tcp),
                bound(Protocol::Tcp),
                private(Protocol::Udp),
                bound(Protocol::Udp)
            ])
        );
        assert_eq!(plan.tailscale_alias.as_deref(), Some(TAILSCALE));

        // RDX's Tailscale rule bound to another adapter never counts and is re-pointed.
        let elsewhere = read(PROFILE_PUBLIC, &[], RDX_ON, 3);
        assert_eq!(
            elsewhere.state(Protocol::Tcp, Network::Tailscale),
            State::NoRule
        );
        assert_eq!(
            elsewhere.plan(Mode::Automatic).changes,
            vec![
                Change::Repoint(bound(Protocol::Tcp)),
                Change::Repoint(bound(Protocol::Udp))
            ]
        );

        let no_adapter = read(0, &[], RDX_ABSENT, 3);
        assert_eq!(
            no_adapter.state(Protocol::Tcp, Network::Tailscale),
            State::Admitted
        );
        let plan = no_adapter.plan(Mode::Automatic);
        assert!(plan.lan && !plan.tailscale);
        assert_eq!(plan.tailscale_alias, None);
    }

    fn program(path: &str) -> RuleProgram {
        RuleProgram::new(path).expect("a plain host path")
    }

    fn names() -> RuleNames {
        let name = |protocol: &str, slot: &str| RuleName {
            name: format!("RDX-development-host-{protocol}-0123456789ab-{slot}"),
            display: format!("RDX host (development) {protocol} 0123456789ab {slot}"),
        };
        RuleNames {
            tcp_private: name("TCP", "private"),
            tcp_domain: name("TCP", "domain"),
            tcp_tailscale: name("TCP", "tailscale"),
            udp_private: name("UDP", "private"),
            udp_domain: name("UDP", "domain"),
            udp_tailscale: name("UDP", "tailscale"),
        }
    }

    fn script_for(plan: &Plan, path: &str) -> String {
        change_script(&[ProgramChanges {
            plan,
            program: &program(path),
            names: &names(),
        }])
    }

    fn decoded(script: &str) -> Vec<String> {
        script
            .split("(Text '")
            .skip(1)
            .map(|rest| {
                let encoded = &rest[..rest.find('\'').unwrap()];
                String::from_utf8(decode64(encoded)).unwrap()
            })
            .collect()
    }

    fn decode64(text: &str) -> Vec<u8> {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let values: Vec<u32> = text
            .bytes()
            .filter(|byte| *byte != b'=')
            .map(|byte| ALPHABET.iter().position(|a| *a == byte).unwrap() as u32)
            .collect();
        let mut bytes = Vec::new();
        for chunk in values.chunks(4) {
            let value = chunk.iter().enumerate().fold(0, |value, (index, sextet)| {
                value | sextet << (18 - 6 * index)
            });
            bytes.extend((0..chunk.len() - 1).map(|index| (value >> (16 - 8 * index)) as u8));
        }
        bytes
    }

    #[test]
    fn the_script_makes_exactly_the_planned_changes() {
        let mut public = prompt_blocked(PROFILE_PUBLIC, &[]);
        public.tcp.rdx_tailscale = 3;
        let plan = public.plan(Mode::Automatic);
        let script = script_for(&plan, r"\\?\C:\RDX\o'neil\rdx-host.exe");
        let texts = decoded(&script);
        assert!(texts.contains(&r"C:\RDX\o'neil\rdx-host.exe".to_owned()));
        assert!(texts.contains(&TAILSCALE.to_owned()));
        assert!(texts.contains(&TCP_PROMPT.to_owned()) && texts.contains(&UDP_PROMPT.to_owned()));
        assert!(texts.contains(&"RDX-development-host-UDP-0123456789ab-tailscale".to_owned()));
        assert_eq!(script.matches("New-NetFirewallRule").count(), 3);
        assert_eq!(
            script
                .matches("-Group 'RDX' -Direction Inbound -Action Allow -Program $program -Protocol TCP -Profile Private\n")
                .count(),
            1
        );
        assert_eq!(
            script
                .matches("-Program $program -Protocol UDP -InterfaceAlias (Literal $alias) -Profile Any\n")
                .count(),
            1
        );
        assert_eq!(
            script
                .matches("Set-NetFirewallRule -Name (Literal (Text '")
                .count(),
            1,
            "the TCP Tailscale rule bound elsewhere is re-pointed"
        );
        assert!(script.contains(") -InterfaceAlias (Literal $alias)\n"));
        assert!(!script.contains("-LocalPort"));
        assert_eq!(script.matches("Remove-NetFirewallRule").count(), 2);
        // The elevated script confirms a rule's ports, addresses and interfaces before it
        // removes anything, whatever the read before it saw.
        assert_eq!(
            script
                .matches("Where-Object { $_.Name -ceq $id -and $_.Action -eq 'Block' -and $_.Enabled -eq 'True' -and $_.Profile -eq 'Private' }\n\
                          if ($rule -and (Unconditioned $rule)) { $null = Remove-NetFirewallRule -InputObject $rule }")
                .count(),
            2
        );
        for filter in ["Port", "Address", "Interface", "InterfaceType"] {
            assert!(
                script.contains(&format!("$rule | Get-NetFirewall{filter}Filter\n")),
                "{filter}"
            );
        }
        assert!(!script.contains("Enable-NetFirewallRule"));
        assert!(!script.contains("Get-NetIPAddress"));
        for name in ["Get", "Set", "Enable", "Remove"] {
            for line in script
                .lines()
                .filter(|line| line.contains(&format!("{name}-NetFirewallRule -Name")))
            {
                assert!(
                    line.contains(&format!("{name}-NetFirewallRule -Name (Literal ")),
                    "{line}"
                );
            }
        }

        let off = read(PROFILE_PRIVATE, &[], RDX_OFF, RDX_ABSENT).plan(Mode::Explicit);
        let script = script_for(&off, r"C:\RDX\rdx-host.exe");
        assert_eq!(
            script
                .matches("Enable-NetFirewallRule -Name (Literal")
                .count(),
            2
        );
        assert!(
            !script.contains("New-NetFirewallRule") && !script.contains("Remove-NetFirewallRule")
        );
    }

    #[test]
    fn the_script_loads_only_system_modules() {
        let plan = prompt_blocked(PROFILE_PUBLIC, &[]).plan(Mode::Explicit);
        let script = script_for(&plan, r"C:\RDX\rdx-host.exe");
        let lines: Vec<&str> = script.lines().collect();
        assert_eq!(
            lines[..5],
            [
                "$ErrorActionPreference = 'Stop'",
                "$ProgressPreference = 'SilentlyContinue'",
                "$PSModuleAutoLoadingPreference = 'None'",
                "$env:PSModulePath = [IO.Path]::Combine($PSHOME, 'Modules')",
                r"Import-Module ([IO.Path]::Combine($PSHOME, 'Modules\NetSecurity\NetSecurity.psd1'))",
            ]
        );
        assert_eq!(script.matches("Import-Module").count(), 1);
        for cmdlet in [
            "Select-Object",
            "Out-Null",
            "Write-Output",
            "Write-Host",
            "Measure-Object",
            "Sort-Object",
            "ForEach-Object",
            "Get-Content",
            "Set-Content",
            "Test-Path",
            "Get-Item",
            "Get-ChildItem",
            "Get-NetIPAddress",
            "Get-NetAdapter",
        ] {
            assert!(!script.contains(cmdlet), "{cmdlet}");
        }
    }

    #[test]
    fn both_channels_get_tcp_and_udp_rules() {
        assert!(direct_media_channel("development"));
        assert!(direct_media_channel("release"));
        let plan = read(PROFILE_PRIVATE, &[], RDX_ABSENT, RDX_ABSENT).plan(Mode::Automatic);
        let script = script_for(&plan, r"C:\RDX\rdx-host.exe");
        assert!(script.contains("-Protocol TCP -Profile Private"));
        assert!(script.contains("-Protocol UDP -Profile Private"));
    }

    fn domain(protocol: Protocol) -> Shape {
        Shape {
            protocol,
            slot: Slot::Domain,
        }
    }

    fn with_lan_profiles(mut read: PortFacts, lan_profiles: u32) -> PortFacts {
        read.tcp.lan_profiles = lan_profiles;
        read.udp.lan_profiles = lan_profiles;
        read
    }

    #[test]
    fn public_lan_profile_fails_closed_even_when_private_rule_exists() {
        let public = with_lan_profiles(
            read(
                0,
                &[rule(true, PROFILE_PRIVATE, false, false)],
                RDX_ON,
                RDX_ABSENT,
            ),
            PROFILE_PUBLIC,
        );
        assert!(public.is_public_network());
        assert_eq!(public.tcp.evaluate().lan, Coverage::Missing);
        assert_eq!(
            public.state(Protocol::Tcp, Network::Lan),
            State::PublicNetwork
        );
        assert_eq!(
            public.state(Protocol::Udp, Network::Lan),
            State::PublicNetwork
        );
        assert!(public.plan(Mode::Automatic).is_empty());
        assert!(public.plan(Mode::Explicit).is_empty());
    }

    #[test]
    fn public_lan_profile_never_plans_a_public_firewall_rule() {
        let public_without_rules =
            with_lan_profiles(read(0, &[], RDX_ABSENT, RDX_ABSENT), PROFILE_PUBLIC);
        assert!(public_without_rules.is_public_network());
        assert_eq!(
            public_without_rules.state(Protocol::Tcp, Network::Lan),
            State::PublicNetwork
        );
        let plan = public_without_rules.plan(Mode::Automatic);
        assert_eq!(
            plan.changes,
            adds(&[private(Protocol::Tcp), private(Protocol::Udp)])
        );
        let script = script_for(&plan, r"C:\RDX\rdx-host.exe");
        assert!(!script.contains("-Profile Public"));
        assert!(script.contains("-Profile Private"));
    }

    #[test]
    fn public_lan_profile_admits_when_public_firewall_is_disabled_or_explicitly_allowed() {
        let mut disabled = with_lan_profiles(read(0, &[], RDX_ABSENT, RDX_ABSENT), PROFILE_PUBLIC);
        disabled.tcp.enabled_profiles = PROFILE_PRIVATE | PROFILE_DOMAIN;
        disabled.udp.enabled_profiles = PROFILE_PRIVATE | PROFILE_DOMAIN;
        assert!(!disabled.is_public_network());
        assert_eq!(disabled.tcp.evaluate().lan, Coverage::NotEnforced);
        assert_eq!(disabled.state(Protocol::Tcp, Network::Lan), State::Admitted);
        assert!(disabled.plan(Mode::Automatic).is_empty());

        let allowed = with_lan_profiles(
            read(
                0,
                &[rule(true, PROFILE_PUBLIC, false, false)],
                RDX_ABSENT,
                RDX_ABSENT,
            ),
            PROFILE_PUBLIC,
        );
        assert!(!allowed.is_public_network());
        assert_eq!(allowed.tcp.evaluate().lan, Coverage::Allowed);
        assert_eq!(allowed.state(Protocol::Tcp, Network::Lan), State::Admitted);
        assert!(allowed.plan(Mode::Automatic).is_empty());
    }

    #[test]
    fn domain_lan_profile_evaluates_and_plans_domain_rules() {
        let missing = with_lan_profiles(read(0, &[], RDX_ABSENT, RDX_ABSENT), PROFILE_DOMAIN);
        assert!(!missing.is_public_network());
        assert_eq!(missing.tcp.evaluate().lan, Coverage::Missing);
        assert_eq!(missing.state(Protocol::Tcp, Network::Lan), State::NoRule);
        let plan = missing.plan(Mode::Automatic);
        assert_eq!(
            plan.changes,
            adds(&[domain(Protocol::Tcp), domain(Protocol::Udp)])
        );
        let script = script_for(&plan, r"C:\RDX\rdx-host.exe");
        assert!(script.contains("-Protocol TCP -Profile Domain"));
        assert!(script.contains("-Protocol UDP -Profile Domain"));
        assert!(!script.contains("-Profile Private"));
        assert!(!script.contains("-Profile Public"));

        let mut off = with_lan_profiles(read(0, &[], RDX_ABSENT, RDX_ABSENT), PROFILE_DOMAIN);
        off.tcp.rdx_domain = RDX_OFF;
        off.udp.rdx_domain = RDX_OFF;
        assert_eq!(off.state(Protocol::Tcp, Network::Lan), State::TurnedOff);
        assert!(off.plan(Mode::Automatic).is_empty());
        assert_eq!(
            off.plan(Mode::Explicit).changes,
            vec![
                Change::Enable(domain(Protocol::Tcp)),
                Change::Enable(domain(Protocol::Udp)),
            ]
        );

        let mut admitted = with_lan_profiles(
            read(
                0,
                &[rule(true, PROFILE_DOMAIN, false, false)],
                RDX_ABSENT,
                RDX_ABSENT,
            ),
            PROFILE_DOMAIN,
        );
        admitted.tcp.rdx_domain = RDX_ON;
        admitted.udp.rdx_domain = RDX_ON;
        assert_eq!(admitted.state(Protocol::Tcp, Network::Lan), State::Admitted);
        assert!(admitted.plan(Mode::Explicit).is_empty());
    }

    #[test]
    fn mixed_lan_profiles_combine_private_domain_and_public_safely() {
        let private_and_public = with_lan_profiles(
            read(
                0,
                &[rule(true, PROFILE_PRIVATE, false, false)],
                RDX_ON,
                RDX_ABSENT,
            ),
            PROFILE_PRIVATE | PROFILE_PUBLIC,
        );
        assert!(private_and_public.is_public_network());
        assert_eq!(private_and_public.tcp.evaluate().lan, Coverage::Missing);
        assert_eq!(
            private_and_public.state(Protocol::Tcp, Network::Lan),
            State::PublicNetwork
        );
        assert!(private_and_public.plan(Mode::Explicit).is_empty());

        let private_and_domain = with_lan_profiles(
            read(
                0,
                &[rule(true, PROFILE_PRIVATE, false, false)],
                RDX_ON,
                RDX_ABSENT,
            ),
            PROFILE_PRIVATE | PROFILE_DOMAIN,
        );
        assert!(!private_and_domain.is_public_network());
        assert_eq!(private_and_domain.tcp.evaluate().lan, Coverage::Missing);
        assert_eq!(
            private_and_domain.state(Protocol::Tcp, Network::Lan),
            State::NoRule
        );
        assert_eq!(
            private_and_domain.plan(Mode::Automatic).changes,
            adds(&[domain(Protocol::Tcp), domain(Protocol::Udp)])
        );

        let public_and_domain = with_lan_profiles(
            read(0, &[], RDX_ABSENT, RDX_ABSENT),
            PROFILE_PUBLIC | PROFILE_DOMAIN,
        );
        assert!(public_and_domain.is_public_network());
        assert_eq!(
            public_and_domain.state(Protocol::Tcp, Network::Lan),
            State::PublicNetwork
        );
        let plan = public_and_domain.plan(Mode::Automatic);
        assert_eq!(
            plan.changes,
            adds(&[
                private(Protocol::Tcp),
                domain(Protocol::Tcp),
                private(Protocol::Udp),
                domain(Protocol::Udp),
            ])
        );
        assert!(!script_for(&plan, r"C:\RDX\rdx-host.exe").contains("-Profile Public"));
    }

    #[test]
    fn only_public_network_blocking_requires_all_non_public_profiles_admitted() {
        let private_only = with_lan_profiles(
            read(
                0,
                &[rule(true, PROFILE_PRIVATE, false, false)],
                RDX_ON,
                RDX_ABSENT,
            ),
            PROFILE_PRIVATE,
        );
        assert!(!private_only.only_public_network_blocking());

        let public_only = with_lan_profiles(
            read(
                0,
                &[rule(true, PROFILE_PRIVATE, false, false)],
                RDX_ON,
                RDX_ABSENT,
            ),
            PROFILE_PUBLIC,
        );
        assert!(public_only.only_public_network_blocking());

        let public_with_tailscale_admitted = with_lan_profiles(
            read(
                PROFILE_PUBLIC,
                &[
                    rule(true, PROFILE_PRIVATE, false, false),
                    rule(true, ALL, true, true),
                ],
                RDX_ON,
                RDX_ON,
            ),
            PROFILE_PUBLIC,
        );
        assert!(public_with_tailscale_admitted.only_public_network_blocking());

        let mut public_with_private_shielded = public_only;
        public_with_private_shielded.tcp.shielded_profiles = PROFILE_PRIVATE;
        public_with_private_shielded.udp.shielded_profiles = PROFILE_PRIVATE;
        assert!(!public_with_private_shielded.only_public_network_blocking());

        let public_with_private_missing =
            with_lan_profiles(read(0, &[], RDX_ABSENT, RDX_ABSENT), PROFILE_PUBLIC);
        assert!(!public_with_private_missing.only_public_network_blocking());

        let public_with_tailscale_blocked = with_lan_profiles(
            read(
                PROFILE_PUBLIC,
                &[
                    rule(true, PROFILE_PRIVATE, false, false),
                    rule(true, ALL, true, true),
                    rule(false, ALL, true, true),
                ],
                RDX_ON,
                RDX_ON,
            ),
            PROFILE_PUBLIC,
        );
        assert!(!public_with_tailscale_blocked.only_public_network_blocking());

        let mut public_with_udp_tailscale_blocked = public_with_tailscale_admitted;
        let idx = public_with_udp_tailscale_blocked.udp.rule_count as usize;
        public_with_udp_tailscale_blocked.udp.rules[idx] = rule(false, ALL, true, true);
        public_with_udp_tailscale_blocked.udp.rule_count += 1;
        assert!(!public_with_udp_tailscale_blocked.only_public_network_blocking());

        let public_and_domain_blocked = with_lan_profiles(
            read(
                0,
                &[
                    rule(true, PROFILE_PRIVATE, false, false),
                    rule(false, PROFILE_DOMAIN, false, false),
                ],
                RDX_ON,
                RDX_ABSENT,
            ),
            PROFILE_PUBLIC | PROFILE_DOMAIN,
        );
        assert!(!public_and_domain_blocked.only_public_network_blocking());

        let mut public_and_domain_admitted = with_lan_profiles(
            read(
                0,
                &[
                    rule(true, PROFILE_PRIVATE, false, false),
                    rule(true, PROFILE_DOMAIN, false, false),
                ],
                RDX_ON,
                RDX_ABSENT,
            ),
            PROFILE_PUBLIC | PROFILE_DOMAIN,
        );
        public_and_domain_admitted.tcp.rdx_domain = RDX_ON;
        public_and_domain_admitted.udp.rdx_domain = RDX_ON;
        assert!(public_and_domain_admitted.only_public_network_blocking());
    }

    #[test]
    fn asymmetric_public_profile_plans_private_rules_for_both_protocols() {
        for (lan_profiles, domain_admitted) in [
            (PROFILE_PUBLIC, false),
            (PROFILE_DOMAIN | PROFILE_PUBLIC, true),
        ] {
            for tcp_allowed_on_public in [true, false] {
                let mut before =
                    with_lan_profiles(read(0, &[], RDX_ABSENT, RDX_ABSENT), lan_profiles);
                if domain_admitted {
                    for facts in [&mut before.tcp, &mut before.udp] {
                        let idx = facts.rule_count as usize;
                        facts.rules[idx] = rule(true, PROFILE_DOMAIN, false, false);
                        facts.rule_count += 1;
                        facts.rdx_domain = RDX_ON;
                    }
                }
                let allowed_facts = if tcp_allowed_on_public {
                    &mut before.tcp
                } else {
                    &mut before.udp
                };
                let idx = allowed_facts.rule_count as usize;
                allowed_facts.rules[idx] = rule(true, PROFILE_PUBLIC, false, false);
                allowed_facts.rule_count += 1;

                assert!(before.is_public_network());
                assert!(!before.only_public_network_blocking());
                if tcp_allowed_on_public {
                    assert_eq!(before.state(Protocol::Tcp, Network::Lan), State::Admitted);
                    assert_eq!(
                        before.state(Protocol::Udp, Network::Lan),
                        State::PublicNetwork
                    );
                } else {
                    assert_eq!(
                        before.state(Protocol::Tcp, Network::Lan),
                        State::PublicNetwork
                    );
                    assert_eq!(before.state(Protocol::Udp, Network::Lan), State::Admitted);
                }

                let plan = before.plan(Mode::Explicit);
                assert_eq!(
                    plan.changes,
                    adds(&[private(Protocol::Tcp), private(Protocol::Udp)])
                );
                assert!(plan.lan && !plan.tailscale && plan.removals.is_empty());
                assert!(!script_for(&plan, r"C:\RDX\rdx-host.exe").contains("-Profile Public"));

                let mut after = before;
                for facts in [&mut after.tcp, &mut after.udp] {
                    let idx = facts.rule_count as usize;
                    facts.rules[idx] = rule(true, PROFILE_PRIVATE, false, false);
                    facts.rule_count += 1;
                    facts.rdx_private = RDX_ON;
                }
                assert!(after.only_public_network_blocking());
                assert!(after.plan(Mode::Explicit).is_empty());
            }
        }
    }

    #[test]
    fn domain_prompt_blocks_stay_blocked_and_leave_removals_empty() {
        let domain_only = with_lan_profiles(
            read(0, &[prompt(false, PROFILE_DOMAIN)], RDX_ABSENT, RDX_ABSENT),
            PROFILE_DOMAIN,
        );
        assert_eq!(
            domain_only.state(Protocol::Tcp, Network::Lan),
            State::Blocked
        );
        assert_eq!(
            domain_only.state(Protocol::Udp, Network::Lan),
            State::Blocked
        );
        assert!(domain_only.plan(Mode::Automatic).is_empty());
        assert!(domain_only.plan(Mode::Explicit).is_empty());

        let combined_rule = with_lan_profiles(
            read(
                0,
                &[prompt(false, PROFILE_PRIVATE | PROFILE_DOMAIN)],
                RDX_ABSENT,
                RDX_ABSENT,
            ),
            PROFILE_PRIVATE | PROFILE_DOMAIN,
        );
        assert_eq!(
            combined_rule.state(Protocol::Tcp, Network::Lan),
            State::Blocked
        );
        assert!(combined_rule.plan(Mode::Automatic).is_empty());
        assert!(combined_rule.plan(Mode::Explicit).is_empty());

        let mut mixed_separate = with_lan_profiles(
            read(
                0,
                &[
                    prompt(false, PROFILE_PRIVATE),
                    prompt(false, PROFILE_DOMAIN),
                ],
                RDX_ABSENT,
                RDX_ABSENT,
            ),
            PROFILE_PRIVATE | PROFILE_DOMAIN,
        );
        list_prompt_blocks(&mut mixed_separate, &[TCP_PROMPT, UDP_PROMPT]);
        assert_eq!(
            mixed_separate.state(Protocol::Tcp, Network::Lan),
            State::Blocked
        );
        let plan = mixed_separate.plan(Mode::Automatic);
        assert_eq!(
            plan.changes,
            adds(&[private(Protocol::Tcp), private(Protocol::Udp)])
        );
        assert_eq!(
            plan.removals,
            vec![TCP_PROMPT.to_owned(), UDP_PROMPT.to_owned()]
        );
        let script = script_for(&plan, r"C:\RDX\rdx-host.exe");
        assert!(script.contains("-Profile Private"));
        assert!(!script.contains("-Profile Domain"));
        assert!(script.contains("$_.Profile -eq 'Private'"));
    }

    #[test]
    fn extended_length_host_paths_are_named_by_their_plain_form() {
        for (extended, plain) in EXTENDED_LENGTH_FORMS {
            assert_eq!(program(extended).as_str(), *plain);
            assert_eq!(program(plain).as_str(), *plain);
        }
    }

    #[test]
    fn installed_host_paths_keep_spaces_dots_and_other_letters() {
        for profile in ["Example User", "first.last", "Zoë Ångström"] {
            let plain = format!(
                r"C:\Users\{profile}\AppData\Local\RDX\development\components\rdx-host-development-win32-x64\rdx-host.exe"
            );
            assert_eq!(program(&format!(r"\\?\{plain}")).as_str(), plain);
        }
    }

    #[test]
    fn paths_that_only_the_extended_form_can_name_are_refused() {
        for path in [
            r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\RDX\rdx-host.exe",
            r"\\?\GLOBALROOT\Device\HarddiskVolume3\RDX\rdx-host.exe",
            r"\\.\C:\RDX\rdx-host.exe",
            r"C:rdx-host.exe",
            r"RDX\rdx-host.exe",
            r"\\?\C:\RDX\..\rdx-host.exe",
            r"\\?\C:\RDX\.\rdx-host.exe",
            r"\\?\C:\RDX \rdx-host.exe",
            r"\\?\C:\RDX.\rdx-host.exe",
            r"\\?\C:\RDX\\rdx-host.exe",
            r"\\?\C:\RDX/x\rdx-host.exe",
            r"\\?\C:\RDX\rdx?host.exe",
            r"\\?\C:\RDX\",
            r"\\?\C:\",
            r"\\?\UNC\server\rdx-host.exe",
            "",
        ] {
            assert_eq!(
                RuleProgram::new(path),
                Err(RuleProgramError::NotPlain),
                "{path}"
            );
        }
    }

    #[test]
    fn a_plain_path_longer_than_max_path_is_refused_with_its_length() {
        let name = |units: usize| format!(r"C:\{}", "a".repeat(units - 3));
        assert_eq!(program(&format!(r"\\?\{}", name(259))).as_str(), name(259));
        assert_eq!(
            RuleProgram::new(&format!(r"\\?\{}", name(260))),
            Err(RuleProgramError::TooLong(260))
        );
        // MAX_PATH counts UTF-16 code units, so a character outside the BMP counts twice.
        assert!(RuleProgram::new(&format!(r"C:\{}", "𝄞".repeat(128))).is_ok());
        assert_eq!(
            RuleProgram::new(&format!(r"C:\{}", "𝄞".repeat(129))),
            Err(RuleProgramError::TooLong(261))
        );
        assert!(RuleProgramError::TooLong(260).to_string().contains("259"));
    }

    #[test]
    fn the_script_carries_a_path_with_curly_quotes_without_quoting_it() {
        // PowerShell ends a single-quoted string at U+2018..U+201B as well as at '.
        let plan = read(PROFILE_PRIVATE, &[], RDX_ABSENT, RDX_ABSENT).plan(Mode::Automatic);
        let script = script_for(&plan, "C:\\Users\\O\u{2019}Neil\\rdx-host.exe");
        assert!(script.is_ascii());
        assert!(script.contains("(Text 'QzpcVXNlcnNcT+KAmU5laWxccmR4LWhvc3QuZXhl')"));
    }

    #[test]
    fn encoded_command_is_utf16le_base64() {
        assert_eq!(encode_command(""), "");
        assert_eq!(encode_command("a"), "YQA=");
        assert_eq!(encode_command("ab"), "YQBiAA==");
        assert_eq!(encode_command("abc"), "YQBiAGMA");
        assert!(encode_command("Get-Date; 'x'")
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"+/=".contains(&byte)));
    }
}
