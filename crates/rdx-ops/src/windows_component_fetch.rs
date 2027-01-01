//! Acquisition of a pinned Windows component's archive: its HTTPS source, its download, and
//! the install from the cache or a download, which `windows_app_install` uses.

use crate::{
    component::InstallStage,
    windows_component_archive::{names, ComponentPin},
    windows_component_publish::{cached_archive_at, existing_at, publish_at_with},
};
use std::{
    io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// What downloads a component's archive, with the check that ends the download between its
/// steps.
pub(crate) type Fetch<'a> =
    &'a mut dyn FnMut(&mut dyn FnMut() -> io::Result<()>) -> io::Result<Vec<u8>>;

/// A component's pinned source: HTTPS with a host and no credentials or fragment. The
/// archive it names is accepted only as the pin's hash and tree, wherever it came from.
pub(crate) fn pinned_source(text: &str) -> io::Result<reqwest::Url> {
    let url = reqwest::Url::parse(text).map_err(|_| invalid("invalid compiled component URL"))?;
    if url.scheme() != "https"
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid("Windows component source must be pinned HTTPS"));
    }
    Ok(url)
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn executable(root: &Path, pin: &ComponentPin<'_>) -> io::Result<PathBuf> {
    let (_, name) = names(pin)?;
    Ok(root.join(name))
}

/// The verified installed executable for `pin`: the tree that is already there, or one
/// published from the cached archive, or from what `fetch` returns when nothing is cached.
/// `check` ends the acquisition between its steps, and `progress` hears each stage of an
/// install as it begins; nothing is reported for a component that is already installed.
pub(crate) fn ensure_at(
    pin: &ComponentPin<'_>,
    components: &Path,
    private_count: usize,
    fetch: impl FnOnce(&mut dyn FnMut() -> io::Result<()>) -> io::Result<Vec<u8>>,
    check: &mut dyn FnMut() -> io::Result<()>,
    progress: &mut dyn FnMut(InstallStage),
) -> io::Result<PathBuf> {
    if let Some(root) = existing_at(pin, components, private_count)? {
        check()?;
        return executable(&root, pin);
    }
    check()?;
    progress(InstallStage::Verifying);
    let archive = cached_archive_at(pin, components, private_count, || {
        progress(InstallStage::Downloading);
        let bytes = fetch(check)?;
        progress(InstallStage::Verifying);
        Ok(bytes)
    })?;
    check()?;
    progress(InstallStage::Extracting);
    // The tree is unpacked and checked before this is called, and renamed into place after.
    let before_rename = |_: &Path| {
        progress(InstallStage::Publishing);
        Ok(())
    };
    let root = publish_at_with(&archive, pin, components, private_count, before_rename)?;
    check()?;
    executable(&root, pin)
}

/// Downloads the `bytes` of the archive at `url`, which the caller then verifies against its
/// pin. `check` ends the download between its steps.
pub(crate) fn download(
    url: &reqwest::Url,
    bytes: u64,
    check: &mut dyn FnMut() -> io::Result<()>,
) -> io::Result<Vec<u8>> {
    if bytes == 0 || bytes > 512 * 1024 * 1024 {
        return Err(invalid("invalid Windows component compressed size"));
    }
    let seconds = ((bytes.saturating_mul(8) / (512 * 1024)).saturating_add(60)).clamp(60, 7200);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        check()?;
        let client = crate::http::client_builder()
            .ok_or_else(|| invalid("Windows component HTTPS client unavailable"))?
            .https_only(true)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(seconds))
            .redirect(crate::http::download_redirect_policy(url))
            .build()
            .map_err(|_| invalid("Windows component HTTPS client unavailable"))?;
        let request = client.get(url.clone()).send();
        tokio::pin!(request);
        let mut response = loop {
            tokio::select! {
                result = &mut request => break result.map_err(|_| io::Error::other("Windows component download failed"))?,
                _ = tokio::time::sleep(Duration::from_millis(100)) => check()?,
            }
        };
        if response.status() != reqwest::StatusCode::OK
            || response
                .content_length()
                .is_some_and(|length| length != bytes)
        {
            return Err(invalid(
                "Windows component source returned an unexpected response",
            ));
        }
        let mut archive = Vec::with_capacity(bytes as usize);
        loop {
            let next = response.chunk();
            tokio::pin!(next);
            let started = Instant::now();
            let chunk = loop {
                tokio::select! {
                    result = &mut next => break result.map_err(|_| io::Error::other("Windows component download was interrupted"))?,
                    _ = tokio::time::sleep(Duration::from_millis(100)) => {
                        check()?;
                        if started.elapsed() >= Duration::from_secs(30) {
                            return Err(io::Error::new(io::ErrorKind::TimedOut, "Windows component download stalled"));
                        }
                    }
                }
            };
            let Some(chunk) = chunk else { break };
            check()?;
            if archive.len().saturating_add(chunk.len()) > bytes as usize {
                return Err(invalid("Windows component download exceeds its pinned size"));
            }
            archive.extend_from_slice(&chunk);
        }
        if archive.len() as u64 != bytes {
            return Err(invalid("Windows component download has the wrong size"));
        }
        Ok(archive)
    })
}

#[cfg(test)]
pub(crate) fn ensure_pinned_at(
    pin: &ComponentPin<'_>,
    components: &Path,
    private_count: usize,
    archive: &[u8],
) -> io::Result<PathBuf> {
    ensure_at(
        pin,
        components,
        private_count,
        |_| Ok(archive.to_vec()),
        &mut || Ok(()),
        &mut |_| (),
    )
}
