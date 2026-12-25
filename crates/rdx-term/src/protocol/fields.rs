//! Field validators for `parse_request`, ported from `tmuxProtocolV2.ts`. Each refusal names
//! the field the way the Node helper does, and carries the request's id.

use serde_json::{Map, Value};

use super::bytes::decode_canonical;
use super::ids::{is_pane_id, is_tab_id, is_workspace_id};
use super::limits::{
    IDENTIFIER_CHARS, MAX_INPUT_BYTES, MAX_PATH_BYTES, MAX_SPLIT_PERCENT, MAX_TITLE_BYTES,
    MAX_TMUX_ID_BYTES, MIN_SPLIT_PERCENT,
};
use super::requests::{Direction, Layout, Split};
use super::text::{has_control, is_blank};
use super::{ErrorCode, ProtocolError};

/// The largest integer JavaScript represents exactly (`Number.MAX_SAFE_INTEGER`).
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// The fields of one request object, with its id for every refusal.
pub(super) struct Fields<'a> {
    object: &'a Map<String, Value>,
    request_id: &'a str,
}

impl<'a> Fields<'a> {
    pub(super) fn new(object: &'a Map<String, Value>, request_id: &'a str) -> Self {
        Self { object, request_id }
    }

    pub(super) fn request_id(&self) -> &'a str {
        self.request_id
    }

    pub(super) fn invalid(&self, message: impl Into<String>) -> ProtocolError {
        ProtocolError::for_request(ErrorCode::InvalidRequest, message, Some(self.request_id))
    }

    fn get(&self, field: &str) -> Option<&'a Value> {
        self.object.get(field)
    }

    fn has(&self, field: &str) -> bool {
        self.object.contains_key(field)
    }

    /// Refuses any field outside the envelope and `fields` (`assertExactRequestFields`).
    pub(super) fn only(&self, fields: &[&str]) -> Result<(), ProtocolError> {
        const ENVELOPE: [&str; 4] = ["protocol", "version", "type", "request_id"];
        match self
            .object
            .keys()
            .find(|key| !ENVELOPE.contains(&key.as_str()) && !fields.contains(&key.as_str()))
        {
            Some(unexpected) => {
                Err(self.invalid(format!("unexpected request field: {unexpected}")))
            }
            None => Ok(()),
        }
    }

    fn string(&self, field: &str, maximum_bytes: usize) -> Result<String, ProtocolError> {
        required_string(self.get(field), maximum_bytes)
            .ok_or_else(|| self.invalid(format!("{field} is invalid")))
    }

    fn base64url_identifier(&self, field: &str) -> Result<String, ProtocolError> {
        let value = self.string(field, IDENTIFIER_CHARS)?;
        if !is_base64url_identifier(&value) {
            return Err(self.invalid(format!("{field} must be a 256-bit base64url identifier")));
        }
        Ok(value)
    }

    pub(super) fn epoch(&self) -> Result<String, ProtocolError> {
        self.base64url_identifier("server_epoch")
    }

    pub(super) fn subscription(&self) -> Result<String, ProtocolError> {
        self.base64url_identifier("subscription_id")
    }

    fn exact_id(
        &self,
        field: &str,
        is_exact: fn(&str) -> bool,
        kind: &str,
    ) -> Result<String, ProtocolError> {
        let value = self.string(field, MAX_TMUX_ID_BYTES)?;
        if !is_exact(&value) {
            return Err(self.invalid(format!("{field} must be an exact tmux {kind} ID")));
        }
        Ok(value)
    }

    pub(super) fn workspace(&self, field: &str) -> Result<String, ProtocolError> {
        self.exact_id(field, is_workspace_id, "session")
    }

    pub(super) fn tab(&self, field: &str) -> Result<String, ProtocolError> {
        self.exact_id(field, is_tab_id, "window")
    }

    pub(super) fn pane(&self, field: &str) -> Result<String, ProtocolError> {
        self.exact_id(field, is_pane_id, "pane")
    }

    pub(super) fn optional_pane(&self, field: &str) -> Result<Option<String>, ProtocolError> {
        self.optional(field, |fields| fields.pane(field))
    }

    pub(super) fn title(&self) -> Result<String, ProtocolError> {
        let value = self.string("title", MAX_TITLE_BYTES)?;
        if is_blank(&value) || has_control(&value) {
            return Err(self.invalid("title must be nonempty and contain no control characters"));
        }
        Ok(value)
    }

    pub(super) fn optional_title(&self) -> Result<Option<String>, ProtocolError> {
        self.optional("title", Self::title)
    }

    /// An absolute path, or `~` or `~/...` expanded against `home` and normalised as Node's
    /// `path.resolve` does. An absolute path is taken as written.
    pub(super) fn optional_cwd(&self, home: &str) -> Result<Option<String>, ProtocolError> {
        self.optional("cwd", |fields| {
            let value = fields.string("cwd", MAX_PATH_BYTES)?;
            let is_home_relative = |rest: &str| rest.is_empty() || rest.starts_with('/');
            let expanded = match value.strip_prefix('~') {
                Some(rest) if is_home_relative(rest) && home.starts_with('/') => {
                    resolve(home, rest)
                }
                _ => value,
            };
            if !expanded.starts_with('/')
                || expanded.len() > MAX_PATH_BYTES
                || has_control(&expanded)
            {
                return Err(fields.invalid(
                    "cwd must be an absolute or home-relative path without control characters",
                ));
            }
            Ok(expanded)
        })
    }

    pub(super) fn data(&self) -> Result<Vec<u8>, ProtocolError> {
        const MAX_ENCODED_CHARS: usize = MAX_INPUT_BYTES.div_ceil(3) * 4;
        let refusal =
            || self.invalid("data must be nonempty canonical base64 within the input limit");
        let text = match self.get("data") {
            Some(Value::String(text)) if !text.is_empty() && text.len() <= MAX_ENCODED_CHARS => {
                text
            }
            _ => return Err(refusal()),
        };
        match decode_canonical(text) {
            Some(decoded) if !decoded.is_empty() && decoded.len() <= MAX_INPUT_BYTES => Ok(decoded),
            _ => Err(refusal()),
        }
    }

    pub(super) fn integer(
        &self,
        field: &str,
        minimum: u32,
        maximum: u32,
    ) -> Result<u32, ProtocolError> {
        safe_integer(self.get(field))
            .filter(|value| (f64::from(minimum)..=f64::from(maximum)).contains(value))
            .map(|value| value as u32)
            .ok_or_else(|| {
                self.invalid(format!(
                    "{field} must be an integer from {minimum} through {maximum}"
                ))
            })
    }

    pub(super) fn optional_integer(
        &self,
        field: &str,
        minimum: u32,
        maximum: u32,
    ) -> Result<Option<u32>, ProtocolError> {
        self.optional(field, |fields| fields.integer(field, minimum, maximum))
    }

    pub(super) fn dimension(&self, field: &str) -> Result<u32, ProtocolError> {
        self.integer(field, 1, super::limits::MAX_DIMENSION)
    }

    pub(super) fn optional_split_percent(&self) -> Result<Option<u32>, ProtocolError> {
        self.optional_integer("split_percent", MIN_SPLIT_PERCENT, MAX_SPLIT_PERCENT)
    }

    pub(super) fn boolean(&self, field: &str) -> Result<bool, ProtocolError> {
        match self.get(field) {
            Some(Value::Bool(value)) => Ok(*value),
            _ => Err(self.invalid(format!("{field} must be a boolean"))),
        }
    }

    pub(super) fn optional_boolean(&self, field: &str) -> Result<Option<bool>, ProtocolError> {
        self.optional(field, |fields| fields.boolean(field))
    }

    pub(super) fn direction(&self) -> Result<Direction, ProtocolError> {
        match self.get("direction").and_then(Value::as_str) {
            Some("left") => Ok(Direction::Left),
            Some("right") => Ok(Direction::Right),
            Some("up") => Ok(Direction::Up),
            Some("down") => Ok(Direction::Down),
            _ => Err(self.invalid("direction must be left, right, up, or down")),
        }
    }

    pub(super) fn split(&self) -> Result<Split, ProtocolError> {
        match self.get("split").and_then(Value::as_str) {
            Some("horizontal") => Ok(Split::Horizontal),
            Some("vertical") => Ok(Split::Vertical),
            _ => Err(self.invalid("split must be horizontal or vertical")),
        }
    }

    pub(super) fn layout(&self) -> Result<Layout, ProtocolError> {
        match self.get("layout").and_then(Value::as_str) {
            Some("even-horizontal") => Ok(Layout::EvenHorizontal),
            Some("even-vertical") => Ok(Layout::EvenVertical),
            Some("main-horizontal") => Ok(Layout::MainHorizontal),
            Some("main-vertical") => Ok(Layout::MainVertical),
            Some("tiled") => Ok(Layout::Tiled),
            Some("next") => Ok(Layout::Next),
            Some("previous") => Ok(Layout::Previous),
            _ => Err(self.invalid("layout is not a supported tmux layout")),
        }
    }

    /// `None` when the field is absent; JSON `null` is present and refused by `read`.
    fn optional<T>(
        &self,
        field: &str,
        read: impl FnOnce(&Self) -> Result<T, ProtocolError>,
    ) -> Result<Option<T>, ProtocolError> {
        if self.has(field) {
            read(self).map(Some)
        } else {
            Ok(None)
        }
    }
}

/// `requiredString`: a nonempty string of at most `maximum_bytes` UTF-8 bytes with no NUL.
pub(super) fn required_string(value: Option<&Value>, maximum_bytes: usize) -> Option<String> {
    match value {
        Some(Value::String(text))
            if !text.is_empty() && text.len() <= maximum_bytes && !text.contains('\0') =>
        {
            Some(text.clone())
        }
        _ => None,
    }
}

/// `Number.isSafeInteger`: JSON numbers JavaScript reads as an exact integer, `1e3` and
/// `10000.0` included.
fn safe_integer(value: Option<&Value>) -> Option<f64> {
    let number = value?.as_f64()?;
    (number.fract() == 0.0 && number.abs() <= MAX_SAFE_INTEGER).then_some(number)
}

fn is_base64url_identifier(value: &str) -> bool {
    value.len() == IDENTIFIER_CHARS
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// Node's `path.resolve(home, "." + rest)` for an absolute `home`: `.` and empty segments go,
/// `..` removes one segment and never climbs above the root, and no trailing slash remains.
fn resolve(home: &str, rest: &str) -> String {
    let mut segments: Vec<&str> = Vec::new();
    for segment in home.split('/').chain(rest.split('/')) {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    format!("/{}", segments.join("/"))
}
