//! The requests that arm the latency probe and the session journal, and the private directory
//! they and the journals live in (the standalone Direct session design, "Observability";
//! `docs/session-observation.md`, `docs/latency.md`).
//!
//! The directory is the viewer's private runtime directory, handed in by the shell through
//! `PlatformServices::observation_directory`: the core reads no environment and builds no
//! path. A request is read under the rules of the Electron viewer's observation journal: the
//! directory is a real directory of the account running the viewer with mode 0700, the file
//! is a regular file of the same owner with mode 0600, one link and at most 1024 bytes, and
//! it is read through the descriptor that passed those checks. A request that fails any of
//! them, or is malformed, or is not armed in time, is no request: nothing is told of why.

use serde_json::{Map, Value};
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub(crate) const PROBE_REQUEST: &str = "latency-probe-request.json";
pub(crate) const AUDIO_PROBE_REQUEST: &str = "audio-probe-request.json";
pub(crate) const JOURNAL_REQUEST: &str = "session-journal-request.json";
const MAX_REQUEST_BYTES: u64 = 1024;
/// A session journal request must expire within this long of being read.
const JOURNAL_ARMED_FOR_MS: i64 = 90_000;
const MAX_RUN_SECONDS: i64 = 1800;
const MAX_SETTLE_MS: i64 = 60_000;
const MAX_TRIALS: i64 = 500;
/// Move trials alternate between the activation point and this many thousandths to its right.
pub(crate) const MOVE_OFFSET: u16 = 5;

/// The directory a request is read from and a journal is created in: a real directory of the
/// account the core runs as, with mode 0700.
#[derive(Debug, Clone)]
pub(crate) struct Directory {
    path: PathBuf,
    owner: u32,
}

impl Directory {
    pub(crate) fn open(path: &str) -> Option<Self> {
        let path = PathBuf::from(path);
        let info = std::fs::symlink_metadata(&path).ok()?;
        // SAFETY: geteuid has no preconditions and cannot fail.
        let me = unsafe { libc::geteuid() };
        let is_private = info.is_dir() && info.uid() == me && info.mode() & 0o777 == 0o700;
        is_private.then(|| Self {
            path,
            owner: info.uid(),
        })
    }

    /// The request `name`, through a descriptor that passed the checks.
    pub(crate) fn read(&self, name: &str) -> Option<Vec<u8>> {
        let path = self.path.join(name);
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .ok()?;
        let info = file.metadata().ok()?;
        let is_private = info.is_file()
            && info.nlink() == 1
            && info.uid() == self.owner
            && info.mode() & 0o777 == 0o600
            && info.len() <= MAX_REQUEST_BYTES;
        if !is_private {
            return None;
        }
        let mut bytes = Vec::with_capacity(info.len() as usize);
        file.by_ref()
            .take(MAX_REQUEST_BYTES + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        (bytes.len() as u64 == info.len()).then_some(bytes)
    }

    /// A new file `name`, mode 0600, that must not exist yet: `O_EXCL` does not follow a link.
    pub(crate) fn create(&self, name: &str) -> Option<File> {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(self.path.join(name))
            .ok()
    }
}

/// The wall clock in ms, as a request's expiry is written.
pub(crate) fn wall_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        })
}

/// Armed by `session-journal-request.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JournalRequest {
    pub run_id: String,
    pub duration: Duration,
}

/// Armed by `latency-probe-request.json`, the existing request of `scripts/latency_bench.py`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ProbeRequest {
    pub config: ProbeConfig,
    /// How long the run may last from now.
    pub duration: Duration,
    /// The window content size the run asks for, which the shell applies.
    pub window: Option<(u32, u32)>,
}

/// Armed by `audio-probe-request.json`: the tone challenge of `scripts/audio_challenge.mjs`,
/// which the core's detector listens for in the sound it renders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AudioProbeRequest {
    pub run_id: String,
    /// How long the run may last from now.
    pub duration: Duration,
    /// The left and right frequency of each of the challenge's six steps, in Hz. The rest of
    /// the challenge (rate, level and timing) is fixed by the schema.
    pub steps: [(u16, u16); AUDIO_STEPS],
}

/// The steps of the audio challenge.
pub(crate) const AUDIO_STEPS: usize = 6;
/// The range of a challenge frequency, and the least gap between any two of its twelve.
const AUDIO_HZ: std::ops::RangeInclusive<i64> = 400..=3500;
const AUDIO_HZ_APART: u16 = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeInput {
    Key,
    Click,
    Move,
}

impl ProbeInput {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Key => "key",
            Self::Click => "click",
            Self::Move => "move",
        }
    }
}

/// A point or a square in thousandths of the decoded frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Region {
    pub x: u16,
    pub y: u16,
    pub size: u16,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ProbeConfig {
    pub run_id: String,
    pub trials: u32,
    pub input: ProbeInput,
    pub region: Region,
    /// The activation point.
    pub click: (u16, u16),
    pub gap_min_ms: u32,
    pub gap_max_ms: u32,
    pub timeout_ms: u32,
    pub settle_ms: u32,
}

fn object<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Map<String, Value>> {
    let map = value.as_object()?;
    (map.len() == keys.len() && keys.iter().all(|key| map.contains_key(*key))).then_some(map)
}

fn integer(value: &Value, low: i64, high: i64) -> Option<i64> {
    value
        .as_i64()
        .filter(|number| (low..=high).contains(number))
}

fn run_id(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    let is_run_id = text.len() == 32
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    is_run_id.then(|| text.to_owned())
}

pub(crate) fn parse_journal_request(bytes: &[u8], now_ms: i64) -> Option<JournalRequest> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let request = object(
        &value,
        &["schema_version", "run_id", "expires_at_ms", "duration_s"],
    )?;
    if request["schema_version"] != 1 {
        return None;
    }
    let armed_for = integer(&request["expires_at_ms"], 0, i64::MAX)? - now_ms;
    if !(1..=JOURNAL_ARMED_FOR_MS).contains(&armed_for) {
        return None;
    }
    let seconds = integer(&request["duration_s"], 1, MAX_RUN_SECONDS)?;
    Some(JournalRequest {
        run_id: run_id(&request["run_id"])?,
        duration: Duration::from_secs(seconds as u64),
    })
}

/// The probe request, by the rules of the Electron viewer's `parseLatencyProbeRequest`: exactly
/// its keys plus the optional `settle_ms`, `require_direct` and `window`.
pub(crate) fn parse_probe_request(bytes: &[u8], now_ms: i64) -> Option<ProbeRequest> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let map = value.as_object()?;
    let optional = ["settle_ms", "require_direct", "window"];
    let mut keys = vec![
        "schema_version",
        "expires_at_ms",
        "run_id",
        "trials",
        "input",
        "region",
        "click",
        "gap_min_ms",
        "gap_max_ms",
        "timeout_ms",
    ];
    keys.extend(optional.iter().filter(|key| map.contains_key(**key)));
    let request = object(&value, &keys)?;
    if request["schema_version"] != 1 {
        return None;
    }
    let duration_ms = integer(&request["expires_at_ms"], 0, i64::MAX)? - now_ms;
    if !(1..=MAX_RUN_SECONDS * 1000).contains(&duration_ms) {
        return None;
    }
    let config = probe_config(request)?;
    let window = match request.get("window") {
        None => None,
        Some(window) => {
            let window = object(window, &["width", "height"])?;
            let width = integer(&window["width"], 480, 3840)?;
            let height = integer(&window["height"], 320, 2160)?;
            Some((width as u32, height as u32))
        }
    };
    Some(ProbeRequest {
        config,
        duration: Duration::from_millis(duration_ms as u64),
        window,
    })
}

/// The audio probe request: exactly `schema_version`, `run_id`, `expires_at_ms` and `steps`,
/// the last being six `{left_hz, right_hz}` whose twelve frequencies lie in 400 to 3500 Hz and
/// are 100 Hz apart, as the detector of `scripts/audio_detector.mjs` takes them.
pub(crate) fn parse_audio_probe_request(bytes: &[u8], now_ms: i64) -> Option<AudioProbeRequest> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let request = object(
        &value,
        &["schema_version", "run_id", "expires_at_ms", "steps"],
    )?;
    if request["schema_version"] != 1 {
        return None;
    }
    let duration_ms = integer(&request["expires_at_ms"], 0, i64::MAX)? - now_ms;
    if !(1..=MAX_RUN_SECONDS * 1000).contains(&duration_ms) {
        return None;
    }
    let listed = request["steps"].as_array()?;
    if listed.len() != AUDIO_STEPS {
        return None;
    }
    let mut steps = [(0, 0); AUDIO_STEPS];
    for (step, listed) in steps.iter_mut().zip(listed) {
        let listed = object(listed, &["left_hz", "right_hz"])?;
        let hz =
            |value: &Value| integer(value, *AUDIO_HZ.start(), *AUDIO_HZ.end()).map(|hz| hz as u16);
        *step = (hz(&listed["left_hz"])?, hz(&listed["right_hz"])?);
    }
    let mut all: Vec<u16> = steps
        .iter()
        .flat_map(|&(left, right)| [left, right])
        .collect();
    all.sort_unstable();
    if all
        .windows(2)
        .any(|pair| pair[1] - pair[0] < AUDIO_HZ_APART)
    {
        return None;
    }
    Some(AudioProbeRequest {
        run_id: run_id(&request["run_id"])?,
        duration: Duration::from_millis(duration_ms as u64),
        steps,
    })
}

fn thousandths(value: &Value) -> Option<u16> {
    integer(value, 0, 1000).map(|number| number as u16)
}

fn probe_config(request: &Map<String, Value>) -> Option<ProbeConfig> {
    let input = match request["input"].as_str()? {
        "key" => ProbeInput::Key,
        "click" => ProbeInput::Click,
        "move" => ProbeInput::Move,
        _ => return None,
    };
    let (region, click) = geometry(request, input)?;
    let gap_min = integer(&request["gap_min_ms"], 50, 5000)?;
    let gap_max = integer(&request["gap_max_ms"], gap_min, 5000)?;
    let settle = match request.get("settle_ms") {
        None => 0,
        Some(settle) => integer(settle, 0, MAX_SETTLE_MS)?,
    };
    // Whether Direct media must present is no question here: the native viewer has no other
    // path. The flag is accepted for requests that carry it.
    if let Some(require) = request.get("require_direct") {
        require.as_bool()?;
    }
    Some(ProbeConfig {
        run_id: run_id(&request["run_id"])?,
        trials: integer(&request["trials"], 1, MAX_TRIALS)? as u32,
        input,
        region,
        click,
        gap_min_ms: gap_min as u32,
        gap_max_ms: gap_max as u32,
        timeout_ms: integer(&request["timeout_ms"], 250, 10_000)? as u32,
        settle_ms: settle as u32,
    })
}

/// The sampled square and the activation point, in thousandths of the frame. The square
/// lies in the frame, and the activation point (beside it in move mode too) lies outside it,
/// since the host cursor rests there.
fn geometry(request: &Map<String, Value>, input: ProbeInput) -> Option<(Region, (u16, u16))> {
    let region = object(&request["region"], &["x", "y", "size"])?;
    let click = object(&request["click"], &["x", "y"])?;
    let size = integer(&region["size"], 4, 250)? as u16;
    let (x, y) = (thousandths(&region["x"])?, thousandths(&region["y"])?);
    // Doubled, so that an odd size has its half.
    let (side, x2, y2) = (u32::from(size), u32::from(x) * 2, u32::from(y) * 2);
    if x2 < side || x2 + side > 2000 || y2 < side || y2 + side > 2000 {
        return None;
    }
    let (click_x, click_y) = (thousandths(&click["x"])?, thousandths(&click["y"])?);
    let covers = |point_x: u16| {
        u32::from(point_x.abs_diff(x)) * 2 <= side && u32::from(click_y.abs_diff(y)) * 2 <= side
    };
    let is_covered =
        covers(click_x) || (input == ProbeInput::Move && covers((click_x + MOVE_OFFSET).min(1000)));
    (!is_covered).then_some((Region { x, y, size }, (click_x, click_y)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::Scratch;
    use std::os::unix::fs::PermissionsExt;

    const NOW: i64 = 1_700_000_000_000;
    const RUN: &str = "0123456789abcdef0123456789abcdef";

    /// The request `scripts/latency_bench.py` writes (`build_request`).
    fn probe(extra: &str) -> String {
        format!(
            r#"{{"schema_version":1,"expires_at_ms":{},"run_id":"{RUN}","trials":50,"input":"key",
            "region":{{"x":500,"y":500,"size":40}},"click":{{"x":350,"y":350}},
            "gap_min_ms":200,"gap_max_ms":600,"timeout_ms":2000{extra}}}"#,
            NOW + 120_000
        )
    }

    #[test]
    fn the_benchs_probe_request_is_read_with_its_optional_keys() {
        let plain = parse_probe_request(probe("").as_bytes(), NOW).unwrap();
        assert_eq!(plain.config.run_id, RUN);
        assert_eq!(plain.config.trials, 50);
        assert_eq!(plain.config.input, ProbeInput::Key);
        assert_eq!(
            plain.config.region,
            Region {
                x: 500,
                y: 500,
                size: 40
            }
        );
        assert_eq!(plain.config.click, (350, 350));
        assert_eq!((plain.config.settle_ms, plain.window), (0, None));
        assert_eq!(plain.duration, Duration::from_secs(120));

        let extra =
            r#","window":{"width":1280,"height":768},"settle_ms":3000,"require_direct":true"#;
        let full = parse_probe_request(probe(extra).as_bytes(), NOW).unwrap();
        assert_eq!(
            (full.config.settle_ms, full.window),
            (3000, Some((1280, 768)))
        );
    }

    /// Viewers reject a request with a key they do not know, and the bench relies on it to
    /// find a viewer that cannot do what it asked, so every deviation is a refusal.
    #[test]
    fn a_probe_request_that_deviates_in_any_way_is_no_request() {
        let ok = probe("");
        let cases = [
            ("an unknown key", probe(r#","verbose":true"#)),
            (
                "another schema",
                ok.replace(r#""schema_version":1"#, r#""schema_version":2"#),
            ),
            ("a short run id", ok.replace(RUN, "0123")),
            ("an upper-case run id", ok.replace(RUN, &RUN.to_uppercase())),
            (
                "a key that is no input",
                ok.replace(r#""input":"key""#, r#""input":"tap""#),
            ),
            ("no trials", ok.replace(r#""trials":50"#, r#""trials":0"#)),
            (
                "too many trials",
                ok.replace(r#""trials":50"#, r#""trials":501"#),
            ),
            (
                "a square past the frame",
                ok.replace(r#""x":500,"y":500"#, r#""x":990,"y":500"#),
            ),
            (
                "a click inside the square",
                ok.replace(r#""x":350,"y":350"#, r#""x":505,"y":500"#),
            ),
            (
                "a gap above the maximum",
                ok.replace(r#""gap_max_ms":600"#, r#""gap_max_ms":100"#),
            ),
            (
                "a timeout too short",
                ok.replace(r#""timeout_ms":2000"#, r#""timeout_ms":100"#),
            ),
            (
                "a window too small",
                probe(r#","window":{"width":100,"height":768}"#),
            ),
            ("a non-boolean flag", probe(r#","require_direct":1"#)),
        ];
        for (what, request) in cases {
            assert_eq!(parse_probe_request(request.as_bytes(), NOW), None, "{what}");
        }
        // Moving beside the square is refused as well as clicking in it.
        let near = ok
            .replace(r#""input":"key""#, r#""input":"move""#)
            .replace(r#""x":350,"y":350"#, r#""x":475,"y":500"#);
        assert_eq!(parse_probe_request(near.as_bytes(), NOW), None);
    }

    #[test]
    fn a_probe_request_is_armed_only_for_the_runs_own_time() {
        let at =
            |expires: i64| probe("").replace(&(NOW + 120_000).to_string(), &expires.to_string());
        assert!(parse_probe_request(at(NOW + 1800 * 1000).as_bytes(), NOW).is_some());
        assert_eq!(
            parse_probe_request(at(NOW + 1800 * 1000 + 1).as_bytes(), NOW),
            None
        );
        assert_eq!(
            parse_probe_request(at(NOW).as_bytes(), NOW),
            None,
            "expired"
        );
    }

    /// The challenge of `scripts/audio_challenge.test.mjs`: twelve frequencies, left then right.
    const CHALLENGE: [(i64, i64); 6] = [
        (659, 1747),
        (2539, 997),
        (1451, 2801),
        (1999, 1213),
        (823, 2251),
        (3163, 523),
    ];

    fn steps(pairs: &[(i64, i64)]) -> String {
        let listed: Vec<String> = pairs
            .iter()
            .map(|(left, right)| format!(r#"{{"left_hz":{left},"right_hz":{right}}}"#))
            .collect();
        format!("[{}]", listed.join(","))
    }

    /// The request `scripts/latency_bench.py` writes for `--audio-challenge`
    /// (`build_audio_probe_request`).
    fn audio(steps: &str) -> String {
        format!(
            r#"{{"schema_version":1,"expires_at_ms":{},"run_id":"{RUN}","steps":{steps}}}"#,
            NOW + 120_000
        )
    }

    /// `CHALLENGE` with its fourth step's right frequency replaced.
    fn challenge_with(right: i64) -> String {
        let mut pairs = CHALLENGE;
        pairs[3].1 = right;
        audio(&steps(&pairs))
    }

    #[test]
    fn the_benchs_audio_probe_request_is_read_with_its_six_steps_and_its_time() {
        let request = audio(&steps(&CHALLENGE));
        let read = parse_audio_probe_request(request.as_bytes(), NOW).unwrap();
        assert_eq!(read.run_id, RUN);
        assert_eq!(read.duration, Duration::from_secs(120));
        assert_eq!(read.steps[0], (659, 1747));
        assert_eq!(read.steps[5], (3163, 523));
        assert!(
            request.len() < MAX_REQUEST_BYTES as usize,
            "{}",
            request.len()
        );
    }

    /// The detector takes exactly these challenges (`createAudioDetector`), and a viewer that
    /// is armed with another would listen for a sound nobody plays.
    #[test]
    fn an_audio_probe_request_the_detector_would_refuse_is_no_request() {
        let ok = audio(&steps(&CHALLENGE));
        let cases = [
            (
                "an unknown key",
                ok.replace(r#""steps""#, r#""loud":1,"steps""#),
            ),
            (
                "another schema",
                ok.replace(r#""schema_version":1"#, r#""schema_version":2"#),
            ),
            ("a short run id", ok.replace(RUN, "0123")),
            ("five steps", audio(&steps(&CHALLENGE[..5]))),
            (
                "seven steps",
                audio(&steps(&[&CHALLENGE[..], &[(3401, 3299)]].concat())),
            ),
            ("a frequency below the range", challenge_with(399)),
            ("a frequency above the range", challenge_with(3501)),
            ("a fraction of a hertz", ok.replace("1213", "1213.5")),
            ("a repeated frequency", challenge_with(997)),
            ("two frequencies 99 Hz apart", challenge_with(1096)),
            (
                "an extra key in a step",
                ok.replace(r#""left_hz":659"#, r#""gain":1,"left_hz":659"#),
            ),
            ("steps that are no list", audio("{}")),
        ];
        for (what, request) in cases {
            assert_eq!(
                parse_audio_probe_request(request.as_bytes(), NOW),
                None,
                "{what}"
            );
        }
        // 100 Hz apart is as close as the detector allows.
        let apart = challenge_with(1097);
        assert!(
            parse_audio_probe_request(apart.as_bytes(), NOW).is_some(),
            "100 Hz"
        );
        for edge in [400, 3500] {
            let request = challenge_with(edge);
            assert!(
                parse_audio_probe_request(request.as_bytes(), NOW).is_some(),
                "{edge} Hz"
            );
        }
    }

    #[test]
    fn an_audio_probe_request_is_armed_only_for_the_runs_own_time() {
        let at = |expires: i64| {
            audio(&steps(&CHALLENGE)).replace(&(NOW + 120_000).to_string(), &expires.to_string())
        };
        assert!(parse_audio_probe_request(at(NOW + 1800 * 1000).as_bytes(), NOW).is_some());
        assert_eq!(
            parse_audio_probe_request(at(NOW + 1800 * 1000 + 1).as_bytes(), NOW),
            None
        );
        assert_eq!(
            parse_audio_probe_request(at(NOW).as_bytes(), NOW),
            None,
            "expired"
        );
    }

    fn journal(expires: i64, seconds: i64) -> String {
        format!(
            r#"{{"schema_version":1,"run_id":"{RUN}","expires_at_ms":{expires},"duration_s":{seconds}}}"#
        )
    }

    /// "armed for at most 90 s; it names a duration of at most 1800 s".
    #[test]
    fn a_journal_request_is_armed_for_90_seconds_and_names_up_to_1800() {
        let read = |request: String| parse_journal_request(request.as_bytes(), NOW);
        let ok = read(journal(NOW + 90_000, 1800)).unwrap();
        assert_eq!(
            (ok.run_id.as_str(), ok.duration),
            (RUN, Duration::from_secs(1800))
        );
        assert_eq!(read(journal(NOW + 90_001, 600)), None, "armed too long");
        assert_eq!(read(journal(NOW, 600)), None, "expired");
        assert_eq!(read(journal(NOW + 1000, 1801)), None, "a run too long");
        assert_eq!(read(journal(NOW + 1000, 0)), None, "no run");
        let extra = journal(NOW + 1000, 60).replace('}', r#","path":"x"}"#);
        assert_eq!(read(extra), None, "an unknown key");
    }

    /// Writes `name` into the scratch directory with `mode`.
    fn file(scratch: &Scratch, name: &str, mode: u32) -> PathBuf {
        let path = scratch.0.join(name);
        std::fs::write(&path, b"{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    /// The Electron viewer's rules for the request file and its directory.
    #[test]
    fn a_request_is_read_only_from_a_private_directory_as_a_private_file() {
        let scratch = Scratch::new("request");
        let directory = Directory::open(scratch.0.to_str().unwrap()).unwrap();
        file(&scratch, "good.json", 0o600);
        assert_eq!(
            directory.read("good.json").as_deref(),
            Some(b"{}".as_slice())
        );

        file(&scratch, "open.json", 0o644);
        assert_eq!(directory.read("open.json"), None, "mode 0644");
        let linked = file(&scratch, "linked.json", 0o600);
        std::fs::hard_link(&linked, scratch.0.join("alias.json")).unwrap();
        assert_eq!(directory.read("linked.json"), None, "two names");
        std::os::unix::fs::symlink(scratch.0.join("good.json"), scratch.0.join("link.json"))
            .unwrap();
        assert_eq!(directory.read("link.json"), None, "a link");
        let big = scratch.0.join("big.json");
        std::fs::write(&big, vec![b' '; 1025]).unwrap();
        std::fs::set_permissions(&big, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(directory.read("big.json"), None, "1025 bytes");
        assert_eq!(directory.read("missing.json"), None);

        std::fs::set_permissions(&scratch.0, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            Directory::open(scratch.0.to_str().unwrap()).is_none(),
            "mode 0755"
        );
        std::fs::set_permissions(&scratch.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let link = std::env::temp_dir().join(format!("rdx-viewer-core-dir-link-{}", wall_ms()));
        std::os::unix::fs::symlink(&scratch.0, &link).unwrap();
        assert!(Directory::open(link.to_str().unwrap()).is_none(), "a link");
        std::fs::remove_file(&link).unwrap();
    }

    #[test]
    fn a_journal_file_is_created_private_and_never_over_a_file_or_link_already_there() {
        let scratch = Scratch::new("create");
        let directory = Directory::open(scratch.0.to_str().unwrap()).unwrap();
        let file = directory.create("a.jsonl").unwrap();
        assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o600);
        assert!(directory.create("a.jsonl").is_none(), "it exists");
        std::os::unix::fs::symlink(scratch.0.join("elsewhere"), scratch.0.join("b.jsonl")).unwrap();
        assert!(
            directory.create("b.jsonl").is_none(),
            "a link is not followed"
        );
        assert!(!scratch.0.join("elsewhere").exists());
    }
}
