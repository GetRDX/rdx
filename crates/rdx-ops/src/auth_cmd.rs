//! `rdx auth login [--email <addr>]`, `rdx auth status`, `rdx auth devices`,
//! `rdx auth revoke <id>|--others` and `rdx auth logout`, and the plan gate of app streaming
//! and the agent server (`docs/app-plans.md`). The account and its plan are `rdx-account`'s;
//! this module finds their folder, which `RDX_STATE_DIR` moves as it moves the settings, and
//! says what they come to.
//!
//! Signing in asks for the email's code, never a password. The interface signs in through
//! [`send_code`] and [`sign_in`] in a card of its own, and runs `status` and `logout` as
//! these commands.
//!
//! `devices` lists the computers and browsers signed in to the account, and `revoke` signs one
//! of them out by the start of its ID, or all but this computer (`docs/account-sessions.md`).

use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::time::SystemTime;

use rdx_account::{Account, DevicesError, Lock, SignedInDevice};
use rdx_control::app_bridge::AccountDevice;
use rdx_words::account as words;
use words::devices as device_words;

use crate::owner_table;

/// What the CLI calls the command that signs in.
pub const LOGIN: &str = "rdx auth login";
/// What `rdx auth` answers to any words but its own.
pub const USAGE: &str = "Run rdx auth login [--email <address>], rdx auth status, rdx auth \
    devices, rdx auth revoke <id>|--others or rdx auth logout.";
/// The longest line read from the terminal.
const MAX_LINE: u64 = 512;
/// Codes typed before the command gives up.
const CODE_TRIES: usize = 3;
/// The fewest characters of a device's ID that `revoke` takes, and the list shows.
const SHORT_ID: usize = 8;
/// A whole device ID, a UUID.
const ID_LENGTH: usize = 36;
/// The longest device name and address the list shows.
const DEVICE_WIDTH: usize = 32;
const IP_WIDTH: usize = 45;
const COLUMNS: [&str; 5] = ["DEVICE", "SIGNED IN", "LAST ACTIVE", "IP", "ID"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Login { email: Option<String> },
    Status,
    Devices,
    Revoke(Revoke),
    Logout,
}

/// What `rdx auth revoke` signs out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Revoke {
    /// The device whose ID starts with these hex digits, dashes aside, as typed in lower case.
    Device(String),
    /// Every device but this computer.
    Others,
}

pub fn parse(words: &[&str]) -> Result<Command, &'static str> {
    match words {
        ["devices"] => Ok(Command::Devices),
        ["revoke", "--others"] => Ok(Command::Revoke(Revoke::Others)),
        ["revoke", id] if !id.starts_with('-') => {
            device_id(id).map(|id| Command::Revoke(Revoke::Device(id)))
        }
        ["login"] => Ok(Command::Login { email: None }),
        ["login", "--email", email] if !email.starts_with('-') => Ok(Command::Login {
            email: Some((*email).to_owned()),
        }),
        ["status"] => Ok(Command::Status),
        ["logout"] => Ok(Command::Logout),
        _ => Err(USAGE),
    }
}

/// The start of a device's ID as typed, in lower case: at least eight of its hex digits and
/// no more than a whole ID, so a word that cannot name a device asks nothing.
fn device_id(word: &str) -> Result<String, &'static str> {
    let id = word.to_ascii_lowercase();
    let digits = id.bytes().filter(u8::is_ascii_hexdigit).count();
    let is_hex = id
        .bytes()
        .all(|byte| byte.is_ascii_hexdigit() || byte == b'-');
    if is_hex && digits >= SHORT_ID && id.len() <= ID_LENGTH {
        Ok(id)
    } else {
        Err(device_words::BAD_ID)
    }
}

/// The account of the state folder, of the service and key this build was compiled with.
pub fn account() -> Result<Account, Lock> {
    // No folder holds no sign-in.
    let dir = crate::local_settings::folder().map_err(|_| Lock::SignedOut)?;
    Account::built_in(dir)
}

/// Whether this computer's account lets `feature` run now; the owner's sentence where not,
/// naming `sign_in` as the way to sign in. May ask the account service, so it blocks. Only
/// app streaming, which Linux has not, is gated this way.
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub fn gate(feature: rdx_account::Feature, sign_in: &str) -> Result<rdx_account::Tier, String> {
    plan_tier().map_err(|lock| lock.owner_sentence(feature, sign_in))
}

/// The tier of this computer's account's plan now, or why there is none, for a caller that
/// words the lock itself. May ask the account service, so it blocks.
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub fn plan_tier() -> Result<rdx_account::Tier, Lock> {
    account()
        .and_then(|account| account.plan(SystemTime::now()))
        .map(|plan| plan.tier())
}

pub fn run(command: Command, output: &mut impl Write) -> Result<(), String> {
    match command {
        Command::Login { email } => sign_in_here(email, output),
        Command::Status => {
            let lines = status(LOGIN)?;
            write_lines(output, &lines)
        }
        Command::Devices => write_lines(output, &devices()?),
        Command::Revoke(target) => write_lines(output, &[revoke(&target)?]),
        Command::Logout => sign_out(output),
    }
}

/// `rdx auth devices`: the account's signed-in devices as a table. Blocks.
fn devices() -> Result<Vec<String>, String> {
    let account = account().map_err(account_sentence)?;
    let devices = account
        .devices(SystemTime::now())
        .map_err(|error| devices_sentence(error, ""))?;
    Ok(device_lines(&devices, owner_table::now()))
}

/// The account's signed-in devices, one row each in the words of the table's, for the app's
/// list that signs one out. Blocks.
pub fn device_rows() -> Result<Vec<AccountDevice>, String> {
    let account = account().map_err(account_sentence_for_app)?;
    let devices = account
        .devices(SystemTime::now())
        .map_err(|error| devices_sentence_with(error, "", account_sentence_for_app))?;
    Ok(rows_of(&devices, owner_table::now()))
}

fn rows_of(devices: &[SignedInDevice], now: i64) -> Vec<AccountDevice> {
    let when = |at| owner_table::when(at, now);
    devices
        .iter()
        .map(|device| AccountDevice {
            id: short_id(&device.id, devices),
            name: owner_table::printable(&device.device, DEVICE_WIDTH),
            signed_in: when(device.signed_in),
            last_active: device.last_active.map(when),
            ip: device
                .ip
                .as_deref()
                .map(|ip| owner_table::printable(ip, IP_WIDTH)),
            is_current: device.is_current,
        })
        .collect()
}

/// `rdx auth revoke`: one device, found by the start of its ID in the account's list, or all
/// the others. This computer is never signed out here: `logout` does that. Blocks.
fn revoke(target: &Revoke) -> Result<String, String> {
    let account = account().map_err(account_sentence)?;
    let now = SystemTime::now();
    match target {
        Revoke::Others => account
            .revoke_other_devices(now)
            .map(device_words::others_revoked)
            .map_err(|error| devices_sentence(error, "")),
        Revoke::Device(typed) => {
            let failed = |error| devices_sentence(error, typed);
            let devices = account.devices(now).map_err(failed)?;
            let device = chosen(&devices, typed)?;
            account.revoke_device(&device.id, now).map_err(failed)?;
            Ok(device_words::REVOKED.to_owned())
        }
    }
}

/// The one device whose ID's hex digits start with those of `typed`, whatever the dashes and
/// case of either; the sentence where none does, more than one does, or it is this computer.
fn chosen<'a>(devices: &'a [SignedInDevice], typed: &str) -> Result<&'a SignedInDevice, String> {
    let start = hex_digits(typed);
    let mut found = devices
        .iter()
        .filter(|device| hex_digits(&device.id).starts_with(&start));
    match (found.next(), found.next()) {
        (None, _) => Err(device_words::missing(typed)),
        (Some(_), Some(_)) => Err(device_words::ambiguous(typed)),
        (Some(device), None) if device.is_current => Err(device_words::THIS_ONE.to_owned()),
        (Some(device), None) => Ok(device),
    }
}

/// `id` without its dashes, in lower case.
fn hex_digits(id: &str) -> String {
    id.chars()
        .filter(|character| *character != '-')
        .map(|character| character.to_ascii_lowercase())
        .collect()
}

/// Why the account's devices could not be asked for in the GUI app, naming no CLI command.
fn account_sentence_for_app(lock: Lock) -> String {
    match lock {
        Lock::NoService => rdx_words::app_bridge::PLAN_NO_SERVICE.to_owned(),
        Lock::SignedOut => rdx_words::app_bridge::ACCOUNT_SIGNED_OUT.to_owned(),
        Lock::SignInEnded => rdx_words::app_bridge::ACCOUNT_SIGN_IN_ENDED.to_owned(),
        Lock::NoPlan | Lock::Unreachable | Lock::Unchecked => device_words::UNREACHABLE.to_owned(),
    }
}

/// The owner's sentence for what the service answered about devices, where `id` is the one
/// a revoke named.
fn devices_sentence(error: DevicesError, id: &str) -> String {
    devices_sentence_with(error, id, account_sentence)
}

fn devices_sentence_with(
    error: DevicesError,
    id: &str,
    account_sentence: fn(Lock) -> String,
) -> String {
    match error {
        DevicesError::Account(lock) => account_sentence(lock),
        DevicesError::Missing => device_words::missing(id),
        DevicesError::BadId => device_words::BAD_ID.to_owned(),
    }
}

/// Why the account's devices could not be asked for, in words that name no feature.
fn account_sentence(lock: Lock) -> String {
    match lock {
        Lock::NoService => words::sign_in::NO_SERVICE.to_owned(),
        Lock::SignedOut => words::status::signed_out(LOGIN),
        Lock::SignInEnded => words::status::sign_in_ended(LOGIN),
        Lock::NoPlan | Lock::Unreachable | Lock::Unchecked => device_words::UNREACHABLE.to_owned(),
    }
}

/// The devices as a table in the service's order, last used first, with this computer marked
/// and, where another device is signed in, how to sign it out.
fn device_lines(devices: &[SignedInDevice], now: i64) -> Vec<String> {
    if devices.is_empty() {
        return vec![device_words::NONE.to_owned()];
    }
    let mut rows = vec![COLUMNS.map(str::to_owned)];
    rows.extend(
        devices
            .iter()
            .map(|device| device_row(device, devices, now)),
    );
    let mut lines = owner_table::lines(&rows);
    if devices.iter().any(|device| !device.is_current) {
        lines.push(device_words::HINT.to_owned());
    }
    lines
}

fn device_row(device: &SignedInDevice, devices: &[SignedInDevice], now: i64) -> [String; 5] {
    let mut name = owner_table::printable(&device.device, DEVICE_WIDTH);
    if device.is_current {
        name = format!("{name} {}", device_words::THIS_COMPUTER);
    }
    let when = |at| owner_table::when(at, now);
    [
        name,
        when(device.signed_in),
        device.last_active.map_or_else(|| "-".to_owned(), when),
        device
            .ip
            .as_deref()
            .map_or_else(|| "-".to_owned(), |ip| owner_table::printable(ip, IP_WIDTH)),
        short_id(&device.id, devices),
    ]
}

/// The shortest start of `id`, eight characters or more, that no other device's ID shares, so
/// what the list shows is what `revoke` takes.
fn short_id(id: &str, devices: &[SignedInDevice]) -> String {
    let is_unique = |start: &&str| {
        let sharing = devices
            .iter()
            .filter(|device| device.id.starts_with(*start));
        !start.ends_with('-') && sharing.count() == 1
    };
    (SHORT_ID..id.len())
        .filter_map(|length| id.get(..length))
        .find(is_unique)
        .unwrap_or(id)
        .to_owned()
}

/// Who is signed in, as the first lines of `rdx auth status` say it, without asking the
/// account service: the app's status reads this every minute, and asks the plan and its
/// guest link use (`Request::AccountPlan`) only where a page shows them.
pub fn who_for_app() -> Result<Vec<String>, String> {
    let dir = crate::local_settings::folder()?;
    Ok(match rdx_account::signed_in_as(&dir) {
        Ok(Some(email)) => vec![words::status::signed_in(&email)],
        Ok(None) => vec![rdx_words::app_bridge::ACCOUNT_SIGNED_OUT.to_owned()],
        Err(_) => vec![
            words::status::UNREADABLE.to_owned(),
            rdx_words::app_bridge::ACCOUNT_SIGNED_OUT.to_owned(),
        ],
    })
}

/// `rdx auth status`: who is signed in, and the plan, asked for again where the cached one is
/// five minutes old (the cached one stands where the service cannot be reached, and goes where
/// it turns the sign-in down or gives no plan).
pub fn status(sign_in: &str) -> Result<Vec<String>, String> {
    let dir = crate::local_settings::folder()?;
    let email = match rdx_account::signed_in_as(&dir) {
        Ok(Some(email)) => email,
        Ok(None) => return Ok(vec![words::status::signed_out(sign_in)]),
        Err(_) => {
            let lines = [
                words::status::UNREADABLE.to_owned(),
                words::status::signed_out(sign_in),
            ];
            return Ok(lines.to_vec());
        }
    };
    let account = Account::built_in(dir);
    let now = SystemTime::now();
    let plan = account
        .as_ref()
        .map_err(|lock| *lock)
        .and_then(|account| account.plan(now));
    // The guest link data is said where the plan was answered, Free included.
    let usage = match (&account, &plan) {
        (Ok(account), Ok(_) | Err(Lock::NoPlan)) => account.guest_usage(now).ok(),
        _ => None,
    };
    let plan = match plan {
        Ok(plan) => {
            let until = plan.end().duration_since(SystemTime::UNIX_EPOCH);
            let until = rdx_words::update::utc(until.map_or(0, |since| since.as_secs()));
            words::status::plan(plan.tier().name(), &until)
        }
        Err(lock) => words::status::no_plan(&lock_line(lock, sign_in)),
    };
    let mut lines = vec![words::status::signed_in(&email), plan];
    if let Some(usage) = usage {
        lines.push(words::status::guest_usage(
            &rdx_words::app_shell::guest_usage(usage.used_bytes, usage.cap_bytes, usage.fair_use),
            &rdx_words::app_shell::usage_resets(usage.period_ends_at),
        ));
        if usage.passes > 0 {
            lines.push(rdx_words::app_shell::passes_left(usage.passes) + ".");
        }
    }
    Ok(lines)
}

/// Why there is no plan, in words that name no feature.
fn lock_line(lock: Lock, sign_in: &str) -> String {
    match lock {
        Lock::NoService => words::status::NO_SERVICE.to_owned(),
        Lock::SignedOut => words::status::signed_out(sign_in),
        Lock::SignInEnded => words::status::sign_in_ended(sign_in),
        Lock::NoPlan => words::NO_PLAN.to_owned(),
        Lock::Unreachable => words::UNREACHABLE.to_owned(),
        Lock::Unchecked => words::UNCHECKED.to_owned(),
    }
}

fn sign_out(output: &mut impl Write) -> Result<(), String> {
    let dir = crate::local_settings::folder()?;
    let service = rdx_account::Service::built_in().ok();
    let web_host = saved_web_host_id();
    let line = match rdx_account::sign_out_with_host(&dir, service.as_ref(), web_host.as_deref()) {
        Ok(true) => words::status::SIGNED_OUT,
        Ok(false) => words::status::WAS_SIGNED_OUT,
        Err(error) => return Err(words::status::not_signed_out(&error.to_string())),
    };
    write_lines(output, &[line.to_owned()])
}

/// This computer's saved Web Connect host id, unless `RDX_STATE_DIR` isolates this run from
/// the installed channel folder. Creates nothing.
fn saved_web_host_id() -> Option<String> {
    if crate::discovery::state_dir_override().is_some() {
        return None;
    }
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    {
        rdx_session::access::web::saved_host_id()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        None
    }
}

/// Asks the service to email a code to `email`. Blocks.
pub fn send_code(email: &str) -> Result<(), String> {
    let account = account().map_err(|_| words::sign_in::NO_SERVICE.to_owned())?;
    account.send_code(email).map_err(|error| error.to_string())
}

/// Signs in with the emailed `code`, and says who is signed in and with what plan. Blocks.
pub fn sign_in_for_app(email: &str, code: &str) -> Result<Vec<String>, String> {
    let account = account().map_err(|_| rdx_words::app_bridge::PLAN_NO_SERVICE.to_owned())?;
    account
        .sign_in(email, code, SystemTime::now())
        .map_err(|error| error.to_string())?;
    who_for_app()
}

pub fn sign_in(email: &str, code: &str, sign_in: &str) -> Result<Vec<String>, String> {
    let account = account().map_err(|_| words::sign_in::NO_SERVICE.to_owned())?;
    account
        .sign_in(email, code, SystemTime::now())
        .map_err(|error| error.to_string())?;
    status(sign_in)
}

/// The terminal's sign-in: the email (unless given), the code it sends, then the status. A
/// build that names no service says so before it asks for anything.
fn sign_in_here(email: Option<String>, output: &mut impl Write) -> Result<(), String> {
    account().map_err(|_| words::sign_in::NO_SERVICE.to_owned())?;
    if !io::stdin().is_terminal() {
        return Err(words::sign_in::NO_TERMINAL.into());
    }
    let mut input = io::stdin().lock();
    let email = match email {
        Some(email) => email,
        None => ask(&mut input, output, words::sign_in::EMAIL_PROMPT)?,
    };
    send_code(&email)?;
    write_lines(output, &[words::sign_in::code_sent(&email)])?;
    let mut failure = String::new();
    for _ in 0..CODE_TRIES {
        let code = zeroize::Zeroizing::new(ask(&mut input, output, words::sign_in::CODE_PROMPT)?);
        let code = zeroize::Zeroizing::new(code.replace(' ', ""));
        match sign_in(&email, &code, LOGIN) {
            Ok(lines) => return write_lines(output, &lines),
            Err(sentence) => {
                write_lines(output, std::slice::from_ref(&sentence))?;
                failure = sentence;
            }
        }
    }
    Err(failure)
}

/// One line from the terminal after `prompt`, trimmed. An empty input is the person leaving.
fn ask(input: &mut impl BufRead, output: &mut impl Write, prompt: &str) -> Result<String, String> {
    write!(output, "{prompt}")
        .and_then(|()| output.flush())
        .map_err(|_| crate::OUTPUT_ERROR.to_string())?;
    // Room for the longest line, so reading never moves it and leaves a copy behind; it is
    // wiped once trimmed, as it may hold the code.
    let mut line = zeroize::Zeroizing::new(String::with_capacity(MAX_LINE as usize));
    Read::take(&mut *input, MAX_LINE)
        .read_line(&mut line)
        .map_err(|error| error.to_string())?;
    let line = line.trim().to_owned();
    if line.is_empty() {
        return Err(words::sign_in::NOTHING_TYPED.into());
    }
    Ok(line)
}

fn write_lines(output: &mut impl Write, lines: &[String]) -> Result<(), String> {
    lines
        .iter()
        .try_for_each(|line| writeln!(output, "{line}"))
        .map_err(|_| crate::OUTPUT_ERROR.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_792_663_200;

    fn device(id: &str, patch: impl FnOnce(&mut SignedInDevice)) -> SignedInDevice {
        let mut device = SignedInDevice {
            id: id.to_owned(),
            signed_in: NOW - 3 * 86_400,
            last_active: Some(NOW - 120),
            ip: Some("203.0.113.9".into()),
            device: "rdx on macOS".into(),
            is_current: false,
        };
        patch(&mut device);
        device
    }

    const THIS: &str = "0a1b2c3d-0000-4000-8000-000000000001";
    const PHONE: &str = "9f8e7d6c-0000-4000-8000-000000000002";
    const TWIN: &str = "9f8e7d6c-1111-4000-8000-000000000003";

    /// The list in the service's order: this computer marked, no address or activity as a
    /// dash, a name another computer sent made safe, and each ID as short as it can be while
    /// it is still the start of no other; then how to sign one out.
    #[test]
    fn the_devices_table_marks_this_computer_and_shows_ids_revoke_takes() {
        let devices = [
            device(THIS, |d| d.is_current = true),
            device(PHONE, |d| {
                d.device = "Safari on\u{1b}[2J iPhone".into();
                d.ip = None;
                d.last_active = None;
            }),
            device(TWIN, |d| d.signed_in = NOW - 300),
        ];
        assert_eq!(
            device_lines(&devices, NOW),
            [
                "DEVICE                        SIGNED IN   LAST ACTIVE  IP           ID",
                "rdx on macOS (this computer)  3 days ago  2 min ago    203.0.113.9  0a1b2c3d",
                "Safari on[2J iPhone           3 days ago  -            -            9f8e7d6c-0",
                "rdx on macOS                  5 min ago   2 min ago    203.0.113.9  9f8e7d6c-1",
                device_words::HINT,
            ]
        );
        let alone = [device(THIS, |d| d.is_current = true)];
        assert!(!device_lines(&alone, NOW).contains(&device_words::HINT.to_owned()));
        assert_eq!(device_lines(&[], NOW), [device_words::NONE]);
    }

    /// The app's rows say what the table's do, and each id is one that revoke takes.
    #[test]
    fn the_apps_rows_say_what_the_table_says_with_ids_revoke_takes() {
        let devices = [
            device(THIS, |d| d.is_current = true),
            device(PHONE, |d| {
                d.device = "Safari on\u{1b}[2J iPhone".into();
                d.ip = None;
                d.last_active = None;
            }),
            device(TWIN, |d| d.signed_in = NOW - 300),
        ];
        let rows = rows_of(&devices, NOW);
        let ids: Vec<_> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, ["0a1b2c3d", "9f8e7d6c-0", "9f8e7d6c-1"]);
        assert_eq!(rows[1].name, "Safari on[2J iPhone");
        assert_eq!(
            (rows[1].last_active.as_deref(), rows[1].ip.as_deref()),
            (None, None)
        );
        assert_eq!(rows[2].signed_in, "5 min ago");
        assert_eq!(rows[0].ip.as_deref(), Some("203.0.113.9"));
        assert_eq!(
            rows.iter().map(|row| row.is_current).collect::<Vec<_>>(),
            [true, false, false]
        );
        for row in &rows[1..] {
            let id = parse(&["revoke", &row.id]);
            assert!(
                matches!(id, Ok(Command::Revoke(Revoke::Device(_)))),
                "{}",
                row.id
            );
            assert!(chosen(&devices, &row.id).is_ok(), "{}", row.id);
        }
    }

    /// A revoke takes the one device its hex digits start, whatever its dashes and case; none,
    /// more than one, or this computer is said, and nothing is signed out.
    #[test]
    fn a_revoke_names_one_other_device_by_the_start_of_its_id() {
        let devices = [
            device(THIS, |d| d.is_current = true),
            device(PHONE, |_| {}),
            device(TWIN, |_| {}),
        ];
        assert_eq!(
            chosen(&devices, "9f8e7d6c-0").map(|d| d.id.as_str()),
            Ok(PHONE)
        );
        assert_eq!(chosen(&devices, TWIN).map(|d| d.id.as_str()), Ok(TWIN));
        // Typed without its dashes, or with them elsewhere, an ID names the same device.
        for typed in ["9f8e7d6c0", "9f8e7d6c1111", "9f8e-7d6c-1111-4"] {
            let found = if typed.contains("1111") { TWIN } else { PHONE };
            assert_eq!(
                chosen(&devices, typed).map(|d| d.id.as_str()),
                Ok(found),
                "{typed}"
            );
        }
        let upper = [device(&PHONE.to_uppercase(), |_| {})];
        assert_eq!(
            chosen(&upper, "9f8e7d6c0").map(|d| d.id.as_str()),
            Ok(PHONE.to_uppercase().as_str())
        );
        assert_eq!(
            chosen(&devices, "9f8e7d6c"),
            Err(device_words::ambiguous("9f8e7d6c"))
        );
        assert_eq!(
            chosen(&devices, "ffffffff"),
            Err(device_words::missing("ffffffff"))
        );
        assert_eq!(
            chosen(&devices, "0a1b2c3d"),
            Err(device_words::THIS_ONE.to_owned())
        );
    }

    /// What the service answers is said in the owner's words: a sign-in that ended as
    /// `rdx auth status` says it, and the count of other devices signed out with its plural.
    #[test]
    fn the_services_answers_are_said_in_the_owners_words() {
        assert_eq!(
            devices_sentence(DevicesError::Account(Lock::SignInEnded), ""),
            words::status::sign_in_ended(LOGIN)
        );
        assert_eq!(
            devices_sentence(DevicesError::Missing, "0a1b2c3d"),
            "No signed-in device 0a1b2c3d on your account."
        );
        assert_eq!(
            devices_sentence(DevicesError::Account(Lock::Unreachable), ""),
            device_words::UNREACHABLE
        );
        for (count, said) in [
            (0, "No other devices were signed in."),
            (1, "Signed out 1 other device."),
            (3, "Signed out 3 other devices."),
        ] {
            assert_eq!(device_words::others_revoked(count), said);
        }
    }
}
