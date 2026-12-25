//! One request to the account service: TLS 1.3 with the `ring` provider and the platform's
//! verifier, no redirects and no proxy, a limit on connecting and on the whole request, and a
//! bounded answer. Each names this program and its system as `rdx/<version> (<system>)`, the
//! form the service names a device's session by (`docs/account-sessions.md`). Each runs on a
//! thread and a runtime of its own, so a caller that runs on a runtime of its own, or on the
//! interface's worker, waits for it the same way.

use std::io;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use reqwest::header::{HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use rustls::ClientConfig;
use rustls_platform_verifier::BuilderVerifierExt;
use serde::Serialize;
use zeroize::Zeroizing;

use crate::Service;

const CONNECT_LIMIT: Duration = Duration::from_secs(5);
const REQUEST_LIMIT: Duration = Duration::from_secs(15);
/// More than a session or a plan takes.
const ANSWER_LIMIT: usize = 16 * 1024;
/// The system this build runs on, as the service's device names spell it.
#[cfg(target_os = "macos")]
const SYSTEM: Option<&str> = Some("macOS");
#[cfg(target_os = "windows")]
const SYSTEM: Option<&str> = Some("Windows");
#[cfg(target_os = "linux")]
const SYSTEM: Option<&str> = Some("Linux");
#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
const SYSTEM: Option<&str> = None;

/// What the service answered.
pub(crate) struct Answer {
    pub status: u16,
    pub body: Zeroizing<Vec<u8>>,
}

/// Not reached, no answer in time, or an answer too long to be one.
#[derive(Debug)]
pub(crate) struct Unreached;

/// Serializes `value` into a single pre-sized zeroizing buffer so no intermediate reallocation
/// frees an unzeroized copy of a token or sign-in code.
pub(crate) fn json_bytes<T: Serialize>(value: &T) -> io::Result<Zeroizing<Vec<u8>>> {
    struct Counted(usize);
    impl io::Write for Counted {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut counted = Counted(0);
    serde_json::to_writer(&mut counted, value).map_err(io::Error::other)?;
    let mut bytes = Zeroizing::new(Vec::with_capacity(counted.0));
    serde_json::to_writer(&mut *bytes, value).map_err(io::Error::other)?;
    Ok(bytes)
}

#[derive(Serialize)]
struct RefreshBody<'a> {
    refresh_token: &'a str,
}

/// Encodes a refresh-token request body directly into a single pre-sized zeroizing buffer.
pub(crate) fn refresh_body(refresh_token: &str) -> io::Result<Zeroizing<Vec<u8>>> {
    json_bytes(&RefreshBody { refresh_token })
}

/// POSTs `body` to `url` with the service's key and, where given, the user's access token.
pub(crate) fn post(
    service: &Service,
    url: &str,
    bearer: Option<&str>,
    body: &[u8],
) -> Result<Answer, Unreached> {
    send(
        service,
        url,
        bearer,
        Some(body),
        ANSWER_LIMIT,
        REQUEST_LIMIT,
    )
}

/// POSTs as [`post`] does, given at most `within` (and never more than [`post`] is) for the
/// whole request.
pub(crate) fn post_within(
    service: &Service,
    url: &str,
    bearer: Option<&str>,
    body: &[u8],
    within: Duration,
) -> Result<Answer, Unreached> {
    let within = within.min(REQUEST_LIMIT);
    send(service, url, bearer, Some(body), ANSWER_LIMIT, within)
}

/// GETs `url` as [`post`] sends, taking an answer of up to `limit` bytes.
pub(crate) fn get(
    service: &Service,
    url: &str,
    bearer: Option<&str>,
    limit: usize,
) -> Result<Answer, Unreached> {
    send(service, url, bearer, None, limit, REQUEST_LIMIT)
}

fn send(
    service: &Service,
    url: &str,
    bearer: Option<&str>,
    body: Option<&[u8]>,
    limit: usize,
    within: Duration,
) -> Result<Answer, Unreached> {
    let mut apikey = HeaderValue::from_str(service.anon_key()).map_err(|_| Unreached)?;
    apikey.set_sensitive(true);
    let bearer = bearer
        .map(|token| {
            let text = Zeroizing::new(format!("Bearer {token}"));
            let mut value = HeaderValue::from_str(&text).map_err(|_| Unreached)?;
            value.set_sensitive(true);
            Ok(value)
        })
        .transpose()?;
    let url = reqwest::Url::parse(url).map_err(|_| Unreached)?;
    let client = client().ok_or(Unreached)?;
    std::thread::scope(|scope| {
        scope
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|_| Unreached)?;
                runtime.block_on(async move {
                    let mut request = match body {
                        Some([]) => client
                            .post(url)
                            .header(CONTENT_TYPE, "application/json")
                            .body(&b""[..]),
                        // `reqwest::Body` requires an owned buffer; convert only after URL,
                        // headers, client, and runtime setup have all succeeded.
                        Some(body) => client
                            .post(url)
                            .header(CONTENT_TYPE, "application/json")
                            .body(body.to_vec()),
                        None => client.get(url),
                    }
                    .header("apikey", apikey)
                    .timeout(within);
                    if let Some(bearer) = bearer {
                        request = request.header(AUTHORIZATION, bearer);
                    }
                    let mut response = request.send().await.map_err(|_| Unreached)?;
                    let status = response.status().as_u16();
                    if response
                        .content_length()
                        .is_some_and(|len| len > limit as u64)
                    {
                        return Err(Unreached);
                    }
                    let initial = response
                        .content_length()
                        .and_then(|len| usize::try_from(len).ok())
                        .unwrap_or_else(|| limit.min(ANSWER_LIMIT));
                    let mut answer = Zeroizing::new(Vec::with_capacity(initial));
                    while let Some(chunk) = response.chunk().await.map_err(|_| Unreached)? {
                        if answer.len().saturating_add(chunk.len()) > limit {
                            return Err(Unreached);
                        }
                        answer.extend_from_slice(&chunk);
                    }
                    Ok(Answer {
                        status,
                        body: answer,
                    })
                })
            })
            .join()
            .unwrap_or(Err(Unreached))
    })
}

/// A client for one request. Its connections belong to the runtime the request runs on, so
/// none is kept for the next; the TLS configuration is built once. One that cannot be built
/// reaches nothing.
fn client() -> Option<reqwest::Client> {
    static TLS: OnceLock<Option<Arc<ClientConfig>>> = OnceLock::new();
    let tls = TLS
        .get_or_init(|| {
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let config = ClientConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13])
                .ok()?
                .with_platform_verifier()
                .ok()?
                .with_no_client_auth();
            Some(Arc::new(config))
        })
        .clone()?;
    reqwest::Client::builder()
        .tls_backend_preconfigured(ClientConfig::clone(&tls))
        .user_agent(user_agent())
        .connect_timeout(CONNECT_LIMIT)
        .timeout(REQUEST_LIMIT)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .ok()
}

/// `rdx/<version> (<system>)`, or `rdx/<version>` on a system the service does not name.
fn user_agent() -> String {
    let version = env!("CARGO_PKG_VERSION");
    match SYSTEM {
        Some(system) => format!("rdx/{version} ({system})"),
        None => format!("rdx/{version}"),
    }
}
