//! Crash-recovery journal for Windows default recording device switching
//! (`%LOCALAPPDATA%\RDX\<channel>\virtmic-default.json`).
//!
//! Pure Rust with zero external dependencies so it compiles and runs full unit tests on every
//! platform (including macOS). Before switching default capture roles via `IPolicyConfig`, the
//! host atomically writes `{ prev_console, prev_multimedia, prev_comms, target_id, host_pid }`.
//! On clean stop OR on next startup / `rdx-startup.exe` reconciliation after a crash or
//! `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` termination, each role is restored ONLY if it still
//! points to `target_id` (never clobbering a manual device switch made by the user).

use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Filename persisted inside `<channel_dir>` (`%LOCALAPPDATA%\RDX\<channel>\`).
pub const JOURNAL_FILENAME: &str = "virtmic-default.json";
/// Current journal JSON schema version.
pub const JOURNAL_SCHEMA_VERSION: u32 = 1;
/// Maximum journal file size accepted (fail closed above this limit).
pub const MAX_JOURNAL_BYTES: usize = 16 * 1024;
/// Maximum length of a Windows Core Audio endpoint ID string.
const MAX_ENDPOINT_ID_LEN: usize = 512;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Windows Core Audio endpoint roles (`ERole` in `<mmdeviceapi.h>`).
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioRole {
    Console = 0,
    Multimedia = 1,
    Communications = 2,
}

impl AudioRole {
    pub const ALL: [Self; 3] = [Self::Console, Self::Multimedia, Self::Communications];
}

/// Snapshot of the current default capture endpoint IDs across all three Windows audio roles.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DefaultCaptureRoles {
    pub console: Option<String>,
    pub multimedia: Option<String>,
    pub comms: Option<String>,
}

impl DefaultCaptureRoles {
    pub fn get(&self, role: AudioRole) -> Option<&str> {
        match role {
            AudioRole::Console => self.console.as_deref(),
            AudioRole::Multimedia => self.multimedia.as_deref(),
            AudioRole::Communications => self.comms.as_deref(),
        }
    }
}

/// On-disk journal record persisted before switching Windows' default recording endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DefaultMicJournal {
    pub prev_console: Option<String>,
    pub prev_multimedia: Option<String>,
    pub prev_comms: Option<String>,
    pub target_id: String,
    pub host_pid: u32,
    /// Process creation FILETIME (`GetProcessTimes`, 100 ns ticks since 1601) used to detect
    /// Windows PID reuse during orphan reconciliation. Optional for backward compatibility.
    pub host_creation_time: Option<u64>,
}

impl DefaultMicJournal {
    /// Builds a journal for switching default capture roles to `target_id`, preserving prior
    /// endpoint IDs from `existing` for any role already pointing to `target_id`.
    pub fn for_switch(
        current: DefaultCaptureRoles,
        existing: Option<&Self>,
        target_id: &str,
        host_pid: u32,
        host_creation_time: Option<u64>,
    ) -> Self {
        let pick_prev = |cur: Option<String>, role: AudioRole| -> Option<String> {
            cur.filter(|id| id != target_id).or_else(|| {
                existing
                    .and_then(|j| j.previous_for(role))
                    .filter(|id| *id != target_id)
                    .map(str::to_string)
            })
        };
        Self {
            prev_console: pick_prev(current.console, AudioRole::Console),
            prev_multimedia: pick_prev(current.multimedia, AudioRole::Multimedia),
            prev_comms: pick_prev(current.comms, AudioRole::Communications),
            target_id: target_id.to_string(),
            host_pid,
            host_creation_time,
        }
    }

    pub fn previous_for(&self, role: AudioRole) -> Option<&str> {
        match role {
            AudioRole::Console => self.prev_console.as_deref(),
            AudioRole::Multimedia => self.prev_multimedia.as_deref(),
            AudioRole::Communications => self.prev_comms.as_deref(),
        }
    }

    /// Serializes this journal to canonical JSON (`schema_version = 1`).
    pub fn to_json(&self) -> Result<String, JournalError> {
        validate_endpoint_id(&self.target_id)?;
        if self.host_pid == 0 {
            return Err(JournalError::InvalidData("host_pid must be non-zero"));
        }
        if self.host_creation_time == Some(0) {
            return Err(JournalError::InvalidData(
                "host_creation_time must be non-zero",
            ));
        }
        for role in AudioRole::ALL {
            if let Some(id) = self.previous_for(role) {
                validate_endpoint_id(id)?;
            }
        }
        let mut out = String::with_capacity(288);
        out.push_str("{\"schema_version\":");
        out.push_str(&JOURNAL_SCHEMA_VERSION.to_string());
        out.push_str(",\"prev_console\":");
        push_json_opt_str(&mut out, self.prev_console.as_deref());
        out.push_str(",\"prev_multimedia\":");
        push_json_opt_str(&mut out, self.prev_multimedia.as_deref());
        out.push_str(",\"prev_comms\":");
        push_json_opt_str(&mut out, self.prev_comms.as_deref());
        out.push_str(",\"target_id\":");
        push_json_str(&mut out, &self.target_id);
        out.push_str(",\"host_pid\":");
        out.push_str(&self.host_pid.to_string());
        if let Some(creation_time) = self.host_creation_time {
            out.push_str(",\"host_creation_time\":");
            out.push_str(&creation_time.to_string());
        }
        out.push_str("}\n");
        Ok(out)
    }

    /// Strictly parses JSON, failing closed on any unknown key, duplicate key, wrong schema
    /// version, malformed syntax, invalid endpoint ID, or oversized payload.
    pub fn from_json(raw: &str) -> Result<Self, JournalError> {
        if raw.len() > MAX_JOURNAL_BYTES {
            return Err(JournalError::InvalidData("journal exceeds size bound"));
        }
        let mut parser = JsonParser::new(raw.as_bytes());
        parser.expect_byte(b'{')?;

        let mut schema_version: Option<u32> = None;
        let mut prev_console: Option<Option<String>> = None;
        let mut prev_multimedia: Option<Option<String>> = None;
        let mut prev_comms: Option<Option<String>> = None;
        let mut target_id: Option<String> = None;
        let mut host_pid: Option<u32> = None;
        let mut host_creation_time: Option<Option<u64>> = None;

        parser.skip_ws();
        if parser.peek() == Some(b'}') {
            return Err(JournalError::InvalidData("empty journal object"));
        }
        loop {
            let key = parser.parse_string()?;
            parser.expect_byte(b':')?;
            match key.as_str() {
                "schema_version" => {
                    if schema_version.is_some() {
                        return Err(JournalError::InvalidData("duplicate schema_version"));
                    }
                    schema_version = Some(parser.parse_u32()?);
                }
                "prev_console" => {
                    if prev_console.is_some() {
                        return Err(JournalError::InvalidData("duplicate prev_console"));
                    }
                    prev_console = Some(parser.parse_opt_string()?);
                }
                "prev_multimedia" => {
                    if prev_multimedia.is_some() {
                        return Err(JournalError::InvalidData("duplicate prev_multimedia"));
                    }
                    prev_multimedia = Some(parser.parse_opt_string()?);
                }
                "prev_comms" => {
                    if prev_comms.is_some() {
                        return Err(JournalError::InvalidData("duplicate prev_comms"));
                    }
                    prev_comms = Some(parser.parse_opt_string()?);
                }
                "target_id" => {
                    if target_id.is_some() {
                        return Err(JournalError::InvalidData("duplicate target_id"));
                    }
                    target_id = Some(parser.parse_string()?);
                }
                "host_pid" => {
                    if host_pid.is_some() {
                        return Err(JournalError::InvalidData("duplicate host_pid"));
                    }
                    host_pid = Some(parser.parse_u32()?);
                }
                "host_creation_time" => {
                    if host_creation_time.is_some() {
                        return Err(JournalError::InvalidData("duplicate host_creation_time"));
                    }
                    host_creation_time = Some(parser.parse_opt_u64()?);
                }
                _ => return Err(JournalError::InvalidData("unknown journal field")),
            }
            parser.skip_ws();
            match parser.peek() {
                Some(b',') => {
                    parser.advance();
                }
                Some(b'}') => {
                    parser.advance();
                    break;
                }
                _ => return Err(JournalError::InvalidData("expected ',' or '}'")),
            }
        }
        parser.skip_ws();
        if !parser.is_eof() {
            return Err(JournalError::InvalidData("trailing characters after JSON"));
        }

        if schema_version != Some(JOURNAL_SCHEMA_VERSION) {
            return Err(JournalError::InvalidData("unsupported schema_version"));
        }
        let target_id = target_id.ok_or(JournalError::InvalidData("missing target_id"))?;
        validate_endpoint_id(&target_id)?;
        let host_pid = host_pid.ok_or(JournalError::InvalidData("missing host_pid"))?;
        if host_pid == 0 {
            return Err(JournalError::InvalidData("host_pid must be non-zero"));
        }
        let host_creation_time = host_creation_time.flatten();
        if host_creation_time == Some(0) {
            return Err(JournalError::InvalidData(
                "host_creation_time must be non-zero",
            ));
        }
        let prev_console = prev_console.ok_or(JournalError::InvalidData("missing prev_console"))?;
        let prev_multimedia =
            prev_multimedia.ok_or(JournalError::InvalidData("missing prev_multimedia"))?;
        let prev_comms = prev_comms.ok_or(JournalError::InvalidData("missing prev_comms"))?;
        for id in [&prev_console, &prev_multimedia, &prev_comms]
            .into_iter()
            .flatten()
        {
            validate_endpoint_id(id)?;
        }

        Ok(Self {
            prev_console,
            prev_multimedia,
            prev_comms,
            target_id,
            host_pid,
            host_creation_time,
        })
    }
}

/// Errors encountered while reading, parsing, or persisting the journal.
#[derive(Debug)]
pub enum JournalError {
    Io(io::Error),
    InvalidData(&'static str),
}

impl fmt::Display for JournalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "virtual mic journal I/O error: {err}"),
            Self::InvalidData(msg) => write!(f, "virtual mic journal invalid: {msg}"),
        }
    }
}

impl std::error::Error for JournalError {}

impl From<io::Error> for JournalError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Platform boundary used by [`reconcile_orphaned_default_mic_with`] so both the real Win32 COM
/// implementation and portable macOS/Linux unit tests execute the exact same reconciliation logic.
pub trait DefaultEndpointOps {
    fn current_capture_defaults(&mut self) -> DefaultCaptureRoles;
    fn set_default_capture(&mut self, role: AudioRole, endpoint_id: &str) -> Result<(), i32>;
    /// Returns `true` ONLY when `pid` is still running AND matches `expected_creation_time`
    /// (when provided) or an RDX host image (for legacy journals without a creation timestamp).
    fn is_pid_alive(&self, pid: u32, expected_creation_time: Option<u64>) -> bool;
}

/// Outcome of reconciling `<channel_dir>/virtmic-default.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReconcileOutcome {
    /// No journal file was present.
    NoJournal,
    /// Journal belongs to a still-running `rdx-host.exe` process; left untouched.
    OwnerStillRunning { host_pid: u32 },
    /// Journal existed for a dead/previous host and was processed and removed.
    Reconciled {
        restored_roles: Vec<AudioRole>,
        failed_roles: Vec<(AudioRole, i32)>,
        skipped_manual_switch_roles: Vec<AudioRole>,
    },
    /// Journal file was corrupt/unreadable; removed fail-closed without mutating audio devices.
    CorruptJournalRemoved,
}

/// Returns the channel directory `%LOCALAPPDATA%\RDX\<channel>` on Windows (or `None` if
/// `LOCALAPPDATA` is unset or `channel` is invalid).
pub fn default_channel_dir(channel: &str) -> Option<PathBuf> {
    if channel.is_empty()
        || !channel
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    let local_app_data = std::env::var_os("LOCALAPPDATA")?;
    if local_app_data.is_empty() {
        return None;
    }
    Some(PathBuf::from(local_app_data).join("RDX").join(channel))
}

/// Full path of the journal file inside `channel_dir`.
pub fn journal_path(channel_dir: &Path) -> PathBuf {
    channel_dir.join(JOURNAL_FILENAME)
}

/// Atomically persists `journal` to `<channel_dir>/virtmic-default.json`.
pub fn save_journal(
    channel_dir: &Path,
    journal: &DefaultMicJournal,
) -> Result<PathBuf, JournalError> {
    let encoded = journal.to_json()?;
    fs::create_dir_all(channel_dir)?;
    let target = journal_path(channel_dir);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = channel_dir.join(format!(
        "{JOURNAL_FILENAME}.tmp.{}.{seq}",
        std::process::id()
    ));

    let write_res = (|| -> io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(encoded.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, &target)?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(JournalError::Io(err));
    }
    Ok(target)
}

/// Loads and strictly validates `<channel_dir>/virtmic-default.json`. Returns `Ok(None)` if the
/// file does not exist, and `Err(JournalError::InvalidData(_))` on symlink, oversize, or corrupt JSON.
pub fn load_journal(channel_dir: &Path) -> Result<Option<DefaultMicJournal>, JournalError> {
    let path = journal_path(channel_dir);
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(JournalError::Io(err)),
    };
    if !meta.file_type().is_file() {
        return Err(JournalError::InvalidData(
            "journal path is not a regular file",
        ));
    }
    if meta.len() > MAX_JOURNAL_BYTES as u64 {
        return Err(JournalError::InvalidData("journal exceeds size bound"));
    }
    let raw = fs::read_to_string(&path)?;
    DefaultMicJournal::from_json(&raw).map(Some)
}

/// Removes `<channel_dir>/virtmic-default.json` if present (ignores `NotFound`).
pub fn remove_journal(channel_dir: &Path) -> io::Result<()> {
    match fs::remove_file(journal_path(channel_dir)) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Pure selective-restore planner: returns `(role, previous_endpoint_id)` pairs ONLY for roles
/// whose current default capture endpoint still matches `journal.target_id` and whose saved
/// previous ID is distinct from `journal.target_id`.
pub fn plan_selective_restore(
    journal: &DefaultMicJournal,
    current: &DefaultCaptureRoles,
) -> Vec<(AudioRole, String)> {
    let mut actions = Vec::new();
    for role in AudioRole::ALL {
        if current.get(role) != Some(journal.target_id.as_str()) {
            continue;
        }
        if let Some(prev) = journal.previous_for(role) {
            if prev != journal.target_id {
                actions.push((role, prev.to_string()));
            }
        }
    }
    actions
}

/// Applies selective restore for a live session teardown (owned by this process) and removes the
/// journal file when `channel_dir` is `Some`.
pub fn restore_and_clear_with(
    channel_dir: Option<&Path>,
    journal: &DefaultMicJournal,
    ops: &mut impl DefaultEndpointOps,
) -> (Vec<AudioRole>, Vec<(AudioRole, i32)>) {
    let current = ops.current_capture_defaults();
    let actions = plan_selective_restore(journal, &current);
    let mut restored = Vec::new();
    let mut failed = Vec::new();
    for (role, prev_id) in actions {
        match ops.set_default_capture(role, &prev_id) {
            Ok(()) => restored.push(role),
            Err(hr) => failed.push((role, hr)),
        }
    }
    if let Some(dir) = channel_dir {
        let _ = remove_journal(dir);
    }
    (restored, failed)
}

/// Reconciles an orphaned `<channel_dir>/virtmic-default.json` journal left behind by a crashed
/// or job-terminated `rdx-host.exe` using `ops`.
pub fn reconcile_orphaned_default_mic_with(
    channel_dir: &Path,
    ops: &mut impl DefaultEndpointOps,
) -> Result<ReconcileOutcome, JournalError> {
    let journal = match load_journal(channel_dir) {
        Ok(Some(j)) => j,
        Ok(None) => return Ok(ReconcileOutcome::NoJournal),
        Err(JournalError::InvalidData(_)) => {
            let _ = remove_journal(channel_dir);
            return Ok(ReconcileOutcome::CorruptJournalRemoved);
        }
        Err(err) => return Err(err),
    };

    let owner_alive = match journal.host_creation_time {
        Some(ct) => ops.is_pid_alive(journal.host_pid, Some(ct)),
        None => journal.host_pid != std::process::id() && ops.is_pid_alive(journal.host_pid, None),
    };
    if owner_alive {
        return Ok(ReconcileOutcome::OwnerStillRunning {
            host_pid: journal.host_pid,
        });
    }

    let current = ops.current_capture_defaults();
    let actions = plan_selective_restore(&journal, &current);
    let mut restored_roles = Vec::new();
    let mut failed_roles = Vec::new();
    let mut skipped_manual_switch_roles = Vec::new();

    for role in AudioRole::ALL {
        if current.get(role) != Some(journal.target_id.as_str()) {
            skipped_manual_switch_roles.push(role);
        }
    }
    for (role, prev_id) in actions {
        match ops.set_default_capture(role, &prev_id) {
            Ok(()) => restored_roles.push(role),
            Err(hr) => failed_roles.push((role, hr)),
        }
    }

    let _ = remove_journal(channel_dir);
    Ok(ReconcileOutcome::Reconciled {
        restored_roles,
        failed_roles,
        skipped_manual_switch_roles,
    })
}

/// Startup reconciliation entrypoint for `rdx-startup.exe` and `rdx-host.exe`.
///
/// Reads `<channel_dir>/virtmic-default.json`, verifies the previous host PID is no longer alive,
/// selectively restores any default capture role still pointing to `target_id` via best-effort
/// `IPolicyConfig::SetDefaultEndpoint`, and removes the journal.
pub fn reconcile_orphaned_default_mic(
    channel_dir: &Path,
) -> Result<ReconcileOutcome, JournalError> {
    #[cfg(windows)]
    {
        let mut ops = super::win32::Win32DefaultEndpointOps::new();
        reconcile_orphaned_default_mic_with(channel_dir, &mut ops)
    }
    #[cfg(not(windows))]
    {
        // On non-Windows builds (e.g. cross-platform tests), fail closed without mutating host state.
        match load_journal(channel_dir) {
            Ok(None) => Ok(ReconcileOutcome::NoJournal),
            Ok(Some(_)) => Err(JournalError::InvalidData(
                "Windows endpoint reconciliation requires Windows",
            )),
            Err(JournalError::InvalidData(_)) => {
                let _ = remove_journal(channel_dir);
                Ok(ReconcileOutcome::CorruptJournalRemoved)
            }
            Err(err) => Err(err),
        }
    }
}

// ---- Strict, zero-dependency JSON helpers ----

fn validate_endpoint_id(id: &str) -> Result<(), JournalError> {
    if id.is_empty() || id.len() > MAX_ENDPOINT_ID_LEN || id.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(JournalError::InvalidData("invalid endpoint ID"));
    }
    Ok(())
}

fn push_json_opt_str(out: &mut String, value: Option<&str>) {
    match value {
        Some(s) => push_json_str(out, s),
        None => out.push_str("null"),
    }
}

fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn advance(&mut self) {
        self.pos += 1;
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn expect_byte(&mut self, expected: u8) -> Result<(), JournalError> {
        self.skip_ws();
        if self.peek() == Some(expected) {
            self.pos += 1;
            Ok(())
        } else {
            Err(JournalError::InvalidData("unexpected JSON token"))
        }
    }

    fn parse_opt_string(&mut self) -> Result<Option<String>, JournalError> {
        self.skip_ws();
        if self.bytes[self.pos..].starts_with(b"null") {
            self.pos += 4;
            return Ok(None);
        }
        self.parse_string().map(Some)
    }

    fn parse_string(&mut self) -> Result<String, JournalError> {
        self.skip_ws();
        if self.peek() != Some(b'"') {
            return Err(JournalError::InvalidData("expected JSON string"));
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b'"' => {
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.pos += 1;
                    let esc = self
                        .peek()
                        .ok_or(JournalError::InvalidData("unterminated escape"))?;
                    match esc {
                        b'"' => {
                            out.push('"');
                            self.pos += 1;
                        }
                        b'\\' => {
                            out.push('\\');
                            self.pos += 1;
                        }
                        b'/' => {
                            out.push('/');
                            self.pos += 1;
                        }
                        b'n' => {
                            out.push('\n');
                            self.pos += 1;
                        }
                        b'r' => {
                            out.push('\r');
                            self.pos += 1;
                        }
                        b't' => {
                            out.push('\t');
                            self.pos += 1;
                        }
                        b'u' => {
                            self.pos += 1;
                            let hex = self
                                .bytes
                                .get(self.pos..self.pos + 4)
                                .ok_or(JournalError::InvalidData("truncated \\u escape"))?;
                            let hex_str = std::str::from_utf8(hex)
                                .map_err(|_| JournalError::InvalidData("invalid UTF-8"))?;
                            let code = u32::from_str_radix(hex_str, 16)
                                .map_err(|_| JournalError::InvalidData("invalid \\u hex"))?;
                            let ch = char::from_u32(code)
                                .ok_or(JournalError::InvalidData("invalid Unicode scalar"))?;
                            out.push(ch);
                            self.pos += 4;
                        }
                        _ => return Err(JournalError::InvalidData("unsupported escape sequence")),
                    }
                }
                b if b < 0x20 => {
                    return Err(JournalError::InvalidData("unescaped control character"))
                }
                _ => {
                    let s = std::str::from_utf8(&self.bytes[self.pos..])
                        .map_err(|_| JournalError::InvalidData("invalid UTF-8"))?;
                    let ch = s
                        .chars()
                        .next()
                        .ok_or(JournalError::InvalidData("unexpected EOF"))?;
                    out.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
        }
        Err(JournalError::InvalidData("unterminated JSON string"))
    }

    fn parse_u32(&mut self) -> Result<u32, JournalError> {
        let val = self.parse_u64()?;
        u32::try_from(val).map_err(|_| JournalError::InvalidData("integer out of u32 range"))
    }

    fn parse_opt_u64(&mut self) -> Result<Option<u64>, JournalError> {
        self.skip_ws();
        if self.bytes[self.pos..].starts_with(b"null") {
            self.pos += 4;
            return Ok(None);
        }
        self.parse_u64().map(Some)
    }

    fn parse_u64(&mut self) -> Result<u64, JournalError> {
        self.skip_ws();
        let start = self.pos;
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
            self.pos += 1;
        }
        if self.pos == start {
            return Err(JournalError::InvalidData("expected unsigned integer"));
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| JournalError::InvalidData("invalid integer UTF-8"))?;
        if s.len() > 1 && s.starts_with('0') {
            return Err(JournalError::InvalidData("leading zero in JSON integer"));
        }
        s.parse::<u64>()
            .map_err(|_| JournalError::InvalidData("integer out of u64 range"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_channel_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rdx-win-virtmic-journal-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    struct FakeOps {
        current: DefaultCaptureRoles,
        /// Live processes represented as `(pid, creation_time)`.
        alive_procs: Vec<(u32, u64)>,
        fail_role: Option<(AudioRole, i32)>,
        applied: Vec<(AudioRole, String)>,
    }

    impl DefaultEndpointOps for FakeOps {
        fn current_capture_defaults(&mut self) -> DefaultCaptureRoles {
            self.current.clone()
        }

        fn set_default_capture(&mut self, role: AudioRole, endpoint_id: &str) -> Result<(), i32> {
            if let Some((r, hr)) = self.fail_role {
                if r == role {
                    return Err(hr);
                }
            }
            self.applied.push((role, endpoint_id.to_string()));
            match role {
                AudioRole::Console => self.current.console = Some(endpoint_id.to_string()),
                AudioRole::Multimedia => self.current.multimedia = Some(endpoint_id.to_string()),
                AudioRole::Communications => self.current.comms = Some(endpoint_id.to_string()),
            }
            Ok(())
        }

        fn is_pid_alive(&self, pid: u32, expected_creation_time: Option<u64>) -> bool {
            self.alive_procs
                .iter()
                .any(|&(p, ct)| p == pid && expected_creation_time.is_none_or(|exp| exp == ct))
        }
    }

    /// Protects atomic save/load round-trip (including `host_creation_time` + backward-compatible
    /// legacy JSON without it, real Windows endpoint ID syntax, and `for_switch` preservation)
    /// and fail-closed rejection of corrupt, truncated, unknown-schema, or oversized files.
    #[test]
    fn journal_atomic_round_trip_and_fail_closed_parsing() {
        let dir = temp_channel_dir("roundtrip");
        let original = DefaultMicJournal {
            prev_console: Some(r"{0.0.1.00000000}.{11111111-2222-3333-4444-555555555555}".into()),
            prev_multimedia: Some(
                r"{0.0.1.00000000}.{aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee}".into(),
            ),
            prev_comms: None,
            target_id: r"{0.0.1.00000000}.{99999999-8888-7777-6666-555555555555}".into(),
            host_pid: 4242,
            host_creation_time: Some(133_800_000_000_000_000),
        };

        let path = save_journal(&dir, &original).expect("atomic save");
        assert!(path.ends_with(JOURNAL_FILENAME));
        assert_eq!(load_journal(&dir).expect("load"), Some(original.clone()));

        // Backward compatibility: legacy journal without `host_creation_time` parses cleanly.
        let legacy_json = r#"{"schema_version":1,"prev_console":"c","prev_multimedia":null,"prev_comms":null,"target_id":"t","host_pid":4242}"#;
        let legacy = DefaultMicJournal::from_json(legacy_json).expect("legacy parse");
        assert_eq!(legacy.host_creation_time, None);
        assert_eq!(legacy.host_pid, 4242);

        // `for_switch` preserves prior endpoints from an existing journal when current == target_id.
        let preserved = DefaultMicJournal::for_switch(
            DefaultCaptureRoles {
                console: Some(original.target_id.clone()),
                multimedia: Some(r"{0.0.1.00000000}.{new-mic}".into()),
                comms: Some(original.target_id.clone()),
            },
            Some(&original),
            &original.target_id,
            9001,
            Some(133_900_000_000_000_000),
        );
        assert_eq!(preserved.prev_console, original.prev_console);
        assert_eq!(
            preserved.prev_multimedia.as_deref(),
            Some(r"{0.0.1.00000000}.{new-mic}")
        );
        assert_eq!(preserved.prev_comms, None);

        // Overwriting atomically replaces existing journal without leftover .tmp files.
        let updated = DefaultMicJournal {
            host_pid: 9001,
            ..original
        };
        save_journal(&dir, &updated).expect("atomic overwrite");
        assert_eq!(load_journal(&dir).expect("load updated"), Some(updated));
        let leftover_tmps = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .count();
        assert_eq!(leftover_tmps, 0);

        // Corrupt / malformed / unknown schema / zero creation time / oversized payloads fail closed.
        for bad in [
            "{}",
            "not json at all",
            r#"{"schema_version":2,"prev_console":null,"prev_multimedia":null,"prev_comms":null,"target_id":"x","host_pid":1}"#,
            r#"{"schema_version":1,"prev_console":null,"prev_multimedia":null,"prev_comms":null,"target_id":"","host_pid":1}"#,
            r#"{"schema_version":1,"prev_console":null,"prev_multimedia":null,"prev_comms":null,"target_id":"x","host_pid":0}"#,
            r#"{"schema_version":1,"prev_console":null,"prev_multimedia":null,"prev_comms":null,"target_id":"x","host_pid":1,"host_creation_time":0}"#,
            r#"{"schema_version":1,"prev_console":null,"prev_multimedia":null,"prev_comms":null,"target_id":"x","host_pid":1,"extra":1}"#,
            r#"{"schema_version":1,"prev_console":null,"prev_multimedia":null,"prev_comms":null,"target_id":"x","host_pid":1} trailing"#,
        ] {
            assert!(
                DefaultMicJournal::from_json(bad).is_err(),
                "expected fail-closed rejection for: {bad}"
            );
        }

        // Oversized journal on disk fails closed and is cleaned up during reconciliation.
        fs::write(journal_path(&dir), "a".repeat(MAX_JOURNAL_BYTES + 1)).unwrap();
        assert!(load_journal(&dir).is_err());
        let mut ops = FakeOps {
            current: DefaultCaptureRoles::default(),
            alive_procs: vec![],
            fail_role: None,
            applied: vec![],
        };
        assert_eq!(
            reconcile_orphaned_default_mic_with(&dir, &mut ops).unwrap(),
            ReconcileOutcome::CorruptJournalRemoved
        );
        assert!(!journal_path(&dir).exists());
        assert!(ops.applied.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    /// Protects selective restoration: restores ONLY roles still pointing to `target_id`, never
    /// clobbers a role manually switched by the user, skips journals owned by a live host PID
    /// with matching creation time, reconciles when PID was reused (mismatched creation time),
    /// and tolerates partial `IPolicyConfig` failures while removing the orphaned journal.
    #[test]
    fn reconcile_restores_only_roles_still_on_target_and_respects_live_owner() {
        let dir = temp_channel_dir("reconcile");
        let target = "{0.0.1.00000000}.{rdx-virtmic}";
        let real_mic = "{0.0.1.00000000}.{real-usb-mic}";
        let user_headset = "{0.0.1.00000000}.{user-bt-headset}";

        // Use a PID distinct from this test process.
        let crashed_pid = std::process::id().wrapping_add(1000).max(1);
        let original_ct = 133_800_000_000_000_000u64;
        let journal = DefaultMicJournal {
            prev_console: Some(real_mic.into()),
            prev_multimedia: Some(real_mic.into()),
            prev_comms: Some(real_mic.into()),
            target_id: target.into(),
            host_pid: crashed_pid,
            host_creation_time: Some(original_ct),
        };
        save_journal(&dir, &journal).unwrap();

        // While owner PID is alive with matching creation time, leave endpoints & journal untouched.
        let mut live_ops = FakeOps {
            current: DefaultCaptureRoles {
                console: Some(target.into()),
                multimedia: Some(user_headset.into()),
                comms: Some(target.into()),
            },
            alive_procs: vec![(crashed_pid, original_ct)],
            fail_role: None,
            applied: vec![],
        };
        assert_eq!(
            reconcile_orphaned_default_mic_with(&dir, &mut live_ops).unwrap(),
            ReconcileOutcome::OwnerStillRunning {
                host_pid: crashed_pid
            }
        );
        assert!(journal_path(&dir).exists());
        assert!(live_ops.applied.is_empty());

        // When the same PID is alive with a DIFFERENT creation time (PID reused after crash/reboot),
        // reconciliation MUST proceed: Console is restored, Multimedia (user_headset) is untouched,
        // and Comms fails best-effort IPolicyConfig without blocking cleanup.
        let mut reused_pid_ops = FakeOps {
            current: DefaultCaptureRoles {
                console: Some(target.into()),
                multimedia: Some(user_headset.into()),
                comms: Some(target.into()),
            },
            alive_procs: vec![(crashed_pid, original_ct + 99_999)],
            fail_role: Some((AudioRole::Communications, -2147221164)), // REGDB_E_CLASSNOTREG
            applied: vec![],
        };
        assert_eq!(
            reconcile_orphaned_default_mic_with(&dir, &mut reused_pid_ops).unwrap(),
            ReconcileOutcome::Reconciled {
                restored_roles: vec![AudioRole::Console],
                failed_roles: vec![(AudioRole::Communications, -2147221164)],
                skipped_manual_switch_roles: vec![AudioRole::Multimedia],
            }
        );
        assert_eq!(
            reused_pid_ops.applied,
            vec![(AudioRole::Console, real_mic.into())]
        );
        assert_eq!(
            reused_pid_ops.current.multimedia.as_deref(),
            Some(user_headset),
            "manual user switch must never be overwritten"
        );
        assert!(!journal_path(&dir).exists());

        // Second call with no journal returns NoJournal.
        assert_eq!(
            reconcile_orphaned_default_mic_with(&dir, &mut reused_pid_ops).unwrap(),
            ReconcileOutcome::NoJournal
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
