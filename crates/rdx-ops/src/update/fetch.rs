//! The downloads of `rdx update`: the channel's `latest.json`, the signed manifest of the build
//! it names and that manifest's signature, then this platform's archive. All go over https
//! only, follow no redirect, and end at a deadline for the response headers, for each pause in
//! the body and for the whole download, or as soon as the process is about to end
//! (`install::stop`). Nothing here retries. A test build of the development channel
//! (`cfg(rdx_update_test_feed)`, `build.rs`), which is never published (`build.rs` refuses it
//! beside `RDX_UPDATE_BASE_URL`, and `scripts/publish_dev_build.sh` an `rdx` holding
//! `TEST_BUILD_MARKER`), reads the same files by name from the folder it was built with
//! instead, and every check of what arrives runs as for a download.
use super::manifest::{Artifact, Manifest, Pointer, Source, MAX_MANIFEST_BYTES};
use super::publisher::{PublicKey, MAX_SIGNATURE_BYTES};
use super::PlanError;
use reqwest::{StatusCode, Url};
use sha2::{Digest, Sha256};
use std::{io::Write, time::Duration};
#[cfg(not(rdx_update_test_feed))]
use tokio::time::Instant;

#[cfg(not(rdx_update_test_feed))]
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(not(rdx_update_test_feed))]
const HEADER_DEADLINE: Duration = Duration::from_secs(30);
#[cfg(not(rdx_update_test_feed))]
const STALL_DEADLINE: Duration = Duration::from_secs(30);
const MANIFEST_DEADLINE: Duration = Duration::from_secs(60);
/// How often a wait looks whether the process is about to end.
#[cfg(not(rdx_update_test_feed))]
const STOP_POLL: Duration = Duration::from_millis(100);

/// Why a download did not finish.
enum Failure {
    /// The server answered with something other than 200.
    Status(StatusCode),
    /// The headers, a part of the body or the whole download took too long.
    Late,
    Transport(String),
    /// What arrived was refused.
    Refused(String),
    /// The process is about to end.
    Stopped,
}

/// The manifest of `source`'s newest build, taken only with the signature of the key compiled
/// in for its channel: `latest.json` names the build, and that build's own manifest and its
/// signature are read from the build's folder, which is complete before `latest.json` names it
/// and never changes afterwards. The three downloads share one deadline, as the single
/// download of the manifest had before signatures. A file that could not be fetched is a
/// channel that could not be reached, except a signature that was not found: that build is
/// unsigned, and is refused as everything that arrived and was not taken is.
pub fn published(source: &Source) -> Result<Manifest, PlanError> {
    let until = std::time::Instant::now() + MANIFEST_DEADLINE;
    let small = |url: &Url, limit: u64, label: &str| small(url, limit, label, until);
    let refused = PlanError::Refused;
    let latest = &source.manifest;
    let pointer = small(latest, MAX_MANIFEST_BYTES, "the update manifest")?.ok_or_else(|| {
        PlanError::Unreachable(format!(
            "No rdx has been published for the {} channel yet ({latest} was not found).",
            source.channel.name()
        ))
    })?;
    let pointer = Pointer::read(&pointer, source.channel).map_err(refused)?;
    let url = pointer.manifest_url(source).map_err(refused)?;
    let manifest = small(&url, MAX_MANIFEST_BYTES, "the update manifest")?.ok_or_else(|| {
        PlanError::Unreachable(format!(
            "The published update manifest {url} was not found. Nothing was installed."
        ))
    })?;
    let signature = small(
        &pointer.signature_url(source).map_err(refused)?,
        MAX_SIGNATURE_BYTES,
        "the update manifest's signature",
    )?;
    let key = PublicKey::of(source.channel).map_err(refused)?;
    pointer
        .verified(&manifest, signature.as_deref(), source.channel, &key)
        .map_err(refused)
}

/// The bytes at `url`, at most `limit` of them, by `until`, or None where it was not found.
fn small(
    url: &Url,
    limit: u64,
    label: &str,
    until: std::time::Instant,
) -> Result<Option<Vec<u8>>, PlanError> {
    let mut bytes = Vec::new();
    let left = until.saturating_duration_since(std::time::Instant::now());
    let result = get(url, left, &mut |chunk| {
        if (bytes.len() + chunk.len()) as u64 > limit {
            return Err(format!(
                "{} at {url} is too large. Nothing was installed.",
                capitalized(label)
            ));
        }
        bytes.extend_from_slice(chunk);
        Ok(())
    });
    match result {
        Ok(()) => Ok(Some(bytes)),
        Err(failure) => small_failure(failure, label, url).map_or(Ok(None), Err),
    }
}

/// What a failed download of `label`, a manifest or a signature, says: None where it was not
/// found, which its caller words, otherwise whether the channel could not be reached or what
/// it sent was refused (larger than such a file can be).
fn small_failure(failure: Failure, label: &str, url: &Url) -> Option<PlanError> {
    match failure {
        Failure::Status(status) if status == StatusCode::NOT_FOUND => None,
        Failure::Refused(text) => Some(PlanError::Refused(text)),
        failure => Some(PlanError::Unreachable(describe(failure, label, url))),
    }
}

/// Downloads `artifact` into `file`, which then holds exactly the bytes the manifest declares.
pub fn artifact(artifact: &Artifact, file: &mut impl Write) -> Result<(), String> {
    let mut received = Received::new(artifact);
    let result = get(&artifact.url, deadline_for(artifact.size), &mut |chunk| {
        received.accept(chunk)?;
        file.write_all(chunk).map_err(|error| {
            format!("The download could not be saved ({error}). Nothing was installed.")
        })
    });
    result.map_err(|failure| describe(failure, &label(artifact), &artifact.url))?;
    received.finish()
}

fn label(artifact: &Artifact) -> String {
    format!("the {} build", artifact.key)
}

/// A minute, and another for every 3.75 MiB at 64 KiB a second, up to two hours.
fn deadline_for(size: u64) -> Duration {
    let seconds = (size.saturating_mul(8) / (512 * 1024)).saturating_add(60);
    Duration::from_secs(seconds.clamp(60, 7200))
}

fn describe(failure: Failure, label: &str, url: &Url) -> String {
    match failure {
        Failure::Status(status) => format!(
            "Could not download {label} from {url}: HTTP {}. Nothing was installed.",
            status.as_u16()
        ),
        Failure::Late => format!(
            "The download of {label} from {url} stopped or took too long. Nothing was installed."
        ),
        Failure::Transport(cause) => {
            format!("Could not download {label} from {url} ({cause}). Nothing was installed.")
        }
        Failure::Refused(text) => text,
        Failure::Stopped => {
            format!(
                "The download of {label} stopped because rdx is closing. Nothing was installed."
            )
        }
    }
}

/// The innermost cause of a transport error, which says what went wrong (a name that does not
/// resolve, a refused connection, a certificate) where the outer one says only that it did.
#[cfg(not(rdx_update_test_feed))]
fn cause(error: reqwest::Error) -> Failure {
    let mut innermost: &dyn std::error::Error = &error;
    while let Some(source) = innermost.source() {
        innermost = source;
    }
    Failure::Transport(innermost.to_string())
}

/// A test build's one transport (`build.rs`, `emit_update_test_feed`): the file at `url`'s
/// path inside the folder it was built with, never the network. What it reads goes to the same
/// checks as a download's.
#[cfg(rdx_update_test_feed)]
fn get(
    url: &Url,
    total: Duration,
    sink: &mut dyn FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), Failure> {
    read_feed(
        std::path::Path::new(env!("RDX_UPDATE_TEST_FEED")),
        url,
        total,
        sink,
    )
}

/// What only a test build's program holds: `scripts/publish_dev_build.sh` refuses every archive
/// whose `rdx` holds it, so a test build, which trusts a throwaway key and reads a local folder,
/// is never published, wherever it was built (the other guard is `build.rs`'s refusal of
/// `RDX_UPDATE_BASE_URL`, which every published development build names). It is a word of a
/// sentence the test build's feed says (`read_feed`), so the program holds it whatever the
/// optimiser does; a constant nothing used would be left out.
#[cfg(rdx_update_test_feed)]
const TEST_BUILD_MARKER: &str = "rdx-update-test-build";

/// Reads the file at `url`'s path inside `feed`, handing each part to `sink`, within `total`
/// and not once the process is about to end. A file that is not there is answered as a server
/// answers it (404), so its callers word it as they word a download's; a path with any segment
/// but a plain name names nothing in the folder and is refused.
#[cfg(rdx_update_test_feed)]
fn read_feed(
    feed: &std::path::Path,
    url: &Url,
    total: Duration,
    sink: &mut dyn FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), Failure> {
    use std::io::Read;
    if super::install::is_stopping() {
        return Err(Failure::Stopped);
    }
    let path = in_feed(feed, url.path()).ok_or_else(|| {
        Failure::Refused(format!(
            "{url} names no file in the update folder of this {TEST_BUILD_MARKER}. Nothing was installed."
        ))
    })?;
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(Failure::Status(StatusCode::NOT_FOUND))
        }
        Err(error) => return Err(Failure::Transport(error.to_string())),
    };
    let deadline = std::time::Instant::now() + total;
    let mut part = vec![0; 64 * 1024];
    loop {
        if super::install::is_stopping() {
            return Err(Failure::Stopped);
        }
        if std::time::Instant::now() >= deadline {
            return Err(Failure::Late);
        }
        let read = file
            .read(&mut part)
            .map_err(|error| Failure::Transport(error.to_string()))?;
        if read == 0 {
            return Ok(());
        }
        sink(&part[..read]).map_err(Failure::Refused)?;
    }
}

/// Where the URL path `path` lies inside `feed`: each of its segments a plain name, of letters,
/// digits, `.`, `_`, `+` and `-`, and neither `.` nor `..`; None for any other path, which could
/// climb out of the folder. Reads are confined by name only: a link inside the folder, which is
/// the tester's own, is followed.
#[cfg(rdx_update_test_feed)]
fn in_feed(feed: &std::path::Path, path: &str) -> Option<std::path::PathBuf> {
    let is_plain = |segment: &str| {
        !segment.is_empty()
            && segment != "."
            && segment != ".."
            && segment
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._+-".contains(&byte))
    };
    let segments = path.strip_prefix('/')?.split('/');
    let mut place = feed.to_path_buf();
    for segment in segments {
        if !is_plain(segment) {
            return None;
        }
        place.push(segment);
    }
    Some(place)
}

/// Fetches `url`, handing each part of the body to `sink`, within `total`.
#[cfg(not(rdx_update_test_feed))]
fn get(
    url: &Url,
    total: Duration,
    sink: &mut dyn FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), Failure> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .map_err(|error| Failure::Transport(error.to_string()))?;
    runtime.block_on(receive(url, total, sink))
}

#[cfg(not(rdx_update_test_feed))]
async fn receive(
    url: &Url,
    total: Duration,
    sink: &mut dyn FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), Failure> {
    let client = crate::http::client_builder()
        .ok_or_else(|| Failure::Transport("HTTPS client unavailable".into()))?
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(crate::http::download_redirect_policy(url))
        .https_only(true)
        .user_agent(concat!("rdx/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(cause)?;
    let deadline = Instant::now() + total;
    let mut response = within(deadline, HEADER_DEADLINE, client.get(url.clone()).send())
        .await?
        .map_err(cause)?;
    if response.status() != StatusCode::OK {
        return Err(Failure::Status(response.status()));
    }
    while let Some(chunk) = within(deadline, STALL_DEADLINE, response.chunk())
        .await?
        .map_err(cause)?
    {
        sink(&chunk[..]).map_err(Failure::Refused)?;
    }
    Ok(())
}

/// `future`, given at most `wait`, never past `deadline`, and not once the process is about
/// to end.
#[cfg(not(rdx_update_test_feed))]
async fn within<T>(
    deadline: Instant,
    wait: Duration,
    future: impl std::future::Future<Output = T>,
) -> Result<T, Failure> {
    let until = deadline.min(Instant::now() + wait);
    tokio::pin!(future);
    loop {
        if super::install::is_stopping() {
            return Err(Failure::Stopped);
        }
        tokio::select! {
            output = &mut future => return Ok(output),
            () = tokio::time::sleep_until(until) => return Err(Failure::Late),
            () = tokio::time::sleep(STOP_POLL) => {}
        }
    }
}

/// What has arrived of an artifact: never more than its declared size, and at the end
/// exactly that size with the declared digest.
struct Received<'a> {
    artifact: &'a Artifact,
    hash: Sha256,
    total: u64,
}

impl<'a> Received<'a> {
    fn new(artifact: &'a Artifact) -> Self {
        Self {
            artifact,
            hash: Sha256::new(),
            total: 0,
        }
    }

    fn accept(&mut self, chunk: &[u8]) -> Result<(), String> {
        self.total = self.total.saturating_add(chunk.len() as u64);
        if self.total > self.artifact.size {
            return Err(format!(
                "{} from {} is larger than the {} bytes the manifest declares. Nothing was installed.",
                capitalized(&label(self.artifact)),
                self.artifact.url,
                self.artifact.size
            ));
        }
        self.hash.update(chunk);
        Ok(())
    }

    fn finish(self) -> Result<(), String> {
        let name = capitalized(&label(self.artifact));
        let url = &self.artifact.url;
        if self.total != self.artifact.size {
            return Err(format!(
                "{name} from {url} ended after {} of the {} bytes the manifest declares. Nothing was installed.",
                self.total, self.artifact.size
            ));
        }
        if format!("{:x}", self.hash.finalize()) != self.artifact.sha256 {
            return Err(format!(
                "{name} from {url} does not match the SHA-256 the manifest declares. Nothing was installed."
            ));
        }
        Ok(())
    }
}

fn capitalized(text: &str) -> String {
    let mut characters = text.chars();
    characters.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(characters).collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn artifact(data: &[u8]) -> Artifact {
        Artifact {
            key: "macos-arm64".into(),
            url: Url::parse("https://dl.getrdx.io/v1.0.0/rdx-macos-arm64.tar.gz").unwrap(),
            sha256: format!("{:x}", Sha256::digest(data)),
            size: data.len() as u64,
        }
    }

    fn receive_all(artifact: &Artifact, chunks: &[&[u8]]) -> Result<(), String> {
        let mut received = Received::new(artifact);
        for chunk in chunks {
            received.accept(chunk)?;
        }
        received.finish()
    }

    #[test]
    fn a_download_must_be_exactly_the_declared_bytes() {
        let declared = artifact(b"the program");
        assert_eq!(receive_all(&declared, &[b"the ", b"program"]), Ok(()));

        let changed = receive_all(&declared, &[b"the PROGRAM"]).unwrap_err();
        assert!(changed.contains("does not match the SHA-256"), "{changed}");

        let longer = receive_all(&declared, &[b"the program", b"!"]).unwrap_err();
        assert!(longer.contains("larger than the 11 bytes"), "{longer}");

        let shorter = receive_all(&declared, &[b"the"]).unwrap_err();
        assert!(
            shorter.contains("ended after 3 of the 11 bytes"),
            "{shorter}"
        );
    }

    /// Once rdx is closing a wait ends at once with the stop, however long it may still
    /// take, and a download says why it stopped, without asking anything of the network.
    #[test]
    fn a_download_stops_once_rdx_is_closing() {
        super::super::run_alone(module_path!(), "closing_alone");
    }

    #[test]
    #[ignore = "stops this process's updates: run alone by the test before it"]
    fn closing_alone() {
        if !super::super::is_alone() {
            return;
        }
        super::super::stop();
        #[cfg(not(rdx_update_test_feed))]
        {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap();
            let waited = runtime.block_on(within(
                Instant::now() + Duration::from_secs(600),
                Duration::from_secs(600),
                std::future::pending::<()>(),
            ));
            assert!(matches!(waited, Err(Failure::Stopped)));
        }
        let source = Source::for_channel("development", None).unwrap();
        let said = published(&source).err().unwrap();
        assert!(
            matches!(&said, PlanError::Unreachable(text) if text.contains("stopped because rdx is closing")),
            "{said:?}"
        );
    }

    /// A manifest that did not arrive is a channel that could not be reached, whatever way
    /// it failed (no answer, a status, the stop of the process); one that arrived and was
    /// refused, as too large, is a refusal and says so in its own words. A file that was not
    /// found is left to its caller: a missing `latest.json` or manifest is a channel that
    /// could not be reached, a missing signature a build that is refused as unsigned.
    #[test]
    fn a_manifest_that_did_not_arrive_is_told_from_one_that_was_refused() {
        let url = Source::for_channel("development", None).unwrap().manifest;
        let label = "the update manifest";
        assert_eq!(
            small_failure(Failure::Status(StatusCode::NOT_FOUND), label, &url),
            None
        );
        for failure in [
            Failure::Status(StatusCode::INTERNAL_SERVER_ERROR),
            Failure::Late,
            Failure::Transport("dns error".into()),
            Failure::Stopped,
        ] {
            let error = small_failure(failure, label, &url);
            assert!(
                matches!(error, Some(PlanError::Unreachable(_))),
                "{error:?}"
            );
        }
        let said = "The update manifest at https://dl-dev.getrdx.io/development/latest.json is too large. Nothing was installed.";
        assert_eq!(
            small_failure(Failure::Refused(said.into()), label, &url),
            Some(PlanError::Refused(said.into()))
        );
    }

    /// A test build reads a URL's path by name inside its folder, a missing file as a server's
    /// 404 (which the callers word as not found), and no path climbs out of it: a path with a
    /// segment that is not a plain name is refused before anything is opened, and a URL that
    /// climbs is already brought back inside by the parser.
    #[cfg(rdx_update_test_feed)]
    #[test]
    fn a_test_build_reads_the_feed_inside_its_folder_and_nothing_outside_it() {
        use std::fs;
        let root =
            std::env::temp_dir().join(format!("rdx-update-test-feed-{}", std::process::id()));
        let feed = root.join("feed");
        fs::create_dir_all(feed.join("development")).unwrap();
        fs::write(feed.join("development").join("latest.json"), b"the pointer").unwrap();
        fs::write(root.join("outside.json"), b"outside").unwrap();
        let read = |url: &str| {
            let mut bytes = Vec::new();
            let result = read_feed(
                &feed,
                &Url::parse(url).unwrap(),
                Duration::from_secs(5),
                &mut |part| {
                    bytes.extend_from_slice(part);
                    Ok(())
                },
            );
            (result, bytes)
        };
        let (result, bytes) = read("https://dl-dev.getrdx.io/development/latest.json");
        assert!(result.is_ok());
        assert_eq!(bytes, b"the pointer");
        for missing in [
            "https://dl-dev.getrdx.io/development/missing.json",
            "https://dl-dev.getrdx.io/%2e%2e/outside.json",
            "https://dl-dev.getrdx.io/development/../../outside.json",
        ] {
            let (result, bytes) = read(missing);
            assert!(
                matches!(result, Err(Failure::Status(status)) if status == StatusCode::NOT_FOUND),
                "{missing}"
            );
            assert!(bytes.is_empty(), "{missing}");
        }
        for refused in [
            "/../outside.json",
            "/development/../../outside.json",
            "/%2e%2e/outside.json",
            "/development%2F..%2F..%2Foutside.json",
            "/development\\..\\..\\outside.json",
            "/C:/outside.json",
            "/./development/latest.json",
            "//outside.json",
            "/development/",
            "/",
            "",
        ] {
            assert_eq!(in_feed(&feed, refused), None, "{refused:?}");
        }
        let (result, _) = read("https://dl-dev.getrdx.io/development/latest.json?x=1");
        assert!(result.is_ok(), "the query is no part of the path");
        let refusing = read_feed(
            &feed,
            &Url::parse("https://dl-dev.getrdx.io/development/latest.json").unwrap(),
            Duration::from_secs(5),
            &mut |_| Err("too large".to_owned()),
        );
        assert!(matches!(refusing, Err(Failure::Refused(text)) if text == "too large"));
        fs::remove_dir_all(&root).unwrap();
    }

    /// The client itself refuses plain http, behind the address checks of the manifest. The
    /// address is a documentation one: a client that tried it would fail on the connection
    /// instead, with another cause.
    #[cfg(not(rdx_update_test_feed))]
    #[test]
    fn a_download_that_is_not_https_is_refused_before_anything_is_sent() {
        let plain = Url::parse("http://192.0.2.1:9/latest.json").unwrap();
        match get(&plain, Duration::from_secs(5), &mut |_| Ok(())) {
            Err(Failure::Transport(cause)) => assert!(cause.contains("scheme"), "{cause}"),
            _ => panic!("a plain http download was not refused by the client"),
        }
    }
}
