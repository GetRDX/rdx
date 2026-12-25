use crate::host_inventory::{
    Account, Control, Elevation, HolderAddress, HostChannel, HostProcess, Inventory,
    LinuxRegistrations, LinuxUnit, MacJob, MacRegistration, MacRegistrations, MacService,
    OsSection, PortHolder, Protocol, Receipt, Registrations, Seat, Section, TaskPrivileges,
    TaskState, WindowsRegistration, WindowsRegistrations,
};
use std::io::{self, Write};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    pub json: bool,
    pub redact: bool,
}

pub fn parse(args: &[&str]) -> Result<Request, &'static str> {
    let mut all = false;
    let mut json = false;
    let mut redact = false;
    for word in args {
        match *word {
            "--all" if !all => all = true,
            "--json" if !json => json = true,
            "--redact" if !redact => redact = true,
            _ => return Err(rdx_words::host::LIST_USAGE),
        }
    }
    if all {
        Ok(Request { json, redact })
    } else {
        Err(rdx_words::host::LIST_USAGE)
    }
}

pub fn write(output: &mut impl Write, request: Request) -> io::Result<()> {
    let mut inventory = crate::host_inventory::inventory(&crate::host_inventory::observe());
    if request.redact {
        redact_inventory(&mut inventory);
    }
    if request.json {
        writeln!(output, "{}", render_json(&inventory)?)?;
    } else {
        write!(output, "{}", render_text(&inventory))?;
    }
    Ok(())
}

pub(crate) fn redact_inventory(inventory: &mut Inventory) {
    redact_rows(&mut inventory.processes, redact_process);
    redact_rows(&mut inventory.holders, redact_holder);
}

fn redact_rows<T>(section: &mut Section<Vec<T>>, redact: impl Fn(&mut T)) {
    match section {
        Section::Read(rows) | Section::Incomplete(rows) => {
            for row in rows {
                redact(row);
            }
        }
        Section::Unread => {}
    }
}

fn redact_process(row: &mut HostProcess) {
    row.image = PathBuf::from(rdx_words::host::LIST_REDACTED);
    redact_account(&mut row.account);
}

fn redact_holder(row: &mut PortHolder) {
    if row.image.is_some() {
        row.image = Some(PathBuf::from(rdx_words::host::LIST_REDACTED));
    }
    redact_account(&mut row.account);
    if let HolderAddress::Ip(address) = row.address {
        if !address.is_loopback() && !address.is_unspecified() {
            row.address = HolderAddress::Redacted;
        }
    }
}

fn redact_account(account: &mut Account) {
    if let Account::Windows { sid } = account {
        *sid = rdx_words::host::LIST_REDACTED.to_owned();
    }
}

pub fn render_text(inventory: &Inventory) -> String {
    let mut out = String::new();
    heading(&mut out, rdx_words::host::LIST_PROCESSES);
    match &inventory.processes {
        Section::Unread => line(&mut out, [rdx_words::host::LIST_UNREAD]),
        Section::Incomplete(rows) => {
            if rows.is_empty() {
                line(&mut out, [rdx_words::host::LIST_INCOMPLETE]);
            } else {
                for row in rows {
                    process_line(&mut out, row);
                }
                line(&mut out, [rdx_words::host::LIST_INCOMPLETE]);
            }
        }
        Section::Read(rows) if rows.is_empty() => line(&mut out, [rdx_words::host::LIST_NONE]),
        Section::Read(rows) => {
            for row in rows {
                process_line(&mut out, row);
            }
        }
    }
    out.push('\n');
    heading(&mut out, rdx_words::host::LIST_REGISTRATIONS);
    registrations(&mut out, &inventory.registrations);
    out.push('\n');
    heading(&mut out, rdx_words::host::LIST_HOLDERS);
    match &inventory.holders {
        Section::Unread => line(&mut out, [rdx_words::host::LIST_UNREAD]),
        Section::Incomplete(rows) => {
            if rows.is_empty() {
                line(&mut out, [rdx_words::host::LIST_INCOMPLETE]);
            } else {
                for row in rows {
                    holder_line(&mut out, row);
                }
                line(&mut out, [rdx_words::host::LIST_INCOMPLETE]);
            }
        }
        Section::Read(rows) if rows.is_empty() => line(&mut out, [rdx_words::host::LIST_NONE]),
        Section::Read(rows) => {
            for row in rows {
                holder_line(&mut out, row);
            }
        }
    }
    out
}

pub fn render_json(inventory: &Inventory) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(inventory)
}

fn heading(out: &mut String, text: &str) {
    out.push_str(text);
    out.push('\n');
}

fn line(out: &mut String, parts: impl IntoIterator<Item = impl AsRef<str>>) {
    let mut first = true;
    for part in parts {
        let part = part.as_ref();
        if part.is_empty() {
            continue;
        }
        if !first {
            out.push(' ');
        }
        first = false;
        out.push_str(part);
    }
    out.push('\n');
}

fn process_line(out: &mut String, row: &HostProcess) {
    let parts = vec![
        row.pid.get().to_string(),
        channel(row.channel).to_string(),
        seat(row.seat).to_string(),
        elevation(row.elevation).to_string(),
        control(row.control).to_string(),
        account(&row.account),
        row.image.display().to_string(),
    ];
    line(out, parts);
}

fn holder_line(out: &mut String, row: &PortHolder) {
    let mut parts = vec![
        protocol(row.protocol).to_string(),
        row.address.to_string(),
        match row.pid {
            Some(pid) => pid.get().to_string(),
            None => rdx_words::host::LIST_UNKNOWN_PROCESS.to_owned(),
        },
        account(&row.account),
    ];
    if let Some(image) = &row.image {
        parts.push(image.display().to_string());
    }
    line(out, parts);
}

fn registrations(out: &mut String, registrations: &Registrations) {
    windows(out, &registrations.windows);
    macos(out, &registrations.macos);
    linux(out, &registrations.linux);
}

fn windows(out: &mut String, section: &OsSection<WindowsRegistrations>) {
    match section {
        OsSection::NotThisOs => line(
            out,
            [
                rdx_words::host::LIST_WINDOWS,
                rdx_words::host::LIST_NOT_THIS_OS,
            ],
        ),
        OsSection::Unread => line(
            out,
            [rdx_words::host::LIST_WINDOWS, rdx_words::host::LIST_UNREAD],
        ),
        OsSection::Read(both) => {
            windows_channel(out, rdx_words::host::LIST_DEVELOPMENT, &both.development);
            windows_channel(out, rdx_words::host::LIST_RELEASE, &both.release);
        }
    }
}

fn windows_channel(out: &mut String, channel: &str, row: &WindowsRegistration) {
    line(
        out,
        [
            rdx_words::host::LIST_WINDOWS.to_string(),
            channel.to_string(),
            rdx_words::host::LIST_TASK.to_string(),
            task(&row.task),
        ],
    );
    let mut parts = vec![
        rdx_words::host::LIST_WINDOWS.to_string(),
        channel.to_string(),
        rdx_words::host::LIST_RECEIPT.to_string(),
        receipt(&row.receipt).to_string(),
    ];
    if let Some(pid) = receipt_pid(&row.receipt) {
        parts.push(pid.to_string());
    }
    line(out, parts);
}

fn macos(out: &mut String, section: &OsSection<MacRegistrations>) {
    match section {
        OsSection::NotThisOs => line(
            out,
            [
                rdx_words::host::LIST_MACOS,
                rdx_words::host::LIST_NOT_THIS_OS,
            ],
        ),
        OsSection::Unread => line(
            out,
            [rdx_words::host::LIST_MACOS, rdx_words::host::LIST_UNREAD],
        ),
        OsSection::Read(both) => {
            mac_channel(out, rdx_words::host::LIST_DEVELOPMENT, &both.development);
            mac_channel(out, rdx_words::host::LIST_RELEASE, &both.release);
        }
    }
}

fn mac_channel(out: &mut String, channel: &str, row: &MacRegistration) {
    line(
        out,
        [
            rdx_words::host::LIST_MACOS.to_string(),
            channel.to_string(),
            rdx_words::host::LIST_SERVICE.to_string(),
            service(row.service).to_string(),
        ],
    );
    let mut parts = vec![
        rdx_words::host::LIST_MACOS.to_string(),
        channel.to_string(),
        rdx_words::host::LIST_JOB.to_string(),
        job(&row.job).to_string(),
    ];
    if let MacJob::Running { pid } = &row.job {
        parts.push(pid.get().to_string());
    }
    line(out, parts);
}

fn linux(out: &mut String, section: &OsSection<LinuxRegistrations>) {
    match section {
        OsSection::NotThisOs => line(
            out,
            [
                rdx_words::host::LIST_LINUX,
                rdx_words::host::LIST_NOT_THIS_OS,
            ],
        ),
        OsSection::Unread => line(
            out,
            [rdx_words::host::LIST_LINUX, rdx_words::host::LIST_UNREAD],
        ),
        OsSection::Read(units) => {
            linux_unit(
                out,
                rdx_words::host::LIST_DEVELOPMENT,
                rdx_words::host::LIST_SIGN_IN,
                &units.development_sign_in,
            );
            linux_unit(
                out,
                rdx_words::host::LIST_DEVELOPMENT,
                rdx_words::host::LIST_BACKGROUND,
                &units.development_background,
            );
            linux_unit(
                out,
                rdx_words::host::LIST_RELEASE,
                rdx_words::host::LIST_SIGN_IN,
                &units.release_sign_in,
            );
            linux_unit(
                out,
                rdx_words::host::LIST_RELEASE,
                rdx_words::host::LIST_BACKGROUND,
                &units.release_background,
            );
        }
    }
}

fn linux_unit(out: &mut String, channel: &str, kind: &str, unit: &LinuxUnit) {
    let mut parts = vec![
        rdx_words::host::LIST_LINUX.to_string(),
        channel.to_string(),
        kind.to_string(),
        linux_state(unit).to_string(),
    ];
    if let LinuxUnit::Running { main_pid } = unit {
        parts.push(main_pid.get().to_string());
    }
    line(out, parts);
}

fn channel(channel: HostChannel) -> &'static str {
    match channel {
        HostChannel::Development => rdx_words::host::LIST_DEVELOPMENT,
        HostChannel::Release => rdx_words::host::LIST_RELEASE,
        HostChannel::Unmarked => rdx_words::host::LIST_UNMARKED,
    }
}

fn seat(seat: Seat) -> &'static str {
    match seat {
        Seat::Terminal => rdx_words::host::LIST_TERMINAL,
        Seat::Detached => rdx_words::host::LIST_DETACHED,
        Seat::Daemon => rdx_words::host::LIST_DAEMON,
        Seat::Unknown => rdx_words::host::LIST_UNKNOWN_SEAT,
    }
}

fn elevation(elevation: Elevation) -> &'static str {
    match elevation {
        Elevation::Elevated => rdx_words::host::LIST_ELEVATED,
        Elevation::Ordinary => rdx_words::host::LIST_ORDINARY,
        Elevation::Unread => rdx_words::host::LIST_UNREAD,
        Elevation::NotApplicable => rdx_words::host::LIST_NOT_APPLICABLE,
    }
}

fn control(control: Control) -> &'static str {
    match control {
        Control::Responds => rdx_words::host::LIST_RESPONDS,
        Control::NotResponding => rdx_words::host::LIST_NOT_RESPONDING,
        Control::NoEndpoint => rdx_words::host::LIST_NO_ENDPOINT,
        Control::Unchecked => rdx_words::host::LIST_UNCHECKED,
    }
}

fn account(account: &Account) -> String {
    match account {
        Account::Unix { uid } => format!("{} {uid}", rdx_words::host::LIST_UID),
        Account::Windows { sid } => format!("{} {sid}", rdx_words::host::LIST_SID),
        Account::Unread => rdx_words::host::LIST_UNREAD.to_string(),
    }
}

fn protocol(protocol: Protocol) -> &'static str {
    match protocol {
        Protocol::Tcp => rdx_words::host::LIST_TCP,
        Protocol::Udp => rdx_words::host::LIST_UDP,
    }
}

fn task(state: &TaskState) -> String {
    match state {
        TaskState::Absent => rdx_words::host::LIST_ABSENT.to_string(),
        TaskState::Unreadable => rdx_words::host::LIST_UNREADABLE.to_string(),
        TaskState::Registered { privileges } => {
            format!(
                "{} {}",
                rdx_words::host::LIST_REGISTERED,
                privileges_word(*privileges)
            )
        }
    }
}

fn privileges_word(privileges: TaskPrivileges) -> &'static str {
    match privileges {
        TaskPrivileges::Highest => rdx_words::host::LIST_HIGHEST,
        TaskPrivileges::Limited => rdx_words::host::LIST_LIMITED,
        TaskPrivileges::Unreadable => rdx_words::host::LIST_UNREADABLE,
    }
}

fn receipt(receipt: &Receipt) -> &'static str {
    match receipt {
        Receipt::Absent => rdx_words::host::LIST_ABSENT,
        Receipt::Unreadable => rdx_words::host::LIST_UNREADABLE,
        Receipt::Stopped => rdx_words::host::LIST_STOPPED,
        Receipt::Started { .. } => rdx_words::host::LIST_STARTED,
        Receipt::Stale { .. } => rdx_words::host::LIST_STALE,
    }
}

fn receipt_pid(receipt: &Receipt) -> Option<u32> {
    match receipt {
        Receipt::Started { pid } | Receipt::Stale { pid } => Some(pid.get()),
        Receipt::Absent | Receipt::Unreadable | Receipt::Stopped => None,
    }
}

fn service(service: MacService) -> &'static str {
    match service {
        MacService::Enabled => rdx_words::host::LIST_ENABLED,
        MacService::NotRegistered => rdx_words::host::LIST_NOT_REGISTERED,
        MacService::RequiresApproval => rdx_words::host::LIST_REQUIRES_APPROVAL,
        MacService::NotFound => rdx_words::host::LIST_NOT_FOUND,
        MacService::Unreadable => rdx_words::host::LIST_UNREADABLE,
    }
}

fn job(job: &MacJob) -> &'static str {
    match job {
        MacJob::None => rdx_words::host::LIST_NONE,
        MacJob::Unreadable => rdx_words::host::LIST_UNREADABLE,
        MacJob::Exited => rdx_words::host::LIST_EXITED,
        MacJob::Running { .. } => rdx_words::host::LIST_RUNNING,
    }
}

fn linux_state(unit: &LinuxUnit) -> &'static str {
    match unit {
        LinuxUnit::NotInstalled => rdx_words::host::LIST_NOT_INSTALLED,
        LinuxUnit::Unreadable => rdx_words::host::LIST_UNREADABLE,
        LinuxUnit::Inactive => rdx_words::host::LIST_INACTIVE,
        LinuxUnit::Exited => rdx_words::host::LIST_EXITED,
        LinuxUnit::Running { .. } => rdx_words::host::LIST_RUNNING,
    }
}
