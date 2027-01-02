pub mod client;
pub mod hujson;

pub use client::{
    Client, CredentialSource, PolicyDocument, PreviewMatch, PreviewReport, SetAclResponse,
    TailnetSettings, ValidationReport,
};
pub use hujson::{
    has_matching_grant, insert_grant_surgically, inspect_policy, parse_json, plan_grant_insertion,
    render_grant_snippet, strip_to_json, unified_diff, GrantPlan, PolicyInspection,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

pub const DEFAULT_TAILNET: &str = "-";
pub const API_BASE_URL: &str = "https://api.tailscale.com";
pub const ADMIN_ACLS_URL: &str = "https://login.tailscale.com/admin/acls";
pub const ADMIN_TRUST_CREDENTIALS_URL: &str =
    "https://login.tailscale.com/admin/settings/trust-credentials";
pub const ENV_OAUTH_CLIENT_ID: &str = "TAILSCALE_OAUTH_CLIENT_ID";
pub const ENV_OAUTH_CLIENT_SECRET: &str = "TAILSCALE_OAUTH_CLIENT_SECRET";
pub const ENV_API_KEY: &str = "TAILSCALE_API_KEY";
pub const REQUIRED_OAUTH_SCOPES: &[&str] = &[
    "policy_file",
    "devices:core:read",
    "devices:posture_attributes",
];
pub const READ_OAUTH_SCOPES: &[&str] = &[
    "policy_file:read",
    "devices:core:read",
    "devices:posture_attributes:read",
];
pub const CAPABILITY: &str = rdx_session::access::CAPABILITY;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicySpec {
    pub all: bool,
    pub src: Vec<String>,
    pub dst: Vec<String>,
    pub modes: Vec<String>,
    pub features: Vec<String>,
    pub delegated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyAction {
    Check,
    Diff,
    Apply { yes: bool },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum GitOpsStatus {
    Disabled,
    Enabled { external_link: Option<String> },
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RdxGrantSummary {
    pub index: usize,
    pub src: Vec<String>,
    pub dst: Vec<String>,
    pub mode_summary: String,
    pub legacy_full: bool,
    pub delegated: bool,
    pub has_src_posture: bool,
    pub raw_capability: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckReport {
    pub tailnet: String,
    pub etag: Option<String>,
    pub gitops: GitOpsStatus,
    pub total_grants: usize,
    pub rdx_grants: Vec<RdxGrantSummary>,
    pub has_rdx_grant: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiffReport {
    pub tailnet: String,
    pub etag: Option<String>,
    pub gitops: GitOpsStatus,
    pub already_present: bool,
    pub grant_snippet: String,
    pub proposed_hujson: String,
    pub unified_diff: String,
    pub validation: ValidationReport,
    pub preview: Option<PreviewReport>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplyStatus {
    AlreadyPresent,
    Applied,
    BlockedByGitOps,
    NeedsConfirmation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ApplyReport {
    pub tailnet: String,
    pub status: ApplyStatus,
    pub gitops: GitOpsStatus,
    pub previous_etag: Option<String>,
    pub new_etag: Option<String>,
    pub grant_snippet: String,
    pub proposed_hujson: String,
    pub unified_diff: String,
    pub validation: Option<ValidationReport>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyError {
    MissingCredentials(String),
    InvalidSpec(String),
    InvalidTailnet(String),
    InvalidHuJson(String),
    HttpClientUnavailable,
    Transport(String),
    Unauthorized(String),
    Forbidden(String),
    NotFound(String),
    Conflict {
        message: String,
    },
    GitOpsManaged {
        external_link: Option<String>,
        message: String,
    },
    ValidationFailed {
        message: String,
        details: Vec<String>,
    },
    ApiStatus {
        status: u16,
        message: String,
    },
    UnexpectedResponse(String),
}

impl fmt::Display for PolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingCredentials(msg)
            | Self::InvalidSpec(msg)
            | Self::InvalidTailnet(msg)
            | Self::InvalidHuJson(msg)
            | Self::Transport(msg)
            | Self::Unauthorized(msg)
            | Self::Forbidden(msg)
            | Self::NotFound(msg)
            | Self::UnexpectedResponse(msg) => f.write_str(msg),
            Self::HttpClientUnavailable => {
                f.write_str("HTTPS client is unavailable on this platform.")
            }
            Self::Conflict { message } => f.write_str(message),
            Self::GitOpsManaged {
                external_link,
                message,
            } => {
                if let Some(link) = external_link {
                    write!(f, "{message} ({link})")
                } else {
                    f.write_str(message)
                }
            }
            Self::ValidationFailed { message, details } => {
                if details.is_empty() {
                    f.write_str(message)
                } else {
                    write!(f, "{message}: {}", details.join("; "))
                }
            }
            Self::ApiStatus { status, message } => write!(f, "HTTP {status}: {message}"),
        }
    }
}

impl std::error::Error for PolicyError {}

async fn fetch_gitops_status(client: &Client) -> Result<GitOpsStatus, PolicyError> {
    match client.get_settings().await {
        Ok(settings) => {
            if settings.acls_externally_managed_on {
                Ok(GitOpsStatus::Enabled {
                    external_link: settings.acls_external_link,
                })
            } else {
                Ok(GitOpsStatus::Disabled)
            }
        }
        Err(PolicyError::Forbidden(_)) => Ok(GitOpsStatus::Unknown),
        Err(err) => Err(err),
    }
}

pub async fn run_check(client: &Client) -> Result<CheckReport, PolicyError> {
    let gitops = fetch_gitops_status(client).await?;
    let doc = client.get_acl().await?;
    let inspection = hujson::inspect_policy(&doc.hujson)?;
    let has_rdx_grant = !inspection.rdx_grants.is_empty();
    Ok(CheckReport {
        tailnet: client.tailnet().to_string(),
        etag: doc.etag,
        gitops,
        total_grants: inspection.total_grants,
        rdx_grants: inspection.rdx_grants,
        has_rdx_grant,
    })
}

pub async fn run_diff(
    client: &Client,
    spec: &PolicySpec,
    preview_user: Option<&str>,
) -> Result<DiffReport, PolicyError> {
    let _ = hujson::render_grant_snippet(spec)?;
    let gitops = fetch_gitops_status(client).await?;
    let doc = client.get_acl().await?;
    let plan = hujson::plan_grant_insertion(&doc.hujson, spec)?;
    let validation = if plan.changed {
        client.validate_acl(&plan.proposed_hujson).await?
    } else {
        ValidationReport::ok()
    };
    let preview = match preview_user {
        Some(user) => Some(
            client
                .preview_acl(&plan.proposed_hujson, "user", user)
                .await?,
        ),
        None => None,
    };
    Ok(DiffReport {
        tailnet: client.tailnet().to_string(),
        etag: doc.etag,
        gitops,
        already_present: !plan.changed,
        grant_snippet: plan.grant_snippet,
        proposed_hujson: plan.proposed_hujson,
        unified_diff: plan.unified_diff,
        validation,
        preview,
    })
}

pub async fn run_apply(
    client: &Client,
    spec: &PolicySpec,
    yes: bool,
) -> Result<ApplyReport, PolicyError> {
    let _ = hujson::render_grant_snippet(spec)?;
    let gitops = fetch_gitops_status(client).await?;
    let doc = client.get_acl().await?;
    let plan = hujson::plan_grant_insertion(&doc.hujson, spec)?;

    if !plan.changed {
        return Ok(ApplyReport {
            tailnet: client.tailnet().to_string(),
            status: ApplyStatus::AlreadyPresent,
            gitops,
            previous_etag: doc.etag.clone(),
            new_etag: doc.etag,
            grant_snippet: plan.grant_snippet,
            proposed_hujson: plan.proposed_hujson,
            unified_diff: plan.unified_diff,
            validation: None,
        });
    }

    if matches!(gitops, GitOpsStatus::Enabled { .. }) {
        let validation = client.validate_acl(&plan.proposed_hujson).await.ok();
        return Ok(ApplyReport {
            tailnet: client.tailnet().to_string(),
            status: ApplyStatus::BlockedByGitOps,
            gitops,
            previous_etag: doc.etag,
            new_etag: None,
            grant_snippet: plan.grant_snippet,
            proposed_hujson: plan.proposed_hujson,
            unified_diff: plan.unified_diff,
            validation,
        });
    }

    let validation = client.validate_acl(&plan.proposed_hujson).await?;

    if !yes {
        return Ok(ApplyReport {
            tailnet: client.tailnet().to_string(),
            status: ApplyStatus::NeedsConfirmation,
            gitops,
            previous_etag: doc.etag,
            new_etag: None,
            grant_snippet: plan.grant_snippet,
            proposed_hujson: plan.proposed_hujson,
            unified_diff: plan.unified_diff,
            validation: Some(validation),
        });
    }

    let etag = doc.etag.as_deref().ok_or_else(|| {
        PolicyError::UnexpectedResponse(
            "Tailscale API did not return an ETag header; refusing unsafe policy overwrite."
                .to_string(),
        )
    })?;

    match client.set_acl(&plan.proposed_hujson, etag).await {
        Ok(saved) => Ok(ApplyReport {
            tailnet: client.tailnet().to_string(),
            status: ApplyStatus::Applied,
            gitops,
            previous_etag: doc.etag,
            new_etag: saved.etag,
            grant_snippet: plan.grant_snippet,
            proposed_hujson: plan.proposed_hujson,
            unified_diff: plan.unified_diff,
            validation: Some(validation),
        }),
        Err(PolicyError::GitOpsManaged { external_link, .. }) => Ok(ApplyReport {
            tailnet: client.tailnet().to_string(),
            status: ApplyStatus::BlockedByGitOps,
            gitops: GitOpsStatus::Enabled { external_link },
            previous_etag: doc.etag,
            new_etag: None,
            grant_snippet: plan.grant_snippet,
            proposed_hujson: plan.proposed_hujson,
            unified_diff: plan.unified_diff,
            validation: Some(validation),
        }),
        Err(err) => Err(err),
    }
}

pub async fn commit_validated_acl(
    client: &Client,
    proposed_hujson: &str,
    etag: &str,
) -> Result<SetAclResponse, PolicyError> {
    client.set_acl(proposed_hujson, etag).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_session::access::{Capability, GrantedPolicy};
    use std::io::{BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;

    fn all_legacy_spec() -> PolicySpec {
        PolicySpec {
            all: true,
            ..Default::default()
        }
    }

    #[test]
    fn strip_hujson_comments_and_trailing_commas() {
        let input = concat!(
            "{\n",
            "  // line comment with \"quotes\" and [brackets]\n",
            "  \"hosts\": {\n",
            "    \"workstation\": \"192.0.2.1\", /* inline block */\n",
            "  },\n",
            "  /* multi-line\n",
            "     block comment */\n",
            "  \"acls\": [\n",
            "    {\n",
            "      \"action\": \"accept\",\n",
            "      \"src\": [\"https://example.com//keep-me\"],\n",
            "      \"dst\": [\"/* not a comment */\"],\n",
            "    },\n",
            "  ],\n",
            "}\n",
        );
        let parsed = parse_json(input).expect("should parse valid HuJSON");
        assert_eq!(parsed["hosts"]["workstation"], "192.0.2.1");
        assert_eq!(parsed["acls"][0]["src"][0], "https://example.com//keep-me");
        assert_eq!(parsed["acls"][0]["dst"][0], "/* not a comment */");
    }

    #[test]
    fn strip_hujson_rejects_unterminated_block_comment() {
        let err = strip_to_json("{ /* unterminated ").unwrap_err();
        assert!(matches!(err, PolicyError::InvalidHuJson(_)));
    }

    #[test]
    fn insert_grant_into_empty_policy() {
        let updated = insert_grant_surgically("{}", &all_legacy_spec()).unwrap();
        let parsed = parse_json(&updated).unwrap();
        let grants = parsed["grants"].as_array().unwrap();
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0]["src"], serde_json::json!(["autogroup:member"]));
        assert_eq!(grants[0]["dst"], serde_json::json!(["autogroup:self"]));
        assert_eq!(grants[0]["app"][CAPABILITY], serde_json::json!([{}]));
    }

    #[test]
    fn insert_grant_preserves_comments_without_grants_section() {
        let policy = concat!(
            "{\n",
            "  // Top-level policy comment\n",
            "  \"acls\": [\n",
            "    // Default allow\n",
            "    {\"action\": \"accept\", \"src\": [\"*\"], \"dst\": [\"*:*\"]}\n",
            "  ] // keep inline comment after acls\n",
            "  // trailing root comment\n",
            "}\n",
        );
        let updated = insert_grant_surgically(policy, &all_legacy_spec()).unwrap();
        assert!(updated.contains("// Top-level policy comment"));
        assert!(updated.contains("// Default allow"));
        assert!(updated.contains("], // keep inline comment after acls"));
        assert!(updated.contains("// trailing root comment"));
        let parsed = parse_json(&updated).unwrap();
        assert_eq!(parsed["grants"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn insert_grant_preserves_comments_in_existing_grants_array() {
        let policy = concat!(
            "{\n",
            "  \"grants\": [\n",
            "    // Existing SSH grant\n",
            "    {\n",
            "      \"src\": [\"group:eng\"],\n",
            "      \"dst\": [\"tag:dev\"],\n",
            "      \"ip\": [\"*\"]\n",
            "    } // end of existing grant\n",
            "    // comment right before closing bracket\n",
            "  ]\n",
            "}\n",
        );
        let updated = insert_grant_surgically(policy, &all_legacy_spec()).unwrap();
        assert!(updated.contains("// Existing SSH grant"));
        assert!(updated.contains("}, // end of existing grant"));
        assert!(updated.contains("// comment right before closing bracket"));
        let parsed = parse_json(&updated).unwrap();
        assert_eq!(parsed["grants"].as_array().unwrap().len(), 2);
        assert!(has_matching_grant(&updated, &all_legacy_spec()).unwrap());
    }

    #[test]
    fn insert_grant_handles_existing_trailing_comma_and_tabs() {
        let policy = concat!(
            "{\n",
            "\t\"grants\": [\n",
            "\t\t{\n",
            "\t\t\t\"src\": [\"group:ops\"],\n",
            "\t\t\t\"dst\": [\"tag:srv\"],\n",
            "\t\t\t\"ip\": [\"*\"],\n",
            "\t\t}, // trailing comma already present\n",
            "\t],\n",
            "}\n",
        );
        let updated = insert_grant_surgically(policy, &all_legacy_spec()).unwrap();
        assert!(!updated.contains(",,"));
        assert!(updated.contains("// trailing comma already present"));
        assert!(updated.contains("\t\t\"src\""));
        let parsed = parse_json(&updated).unwrap();
        assert_eq!(parsed["grants"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn insert_grant_handles_empty_grants_array() {
        let policy = "{\n  \"grants\": []\n}\n";
        let updated = insert_grant_surgically(policy, &all_legacy_spec()).unwrap();
        let parsed = parse_json(&updated).unwrap();
        assert_eq!(parsed["grants"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn structured_v1_grant_roundtrips_with_rdx_session_capability() {
        let spec = PolicySpec {
            all: false,
            src: vec!["alice@example.com".to_string()],
            dst: vec!["tag:workstation".to_string()],
            modes: vec!["view".to_string(), "control".to_string()],
            features: vec!["clipboard".to_string(), "audio".to_string()],
            delegated: true,
        };
        let updated = insert_grant_surgically("{}", &spec).unwrap();
        let parsed = parse_json(&updated).unwrap();
        let app = &parsed["grants"][0]["app"];
        assert_eq!(
            Capability::of(app),
            Capability::Structured(GrantedPolicy {
                allow_view: true,
                allow_control: true,
                allow_clipboard: true,
                allow_audio: true,
                allow_mic: false,
                allow_mcp: false,
                delegated: true,
            })
        );
        assert!(has_matching_grant(&updated, &spec).unwrap());
    }

    #[test]
    fn structured_v1_defaults_to_view_only_when_only_features_or_delegated_given() {
        let spec = PolicySpec {
            all: false,
            src: vec!["group:support".to_string()],
            dst: vec!["tag:kiosk".to_string()],
            modes: vec![],
            features: vec!["clipboard".to_string()],
            delegated: true,
        };
        let snippet = render_grant_snippet(&spec).unwrap();
        let parsed: Value = serde_json::from_str(&snippet).unwrap();
        assert_eq!(
            Capability::of(&parsed["app"]),
            Capability::Structured(GrantedPolicy {
                allow_view: true,
                allow_control: false,
                allow_clipboard: true,
                allow_audio: false,
                allow_mic: false,
                allow_mcp: false,
                delegated: true,
            })
        );
    }

    #[test]
    fn idempotency_detects_matching_and_distinguishes_different_grants() {
        let spec_legacy = all_legacy_spec();
        let spec_view = PolicySpec {
            all: true,
            modes: vec!["view".to_string()],
            ..Default::default()
        };
        let updated = insert_grant_surgically("{}", &spec_legacy).unwrap();
        let plan_same = plan_grant_insertion(&updated, &spec_legacy).unwrap();
        assert!(!plan_same.changed);
        assert!(plan_same.unified_diff.is_empty());

        let plan_different = plan_grant_insertion(&updated, &spec_view).unwrap();
        assert!(plan_different.changed);
        assert!(
            plan_different.unified_diff.contains("+\"")
                || plan_different.unified_diff.contains("+ ")
        );
    }

    #[test]
    fn idempotency_does_not_match_posture_gated_grant() {
        let policy = r#"{
  "grants": [
    {
      "src": ["autogroup:member"],
      "dst": ["autogroup:self"],
      "srcPosture": ["posture:managed"],
      "app": {"getrdx.io/cap/rdx": [{}]}
    }
  ]
}"#;
        assert!(!has_matching_grant(policy, &all_legacy_spec()).unwrap());
    }

    #[test]
    fn rejects_invalid_tailscale_grant_combinations() {
        let bad_tagged_self = PolicySpec {
            all: false,
            src: vec!["tag:ci".to_string()],
            dst: vec!["autogroup:self".to_string()],
            ..Default::default()
        };
        assert!(matches!(
            render_grant_snippet(&bad_tagged_self),
            Err(PolicyError::InvalidSpec(_))
        ));

        let bad_dst = PolicySpec {
            all: false,
            src: vec!["autogroup:member".to_string()],
            dst: vec!["autogroup:shared".to_string()],
            ..Default::default()
        };
        assert!(matches!(
            render_grant_snippet(&bad_dst),
            Err(PolicyError::InvalidSpec(_))
        ));

        let bad_mode = PolicySpec {
            all: true,
            modes: vec!["admin".to_string()],
            ..Default::default()
        };
        assert!(matches!(
            render_grant_snippet(&bad_mode),
            Err(PolicyError::InvalidSpec(_))
        ));
    }

    #[test]
    fn unified_diff_is_clean_and_accurate() {
        let old = "{\n  \"acls\": []\n}\n";
        let new = insert_grant_surgically(old, &all_legacy_spec()).unwrap();
        let diff = unified_diff(old, &new, "a/policy.hujson", "b/policy.hujson");
        assert!(diff.starts_with("--- a/policy.hujson\n+++ b/policy.hujson\n@@ "));
        assert!(diff.contains("-\"acls\": []") || diff.contains("-  \"acls\": []"));
        assert!(diff.contains("+  \"acls\": [],"));
        assert!(diff.contains("+  \"grants\": ["));
        assert_eq!(unified_diff(old, old, "a", "b"), "");
    }

    #[test]
    fn credential_and_client_debug_redacts_secrets() {
        let api_cred = CredentialSource::api_token("super-secret-api-value").unwrap();
        let api_dbg = format!("{api_cred:?}");
        assert!(!api_dbg.contains("super-secret-api-value"));
        assert!(api_dbg.contains("REDACTED"));

        let oauth_cred =
            CredentialSource::oauth_client("secret-client-id-value", "secret-client-pw-value")
                .unwrap();
        let oauth_dbg = format!("{oauth_cred:?}");
        assert!(!oauth_dbg.contains("secret-client-id-value"));
        assert!(!oauth_dbg.contains("secret-client-pw-value"));
        assert!(oauth_dbg.contains("REDACTED"));

        let client = Client::new(DEFAULT_TAILNET, oauth_cred).unwrap();
        let client_dbg = format!("{client:?}");
        assert!(!client_dbg.contains("secret-client-id-value"));
        assert!(!client_dbg.contains("secret-client-pw-value"));
    }

    #[test]
    fn credential_from_stdin_reads_and_validates() {
        let mut cursor = BufReader::new("  test-token-value \n".as_bytes());
        let cred = CredentialSource::from_stdin(&mut cursor).unwrap();
        assert!(matches!(cred, CredentialSource::ApiToken(_)));

        let mut empty = BufReader::new("   \n".as_bytes());
        assert!(matches!(
            CredentialSource::from_stdin(&mut empty),
            Err(PolicyError::MissingCredentials(_))
        ));

        let mut multiline = BufReader::new("line1\nline2\n".as_bytes());
        assert!(matches!(
            CredentialSource::from_stdin(&mut multiline),
            Err(PolicyError::MissingCredentials(_))
        ));
    }

    #[derive(Clone, Debug)]
    struct RecordedRequest {
        method: String,
        path: String,
        headers: Vec<(String, String)>,
        body: String,
    }

    impl RecordedRequest {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }
    }

    struct MockResponse {
        status: u16,
        headers: Vec<(String, String)>,
        body: String,
    }

    fn spawn_mock_server<F>(handler: F) -> (String, Arc<Mutex<Vec<RecordedRequest>>>)
    where
        F: Fn(&RecordedRequest) -> MockResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_bg = Arc::clone(&recorded);
        let handler = Arc::new(handler);

        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;

                loop {
                    let n = match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    raw.extend_from_slice(&buf[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let head = String::from_utf8_lossy(&raw[..pos]);
                            for line in head.lines().skip(1) {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(end) = header_end {
                        if raw.len() >= end + content_len {
                            break;
                        }
                    }
                }

                let Some(end) = header_end else {
                    continue;
                };
                let head = String::from_utf8_lossy(&raw[..end - 4]);
                let mut lines = head.lines();
                let first = lines.next().unwrap_or("");
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or("").to_string();
                let path = parts.next().unwrap_or("").to_string();
                let mut headers = Vec::new();
                for line in lines {
                    if let Some((k, v)) = line.split_once(':') {
                        headers.push((k.trim().to_string(), v.trim().to_string()));
                    }
                }
                let body = String::from_utf8_lossy(&raw[end..end + content_len]).to_string();
                let req = RecordedRequest {
                    method,
                    path,
                    headers,
                    body,
                };
                recorded_bg.lock().unwrap().push(req.clone());
                let resp = handler(&req);
                let reason = match resp.status {
                    200 => "OK",
                    400 => "Bad Request",
                    401 => "Unauthorized",
                    403 => "Forbidden",
                    404 => "Not Found",
                    409 => "Conflict",
                    412 => "Precondition Failed",
                    _ => "Error",
                };
                let mut wire = format!(
                    "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    resp.status,
                    reason,
                    resp.body.len()
                );
                for (k, v) in resp.headers {
                    wire.push_str(&format!("{k}: {v}\r\n"));
                }
                wire.push_str("\r\n");
                wire.push_str(&resp.body);
                let _ = stream.write_all(wire.as_bytes());
                let _ = stream.flush();
            }
        });

        (format!("http://{addr}"), recorded)
    }

    #[tokio::test]
    async fn oauth_exchange_and_check_diff_apply_happy_path() {
        let initial_policy = concat!(
            "{\n",
            "  // Tailnet policy\n",
            "  \"acls\": [\n",
            "    {\"action\": \"accept\", \"src\": [\"*\"], \"dst\": [\"*:*\"]}\n",
            "  ]\n",
            "}\n",
        )
        .to_string();
        let initial_for_srv = initial_policy.clone();

        let (base_url, recorded) = spawn_mock_server(move |req| {
            match (req.method.as_str(), req.path.as_str()) {
                ("POST", "/api/v2/oauth/token") => {
                    assert!(req.body.contains("grant_type=client_credentials"));
                    assert!(req.body.contains("client_id=test-cid"));
                    assert!(req.body.contains("client_secret=test-csec"));
                    MockResponse {
                        status: 200,
                        headers: vec![("Content-Type".into(), "application/json".into())],
                        body: r#"{"access_token":"exchanged-bearer-token","expires_in":3600}"#
                            .to_string(),
                    }
                }
                ("GET", "/api/v2/tailnet/-/settings") => {
                    assert_eq!(
                        req.header("authorization"),
                        Some("Bearer exchanged-bearer-token")
                    );
                    MockResponse {
                        status: 200,
                        headers: vec![("Content-Type".into(), "application/json".into())],
                        body: r#"{"aclsExternallyManagedOn":false,"aclsExternalLink":""}"#
                            .to_string(),
                    }
                }
                ("GET", "/api/v2/tailnet/-/acl") => {
                    assert_eq!(req.header("accept"), Some("application/hujson"));
                    MockResponse {
                        status: 200,
                        headers: vec![
                            ("Content-Type".into(), "application/hujson".into()),
                            ("ETag".into(), "\"etag-v1\"".into()),
                        ],
                        body: initial_for_srv.clone(),
                    }
                }
                ("POST", "/api/v2/tailnet/-/acl/validate") => {
                    assert_eq!(req.header("content-type"), Some("application/hujson"));
                    MockResponse {
                        status: 200,
                        headers: vec![("Content-Type".into(), "application/json".into())],
                        body: "{}".to_string(),
                    }
                }
                ("POST", path) if path.starts_with("/api/v2/tailnet/-/acl/preview?") => {
                    assert!(path.contains("type=user"));
                    assert!(path.contains("previewFor=alice%40example.com"));
                    MockResponse {
                    status: 200,
                    headers: vec![("Content-Type".into(), "application/json".into())],
                    body: r#"{"matches":[{"users":["alice@example.com"],"ports":["*:*"],"lineNumber":4,"viaGrant":true}]}"#.to_string(),
                }
                }
                ("POST", "/api/v2/tailnet/-/acl") => {
                    assert_eq!(req.header("content-type"), Some("application/hujson"));
                    assert_eq!(req.header("if-match"), Some("\"etag-v1\""));
                    assert!(req.body.contains("// Tailnet policy"));
                    assert!(req.body.contains("getrdx.io/cap/rdx"));
                    MockResponse {
                        status: 200,
                        headers: vec![
                            ("Content-Type".into(), "application/hujson".into()),
                            ("ETag".into(), "\"etag-v2\"".into()),
                        ],
                        body: req.body.clone(),
                    }
                }
                _ => MockResponse {
                    status: 404,
                    headers: vec![],
                    body: r#"{"message":"not found"}"#.to_string(),
                },
            }
        });

        let creds = CredentialSource::oauth_client("test-cid", "test-csec").unwrap();
        let client = Client::with_base_url(&base_url, "-", creds).unwrap();

        let check = run_check(&client).await.unwrap();
        assert!(!check.has_rdx_grant);
        assert_eq!(check.etag.as_deref(), Some("\"etag-v1\""));
        assert_eq!(check.gitops, GitOpsStatus::Disabled);

        let diff = run_diff(&client, &all_legacy_spec(), Some("alice@example.com"))
            .await
            .unwrap();
        assert!(!diff.already_present);
        assert!(diff.validation.valid);
        assert_eq!(diff.preview.as_ref().unwrap().matches.len(), 1);
        assert!(diff.unified_diff.contains("getrdx.io/cap/rdx"));

        let dry_apply = run_apply(&client, &all_legacy_spec(), false).await.unwrap();
        assert_eq!(dry_apply.status, ApplyStatus::NeedsConfirmation);

        let applied = run_apply(&client, &all_legacy_spec(), true).await.unwrap();
        assert_eq!(applied.status, ApplyStatus::Applied);
        assert_eq!(applied.previous_etag.as_deref(), Some("\"etag-v1\""));
        assert_eq!(applied.new_etag.as_deref(), Some("\"etag-v2\""));

        let reqs = recorded.lock().unwrap();
        let oauth_calls = reqs
            .iter()
            .filter(|r| r.path == "/api/v2/oauth/token")
            .count();
        assert_eq!(oauth_calls, 1);
        let post_acl_calls = reqs
            .iter()
            .filter(|r| r.method == "POST" && r.path == "/api/v2/tailnet/-/acl")
            .count();
        assert_eq!(post_acl_calls, 1);
    }

    #[tokio::test]
    async fn apply_refuses_remote_mutation_when_gitops_enabled() {
        let (base_url, recorded) = spawn_mock_server(|req| {
            match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/api/v2/tailnet/-/settings") => MockResponse {
                status: 200,
                headers: vec![("Content-Type".into(), "application/json".into())],
                body: r#"{"aclsExternallyManagedOn":true,"aclsExternalLink":"https://git.example.com/org/tailnet-policy"}"#.to_string(),
            },
            ("GET", "/api/v2/tailnet/-/acl") => MockResponse {
                status: 200,
                headers: vec![
                    ("Content-Type".into(), "application/hujson".into()),
                    ("ETag".into(), "\"etag-gitops\"".into()),
                ],
                body: "{\n  \"acls\": []\n}\n".to_string(),
            },
            ("POST", "/api/v2/tailnet/-/acl/validate") => MockResponse {
                status: 200,
                headers: vec![("Content-Type".into(), "application/json".into())],
                body: "{}".to_string(),
            },
            _ => MockResponse {
                status: 500,
                headers: vec![],
                body: r#"{"message":"should never mutate under GitOps"}"#.to_string(),
            },
        }
        });

        let creds = CredentialSource::api_token("test-api-token").unwrap();
        let client = Client::with_base_url(&base_url, "-", creds).unwrap();

        let report = run_apply(&client, &all_legacy_spec(), true).await.unwrap();
        assert_eq!(report.status, ApplyStatus::BlockedByGitOps);
        assert_eq!(
            report.gitops,
            GitOpsStatus::Enabled {
                external_link: Some("https://git.example.com/org/tailnet-policy".to_string())
            }
        );
        assert!(report.grant_snippet.contains("getrdx.io/cap/rdx"));
        assert!(report.unified_diff.contains("getrdx.io/cap/rdx"));

        let reqs = recorded.lock().unwrap();
        assert!(!reqs
            .iter()
            .any(|r| r.method == "POST" && r.path == "/api/v2/tailnet/-/acl"));
    }

    #[tokio::test]
    async fn apply_surfaces_412_concurrent_edit_conflict() {
        let (base_url, _) =
            spawn_mock_server(|req| match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/api/v2/tailnet/-/settings") => MockResponse {
                    status: 403,
                    headers: vec![("Content-Type".into(), "application/json".into())],
                    body: r#"{"message":"missing settings scope"}"#.to_string(),
                },
                ("GET", "/api/v2/tailnet/-/acl") => MockResponse {
                    status: 200,
                    headers: vec![
                        ("Content-Type".into(), "application/hujson".into()),
                        ("ETag".into(), "\"etag-stale\"".into()),
                    ],
                    body: "{}\n".to_string(),
                },
                ("POST", "/api/v2/tailnet/-/acl/validate") => MockResponse {
                    status: 200,
                    headers: vec![("Content-Type".into(), "application/json".into())],
                    body: "{}".to_string(),
                },
                ("POST", "/api/v2/tailnet/-/acl") => MockResponse {
                    status: 412,
                    headers: vec![("Content-Type".into(), "application/json".into())],
                    body: r#"{"message":"etag mismatch"}"#.to_string(),
                },
                _ => MockResponse {
                    status: 404,
                    headers: vec![],
                    body: String::new(),
                },
            });

        let creds = CredentialSource::api_token("test-api-token").unwrap();
        let client = Client::with_base_url(&base_url, "-", creds).unwrap();

        let err = run_apply(&client, &all_legacy_spec(), true)
            .await
            .unwrap_err();
        assert!(matches!(err, PolicyError::Conflict { .. }));
    }

    #[tokio::test]
    async fn validate_acl_reports_http_200_error_payload() {
        let (base_url, _) = spawn_mock_server(|req| {
            match (req.method.as_str(), req.path.as_str()) {
            ("POST", "/api/v2/tailnet/-/acl/validate") => MockResponse {
                status: 200,
                headers: vec![("Content-Type".into(), "application/json".into())],
                body: r#"{"message":"test failed","data":[{"user":"alice@example.com","errors":["expected deny"]}]}"#.to_string(),
            },
            _ => MockResponse {
                status: 404,
                headers: vec![],
                body: String::new(),
            },
        }
        });

        let creds = CredentialSource::api_token("test-api-token").unwrap();
        let client = Client::with_base_url(&base_url, "-", creds).unwrap();

        let err = client.validate_acl("{}").await.unwrap_err();
        match err {
            PolicyError::ValidationFailed { message, details } => {
                assert_eq!(message, "test failed");
                assert_eq!(details, vec!["alice@example.com: expected deny"]);
            }
            other => panic!("expected ValidationFailed, got {other:?}"),
        }
    }
}
