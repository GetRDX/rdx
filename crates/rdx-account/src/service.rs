//! The account service: the Supabase project the site signs in to, its auth endpoints and the
//! `app-plan` function. A build names it at compile time (`build.rs`); nothing read at run time
//! replaces it.

use zeroize::Zeroizing;

/// The address and public key this build was compiled with, checked by `build.rs`.
const BUILT_IN_URL: Option<&str> = option_env!("RDX_ACCOUNT_URL");
const BUILT_IN_ANON_KEY: Option<&str> = option_env!("RDX_ACCOUNT_ANON_KEY");

/// An address that may carry a token: `https://`, or `http://` on a loopback IP address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    base: String,
    anon_key: Zeroizing<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceError {
    /// The build names no service.
    Missing,
    /// Not `https://`, or `http://` on an address other than a loopback one.
    Address,
}

impl Service {
    pub fn new(url: &str, anon_key: &str) -> Result<Self, ServiceError> {
        let base = url.strip_suffix('/').unwrap_or(url);
        let bad_authority = base
            .split_once("://")
            .is_none_or(|(_, rest)| rest.is_empty() || rest.contains(['/', '?', '#', '\\', '@']));
        if bad_authority || rdx_control::guest::billing_address(base).is_err() {
            return Err(ServiceError::Address);
        }
        Ok(Self {
            base: base.to_owned(),
            anon_key: Zeroizing::new(anon_key.to_owned()),
        })
    }

    /// The service this build was compiled to use.
    pub fn built_in() -> Result<Self, ServiceError> {
        match (BUILT_IN_URL, BUILT_IN_ANON_KEY) {
            (Some(url), Some(key)) => Self::new(url, key),
            _ => Err(ServiceError::Missing),
        }
    }

    pub(crate) fn auth(&self, path: &str) -> String {
        format!("{}/auth/v1/{path}", self.base)
    }

    pub(crate) fn function(&self, name: &str) -> String {
        format!("{}/functions/v1/{name}", self.base)
    }

    /// A query of the service's tables, which show a user only their own rows.
    pub(crate) fn rest(&self, query: &str) -> String {
        format!("{}/rest/v1/{query}", self.base)
    }

    pub(crate) fn anon_key(&self) -> &str {
        &self.anon_key
    }
}
