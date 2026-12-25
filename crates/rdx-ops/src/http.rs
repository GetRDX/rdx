//! Shared HTTPS client builder using the workspace's `rustls` + `ring` provider and the
//! operating system's certificate verifier (`rustls-platform-verifier`), matching `rdx-account`
//! and `rdx-guest-link` so no secondary TLS or crypto stack enters the graph.

use rustls::ClientConfig;
use rustls_platform_verifier::BuilderVerifierExt;
use std::sync::{Arc, OnceLock};

/// A `reqwest::ClientBuilder` preconfigured with `rustls` (`ring` provider) and the platform
/// trust store. Returns `None` if the platform certificate verifier could not be initialized.
pub(crate) fn client_builder() -> Option<reqwest::ClientBuilder> {
    static TLS: OnceLock<Option<Arc<ClientConfig>>> = OnceLock::new();
    let tls = TLS
        .get_or_init(|| {
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let config = ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .ok()?
                .with_platform_verifier()
                .ok()?
                .with_no_client_auth();
            Some(Arc::new(config))
        })
        .clone()?;
    Some(reqwest::Client::builder().tls_backend_preconfigured(ClientConfig::clone(&tls)))
}
