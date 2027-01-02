use crate::tailscale_policy::{
    PolicyError, API_BASE_URL, DEFAULT_TAILNET, ENV_API_KEY, ENV_OAUTH_CLIENT_ID,
    ENV_OAUTH_CLIENT_SECRET,
};
use reqwest::header::{HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE, ETAG, IF_MATCH};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use std::io::{BufRead, Read};
use std::time::Duration;
use tokio::sync::Mutex;
use zeroize::Zeroizing;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_POLICY_BYTES: usize = 16 * 1024 * 1024;
const MAX_API_JSON_BYTES: usize = 2 * 1024 * 1024;
const MAX_STDIN_TOKEN_BYTES: u64 = 4096;

#[derive(Clone)]
pub enum CredentialSource {
    OAuthClient {
        client_id: Zeroizing<String>,
        client_secret: Zeroizing<String>,
    },
    ApiToken(Zeroizing<String>),
}

impl fmt::Debug for CredentialSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OAuthClient { .. } => f
                .debug_struct("CredentialSource::OAuthClient")
                .field("client_id", &"[REDACTED]")
                .field("client_secret", &"[REDACTED]")
                .finish(),
            Self::ApiToken(_) => f
                .debug_tuple("CredentialSource::ApiToken")
                .field(&"[REDACTED]")
                .finish(),
        }
    }
}

impl CredentialSource {
    pub fn api_token(token: impl Into<String>) -> Result<Self, PolicyError> {
        let mut raw = Zeroizing::new(token.into());
        let trimmed = raw.trim().to_string();
        let cleaned = Zeroizing::new(trimmed);
        *raw = String::new();
        validate_secret_value(&cleaned, "API token")?;
        Ok(Self::ApiToken(cleaned))
    }

    pub fn oauth_client(
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
    ) -> Result<Self, PolicyError> {
        let mut raw_id = Zeroizing::new(client_id.into());
        let id = Zeroizing::new(raw_id.trim().to_string());
        *raw_id = String::new();
        validate_secret_value(&id, "OAuth client ID")?;

        let mut raw_secret = Zeroizing::new(client_secret.into());
        let secret = Zeroizing::new(raw_secret.trim().to_string());
        *raw_secret = String::new();
        validate_secret_value(&secret, "OAuth client secret")?;

        Ok(Self::OAuthClient {
            client_id: id,
            client_secret: secret,
        })
    }

    pub fn from_env() -> Result<Self, PolicyError> {
        let id_env = std::env::var(ENV_OAUTH_CLIENT_ID).ok().map(Zeroizing::new);
        let secret_env = std::env::var(ENV_OAUTH_CLIENT_SECRET)
            .ok()
            .map(Zeroizing::new);
        let has_id = id_env.as_ref().is_some_and(|v| !v.trim().is_empty());
        let has_secret = secret_env.as_ref().is_some_and(|v| !v.trim().is_empty());

        if has_id || has_secret {
            if !(has_id && has_secret) {
                return Err(PolicyError::MissingCredentials(format!(
                    "Both {ENV_OAUTH_CLIENT_ID} and {ENV_OAUTH_CLIENT_SECRET} must be set for OAuth client authentication."
                )));
            }
            let id = id_env.unwrap_or_else(|| Zeroizing::new(String::new()));
            let secret = secret_env.unwrap_or_else(|| Zeroizing::new(String::new()));
            return Self::oauth_client(id.as_str(), secret.as_str());
        }

        if let Ok(token) = std::env::var(ENV_API_KEY) {
            let token = Zeroizing::new(token);
            if !token.trim().is_empty() {
                return Self::api_token(token.as_str());
            }
        }

        Err(PolicyError::MissingCredentials(format!(
            "No Tailscale API credentials found. Set {ENV_OAUTH_CLIENT_ID} and {ENV_OAUTH_CLIENT_SECRET}, set {ENV_API_KEY}, or pass --token-stdin."
        )))
    }

    pub fn from_stdin(reader: &mut impl BufRead) -> Result<Self, PolicyError> {
        let mut buf = Zeroizing::new(String::new());
        let mut limited = reader.take(MAX_STDIN_TOKEN_BYTES + 1);
        limited.read_to_string(&mut buf).map_err(|err| {
            PolicyError::MissingCredentials(format!("Failed to read token from stdin: {err}"))
        })?;
        if buf.len() as u64 > MAX_STDIN_TOKEN_BYTES {
            return Err(PolicyError::MissingCredentials(
                "Token read from stdin exceeded maximum allowed length.".to_string(),
            ));
        }
        let first_line = buf
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("");
        if first_line.is_empty() {
            return Err(PolicyError::MissingCredentials(
                "No token received on stdin.".to_string(),
            ));
        }
        let non_empty_lines = buf.lines().filter(|line| !line.trim().is_empty()).count();
        if non_empty_lines > 1 {
            return Err(PolicyError::MissingCredentials(
                "Expected a single token line on stdin.".to_string(),
            ));
        }
        Self::api_token(first_line)
    }
}

fn validate_secret_value(value: &str, label: &str) -> Result<(), PolicyError> {
    if value.is_empty() {
        return Err(PolicyError::MissingCredentials(format!(
            "{label} cannot be empty."
        )));
    }
    if value.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(PolicyError::MissingCredentials(format!(
            "{label} contains invalid control characters."
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TailnetSettings {
    #[serde(default, rename = "aclsExternallyManagedOn")]
    pub acls_externally_managed_on: bool,
    #[serde(default, rename = "aclsExternalLink")]
    pub acls_external_link: Option<String>,
}

impl TailnetSettings {
    fn normalized(mut self) -> Self {
        self.acls_external_link = self
            .acls_external_link
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PolicyDocument {
    pub hujson: String,
    pub etag: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ValidationReport {
    pub valid: bool,
    pub message: Option<String>,
    pub warnings: Vec<String>,
}

impl ValidationReport {
    pub fn ok() -> Self {
        Self {
            valid: true,
            message: None,
            warnings: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PreviewMatch {
    pub users: Vec<String>,
    pub ports: Vec<String>,
    pub line_number: Option<u64>,
    pub via_grant: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PreviewReport {
    pub preview_type: String,
    pub preview_for: String,
    pub matches: Vec<PreviewMatch>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SetAclResponse {
    pub etag: Option<String>,
    pub hujson: String,
}

#[derive(Deserialize)]
struct OAuthTokenResponse {
    access_token: String,
}

#[derive(Deserialize)]
struct ApiErrorBody {
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    data: Option<Value>,
}

pub struct Client {
    http: reqwest::Client,
    base_url: String,
    tailnet: String,
    credentials: CredentialSource,
    cached_bearer: Mutex<Option<Zeroizing<String>>>,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("base_url", &self.base_url)
            .field("tailnet", &self.tailnet)
            .field("credentials", &self.credentials)
            .field("cached_bearer", &"[REDACTED]")
            .finish()
    }
}

impl Client {
    pub fn new(
        tailnet: impl Into<String>,
        credentials: CredentialSource,
    ) -> Result<Self, PolicyError> {
        Self::build(API_BASE_URL.to_string(), tailnet.into(), credentials, true)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn with_base_url(
        base_url: impl Into<String>,
        tailnet: impl Into<String>,
        credentials: CredentialSource,
    ) -> Result<Self, PolicyError> {
        let base = base_url.into();
        let trimmed = base.trim_end_matches('/').to_string();
        let is_loopback_http = trimmed.starts_with("http://127.0.0.1:")
            || trimmed.starts_with("http://[::1]:")
            || trimmed.starts_with("http://localhost:");
        if !trimmed.starts_with("https://") && !is_loopback_http {
            return Err(PolicyError::InvalidSpec(
                "Test base URL must use https:// or loopback http://.".to_string(),
            ));
        }
        Self::build(trimmed, tailnet.into(), credentials, !is_loopback_http)
    }

    fn build(
        base_url: String,
        tailnet: String,
        credentials: CredentialSource,
        https_only: bool,
    ) -> Result<Self, PolicyError> {
        let tailnet = normalize_tailnet(&tailnet)?;
        let builder = crate::http::client_builder().ok_or(PolicyError::HttpClientUnavailable)?;
        let http = builder
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .https_only(https_only)
            .user_agent(concat!("rdx/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|err| PolicyError::Transport(sanitize_reqwest_error(&err)))?;
        Ok(Self {
            http,
            base_url,
            tailnet,
            credentials,
            cached_bearer: Mutex::new(None),
        })
    }

    pub fn tailnet(&self) -> &str {
        &self.tailnet
    }

    fn tailnet_path(&self, suffix: &str) -> String {
        let encoded = percent_encode_component(&self.tailnet);
        format!("{}/api/v2/tailnet/{encoded}/{suffix}", self.base_url)
    }

    async fn bearer_token(&self) -> Result<Zeroizing<String>, PolicyError> {
        let mut guard = self.cached_bearer.lock().await;
        if let Some(token) = guard.as_ref() {
            return Ok(token.clone());
        }
        let resolved = match &self.credentials {
            CredentialSource::ApiToken(token) => token.clone(),
            CredentialSource::OAuthClient {
                client_id,
                client_secret,
            } => self.exchange_oauth_token(client_id, client_secret).await?,
        };
        *guard = Some(resolved.clone());
        Ok(resolved)
    }

    async fn exchange_oauth_token(
        &self,
        client_id: &Zeroizing<String>,
        client_secret: &Zeroizing<String>,
    ) -> Result<Zeroizing<String>, PolicyError> {
        let url = format!("{}/api/v2/oauth/token", self.base_url);
        let body = Zeroizing::new(format!(
            "grant_type=client_credentials&client_id={}&client_secret={}",
            form_encode(client_id),
            form_encode(client_secret),
        ));
        let response = self
            .http
            .post(&url)
            .header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/x-www-form-urlencoded"),
            )
            .header(ACCEPT, HeaderValue::from_static("application/json"))
            .body(body.as_bytes().to_vec())
            .send()
            .await
            .map_err(|err| PolicyError::Transport(sanitize_reqwest_error(&err)))?;

        let status = response.status();
        let bytes = read_bounded_bytes(response, MAX_API_JSON_BYTES).await?;
        if !status.is_success() {
            return Err(map_error_status(status, &bytes, false));
        }

        let mut parsed: OAuthTokenResponse = serde_json::from_slice(&bytes).map_err(|err| {
            PolicyError::UnexpectedResponse(format!(
                "Failed to parse Tailscale OAuth token response: {err}"
            ))
        })?;
        let token = Zeroizing::new(std::mem::take(&mut parsed.access_token));
        if token.trim().is_empty() || token.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(PolicyError::UnexpectedResponse(
                "Tailscale OAuth token response contained an empty or invalid access_token."
                    .to_string(),
            ));
        }
        Ok(token)
    }

    fn auth_header(token: &Zeroizing<String>) -> Result<HeaderValue, PolicyError> {
        let header_str = Zeroizing::new(format!("Bearer {}", token.as_str()));
        HeaderValue::from_str(header_str.as_str()).map_err(|_| {
            PolicyError::MissingCredentials(
                "Tailscale credential cannot be encoded as an HTTP Authorization header."
                    .to_string(),
            )
        })
    }

    pub async fn get_settings(&self) -> Result<TailnetSettings, PolicyError> {
        let token = self.bearer_token().await?;
        let auth = Self::auth_header(&token)?;
        let url = self.tailnet_path("settings");
        let response = self
            .http
            .get(&url)
            .header(AUTHORIZATION, auth)
            .header(ACCEPT, HeaderValue::from_static("application/json"))
            .send()
            .await
            .map_err(|err| PolicyError::Transport(sanitize_reqwest_error(&err)))?;

        let status = response.status();
        let bytes = read_bounded_bytes(response, MAX_API_JSON_BYTES).await?;
        if !status.is_success() {
            return Err(map_error_status(status, &bytes, false));
        }
        let settings: TailnetSettings = serde_json::from_slice(&bytes).map_err(|err| {
            PolicyError::UnexpectedResponse(format!(
                "Failed to parse tailnet settings response: {err}"
            ))
        })?;
        Ok(settings.normalized())
    }

    pub async fn get_acl(&self) -> Result<PolicyDocument, PolicyError> {
        let token = self.bearer_token().await?;
        let auth = Self::auth_header(&token)?;
        let url = self.tailnet_path("acl");
        let response = self
            .http
            .get(&url)
            .header(AUTHORIZATION, auth)
            .header(ACCEPT, HeaderValue::from_static("application/hujson"))
            .send()
            .await
            .map_err(|err| PolicyError::Transport(sanitize_reqwest_error(&err)))?;

        let status = response.status();
        let etag = extract_etag(response.headers());
        let bytes = read_bounded_bytes(response, MAX_POLICY_BYTES).await?;
        if !status.is_success() {
            return Err(map_error_status(status, &bytes, false));
        }
        let hujson = String::from_utf8(bytes).map_err(|_| {
            PolicyError::UnexpectedResponse(
                "Tailscale policy response was not valid UTF-8.".to_string(),
            )
        })?;
        Ok(PolicyDocument { hujson, etag })
    }

    pub async fn validate_acl(&self, hujson: &str) -> Result<ValidationReport, PolicyError> {
        let token = self.bearer_token().await?;
        let auth = Self::auth_header(&token)?;
        let url = self.tailnet_path("acl/validate");
        let response = self
            .http
            .post(&url)
            .header(AUTHORIZATION, auth)
            .header(CONTENT_TYPE, HeaderValue::from_static("application/hujson"))
            .header(ACCEPT, HeaderValue::from_static("application/json"))
            .body(hujson.as_bytes().to_vec())
            .send()
            .await
            .map_err(|err| PolicyError::Transport(sanitize_reqwest_error(&err)))?;

        let status = response.status();
        let bytes = read_bounded_bytes(response, MAX_API_JSON_BYTES).await?;
        if !status.is_success() {
            return Err(map_error_status(status, &bytes, true));
        }

        if bytes.is_empty() {
            return Ok(ValidationReport::ok());
        }
        let parsed: ApiErrorBody = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(_) => return Ok(ValidationReport::ok()),
        };
        let details = extract_validation_details(parsed.data.as_ref());
        let message = parsed
            .message
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty());

        if message.is_some() || !details.is_empty() {
            return Err(PolicyError::ValidationFailed {
                message: message
                    .unwrap_or_else(|| "Tailscale policy validation failed.".to_string()),
                details,
            });
        }
        Ok(ValidationReport::ok())
    }

    pub async fn preview_acl(
        &self,
        hujson: &str,
        preview_type: &str,
        preview_for: &str,
    ) -> Result<PreviewReport, PolicyError> {
        if !matches!(preview_type, "user" | "ipport") {
            return Err(PolicyError::InvalidSpec(format!(
                "Invalid preview type '{preview_type}'. Expected 'user' or 'ipport'."
            )));
        }
        let trimmed_for = preview_for.trim();
        if trimmed_for.is_empty() || trimmed_for.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(PolicyError::InvalidSpec(
                "Invalid preview target value.".to_string(),
            ));
        }

        let token = self.bearer_token().await?;
        let auth = Self::auth_header(&token)?;
        let url = format!(
            "{}?type={}&previewFor={}",
            self.tailnet_path("acl/preview"),
            percent_encode_component(preview_type),
            percent_encode_component(trimmed_for),
        );
        let response = self
            .http
            .post(&url)
            .header(AUTHORIZATION, auth)
            .header(CONTENT_TYPE, HeaderValue::from_static("application/hujson"))
            .header(ACCEPT, HeaderValue::from_static("application/json"))
            .body(hujson.as_bytes().to_vec())
            .send()
            .await
            .map_err(|err| PolicyError::Transport(sanitize_reqwest_error(&err)))?;

        let status = response.status();
        let bytes = read_bounded_bytes(response, MAX_API_JSON_BYTES).await?;
        if !status.is_success() {
            return Err(map_error_status(status, &bytes, false));
        }

        let value: Value = serde_json::from_slice(&bytes).map_err(|err| {
            PolicyError::UnexpectedResponse(format!(
                "Failed to parse Tailscale policy preview response: {err}"
            ))
        })?;
        let matches = parse_preview_matches(&value);
        Ok(PreviewReport {
            preview_type: preview_type.to_string(),
            preview_for: trimmed_for.to_string(),
            matches,
        })
    }

    pub async fn set_acl(&self, hujson: &str, etag: &str) -> Result<SetAclResponse, PolicyError> {
        let trimmed_etag = etag.trim();
        if trimmed_etag.is_empty() || trimmed_etag.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(PolicyError::InvalidSpec(
                "A valid ETag is required for If-Match optimistic locking.".to_string(),
            ));
        }
        let if_match = HeaderValue::from_str(trimmed_etag).map_err(|_| {
            PolicyError::InvalidSpec("ETag cannot be encoded as an If-Match header.".to_string())
        })?;

        let token = self.bearer_token().await?;
        let auth = Self::auth_header(&token)?;
        let url = self.tailnet_path("acl");
        let response = self
            .http
            .post(&url)
            .header(AUTHORIZATION, auth)
            .header(CONTENT_TYPE, HeaderValue::from_static("application/hujson"))
            .header(ACCEPT, HeaderValue::from_static("application/hujson"))
            .header(IF_MATCH, if_match)
            .body(hujson.as_bytes().to_vec())
            .send()
            .await
            .map_err(|err| PolicyError::Transport(sanitize_reqwest_error(&err)))?;

        let status = response.status();
        let new_etag = extract_etag(response.headers());
        let bytes = read_bounded_bytes(response, MAX_POLICY_BYTES).await?;
        if !status.is_success() {
            return Err(map_error_status(status, &bytes, false));
        }
        let body = String::from_utf8(bytes).map_err(|_| {
            PolicyError::UnexpectedResponse(
                "Tailscale set ACL response was not valid UTF-8.".to_string(),
            )
        })?;
        Ok(SetAclResponse {
            etag: new_etag,
            hujson: body,
        })
    }
}

fn normalize_tailnet(raw: &str) -> Result<String, PolicyError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(DEFAULT_TAILNET.to_string());
    }
    if trimmed == ".."
        || trimmed == "."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('?')
        || trimmed.contains('#')
        || trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f)
    {
        return Err(PolicyError::InvalidTailnet(
            "Invalid tailnet identifier. Use '-' or a valid Tailscale tailnet ID.".to_string(),
        ));
    }
    Ok(trimmed.to_string())
}

fn extract_etag(headers: &reqwest::header::HeaderMap) -> Option<String> {
    headers
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

async fn read_bounded_bytes(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, PolicyError> {
    let mut out = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| PolicyError::Transport(sanitize_reqwest_error(&err)))?
    {
        if out.len().saturating_add(chunk.len()) > limit {
            return Err(PolicyError::UnexpectedResponse(
                "Tailscale API response exceeded maximum allowed size.".to_string(),
            ));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn sanitize_reqwest_error(err: &reqwest::Error) -> String {
    if err.is_timeout() {
        "Tailscale API request timed out.".to_string()
    } else if err.is_connect() {
        "Could not connect to the Tailscale API.".to_string()
    } else if err.is_redirect() {
        "Tailscale API returned an unexpected redirect.".to_string()
    } else {
        "Tailscale API transport request failed.".to_string()
    }
}

fn map_error_status(status: StatusCode, body: &[u8], is_validate_endpoint: bool) -> PolicyError {
    let parsed: Option<ApiErrorBody> = serde_json::from_slice(body).ok();
    let api_message = parsed
        .as_ref()
        .and_then(|b| b.message.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let details = parsed
        .as_ref()
        .and_then(|b| b.data.as_ref())
        .map(|d| extract_validation_details(Some(d)))
        .unwrap_or_default();

    let mentions_gitops = api_message.as_deref().is_some_and(|m| {
        let lower = m.to_ascii_lowercase();
        lower.contains("externally managed")
            || lower.contains("gitops")
            || lower.contains("read-only")
    });

    match status {
        StatusCode::UNAUTHORIZED => PolicyError::Unauthorized(api_message.unwrap_or_else(|| {
            "Tailscale API rejected the credentials (HTTP 401).".to_string()
        })),
        StatusCode::FORBIDDEN => {
            if mentions_gitops {
                PolicyError::GitOpsManaged {
                    external_link: None,
                    message: api_message.unwrap_or_else(|| {
                        "Tailnet policy is externally managed via GitOps and cannot be modified via the API."
                            .to_string()
                    }),
                }
            } else {
                PolicyError::Forbidden(api_message.unwrap_or_else(|| {
                    "Tailscale API denied access (HTTP 403). Check OAuth client scopes (policy_file, devices:core:read, devices:posture_attributes)."
                        .to_string()
                }))
            }
        }
        StatusCode::NOT_FOUND => PolicyError::NotFound(api_message.unwrap_or_else(|| {
            "Tailscale tailnet or endpoint was not found (HTTP 404).".to_string()
        })),
        StatusCode::PRECONDITION_FAILED => PolicyError::Conflict {
            message: api_message.unwrap_or_else(|| {
                "Policy was modified concurrently (HTTP 412 Precondition Failed). Re-run diff/apply to reload the latest ETag."
                    .to_string()
            }),
        },
        StatusCode::CONFLICT => {
            if mentions_gitops {
                PolicyError::GitOpsManaged {
                    external_link: None,
                    message: api_message.unwrap_or_else(|| {
                        "Tailnet policy is externally managed via GitOps (HTTP 409).".to_string()
                    }),
                }
            } else {
                PolicyError::Conflict {
                    message: api_message.unwrap_or_else(|| {
                        "Policy update conflicted with the current tailnet state (HTTP 409)."
                            .to_string()
                    }),
                }
            }
        }
        StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => {
            if is_validate_endpoint || !details.is_empty() || api_message.is_some() {
                PolicyError::ValidationFailed {
                    message: api_message.unwrap_or_else(|| {
                        format!("Tailscale policy validation failed (HTTP {}).", status.as_u16())
                    }),
                    details,
                }
            } else {
                PolicyError::ApiStatus {
                    status: status.as_u16(),
                    message: format!("Tailscale API returned HTTP {}.", status.as_u16()),
                }
            }
        }
        _ => PolicyError::ApiStatus {
            status: status.as_u16(),
            message: api_message.unwrap_or_else(|| {
                format!("Tailscale API returned HTTP {}.", status.as_u16())
            }),
        },
    }
}

fn extract_validation_details(data: Option<&Value>) -> Vec<String> {
    let Some(data) = data else {
        return Vec::new();
    };
    let mut out = Vec::new();
    match data {
        Value::Array(items) => {
            for item in items {
                match item {
                    Value::String(s) if !s.trim().is_empty() => out.push(s.trim().to_string()),
                    Value::Object(obj) => {
                        let user = obj.get("user").and_then(Value::as_str);
                        if let Some(errors) = obj.get("errors").and_then(Value::as_array) {
                            for err in errors {
                                if let Some(msg) = err.as_str() {
                                    if let Some(u) = user {
                                        out.push(format!("{u}: {msg}"));
                                    } else {
                                        out.push(msg.to_string());
                                    }
                                }
                            }
                        } else if let Some(msg) = obj.get("message").and_then(Value::as_str) {
                            out.push(msg.to_string());
                        }
                    }
                    _ => {}
                }
            }
        }
        Value::String(s) if !s.trim().is_empty() => out.push(s.trim().to_string()),
        _ => {}
    }
    out
}

fn parse_preview_matches(value: &Value) -> Vec<PreviewMatch> {
    let Some(arr) = value.get("matches").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let users = obj
            .get("users")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let ports = obj
            .get("ports")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let line_number = obj.get("lineNumber").and_then(Value::as_u64);
        let via_grant = obj
            .get("viaGrant")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        out.push(PreviewMatch {
            users,
            ports,
            line_number,
            via_grant,
        });
    }
    out
}

pub(crate) fn percent_encode_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(hex_upper(byte >> 4));
            out.push(hex_upper(byte & 0x0f));
        }
    }
    out
}

fn form_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'*') {
            out.push(byte as char);
        } else if byte == b' ' {
            out.push('+');
        } else {
            out.push('%');
            out.push(hex_upper(byte >> 4));
            out.push(hex_upper(byte & 0x0f));
        }
    }
    out
}

fn hex_upper(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        10..=15 => (b'A' + (nibble - 10)) as char,
        _ => '0',
    }
}
