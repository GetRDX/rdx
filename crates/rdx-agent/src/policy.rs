//! Which hosts an agent may connect to, and the log of what it did.
//!
//! The allowlist is read again at every question, so an edit applies to the next connect.
//! It fails closed: a missing or unreadable file allows nothing, and the refusal names the
//! file so the owner knows where to say yes. The log keeps the tool, its arguments and how
//! it ended, never what was typed, pasted, read from the clipboard or seen on the screen.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::driver::{HostDirectory, Unnamed};

const ALLOWLIST_FILE: &str = "agent-mcp.json";
const LOG_FILE: &str = "agent-mcp-log.jsonl";

/// The allowlist file inside a settings folder: the one place its name is written.
pub(crate) fn allowlist_path(settings_dir: &Path) -> PathBuf {
    settings_dir.join(ALLOWLIST_FILE)
}

pub(crate) struct Policy {
    dir: PathBuf,
}

#[derive(Deserialize)]
struct Allowlist {
    hosts: Vec<String>,
}

impl Policy {
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn allowlist_path(&self) -> PathBuf {
        allowlist_path(&self.dir)
    }

    pub(crate) fn log_path(&self) -> PathBuf {
        self.dir.join(LOG_FILE)
    }

    fn allowed_hosts(&self) -> Result<Vec<String>, String> {
        let path = self.allowlist_path();
        let text = std::fs::read_to_string(&path).map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => format!(
                "No host is allowed: {} does not exist. Name the hosts an agent may connect \
                 to there, as {{\"hosts\": [\"name\"]}}.",
                path.display()
            ),
            _ => format!(
                "No host is allowed: {} cannot be read: {error}",
                path.display()
            ),
        })?;
        let allowlist: Allowlist = serde_json::from_str(&text).map_err(|error| {
            format!(
                "No host is allowed: {} is not {{\"hosts\": [...]}}: {error}",
                path.display()
            )
        })?;
        Ok(allowlist.hosts)
    }

    /// What the session joins for `host`, as the agent wrote it: the one device `hosts` says
    /// it names, when the allowlist allows that device's row as `list_hosts` marks it. The
    /// allowlist is read first, so while it is missing or unreadable `hosts` is not asked.
    pub(crate) fn admit(&self, host: &str, hosts: &dyn HostDirectory) -> Result<String, String> {
        let entries = self.allowed_hosts()?;
        let path = self.allowlist_path();
        let path = path.display();
        let named = hosts.device(host).map_err(|unnamed| match unnamed {
            Unnamed::NoDevice => format!(
                "{host} names no host that connect can join: connect by the name or \
                 join_target that list_hosts shows for a host the hosts in {path} allow."
            ),
            Unnamed::Ambiguous => format!(
                "{host} names more than one host: connect by the join_target that list_hosts \
                 shows for the one meant, if the hosts in {path} allow it."
            ),
            Unnamed::Refused(sentence) => sentence,
        })?;
        if row_disallows_mcp(&named.row) {
            return Err(format!(
                "{host} does not allow MCP access under its Tailscale capability grant."
            ));
        }
        if is_row_allowed(&entries, &named.row) {
            return Ok(named.join);
        }
        Err(format!(
            "{host} is not allowed: add its name or join_target, as list_hosts shows them, to \
             the hosts in {path}."
        ))
    }

    /// Marks each device row with whether the allowlist allows it, by the rule `connect`
    /// admits by. Rows come as an array or as the `devices` of `rdx list --json`; anything
    /// else is left as it is. A listing that is an object also carries `allowlist`, the
    /// file's path, and `allowlist_problem` when the file allows nothing because it cannot be
    /// used.
    pub(crate) fn mark_allowed(&self, listing: &mut Value) {
        let allowed = self.allowed_hosts();
        let hosts = allowed.as_deref().unwrap_or_default();
        let rows = match listing {
            Value::Array(rows) => rows,
            Value::Object(object) => {
                object.insert(
                    "allowlist".into(),
                    Value::String(self.allowlist_path().display().to_string()),
                );
                if let Err(problem) = &allowed {
                    object.insert("allowlist_problem".into(), Value::String(problem.clone()));
                }
                match object.get_mut("devices") {
                    Some(Value::Array(rows)) => rows,
                    _ => return,
                }
            }
            _ => return,
        };
        for row in rows.iter_mut() {
            let is_allowed = is_row_allowed(hosts, row);
            if let Some(row) = row.as_object_mut() {
                row.insert("allowed".into(), Value::Bool(is_allowed));
            }
        }
    }

    /// Opens the log before a tool runs, so a tool whose call could not be logged never runs.
    pub(crate) fn open_log(&self) -> io::Result<ActionLog> {
        open_private_append(&self.log_path()).map(|file| ActionLog { file })
    }
}

fn row_disallows_mcp(row: &Value) -> bool {
    let Some(object) = row.as_object() else {
        return false;
    };
    if object.get("allow_mcp").and_then(Value::as_bool) == Some(false) {
        return true;
    }
    object
        .get("granted_policy")
        .and_then(Value::as_object)
        .and_then(|policy| policy.get("allow_mcp"))
        .and_then(Value::as_bool)
        == Some(false)
}

/// Whether an entry of the allowlist allows `row`: one that is its name exactly, case
/// included (two machines' names may differ only in case), its id, or its join target, an
/// address also when written another way. A Tailscale machine's row is allowed by each of its
/// addresses too, since the list's join target is whichever of them answered its check. Both
/// `list_hosts` and `connect` ask this, so they cannot disagree. A row with no join target
/// is never allowed: `connect` cannot join it, so `list_hosts` must not say it may.
fn is_row_allowed(entries: &[String], row: &Value) -> bool {
    if row_disallows_mcp(row) {
        return false;
    }
    let Some(row) = row.as_object() else {
        return false;
    };
    let field = |name: &str| row.get(name).and_then(Value::as_str);
    if field("join_target").is_none_or(str::is_empty) {
        return false;
    }
    let addresses: Vec<&str> = match field("source") {
        Some("tailscale") => row
            .get("addresses")
            .and_then(Value::as_array)
            .map(|addresses| addresses.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    let allows = |entry: &str| {
        field("name") == Some(entry)
            || field("id") == Some(entry)
            || field("join_target").is_some_and(|target| is_same_target(target, entry))
            || addresses
                .iter()
                .any(|address| is_same_address(address, entry))
    };
    entries
        .iter()
        .map(|entry| entry.trim())
        .filter(|entry| !entry.is_empty())
        .any(allows)
}

fn is_same_target(target: &str, entry: &str) -> bool {
    target == entry || is_same_address(target, entry)
}

/// Whether both are IP addresses, and the same one.
fn is_same_address(left: &str, right: &str) -> bool {
    match (left.parse::<IpAddr>(), right.parse::<IpAddr>()) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

pub(crate) struct ActionLog {
    file: File,
}

impl ActionLog {
    /// One line: when, which tool, its arguments without their text, and how it ended.
    pub(crate) fn record(
        &mut self,
        tool: &str,
        arguments: &Value,
        failure: Option<&str>,
    ) -> io::Result<()> {
        let time = time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .map_err(io::Error::other)?;
        let mut line = json!({
            "time": time,
            "tool": tool,
            "args": redacted(arguments),
            "outcome": if failure.is_some() { "error" } else { "ok" },
        });
        if let Some(message) = failure {
            line["message"] = Value::String(message.to_owned());
        }
        let mut bytes = serde_json::to_vec(&line).map_err(io::Error::other)?;
        bytes.push(b'\n');
        // One write per line, so lines from an interrupted call never interleave.
        self.file.write_all(&bytes)?;
        self.file.flush()
    }
}

/// `arguments` with every `text` field, at any depth, replaced by its length.
fn redacted(arguments: &Value) -> Value {
    match arguments {
        Value::Object(object) => {
            let fields: Map<String, Value> = object
                .iter()
                .map(|(key, value)| {
                    let value = if key == "text" {
                        json!({ "chars": value.as_str().map(|text| text.chars().count()) })
                    } else {
                        redacted(value)
                    };
                    (key.clone(), value)
                })
                .collect();
            Value::Object(fields)
        }
        Value::Array(items) => Value::Array(items.iter().map(redacted).collect()),
        other => other.clone(),
    }
}

#[cfg(unix)]
fn open_private_append(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    // A log made earlier by something else may be readable by others; it is not left so.
    let mode = file.metadata()?.permissions().mode();
    if mode & 0o077 != 0 {
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

#[cfg(not(unix))]
fn open_private_append(path: &Path) -> io::Result<File> {
    // The settings folder sits in the user's own profile, which only they may read.
    OpenOptions::new().create(true).append(true).open(path)
}
