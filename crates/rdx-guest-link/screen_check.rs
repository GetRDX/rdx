//! Shares the X display named by `DISPLAY` with a guest: one pixel of the captured frame is
//! checked against an independent read of the same root, and the guest's pointer moves the
//! display's real pointer. The guest's buttons, movement and wheel are then checked against the
//! raw events that `xinput test-xi2 --root` reports from the XTEST pointer, an observer
//! independent of the host: a right press at a point, a known run of movement with it held that
//! goes past the screen's edge, a chord with the middle button, wheel steps, and a right-drag of
//! movement alone that lasts well past a second, the life of the input lease that movement does
//! not renew. Run it on a display kept for tests, with `xinput`, `xdotool` and `stdbuf`; without
//! `DISPLAY` it skips.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use ed25519_dalek::SigningKey;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use rdx_guest::{
    ButtonPointer, Buttons, Control, GuestAnswer, GuestLink, GuestRequest, Key, Media, Motion,
    PageSession, PageStep, Pointer, Wheel, OFFERS_KEYS, OFFERS_POINTER,
};
use rdx_guest_link::{
    desktop::{self, X11Desktop},
    sign, system_clock, GuestService, LinkClose, LinkEvent, LinkEventKind, MintRequest,
    ServiceConfig, SessionEnd, Splice,
};
use rdx_input::{KeyTransition, PhysicalKey};
use tokio::net::TcpStream;
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, CreateWindowAux, ImageFormat, WindowClass};
use x11rb::rust_connection::RustConnection;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

const XTEST_POINTER: &str = "Virtual core XTEST pointer";
const XTEST_KEYBOARD: &str = "Virtual core XTEST keyboard";
/// Relative movements with the right button held, past every edge of the screen on the way.
const MOVES: [(i16, i16); 12] = [
    (120, 0),
    (0, -45),
    (-300, 17),
    (2000, -300),
    (3000, 40),
    (-2500, -900),
    (9000, 0),
    (-9000, 250),
    (16000, -4000),
    (-15000, 4000),
    (321, -123),
    (-7, 7),
];
/// Wheel steps in pixels, and the X button each 40 pixels of it is: (horizontal, vertical,
/// button, presses).
const WHEEL_STEPS: [(i16, i16, u32, usize); 4] = [
    (0, 120, 5, 3),
    (0, -80, 4, 2),
    (-40, 0, 6, 1),
    (40, 0, 7, 1),
];
/// How long the movement-only drag lasts, against a lease that lapses after about a second
/// with no RDXI packet, and how often it moves.
const DRAG: Duration = Duration::from_millis(3200);
const DRAG_PACE: Duration = Duration::from_millis(10);
/// The longest the drag's movement may go without reaching the screen: well under the lease.
const DRAG_GAP: Duration = Duration::from_millis(250);
/// How long to wait for what the guest sent to reach the screen.
const ARRIVAL: Duration = Duration::from_secs(3);
/// X's button masks for buttons 1, 2 and 3 in a pointer's state.
const BUTTON_MASKS: u16 = 0x700;

fn main() -> ExitCode {
    if let Some(code) = desktop::dispatch_capture_worker() {
        return code;
    }
    if std::env::args().skip(1).any(|arg| arg == "--list") {
        if !std::env::args().skip(1).any(|arg| arg == "--ignored") {
            println!("screen: test");
        }
        return ExitCode::SUCCESS;
    }
    let Some(display) = std::env::var("DISPLAY")
        .ok()
        .filter(|value| !value.is_empty())
    else {
        println!("screen check skipped: DISPLAY is not set");
        return ExitCode::SUCCESS;
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    match runtime.block_on(run(display)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn plan(key: &SigningKey) -> Vec<u8> {
    let end = SystemTime::now() + Duration::from_secs(600);
    sign(end, &[7; 16], key).expect("sign")
}

async fn next_bin(read: &mut SplitStream<Socket>) -> Result<Vec<u8>, ()> {
    loop {
        match read.next().await {
            Some(Ok(Message::Binary(bytes))) => return Ok(bytes.to_vec()),
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            _ => return Err(()),
        }
    }
}

fn paint(display: &str) -> RustConnection {
    let (conn, screen_num) = RustConnection::connect(Some(display)).expect("display");
    let screen = &conn.setup().roots[screen_num];
    let window = conn.generate_id().expect("window");
    conn.create_window(
        0,
        window,
        screen.root,
        0,
        0,
        screen.width_in_pixels,
        screen.height_in_pixels,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new()
            .background_pixel(0x00ff_0000)
            .override_redirect(1u32),
    )
    .expect("create")
    .check()
    .expect("create");
    conn.map_window(window).expect("map").check().expect("map");
    conn.flush().expect("flush");
    let _ = conn
        .get_geometry(window)
        .expect("geometry")
        .reply()
        .expect("geometry");
    conn
}

fn probed(conn: &RustConnection, x: i16, y: i16) -> [u8; 4] {
    let root = conn.setup().roots[0].root;
    let image = conn
        .get_image(ImageFormat::Z_PIXMAP, root, x, y, 1, 1, u32::MAX)
        .expect("probe")
        .reply()
        .expect("probe");
    assert_eq!(image.data.len(), 4, "probe bytes {}", image.data.len());
    [image.data[2], image.data[1], image.data[0], 0xff]
}

async fn run(display: String) -> Result<(), String> {
    let _window = paint(&display);
    let splice = Splice::bind("127.0.0.1:0".parse().unwrap(), None)
        .await
        .map_err(|error| error.to_string())?;
    let key = SigningKey::from_bytes(&[0x11; 32]);
    let screen = tokio::task::spawn_blocking(X11Desktop::start)
        .await
        .map_err(|error| error.to_string())?
        .map_err(|_| "the display could not be captured".to_string())?;
    let config = ServiceConfig {
        plan_key: key.verifying_key(),
        clock: system_clock(),
        owner_session: std::sync::Arc::new(|| false),
        host_name: "screen check".into(),
    };
    let (service, events) =
        GuestService::start(config, Box::new(screen)).map_err(|error| error.to_string())?;
    let splice_url = format!("ws://{}", splice.local_addr());
    let plan = plan(&key);
    let minted = service
        .mint(&MintRequest {
            splice: &splice_url,
            page: "http://127.0.0.1:9",
            plan: &plan,
            seconds: 600,
            control: Control::Input,
            sound: false,
            mic: false,
            billing: None,
        })
        .map_err(|error| error.to_string())?;
    let (path, fragment) = minted
        .url
        .split_once('#')
        .ok_or("the link has no fragment")?;
    let id = path.rsplit('/').next().ok_or("the link has no id")?;
    let link = GuestLink::parse(id.as_bytes(), fragment.as_bytes())
        .map_err(|_| "the link could not be read".to_string())?;
    let guest_url = format!("{splice_url}/g/{id}?side=guest");
    let joined =
        tokio::time::timeout(Duration::from_secs(90), session(guest_url, link, &display)).await;
    let still_live = service.live();
    tokio::task::spawn_blocking(move || service.stop())
        .await
        .map_err(|error| error.to_string())?;
    let seen_events: Vec<LinkEvent> = events.try_iter().collect();
    if let Some(failed) = seen_events.iter().find(|event| {
        matches!(
            event.kind,
            LinkEventKind::SessionEnded(SessionEnd::ScreenFailed)
                | LinkEventKind::Closed(LinkClose::ScreenFailed)
        )
    }) {
        return Err(format!("guest link died with screen failure: {failed:?}"));
    }
    if still_live != 1 {
        return Err(format!(
            "expected 1 live guest link after bursts, got {still_live}"
        ));
    }
    match joined {
        Ok(result) => result,
        Err(_) => Err("the screen check did not finish in time".into()),
    }
}

/// The guest's side of the session, as a page holds it.
struct Guest {
    page: PageSession,
    write: SplitSink<Socket, Message>,
    read: SplitStream<Socket>,
}

impl Guest {
    async fn send(&mut self, media: Media) -> Result<(), String> {
        let sealed = self.page.seal(&media).map_err(|error| error.to_string())?;
        self.write
            .send(Message::Binary(sealed.into()))
            .await
            .map_err(|_| "the pipe closed under the guest's input".to_string())
    }

    async fn take(&mut self) -> Result<PageStep, String> {
        let bytes = next_bin(&mut self.read)
            .await
            .map_err(|_| "the pipe closed".to_string())?;
        self.page.take(&bytes).map_err(|error| error.to_string())
    }

    /// Reads what the host sends for `span`, as a page does while its guest acts.
    async fn pump(&mut self, span: Duration) -> Result<(), String> {
        let until = tokio::time::Instant::now() + span;
        loop {
            tokio::select! {
                step = self.take() => { step?; }
                _ = tokio::time::sleep_until(until) => return Ok(()),
            }
        }
    }

    /// Reads what the host sends until `seen` says so, for at most [`ARRIVAL`].
    async fn until(&mut self, what: &str, seen: impl Fn() -> bool) -> Result<(), String> {
        let deadline = Instant::now() + ARRIVAL;
        while !seen() {
            if Instant::now() >= deadline {
                return Err(format!("{what} did not reach the screen"));
            }
            self.pump(Duration::from_millis(20)).await?;
        }
        Ok(())
    }
}

async fn session(guest_url: String, link: GuestLink, display: &str) -> Result<(), String> {
    let (socket, _) = connect_async(guest_url)
        .await
        .map_err(|_| "the guest socket did not open".to_string())?;
    let (mut write, mut read) = socket.split();
    let fragment = link.fragment();
    let (mut page, hello) = PageSession::start(
        link.id().text().as_bytes(),
        fragment.as_bytes(),
        GuestRequest::new(true),
    )
    .map_err(|error| error.to_string())?;
    write
        .send(Message::Binary(hello.into()))
        .await
        .map_err(|_| "the hello was not sent".to_string())?;
    let reply = next_bin(&mut read)
        .await
        .map_err(|_| "message 2 did not arrive".to_string())?;
    let PageStep::Send(proof) = page.take(&reply).map_err(|error| error.to_string())? else {
        return Err("message 2 did not open".into());
    };
    write
        .send(Message::Binary(proof.into()))
        .await
        .map_err(|_| "the proof was not sent".to_string())?;
    let mut guest = Guest { page, write, read };
    let PageStep::Answer(GuestAnswer::Accepted { input: true }) = guest
        .take()
        .await
        .map_err(|_| "the answer did not arrive".to_string())?
    else {
        return Err("the screen was not granted".into());
    };
    let mut offer = None;
    let mut picture = None;
    for _ in 0..8000 {
        match guest.take().await.map_err(|_| "the frame stopped")? {
            PageStep::Pending
            | PageStep::Receiving(_)
            | PageStep::Media(Media::OfferExt(_) | Media::QualityState(_) | Media::PaceStats(_)) => {
            }
            PageStep::Media(Media::Offer(bits)) => offer = Some(bits),
            PageStep::Media(Media::Jpeg(frame)) => {
                picture = Some(frame);
                break;
            }
            other => return Err(format!("the frame was not a picture: {other:?}")),
        }
    }
    let picture = picture.ok_or("a captured frame did not arrive")?;
    let (conn, _) = RustConnection::connect(Some(display)).map_err(|_| "display".to_string())?;
    let expected = probed(&conn, 80, 90);
    if expected != [0xff, 0x00, 0x00, 0xff] {
        return Err(format!("the painted window was not red ({expected:02x?})"));
    }
    let mut decoder = jpeg_decoder::Decoder::new(picture.bytes.as_slice());
    let rgb = decoder
        .decode()
        .map_err(|_| "the frame was not a JPEG".to_string())?;
    let info = decoder.info().ok_or("the frame was not a JPEG")?;
    if (info.width, info.height) != (picture.width, picture.height) {
        return Err(format!(
            "the JPEG is {} by {}, its header {} by {}",
            info.width, info.height, picture.width, picture.height
        ));
    }
    // The picture is the display fitted to 1920 on its long edge, so the probe is scaled.
    let screen = &conn.setup().roots[0];
    let display_size = (screen.width_in_pixels, screen.height_in_pixels);
    let picture_size = (picture.width, picture.height);
    let at = |pixel: u16, picture_side: u16, display_side: u16| {
        u32::from(pixel) * u32::from(picture_side) / u32::from(display_side.max(1))
    };
    let (x, y) = (
        at(80, picture.width, display_size.0),
        at(90, picture.height, display_size.1),
    );
    let index = (y as usize * usize::from(picture.width) + x as usize) * 3;
    let seen = rgb
        .get(index..index + 3)
        .ok_or("the frame was smaller than the probe")?;
    // JPEG is lossy: the display's red is near red in the picture.
    if seen[0] < 220 || seen[1] > 40 || seen[2] > 40 {
        return Err(format!(
            "captured {seen:02x?} at {x},{y}, display {expected:02x?} at 80,90, {} by {}",
            picture.width, picture.height
        ));
    }
    let raw = RawEvents::start(display)?;
    let mut screen = Screen {
        guest,
        raw,
        conn,
        display: display_size,
        picture: picture_size,
    };
    screen.older_pointer(display).await?;
    if offer.is_none_or(|bits| bits & OFFERS_POINTER == 0) {
        return Err(format!("the host did not offer the pointer ({offer:?})"));
    }
    if offer.is_none_or(|bits| bits & OFFERS_KEYS == 0) {
        return Err(format!("the host did not offer keys ({offer:?})"));
    }
    screen.key_burst().await?;
    screen.click_burst().await?;
    screen.buttons_and_movement().await?;
    screen.chord().await?;
    screen.wheel().await?;
    screen.drag().await?;
    screen.all_let_go()
}

/// The session's guest, the observer of the XTEST pointer's raw events and a connection of
/// its own to the display.
struct Screen {
    guest: Guest,
    raw: RawEvents,
    conn: RustConnection,
    display: (u16, u16),
    picture: (u16, u16),
}

impl Screen {
    /// Where picture pixel `x`, `y` lands on the display.
    fn landing(&self, x: u16, y: u16) -> (u32, u32) {
        let land = |pixel: u16, picture_side: u16, display_side: u16| {
            let span = u32::from(picture_side.max(2) - 1);
            (u32::from(pixel) * u32::from(display_side.max(2) - 1) + span / 2) / span
        };
        (
            land(x, self.picture.0, self.display.0),
            land(y, self.picture.1, self.display.1),
        )
    }

    /// The display's pointer and the button masks it holds.
    fn pointer(&self) -> Result<(i16, i16, u16), String> {
        let root = self.conn.setup().roots[0].root;
        let reply = self
            .conn
            .query_pointer(root)
            .map_err(|_| "query pointer".to_string())?
            .reply()
            .map_err(|_| "query pointer".to_string())?;
        Ok((reply.root_x, reply.root_y, u16::from(reply.mask)))
    }

    /// Waits for the XTEST pointer to go quiet, and marks where what follows begins.
    async fn quiet(&mut self) -> Result<usize, String> {
        let deadline = Instant::now() + ARRIVAL;
        let mut mark = self.raw.mark();
        loop {
            self.guest.pump(Duration::from_millis(300)).await?;
            let now = self.raw.mark();
            if now == mark {
                return Ok(mark);
            }
            if Instant::now() >= deadline {
                return Err("the XTEST pointer did not go quiet".into());
            }
            mark = now;
        }
    }

    async fn motion(&mut self, dx: i16, dy: i16, buttons: Buttons) -> Result<(), String> {
        let motion = Motion::new(dx, dy, buttons).ok_or("a movement out of bounds")?;
        self.guest.send(Media::Motion(motion)).await
    }

    async fn presses_become(&mut self, mark: usize, want: &[u32]) -> Result<(), String> {
        let raw = &self.raw;
        let what = format!("presses {want:?}");
        self.guest
            .until(&what, || buttons(&raw.since(mark), Kind::Press) == want)
            .await
    }

    async fn releases_become(&mut self, mark: usize, want: &[u32]) -> Result<(), String> {
        let raw = &self.raw;
        let what = format!("releases {want:?}");
        self.guest
            .until(&what, || {
                let mut seen = buttons(&raw.since(mark), Kind::Release);
                seen.sort_unstable();
                seen == want
            })
            .await
    }

    /// Fails when the XTEST pointer moved since `mark`.
    fn unmoved(&self, mark: usize, what: &str) -> Result<(), String> {
        let moved = self.raw.since(mark);
        let moved: Vec<_> = moved
            .iter()
            .filter(|raw| raw.kind == Kind::Motion)
            .collect();
        if moved.is_empty() {
            return Ok(());
        }
        Err(format!("{what} moved the pointer: {moved:?}"))
    }

    /// Tag 2, which every guest sends and which reaches this desktop with the primary button
    /// as its one button: the pointer goes where the picture says, and the button goes down
    /// and comes up as button 1.
    async fn older_pointer(&mut self, display: &str) -> Result<(), String> {
        let mark = self.quiet().await?;
        let target = self.landing(30, 40);
        self.guest
            .send(Media::Pointer(Pointer {
                x: 30,
                y: 40,
                down: true,
            }))
            .await?;
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            self.guest.pump(Duration::from_millis(50)).await?;
            let text = mouse_location(display)?;
            let coordinate = |name: &str| {
                text.lines()
                    .find_map(|line| line.strip_prefix(name))
                    .and_then(|value| value.parse::<u32>().ok())
            };
            let near =
                |seen: Option<u32>, want: u32| seen.is_some_and(|seen| seen.abs_diff(want) <= 1);
            if near(coordinate("X="), target.0) && near(coordinate("Y="), target.1) {
                break;
            }
            if Instant::now() >= deadline {
                return Err(format!("pointer location was {text}"));
            }
        }
        self.presses_become(mark, &[1]).await?;
        self.guest
            .send(Media::Pointer(Pointer {
                x: 30,
                y: 40,
                down: false,
            }))
            .await?;
        self.releases_become(mark, &[1]).await?;
        println!("tag 2 at {target:?}: pressed [1], released [1]");
        Ok(())
    }

    async fn key_burst(&mut self) -> Result<(), String> {
        let mark = self.quiet().await?;
        let usages: [u16; 20] = [
            0x17, 0x0b, 0x08, 0x2c, 0x14, 0x18, 0x0c, 0x06, 0x0e, 0x2c, 0x05, 0x15, 0x12, 0x1a,
            0x11, 0x2c, 0x09, 0x12, 0x1b, 0x28,
        ];
        for (idx, usage) in usages.into_iter().enumerate() {
            let key = PhysicalKey::new(usage).ok_or("valid HID usage")?;
            self.guest
                .send(Media::Key(Key {
                    key,
                    transition: KeyTransition::Down,
                }))
                .await?;
            if idx == 0 {
                self.guest
                    .send(Media::Key(Key {
                        key,
                        transition: KeyTransition::Repeat,
                    }))
                    .await?;
            }
            self.guest
                .send(Media::Key(Key {
                    key,
                    transition: KeyTransition::Up,
                }))
                .await?;
        }
        let expected = usages.len();
        let raw = &self.raw;
        self.guest
            .until("the key burst", || {
                let seen = raw.since(mark);
                let pressed = seen.iter().filter(|e| e.kind == Kind::KeyPress).count();
                let released = seen.iter().filter(|e| e.kind == Kind::KeyRelease).count();
                pressed >= expected && released >= expected
            })
            .await?;
        let seen = self.raw.since(mark);
        let pressed = seen.iter().filter(|e| e.kind == Kind::KeyPress).count();
        let released = seen.iter().filter(|e| e.kind == Kind::KeyRelease).count();
        if pressed != released {
            return Err(format!(
                "key burst left mismatched counts: pressed={pressed} released={released}"
            ));
        }
        let keymap = self
            .conn
            .query_keymap()
            .map_err(|_| "query keymap".to_string())?
            .reply()
            .map_err(|_| "query keymap".to_string())?;
        if keymap.keys.iter().any(|byte| *byte != 0) {
            return Err(format!(
                "key burst left keys held in keymap: {:?}",
                keymap.keys
            ));
        }
        println!("key burst x{expected}: pressed={pressed}, released={released}");
        Ok(())
    }

    async fn click_burst(&mut self) -> Result<(), String> {
        let mark = self.quiet().await?;
        let clicks = 20usize;
        for i in 0..clicks {
            let x = 80 + u16::try_from(i * 4).unwrap_or(0);
            let y = 80 + u16::try_from(i * 2).unwrap_or(0);
            self.guest
                .send(Media::ButtonPointer(ButtonPointer {
                    x,
                    y,
                    buttons: Buttons::PRIMARY,
                }))
                .await?;
            self.guest
                .send(Media::ButtonPointer(ButtonPointer {
                    x,
                    y,
                    buttons: Buttons::NONE,
                }))
                .await?;
        }
        let want = vec![1u32; clicks];
        self.presses_become(mark, &want).await?;
        self.releases_become(mark, &want).await?;
        println!("click burst x{clicks}: pressed={clicks}, released={clicks}");
        Ok(())
    }

    /// Tag 17 with the right button at a point, then movement with it held, then its release
    /// in place.
    async fn buttons_and_movement(&mut self) -> Result<(), String> {
        let mark = self.quiet().await?;
        let target = self.landing(60, 50);
        let pointer = ButtonPointer {
            x: 60,
            y: 50,
            buttons: Buttons::SECONDARY,
        };
        self.guest.send(Media::ButtonPointer(pointer)).await?;
        self.presses_become(mark, &[3]).await?;
        let (x, y, _) = self.pointer()?;
        let seen = (u32::try_from(x).unwrap_or(0), u32::try_from(y).unwrap_or(0));
        if seen.0.abs_diff(target.0) > 1 || seen.1.abs_diff(target.1) > 1 {
            return Err(format!(
                "tag 17 put the pointer at {seen:?}, not {target:?}"
            ));
        }
        println!("tag 17 at {target:?}: pointer at {seen:?}, pressed [3]");

        let mark = self.quiet().await?;
        let mut sent = (0i64, 0i64);
        for (dx, dy) in MOVES {
            self.motion(dx, dy, Buttons::SECONDARY).await?;
            sent = (sent.0 + i64::from(dx), sent.1 + i64::from(dy));
            self.guest.pump(DRAG_PACE).await?;
        }
        let raw = &self.raw;
        self.guest
            .until("the movement's sum", || sums(&raw.since(mark)) == sent)
            .await?;
        let mark_after = self.quiet().await?;
        let during = self.raw.since(mark);
        if during.iter().any(|raw| raw.kind != Kind::Motion) {
            return Err(format!("a button changed during the movement: {during:?}"));
        }
        let (x, y, held) = self.pointer()?;
        let on_screen = (0..i32::from(self.display.0)).contains(&i32::from(x))
            && (0..i32::from(self.display.1)).contains(&i32::from(y));
        if !on_screen || held & 0x400 == 0 {
            return Err(format!(
                "after the movement the pointer was {x},{y}, mask {held:#x}"
            ));
        }
        println!(
            "tag 18 x{} with [3] held: sent {sent:?}, raw {:?} in {} events, pointer {x},{y}",
            MOVES.len(),
            sums(&during),
            during.len()
        );

        self.motion(0, 0, Buttons::NONE).await?;
        self.releases_become(mark_after, &[3]).await?;
        self.quiet().await?;
        self.unmoved(mark_after, "the release")?;
        println!("tag 18 (0, 0, []): released [3], no motion");
        Ok(())
    }

    /// The right button, then the middle with it, then both up, all in place.
    async fn chord(&mut self) -> Result<(), String> {
        let mark = self.quiet().await?;
        let both = Buttons::new(Buttons::SECONDARY.bits() | Buttons::MIDDLE.bits())
            .ok_or("the chord's buttons")?;
        self.motion(0, 0, Buttons::SECONDARY).await?;
        self.presses_become(mark, &[3]).await?;
        self.motion(0, 0, both).await?;
        self.presses_become(mark, &[3, 2]).await?;
        self.motion(0, 0, Buttons::NONE).await?;
        self.releases_become(mark, &[2, 3]).await?;
        self.quiet().await?;
        self.unmoved(mark, "the chord")?;
        println!("chord: pressed [3, 2], released [2, 3], no motion");
        Ok(())
    }

    async fn wheel(&mut self) -> Result<(), String> {
        for (horizontal, vertical, button, presses) in WHEEL_STEPS {
            let mark = self.quiet().await?;
            let wheel = Wheel::new(horizontal, vertical).ok_or("a wheel out of bounds")?;
            self.guest.send(Media::Wheel(wheel)).await?;
            let want = vec![button; presses];
            self.presses_become(mark, &want).await?;
            self.releases_become(mark, &want).await?;
            self.quiet().await?;
            self.unmoved(mark, "the wheel")?;
            println!("tag 19 ({horizontal}, {vertical}): buttons {want:?} down and up, no motion");
        }
        Ok(())
    }

    /// A right-drag of movement alone, as a game's locked pointer sends: no RDXI packet goes
    /// while it lasts, so only the session's heartbeats keep the lease. Its movement must keep
    /// reaching the screen, and its release and a later pointer must too.
    async fn drag(&mut self) -> Result<(), String> {
        let mark = self.quiet().await?;
        self.motion(0, 0, Buttons::SECONDARY).await?;
        self.presses_become(mark, &[3]).await?;
        let mark = self.quiet().await?;
        let started = Instant::now();
        let mut sent = (0i64, 0i64);
        let mut moves = 0u32;
        while started.elapsed() < DRAG {
            let (dx, dy) = if moves.is_multiple_of(2) {
                (6, 2)
            } else {
                (-4, -1)
            };
            let step = match self.motion(dx, dy, Buttons::SECONDARY).await {
                Ok(()) => self.guest.pump(DRAG_PACE).await,
                Err(error) => Err(error),
            };
            if let Err(error) = step {
                return Err(self.drag_report(mark, started, moves, &error));
            }
            sent = (sent.0 + i64::from(dx), sent.1 + i64::from(dy));
            moves += 1;
        }
        let ended = Instant::now();
        let raw = &self.raw;
        let summed = self
            .guest
            .until("the drag's sum", || sums(&raw.since(mark)) == sent)
            .await;
        if let Err(error) = summed {
            return Err(self.drag_report(mark, started, moves, &error));
        }
        let gap = longest_gap(&self.raw.since(mark), started, ended);
        if gap > DRAG_GAP {
            let error = format!("movement stopped for {gap:?}");
            return Err(self.drag_report(mark, started, moves, &error));
        }
        let release = self.raw.mark();
        self.motion(0, 0, Buttons::NONE).await?;
        self.releases_become(release, &[3]).await?;
        println!(
            "drag: {moves} movements over {:?} with [3] held, sent {sent:?}, raw {:?}, longest \
             gap {gap:?}, released [3]",
            ended - started,
            sums(&self.raw.since(mark))
        );
        let mark = self.quiet().await?;
        let target = self.landing(20, 20);
        let pointer = ButtonPointer {
            x: 20,
            y: 20,
            buttons: Buttons::NONE,
        };
        self.guest.send(Media::ButtonPointer(pointer)).await?;
        let conn = &self.conn;
        let root = conn.setup().roots[0].root;
        self.guest
            .until("a pointer after the drag", || {
                conn.query_pointer(root)
                    .ok()
                    .and_then(|cookie| cookie.reply().ok())
                    .is_some_and(|reply| {
                        u32::try_from(reply.root_x).is_ok_and(|x| x.abs_diff(target.0) <= 1)
                            && u32::try_from(reply.root_y).is_ok_and(|y| y.abs_diff(target.1) <= 1)
                    })
            })
            .await?;
        let after = self.raw.since(mark);
        if after.iter().any(|raw| raw.kind != Kind::Motion) {
            return Err(format!(
                "a button changed at the pointer after the drag: {after:?}"
            ));
        }
        println!("tag 17 after the drag at {target:?}: the pointer went there");
        Ok(())
    }

    fn drag_report(&self, mark: usize, started: Instant, moves: u32, error: &str) -> String {
        let seen = self.raw.since(mark);
        let last = seen
            .iter()
            .filter(|raw| raw.kind == Kind::Motion)
            .map(|raw| raw.at.saturating_duration_since(started))
            .max();
        format!(
            "the drag failed {:?} in, after {moves} movements: {error}; raw {:?} in {} events, \
             the last {last:?} in",
            started.elapsed(),
            sums(&seen),
            seen.len()
        )
    }

    /// Every button the XTEST pointer pressed came up, and the display holds none.
    fn all_let_go(&self) -> Result<(), String> {
        let seen = self.raw.since(0);
        for button in 1..=7 {
            let pressed = seen
                .iter()
                .filter(|raw| raw.kind == Kind::Press && raw.detail == button)
                .count();
            let released = seen
                .iter()
                .filter(|raw| raw.kind == Kind::Release && raw.detail == button)
                .count();
            if pressed != released {
                return Err(format!(
                    "button {button} went down {pressed} times and up {released}"
                ));
            }
        }
        let (_, _, held) = self.pointer()?;
        if held & BUTTON_MASKS != 0 {
            return Err(format!("the display still holds buttons {held:#x}"));
        }
        println!("every button came up; the display holds none");
        Ok(())
    }
}

fn mouse_location(display: &str) -> Result<String, String> {
    let location = Command::new("xdotool")
        .args(["getmouselocation", "--shell"])
        .env("DISPLAY", display)
        .output()
        .map_err(|_| "xdotool".to_string())?;
    Ok(String::from_utf8(location.stdout).unwrap_or_default())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Press,
    Release,
    Motion,
    KeyPress,
    KeyRelease,
}

/// One raw event of the XTEST pointer, as `xinput test-xi2 --root` reports it.
#[derive(Clone, Copy, Debug)]
struct Raw {
    kind: Kind,
    source: u32,
    detail: u32,
    dx: f64,
    dy: f64,
    at: Instant,
}

fn buttons(events: &[Raw], kind: Kind) -> Vec<u32> {
    events
        .iter()
        .filter(|raw| raw.kind == kind)
        .map(|raw| raw.detail)
        .collect()
}

/// The raw movement's sums, in whole counts.
fn sums(events: &[Raw]) -> (i64, i64) {
    let (dx, dy) = events
        .iter()
        .filter(|raw| raw.kind == Kind::Motion)
        .fold((0.0, 0.0), |(x, y), raw| (x + raw.dx, y + raw.dy));
    (dx.round() as i64, dy.round() as i64)
}

/// The longest time between `from` and `to` in which no raw motion arrived.
fn longest_gap(events: &[Raw], from: Instant, to: Instant) -> Duration {
    let mut times: Vec<Instant> = events
        .iter()
        .filter(|raw| raw.kind == Kind::Motion)
        .map(|raw| raw.at)
        .filter(|at| (from..=to).contains(at))
        .collect();
    times.insert(0, from);
    times.push(to);
    times
        .windows(2)
        .map(|pair| pair[1].saturating_duration_since(pair[0]))
        .max()
        .unwrap_or_default()
}

/// `xinput test-xi2 --root`, kept running for the check, with the raw press, release and
/// motion events of the XTEST pointer in the order they arrived.
struct RawEvents {
    child: Child,
    events: Arc<Mutex<Vec<Raw>>>,
}

impl RawEvents {
    fn start(display: &str) -> Result<Self, String> {
        let listed = Command::new("xinput")
            .args(["list", "--id-only", XTEST_POINTER])
            .env("DISPLAY", display)
            .output()
            .map_err(|_| "xinput did not run".to_string())?;
        let xtest_pointer: u32 = String::from_utf8_lossy(&listed.stdout)
            .trim()
            .parse()
            .map_err(|_| "the XTEST pointer was not listed".to_string())?;
        let listed_kbd = Command::new("xinput")
            .args(["list", "--id-only", XTEST_KEYBOARD])
            .env("DISPLAY", display)
            .output()
            .map_err(|_| "xinput did not run".to_string())?;
        let xtest_keyboard: u32 = String::from_utf8_lossy(&listed_kbd.stdout)
            .trim()
            .parse()
            .map_err(|_| "the XTEST keyboard was not listed".to_string())?;
        let mut child = Command::new("stdbuf")
            .args(["-oL", "xinput", "test-xi2", "--root"])
            .env("DISPLAY", display)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| "xinput test-xi2 did not start".to_string())?;
        let stdout = child.stdout.take().ok_or("xinput's output")?;
        let events = Arc::new(Mutex::new(Vec::new()));
        let (listed, devices) = mpsc::channel();
        let kept = Arc::clone(&events);
        std::thread::spawn(move || {
            read_raw(
                BufReader::new(stdout),
                xtest_pointer,
                xtest_keyboard,
                &kept,
                &listed,
            )
        });
        let raw = Self { child, events };
        devices
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "xinput test-xi2 did not list its devices".to_string())?;
        Ok(raw)
    }

    fn mark(&self) -> usize {
        self.events.lock().unwrap().len()
    }

    fn since(&self, mark: usize) -> Vec<Raw> {
        self.events.lock().unwrap()[mark..].to_vec()
    }
}

impl Drop for RawEvents {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn read_raw(
    lines: impl BufRead,
    xtest_pointer: u32,
    xtest_keyboard: u32,
    events: &Mutex<Vec<Raw>>,
    listed: &mpsc::Sender<()>,
) {
    let keep = |raw: Option<Raw>| {
        if let Some(raw) = raw.filter(|raw| match raw.kind {
            Kind::Press | Kind::Release | Kind::Motion => raw.source == xtest_pointer,
            Kind::KeyPress | Kind::KeyRelease => raw.source == xtest_keyboard,
        }) {
            events.lock().unwrap().push(raw);
        }
    };
    let mut current: Option<Raw> = None;
    let mut in_valuators = false;
    for line in lines.lines() {
        let Ok(line) = line else { break };
        if line.contains("Virtual core pointer") {
            let _ = listed.send(());
        }
        let text = line.trim();
        if let Some(rest) = text.strip_prefix("EVENT type ") {
            keep(current.take());
            in_valuators = false;
            let kind = match rest.split_whitespace().next() {
                Some("13") => Some(Kind::KeyPress),
                Some("14") => Some(Kind::KeyRelease),
                Some("15") => Some(Kind::Press),
                Some("16") => Some(Kind::Release),
                Some("17") => Some(Kind::Motion),
                _ => None,
            };
            current = kind.map(|kind| Raw {
                kind,
                source: 0,
                detail: 0,
                dx: 0.0,
                dy: 0.0,
                at: Instant::now(),
            });
            continue;
        }
        let Some(raw) = current.as_mut() else {
            continue;
        };
        if text.is_empty() {
            keep(current.take());
            in_valuators = false;
        } else if let Some(rest) = text.strip_prefix("device:") {
            // "device: 2 (4)": the second is the device the event came from.
            raw.source = rest
                .split_once('(')
                .and_then(|(_, source)| source.trim_end_matches(')').trim().parse().ok())
                .unwrap_or(0);
        } else if let Some(rest) = text.strip_prefix("detail:") {
            raw.detail = rest.trim().parse().unwrap_or(0);
        } else if text.starts_with("valuators:") {
            in_valuators = true;
        } else if in_valuators {
            // "0: 5.00 (5.00)": the axis, the value and, in brackets, the raw value.
            let Some((axis, values)) = text.split_once(':') else {
                continue;
            };
            let unaccelerated = values
                .split_once('(')
                .and_then(|(_, value)| value.trim_end_matches(')').trim().parse::<f64>().ok());
            match (axis.trim(), unaccelerated) {
                ("0", Some(value)) => raw.dx = value,
                ("1", Some(value)) => raw.dy = value,
                _ => {}
            }
        }
    }
    keep(current.take());
}
