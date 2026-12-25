//! One connection to a wlroots compositor: its globals, one output's screen through
//! `wlr-screencopy` into shared memory, and a virtual pointer and keyboard on its seat. Every
//! call is made from the thread that owns the client and waits no longer than it is told.

use crate::dmabuf::{
    select_capture_path, split_modifier, CapturePath, DmabufExport, DmabufOffer, GbmBo, GbmDevice,
};
use crate::keys;
use crate::pixels::{to_bgra, ShmFormat};
use crate::{DamageRect, WaylandError};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::Arc;
use std::time::{Duration, Instant};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{
    wl_buffer::WlBuffer,
    wl_keyboard::{self, WlKeyboard},
    wl_output::{self, WlOutput},
    wl_pointer,
    wl_registry::WlRegistry,
    wl_seat::{self, WlSeat},
    wl_shm::{self, WlShm},
    wl_shm_pool::WlShmPool,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1::{self, ZwpLinuxBufferParamsV1},
    zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};

/// How long the first exchange with the compositor may take.
const CONNECT_LIMIT: Duration = Duration::from_secs(2);

/// The keymap the virtual keyboard is given when the seat has no keyboard of its own to copy
/// (a headless desktop): the US layout, compiled by the compositor from its XKB data.
const FALLBACK_KEYMAP: &str = "xkb_keymap {\n\
    xkb_keycodes { include \"evdev+aliases(qwerty)\" };\n\
    xkb_types { include \"complete\" };\n\
    xkb_compat { include \"complete\" };\n\
    xkb_symbols { include \"pc+us+inet(evdev)\" };\n\
};\n";

/// One captured picture: packed opaque BGRA (empty when zero-copy DMA-BUF mode is active and
/// `dmabuf` carries the buffer), an exported PRIME DMA-BUF handle when captured via
/// `zwp_linux_dmabuf_v1`, and compositor damage metadata.
#[derive(Debug)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
    pub dmabuf: Option<DmabufExport>,
    /// Damaged regions reported by the compositor (empty when unknown or full-frame copy).
    pub damage: Vec<DamageRect>,
    /// True when the compositor delivered a changed picture (via `copy_with_damage` or a full copy).
    pub damaged: bool,
}

/// An output as the compositor describes it.
#[derive(Clone, Debug, Default)]
pub struct OutputInfo {
    pub name: Option<String>,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    /// Refresh rate in millihertz (mHz), or <= 0 when the compositor reports none.
    pub refresh_mhz: i32,
}

impl OutputInfo {
    /// Output refresh rate in whole Hz, clamped to `30..=120`, falling back to `60` Hz when
    /// the compositor reports no positive refresh rate.
    pub fn refresh_hz(&self) -> u32 {
        refresh_hz_from_mhz(self.refresh_mhz)
    }
}

pub(crate) fn refresh_hz_from_mhz(refresh_mhz: i32) -> u32 {
    if refresh_mhz <= 0 {
        return 60;
    }
    ((refresh_mhz as u32).saturating_add(500) / 1000).clamp(30, 120)
}

/// What a probe found, for `examples/wayland-probe.rs` and the host's own line.
#[derive(Debug)]
pub struct ProbeReport {
    pub globals: Vec<(String, u32)>,
    pub outputs: Vec<OutputInfo>,
    pub has_screencopy: bool,
    pub has_virtual_pointer: bool,
    pub has_virtual_keyboard: bool,
    pub seat_keymap: bool,
}

struct Output {
    proxy: WlOutput,
    info: OutputInfo,
    has_geometry: bool,
}

/// RAII guard for a `MAP_SHARED` mapping so early `?` returns never leak virtual memory.
struct MmapGuard {
    ptr: *mut libc::c_void,
    len: usize,
}

impl MmapGuard {
    fn new(fd: &OwnedFd, len: usize) -> Result<Self, WaylandError> {
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(WaylandError::Allocation);
        }
        Ok(Self { ptr, len })
    }

    fn as_slice(&self) -> &[u8] {
        // SAFETY: `ptr` was returned by a successful `mmap` of `len` bytes and stays mapped for `&self`.
        unsafe { std::slice::from_raw_parts(self.ptr as *const u8, self.len) }
    }
}

impl Drop for MmapGuard {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr, self.len);
        }
    }
}

/// RAII guard for a `wl_shm_pool` during `Client::buffer` construction.
struct ShmPoolGuard(Option<WlShmPool>);

impl Drop for ShmPoolGuard {
    fn drop(&mut self) {
        if let Some(pool) = self.0.take() {
            pool.destroy();
        }
    }
}

/// RAII guard for `zwp_linux_buffer_params_v1` so a failed roundtrip never leaks the proxy.
struct DmabufParamsGuard(ZwpLinuxBufferParamsV1);

impl Drop for DmabufParamsGuard {
    fn drop(&mut self) {
        self.0.destroy();
    }
}

/// RAII guard for `zwlr_virtual_pointer_v1` during `Client::open_input`.
struct VirtualPointerGuard(Option<ZwlrVirtualPointerV1>);

impl Drop for VirtualPointerGuard {
    fn drop(&mut self) {
        if let Some(pointer) = self.0.take() {
            pointer.destroy();
        }
    }
}

/// RAII guard for `zwp_virtual_keyboard_v1` during `Client::open_input`.
struct VirtualKeyboardGuard(Option<ZwpVirtualKeyboardV1>);

impl Drop for VirtualKeyboardGuard {
    fn drop(&mut self) {
        if let Some(keyboard) = self.0.take() {
            keyboard.destroy();
        }
    }
}

/// The shared memory a copy lands in, kept while the picture's size and format stay.
struct Shm {
    pool: WlShmPool,
    buffer: WlBuffer,
    map: MmapGuard,
    format: u32,
    width: u32,
    height: u32,
    stride: u32,
    /// True after at least one complete frame has landed in this buffer, enabling
    /// `copy_with_damage` on subsequent frames.
    has_copied: bool,
}

impl Drop for Shm {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
        // `self.map` (`MmapGuard`) calls `munmap` immediately after.
    }
}

/// A GBM-backed DMA-BUF `wl_buffer` kept across frames while size and FourCC format stay the same.
struct DmabufSurface {
    bo: GbmBo,
    buffer: WlBuffer,
    has_copied: bool,
    /// Shared lease token: while `Arc::strong_count > 1`, an exported frame is still in flight
    /// downstream so the next capture uses the alternate slot rather than overwriting this BO.
    in_use: Arc<()>,
}

impl Drop for DmabufSurface {
    fn drop(&mut self) {
        self.buffer.destroy();
    }
}

/// Cap on recorded damage rects per frame; overflow collapses to a full-frame damage flag.
const MAX_DAMAGE_RECTS: usize = 64;

/// A capture in flight.
#[derive(Default)]
struct Pending {
    frame: Option<ZwlrScreencopyFrameV1>,
    /// (format, width, height, stride) of each shared-memory buffer offered.
    offers: Vec<(u32, u32, u32, u32)>,
    /// `linux_dmabuf` offers announced by `zwlr_screencopy_frame_v1` v3+.
    dmabuf_offers: Vec<DmabufOffer>,
    offers_done: bool,
    copying: bool,
    using_dmabuf: bool,
    used_damage: bool,
    y_invert: bool,
    damage: Vec<DamageRect>,
    damage_overflowed: bool,
    has_damage_event: bool,
    ready: bool,
    failed: bool,
}

#[derive(Default)]
struct State {
    shm: Option<WlShm>,
    dmabuf: Option<ZwpLinuxDmabufV1>,
    screencopy: Option<ZwlrScreencopyManagerV1>,
    pointer_manager: Option<ZwlrVirtualPointerManagerV1>,
    keyboard_manager: Option<ZwpVirtualKeyboardManagerV1>,
    seat: Option<WlSeat>,
    seat_keyboard: Option<WlKeyboard>,
    keymap: Option<(OwnedFd, u32)>,
    outputs: Vec<Output>,
    pending: Pending,
    dmabuf_created: Option<Result<WlBuffer, ()>>,
}

pub struct Client {
    connection: Connection,
    queue: EventQueue<State>,
    handle: QueueHandle<State>,
    state: State,
    globals: Vec<(String, u32)>,
    output: usize,
    shm: Option<Shm>,
    gbm: Option<GbmDevice>,
    /// Three-slot DMA-BUF ring so the compositor never overwrites a BO while the host feed or
    /// VA-API VPP/encoder is still importing or reading it.
    dmabuf_ring: [Option<DmabufSurface>; 3],
    dmabuf_slot: usize,
    dmabuf_disabled: bool,
    /// When true, DMA-BUF captures skip synchronous GPU->CPU `read_bgra` and hand the live
    /// `DmabufExport` directly to the encoder (which can still fall back via `DmabufExport::read_bgra`).
    prefer_dmabuf: bool,
    force_full_copy: bool,
    last_with_cursor: Option<bool>,
    pointer: Option<ZwlrVirtualPointerV1>,
    keyboard: Option<ZwpVirtualKeyboardV1>,
    started: Instant,
    wheel_remainder: [i32; 2],
    /// The modifiers the virtual keyboard holds, which it tells the compositor itself.
    modifiers: crate::keys::Modifiers,
}

fn protocol<E>(_: E) -> WaylandError {
    WaylandError::Protocol
}

impl Client {
    /// Connects to this account's compositor and reads its globals, outputs and seat.
    pub fn connect() -> Result<Self, WaylandError> {
        let stream = crate::socket::connect().map_err(|_| WaylandError::NoCompositor)?;
        let connection = Connection::from_socket(stream).map_err(|_| WaylandError::NoCompositor)?;
        let (globals, queue) =
            registry_queue_init::<State>(&connection).map_err(|_| WaylandError::NoCompositor)?;
        let handle = queue.handle();
        let listed: Vec<(String, u32)> = globals.contents().with_list(|list| {
            list.iter()
                .map(|global| (global.interface.clone(), global.version))
                .collect()
        });
        let mut state = State {
            shm: globals.bind::<WlShm, _, _>(&handle, 1..=1, ()).ok(),
            dmabuf: globals
                .bind::<ZwpLinuxDmabufV1, _, _>(&handle, 2..=4, ())
                .ok(),
            screencopy: globals
                .bind::<ZwlrScreencopyManagerV1, _, _>(&handle, 1..=3, ())
                .ok(),
            pointer_manager: globals
                .bind::<ZwlrVirtualPointerManagerV1, _, _>(&handle, 1..=2, ())
                .ok(),
            keyboard_manager: globals
                .bind::<ZwpVirtualKeyboardManagerV1, _, _>(&handle, 1..=1, ())
                .ok(),
            seat: globals.bind::<WlSeat, _, _>(&handle, 1..=7, ()).ok(),
            ..State::default()
        };
        let gbm = if state.dmabuf.is_some() {
            GbmDevice::open()
        } else {
            None
        };
        globals.contents().with_list(|list| {
            for global in list.iter().filter(|global| global.interface == "wl_output") {
                let proxy = globals.registry().bind::<WlOutput, _, _>(
                    global.name,
                    global.version.min(4),
                    &handle,
                    (),
                );
                state.outputs.push(Output {
                    proxy,
                    info: OutputInfo::default(),
                    has_geometry: false,
                });
            }
        });
        let mut client = Self {
            connection,
            queue,
            handle,
            state,
            globals: listed,
            output: 0,
            shm: None,
            gbm,
            dmabuf_ring: [None, None, None],
            dmabuf_slot: 0,
            dmabuf_disabled: false,
            prefer_dmabuf: false,
            force_full_copy: true,
            last_with_cursor: None,
            pointer: None,
            keyboard: None,
            started: Instant::now(),
            wheel_remainder: [0; 2],
            modifiers: crate::keys::Modifiers::default(),
        };
        // Two round trips: the outputs' and seat's first events, then the keyboard's keymap.
        for _ in 0..2 {
            client.roundtrip(CONNECT_LIMIT)?;
        }
        Ok(client)
    }

    /// What the compositor offers, without changing anything.
    pub fn probe(&self) -> ProbeReport {
        ProbeReport {
            globals: self.globals.clone(),
            outputs: self.outputs(),
            has_screencopy: self.state.screencopy.is_some() && self.state.shm.is_some(),
            has_virtual_pointer: self.state.pointer_manager.is_some(),
            has_virtual_keyboard: self.state.keyboard_manager.is_some(),
            seat_keymap: self.state.keymap.is_some(),
        }
    }

    pub fn outputs(&self) -> Vec<OutputInfo> {
        self.state
            .outputs
            .iter()
            .map(|output| output.info.clone())
            .collect()
    }

    /// Chooses the output to capture: the only one, else the active output at the layout's origin
    /// `(0, 0)` (a desktop's main display under wlroots' default placement), else the active
    /// output with the lowest `(x, y)` coordinates. Returns `WaylandError::NoOutput` only when no
    /// output exists.
    pub fn choose_output(&mut self) -> Result<OutputInfo, WaylandError> {
        let layouts: Vec<crate::OutputLayout> = self
            .state
            .outputs
            .iter()
            .map(|output| crate::OutputLayout {
                x: output.info.x,
                y: output.info.y,
                width: output.info.width,
                height: output.info.height,
                has_geometry: output.has_geometry,
            })
            .collect();
        let output = crate::select_output_index(&layouts).ok_or(WaylandError::NoOutput)?;
        self.output = output;
        Ok(self.state.outputs[output].info.clone())
    }

    /// The chosen output's refresh rate in whole Hz (clamped to `30..=120`, fallback `60`).
    pub fn output_refresh_hz(&self) -> u32 {
        self.state
            .outputs
            .get(self.output)
            .map_or(60, |output| output.info.refresh_hz())
    }

    /// One exchange with the compositor, waited for no longer than `limit`.
    fn roundtrip(&mut self, limit: Duration) -> Result<(), WaylandError> {
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let callback_done = std::sync::Arc::clone(&done);
        let _callback = self
            .connection
            .display()
            .sync(&self.handle, SyncDone(callback_done));
        let deadline = Instant::now() + limit;
        while !done.load(std::sync::atomic::Ordering::Acquire) {
            let left = deadline
                .checked_duration_since(Instant::now())
                .ok_or(WaylandError::Timeout)?;
            self.dispatch(left)?;
        }
        Ok(())
    }

    /// Sends what waits, then reads and handles the compositor's events, waiting for them up
    /// to `limit`.
    pub fn dispatch(&mut self, limit: Duration) -> Result<(), WaylandError> {
        self.dispatch_with_wake(limit, None)
    }

    /// Like [`Self::dispatch`], also waking immediately when `wake_fd` becomes readable.
    pub fn dispatch_with_wake(
        &mut self,
        limit: Duration,
        wake_fd: Option<RawFd>,
    ) -> Result<(), WaylandError> {
        self.queue
            .dispatch_pending(&mut self.state)
            .map_err(protocol)?;
        self.connection.flush().map_err(protocol)?;
        if let Some(guard) = self.queue.prepare_read() {
            let mut fds = [
                libc::pollfd {
                    fd: guard.connection_fd().as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake_fd.unwrap_or(-1),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let nfds: libc::nfds_t = if wake_fd.is_some() { 2 } else { 1 };
            let millis = if limit.is_zero() {
                0
            } else {
                limit.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32
            };
            let ready = unsafe { libc::poll(fds.as_mut_ptr(), nfds, millis) };
            if ready > 0 && fds[0].revents != 0 {
                guard.read().map_err(protocol)?;
            }
        }
        self.queue
            .dispatch_pending(&mut self.state)
            .map_err(protocol)?;
        Ok(())
    }

    /// Asks for the chosen output's next picture, with the pointer drawn in or not. Nothing
    /// is asked while one is in flight.
    pub fn request_frame(&mut self, with_cursor: bool) -> Result<(), WaylandError> {
        if self.state.pending.frame.is_some() {
            return Ok(());
        }
        if self.last_with_cursor != Some(with_cursor) {
            self.force_full_copy = true;
            self.last_with_cursor = Some(with_cursor);
        }
        let manager = self
            .state
            .screencopy
            .as_ref()
            .ok_or(WaylandError::NoScreencopy)?;
        let output = &self
            .state
            .outputs
            .get(self.output)
            .ok_or(WaylandError::NoOutput)?
            .proxy;
        let frame = manager.capture_output(i32::from(with_cursor), output, &self.handle, ());
        self.state.pending = Pending {
            frame: Some(frame),
            ..Pending::default()
        };
        Ok(())
    }

    /// Whether a picture is in flight.
    pub fn is_capturing(&self) -> bool {
        self.state.pending.frame.is_some()
    }

    /// Whether a `copy_with_damage` request is currently parked waiting for compositor damage.
    pub fn is_waiting_for_damage(&self) -> bool {
        self.state.pending.frame.is_some()
            && self.state.pending.copying
            && self.state.pending.used_damage
            && !self.state.pending.ready
    }

    /// Cancels any capture currently in flight (e.g. when a session disconnects).
    pub fn cancel_frame(&mut self) {
        if let Some(frame) = self.state.pending.frame.take() {
            frame.destroy();
        }
        self.state.pending = Pending::default();
    }

    /// Forces the next capture to perform a full `copy` rather than waiting for damage.
    pub fn reset_damage(&mut self) {
        self.force_full_copy = true;
        if self.is_waiting_for_damage() {
            self.cancel_frame();
        }
    }

    /// Configures whether DMA-BUF captures skip eager CPU readback and hand the live PRIME
    /// handle directly to downstream zero-copy encoders.
    pub fn set_prefer_dmabuf(&mut self, prefer: bool) {
        self.prefer_dmabuf = prefer;
    }

    /// Moves the capture in flight on: copies once the compositor said which buffers it
    /// takes, and gives the picture once it is ready. Called after each dispatch.
    pub fn take_frame(&mut self) -> Result<Option<Frame>, WaylandError> {
        self.take_frame_with_origin()
            .map(|result| result.map(|(frame, _)| frame))
    }

    /// Like [`Self::take_frame`], also reporting whether the frame waited for damage via
    /// `copy_with_damage`.
    pub(crate) fn take_frame_with_origin(&mut self) -> Result<Option<(Frame, bool)>, WaylandError> {
        let Some(frame) = self.state.pending.frame.clone() else {
            return Ok(None);
        };
        if self.state.pending.failed {
            let was_dmabuf = self.state.pending.using_dmabuf;
            frame.destroy();
            self.state.pending = Pending::default();
            if was_dmabuf {
                // Compositor refused the DMA-BUF copy (e.g. modifier incompatibility): disable
                // DMA-BUF and retry immediately with `wl_shm`.
                self.dmabuf_disabled = true;
                self.dmabuf_ring = [None, None, None];
                self.force_full_copy = true;
                self.request_frame(self.last_with_cursor.unwrap_or(true))?;
                return Ok(None);
            }
            return Err(WaylandError::CaptureFailed);
        }
        // Version 1 and 2 frames say nothing after the buffer: its one offer is the list.
        let offers_done = self.state.pending.offers_done
            || (frame.version() < 3 && !self.state.pending.offers.is_empty());
        if !self.state.pending.copying && offers_done {
            let dmabuf_choice = select_capture_path(
                !self.dmabuf_disabled && self.state.dmabuf.is_some(),
                self.gbm.is_some(),
                &self.state.pending.dmabuf_offers,
            );
            let mut chosen_dmabuf: Option<(WlBuffer, bool)> = None;
            if let CapturePath::Dmabuf(offer) = dmabuf_choice {
                match self.dmabuf_buffer(offer) {
                    Ok((buffer, can_use_damage)) => {
                        chosen_dmabuf = Some((buffer, can_use_damage));
                    }
                    Err(_) => {
                        self.dmabuf_disabled = true;
                        self.dmabuf_ring = [None, None, None];
                    }
                }
            }

            let (buffer, using_dmabuf, has_copied) =
                if let Some((buffer, can_use_damage)) = chosen_dmabuf {
                    (buffer, true, can_use_damage)
                } else {
                    let offer = self
                        .state
                        .pending
                        .offers
                        .iter()
                        .filter_map(|offer| {
                            ShmFormat::from_code(offer.0).map(|format| (format.rank(), *offer))
                        })
                        .min_by_key(|(rank, _)| *rank)
                        .map(|(_, offer)| offer)
                        .ok_or(WaylandError::Format)?;
                    let buffer = self.buffer(offer)?;
                    (
                        buffer,
                        false,
                        self.shm.as_ref().is_some_and(|shm| shm.has_copied),
                    )
                };

            if self.state.pending.failed {
                frame.destroy();
                self.state.pending = Pending::default();
                return Err(WaylandError::CaptureFailed);
            }
            let use_damage = frame.version() >= 2 && !self.force_full_copy && has_copied;
            self.state.pending.copying = true;
            self.state.pending.using_dmabuf = using_dmabuf;
            self.state.pending.used_damage = use_damage;
            if use_damage {
                frame.copy_with_damage(&buffer);
            } else {
                frame.copy(&buffer);
            }
            self.connection.flush().map_err(protocol)?;
            return Ok(None);
        }
        if !self.state.pending.ready {
            return Ok(None);
        }
        let y_invert = self.state.pending.y_invert;
        let used_damage = self.state.pending.used_damage;
        let using_dmabuf = self.state.pending.using_dmabuf;
        let has_damage_event = self.state.pending.has_damage_event;
        let damage_overflowed = self.state.pending.damage_overflowed;
        let raw_damage = std::mem::take(&mut self.state.pending.damage);
        frame.destroy();
        self.state.pending = Pending::default();
        self.force_full_copy = false;
        let damaged = !used_damage || has_damage_event;
        if using_dmabuf {
            let slot = self.dmabuf_slot;
            let surface = self.dmabuf_ring[slot]
                .as_mut()
                .ok_or(WaylandError::Protocol)?;
            surface.has_copied = true;
            let width = surface.bo.width;
            let height = surface.bo.height;
            let damage = if damage_overflowed || !used_damage {
                Vec::new()
            } else {
                raw_damage
                    .into_iter()
                    .filter_map(|rect| rect.clamp(width, height))
                    .collect()
            };
            let exported = surface
                .bo
                .export(y_invert, Arc::clone(&surface.in_use))
                .ok();
            let (bgra, dmabuf) = if self.prefer_dmabuf {
                if let Some(export) = exported {
                    // Keep the DMA-BUF alive for zero-copy VA-API VPP/encode without stalling on
                    // a GPU->CPU readback.
                    (Vec::new(), Some(export))
                } else {
                    match surface.bo.read_bgra(y_invert) {
                        Ok(bgra) => (bgra, None),
                        Err(_) => {
                            self.dmabuf_disabled = true;
                            self.dmabuf_ring = [None, None, None];
                            self.force_full_copy = true;
                            self.request_frame(self.last_with_cursor.unwrap_or(true))?;
                            return Ok(None);
                        }
                    }
                }
            } else {
                let bgra = match surface.bo.read_bgra(y_invert) {
                    Ok(bgra) => bgra,
                    Err(_) => {
                        self.dmabuf_disabled = true;
                        self.dmabuf_ring = [None, None, None];
                        self.force_full_copy = true;
                        self.request_frame(self.last_with_cursor.unwrap_or(true))?;
                        return Ok(None);
                    }
                };
                (bgra, exported)
            };
            return Ok(Some((
                Frame {
                    width,
                    height,
                    bgra,
                    dmabuf,
                    damage,
                    damaged,
                },
                used_damage,
            )));
        }
        let shm = self.shm.as_mut().ok_or(WaylandError::Protocol)?;
        shm.has_copied = true;
        let format = ShmFormat::from_code(shm.format).ok_or(WaylandError::Format)?;
        let data = shm.map.as_slice();
        let bgra = to_bgra(format, data, shm.width, shm.height, shm.stride, y_invert)?;
        let damage = if damage_overflowed || !used_damage {
            Vec::new()
        } else {
            raw_damage
                .into_iter()
                .filter_map(|rect| rect.clamp(shm.width, shm.height))
                .collect()
        };
        Ok(Some((
            Frame {
                width: shm.width,
                height: shm.height,
                bgra,
                dmabuf: None,
                damage,
                damaged,
            },
            used_damage,
        )))
    }

    /// Selects a free GBM-backed DMA-BUF `wl_buffer` slot for `offer` (allocating on format/size
    /// change or when all cached slots are still leased downstream). Returns `(buffer, can_use_damage)`.
    fn dmabuf_buffer(&mut self, offer: DmabufOffer) -> Result<(WlBuffer, bool), WaylandError> {
        let is_free = |surface: &Option<DmabufSurface>| {
            surface
                .as_ref()
                .is_none_or(|surface| Arc::strong_count(&surface.in_use) == 1)
        };
        let current = self.dmabuf_slot;
        let (slot, force_alloc) = if is_free(&self.dmabuf_ring[current]) {
            (current, false)
        } else if let Some(free) = (0..self.dmabuf_ring.len())
            .find(|&idx| idx != current && is_free(&self.dmabuf_ring[idx]))
        {
            (free, false)
        } else {
            // All slots are leased downstream; allocate a fresh buffer in the next slot so we
            // never copy into a buffer currently read by VA-API.
            ((current + 1) % self.dmabuf_ring.len(), true)
        };
        // Switching slots means the alternate buffer does not hold the latest frame's pixels, so
        // it must perform a full copy rather than `copy_with_damage`.
        let switched_slot = slot != current;
        self.dmabuf_slot = slot;

        if !force_alloc {
            if let Some(surface) = &self.dmabuf_ring[slot] {
                if (surface.bo.format, surface.bo.width, surface.bo.height)
                    == (offer.format, offer.width, offer.height)
                {
                    let can_use_damage = surface.has_copied && !switched_slot;
                    return Ok((surface.buffer.clone(), can_use_damage));
                }
            }
        }
        self.dmabuf_ring[slot] = None;
        if let Some(Ok(stale)) = self.state.dmabuf_created.take() {
            stale.destroy();
        }
        let dmabuf_global = self
            .state
            .dmabuf
            .as_ref()
            .ok_or(WaylandError::NoScreencopy)?;
        let gbm = self.gbm.as_ref().ok_or(WaylandError::Allocation)?;
        let bo = gbm.alloc_bo(offer)?;
        let width = i32::try_from(bo.width).map_err(|_| WaylandError::Format)?;
        let height = i32::try_from(bo.height).map_err(|_| WaylandError::Format)?;
        let params = DmabufParamsGuard(dmabuf_global.create_params(&self.handle, ()));
        let (modifier_hi, modifier_lo) = split_modifier(bo.modifier);
        params.0.add(
            bo.as_fd(),
            0,
            bo.offset,
            bo.stride,
            modifier_hi,
            modifier_lo,
        );
        params.0.create(
            width,
            height,
            bo.format,
            zwp_linux_buffer_params_v1::Flags::empty(),
        );
        self.roundtrip(CONNECT_LIMIT)?;
        drop(params);
        let buffer = match self.state.dmabuf_created.take() {
            Some(Ok(buffer)) => buffer,
            Some(Err(())) | None => return Err(WaylandError::Format),
        };
        self.dmabuf_ring[slot] = Some(DmabufSurface {
            bo,
            buffer: buffer.clone(),
            has_copied: false,
            in_use: Arc::new(()),
        });
        Ok((buffer, false))
    }

    /// The shared-memory buffer for `offer`, made again only when it changed.
    fn buffer(&mut self, offer: (u32, u32, u32, u32)) -> Result<WlBuffer, WaylandError> {
        let (format, width, height, stride) = offer;
        if let Some(shm) = &self.shm {
            if (shm.format, shm.width, shm.height, shm.stride) == offer {
                return Ok(shm.buffer.clone());
            }
        }
        self.shm = None;
        let min_row = (width as usize)
            .checked_mul(4)
            .ok_or(WaylandError::Format)?;
        let len = (stride as usize)
            .checked_mul(height as usize)
            .filter(|&len| {
                width > 0
                    && height > 0
                    && (stride as usize) >= min_row
                    && len > 0
                    && len <= 256 * 1024 * 1024
            })
            .ok_or(WaylandError::Format)?;
        let pool_size = i32::try_from(len).map_err(|_| WaylandError::Format)?;
        let width_i32 = i32::try_from(width).map_err(|_| WaylandError::Format)?;
        let height_i32 = i32::try_from(height).map_err(|_| WaylandError::Format)?;
        let stride_i32 = i32::try_from(stride).map_err(|_| WaylandError::Format)?;
        let shm_format = match format {
            0 => WEnum::Value(wl_shm::Format::Argb8888),
            1 => WEnum::Value(wl_shm::Format::Xrgb8888),
            other => WEnum::Unknown(other),
        };
        let shm_format = match shm_format {
            WEnum::Value(value) => value,
            WEnum::Unknown(other) => {
                wl_shm::Format::try_from(other).map_err(|_| WaylandError::Format)?
            }
        };
        let shm = self.state.shm.as_ref().ok_or(WaylandError::NoScreencopy)?;
        let fd = memfd(len)?;
        let map = MmapGuard::new(&fd, len)?;
        let mut pool = ShmPoolGuard(Some(shm.create_pool(
            fd.as_fd(),
            pool_size,
            &self.handle,
            (),
        )));
        let buffer = pool.0.as_ref().expect("live shm pool").create_buffer(
            0,
            width_i32,
            height_i32,
            stride_i32,
            shm_format,
            &self.handle,
            (),
        );
        let pool = pool.0.take().expect("live shm pool");
        self.shm = Some(Shm {
            pool,
            buffer: buffer.clone(),
            map,
            format,
            width,
            height,
            stride,
            has_copied: false,
        });
        Ok(buffer)
    }

    /// Makes the virtual pointer, bound to the captured output, and the virtual keyboard with
    /// the seat's own keymap (or the US one where the seat has none).
    pub fn open_input(&mut self) -> Result<(), WaylandError> {
        if self.pointer.is_some() && self.keyboard.is_some() {
            return Ok(());
        }
        let pointer_manager = self
            .state
            .pointer_manager
            .as_ref()
            .ok_or(WaylandError::NoVirtualInput)?;
        let keyboard_manager = self
            .state
            .keyboard_manager
            .as_ref()
            .ok_or(WaylandError::NoVirtualInput)?;
        let seat = self
            .state
            .seat
            .as_ref()
            .ok_or(WaylandError::NoVirtualInput)?;
        let output = self
            .state
            .outputs
            .get(self.output)
            .map(|output| &output.proxy);
        // Prepare keymap fd before creating compositor proxies, and wrap proxies in RAII guards
        // so any early `?` destroys them instead of leaking server-side input devices.
        let (fd, size) = match &self.state.keymap {
            Some((fd, size)) => (fd.try_clone().map_err(|_| WaylandError::Allocation)?, *size),
            None => {
                let text = FALLBACK_KEYMAP.as_bytes();
                let fd = memfd(text.len() + 1)?;
                let written =
                    unsafe { libc::pwrite(fd.as_raw_fd(), text.as_ptr().cast(), text.len(), 0) };
                if written != text.len() as isize {
                    return Err(WaylandError::Allocation);
                }
                (fd, text.len() as u32 + 1)
            }
        };
        let mut pointer = VirtualPointerGuard(Some(if pointer_manager.version() >= 2 {
            pointer_manager.create_virtual_pointer_with_output(Some(seat), output, &self.handle, ())
        } else {
            pointer_manager.create_virtual_pointer(Some(seat), &self.handle, ())
        }));
        let mut keyboard = VirtualKeyboardGuard(Some(keyboard_manager.create_virtual_keyboard(
            seat,
            &self.handle,
            (),
        )));
        keyboard.0.as_ref().expect("live virtual keyboard").keymap(
            wl_keyboard::KeymapFormat::XkbV1.into(),
            fd.as_fd(),
            size,
        );
        let modifiers = crate::keys::Modifiers::for_keymap(&keymap_text(&fd, size));
        self.connection.flush().map_err(protocol)?;
        self.modifiers = modifiers;
        self.pointer = pointer.0.take();
        self.keyboard = keyboard.0.take();
        Ok(())
    }

    /// Lets the virtual devices go: the compositor forgets them, and what they held with them.
    pub fn close_input(&mut self) {
        if let Some(pointer) = self.pointer.take() {
            pointer.destroy();
        }
        if let Some(keyboard) = self.keyboard.take() {
            keyboard.destroy();
        }
        self.wheel_remainder = [0; 2];
        self.modifiers = crate::keys::Modifiers::default();
        let _ = self.connection.flush();
    }

    fn time(&self) -> u32 {
        self.started.elapsed().as_millis() as u32
    }

    fn pointer(&self) -> Result<&ZwlrVirtualPointerV1, WaylandError> {
        self.pointer.as_ref().ok_or(WaylandError::NoVirtualInput)
    }

    /// Moves the pointer to a point of the captured output, each side from 0 to 65535.
    pub fn move_to(&mut self, x: u16, y: u16) -> Result<(), WaylandError> {
        let time = self.time();
        let pointer = self.pointer()?;
        pointer.motion_absolute(time, u32::from(x), u32::from(y), 65535, 65535);
        pointer.frame();
        self.connection.flush().map_err(protocol)
    }

    /// Presses or lets go of the button of evdev code `code`.
    pub fn button(&mut self, code: u32, down: bool) -> Result<(), WaylandError> {
        let time = self.time();
        let pointer = self.pointer()?;
        let state = if down {
            wl_pointer::ButtonState::Pressed
        } else {
            wl_pointer::ButtonState::Released
        };
        pointer.button(time, code, state);
        pointer.frame();
        self.connection.flush().map_err(protocol)
    }

    /// Turns the wheel by the wire's travel, in whole steps.
    pub fn wheel(&mut self, horizontal: i16, vertical: i16) -> Result<(), WaylandError> {
        let time = self.time();
        let steps = [
            keys::scroll_steps(&mut self.wheel_remainder[0], horizontal),
            keys::scroll_steps(&mut self.wheel_remainder[1], vertical),
        ];
        let pointer = self.pointer()?;
        for (axis, steps) in [
            (wl_pointer::Axis::HorizontalScroll, steps[0]),
            (wl_pointer::Axis::VerticalScroll, steps[1]),
        ] {
            if steps != 0 {
                pointer.axis_source(wl_pointer::AxisSource::Wheel);
                pointer.axis_discrete(time, axis, f64::from(steps) * 15.0, steps);
                pointer.frame();
            }
        }
        self.connection.flush().map_err(protocol)
    }

    /// Presses or lets go of the key of evdev code `code`.
    pub fn key(&mut self, code: u32, down: bool) -> Result<(), WaylandError> {
        let time = self.time();
        let keyboard = self.keyboard.as_ref().ok_or(WaylandError::NoVirtualInput)?;
        keyboard.key(time, code, u32::from(down));
        // wlroots changes a virtual keyboard's modifiers only when it says them itself.
        if let Some((depressed, locked)) = self.modifiers.key(code, down) {
            keyboard.modifiers(depressed, 0, locked, 0);
        }
        self.connection.flush().map_err(protocol)
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.cancel_frame();
        self.close_input();
    }
}

/// The text of the keymap of `size` bytes in `fd`, for the modifiers it gives the right Alt;
/// empty where it cannot be read, which leaves that Alt as Mod1.
fn keymap_text(fd: &OwnedFd, size: u32) -> String {
    let mut text = vec![0u8; size as usize];
    let read = unsafe { libc::pread(fd.as_raw_fd(), text.as_mut_ptr().cast(), text.len(), 0) };
    text.truncate(usize::try_from(read).unwrap_or(0));
    String::from_utf8_lossy(&text).into_owned()
}

/// A memory file of `len` bytes.
fn memfd(len: usize) -> Result<OwnedFd, WaylandError> {
    let fd = unsafe { libc::memfd_create(c"rdx-wayland".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(WaylandError::Allocation);
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    if unsafe { libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) } != 0 {
        return Err(WaylandError::Allocation);
    }
    Ok(fd)
}

struct SyncDone(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Dispatch<wayland_client::protocol::wl_callback::WlCallback, SyncDone> for State {
    fn event(
        _: &mut Self,
        _: &wayland_client::protocol::wl_callback::WlCallback,
        _: wayland_client::protocol::wl_callback::Event,
        done: &SyncDone,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        done.0.store(true, std::sync::atomic::Ordering::Release);
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wayland_client::protocol::wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = state
            .outputs
            .iter_mut()
            .find(|output| &output.proxy == proxy)
        else {
            return;
        };
        match event {
            wl_output::Event::Geometry { x, y, .. } => {
                output.info.x = x;
                output.info.y = y;
                output.has_geometry = true;
            }
            wl_output::Event::Mode {
                flags,
                width,
                height,
                refresh,
            } => {
                let current = matches!(flags, WEnum::Value(flags) if flags.contains(wl_output::Mode::Current));
                if current {
                    output.info.width = width;
                    output.info.height = height;
                    output.info.refresh_mhz = refresh;
                }
            }
            wl_output::Event::Name { name } => output.info.name = Some(name),
            _ => {}
        }
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        handle: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        {
            if capabilities.contains(wl_seat::Capability::Keyboard) && state.seat_keyboard.is_none()
            {
                state.seat_keyboard = Some(seat.get_keyboard(handle, ()));
            }
        }
    }
}

impl Dispatch<WlKeyboard, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Keymap {
            format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1),
            fd,
            size,
        } = event
        {
            state.keymap = Some((fd, size));
        }
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let pending = &mut state.pending;
        if pending.frame.as_ref() != Some(proxy) {
            return;
        }
        match event {
            zwlr_screencopy_frame_v1::Event::Buffer {
                format,
                width,
                height,
                stride,
            } => {
                let code = match format {
                    WEnum::Value(format) => format as u32,
                    WEnum::Unknown(code) => code,
                };
                pending.offers.push((code, width, height, stride));
            }
            zwlr_screencopy_frame_v1::Event::LinuxDmabuf {
                format,
                width,
                height,
            } => {
                pending.dmabuf_offers.push(DmabufOffer {
                    format,
                    width,
                    height,
                });
            }
            zwlr_screencopy_frame_v1::Event::BufferDone => pending.offers_done = true,
            zwlr_screencopy_frame_v1::Event::Flags { flags } => {
                pending.y_invert = matches!(flags, WEnum::Value(flags) if flags.contains(zwlr_screencopy_frame_v1::Flags::YInvert));
            }
            zwlr_screencopy_frame_v1::Event::Damage {
                x,
                y,
                width,
                height,
            } => {
                pending.has_damage_event = true;
                if width > 0 && height > 0 {
                    if pending.damage.len() < MAX_DAMAGE_RECTS {
                        pending.damage.push(DamageRect {
                            x,
                            y,
                            width,
                            height,
                        });
                    } else {
                        pending.damage_overflowed = true;
                    }
                }
            }
            zwlr_screencopy_frame_v1::Event::Ready { .. } => pending.ready = true,
            zwlr_screencopy_frame_v1::Event::Failed => pending.failed = true,
            _ => {}
        }
    }
}

macro_rules! no_events {
    ($($proxy:ty),*) => {$(
        impl Dispatch<$proxy, ()> for State {
            fn event(
                _: &mut Self,
                _: &$proxy,
                _: <$proxy as Proxy>::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
            }
        }
    )*};
}

impl Dispatch<ZwpLinuxBufferParamsV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwpLinuxBufferParamsV1,
        event: zwp_linux_buffer_params_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_linux_buffer_params_v1::Event::Created { buffer } => {
                state.dmabuf_created = Some(Ok(buffer));
            }
            zwp_linux_buffer_params_v1::Event::Failed => {
                state.dmabuf_created = Some(Err(()));
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(State, ZwpLinuxBufferParamsV1, [
        zwp_linux_buffer_params_v1::EVT_CREATED_OPCODE => (WlBuffer, ()),
    ]);
}

no_events!(
    WlShm,
    WlShmPool,
    WlBuffer,
    ZwpLinuxDmabufV1,
    ZwlrScreencopyManagerV1,
    ZwlrVirtualPointerManagerV1,
    ZwlrVirtualPointerV1,
    ZwpVirtualKeyboardManagerV1,
    ZwpVirtualKeyboardV1
);

/// One picture of the compositor's output, pointer included, from a connection of its own
/// that is closed before this returns: for the device list's thumbnail.
pub fn snapshot(limit: Duration) -> Result<Frame, WaylandError> {
    let started = Instant::now();
    let mut client = Client::connect()?;
    client.choose_output()?;
    client.request_frame(true)?;
    loop {
        if let Some(frame) = client.take_frame()? {
            return Ok(frame);
        }
        let Some(left) = limit.checked_sub(started.elapsed()) else {
            return Err(WaylandError::Timeout);
        };
        client.dispatch(left.min(Duration::from_millis(50)))?;
    }
}
