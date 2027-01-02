use crate::tailscale_policy::{PolicyError, PolicySpec, RdxGrantSummary, CAPABILITY};
use rdx_session::access::{Capability, GrantedPolicy};
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeSet;

const AUTOGROUP_MEMBER: &str = "autogroup:member";
const AUTOGROUP_SELF: &str = "autogroup:self";
const DIFF_CONTEXT_LINES: usize = 3;
const MAX_LCS_MATRIX_CELLS: usize = 4_000_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyInspection {
    pub has_grants_section: bool,
    pub total_grants: usize,
    pub rdx_grants: Vec<RdxGrantSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantPlan {
    pub changed: bool,
    pub grant_snippet: String,
    pub proposed_hujson: String,
    pub unified_diff: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedSpec {
    pub src: Vec<String>,
    pub dst: Vec<String>,
    pub capability: ResolvedCapability,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ResolvedCapability {
    LegacyFull,
    Structured {
        modes: Vec<String>,
        features: Vec<String>,
        delegated: bool,
        policy: GrantedPolicy,
    },
}

#[derive(Serialize)]
struct WireGrant {
    src: Vec<String>,
    dst: Vec<String>,
    app: WireApp,
}

#[derive(Serialize)]
struct WireApp {
    #[serde(rename = "getrdx.io/cap/rdx")]
    rdx: Vec<Value>,
}

#[derive(Serialize)]
struct WireStructuredCap {
    v: u8,
    modes: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    features: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    delegated: bool,
}

pub(crate) fn resolve_spec(spec: &PolicySpec) -> Result<ResolvedSpec, PolicyError> {
    let src = if spec.src.is_empty() {
        if spec.all {
            vec![AUTOGROUP_MEMBER.to_string()]
        } else {
            return Err(PolicyError::InvalidSpec(
                "Specify --all or both --src <item> and --dst <item>.".to_string(),
            ));
        }
    } else {
        dedup_targets(&spec.src, "--src")?
    };

    let dst = if spec.dst.is_empty() {
        if spec.all {
            vec![AUTOGROUP_SELF.to_string()]
        } else {
            return Err(PolicyError::InvalidSpec(
                "Specify --all or both --src <item> and --dst <item>.".to_string(),
            ));
        }
    } else {
        dedup_targets(&spec.dst, "--dst")?
    };

    validate_tailscale_grant_rules(&src, &dst)?;

    let structured = !spec.modes.is_empty() || !spec.features.is_empty() || spec.delegated;
    let capability = if !structured {
        ResolvedCapability::LegacyFull
    } else {
        let mut allow_view = false;
        let mut allow_control = false;
        for raw_mode in &spec.modes {
            match raw_mode.trim() {
                "view" => allow_view = true,
                "control" => {
                    allow_view = true;
                    allow_control = true;
                }
                other => {
                    return Err(PolicyError::InvalidSpec(format!(
                        "Unsupported mode '{other}'. Expected 'view' or 'control'."
                    )));
                }
            }
        }
        if !allow_view && !allow_control {
            allow_view = true;
        }
        let mut modes = Vec::new();
        if allow_view {
            modes.push("view".to_string());
        }
        if allow_control {
            modes.push("control".to_string());
        }

        let mut allow_clipboard = false;
        let mut allow_audio = false;
        let mut allow_mic = false;
        let mut allow_mcp = false;
        for raw_feature in &spec.features {
            match raw_feature.trim() {
                "clipboard" => allow_clipboard = true,
                "audio" => allow_audio = true,
                "mic" => allow_mic = true,
                "mcp" => allow_mcp = true,
                other => {
                    return Err(PolicyError::InvalidSpec(format!(
                        "Unsupported feature '{other}'. Expected clipboard, audio, mic, or mcp."
                    )));
                }
            }
        }
        let mut features = Vec::new();
        if allow_clipboard {
            features.push("clipboard".to_string());
        }
        if allow_audio {
            features.push("audio".to_string());
        }
        if allow_mic {
            features.push("mic".to_string());
        }
        if allow_mcp {
            features.push("mcp".to_string());
        }

        let policy = GrantedPolicy {
            allow_view,
            allow_control,
            allow_clipboard,
            allow_audio,
            allow_mic,
            allow_mcp,
            delegated: spec.delegated,
        };
        ResolvedCapability::Structured {
            modes,
            features,
            delegated: spec.delegated,
            policy,
        }
    };

    Ok(ResolvedSpec {
        src,
        dst,
        capability,
    })
}

fn dedup_targets(items: &[String], flag: &str) -> Result<Vec<String>, PolicyError> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for item in items {
        let trimmed = item.trim();
        if trimmed.is_empty() || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(PolicyError::InvalidSpec(format!(
                "Invalid empty or control-character value for {flag}."
            )));
        }
        if seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
        }
    }
    if out.is_empty() {
        return Err(PolicyError::InvalidSpec(format!(
            "At least one value is required for {flag}."
        )));
    }
    Ok(out)
}

fn validate_tailscale_grant_rules(src: &[String], dst: &[String]) -> Result<(), PolicyError> {
    for d in dst {
        if matches!(
            d.as_str(),
            "autogroup:shared" | "autogroup:danger-all" | "autogroup:internet" | "autogroup:admin"
        ) {
            return Err(PolicyError::InvalidSpec(format!(
                "Tailscale app capability grants cannot target '{d}' in dst."
            )));
        }
    }
    if dst.iter().any(|d| d == AUTOGROUP_SELF) {
        for s in src {
            if s.starts_with("tag:") || s == "autogroup:tagged" {
                return Err(PolicyError::InvalidSpec(
                    "Tailscale grants cannot combine tagged src with dst 'autogroup:self'. Specify an explicit --dst tag or host instead.".to_string(),
                ));
            }
        }
    }
    Ok(())
}

fn build_wire_grant(resolved: &ResolvedSpec) -> Result<WireGrant, PolicyError> {
    let cap_value = match &resolved.capability {
        ResolvedCapability::LegacyFull => Value::Object(serde_json::Map::new()),
        ResolvedCapability::Structured {
            modes,
            features,
            delegated,
            ..
        } => serde_json::to_value(WireStructuredCap {
            v: 1,
            modes: modes.clone(),
            features: features.clone(),
            delegated: *delegated,
        })
        .map_err(|err| {
            PolicyError::InvalidSpec(format!("Failed to serialize capability: {err}"))
        })?,
    };
    Ok(WireGrant {
        src: resolved.src.clone(),
        dst: resolved.dst.clone(),
        app: WireApp {
            rdx: vec![cap_value],
        },
    })
}

pub fn render_grant_snippet(spec: &PolicySpec) -> Result<String, PolicyError> {
    let resolved = resolve_spec(spec)?;
    let wire = build_wire_grant(&resolved)?;
    serde_json::to_string_pretty(&wire)
        .map_err(|err| PolicyError::InvalidSpec(format!("Failed to render grant JSON: {err}")))
}

pub fn strip_to_json(hujson: &str) -> Result<String, PolicyError> {
    let bytes = hujson.as_bytes();
    let mut out = String::with_capacity(hujson.len());
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            let ch_len = utf8_char_len(bytes, i);
            out.push_str(&hujson[i..i + ch_len]);
            i += ch_len;
            continue;
        }

        if b == b'"' {
            in_string = true;
            out.push('"');
            i += 1;
            continue;
        }

        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            let mut closed = false;
            while i + 1 < bytes.len() {
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            if !closed {
                return Err(PolicyError::InvalidHuJson(
                    "Unterminated block comment in HuJSON policy.".to_string(),
                ));
            }
            continue;
        }

        if b == b',' {
            if let Some(next_b) = peek_next_non_trivia(bytes, i + 1)? {
                if next_b == b']' || next_b == b'}' {
                    i += 1;
                    continue;
                }
            }
            out.push(',');
            i += 1;
            continue;
        }

        let ch_len = utf8_char_len(bytes, i);
        out.push_str(&hujson[i..i + ch_len]);
        i += ch_len;
    }

    if in_string {
        return Err(PolicyError::InvalidHuJson(
            "Unterminated string literal in HuJSON policy.".to_string(),
        ));
    }

    Ok(out)
}

fn utf8_char_len(bytes: &[u8], i: usize) -> usize {
    let b = bytes[i];
    if b < 0x80 {
        1
    } else if b & 0xE0 == 0xC0 {
        2
    } else if b & 0xF0 == 0xE0 {
        3
    } else {
        4
    }
}

fn peek_next_non_trivia(bytes: &[u8], mut i: usize) -> Result<Option<u8>, PolicyError> {
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            let mut closed = false;
            while i + 1 < bytes.len() {
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err(PolicyError::InvalidHuJson(
                    "Unterminated block comment in HuJSON policy.".to_string(),
                ));
            }
            continue;
        }
        return Ok(Some(b));
    }
    Ok(None)
}

pub fn parse_json(hujson: &str) -> Result<Value, PolicyError> {
    let standard = strip_to_json(hujson)?;
    serde_json::from_str(&standard)
        .map_err(|err| PolicyError::InvalidHuJson(format!("Invalid policy JSON: {err}")))
}

pub fn inspect_policy(hujson: &str) -> Result<PolicyInspection, PolicyError> {
    let value = parse_json(hujson)?;
    let root = value.as_object().ok_or_else(|| {
        PolicyError::InvalidHuJson("Policy root must be a JSON object.".to_string())
    })?;
    let Some(grants_value) = root.get("grants") else {
        return Ok(PolicyInspection {
            has_grants_section: false,
            total_grants: 0,
            rdx_grants: Vec::new(),
        });
    };
    let grants = grants_value.as_array().ok_or_else(|| {
        PolicyError::InvalidHuJson("Top-level \"grants\" field must be an array.".to_string())
    })?;

    let mut rdx_grants = Vec::new();
    for (index, grant) in grants.iter().enumerate() {
        let Some(obj) = grant.as_object() else {
            continue;
        };
        let Some(app_value) = obj.get("app") else {
            continue;
        };
        let Some(app_obj) = app_value.as_object() else {
            continue;
        };
        let Some(raw_cap) = app_obj.get(CAPABILITY) else {
            continue;
        };
        let src = extract_string_array(obj.get("src"));
        let dst = extract_string_array(obj.get("dst"));
        let has_src_posture = obj
            .get("srcPosture")
            .and_then(Value::as_array)
            .is_some_and(|arr| !arr.is_empty());
        let cap = Capability::of(app_value);
        let (mode_summary, legacy_full, delegated) = describe_capability(cap);
        rdx_grants.push(RdxGrantSummary {
            index,
            src,
            dst,
            mode_summary,
            legacy_full,
            delegated,
            has_src_posture,
            raw_capability: raw_cap.clone(),
        });
    }

    Ok(PolicyInspection {
        has_grants_section: true,
        total_grants: grants.len(),
        rdx_grants,
    })
}

fn extract_string_array(val: Option<&Value>) -> Vec<String> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn describe_capability(cap: Capability) -> (String, bool, bool) {
    match cap {
        Capability::LegacyFull => ("legacy-full (owner full access)".to_string(), true, false),
        Capability::Structured(policy) => {
            let mut parts = Vec::new();
            if policy.allow_control {
                parts.push("view+control".to_string());
            } else if policy.allow_view {
                parts.push("view-only".to_string());
            }
            let mut feats = Vec::new();
            if policy.allow_clipboard {
                feats.push("clipboard");
            }
            if policy.allow_audio {
                feats.push("audio");
            }
            if policy.allow_mic {
                feats.push("mic");
            }
            if policy.allow_mcp {
                feats.push("mcp");
            }
            if !feats.is_empty() {
                parts.push(format!("features=[{}]", feats.join(",")));
            }
            if policy.delegated {
                parts.push("delegated".to_string());
            }
            (
                format!("v1 ({})", parts.join(", ")),
                false,
                policy.delegated,
            )
        }
        Capability::Absent => ("inactive (grants no access)".to_string(), false, false),
        Capability::NotUnderstood => (
            "not-understood (rejected by host)".to_string(),
            false,
            false,
        ),
    }
}

pub fn has_matching_grant(hujson: &str, spec: &PolicySpec) -> Result<bool, PolicyError> {
    let resolved = resolve_spec(spec)?;
    let value = parse_json(hujson)?;
    let Some(grants) = value
        .as_object()
        .and_then(|root| root.get("grants"))
        .and_then(Value::as_array)
    else {
        return Ok(false);
    };

    let desired_src: BTreeSet<&str> = resolved.src.iter().map(String::as_str).collect();
    let desired_dst: BTreeSet<&str> = resolved.dst.iter().map(String::as_str).collect();

    for grant in grants {
        let Some(obj) = grant.as_object() else {
            continue;
        };
        if obj
            .get("srcPosture")
            .and_then(Value::as_array)
            .is_some_and(|arr| !arr.is_empty())
        {
            continue;
        }
        let grant_src_vec = extract_string_array(obj.get("src"));
        let grant_dst_vec = extract_string_array(obj.get("dst"));
        let grant_src: BTreeSet<&str> = grant_src_vec.iter().map(String::as_str).collect();
        let grant_dst: BTreeSet<&str> = grant_dst_vec.iter().map(String::as_str).collect();
        if grant_src != desired_src || grant_dst != desired_dst {
            continue;
        }
        let Some(app_value) = obj.get("app") else {
            continue;
        };
        let Some(cap_entry) = app_value.as_object().and_then(|app| app.get(CAPABILITY)) else {
            continue;
        };
        if capability_matches(cap_entry, &resolved.capability) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn capability_matches(cap_entry: &Value, desired: &ResolvedCapability) -> bool {
    let mut map = serde_json::Map::new();
    map.insert(CAPABILITY.to_string(), cap_entry.clone());
    let parsed = Capability::of(&Value::Object(map));
    match (parsed, desired) {
        (Capability::LegacyFull, ResolvedCapability::LegacyFull) => true,
        (
            Capability::Structured(existing_policy),
            ResolvedCapability::Structured { policy, .. },
        ) => existing_policy == *policy,
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TokenKind {
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Colon,
    Comma,
    String(String),
    Atom,
}

#[derive(Debug, Clone)]
struct Token {
    kind: TokenKind,
    start: usize,
    end: usize,
}

fn tokenize_hujson(hujson: &str) -> Result<Vec<Token>, PolicyError> {
    let bytes = hujson.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            let mut closed = false;
            while i + 1 < bytes.len() {
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err(PolicyError::InvalidHuJson(
                    "Unterminated block comment in HuJSON policy.".to_string(),
                ));
            }
            continue;
        }

        match b {
            b'{' => {
                tokens.push(Token {
                    kind: TokenKind::LBrace,
                    start: i,
                    end: i + 1,
                });
                i += 1;
            }
            b'}' => {
                tokens.push(Token {
                    kind: TokenKind::RBrace,
                    start: i,
                    end: i + 1,
                });
                i += 1;
            }
            b'[' => {
                tokens.push(Token {
                    kind: TokenKind::LBracket,
                    start: i,
                    end: i + 1,
                });
                i += 1;
            }
            b']' => {
                tokens.push(Token {
                    kind: TokenKind::RBracket,
                    start: i,
                    end: i + 1,
                });
                i += 1;
            }
            b':' => {
                tokens.push(Token {
                    kind: TokenKind::Colon,
                    start: i,
                    end: i + 1,
                });
                i += 1;
            }
            b',' => {
                tokens.push(Token {
                    kind: TokenKind::Comma,
                    start: i,
                    end: i + 1,
                });
                i += 1;
            }
            b'"' => {
                let start = i;
                i += 1;
                let mut escaped = false;
                let mut closed = false;
                while i < bytes.len() {
                    let sb = bytes[i];
                    if escaped {
                        escaped = false;
                        i += utf8_char_len(bytes, i);
                    } else if sb == b'\\' {
                        escaped = true;
                        i += 1;
                    } else if sb == b'"' {
                        i += 1;
                        closed = true;
                        break;
                    } else {
                        i += utf8_char_len(bytes, i);
                    }
                }
                if !closed {
                    return Err(PolicyError::InvalidHuJson(
                        "Unterminated string literal in HuJSON policy.".to_string(),
                    ));
                }
                let decoded: String = serde_json::from_str(&hujson[start..i]).map_err(|err| {
                    PolicyError::InvalidHuJson(format!("Invalid string literal in HuJSON: {err}"))
                })?;
                tokens.push(Token {
                    kind: TokenKind::String(decoded),
                    start,
                    end: i,
                });
            }
            _ => {
                let start = i;
                while i < bytes.len() {
                    let ab = bytes[i];
                    if matches!(
                        ab,
                        b' ' | b'\t'
                            | b'\r'
                            | b'\n'
                            | b'{'
                            | b'}'
                            | b'['
                            | b']'
                            | b':'
                            | b','
                            | b'"'
                            | b'/'
                    ) {
                        break;
                    }
                    i += utf8_char_len(bytes, i);
                }
                if i == start {
                    return Err(PolicyError::InvalidHuJson(format!(
                        "Unexpected character in HuJSON at byte {start}."
                    )));
                }
                tokens.push(Token {
                    kind: TokenKind::Atom,
                    start,
                    end: i,
                });
            }
        }
    }

    Ok(tokens)
}

fn skip_value(tokens: &[Token], start_idx: usize) -> Result<usize, PolicyError> {
    let tok = tokens.get(start_idx).ok_or_else(|| {
        PolicyError::InvalidHuJson("Unexpected end of HuJSON while reading value.".to_string())
    })?;
    match tok.kind {
        TokenKind::String(_) | TokenKind::Atom => Ok(start_idx + 1),
        TokenKind::LBrace => {
            let mut depth = 0usize;
            for (idx, t) in tokens.iter().enumerate().skip(start_idx) {
                match t.kind {
                    TokenKind::LBrace => depth += 1,
                    TokenKind::RBrace => {
                        depth -= 1;
                        if depth == 0 {
                            return Ok(idx + 1);
                        }
                    }
                    _ => {}
                }
            }
            Err(PolicyError::InvalidHuJson(
                "Unclosed '{' in HuJSON policy.".to_string(),
            ))
        }
        TokenKind::LBracket => {
            let mut depth = 0usize;
            for (idx, t) in tokens.iter().enumerate().skip(start_idx) {
                match t.kind {
                    TokenKind::LBracket => depth += 1,
                    TokenKind::RBracket => {
                        depth -= 1;
                        if depth == 0 {
                            return Ok(idx + 1);
                        }
                    }
                    _ => {}
                }
            }
            Err(PolicyError::InvalidHuJson(
                "Unclosed '[' in HuJSON policy.".to_string(),
            ))
        }
        _ => Err(PolicyError::InvalidHuJson(
            "Unexpected token while parsing HuJSON value.".to_string(),
        )),
    }
}

fn line_indent_at(text: &str, pos: usize) -> String {
    let bytes = text.as_bytes();
    let mut line_start = pos;
    while line_start > 0 && bytes[line_start - 1] != b'\n' {
        line_start -= 1;
    }
    let mut end = line_start;
    while end < pos && matches!(bytes[end], b' ' | b'\t') {
        end += 1;
    }
    text[line_start..end].to_string()
}

fn detect_indent_unit(sample: &str) -> String {
    if sample.contains('\t') {
        "\t".to_string()
    } else if !sample.is_empty() {
        sample.to_string()
    } else {
        "  ".to_string()
    }
}

fn format_pretty_with_indent(
    pretty_two_space: &str,
    base_indent: &str,
    indent_unit: &str,
    newline: &str,
) -> String {
    let mut out = String::new();
    for (idx, line) in pretty_two_space.lines().enumerate() {
        if idx > 0 {
            out.push_str(newline);
        }
        let leading_spaces = line.bytes().take_while(|&b| b == b' ').count();
        let depth = leading_spaces / 2;
        let remainder = leading_spaces % 2;
        out.push_str(base_indent);
        for _ in 0..depth {
            out.push_str(indent_unit);
        }
        for _ in 0..remainder {
            out.push(' ');
        }
        out.push_str(&line[leading_spaces..]);
    }
    out
}

fn horizontal_ws_start_before(text: &str, pos: usize, floor: usize) -> usize {
    let bytes = text.as_bytes();
    let mut idx = pos;
    while idx > floor && matches!(bytes[idx - 1], b' ' | b'\t') {
        idx -= 1;
    }
    idx
}

pub fn insert_grant_surgically(hujson: &str, spec: &PolicySpec) -> Result<String, PolicyError> {
    let _ = parse_json(hujson)?;
    let resolved = resolve_spec(spec)?;
    let wire_grant = build_wire_grant(&resolved)?;
    let pretty_grant = serde_json::to_string_pretty(&wire_grant)
        .map_err(|err| PolicyError::InvalidSpec(format!("Failed to format grant: {err}")))?;

    let tokens = tokenize_hujson(hujson)?;
    if tokens.len() < 2
        || tokens[0].kind != TokenKind::LBrace
        || tokens[tokens.len() - 1].kind != TokenKind::RBrace
    {
        return Err(PolicyError::InvalidHuJson(
            "Policy root must be a JSON object.".to_string(),
        ));
    }
    let root_end_idx = skip_value(&tokens, 0)?;
    if root_end_idx != tokens.len() {
        return Err(PolicyError::InvalidHuJson(
            "Unexpected trailing tokens after root policy object.".to_string(),
        ));
    }

    let newline = if hujson.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };

    let mut first_top_key_start: Option<usize> = None;
    let mut last_top_value_end: Option<usize> = None;
    let mut root_has_trailing_comma = false;
    let mut grants_entry: Option<(usize, usize, usize)> = None;

    let mut i = 1usize;
    while i < tokens.len() - 1 {
        let key_name = match &tokens[i].kind {
            TokenKind::String(name) => name.clone(),
            _ => {
                return Err(PolicyError::InvalidHuJson(
                    "Expected string key in root policy object.".to_string(),
                ));
            }
        };
        if first_top_key_start.is_none() {
            first_top_key_start = Some(tokens[i].start);
        }
        if tokens.get(i + 1).map(|t| &t.kind) != Some(&TokenKind::Colon) {
            return Err(PolicyError::InvalidHuJson(
                "Expected ':' after key in root policy object.".to_string(),
            ));
        }
        let val_start_idx = i + 2;
        let val_end_idx = skip_value(&tokens, val_start_idx)?;
        last_top_value_end = Some(tokens[val_end_idx - 1].end);
        if key_name == "grants" {
            grants_entry = Some((tokens[i].start, val_start_idx, val_end_idx));
        }
        if val_end_idx < tokens.len() - 1 {
            if tokens[val_end_idx].kind != TokenKind::Comma {
                return Err(PolicyError::InvalidHuJson(
                    "Expected ',' between top-level policy entries.".to_string(),
                ));
            }
            if val_end_idx + 1 == tokens.len() - 1 {
                root_has_trailing_comma = true;
                break;
            }
            i = val_end_idx + 1;
        } else {
            root_has_trailing_comma = false;
            break;
        }
    }

    let result = if let Some((grants_key_start, arr_start_idx, arr_end_idx)) = grants_entry {
        if tokens[arr_start_idx].kind != TokenKind::LBracket
            || tokens[arr_end_idx - 1].kind != TokenKind::RBracket
        {
            return Err(PolicyError::InvalidHuJson(
                "Top-level \"grants\" field must be an array.".to_string(),
            ));
        }

        let mut first_elem_start: Option<usize> = None;
        let mut last_elem_end: Option<usize> = None;
        let mut arr_has_trailing_comma = false;

        let mut j = arr_start_idx + 1;
        while j < arr_end_idx - 1 {
            if first_elem_start.is_none() {
                first_elem_start = Some(tokens[j].start);
            }
            let elem_end_idx = skip_value(&tokens, j)?;
            last_elem_end = Some(tokens[elem_end_idx - 1].end);
            if elem_end_idx < arr_end_idx - 1 {
                if tokens[elem_end_idx].kind != TokenKind::Comma {
                    return Err(PolicyError::InvalidHuJson(
                        "Expected ',' between grant entries.".to_string(),
                    ));
                }
                if elem_end_idx + 1 == arr_end_idx - 1 {
                    arr_has_trailing_comma = true;
                    break;
                }
                j = elem_end_idx + 1;
            } else {
                arr_has_trailing_comma = false;
                break;
            }
        }

        let key_indent = line_indent_at(hujson, grants_key_start);
        let unit = detect_indent_unit(&key_indent);
        let elem_indent = first_elem_start
            .map(|pos| line_indent_at(hujson, pos))
            .filter(|ind| !ind.is_empty() && ind.len() > key_indent.len())
            .unwrap_or_else(|| format!("{key_indent}{unit}"));

        let formatted_grant =
            format_pretty_with_indent(&pretty_grant, &elem_indent, &unit, newline);

        let arr_open_end = tokens[arr_start_idx].end;
        let arr_close_start = tokens[arr_end_idx - 1].start;
        let close_ws_start = horizontal_ws_start_before(hujson, arr_close_start, arr_open_end);

        let mut prefix = String::with_capacity(close_ws_start + 1);
        if let Some(elem_end) = last_elem_end {
            if !arr_has_trailing_comma {
                prefix.push_str(&hujson[..elem_end]);
                prefix.push(',');
                prefix.push_str(&hujson[elem_end..close_ws_start]);
            } else {
                prefix.push_str(&hujson[..close_ws_start]);
            }
        } else {
            prefix.push_str(&hujson[..close_ws_start]);
        }

        let mut output = String::with_capacity(hujson.len() + formatted_grant.len() + 32);
        output.push_str(&prefix);
        if !prefix.ends_with('\n') {
            output.push_str(newline);
        }
        output.push_str(&formatted_grant);
        output.push_str(newline);
        output.push_str(&key_indent);
        output.push_str(&hujson[arr_close_start..]);
        output
    } else {
        let root_open_end = tokens[0].end;
        let root_close_start = tokens[tokens.len() - 1].start;
        let root_close_indent = line_indent_at(hujson, root_close_start);
        let close_ws_start = horizontal_ws_start_before(hujson, root_close_start, root_open_end);

        let key_indent = first_top_key_start
            .map(|pos| line_indent_at(hujson, pos))
            .filter(|ind| !ind.is_empty())
            .unwrap_or_else(|| format!("{root_close_indent}  "));
        let unit = detect_indent_unit(
            key_indent
                .strip_prefix(&root_close_indent)
                .unwrap_or(&key_indent),
        );
        let elem_indent = format!("{key_indent}{unit}");
        let formatted_grant =
            format_pretty_with_indent(&pretty_grant, &elem_indent, &unit, newline);
        let grants_block =
            format!("{key_indent}\"grants\": [{newline}{formatted_grant}{newline}{key_indent}]");

        let mut prefix = String::with_capacity(close_ws_start + 1);
        if let Some(top_end) = last_top_value_end {
            if !root_has_trailing_comma {
                prefix.push_str(&hujson[..top_end]);
                prefix.push(',');
                prefix.push_str(&hujson[top_end..close_ws_start]);
            } else {
                prefix.push_str(&hujson[..close_ws_start]);
            }
        } else {
            prefix.push_str(&hujson[..close_ws_start]);
        }

        let mut output = String::with_capacity(hujson.len() + grants_block.len() + 32);
        output.push_str(&prefix);
        if !prefix.ends_with('\n') {
            output.push_str(newline);
        }
        output.push_str(&grants_block);
        output.push_str(newline);
        output.push_str(&root_close_indent);
        output.push_str(&hujson[root_close_start..]);
        output
    };

    let _ = parse_json(&result)?;
    Ok(result)
}

pub fn plan_grant_insertion(hujson: &str, spec: &PolicySpec) -> Result<GrantPlan, PolicyError> {
    let grant_snippet = render_grant_snippet(spec)?;
    if has_matching_grant(hujson, spec)? {
        return Ok(GrantPlan {
            changed: false,
            grant_snippet,
            proposed_hujson: hujson.to_string(),
            unified_diff: String::new(),
        });
    }
    let proposed_hujson = insert_grant_surgically(hujson, spec)?;
    let diff = unified_diff(
        hujson,
        &proposed_hujson,
        "a/policy.hujson",
        "b/policy.hujson",
    );
    Ok(GrantPlan {
        changed: true,
        grant_snippet,
        proposed_hujson,
        unified_diff: diff,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffOp {
    Context(usize, usize),
    Delete(usize),
    Insert(usize),
}

pub fn unified_diff(old: &str, new: &str, old_label: &str, new_label: &str) -> String {
    if old == new {
        return String::new();
    }
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();

    let mut prefix = 0usize;
    let min_len = old_lines.len().min(new_lines.len());
    while prefix < min_len && old_lines[prefix] == new_lines[prefix] {
        prefix += 1;
    }

    let mut suffix = 0usize;
    while suffix < (old_lines.len() - prefix).min(new_lines.len() - prefix)
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let mut ops = Vec::with_capacity(old_lines.len() + new_lines.len());
    for i in 0..prefix {
        ops.push(DiffOp::Context(i, i));
    }

    let old_mid = &old_lines[prefix..old_lines.len() - suffix];
    let new_mid = &new_lines[prefix..new_lines.len() - suffix];
    compute_middle_diff(old_mid, new_mid, prefix, prefix, &mut ops);

    let old_suffix_start = old_lines.len() - suffix;
    let new_suffix_start = new_lines.len() - suffix;
    for k in 0..suffix {
        ops.push(DiffOp::Context(old_suffix_start + k, new_suffix_start + k));
    }

    let change_indices: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter_map(|(idx, op)| match op {
            DiffOp::Context(_, _) => None,
            DiffOp::Delete(_) | DiffOp::Insert(_) => Some(idx),
        })
        .collect();

    if change_indices.is_empty() {
        return String::new();
    }

    let mut hunk_ranges: Vec<(usize, usize)> = Vec::new();
    for idx in change_indices {
        let start = idx.saturating_sub(DIFF_CONTEXT_LINES);
        let end = (idx + DIFF_CONTEXT_LINES + 1).min(ops.len());
        if let Some(last) = hunk_ranges.last_mut() {
            if start <= last.1 {
                last.1 = last.1.max(end);
                continue;
            }
        }
        hunk_ranges.push((start, end));
    }

    let mut out = String::new();
    out.push_str(&format!("--- {old_label}\n+++ {new_label}\n"));
    for (start, end) in hunk_ranges {
        let slice = &ops[start..end];
        let old_count = slice
            .iter()
            .filter(|op| matches!(op, DiffOp::Context(_, _) | DiffOp::Delete(_)))
            .count();
        let new_count = slice
            .iter()
            .filter(|op| matches!(op, DiffOp::Context(_, _) | DiffOp::Insert(_)))
            .count();

        let old_start = slice
            .iter()
            .find_map(|op| match *op {
                DiffOp::Context(oi, _) | DiffOp::Delete(oi) => Some(oi + 1),
                DiffOp::Insert(_) => None,
            })
            .unwrap_or(if old_count == 0 { prefix } else { 1 });
        let new_start = slice
            .iter()
            .find_map(|op| match *op {
                DiffOp::Context(_, ni) | DiffOp::Insert(ni) => Some(ni + 1),
                DiffOp::Delete(_) => None,
            })
            .unwrap_or(if new_count == 0 { prefix } else { 1 });

        out.push_str(&format!(
            "@@ -{old_start},{old_count} +{new_start},{new_count} @@\n"
        ));
        for op in slice {
            match *op {
                DiffOp::Context(oi, _) => {
                    out.push(' ');
                    out.push_str(old_lines[oi]);
                    out.push('\n');
                }
                DiffOp::Delete(oi) => {
                    out.push('-');
                    out.push_str(old_lines[oi]);
                    out.push('\n');
                }
                DiffOp::Insert(ni) => {
                    out.push('+');
                    out.push_str(new_lines[ni]);
                    out.push('\n');
                }
            }
        }
    }

    out
}

fn compute_middle_diff(
    old_mid: &[&str],
    new_mid: &[&str],
    old_offset: usize,
    new_offset: usize,
    ops: &mut Vec<DiffOp>,
) {
    let m = old_mid.len();
    let n = new_mid.len();
    if m == 0 {
        for j in 0..n {
            ops.push(DiffOp::Insert(new_offset + j));
        }
        return;
    }
    if n == 0 {
        for i in 0..m {
            ops.push(DiffOp::Delete(old_offset + i));
        }
        return;
    }
    if m.saturating_mul(n) > MAX_LCS_MATRIX_CELLS {
        for i in 0..m {
            ops.push(DiffOp::Delete(old_offset + i));
        }
        for j in 0..n {
            ops.push(DiffOp::Insert(new_offset + j));
        }
        return;
    }

    let stride = n + 1;
    let mut dp = vec![0u32; (m + 1) * stride];
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            dp[i * stride + j] = if old_mid[i] == new_mid[j] {
                dp[(i + 1) * stride + (j + 1)] + 1
            } else {
                dp[(i + 1) * stride + j].max(dp[i * stride + (j + 1)])
            };
        }
    }

    let mut i = 0usize;
    let mut j = 0usize;
    while i < m && j < n {
        if old_mid[i] == new_mid[j] {
            ops.push(DiffOp::Context(old_offset + i, new_offset + j));
            i += 1;
            j += 1;
        } else if dp[(i + 1) * stride + j] >= dp[i * stride + (j + 1)] {
            ops.push(DiffOp::Delete(old_offset + i));
            i += 1;
        } else {
            ops.push(DiffOp::Insert(new_offset + j));
            j += 1;
        }
    }
    while i < m {
        ops.push(DiffOp::Delete(old_offset + i));
        i += 1;
    }
    while j < n {
        ops.push(DiffOp::Insert(new_offset + j));
        j += 1;
    }
}
