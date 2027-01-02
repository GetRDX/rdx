//! A session that records what it was sent and shows scripted pictures at scripted times,
//! on a clock that moves only when the server sleeps or waits.

use std::io::Cursor;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use base64::Engine;
use serde_json::{json, Value};

use crate::clock::Clock;
use crate::driver::{
    Button, ConnectInfo, ConnectRequest, DisplayInfo, Driver, DriverError, DriverErrorKind, Frame,
    HostDirectory, HostPlatformKind, HostView, LeaseView, NamedDevice, SessionInfo, Still,
    StillTarget, Stills, Unnamed,
};

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Event {
    Connect(ConnectRequest),
    Disconnect,
    Pointer(u16, u16),
    Button(Button, bool, u16, u16),
    Wheel(u16, u16, i16, i16),
    Key(u16, bool),
    ClipboardWrite(String),
    SelectDisplay(u32),
    Stills(StillTarget),
}

impl Event {
    fn is_input(&self) -> bool {
        !matches!(
            self,
            Event::Connect(_) | Event::Disconnect | Event::SelectDisplay(_) | Event::Stills(_)
        )
    }
}

/// What the fake says keeps input from the host, whenever no lease is held or it refuses
/// input.
pub(super) const FAKE_NOTE: &str = "The fake host takes no input now.";

/// When the host first grants input.
#[derive(Clone, Copy, Default)]
pub(super) enum FirstGrant {
    /// Before anything is sent.
    #[default]
    AtStart,
    /// Just as the first input packet goes out, as a grant that arrives meanwhile.
    OnFirstInput,
    /// Never: the packets are taken and reach no host.
    Never,
}

/// The host's grants as the session sees them: by default one lease, renewed every 250 ms
/// of the clock from its start, as a host renews it.
#[derive(Default)]
struct Lease {
    /// The driver cannot tell, as the headed one cannot.
    is_unknown: bool,
    first: FirstGrant,
    /// The host's renewals stop here.
    stops_at: Option<Duration>,
    /// Whether a lease that is no longer renewed runs out on the viewer
    /// `rdx_input::LEASE_LIFETIME` after its last renewal, as the core's does, or is still
    /// taken for held, as a viewer whose grants stopped arriving unnoticed would.
    lapses: bool,
    /// The host ends the lease here and begins another, a new epoch.
    new_epoch_at: Option<Duration>,
}

const RENEWAL: Duration = Duration::from_millis(250);

impl Lease {
    /// The lease at `now`, where the first input packet went out at `first_input`.
    fn at(&self, now: Duration, first_input: Option<Duration>) -> LeaseView {
        if self.is_unknown {
            return LeaseView::Unknown;
        }
        let granted = match (self.first, first_input) {
            (FirstGrant::AtStart, _) => Duration::ZERO,
            (FirstGrant::OnFirstInput, Some(at)) => at,
            (FirstGrant::OnFirstInput, None) | (FirstGrant::Never, _) => return LeaseView::NotHeld,
        };
        let (epoch, began) = match self.new_epoch_at {
            Some(at) if now >= at => (2, at),
            _ => (1, granted),
        };
        let renewed = self.stops_at.map_or(now, |stop| now.min(stop)).max(began);
        if self.lapses && now >= renewed + rdx_input::LEASE_LIFETIME {
            return LeaseView::NotHeld;
        }
        let renewals = (renewed - began).as_millis() / RENEWAL.as_millis();
        LeaseView::Held {
            epoch,
            token: 1 + renewals as u64,
        }
    }
}

#[derive(Default)]
struct World {
    now: Duration,
    events: Vec<(Duration, Event)>,
    frames: Vec<(Duration, Frame)>,
    platform: Option<HostPlatformKind>,
    features: Vec<String>,
    clipboard: String,
    hosts: Value,
    /// The views the directory was asked to list, in order.
    list_views: Vec<HostView>,
    /// What the directory says each text names; any other text names no device.
    names: Vec<(String, Result<NamedDevice, Unnamed>)>,
    /// How many times the directory was asked what a text names.
    named_asks: usize,
    rtt: Option<Duration>,
    /// What the directory is asked about applications, in order, as `host` or `host/typed`.
    app_asks: Vec<String>,
    /// What the directory lists as a host's applications.
    apps: Value,
    /// What the directory says to every question about applications, in place of its answers:
    /// the host not being reachable.
    apps_refusal: Option<String>,
    /// The call that fails: the nth (from 1) whose event matches, which then reaches no host,
    /// and the kind it fails as.
    failure: Option<(Matcher, usize, DriverErrorKind)>,
    /// Why the picture no longer follows the host, once it stopped.
    picture_stopped: Option<String>,
    /// How long asking for the newest picture takes, as a headed window's screenshot does.
    frame_cost: Duration,
    /// The calls agent control lets run before it is turned off, and what it says then;
    /// None while it stays on.
    turned_off: Option<(usize, String)>,
    /// How many calls asked agent control so far.
    asked: usize,
    lease: Lease,
    /// Input packets taken before every later one is refused as input that does not reach
    /// the host.
    input_refused_after: Option<usize>,
    /// The call (from 0, as they ask agent control) at which the action log can no longer be
    /// opened, and where it is.
    log_lost_at: Option<(usize, std::path::PathBuf)>,
    /// The application whose window the session shows.
    app: Option<String>,
    /// What the driver answers a native screenshot with; none scripted is an error.
    stills: Option<Result<Stills, DriverError>>,
}

impl World {
    fn lease_now(&self) -> LeaseView {
        let first_input = self
            .events
            .iter()
            .find(|(_, event)| event.is_input())
            .map(|(at, _)| *at);
        self.lease.at(self.now, first_input)
    }

    fn input_taken(&self) -> usize {
        self.events.iter().filter(|(_, e)| e.is_input()).count()
    }
}

type Shared = Arc<Mutex<World>>;

pub(super) type Matcher = fn(&Event) -> bool;

fn lock(world: &Shared) -> MutexGuard<'_, World> {
    world.lock().unwrap()
}

struct FakeClock(Shared);

impl Clock for FakeClock {
    fn now(&self) -> Duration {
        lock(&self.0).now
    }

    fn sleep(&self, duration: Duration) {
        lock(&self.0).now += duration;
    }
}

struct FakeDriver(Shared);

impl FakeDriver {
    fn record(&self, event: Event) -> Result<(), DriverError> {
        let mut world = lock(&self.0);
        let is_refused = world
            .input_refused_after
            .is_some_and(|taken| event.is_input() && world.input_taken() >= taken);
        if is_refused {
            return Err(DriverError::new(DriverErrorKind::NoInput, FAKE_NOTE));
        }
        if let Some((_, nth, kind)) = world
            .failure
            .as_mut()
            .filter(|(matches, ..)| matches(&event))
        {
            *nth -= 1;
            if *nth == 0 {
                let kind = *kind;
                world.failure = None;
                return Err(DriverError::new(kind, "The call failed."));
            }
        }
        let now = world.now;
        world.events.push((now, event));
        Ok(())
    }
}

impl Driver for FakeDriver {
    fn connect(&mut self, request: ConnectRequest) -> Result<ConnectInfo, DriverError> {
        let app = request.app.clone();
        self.record(Event::Connect(request))?;
        Ok(ConnectInfo {
            picture_width: 1280,
            picture_height: 800,
            host_platform: Some("macos".into()),
            features: lock(&self.0).features.clone(),
            app,
        })
    }

    fn disconnect(&mut self) {
        let _ = self.record(Event::Disconnect);
    }

    fn info(&self) -> SessionInfo {
        let world = lock(&self.0);
        if world.lease_now() != LeaseView::NotHeld {
            return SessionInfo {
                state: "ready".into(),
                features: world.features.clone(),
                app: world.app.clone(),
                ..SessionInfo::default()
            };
        }
        SessionInfo {
            state: "presenting".into(),
            input_state: Some("paused".into()),
            input_note: Some(FAKE_NOTE.into()),
            features: world.features.clone(),
            app: world.app.clone(),
            ..SessionInfo::default()
        }
    }

    fn frame(&self) -> Result<Option<Frame>, DriverError> {
        let mut world = lock(&self.0);
        stopped(&world)?;
        let cost = world.frame_cost;
        world.now += cost;
        let now = world.now;
        Ok(world
            .frames
            .iter()
            .rev()
            .find(|(at, _)| *at <= now)
            .map(|(_, frame)| frame.clone()))
    }

    fn wait_frame(&self, after_id: u64, timeout: Duration) -> Result<Option<Frame>, DriverError> {
        let mut world = lock(&self.0);
        stopped(&world)?;
        let deadline = world.now + timeout;
        let next = world
            .frames
            .iter()
            .find(|(at, frame)| frame.id > after_id && *at <= deadline)
            .cloned();
        Ok(match next {
            Some((at, frame)) => {
                world.now = world.now.max(at);
                Some(frame)
            }
            None => {
                world.now = deadline;
                None
            }
        })
    }

    fn pointer(&mut self, x: u16, y: u16) -> Result<(), DriverError> {
        self.record(Event::Pointer(x, y))
    }

    fn button(&mut self, button: Button, is_down: bool, x: u16, y: u16) -> Result<(), DriverError> {
        self.record(Event::Button(button, is_down, x, y))
    }

    fn wheel(&mut self, x: u16, y: u16, dx: i16, dy: i16) -> Result<(), DriverError> {
        self.record(Event::Wheel(x, y, dx, dy))
    }

    fn key(&mut self, usage: u16, is_down: bool) -> Result<(), DriverError> {
        self.record(Event::Key(usage, is_down))
    }

    fn clipboard_write(&mut self, text: String) -> Result<(), DriverError> {
        self.record(Event::ClipboardWrite(text))
    }

    fn clipboard_read(&mut self) -> Result<String, DriverError> {
        Ok(lock(&self.0).clipboard.clone())
    }

    fn displays(&self) -> Result<Vec<DisplayInfo>, DriverError> {
        Ok(vec![])
    }

    fn select_display(&mut self, id: u32) -> Result<(), DriverError> {
        self.record(Event::SelectDisplay(id))
    }

    fn host_platform(&self) -> Option<HostPlatformKind> {
        lock(&self.0).platform
    }

    fn rtt(&self) -> Option<Duration> {
        lock(&self.0).rtt
    }

    fn stills(&mut self, target: StillTarget) -> Result<Stills, DriverError> {
        self.record(Event::Stills(target))?;
        lock(&self.0).stills.clone().unwrap_or_else(|| {
            Err(DriverError::new(
                DriverErrorKind::Failed,
                "no still scripted",
            ))
        })
    }

    fn input_lease(&self) -> LeaseView {
        lock(&self.0).lease_now()
    }
}

fn stopped(world: &World) -> Result<(), DriverError> {
    match &world.picture_stopped {
        Some(message) => Err(DriverError::new(DriverErrorKind::Failed, message.clone())),
        None => Ok(()),
    }
}

struct FakeHosts(Shared);

impl HostDirectory for FakeHosts {
    fn list(&self, view: HostView) -> Result<Value, String> {
        let mut world = lock(&self.0);
        world.list_views.push(view);
        Ok(world.hosts.clone())
    }

    fn device(&self, host: &str) -> Result<NamedDevice, Unnamed> {
        let mut world = lock(&self.0);
        world.named_asks += 1;
        let named = world.names.iter().find(|(text, _)| text == host);
        named.map_or(Err(Unnamed::NoDevice), |(_, said)| said.clone())
    }

    fn apps(&self, host: &str) -> Result<Value, String> {
        let mut world = lock(&self.0);
        world.app_asks.push(host.to_owned());
        match &world.apps_refusal {
            Some(sentence) => Err(sentence.clone()),
            None => Ok(world.apps.clone()),
        }
    }

    /// Settles every name to the one application the harness lists, as a host listing only
    /// that one would.
    fn app_to_open(&self, host: &str, typed: &str) -> Result<String, String> {
        let mut world = lock(&self.0);
        world.app_asks.push(format!("{host}/{typed}"));
        match &world.apps_refusal {
            Some(sentence) => Err(sentence.clone()),
            None => Ok(LISTED_APP.to_owned()),
        }
    }
}

/// The identifier the fake directory settles every application to.
pub(super) const LISTED_APP: &str = "com.example.Listed";

/// A picture of `width` by `height` whose pixels `paint` gives.
pub(super) fn picture(
    id: u64,
    width: u32,
    height: u32,
    paint: impl Fn(u32, u32) -> [u8; 4],
) -> Frame {
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            rgba.extend_from_slice(&paint(x, y));
        }
    }
    Frame {
        id,
        width,
        height,
        rgba: Arc::new(rgba),
    }
}

/// Agent control as the harness has it: on, until the calls it lets run are used up.
fn permit(world: Shared) -> crate::Permit {
    Box::new(move || {
        let mut world = lock(&world);
        if let Some((call, log)) = &world.log_lost_at {
            if *call == world.asked {
                // A folder in its place: the log can no longer be opened.
                std::fs::remove_file(log).unwrap();
                std::fs::create_dir(log).unwrap();
            }
        }
        world.asked += 1;
        match &mut world.turned_off {
            Some((0, sentence)) => Err(sentence.clone()),
            Some((calls, _)) => {
                *calls -= 1;
                Ok(())
            }
            None => Ok(()),
        }
    })
}

pub(super) struct Harness {
    world: Shared,
    settings: tempfile::TempDir,
}

impl Harness {
    pub(super) fn new(platform: Option<HostPlatformKind>) -> Self {
        let world = Shared::default();
        lock(&world).platform = platform;
        Self {
            world,
            settings: tempfile::tempdir().unwrap(),
        }
    }

    pub(super) fn settings(&self) -> &Path {
        self.settings.path()
    }

    pub(super) fn allow(&self, hosts: &[&str]) {
        let body = json!({ "hosts": hosts }).to_string();
        std::fs::write(self.settings().join("agent-mcp.json"), body).unwrap();
    }

    pub(super) fn set_hosts(&self, hosts: Value) {
        lock(&self.world).hosts = hosts;
    }

    /// What the directory says `text` names.
    pub(super) fn name(&self, text: &str, said: Result<NamedDevice, Unnamed>) {
        lock(&self.world).names.push((text.into(), said));
    }

    /// A device the directory knows by `name`, whose row has that name and which joins as it.
    pub(super) fn know(&self, name: &str) {
        let row = json!({"name": name, "join_target": name});
        let device = NamedDevice {
            row,
            join: name.into(),
        };
        self.name(name, Ok(device));
    }

    /// The views the directory was asked to list.
    pub(super) fn list_views(&self) -> Vec<HostView> {
        lock(&self.world).list_views.clone()
    }

    /// How many times the directory was asked what a text names.
    pub(super) fn named_asks(&self) -> usize {
        lock(&self.world).named_asks
    }

    pub(super) fn set_apps(&self, apps: Value) {
        lock(&self.world).apps = apps;
    }

    /// The directory refuses every question about applications with `sentence`.
    pub(super) fn refuse_apps(&self, sentence: &str) {
        lock(&self.world).apps_refusal = Some(sentence.into());
    }

    /// What the directory was asked about applications: `host` for a list, `host/typed` for
    /// an application to open.
    pub(super) fn app_asks(&self) -> Vec<String> {
        lock(&self.world).app_asks.clone()
    }

    pub(super) fn set_clipboard(&self, text: &str) {
        lock(&self.world).clipboard = text.into();
    }

    pub(super) fn set_features(&self, features: &[&str]) {
        lock(&self.world).features = features.iter().map(|&f| f.to_owned()).collect();
    }

    pub(super) fn set_rtt(&self, rtt: Option<Duration>) {
        lock(&self.world).rtt = rtt;
    }

    /// Fails the `nth` call (from 1) whose event `matches`.
    pub(super) fn fail(&self, matches: Matcher, nth: usize) {
        self.fail_as(matches, nth, DriverErrorKind::Failed);
    }

    /// Fails the `nth` call (from 1) whose event `matches`, as `kind`.
    pub(super) fn fail_as(&self, matches: Matcher, nth: usize, kind: DriverErrorKind) {
        lock(&self.world).failure = Some((matches, nth, kind));
    }

    /// Turns agent control off after `calls` calls were let run, saying `sentence`.
    pub(super) fn turn_off_after(&self, calls: usize, sentence: &str) {
        lock(&self.world).turned_off = Some((calls, sentence.into()));
    }

    /// The action log can no longer be opened from the `call`th call (from 0) on, as when
    /// its disk fails while a session is held.
    pub(super) fn lose_log_at_call(&self, call: usize) {
        let log = self.settings().join("agent-mcp-log.jsonl");
        lock(&self.world).log_lost_at = Some((call, log));
    }

    /// The session shows `app`'s window.
    pub(super) fn show_app(&self, app: &str) {
        lock(&self.world).app = Some(app.into());
    }

    /// The host answers a native screenshot with `images`, after `elapsed_ms`.
    pub(super) fn script_stills(&self, images: Vec<Still>, elapsed_ms: u64) {
        lock(&self.world).stills = Some(Ok(Stills {
            images,
            elapsed: Duration::from_millis(elapsed_ms),
        }));
    }

    /// The driver refuses a native screenshot with `sentence`.
    pub(super) fn refuse_stills(&self, sentence: &str) {
        lock(&self.world).stills = Some(Err(DriverError::new(
            DriverErrorKind::Unavailable,
            sentence,
        )));
    }

    /// The driver cannot tell which lease is held.
    pub(super) fn lease_unknown(&self) {
        lock(&self.world).lease.is_unknown = true;
    }

    /// The host stops renewing the lease at `at_ms`; with `lapses` the lease runs out on
    /// the viewer a lease's lifetime later.
    pub(super) fn stop_renewing_at(&self, at_ms: u64, lapses: bool) {
        let mut world = lock(&self.world);
        world.lease.stops_at = Some(Duration::from_millis(at_ms));
        world.lease.lapses = lapses;
    }

    /// When the host first grants input.
    pub(super) fn first_grant(&self, first: FirstGrant) {
        lock(&self.world).lease.first = first;
    }

    /// Takes `taken` input packets, then refuses every later one as input that does not
    /// reach the host.
    pub(super) fn refuse_input_after(&self, taken: usize) {
        lock(&self.world).input_refused_after = Some(taken);
    }

    /// The host ends the lease at `at_ms` and begins another.
    pub(super) fn new_epoch_at(&self, at_ms: u64) {
        lock(&self.world).lease.new_epoch_at = Some(Duration::from_millis(at_ms));
    }

    pub(super) fn set_frame_cost(&self, cost: Duration) {
        lock(&self.world).frame_cost = cost;
    }

    pub(super) fn stop_picture(&self, message: &str) {
        lock(&self.world).picture_stopped = Some(message.into());
    }

    /// Shows `frame` from `at_ms` on.
    pub(super) fn show(&self, at_ms: u64, frame: Frame) {
        lock(&self.world)
            .frames
            .push((Duration::from_millis(at_ms), frame));
    }

    pub(super) fn now_ms(&self) -> u128 {
        lock(&self.world).now.as_millis()
    }

    pub(super) fn events(&self) -> Vec<Event> {
        let world = lock(&self.world);
        world.events.iter().map(|(_, e)| e.clone()).collect()
    }

    pub(super) fn timed_input_events(&self) -> Vec<(Duration, Event)> {
        let world = lock(&self.world);
        world
            .events
            .iter()
            .filter(|(_, e)| e.is_input())
            .cloned()
            .collect()
    }

    pub(super) fn input_events(&self) -> Vec<Event> {
        self.timed_input_events()
            .into_iter()
            .map(|(_, e)| e)
            .collect()
    }

    /// Runs one server over `lines` until they end and returns every line it wrote.
    pub(super) fn exchange(&self, lines: &[&str]) -> Vec<Value> {
        let input = Cursor::new(lines.join("\n").into_bytes());
        let mut output = Vec::new();
        let tools = crate::tools::Tools::new(
            Box::new(FakeDriver(self.world.clone())),
            Box::new(FakeHosts(self.world.clone())),
            self.settings().to_path_buf(),
            Box::new(FakeClock(self.world.clone())),
            permit(self.world.clone()),
        );
        crate::mcp::run(input, &mut output, tools).unwrap();
        String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// Calls each tool in turn in one server and returns each call's result.
    pub(super) fn call(&self, calls: &[(&str, Value)]) -> Vec<Value> {
        let lines: Vec<String> = calls
            .iter()
            .enumerate()
            .map(|(id, (name, arguments))| {
                json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
                    "params": {"name": name, "arguments": arguments}})
                .to_string()
            })
            .collect();
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        self.exchange(&lines)
            .into_iter()
            .map(|reply| {
                assert!(reply.get("error").is_none(), "{reply}");
                reply["result"].clone()
            })
            .collect()
    }

    pub(super) fn is_error(result: &Value) -> bool {
        result["isError"] == true
    }

    /// The result's first text item.
    pub(super) fn text(result: &Value) -> String {
        result["content"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["type"] == "text")
            .and_then(|item| item["text"].as_str())
            .unwrap()
            .to_owned()
    }

    /// The bytes of each image item of the result, as the agent receives them.
    pub(super) fn image_bytes(result: &Value) -> Vec<Vec<u8>> {
        result["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "image")
            .map(|item| {
                base64::engine::general_purpose::STANDARD
                    .decode(item["data"].as_str().unwrap())
                    .unwrap()
            })
            .collect()
    }

    /// The result's PNG image: its size and its RGB pixels.
    pub(super) fn png(result: &Value) -> (u32, u32, Vec<u8>) {
        let image = result["content"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["type"] == "image")
            .unwrap_or_else(|| panic!("no image in {result}"));
        assert_eq!(image["mimeType"], "image/png");
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(image["data"].as_str().unwrap())
            .unwrap();
        let mut reader = png::Decoder::new(Cursor::new(bytes)).read_info().unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut pixels).unwrap();
        assert_eq!(info.color_type, png::ColorType::Rgb);
        pixels.truncate(info.buffer_size());
        (info.width, info.height, pixels)
    }
}

/// A PNG of `width` by `height` whose RGB pixels `paint` gives, at the best compression and
/// with a text chunk, so that its bytes are not what this crate's own encoder would write.
pub(super) fn host_png(width: u32, height: u32, paint: impl Fn(u32, u32) -> [u8; 3]) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::High);
    encoder
        .add_text_chunk("Source".into(), "a host".into())
        .unwrap();
    let mut writer = encoder.write_header().unwrap();
    let mut pixels = Vec::with_capacity((width * height * 3) as usize);
    for y in 0..height {
        for x in 0..width {
            pixels.extend_from_slice(&paint(x, y));
        }
    }
    writer.write_image_data(&pixels).unwrap();
    writer.finish().unwrap();
    bytes
}

/// The still a host sends for a PNG made by [`host_png`].
pub(super) fn still(display: Option<u32>, width: u32, height: u32, png: Vec<u8>) -> Still {
    Still {
        display,
        width,
        height,
        png,
    }
}

/// Whether `png` holds a chunk named `name`.
pub(super) fn has_chunk(png: &[u8], name: &[u8; 4]) -> bool {
    let mut at = 8;
    while at + 8 <= png.len() {
        let length = u32::from_be_bytes(png[at..at + 4].try_into().unwrap()) as usize;
        if &png[at + 4..at + 8] == name {
            return true;
        }
        at += 12 + length;
    }
    false
}
