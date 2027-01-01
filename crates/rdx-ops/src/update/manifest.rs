//! Where a build's channel publishes `rdx`, what its newest manifest says, and whether that is
//! newer than this build.
//!
//! The manifest is the one `scripts/publish_release.sh` and `scripts/publish_dev_build.sh`
//! write: `{"schema":1,"version":"X","channel":"C","revision":"R","committed":T,"artifacts":
//! {"macos-arm64":{"url":"…","sha256":"…","size":N},…}}`, with `revision` and `committed` (when
//! that revision was committed, in Unix seconds) only from a development build (a release
//! manifest that names a revision is refused). A field this build does not know is left
//! alone, so a later publisher can add one.
//!
//! The channel's `latest.json` holds the newest build's manifest, in that shape, for builds
//! from before signed manifests. This build reads it only as a `Pointer` to the build's own
//! folder, `v<version>-<revision>/` (development) or `v<version>/` (release), whose
//! `manifest.json` it takes only with the signature beside it (`manifest.json.sig`, see
//! `publisher`). The scripts put both there before `latest.json` names the build and never
//! change them afterwards, so a manifest and its signature are never seen half replaced.
use super::publisher::{self, PublicKey};
use reqwest::Url;
use serde::Deserialize;
use std::{cmp::Ordering, collections::BTreeMap};

/// The largest archive `rdx update` downloads, and the largest program it takes out of one.
pub const MAX_ARTIFACT_BYTES: u64 = 512 * 1024 * 1024;
/// The largest manifest it reads.
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024;

const SCHEMA: u32 = 1;
const REVISION_DIGITS: usize = 12;
const MAX_VERSION_LENGTH: usize = 64;

/// The channels that publish `rdx`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    Development,
    Release,
}

impl Channel {
    pub fn name(self) -> &'static str {
        match self {
            Self::Development => "development",
            Self::Release => "release",
        }
    }
}

/// Where this build's channel publishes: the base every artifact is under and its newest
/// manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub channel: Channel,
    base: Url,
    pub manifest: Url,
}

impl Source {
    /// The source of `channel`, under `base` where the build named one and under the
    /// channel's own address otherwise. The newest manifest's key follows the publisher's
    /// rule: `latest.json` for release, `<channel>/latest.json` for any other channel.
    pub fn for_channel(channel: &str, base: Option<&str>) -> Result<Self, String> {
        let (channel, default, key) = match channel {
            "development" => (
                Channel::Development,
                "https://dl-dev.getrdx.io",
                "development/latest.json",
            ),
            "release" => (
                Channel::Release,
                "https://github.com/GetRDX/rdx/releases",
                "latest.json",
            ),
            other => {
                return Err(format!(
                    "rdx update is not available for this build's {other} channel. Nothing was changed."
                ))
            }
        };
        let base = parse_base(base.unwrap_or(default))?;
        let key = if crate::http::is_github_releases_base(&base) {
            "latest/download/latest.json"
        } else {
            key
        };
        let manifest = base
            .join(key)
            .map_err(|_| format!("The update address {base} cannot hold {key}."))?;
        Ok(Self {
            channel,
            base,
            manifest,
        })
    }

    pub fn artifact_url(&self, url: &str) -> Result<Url, String> {
        let refused = || {
            format!(
                "The published manifest names {url}, which is not on {}. Nothing was installed.",
                origin(&self.base)
            )
        };
        let resolved = self.base.join(url).map_err(|_| refused())?;
        let within_scope = !crate::http::is_github_releases_base(&self.base)
            || (resolved.path().len() >= self.base.path().len()
                && resolved.path()[..self.base.path().len()]
                    .eq_ignore_ascii_case(self.base.path()));
        let is_same_origin = resolved.scheme() == "https"
            && resolved.host_str() == self.base.host_str()
            && resolved.port_or_known_default() == self.base.port_or_known_default()
            && !has_credentials(&resolved)
            && within_scope;
        is_same_origin.then_some(resolved).ok_or_else(refused)
    }
}

fn origin(url: &Url) -> String {
    url.origin().ascii_serialization()
}

fn has_credentials(url: &Url) -> bool {
    !url.username().is_empty() || url.password().is_some()
}

/// The base address the build names: https, with a host, no credentials, query or fragment.
/// Its path ends with `/` so that keys are joined under it.
fn parse_base(text: &str) -> Result<Url, String> {
    let invalid =
        || format!("The update address {text} is not a valid https address. Nothing was changed.");
    let mut url = Url::parse(text).map_err(|_| invalid())?;
    if url.scheme() != "https" {
        return Err(format!(
            "The update address {text} is not https, so rdx update does not use it. Nothing was changed."
        ));
    }
    let is_plain = url.host_str().is_some()
        && !has_credentials(&url)
        && url.query().is_none()
        && url.fragment().is_none();
    if !is_plain {
        return Err(invalid());
    }
    if !url.path().ends_with('/') {
        let path = format!("{}/", url.path());
        url.set_path(&path);
    }
    Ok(url)
}

#[derive(Deserialize)]
struct WireManifest {
    schema: u32,
    version: String,
    channel: String,
    #[serde(default)]
    revision: Option<String>,
    #[serde(default)]
    committed: Option<u64>,
    artifacts: BTreeMap<String, WireArtifact>,
    /// The whole RDX app of each platform, for the rdx bundled with it; none from a
    /// publisher from before self-contained apps.
    #[serde(default)]
    apps: BTreeMap<String, WireArtifact>,
}

#[derive(Deserialize)]
struct WireArtifact {
    url: String,
    sha256: String,
    size: u64,
}

/// A manifest of this build's channel, its version and revision checked.
pub struct Manifest {
    pub version: String,
    pub revision: Option<String>,
    /// When the revision was committed, in Unix seconds.
    pub committed: Option<u64>,
    artifacts: BTreeMap<String, WireArtifact>,
    apps: BTreeMap<String, WireArtifact>,
}

/// One platform's archive, as the manifest declares it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Artifact {
    pub key: String,
    pub url: Url,
    /// Lowercase hexadecimal.
    pub sha256: String,
    pub size: u64,
}

const UNREADABLE: &str = "The published update manifest could not be read. Nothing was installed.";

/// The manifest in `bytes`, refused unless it is schema 1 of `channel` with a version and,
/// where it has one, a revision of the form a build names.
pub fn parse(bytes: &[u8], channel: Channel) -> Result<Manifest, String> {
    let wire: WireManifest = serde_json::from_slice(bytes).map_err(|_| UNREADABLE.to_owned())?;
    if wire.schema != SCHEMA {
        return Err(format!(
            "The published update manifest has schema {}, which this rdx does not read. Nothing was installed.",
            wire.schema
        ));
    }
    if wire.channel != channel.name() {
        return Err(format!(
            "The published update manifest is for the {} channel, not this build's {} channel. Nothing was installed.",
            safe(&wire.channel),
            channel.name()
        ));
    }
    if !is_version_text(&wire.version) {
        return Err(UNREADABLE.to_owned());
    }
    if wire
        .revision
        .as_deref()
        .is_some_and(|text| !is_revision(text))
    {
        return Err(UNREADABLE.to_owned());
    }
    // Only a development build names its source revision; a release that did would be
    // printed and compared as one.
    if channel == Channel::Release && wire.revision.is_some() {
        return Err(
            "The published release manifest names a source revision, which a release does not have. Nothing was installed."
                .into(),
        );
    }
    Ok(Manifest {
        version: wire.version,
        revision: wire.revision,
        committed: wire.committed,
        artifacts: wire.artifacts,
        apps: wire.apps,
    })
}

/// What `latest.json` is to this build: only the name of the channel's newest build, whose
/// signed manifest is then read (`verified`). Nothing else in it is believed: it is the same
/// file as that manifest, kept in the shape builds from before signatures read, and it is
/// replaced in place, where a signature beside it could not change in the same instant.
pub struct Pointer {
    version: String,
    /// A development build's; a release names none.
    revision: Option<String>,
}

impl Pointer {
    /// The build `bytes`, the channel's `latest.json`, names, refused as `parse` refuses a
    /// manifest, and refused unless a development build names its revision.
    pub fn read(bytes: &[u8], channel: Channel) -> Result<Self, String> {
        let named = parse(bytes, channel)?;
        if channel == Channel::Development && named.revision.is_none() {
            return Err(NO_REVISION.into());
        }
        Ok(Self {
            version: named.version,
            revision: named.revision,
        })
    }

    /// The folder the build was published in, as the publish scripts name it:
    /// `v<version>-<revision>` for a development build, `v<version>` for a release.
    fn folder(&self) -> String {
        match &self.revision {
            Some(revision) => format!("v{}-{revision}", self.version),
            None => format!("v{}", self.version),
        }
    }

    fn under(&self, source: &Source, name: &str) -> Result<Url, String> {
        let key = if crate::http::is_github_releases_base(&source.base) {
            format!("download/{}/{name}", self.folder())
        } else {
            format!("{}/{name}", self.folder())
        };
        source
            .base
            .join(&key)
            .map_err(|_| format!("The update address {} cannot hold {key}.", source.base))
    }

    /// The build's own manifest, which is never replaced once published.
    pub fn manifest_url(&self, source: &Source) -> Result<Url, String> {
        self.under(source, "manifest.json")
    }

    /// The publisher's signature of that manifest.
    pub fn signature_url(&self, source: &Source) -> Result<Url, String> {
        self.under(source, "manifest.json.sig")
    }

    /// The build's manifest, from its exact `bytes`, taken only where `signature` (None where
    /// there is none) is `key`'s over them and it names the build this pointer names. The
    /// signature is checked before anything in the bytes is read.
    pub fn verified(
        &self,
        bytes: &[u8],
        signature: Option<&[u8]>,
        channel: Channel,
        key: &PublicKey,
    ) -> Result<Manifest, String> {
        let signature = signature.ok_or_else(|| {
            format!(
                "The published build {} has no signature, so this rdx does not trust it. Nothing was installed.",
                self.folder()
            )
        })?;
        publisher::check(bytes, signature, key)?;
        let manifest = parse(bytes, channel)?;
        if manifest.version != self.version || manifest.revision != self.revision {
            return Err(format!(
                "The published update manifest {}/manifest.json names another build than {} does. Nothing was installed.",
                self.folder(),
                LATEST
            ));
        }
        Ok(manifest)
    }
}

/// The name of the pointer, as a sentence names it.
const LATEST: &str = "latest.json";
const NO_REVISION: &str = "The published development build names no revision, so it cannot be compared with this one. Nothing was installed.";

/// A word from the manifest fit to print: what is not a plain word is not repeated.
fn safe(text: &str) -> &str {
    if is_version_text(text) {
        text
    } else {
        "another"
    }
}

fn is_version_text(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= MAX_VERSION_LENGTH
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'+' | b'_'))
}

/// Twelve lowercase hexadecimal digits, as a development build names its source revision.
fn is_revision(text: &str) -> bool {
    text.len() == REVISION_DIGITS
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

impl Manifest {
    /// The archive for the platform `key`, its address resolved against `source`.
    pub fn artifact(&self, key: &str, source: &Source) -> Result<Artifact, String> {
        let wire = self.artifacts.get(key).ok_or_else(|| {
            format!(
                "No rdx for {key} has been published on the {} channel yet. Nothing was installed.",
                source.channel.name()
            )
        })?;
        checked(key, wire, source)
    }

    /// The whole app for the platform `key`, held to the rules an artifact is.
    pub fn app(&self, key: &str, source: &Source) -> Result<Artifact, String> {
        let wire = self.apps.get(key).ok_or_else(|| {
            format!(
                "No RDX app for {key} has been published on the {} channel yet. Nothing was installed.",
                source.channel.name()
            )
        })?;
        checked(key, wire, source)
    }
}

fn checked(key: &str, wire: &WireArtifact, source: &Source) -> Result<Artifact, String> {
    let sha256 = wire.sha256.to_ascii_lowercase();
    let is_digest = sha256.len() == 64 && sha256.bytes().all(|byte| byte.is_ascii_hexdigit());
    if !is_digest || wire.size == 0 || wire.size > MAX_ARTIFACT_BYTES {
        return Err(format!(
            "The published update manifest's entry for {key} is invalid. Nothing was installed."
        ));
    }
    Ok(Artifact {
        key: key.to_owned(),
        url: source.artifact_url(&wire.url)?,
        sha256,
        size: wire.size,
    })
}

/// This build, as `rdx --version` names it.
#[derive(Debug, Clone, Copy)]
pub struct Build<'a> {
    pub version: &'a str,
    /// Empty where the build names none.
    pub revision: &'a str,
    /// When its revision was committed, in Unix seconds; None where the build does not know.
    pub committed: Option<u64>,
}

/// How the published build stands to this one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// It should replace this build.
    Newer,
    /// It is this build.
    Same,
    /// It is older than this build.
    Older,
    /// It is another development build of a commit made in the same second as this one's,
    /// which is not taken for newer.
    SameTime,
}

/// A development build is replaced only by a build of a later commit: revisions have no
/// order, and a newer build of its own (a developer's) must not be replaced by an older one
/// that was published. Its own revision is the same build; another commit of the same second
/// is not newer. One that does not know when its commit was made cannot be compared and is
/// refused. A release is replaced only by a strictly higher version.
pub fn decide(channel: Channel, ours: Build, manifest: &Manifest) -> Result<Decision, String> {
    match channel {
        Channel::Development => {
            let theirs = manifest
                .revision
                .as_deref()
                .ok_or_else(|| NO_REVISION.to_owned())?;
            let committed = manifest.committed.filter(|&time| time > 0).ok_or_else(|| {
                "The published development build does not say when it was committed, so it cannot be compared with this one. Nothing was installed.".to_owned()
            })?;
            if theirs == ours.revision {
                return Ok(Decision::Same);
            }
            let ours_committed = ours.committed.filter(|&time| time > 0).ok_or_else(|| {
                "This development build does not say when it was committed, so it cannot be compared with the published one. Nothing was installed.".to_owned()
            })?;
            Ok(match committed.cmp(&ours_committed) {
                Ordering::Greater => Decision::Newer,
                Ordering::Equal => Decision::SameTime,
                Ordering::Less => Decision::Older,
            })
        }
        Channel::Release => {
            let version = |text: &str| {
                semver::Version::parse(text).map_err(|_| {
                    format!(
                        "The version {} cannot be compared. Nothing was installed.",
                        safe(text)
                    )
                })
            };
            Ok(
                match version(&manifest.version)?.cmp_precedence(&version(ours.version)?) {
                    Ordering::Greater => Decision::Newer,
                    Ordering::Equal => Decision::Same,
                    Ordering::Less => Decision::Older,
                },
            )
        }
    }
}

/// How the build `other` of another computer stands to `host`'s, both of the same channel:
/// the order `rdx update` would use between a published build and this one, with nothing
/// assumed. Where either build lacks what the channel orders by (a development build's
/// commit time, a release's version) there is no answer.
pub fn order(channel: Channel, host: Build, other: Build) -> Option<Decision> {
    match channel {
        Channel::Development => {
            if !host.revision.is_empty() && host.revision == other.revision {
                return Some(Decision::Same);
            }
            let known = |build: Build| build.committed.filter(|&time| time > 0);
            Some(match known(other)?.cmp(&known(host)?) {
                Ordering::Greater => Decision::Newer,
                Ordering::Equal => Decision::SameTime,
                Ordering::Less => Decision::Older,
            })
        }
        Channel::Release => {
            let host = semver::Version::parse(host.version).ok()?;
            let other = semver::Version::parse(other.version).ok()?;
            Some(match other.cmp_precedence(&host) {
                Ordering::Greater => Decision::Newer,
                Ordering::Equal => Decision::Same,
                Ordering::Less => Decision::Older,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::publisher::UNTRUSTED;
    use super::*;

    fn manifest(json: &str, channel: Channel) -> Result<Manifest, String> {
        parse(json.as_bytes(), channel)
    }

    fn development(revision: Option<&str>, committed: Option<u64>) -> Manifest {
        let revision = revision.map_or(String::new(), |text| format!(r#","revision":"{text}""#));
        let committed = committed.map_or(String::new(), |time| format!(r#","committed":{time}"#));
        let json = format!(
            r#"{{"schema":1,"version":"0.2.0-rc.1","channel":"development"{revision}{committed},"artifacts":{{}}}}"#
        );
        manifest(&json, Channel::Development).unwrap()
    }

    fn release(version: &str) -> Manifest {
        let json =
            format!(r#"{{"schema":1,"version":"{version}","channel":"release","artifacts":{{}}}}"#);
        manifest(&json, Channel::Release).unwrap()
    }

    const OURS: &str = "0123456789ab";
    const THEIRS: &str = "ba9876543210";
    /// When our commit was made, in Unix seconds.
    const AT: u64 = 1_760_000_000;

    /// A development build is replaced only by a build of a later commit: one of an earlier
    /// commit (a published build older than a developer's own) or of another commit made in
    /// the same second is not newer. Its own revision is the same build whatever the time.
    /// A build that does not know when its own commit was made fails closed rather than
    /// taking an older published build as newer.
    #[test]
    fn a_development_build_takes_only_a_later_commit() {
        let ours = |revision, committed| Build {
            version: "0.2.0-rc.1",
            revision,
            committed,
        };
        let decide = |manifest: &Manifest, ours| decide(Channel::Development, ours, manifest);
        let cases = [
            (ours(OURS, Some(AT)), Some(THEIRS), AT + 1, Decision::Newer),
            (ours(OURS, Some(AT)), Some(THEIRS), AT - 1, Decision::Older),
            (ours(OURS, Some(AT)), Some(THEIRS), AT, Decision::SameTime),
            (ours(OURS, Some(AT)), Some(OURS), AT + 1, Decision::Same),
            (ours(OURS, None), Some(OURS), AT, Decision::Same),
        ];
        for (ours, revision, committed, expected) in cases {
            assert_eq!(
                decide(&development(revision, Some(committed)), ours),
                Ok(expected),
                "{ours:?} against {revision:?} at {committed}"
            );
        }
        for unknown in [ours(OURS, None), ours(OURS, Some(0)), ours("", None)] {
            assert!(
                decide(&development(Some(THEIRS), Some(1)), unknown)
                    .unwrap_err()
                    .contains("does not say when"),
                "{unknown:?}"
            );
        }
        let ours = ours(OURS, Some(AT));
        assert!(decide(&development(None, Some(AT + 1)), ours)
            .unwrap_err()
            .contains("names no revision"));
        for committed in [None, Some(0)] {
            assert!(decide(&development(Some(THEIRS), committed), ours)
                .unwrap_err()
                .contains("does not say when"));
        }
    }

    /// Two computers' builds are put in order only by what the channel orders by, and a build
    /// that lacks it is not guessed at: where `decide` takes any other revision for newer, this
    /// says nothing.
    #[test]
    fn two_builds_of_a_channel_are_ordered_only_where_both_are_known() {
        let dev = |revision, committed| Build {
            version: "0.2.0-rc.1",
            revision,
            committed,
        };
        let dev_order = |host, other| order(Channel::Development, host, other);
        assert_eq!(
            dev_order(dev(OURS, Some(AT)), dev(THEIRS, Some(AT + 1))),
            Some(Decision::Newer)
        );
        assert_eq!(
            dev_order(dev(OURS, Some(AT)), dev(THEIRS, Some(AT - 1))),
            Some(Decision::Older)
        );
        assert_eq!(
            dev_order(dev(OURS, Some(AT)), dev(THEIRS, Some(AT))),
            Some(Decision::SameTime)
        );
        assert_eq!(
            dev_order(dev(OURS, None), dev(OURS, Some(AT))),
            Some(Decision::Same)
        );
        assert_eq!(dev_order(dev(OURS, None), dev(THEIRS, Some(AT))), None);
        assert_eq!(dev_order(dev(OURS, Some(AT)), dev(THEIRS, Some(0))), None);
        assert_eq!(dev_order(dev("", None), dev("", None)), None);
        let plain = |version| Build {
            version,
            revision: "",
            committed: None,
        };
        let release_order = |host, other| order(Channel::Release, plain(host), plain(other));
        assert_eq!(release_order("0.2.0", "0.10.0"), Some(Decision::Newer));
        assert_eq!(release_order("0.2.0", "0.1.9"), Some(Decision::Older));
        assert_eq!(
            release_order("0.2.0", "0.2.0+build.7"),
            Some(Decision::Same)
        );
        assert_eq!(release_order("0.2.0", "latest"), None);
    }

    #[test]
    fn a_release_takes_only_a_strictly_higher_version() {
        let cases = [
            ("0.2.0-rc.1", "0.2.0-rc.1", Decision::Same),
            ("0.2.0-rc.1", "0.2.0-rc.2", Decision::Newer),
            ("0.2.0-rc.2", "0.2.0-rc.10", Decision::Newer),
            ("0.2.0-rc.1", "0.2.0", Decision::Newer),
            ("0.2.0", "0.2.0-rc.9", Decision::Older),
            ("0.2.0", "0.1.9", Decision::Older),
            ("0.2.0", "0.10.0", Decision::Newer),
            ("0.2.0", "0.2.0+build.7", Decision::Same),
        ];
        for (ours, published, expected) in cases {
            let ours = Build {
                version: ours,
                revision: "",
                committed: None,
            };
            assert_eq!(
                decide(Channel::Release, ours, &release(published)),
                Ok(expected),
                "{} against {published}",
                ours.version
            );
        }
        let ours = Build {
            version: "0.2.0",
            revision: "",
            committed: None,
        };
        assert!(decide(Channel::Release, ours, &release("latest")).is_err());
    }

    #[test]
    fn a_manifest_of_another_schema_or_channel_or_with_a_malformed_revision_is_refused() {
        let refused = [
            (
                r#"{"schema":2,"version":"1.0.0","channel":"release","artifacts":{}}"#,
                Channel::Release,
                "schema 2",
            ),
            (
                r#"{"schema":1,"version":"1.0.0","channel":"release","artifacts":{}}"#,
                Channel::Development,
                "release channel",
            ),
            (
                r#"{"schema":1,"version":"1.0.0","channel":"development","revision":"ABCDEF012345","artifacts":{}}"#,
                Channel::Development,
                "could not be read",
            ),
            (
                r#"{"schema":1,"version":"1.0.0","channel":"development","revision":"abc","artifacts":{}}"#,
                Channel::Development,
                "could not be read",
            ),
            (
                r#"{"schema":1,"version":"1.0.0","channel":"development","revision":"0123456789ab","committed":"1760000000","artifacts":{}}"#,
                Channel::Development,
                "could not be read",
            ),
            (
                r#"{"schema":1,"version":"1.0.0","channel":"development","revision":"0123456789ab","committed":-1,"artifacts":{}}"#,
                Channel::Development,
                "could not be read",
            ),
            // A release names no revision: one that did would be printed and compared as a
            // development build.
            (
                r#"{"schema":1,"version":"1.0.0","channel":"release","revision":"0123456789ab","artifacts":{}}"#,
                Channel::Release,
                "names a source revision",
            ),
            (
                r#"{"schema":1,"version":"1 0","channel":"release","artifacts":{}}"#,
                Channel::Release,
                "could not be read",
            ),
            (
                r#"{"schema":1,"channel":"release","artifacts":{}}"#,
                Channel::Release,
                "could not be read",
            ),
            ("not json", Channel::Release, "could not be read"),
        ];
        for (json, channel, expected) in refused {
            let error = manifest(json, channel).err().unwrap();
            assert!(error.contains(expected), "{json}: {error}");
        }
        let later =
            r#"{"schema":1,"version":"1.0.0","channel":"release","signed_by":"x","artifacts":{}}"#;
        assert!(manifest(later, Channel::Release).is_ok());
    }

    fn source(channel: &str) -> Source {
        Source::for_channel(channel, None).unwrap()
    }

    /// A channel's signing key, made as `rdx-update-sign generate` makes it, and the public key
    /// a build would compile in for it.
    fn publisher() -> (rdx_update_sign::PrivateKey, PublicKey) {
        let key = rdx_update_sign::PrivateKey::generate().unwrap();
        let public = PublicKey::from_text(&key.public_text().unwrap()).unwrap();
        (key, public)
    }

    fn development_json(revision: &str, committed: u64) -> String {
        format!(
            r#"{{"schema":1,"version":"0.2.0-rc.1","channel":"development","revision":"{revision}","committed":{committed},"artifacts":{{}}}}"#
        )
    }

    /// A manifest is taken only with its channel's signature over its exact bytes: one changed
    /// byte that still reads as a manifest, no signature, another key's signature and a
    /// signature that is not one are each refused, and only the publisher's own is taken.
    #[test]
    fn a_manifest_is_taken_only_with_its_publishers_signature_over_its_exact_bytes() {
        let (key, public) = publisher();
        let (other, _) = publisher();
        let json = development_json(THEIRS, AT + 1);
        let pointer = Pointer::read(json.as_bytes(), Channel::Development).unwrap();
        let signature = key.sign(json.as_bytes()).unwrap();
        let verified = |bytes: &str, signature: Option<&[u8]>| {
            pointer.verified(bytes.as_bytes(), signature, Channel::Development, &public)
        };

        let taken = verified(&json, Some(signature.as_bytes())).unwrap();
        assert_eq!(taken.revision.as_deref(), Some(THEIRS));
        assert_eq!(taken.committed, Some(AT + 1));

        // A later commit time, which on its own would read as a newer build.
        let changed = development_json(THEIRS, AT + 9);
        assert_eq!(changed.len(), json.len());
        let other_signature = other.sign(json.as_bytes()).unwrap();
        let uppercase = signature.to_uppercase();
        let refused = [
            (changed.as_str(), Some(signature.as_bytes()), UNTRUSTED),
            (json.as_str(), Some(other_signature.as_bytes()), UNTRUSTED),
            (json.as_str(), Some(b"".as_slice()), UNTRUSTED),
            (json.as_str(), Some(uppercase.as_bytes()), UNTRUSTED),
        ];
        for (bytes, signature, expected) in refused {
            assert_eq!(
                verified(bytes, signature).err().as_deref(),
                Some(expected),
                "{bytes} with {:?}",
                signature.map(String::from_utf8_lossy)
            );
        }
        let unsigned = verified(&json, None).err().unwrap();
        assert_eq!(
            unsigned,
            "The published build v0.2.0-rc.1-ba9876543210 has no signature, so this rdx does not trust it. Nothing was installed."
        );
    }

    /// `latest.json` only names the newest build: its own words carry no weight, and the build's
    /// signed manifest is what is compared with this build. One that names an older commit is
    /// older whatever the pointer says, and a signed manifest of another build than the pointer
    /// names is refused. The two addresses are where the publish scripts put them.
    #[test]
    fn the_pointer_names_the_build_and_only_its_signed_manifest_is_compared() {
        let (key, public) = publisher();
        let claims_later = development_json(THEIRS, AT + 100);
        let pointer = Pointer::read(claims_later.as_bytes(), Channel::Development).unwrap();
        let source = source("development");
        assert_eq!(
            pointer.manifest_url(&source).unwrap().as_str(),
            "https://dl-dev.getrdx.io/v0.2.0-rc.1-ba9876543210/manifest.json"
        );
        assert_eq!(
            pointer.signature_url(&source).unwrap().as_str(),
            "https://dl-dev.getrdx.io/v0.2.0-rc.1-ba9876543210/manifest.json.sig"
        );

        let older = development_json(THEIRS, AT - 1);
        let signed = pointer
            .verified(
                older.as_bytes(),
                Some(key.sign(older.as_bytes()).unwrap().as_bytes()),
                Channel::Development,
                &public,
            )
            .unwrap();
        let ours = Build {
            version: "0.2.0-rc.1",
            revision: OURS,
            committed: Some(AT),
        };
        assert_eq!(
            decide(Channel::Development, ours, &signed),
            Ok(Decision::Older)
        );

        let another = development_json("00000000abcd", AT + 100);
        let refused = pointer
            .verified(
                another.as_bytes(),
                Some(key.sign(another.as_bytes()).unwrap().as_bytes()),
                Channel::Development,
                &public,
            )
            .err()
            .unwrap();
        assert!(refused.contains("names another build"), "{refused}");

        let release = br#"{"schema":1,"version":"1.0.0","channel":"release","artifacts":{}}"#;
        let pointer = Pointer::read(release, Channel::Release).unwrap();
        assert_eq!(
            pointer
                .manifest_url(&self::source("release"))
                .unwrap()
                .as_str(),
            "https://github.com/GetRDX/rdx/releases/download/v1.0.0/manifest.json"
        );
        assert_eq!(
            pointer
                .signature_url(&self::source("release"))
                .unwrap()
                .as_str(),
            "https://github.com/GetRDX/rdx/releases/download/v1.0.0/manifest.json.sig"
        );
        let custom_release =
            Source::for_channel("release", Some("https://downloads.example/rdx")).unwrap();
        assert_eq!(
            pointer.manifest_url(&custom_release).unwrap().as_str(),
            "https://downloads.example/rdx/v1.0.0/manifest.json"
        );
    }

    #[test]
    fn each_channel_reads_its_own_newest_manifest_and_others_have_none() {
        assert_eq!(
            source("development").manifest.as_str(),
            "https://dl-dev.getrdx.io/development/latest.json"
        );
        assert_eq!(
            source("release").manifest.as_str(),
            "https://github.com/GetRDX/rdx/releases/latest/download/latest.json"
        );
        assert!(Source::for_channel("beta", None)
            .unwrap_err()
            .contains("beta channel"));
        let under = Source::for_channel("release", Some("https://downloads.example/rdx")).unwrap();
        assert_eq!(
            under.manifest.as_str(),
            "https://downloads.example/rdx/latest.json"
        );
        let fork = Source::for_channel(
            "release",
            Some("https://github.com/example-org/rdx/releases"),
        )
        .unwrap();
        assert_eq!(
            fork.manifest.as_str(),
            "https://github.com/example-org/rdx/releases/latest/download/latest.json"
        );
    }

    #[test]
    fn a_base_that_is_not_plain_https_is_refused() {
        for base in [
            "http://dl.getrdx.io",
            "ftp://dl.getrdx.io",
            "https://user@example.com",
            "https://dl.getrdx.io/?key=1",
            "not a url",
        ] {
            assert!(
                Source::for_channel("release", Some(base)).is_err(),
                "{base}"
            );
        }
    }

    #[test]
    fn an_artifact_is_relative_to_the_base_or_absolute_on_its_own_https_origin() {
        let source = source("development");
        let resolved = |url: &str| source.artifact_url(url).map(|url| url.to_string());
        assert_eq!(
            resolved("v0.2.0-0123456789ab/rdx-macos-arm64.tar.gz").as_deref(),
            Ok("https://dl-dev.getrdx.io/v0.2.0-0123456789ab/rdx-macos-arm64.tar.gz")
        );
        assert_eq!(
            resolved("https://dl-dev.getrdx.io/v1/rdx.zip").as_deref(),
            Ok("https://dl-dev.getrdx.io/v1/rdx.zip")
        );
        for refused in [
            "http://dl-dev.getrdx.io/v1/rdx.zip",
            "https://dl.getrdx.io/v1/rdx.zip",
            "https://dl-dev.getrdx.io.example/v1/rdx.zip",
            "https://dl-dev.getrdx.io:8443/v1/rdx.zip",
            "//downloads.example/v1/rdx.zip",
            "file:///tmp/rdx.zip",
        ] {
            assert!(resolved(refused).is_err(), "{refused}");
        }
        let on_example = Source::for_channel("release", Some("https://example.com")).unwrap();
        assert!(on_example.artifact_url("v1/rdx.zip").is_ok());
        assert!(on_example
            .artifact_url("https://user@example.com/v1/rdx.zip")
            .is_err());

        let github = self::source("release");
        assert_eq!(
            github
                .artifact_url("download/v1.0.0/rdx-macos-arm64.tar.gz")
                .map(|url| url.to_string())
                .as_deref(),
            Ok("https://github.com/GetRDX/rdx/releases/download/v1.0.0/rdx-macos-arm64.tar.gz")
        );
        for escaped in [
            "https://github.com/other/rdx/releases/download/v1.0.0/rdx-macos-arm64.tar.gz",
            "/other/rdx/releases/download/v1.0.0/rdx-macos-arm64.tar.gz",
            "../archive/refs/tags/v1.0.0.tar.gz",
        ] {
            assert!(github.artifact_url(escaped).is_err(), "{escaped}");
        }
    }

    #[test]
    fn an_artifact_entry_needs_a_digest_and_a_size_within_the_cap() {
        let source = source("release");
        let entry = |sha: &str, size: u64| {
            let json = format!(
                r#"{{"schema":1,"version":"1.0.0","channel":"release","artifacts":{{"macos-arm64":{{"url":"download/v1.0.0/rdx-macos-arm64.tar.gz","sha256":"{sha}","size":{size}}}}}}}"#
            );
            manifest(&json, Channel::Release)
                .unwrap()
                .artifact("macos-arm64", &source)
        };
        let digest = "AB".repeat(32);
        let artifact = entry(&digest, 10).unwrap();
        assert_eq!(artifact.sha256, "ab".repeat(32));
        assert_eq!(artifact.size, 10);
        assert!(entry(&digest, 0).is_err());
        assert!(entry(&digest, MAX_ARTIFACT_BYTES + 1).is_err());
        assert!(entry("abc", 10).is_err());
        assert!(entry(&"zz".repeat(32), 10).is_err());
        let missing = manifest(
            r#"{"schema":1,"version":"1.0.0","channel":"release","artifacts":{}}"#,
            Channel::Release,
        )
        .unwrap()
        .artifact("windows-x64", &source)
        .unwrap_err();
        assert_eq!(
            missing,
            "No rdx for windows-x64 has been published on the release channel yet. Nothing was installed."
        );
    }

    #[test]
    fn an_app_entry_is_held_to_the_rules_of_an_artifact_and_kept_apart_from_them() {
        let source = source("release");
        let digest = "cd".repeat(32);
        let with_apps = |apps: &str| {
            let json = format!(
                r#"{{"schema":1,"version":"1.0.0","channel":"release","artifacts":{{"macos-arm64":{{"url":"download/v1.0.0/rdx-macos-arm64.tar.gz","sha256":"{digest}","size":5}}}}{apps}}}"#
            );
            manifest(&json, Channel::Release).unwrap()
        };
        let published = with_apps(&format!(
            r#","apps":{{"macos-arm64":{{"url":"download/v1.0.0/RDX-macos-arm64.zip","sha256":"{digest}","size":7}},"windows-x64":{{"url":"https://elsewhere.example/RDX.zip","sha256":"{digest}","size":7}},"bad":{{"url":"download/v1/x.zip","sha256":"abc","size":7}}}}"#
        ));
        let app = published.app("macos-arm64", &source).unwrap();
        assert_eq!(
            app.url.as_str(),
            "https://github.com/GetRDX/rdx/releases/download/v1.0.0/RDX-macos-arm64.zip"
        );
        assert_eq!(app.size, 7);
        assert_ne!(published.artifact("macos-arm64", &source).unwrap(), app);
        assert!(
            published.app("windows-x64", &source).is_err(),
            "another origin"
        );
        assert!(published.app("bad", &source).is_err(), "no digest");
        let before = with_apps("");
        assert_eq!(
            before.app("macos-arm64", &source).unwrap_err(),
            "No RDX app for macos-arm64 has been published on the release channel yet. Nothing was installed."
        );
        assert!(before.artifact("macos-arm64", &source).is_ok());
    }
}
