mod live;
#[cfg(target_os = "linux")]
mod proc_net;

use serde::Serialize;
use std::collections::BTreeSet;
use std::net::IpAddr;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

pub const SCHEMA: u32 = 1;

pub fn observe() -> Snapshot {
    Snapshot::from_raw(live::read())
}

pub fn inventory(snapshot: &Snapshot) -> Inventory {
    inventory_from(snapshot.raw.clone())
}

pub struct Snapshot {
    raw: RawComputer,
}

impl Snapshot {
    fn from_raw(raw: RawComputer) -> Self {
        Self { raw }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Inventory {
    pub schema: u32,
    pub processes: Section<Vec<HostProcess>>,
    pub registrations: Registrations,
    pub holders: Section<Vec<PortHolder>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", content = "value", rename_all = "snake_case")]
pub enum Section<T> {
    Read(T),
    Unread,
    Incomplete(T),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", content = "value", rename_all = "snake_case")]
pub enum OsSection<T> {
    Read(T),
    Unread,
    NotThisOs,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Registrations {
    pub windows: OsSection<WindowsRegistrations>,
    pub macos: OsSection<MacRegistrations>,
    pub linux: OsSection<LinuxRegistrations>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WindowsRegistrations {
    pub development: WindowsRegistration,
    pub release: WindowsRegistration,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WindowsRegistration {
    pub task: TaskState,
    pub receipt: Receipt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskPrivileges {
    Highest,
    Limited,
    Unreadable,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Absent,
    Unreadable,
    Registered { privileges: TaskPrivileges },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Receipt {
    Absent,
    Unreadable,
    Stopped,
    Started { pid: RecordedPid },
    Stale { pid: RecordedPid },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MacRegistrations {
    pub development: MacRegistration,
    pub release: MacRegistration,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MacRegistration {
    pub service: MacService,
    pub job: MacJob,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MacService {
    Enabled,
    NotRegistered,
    RequiresApproval,
    NotFound,
    Unreadable,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MacJob {
    None,
    Unreadable,
    Exited,
    Running { pid: RecordedPid },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LinuxRegistrations {
    pub development_sign_in: LinuxUnit,
    pub development_background: LinuxUnit,
    pub release_sign_in: LinuxUnit,
    pub release_background: LinuxUnit,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LinuxUnit {
    NotInstalled,
    Unreadable,
    Inactive,
    Exited,
    Running { main_pid: RecordedPid },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HostProcess {
    pub pid: LivePid,
    pub image: PathBuf,
    pub channel: HostChannel,
    pub seat: Seat,
    pub elevation: Elevation,
    pub account: Account,
    pub control: Control,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct LivePid(NonZeroU32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct RecordedPid(NonZeroU32);

impl LivePid {
    fn from_raw(pid: u32) -> Option<Self> {
        NonZeroU32::new(pid).map(Self)
    }

    pub fn get(self) -> u32 {
        self.0.get()
    }
}

impl RecordedPid {
    fn from_raw(pid: u32) -> Option<Self> {
        NonZeroU32::new(pid).map(Self)
    }

    pub fn get(self) -> u32 {
        self.0.get()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HostChannel {
    Development,
    Release,
    Unmarked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Seat {
    /// This logon can see that the host is attached to a terminal. On Windows that is the same
    /// session and account, with no detach mutex, and a receipt that does not name this pid.
    Terminal,
    /// The host holds its detach mark, or it is the main pid of a Linux background unit.
    Detached,
    /// The registered startup task launched this host. On Windows the sign-in receipt names
    /// this pid, which is the `rdx-startup` host.
    Daemon,
    /// No single mark applies, or this Windows logon cannot judge the host.
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Elevation {
    Elevated,
    Ordinary,
    Unread,
    NotApplicable,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Account {
    Unix { uid: u32 },
    Windows { sid: String },
    Unread,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Control {
    Responds,
    NotResponding,
    NoEndpoint,
    Unchecked,
}

/// A bound address. `--redact` replaces one that is not loopback or unspecified.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HolderAddress {
    Ip(IpAddr),
    Redacted,
}

impl Serialize for HolderAddress {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            HolderAddress::Ip(address) => address.serialize(serializer),
            HolderAddress::Redacted => serializer.serialize_str(rdx_words::host::LIST_REDACTED),
        }
    }
}

impl std::fmt::Display for HolderAddress {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HolderAddress::Ip(address) => write!(formatter, "{address}"),
            HolderAddress::Redacted => formatter.write_str(rdx_words::host::LIST_REDACTED),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PortHolder {
    pub protocol: Protocol,
    pub address: HolderAddress,
    pub pid: Option<LivePid>,
    pub image: Option<PathBuf>,
    pub account: Account,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    Tcp,
    Udp,
}

fn inventory_from(raw: RawComputer) -> Inventory {
    Inventory {
        schema: SCHEMA,
        processes: host_processes(&raw),
        registrations: Registrations {
            windows: windows_registrations(&raw),
            macos: mac_registrations(&raw),
            linux: linux_registrations(&raw),
        },
        holders: port_holders(&raw),
    }
}

fn host_processes(raw: &RawComputer) -> Section<Vec<HostProcess>> {
    let (rows, incomplete) = match &raw.processes {
        RawSection::Read(rows) => (rows, false),
        RawSection::Incomplete(rows) => (rows, true),
        RawSection::Unread => return Section::Unread,
    };
    let mut found = Vec::new();
    let mut seen = BTreeSet::new();
    for row in rows {
        let Some(pid) = LivePid::from_raw(row.pid) else {
            continue;
        };
        if !is_host_image(&row.image) || !seen.insert(pid) {
            continue;
        }
        let (channel, control) = identity(row, &raw.controls);
        found.push(HostProcess {
            pid,
            image: row.image.clone(),
            channel,
            seat: seat(row, raw, channel),
            elevation: row.elevation,
            account: row.account.clone(),
            control,
        });
    }
    found.sort_by_key(|row| row.pid);
    if incomplete {
        Section::Incomplete(found)
    } else {
        Section::Read(found)
    }
}

fn windows_registrations(raw: &RawComputer) -> OsSection<WindowsRegistrations> {
    match &raw.windows {
        RawOs::NotThisOs => OsSection::NotThisOs,
        RawOs::Unread => OsSection::Unread,
        RawOs::Read(windows) => OsSection::Read(WindowsRegistrations {
            development: windows_registration(&windows.development, &raw.processes),
            release: windows_registration(&windows.release, &raw.processes),
        }),
    }
}

fn windows_registration(
    channel: &RawWindowsChannel,
    processes: &RawSection<Vec<RawProcess>>,
) -> WindowsRegistration {
    WindowsRegistration {
        task: match channel.task {
            RawTask::Absent => TaskState::Absent,
            RawTask::Unreadable => TaskState::Unreadable,
            RawTask::Registered { privileges } => TaskState::Registered { privileges },
        },
        receipt: receipt(&channel.receipt, processes),
    }
}

fn receipt(receipt: &RawReceipt, processes: &RawSection<Vec<RawProcess>>) -> Receipt {
    match receipt {
        RawReceipt::Absent => Receipt::Absent,
        RawReceipt::Unreadable => Receipt::Unreadable,
        RawReceipt::Stopped => Receipt::Stopped,
        RawReceipt::Started { pid } => match RecordedPid::from_raw(*pid) {
            None => Receipt::Unreadable,
            Some(recorded) => match seen_pid(processes, *pid) {
                None => Receipt::Unreadable,
                Some(true) => Receipt::Started { pid: recorded },
                Some(false) => Receipt::Stale { pid: recorded },
            },
        },
    }
}

fn mac_registrations(raw: &RawComputer) -> OsSection<MacRegistrations> {
    match &raw.macos {
        RawOs::NotThisOs => OsSection::NotThisOs,
        RawOs::Unread => OsSection::Unread,
        RawOs::Read(mac) => OsSection::Read(MacRegistrations {
            development: mac_registration(&mac.development),
            release: mac_registration(&mac.release),
        }),
    }
}

fn mac_registration(channel: &RawMacChannel) -> MacRegistration {
    MacRegistration {
        service: channel.service,
        job: mac_job(&channel.job),
    }
}

fn mac_job(job: &RawJob) -> MacJob {
    match job {
        RawJob::None => MacJob::None,
        RawJob::Unreadable => MacJob::Unreadable,
        RawJob::Exited => MacJob::Exited,
        RawJob::Running { pid } => match RecordedPid::from_raw(*pid) {
            Some(pid) => MacJob::Running { pid },
            None => MacJob::Unreadable,
        },
    }
}

fn linux_registrations(raw: &RawComputer) -> OsSection<LinuxRegistrations> {
    match &raw.linux {
        RawOs::NotThisOs => OsSection::NotThisOs,
        RawOs::Unread => OsSection::Unread,
        RawOs::Read(linux) => OsSection::Read(LinuxRegistrations {
            development_sign_in: linux_unit(&linux.development_sign_in),
            development_background: linux_unit(&linux.development_background),
            release_sign_in: linux_unit(&linux.release_sign_in),
            release_background: linux_unit(&linux.release_background),
        }),
    }
}

fn linux_unit(unit: &RawUnit) -> LinuxUnit {
    match unit {
        RawUnit::NotInstalled => LinuxUnit::NotInstalled,
        RawUnit::Unreadable => LinuxUnit::Unreadable,
        RawUnit::Inactive => LinuxUnit::Inactive,
        RawUnit::Exited => LinuxUnit::Exited,
        RawUnit::Running { main_pid } => match RecordedPid::from_raw(*main_pid) {
            Some(main_pid) => LinuxUnit::Running { main_pid },
            None => LinuxUnit::Unreadable,
        },
    }
}

fn seen_pid(processes: &RawSection<Vec<RawProcess>>, pid: u32) -> Option<bool> {
    match processes {
        RawSection::Unread => None,
        RawSection::Read(rows) | RawSection::Incomplete(rows) => {
            Some(rows.iter().any(|row| row.pid == pid))
        }
    }
}

fn port_holders(raw: &RawComputer) -> Section<Vec<PortHolder>> {
    let (rows, incomplete) = match &raw.holders {
        RawSection::Unread => return Section::Unread,
        RawSection::Read(rows) => (rows, false),
        RawSection::Incomplete(rows) => (rows, true),
    };
    let mut found = Vec::new();
    let mut seen = BTreeSet::new();
    for row in rows {
        if row.port != rdx_control::PUBLIC_PORT || !keeps_holder(row) {
            continue;
        }
        let pid = LivePid::from_raw(row.pid);
        if !seen.insert((row.protocol, row.address, pid)) {
            continue;
        }
        found.push(PortHolder {
            protocol: row.protocol,
            address: HolderAddress::Ip(row.address),
            pid,
            image: row.image.clone(),
            account: row.account.clone(),
        });
    }
    found.sort_by_key(|row| (row.protocol, row.address, row.pid));
    if incomplete {
        Section::Incomplete(found)
    } else {
        Section::Read(found)
    }
}

fn keeps_holder(row: &RawHolder) -> bool {
    match row.protocol {
        Protocol::Tcp => row.tcp_listen,
        Protocol::Udp => row.udp_bind,
    }
}

fn seat(row: &RawProcess, raw: &RawComputer, channel: HostChannel) -> Seat {
    let mut chosen = None;
    let mut count = 0u8;
    let mut mark = |seat| {
        count += 1;
        chosen = Some(seat);
    };
    if row.terminal || windows_terminal(row, raw, channel) {
        mark(Seat::Terminal);
    }
    if row.detach_mutex || linux_unit_owns(raw, row.pid, true) {
        mark(Seat::Detached);
    }
    if windows_daemon(row, raw, channel)
        || linux_unit_owns(raw, row.pid, false)
        || mac_job_owns(raw, row.pid)
    {
        mark(Seat::Daemon);
    }
    if count == 1 {
        chosen.unwrap_or(Seat::Unknown)
    } else {
        Seat::Unknown
    }
}

fn windows_channel(windows: &RawWindows, channel: HostChannel) -> Option<&RawWindowsChannel> {
    match channel {
        HostChannel::Development => Some(&windows.development),
        HostChannel::Release => Some(&windows.release),
        HostChannel::Unmarked => None,
    }
}

fn windows_terminal(row: &RawProcess, raw: &RawComputer, channel: HostChannel) -> bool {
    if !row.logon_matches || row.detach_mutex {
        return false;
    }
    let RawOs::Read(windows) = &raw.windows else {
        return false;
    };
    let Some(channel) = windows_channel(windows, channel) else {
        return false;
    };
    match channel.receipt {
        RawReceipt::Absent | RawReceipt::Stopped => true,
        RawReceipt::Started { pid } => pid != 0 && pid != row.pid,
        RawReceipt::Unreadable => false,
    }
}

fn windows_daemon(row: &RawProcess, raw: &RawComputer, channel: HostChannel) -> bool {
    let RawOs::Read(windows) = &raw.windows else {
        return false;
    };
    let Some(channel) = windows_channel(windows, channel) else {
        return false;
    };
    matches!(channel.receipt, RawReceipt::Started { pid } if pid == row.pid && pid != 0)
}

fn linux_unit_owns(raw: &RawComputer, pid: u32, background: bool) -> bool {
    let RawOs::Read(linux) = &raw.linux else {
        return false;
    };
    let units: [&RawUnit; 2] = if background {
        [&linux.development_background, &linux.release_background]
    } else {
        [&linux.development_sign_in, &linux.release_sign_in]
    };
    units
        .into_iter()
        .any(|unit| matches!(unit, RawUnit::Running { main_pid } if *main_pid == pid && pid != 0))
}

fn mac_job_owns(raw: &RawComputer, pid: u32) -> bool {
    let RawOs::Read(mac) = &raw.macos else {
        return false;
    };
    [&mac.development.job, &mac.release.job]
        .into_iter()
        .any(|job| matches!(job, RawJob::Running { pid: job_pid } if *job_pid == pid && pid != 0))
}

fn identity(row: &RawProcess, controls: &[RawControl]) -> (HostChannel, Control) {
    let answered: Vec<_> = controls
        .iter()
        .filter(|probe| matches!(probe.probe, Probe::Asked(Some(pid)) if pid == row.pid))
        .collect();
    if let Some(first) = answered.first() {
        if answered.iter().all(|probe| probe.channel == first.channel) {
            return (first.channel, Control::Responds);
        }
        return (HostChannel::Unmarked, Control::Responds);
    }
    let channel = channel_of(&row.image);
    if !row.own_account {
        return (channel, Control::Unchecked);
    }
    (channel, control_of(channel, row.pid, controls))
}

fn control_of(channel: HostChannel, pid: u32, controls: &[RawControl]) -> Control {
    let probes: Vec<_> = controls
        .iter()
        .filter(|probe| channel == HostChannel::Unmarked || probe.channel == channel)
        .collect();
    if probes
        .iter()
        .any(|probe| matches!(probe.probe, Probe::Asked(Some(answered)) if answered == pid))
    {
        return Control::Responds;
    }
    if probes
        .iter()
        .any(|probe| matches!(probe.probe, Probe::Asked(_)))
    {
        return Control::NotResponding;
    }
    if probes
        .iter()
        .any(|probe| matches!(probe.probe, Probe::Unchecked))
    {
        return Control::Unchecked;
    }
    Control::NoEndpoint
}

fn is_host_image(path: &Path) -> bool {
    match file_name(path) {
        Some(name) => {
            name.eq_ignore_ascii_case("rdx-host") || name.eq_ignore_ascii_case("rdx-host.exe")
        }
        None => false,
    }
}

fn channel_of(path: &Path) -> HostChannel {
    let mut development = false;
    let mut release = false;
    for segment in segments(path) {
        if segment.eq_ignore_ascii_case("development")
            || segment.eq_ignore_ascii_case("RDX Host Development.app")
        {
            development = true;
        } else if segment.eq_ignore_ascii_case("release")
            || segment.eq_ignore_ascii_case("RDX Host.app")
        {
            release = true;
        }
    }
    match (development, release) {
        (true, false) => HostChannel::Development,
        (false, true) => HostChannel::Release,
        _ => HostChannel::Unmarked,
    }
}

fn file_name(path: &Path) -> Option<String> {
    segments(path).into_iter().next_back()
}

/// Windows image paths use `\`. This fold runs in Linux tests, where [`Path`] does not
/// treat that byte as a separator.
fn segments(path: &Path) -> Vec<String> {
    path.to_string_lossy()
        .split(['/', '\\'])
        .filter(|segment| !segment.is_empty())
        .map(str::to_owned)
        .collect()
}

#[derive(Clone, Debug)]
struct RawComputer {
    processes: RawSection<Vec<RawProcess>>,
    holders: RawSection<Vec<RawHolder>>,
    controls: Vec<RawControl>,
    windows: RawOs<RawWindows>,
    macos: RawOs<RawMac>,
    linux: RawOs<RawLinux>,
}

#[derive(Clone, Debug)]
enum RawSection<T> {
    Read(T),
    Unread,
    Incomplete(T),
}

#[derive(Clone, Debug)]
enum RawOs<T> {
    Read(T),
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos", test)),
        allow(dead_code)
    )]
    Unread,
    NotThisOs,
}

#[derive(Clone, Debug)]
struct RawProcess {
    pid: u32,
    image: PathBuf,
    terminal: bool,
    detach_mutex: bool,
    logon_matches: bool,
    elevation: Elevation,
    account: Account,
    own_account: bool,
}

#[derive(Clone, Debug)]
struct RawHolder {
    protocol: Protocol,
    address: IpAddr,
    port: u16,
    pid: u32,
    image: Option<PathBuf>,
    account: Account,
    tcp_listen: bool,
    udp_bind: bool,
}

#[derive(Clone, Debug)]
struct RawControl {
    channel: HostChannel,
    probe: Probe,
}

#[derive(Clone, Copy, Debug)]
enum Probe {
    Absent,
    Unchecked,
    Asked(Option<u32>),
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
#[derive(Clone, Debug)]
struct RawWindows {
    development: RawWindowsChannel,
    release: RawWindowsChannel,
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
#[derive(Clone, Debug)]
struct RawWindowsChannel {
    task: RawTask,
    receipt: RawReceipt,
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
#[derive(Clone, Debug)]
enum RawTask {
    Absent,
    Unreadable,
    Registered { privileges: TaskPrivileges },
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
#[derive(Clone, Debug)]
enum RawReceipt {
    Absent,
    Unreadable,
    Stopped,
    Started { pid: u32 },
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
#[derive(Clone, Debug)]
struct RawMac {
    development: RawMacChannel,
    release: RawMacChannel,
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
#[derive(Clone, Debug)]
struct RawMacChannel {
    service: MacService,
    job: RawJob,
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
#[derive(Clone, Debug)]
enum RawJob {
    None,
    Unreadable,
    Exited,
    Running { pid: u32 },
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
#[derive(Clone, Debug)]
struct RawLinux {
    development_sign_in: RawUnit,
    development_background: RawUnit,
    release_sign_in: RawUnit,
    release_background: RawUnit,
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
#[derive(Clone, Debug)]
enum RawUnit {
    NotInstalled,
    Unreadable,
    Inactive,
    Exited,
    Running { main_pid: u32 },
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn computer() -> RawComputer {
        RawComputer {
            processes: RawSection::Read(Vec::new()),
            holders: RawSection::Read(Vec::new()),
            controls: Vec::new(),
            windows: RawOs::NotThisOs,
            macos: RawOs::NotThisOs,
            linux: RawOs::NotThisOs,
        }
    }

    fn host(pid: u32, image: &str) -> RawProcess {
        RawProcess {
            pid,
            image: PathBuf::from(image),
            terminal: false,
            detach_mutex: false,
            logon_matches: true,
            elevation: Elevation::NotApplicable,
            account: Account::Unix { uid: 1000 },
            own_account: true,
        }
    }

    fn windows_started(pid: u32) -> RawOs<RawWindows> {
        RawOs::Read(RawWindows {
            development: RawWindowsChannel {
                task: RawTask::Registered {
                    privileges: TaskPrivileges::Limited,
                },
                receipt: RawReceipt::Started { pid },
            },
            release: RawWindowsChannel {
                task: RawTask::Absent,
                receipt: RawReceipt::Absent,
            },
        })
    }

    fn development_receipt(found: &Inventory) -> &Receipt {
        match &found.registrations.windows {
            OsSection::Read(windows) => &windows.development.receipt,
            other => panic!("windows section {other:?}"),
        }
    }

    fn processes_of(found: &Inventory) -> &[HostProcess] {
        match &found.processes {
            Section::Read(rows) | Section::Incomplete(rows) => rows,
            Section::Unread => panic!("processes unread"),
        }
    }

    #[test]
    fn started_receipt_for_a_dead_pid_is_stale_and_not_a_process() {
        let mut raw = computer();
        raw.windows = windows_started(4001);
        let found = inventory_from(raw);
        assert_eq!(found.schema, SCHEMA);
        assert!(matches!(
            development_receipt(&found),
            Receipt::Stale { pid } if pid.get() == 4001
        ));
        assert!(processes_of(&found).iter().all(|row| row.pid.get() != 4001));
    }

    #[test]
    fn started_receipt_for_a_live_host_is_started_and_listed() {
        let mut raw = computer();
        raw.windows = windows_started(4001);
        raw.processes = RawSection::Read(vec![host(4001, r"C:\RDX\development\rdx-host.exe")]);
        let found = inventory_from(raw);
        assert!(matches!(
            development_receipt(&found),
            Receipt::Started { pid } if pid.get() == 4001
        ));
        let rows = processes_of(&found);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].pid.get(), 4001);
        assert_eq!(rows[0].channel, HostChannel::Development);
    }

    #[test]
    fn receipt_pid_zero_is_unreadable() {
        let mut raw = computer();
        raw.windows = windows_started(0);
        raw.processes = RawSection::Read(vec![host(4104, r"C:\RDX\development\rdx-host.exe")]);
        let found = inventory_from(raw);
        assert!(matches!(development_receipt(&found), Receipt::Unreadable));
        let rows = processes_of(&found);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].seat, Seat::Unknown);
    }

    #[test]
    fn unread_process_walk_makes_a_started_receipt_unreadable() {
        let mut raw = computer();
        raw.windows = windows_started(4001);
        raw.processes = RawSection::Unread;
        let found = inventory_from(raw);
        assert!(matches!(found.processes, Section::Unread));
        assert!(matches!(development_receipt(&found), Receipt::Unreadable));
        assert!(!matches!(
            development_receipt(&found),
            Receipt::Stale { .. }
        ));
    }

    #[test]
    fn listen_rows_on_two_addresses_and_a_udp_bind_stay_and_other_tcp_states_do_not() {
        let port = rdx_control::PUBLIC_PORT;
        let listen = |address: [u8; 4], pid: u32| RawHolder {
            protocol: Protocol::Tcp,
            address: IpAddr::V4(Ipv4Addr::from(address)),
            port,
            pid,
            image: Some(PathBuf::from("/usr/bin/other")),
            account: Account::Unix { uid: 1000 },
            tcp_listen: true,
            udp_bind: false,
        };
        let mut raw = computer();
        raw.holders = RawSection::Read(vec![
            listen([192, 0, 2, 10], 9),
            listen([192, 0, 2, 11], 9),
            RawHolder {
                protocol: Protocol::Tcp,
                address: IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)),
                port,
                pid: 0,
                image: None,
                account: Account::Unix { uid: 0 },
                tcp_listen: false,
                udp_bind: false,
            },
            RawHolder {
                protocol: Protocol::Tcp,
                address: IpAddr::V4(Ipv4Addr::new(192, 0, 2, 12)),
                port,
                pid: 9,
                image: None,
                account: Account::Unix { uid: 1000 },
                tcp_listen: false,
                udp_bind: false,
            },
            RawHolder {
                protocol: Protocol::Udp,
                address: IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)),
                port,
                pid: 9,
                image: Some(PathBuf::from("/usr/bin/other")),
                account: Account::Unix { uid: 1000 },
                tcp_listen: false,
                udp_bind: true,
            },
            RawHolder {
                protocol: Protocol::Tcp,
                address: IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)),
                port: 9,
                pid: 9,
                image: None,
                account: Account::Unix { uid: 1000 },
                tcp_listen: true,
                udp_bind: false,
            },
        ]);
        let found = inventory_from(raw);
        let Section::Read(holders) = &found.holders else {
            panic!("holders unread");
        };
        let keys: Vec<_> = holders
            .iter()
            .map(|row| (row.protocol, row.address, row.pid.map(LivePid::get)))
            .collect();
        assert_eq!(
            keys,
            vec![
                (
                    Protocol::Tcp,
                    HolderAddress::Ip(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10))),
                    Some(9)
                ),
                (
                    Protocol::Tcp,
                    HolderAddress::Ip(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 11))),
                    Some(9)
                ),
                (
                    Protocol::Udp,
                    HolderAddress::Ip(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10))),
                    Some(9)
                ),
            ]
        );
        assert!(holders.iter().all(|row| row.image.is_some()));
        assert!(processes_of(&found).is_empty());
    }

    #[test]
    fn elevated_windows_daemon_is_daemon_and_elevated() {
        let mut raw = computer();
        raw.windows = RawOs::Read(RawWindows {
            development: RawWindowsChannel {
                task: RawTask::Registered {
                    privileges: TaskPrivileges::Highest,
                },
                receipt: RawReceipt::Started { pid: 4001 },
            },
            release: RawWindowsChannel {
                task: RawTask::Absent,
                receipt: RawReceipt::Absent,
            },
        });
        let mut process = host(4001, r"C:\RDX\development\rdx-host.exe");
        process.elevation = Elevation::Elevated;
        process.account = Account::Windows {
            sid: "S-1-5-21-1-2-3-1000".to_owned(),
        };
        raw.processes = RawSection::Read(vec![process]);
        let found = inventory_from(raw);
        let rows = processes_of(&found);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].seat, Seat::Daemon);
        assert_eq!(rows[0].elevation, Elevation::Elevated);
        assert_eq!(
            rows[0].account,
            Account::Windows {
                sid: "S-1-5-21-1-2-3-1000".to_owned(),
            }
        );
    }

    #[test]
    fn windows_foreground_host_is_terminal() {
        let mut raw = computer();
        raw.windows = RawOs::Read(RawWindows {
            development: RawWindowsChannel {
                task: RawTask::Absent,
                receipt: RawReceipt::Stopped,
            },
            release: RawWindowsChannel {
                task: RawTask::Absent,
                receipt: RawReceipt::Started { pid: 9999 },
            },
        });
        raw.processes = RawSection::Read(vec![
            host(4100, r"C:\RDX\development\rdx-host.exe"),
            host(4101, r"C:\RDX\release\rdx-host.exe"),
        ]);
        let found = inventory_from(raw);
        let rows = processes_of(&found);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].seat, Seat::Terminal);
        assert_eq!(rows[1].seat, Seat::Terminal);
        assert!(matches!(
            found.registrations.windows,
            OsSection::Read(ref windows)
                if matches!(windows.release.receipt, Receipt::Stale { pid } if pid.get() == 9999)
        ));
    }

    #[test]
    fn windows_host_with_an_unreadable_receipt_is_not_called_terminal() {
        let mut raw = computer();
        raw.windows = RawOs::Read(RawWindows {
            development: RawWindowsChannel {
                task: RawTask::Unreadable,
                receipt: RawReceipt::Unreadable,
            },
            release: RawWindowsChannel {
                task: RawTask::Absent,
                receipt: RawReceipt::Absent,
            },
        });
        raw.processes = RawSection::Read(vec![host(4102, r"C:\RDX\development\rdx-host.exe")]);
        let found = inventory_from(raw);
        let rows = processes_of(&found);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].seat, Seat::Unknown);
    }

    #[test]
    fn windows_host_holding_the_detach_mutex_stays_detached_when_the_receipt_is_absent() {
        let mut raw = computer();
        raw.windows = RawOs::Read(RawWindows {
            development: RawWindowsChannel {
                task: RawTask::Absent,
                receipt: RawReceipt::Absent,
            },
            release: RawWindowsChannel {
                task: RawTask::Absent,
                receipt: RawReceipt::Absent,
            },
        });
        let mut process = host(4103, r"C:\RDX\development\rdx-host.exe");
        process.detach_mutex = true;
        raw.processes = RawSection::Read(vec![process]);
        let found = inventory_from(raw);
        let rows = processes_of(&found);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].seat, Seat::Detached);
    }

    #[test]
    fn a_host_with_no_endpoint_is_still_listed() {
        let mut raw = computer();
        raw.processes = RawSection::Read(vec![host(
            50,
            "/home/example/.local/share/rdx/development/rdx-host",
        )]);
        let found = inventory_from(raw);
        let rows = processes_of(&found);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].pid.get(), 50);
        assert_eq!(rows[0].control, Control::NoEndpoint);
    }

    #[test]
    fn development_and_release_hosts_are_both_listed() {
        let mut raw = computer();
        raw.processes = RawSection::Read(vec![
            host(
                11,
                "/home/example/.local/share/rdx/development/components/rdx-host",
            ),
            host(
                12,
                "/home/example/.local/share/rdx/release/components/rdx-host",
            ),
        ]);
        let found = inventory_from(raw);
        let rows = processes_of(&found);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].channel, HostChannel::Development);
        assert_eq!(rows[1].channel, HostChannel::Release);
    }

    #[test]
    fn an_exited_macos_job_leaves_the_live_host_listed() {
        let mut raw = computer();
        raw.macos = RawOs::Read(RawMac {
            development: RawMacChannel {
                service: MacService::Enabled,
                job: RawJob::Exited,
            },
            release: RawMacChannel {
                service: MacService::NotFound,
                job: RawJob::None,
            },
        });
        raw.processes = RawSection::Read(vec![host(60, "/usr/local/libexec/rdx-host")]);
        let found = inventory_from(raw);
        let rows = processes_of(&found);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].pid.get(), 60);
        let OsSection::Read(mac) = &found.registrations.macos else {
            panic!("macos unread");
        };
        assert!(matches!(mac.development.job, MacJob::Exited));
    }

    #[test]
    fn linux_sign_in_and_background_units_are_both_read_and_a_background_pid_is_detached() {
        let mut raw = computer();
        raw.linux = RawOs::Read(RawLinux {
            development_sign_in: RawUnit::Running { main_pid: 70 },
            development_background: RawUnit::Running { main_pid: 80 },
            release_sign_in: RawUnit::NotInstalled,
            release_background: RawUnit::NotInstalled,
        });
        raw.processes = RawSection::Read(vec![host(
            80,
            "/home/example/.local/share/rdx/development/rdx-host",
        )]);
        let found = inventory_from(raw);
        let OsSection::Read(linux) = &found.registrations.linux else {
            panic!("linux unread");
        };
        assert!(matches!(
            linux.development_sign_in,
            LinuxUnit::Running { main_pid } if main_pid.get() == 70
        ));
        assert!(matches!(
            linux.development_background,
            LinuxUnit::Running { main_pid } if main_pid.get() == 80
        ));
        assert!(matches!(linux.release_sign_in, LinuxUnit::NotInstalled));
        assert!(matches!(linux.release_background, LinuxUnit::NotInstalled));
        let rows = processes_of(&found);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].seat, Seat::Detached);
    }

    #[test]
    fn a_listen_without_a_visible_pid_stays_an_unknown_holder() {
        let mut raw = computer();
        raw.holders = RawSection::Read(vec![RawHolder {
            protocol: Protocol::Tcp,
            address: IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)),
            port: rdx_control::PUBLIC_PORT,
            pid: 0,
            image: None,
            account: Account::Unix { uid: 0 },
            tcp_listen: true,
            udp_bind: false,
        }]);
        let found = inventory_from(raw);
        let Section::Read(holders) = &found.holders else {
            panic!("holders unread");
        };
        assert_eq!(holders.len(), 1);
        assert_eq!(holders[0].pid, None);
        assert_eq!(holders[0].account, Account::Unix { uid: 0 });
        let text = crate::host_list::render_text(&found);
        let holders_text = text
            .split_once(rdx_words::host::LIST_HOLDERS)
            .map(|(_, holders)| holders)
            .unwrap_or("");
        assert!(holders_text.contains(rdx_words::host::LIST_UNKNOWN_PROCESS));
        assert!(!holders_text
            .split_whitespace()
            .any(|word| word == rdx_words::host::LIST_NONE));
    }

    #[test]
    fn an_incomplete_process_walk_keeps_the_host_and_does_not_say_none() {
        let mut raw = computer();
        raw.processes = RawSection::Incomplete(vec![host(9, "rdx-host")]);
        let found = inventory_from(raw);
        assert!(matches!(
            &found.processes,
            Section::Incomplete(rows) if rows.len() == 1 && rows[0].pid.get() == 9
        ));
        let text = crate::host_list::render_text(&found);
        let processes = text
            .split_once(rdx_words::host::LIST_REGISTRATIONS)
            .map(|(processes, _)| processes)
            .unwrap_or("");
        assert!(processes.contains(rdx_words::host::LIST_INCOMPLETE));
        assert!(!processes
            .split_whitespace()
            .any(|word| word == rdx_words::host::LIST_NONE));

        let mut raw = computer();
        raw.processes = RawSection::Incomplete(Vec::new());
        let found = inventory_from(raw);
        assert!(matches!(
            found.processes,
            Section::Incomplete(ref rows) if rows.is_empty()
        ));
        let text = crate::host_list::render_text(&found);
        let processes = text
            .split_once(rdx_words::host::LIST_REGISTRATIONS)
            .map(|(processes, _)| processes)
            .unwrap_or("");
        assert!(processes.contains(rdx_words::host::LIST_INCOMPLETE));
        assert!(!processes
            .split_whitespace()
            .any(|word| word == rdx_words::host::LIST_NONE));
    }

    #[test]
    fn an_incomplete_holder_walk_is_not_reported_as_none() {
        let mut raw = computer();
        raw.holders = RawSection::Incomplete(Vec::new());
        let found = inventory_from(raw);
        assert!(matches!(found.holders, Section::Incomplete(ref rows) if rows.is_empty()));
        let text = crate::host_list::render_text(&found);
        let holders_text = text
            .split_once(rdx_words::host::LIST_HOLDERS)
            .map(|(_, holders)| holders)
            .unwrap_or("");
        assert!(holders_text.contains(rdx_words::host::LIST_INCOMPLETE));
        assert!(!holders_text
            .split_whitespace()
            .any(|word| word == rdx_words::host::LIST_NONE));
    }

    #[test]
    fn an_answering_probe_names_the_bundle_channel() {
        let image = "/var/rdx-test/Applications/RDX Host Development.app/Contents/MacOS/rdx-host";
        let mut raw = computer();
        raw.processes = RawSection::Read(vec![host(70, image), host(71, image)]);
        raw.controls = vec![RawControl {
            channel: HostChannel::Development,
            probe: Probe::Asked(Some(70)),
        }];
        let found = inventory_from(raw);
        let rows = processes_of(&found);
        assert_eq!(rows[0].channel, HostChannel::Development);
        assert_eq!(rows[0].control, Control::Responds);
        assert_eq!(rows[1].channel, HostChannel::Development);
        assert_eq!(rows[1].control, Control::NotResponding);
    }

    #[test]
    fn an_ad_hoc_bundle_stays_unmarked_until_a_probe_answers() {
        let image = "/var/rdx-test/Applications/RDX Host Ad Hoc.app/Contents/MacOS/rdx-host";
        let mut raw = computer();
        raw.processes = RawSection::Read(vec![host(72, image)]);
        raw.controls = vec![RawControl {
            channel: HostChannel::Release,
            probe: Probe::Unchecked,
        }];
        let found = inventory_from(raw);
        let rows = processes_of(&found);
        assert_eq!(rows[0].channel, HostChannel::Unmarked);
        assert_eq!(rows[0].control, Control::Unchecked);
    }

    #[test]
    fn another_accounts_host_with_only_absent_probes_is_not_checked() {
        let mut raw = computer();
        let mut other = host(9, "/var/rdx-test/rdx-host");
        other.own_account = false;
        other.account = Account::Unix { uid: 2000 };
        raw.processes = RawSection::Read(vec![other]);
        raw.controls = vec![
            RawControl {
                channel: HostChannel::Development,
                probe: Probe::Absent,
            },
            RawControl {
                channel: HostChannel::Release,
                probe: Probe::Absent,
            },
        ];
        let found = inventory_from(raw);
        let rows = processes_of(&found);
        assert_eq!(rows[0].control, Control::Unchecked);
        let text = crate::host_list::render_text(&found);
        assert!(text.contains(rdx_words::host::LIST_UNCHECKED));
        assert!(!text.contains(rdx_words::host::LIST_NO_ENDPOINT));
    }

    #[test]
    fn another_accounts_host_beside_an_answer_is_not_checked() {
        let image = "/var/rdx-test/rdx-host";
        let mut raw = computer();
        let mut other = host(9, image);
        other.own_account = false;
        raw.processes = RawSection::Read(vec![host(8, image), other]);
        raw.controls = vec![RawControl {
            channel: HostChannel::Development,
            probe: Probe::Asked(Some(8)),
        }];
        let found = inventory_from(raw);
        let rows = processes_of(&found);
        assert_eq!(rows[0].pid.get(), 8);
        assert_eq!(rows[0].control, Control::Responds);
        assert_eq!(rows[1].pid.get(), 9);
        assert_eq!(rows[1].control, Control::Unchecked);
        let text = crate::host_list::render_text(&found);
        assert!(text.contains(rdx_words::host::LIST_UNCHECKED));
        assert!(!text.contains(rdx_words::host::LIST_NOT_RESPONDING));

        let mut raw = computer();
        let mut answered = host(11, image);
        answered.own_account = false;
        raw.processes = RawSection::Read(vec![answered]);
        raw.controls = vec![RawControl {
            channel: HostChannel::Development,
            probe: Probe::Asked(Some(11)),
        }];
        let found = inventory_from(raw);
        assert_eq!(processes_of(&found)[0].control, Control::Responds);
    }

    #[test]
    fn an_unmarked_image_takes_the_channel_of_the_probe_that_answered() {
        let image = "/var/rdx-test/target/debug/rdx-host";
        let mut raw = computer();
        raw.processes = RawSection::Read(vec![host(74, image), host(75, image)]);
        raw.controls = vec![
            RawControl {
                channel: HostChannel::Development,
                probe: Probe::Asked(Some(74)),
            },
            RawControl {
                channel: HostChannel::Release,
                probe: Probe::Asked(None),
            },
        ];
        let found = inventory_from(raw);
        let rows = processes_of(&found);
        assert_eq!(rows[0].pid.get(), 74);
        assert_eq!(rows[0].channel, HostChannel::Development);
        assert_eq!(rows[0].control, Control::Responds);
        assert_eq!(rows[1].pid.get(), 75);
        assert_eq!(rows[1].channel, HostChannel::Unmarked);
        assert_eq!(rows[1].control, Control::NotResponding);
    }

    #[test]
    fn a_release_bundle_is_release_when_nothing_answers() {
        let image = "/var/rdx-test/Applications/RDX Host.app/Contents/MacOS/rdx-host";
        let mut raw = computer();
        raw.processes = RawSection::Read(vec![host(73, image)]);
        let found = inventory_from(raw);
        let rows = processes_of(&found);
        assert_eq!(rows[0].channel, HostChannel::Release);
        assert_eq!(rows[0].control, Control::NoEndpoint);
    }

    #[test]
    fn an_unmarked_image_takes_its_seat_from_the_channel_that_answered() {
        let mut raw = computer();
        raw.windows = windows_started(80);
        raw.processes = RawSection::Read(vec![host(80, r"C:\RDX\rdx-host.exe")]);
        raw.controls = vec![RawControl {
            channel: HostChannel::Development,
            probe: Probe::Asked(Some(80)),
        }];
        let found = inventory_from(raw);
        let rows = processes_of(&found);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].channel, HostChannel::Development);
        assert_eq!(rows[0].control, Control::Responds);
        assert_eq!(rows[0].seat, Seat::Daemon);
    }

    #[test]
    fn two_answers_on_one_channel_keep_that_channel() {
        let mut raw = computer();
        raw.processes = RawSection::Read(vec![host(81, "/var/rdx-test/rdx-host")]);
        raw.controls = vec![
            RawControl {
                channel: HostChannel::Development,
                probe: Probe::Asked(Some(81)),
            },
            RawControl {
                channel: HostChannel::Development,
                probe: Probe::Asked(Some(81)),
            },
        ];
        let found = inventory_from(raw);
        let rows = processes_of(&found);
        assert_eq!(rows[0].channel, HostChannel::Development);
        assert_eq!(rows[0].control, Control::Responds);

        let mut raw = computer();
        raw.processes = RawSection::Read(vec![host(82, "/var/rdx-test/rdx-host")]);
        raw.controls = vec![
            RawControl {
                channel: HostChannel::Development,
                probe: Probe::Asked(Some(82)),
            },
            RawControl {
                channel: HostChannel::Release,
                probe: Probe::Asked(Some(82)),
            },
        ];
        let found = inventory_from(raw);
        let rows = processes_of(&found);
        assert_eq!(rows[0].channel, HostChannel::Unmarked);
        assert_eq!(rows[0].control, Control::Responds);
    }

    #[test]
    fn windows_host_in_another_logon_is_not_terminal() {
        let mut raw = computer();
        raw.windows = RawOs::Read(RawWindows {
            development: RawWindowsChannel {
                task: RawTask::Absent,
                receipt: RawReceipt::Absent,
            },
            release: RawWindowsChannel {
                task: RawTask::Absent,
                receipt: RawReceipt::Absent,
            },
        });
        let mut process = host(4105, r"C:\RDX\development\rdx-host.exe");
        process.logon_matches = false;
        raw.processes = RawSection::Read(vec![process]);
        let found = inventory_from(raw);
        let rows = processes_of(&found);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].seat, Seat::Unknown);
    }

    #[test]
    fn stopped_unreadable_and_idle_records_stay_what_was_read() {
        let mut raw = computer();
        raw.windows = RawOs::Read(RawWindows {
            development: RawWindowsChannel {
                task: RawTask::Unreadable,
                receipt: RawReceipt::Stopped,
            },
            release: RawWindowsChannel {
                task: RawTask::Absent,
                receipt: RawReceipt::Unreadable,
            },
        });
        raw.macos = RawOs::Read(RawMac {
            development: RawMacChannel {
                service: MacService::Unreadable,
                job: RawJob::Running { pid: 61 },
            },
            release: RawMacChannel {
                service: MacService::RequiresApproval,
                job: RawJob::Unreadable,
            },
        });
        raw.linux = RawOs::Read(RawLinux {
            development_sign_in: RawUnit::Inactive,
            development_background: RawUnit::Exited,
            release_sign_in: RawUnit::Unreadable,
            release_background: RawUnit::Running { main_pid: 0 },
        });
        raw.processes = RawSection::Read(vec![host(61, "/usr/local/libexec/rdx-host")]);
        let found = inventory_from(raw);
        let OsSection::Read(windows) = &found.registrations.windows else {
            panic!("windows unread");
        };
        assert!(matches!(windows.development.task, TaskState::Unreadable));
        assert!(matches!(windows.development.receipt, Receipt::Stopped));
        assert!(matches!(windows.release.receipt, Receipt::Unreadable));
        let OsSection::Read(mac) = &found.registrations.macos else {
            panic!("macos unread");
        };
        assert!(matches!(
            mac.development.job,
            MacJob::Running { pid } if pid.get() == 61
        ));
        assert!(matches!(mac.development.service, MacService::Unreadable));
        assert!(matches!(mac.release.job, MacJob::Unreadable));
        assert!(matches!(mac.release.service, MacService::RequiresApproval));
        let mut zero = computer();
        zero.macos = RawOs::Read(RawMac {
            development: RawMacChannel {
                service: MacService::NotRegistered,
                job: RawJob::Running { pid: 0 },
            },
            release: RawMacChannel {
                service: MacService::NotFound,
                job: RawJob::None,
            },
        });
        let zeroed = inventory_from(zero);
        let OsSection::Read(zero_mac) = &zeroed.registrations.macos else {
            panic!("macos unread");
        };
        assert!(matches!(zero_mac.development.job, MacJob::Unreadable));
        assert!(matches!(
            zero_mac.development.service,
            MacService::NotRegistered
        ));
        assert!(processes_of(&zeroed).is_empty());
        let OsSection::Read(linux) = &found.registrations.linux else {
            panic!("linux unread");
        };
        assert!(matches!(linux.development_sign_in, LinuxUnit::Inactive));
        assert!(matches!(linux.development_background, LinuxUnit::Exited));
        assert!(matches!(linux.release_sign_in, LinuxUnit::Unreadable));
        assert!(matches!(linux.release_background, LinuxUnit::Unreadable));
        let rows = processes_of(&found);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].pid.get(), 61);
        assert_eq!(rows[0].seat, Seat::Daemon);
    }

    #[test]
    fn an_unread_section_stays_unread_beside_a_listed_host() {
        let mut raw = computer();
        raw.processes = RawSection::Read(vec![host(
            50,
            "/home/example/.local/share/rdx/development/rdx-host",
        )]);
        raw.holders = RawSection::Unread;
        raw.windows = RawOs::Unread;
        raw.macos = RawOs::Unread;
        raw.linux = RawOs::Unread;
        let found = inventory_from(raw);
        assert_eq!(processes_of(&found).len(), 1);
        assert!(matches!(found.holders, Section::Unread));
        assert!(matches!(found.registrations.windows, OsSection::Unread));
        assert!(matches!(found.registrations.macos, OsSection::Unread));
        assert!(matches!(found.registrations.linux, OsSection::Unread));
    }

    #[test]
    fn a_stale_receipt_is_not_a_host_line_and_unread_is_not_none() {
        use std::path::PathBuf;

        let inventory = Inventory {
            schema: SCHEMA,
            processes: Section::Read(vec![HostProcess {
                pid: LivePid::from_raw(50).unwrap(),
                image: PathBuf::from("/var/rdx-test/development/rdx-host"),
                channel: HostChannel::Development,
                seat: Seat::Unknown,
                elevation: Elevation::NotApplicable,
                account: Account::Unix { uid: 1000 },
                control: Control::NoEndpoint,
            }]),
            registrations: Registrations {
                windows: OsSection::Read(WindowsRegistrations {
                    development: WindowsRegistration {
                        task: TaskState::Absent,
                        receipt: Receipt::Stale {
                            pid: RecordedPid::from_raw(4001).unwrap(),
                        },
                    },
                    release: WindowsRegistration {
                        task: TaskState::Absent,
                        receipt: Receipt::Absent,
                    },
                }),
                macos: OsSection::NotThisOs,
                linux: OsSection::NotThisOs,
            },
            holders: Section::Unread,
        };
        let text = crate::host_list::render_text(&inventory);
        let (processes, rest) = text
            .split_once(rdx_words::host::LIST_REGISTRATIONS)
            .unwrap_or(("", ""));
        assert!(
            processes.split_whitespace().any(|word| word == "50"),
            "host section missing from {text:?}"
        );
        assert!(
            !processes.split_whitespace().any(|word| word == "4001"),
            "stale pid listed as a host: {text:?}"
        );
        assert!(
            rest.split_whitespace()
                .any(|word| word == rdx_words::host::LIST_STALE),
            "stale receipt not named: {text:?}"
        );
        let holders = rest
            .split_once(rdx_words::host::LIST_HOLDERS)
            .map(|(_, holders)| holders)
            .unwrap_or("");
        assert!(
            holders
                .split_whitespace()
                .any(|word| word == rdx_words::host::LIST_UNREAD),
            "unread shown as something else: {text:?}"
        );
        assert!(
            !holders
                .split_whitespace()
                .any(|word| word == rdx_words::host::LIST_NONE),
            "unread shown as none: {text:?}"
        );
    }

    #[test]
    fn list_takes_all_and_json_in_either_order_and_rejects_anything_else() {
        assert_eq!(
            crate::host_list::parse(&["--all"]),
            Ok(crate::host_list::Request {
                json: false,
                redact: false
            })
        );
        assert_eq!(
            crate::host_list::parse(&["--all", "--json"]),
            Ok(crate::host_list::Request {
                json: true,
                redact: false
            })
        );
        assert_eq!(
            crate::host_list::parse(&["--redact", "--all", "--json"]),
            Ok(crate::host_list::Request {
                json: true,
                redact: true
            })
        );
        for words in [
            &[][..],
            &["--json"],
            &["--all", "--all"],
            &["--json", "--json"],
            &["--redact", "--redact", "--all"],
            &["--all", "--json", "--json"],
            &["--json", "--all", "--all"],
            &["--all", "extra"],
            &["list"],
        ] {
            assert!(
                crate::host_list::parse(words).is_err(),
                "{words:?} was accepted"
            );
        }
    }

    #[test]
    fn json_names_a_stale_receipt_and_an_unread_section() {
        use std::path::PathBuf;

        let inventory = Inventory {
            schema: SCHEMA,
            processes: Section::Read(vec![HostProcess {
                pid: LivePid::from_raw(50).unwrap(),
                image: PathBuf::from("/var/rdx-test/development/rdx-host"),
                channel: HostChannel::Development,
                seat: Seat::Daemon,
                elevation: Elevation::NotApplicable,
                account: Account::Unix { uid: 1000 },
                control: Control::Responds,
            }]),
            registrations: Registrations {
                windows: OsSection::Read(WindowsRegistrations {
                    development: WindowsRegistration {
                        task: TaskState::Registered {
                            privileges: TaskPrivileges::Limited,
                        },
                        receipt: Receipt::Stale {
                            pid: RecordedPid::from_raw(4001).unwrap(),
                        },
                    },
                    release: WindowsRegistration {
                        task: TaskState::Absent,
                        receipt: Receipt::Absent,
                    },
                }),
                macos: OsSection::Unread,
                linux: OsSection::NotThisOs,
            },
            holders: Section::Unread,
        };
        let json = crate::host_list::render_json(&inventory).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["schema"], 1);
        assert_eq!(
            value["registrations"]["windows"]["value"]["development"]["receipt"]["stale"]["pid"],
            4001
        );
        assert_eq!(value["holders"]["status"], "unread");
        assert_eq!(value["registrations"]["macos"]["status"], "unread");
        assert_eq!(value["registrations"]["linux"]["status"], "not_this_os");
        assert_eq!(value["processes"]["value"][0]["pid"], 50);
        assert_eq!(value["processes"]["value"][0]["seat"], "daemon");
        assert!(value["processes"]["value"][0].get("version").is_none());
    }

    #[test]
    fn redact_replaces_an_image_a_windows_sid_and_a_routable_address() {
        use std::net::{Ipv4Addr, Ipv6Addr};
        use std::path::PathBuf;

        let holder = |address: IpAddr| PortHolder {
            protocol: Protocol::Tcp,
            address: HolderAddress::Ip(address),
            pid: None,
            image: Some(PathBuf::from("/usr/bin/other")),
            account: Account::Unix { uid: 0 },
        };
        let mut inventory = Inventory {
            schema: SCHEMA,
            processes: Section::Read(vec![HostProcess {
                pid: LivePid::from_raw(50).unwrap(),
                image: PathBuf::from("/var/rdx-test/development/rdx-host"),
                channel: HostChannel::Development,
                seat: Seat::Daemon,
                elevation: Elevation::NotApplicable,
                account: Account::Windows {
                    sid: "S-1-5-21-1-2-3-1000".to_owned(),
                },
                control: Control::Responds,
            }]),
            registrations: Registrations {
                windows: OsSection::NotThisOs,
                macos: OsSection::NotThisOs,
                linux: OsSection::NotThisOs,
            },
            holders: Section::Read(vec![
                holder(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10))),
                holder(IpAddr::V6(Ipv6Addr::new(
                    0x2001, 0xdb8, 0, 0, 0, 0, 0, 0x10,
                ))),
                holder(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                holder(IpAddr::V4(Ipv4Addr::UNSPECIFIED)),
            ]),
        };
        let before = crate::host_list::render_text(&inventory);
        assert!(before.contains("/var/rdx-test/development/rdx-host"));
        assert!(before.contains("S-1-5-21-1-2-3-1000"));
        assert!(before.contains("192.0.2.10"));
        assert!(before.contains("2001:db8::10"));
        assert!(before.contains(rdx_words::host::LIST_UNKNOWN_PROCESS));
        crate::host_list::redact_inventory(&mut inventory);
        let text = crate::host_list::render_text(&inventory);
        assert!(text.contains(rdx_words::host::LIST_REDACTED));
        assert!(!text.contains("/var/rdx-test"));
        assert!(!text.contains("S-1-5-21"));
        assert!(!text.contains("192.0.2.10"));
        assert!(!text.contains("2001:db8"));
        assert!(text.contains("127.0.0.1"));
        assert!(text.contains("0.0.0.0"));
        assert!(text.contains(rdx_words::host::LIST_UNKNOWN_PROCESS));
        assert!(text.contains("uid 0"));
        let json: serde_json::Value =
            serde_json::from_str(&crate::host_list::render_json(&inventory).unwrap()).unwrap();
        assert_eq!(json["processes"]["value"][0]["image"], "redacted");
        assert_eq!(
            json["processes"]["value"][0]["account"]["windows"]["sid"],
            "redacted"
        );
        assert_eq!(json["holders"]["value"][0]["account"]["unix"]["uid"], 0);
        assert_eq!(json["holders"]["value"][0]["image"], "redacted");
        assert_eq!(json["holders"]["value"][0]["address"], "redacted");
        assert_eq!(json["holders"]["value"][1]["address"], "redacted");
        assert_eq!(json["holders"]["value"][2]["address"], "127.0.0.1");
        assert_eq!(json["holders"]["value"][3]["address"], "0.0.0.0");
        assert!(json["holders"]["value"][0]["pid"].is_null());
        assert!(json["processes"]["value"][0].get("version").is_none());
    }
}
