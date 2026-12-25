//! A build may be compiled with `RDX_ACCOUNT_URL`, the account service's address (the
//! Supabase project's URL, `https://` and a host, with no path), and `RDX_ACCOUNT_ANON_KEY`,
//! its public key that every request carries. A build without both signs in to no account and
//! checks no plan. A value of the wrong form, or one without the other, stops the build, so a
//! mistyped address cannot ship as a build that locks every feature.

fn main() {
    println!("cargo:rerun-if-env-changed=RDX_ACCOUNT_URL");
    println!("cargo:rerun-if-env-changed=RDX_ACCOUNT_ANON_KEY");
    let url = std::env::var("RDX_ACCOUNT_URL").ok();
    let key = std::env::var("RDX_ACCOUNT_ANON_KEY").ok();
    match (url, key) {
        (None, None) => {}
        (Some(url), Some(key)) => {
            assert!(
                is_service_url(&url),
                "RDX_ACCOUNT_URL must be https:// and a host name, with no path, query or user"
            );
            assert!(
                is_anon_key(&key),
                "RDX_ACCOUNT_ANON_KEY must be the project's publishable (anon) key"
            );
        }
        _ => panic!("RDX_ACCOUNT_URL and RDX_ACCOUNT_ANON_KEY are given together or not at all"),
    }
}

/// `https://`, then a host name and an optional port, and nothing else: the address is joined
/// with the service's own paths.
fn is_service_url(text: &str) -> bool {
    let Some(authority) = text.strip_prefix("https://") else {
        return false;
    };
    let authority = authority.strip_suffix('/').unwrap_or(authority);
    !authority.is_empty()
        && authority.len() <= 253
        && authority
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b':'))
}

/// A publishable key (`sb_publishable_…`) or a legacy anon JWT: letters, digits, `.`, `_`
/// and `-`.
fn is_anon_key(text: &str) -> bool {
    (16..=1024).contains(&text.len())
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}
