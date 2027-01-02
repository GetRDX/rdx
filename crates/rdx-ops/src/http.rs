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

const MAX_GITHUB_REDIRECTS: usize = 3;
const GITHUB_ASSET_HOSTS: &[&str] = &[
    "release-assets.githubusercontent.com",
    "objects.githubusercontent.com",
    "github-releases.githubusercontent.com",
];

fn is_plain_github_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn github_releases_segments(url: &reqwest::Url) -> Option<(&str, &str, bool)> {
    if url.scheme() != "https"
        || !url
            .host_str()
            .is_some_and(|host| host.eq_ignore_ascii_case("github.com"))
        || url.port_or_known_default() != Some(443)
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let path = url.path().strip_prefix('/')?;
    let mut parts = path.split('/');
    let owner = parts.next()?;
    let repo = parts.next()?;
    let releases = parts.next()?;
    if !is_plain_github_segment(owner)
        || !is_plain_github_segment(repo)
        || !releases.eq_ignore_ascii_case("releases")
    {
        return None;
    }
    let rest: Vec<&str> = parts.collect();
    let is_base = rest.is_empty() || (rest.len() == 1 && rest[0].is_empty());
    Some((owner, repo, is_base))
}

pub(crate) fn is_github_releases_base(url: &reqwest::Url) -> bool {
    github_releases_segments(url).is_some_and(|(_, _, is_base)| is_base)
}

pub(crate) fn github_releases_prefix(url: &reqwest::Url) -> Option<String> {
    let (owner, repo, _) = github_releases_segments(url)?;
    Some(format!("/{owner}/{repo}/releases/"))
}

pub(crate) fn is_allowed_github_redirect(prefix: &str, target: &reqwest::Url) -> bool {
    if target.scheme() != "https"
        || target.port_or_known_default() != Some(443)
        || !target.username().is_empty()
        || target.password().is_some()
    {
        return false;
    }
    let Some(host) = target.host_str() else {
        return false;
    };
    if host.eq_ignore_ascii_case("github.com") {
        let path = target.path();
        return path.len() >= prefix.len()
            && path[..prefix.len()].eq_ignore_ascii_case(prefix)
            && !path.split('/').any(|segment| segment == "..");
    }
    GITHUB_ASSET_HOSTS
        .iter()
        .any(|allowed| host.eq_ignore_ascii_case(allowed))
}

pub(crate) fn download_redirect_policy(initial_url: &reqwest::Url) -> reqwest::redirect::Policy {
    let Some(prefix) = github_releases_prefix(initial_url) else {
        return reqwest::redirect::Policy::none();
    };
    reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= MAX_GITHUB_REDIRECTS {
            attempt.error("too many redirects")
        } else if is_allowed_github_redirect(&prefix, attempt.url()) {
            attempt.follow()
        } else {
            attempt.error("disallowed redirect target")
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::Url;

    #[test]
    fn identifies_github_releases_bases_and_prefixes() {
        let base = Url::parse("https://github.com/GetRDX/rdx/releases/").unwrap();
        assert!(is_github_releases_base(&base));
        assert_eq!(
            github_releases_prefix(&base).as_deref(),
            Some("/GetRDX/rdx/releases/")
        );

        let asset =
            Url::parse("https://github.com/GetRDX/rdx/releases/download/v0.3.0/manifest.json")
                .unwrap();
        assert!(!is_github_releases_base(&asset));
        assert_eq!(
            github_releases_prefix(&asset).as_deref(),
            Some("/GetRDX/rdx/releases/")
        );

        for other in [
            "https://dl.getrdx.io/",
            "https://github.com/GetRDX/rdx/",
            "https://github.com/GetRDX/rdx/releases/tag/v0.3.0",
            "http://github.com/GetRDX/rdx/releases/",
            "https://github.com:8443/GetRDX/rdx/releases/",
        ] {
            let parsed = Url::parse(other).unwrap();
            assert!(!is_github_releases_base(&parsed), "{other}");
        }
        let mut with_user = Url::parse("https://github.com/GetRDX/rdx/releases/").unwrap();
        with_user.set_username("user").unwrap();
        assert!(!is_github_releases_base(&with_user));
    }

    #[test]
    fn allows_only_same_repo_and_github_asset_cdn_https_redirects() {
        let prefix = "/GetRDX/rdx/releases/";
        for allowed in [
            "https://github.com/GetRDX/rdx/releases/download/v0.3.0/latest.json",
            "https://github.com/getrdx/rdx/releases/download/v0.3.0/latest.json",
            "https://release-assets.githubusercontent.com/github-production-release-asset/1/2?sig=x",
            "https://objects.githubusercontent.com/github-production-release-asset/1/2?sig=x",
            "https://github-releases.githubusercontent.com/1/2?sig=x",
        ] {
            let target = Url::parse(allowed).unwrap();
            assert!(is_allowed_github_redirect(prefix, &target), "{allowed}");
        }

        for denied in [
            "http://release-assets.githubusercontent.com/1/2",
            "https://release-assets.githubusercontent.com:8443/1/2",
            "https://github.com/other/rdx/releases/download/v0.3.0/latest.json",
            "https://github.com/GetRDX/rdx/releases/../other/file",
            "https://raw.githubusercontent.com/GetRDX/rdx/main/latest.json",
            "https://example.com/latest.json",
        ] {
            let target = Url::parse(denied).unwrap();
            assert!(!is_allowed_github_redirect(prefix, &target), "{denied}");
        }
        let mut with_user = Url::parse("https://release-assets.githubusercontent.com/1/2").unwrap();
        with_user.set_username("user").unwrap();
        assert!(!is_allowed_github_redirect(prefix, &with_user));
    }
}
