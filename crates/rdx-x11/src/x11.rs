use crate::{owner::monotonic_ns, pixels::Layout, BgraFrame, CaptureError, DamageRect};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use x11rb::{
    connection::Connection,
    protocol::{
        damage::{self, ConnectionExt as _},
        randr::{self, ConnectionExt as _, NotifyMask},
        shm::{self, ConnectionExt as _},
        xfixes::ConnectionExt as _,
        xproto::{
            ChangeWindowAttributesAux, ConnectionExt as _, EventMask, ImageFormat, ImageOrder,
            VisualClass,
        },
        Event,
    },
    rust_connection::RustConnection,
};

/// How long the socket connect may take, the same bound the input worker uses.
const CONNECT_US: u64 = 2_000_000;

enum ShmBacking {
    Fd { map: *mut libc::c_void, len: usize },
    SysV { addr: *mut libc::c_void, len: usize },
}

struct ShmBuffer {
    seg: shm::Seg,
    backing: ShmBacking,
}

impl ShmBuffer {
    fn create(connection: &RustConnection, len: usize, allow_fd: bool) -> Option<Self> {
        if len == 0 {
            return None;
        }
        if allow_fd {
            if let Some(buffer) = Self::create_fd(connection, len) {
                return Some(buffer);
            }
        }
        Self::create_sysv(connection, len)
    }

    fn create_fd(connection: &RustConnection, len: usize) -> Option<Self> {
        let fd = unsafe { libc::memfd_create(c"rdx-x11-shm".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return None;
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let off_len = libc::off_t::try_from(len).ok()?;
        if unsafe { libc::ftruncate(fd.as_raw_fd(), off_len) } != 0 {
            return None;
        }
        let map = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if map == libc::MAP_FAILED {
            return None;
        }
        let seg = match connection.generate_id() {
            Ok(seg) => seg,
            Err(_) => {
                unsafe { libc::munmap(map, len) };
                return None;
            }
        };
        let attached = connection
            .shm_attach_fd(seg, fd, false)
            .ok()
            .and_then(|cookie| cookie.check().ok())
            .is_some();
        if !attached {
            unsafe { libc::munmap(map, len) };
            return None;
        }
        Some(Self {
            seg,
            backing: ShmBacking::Fd { map, len },
        })
    }

    fn create_sysv(connection: &RustConnection, len: usize) -> Option<Self> {
        // Owner-only permissions (0600): `ServerIdentity::may_serve` admits only this user or root.
        let shmid = unsafe { libc::shmget(libc::IPC_PRIVATE, len, libc::IPC_CREAT | 0o600) };
        if shmid < 0 {
            return None;
        }
        let addr = unsafe { libc::shmat(shmid, std::ptr::null(), 0) };
        if addr == (-1isize) as *mut libc::c_void {
            unsafe { libc::shmctl(shmid, libc::IPC_RMID, std::ptr::null_mut()) };
            return None;
        }
        let seg = match connection.generate_id() {
            Ok(seg) => seg,
            Err(_) => {
                unsafe {
                    libc::shmdt(addr);
                    libc::shmctl(shmid, libc::IPC_RMID, std::ptr::null_mut());
                }
                return None;
            }
        };
        let attached = connection
            .shm_attach(seg, shmid as u32, false)
            .ok()
            .and_then(|cookie| cookie.check().ok())
            .is_some();
        // Mark for removal immediately after the server attaches (or on failure) so the kernel
        // reclaims the segment even if this worker is killed.
        unsafe { libc::shmctl(shmid, libc::IPC_RMID, std::ptr::null_mut()) };
        if !attached {
            unsafe { libc::shmdt(addr) };
            return None;
        }
        Some(Self {
            seg,
            backing: ShmBacking::SysV { addr, len },
        })
    }

    fn len(&self) -> usize {
        match self.backing {
            ShmBacking::Fd { len, .. } | ShmBacking::SysV { len, .. } => len,
        }
    }

    fn as_slice(&self) -> &[u8] {
        let (ptr, len) = match self.backing {
            ShmBacking::Fd { map, len } => (map, len),
            ShmBacking::SysV { addr, len } => (addr, len),
        };
        // SAFETY: valid shared-memory mapping of `len` bytes for the lifetime of `self`.
        unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) }
    }
}

impl Drop for ShmBuffer {
    fn drop(&mut self) {
        match self.backing {
            ShmBacking::Fd { map, len } => unsafe {
                libc::munmap(map, len);
            },
            ShmBacking::SysV { addr, .. } => unsafe {
                libc::shmdt(addr);
            },
        }
    }
}

pub(crate) struct Capture {
    connection: RustConnection,
    screen: usize,
    baseline: crate::server::Observation,
    refresh_hz: u8,
    /// The server has XFixes, which reads the pointer's image: `GetImage` never draws it.
    has_xfixes: bool,
    /// MIT-SHM major/minor version when supported by the server.
    shm_version: Option<(u16, u16)>,
    shm: Option<ShmBuffer>,
    /// Root-window XDamage tracker (`BOUNDING_BOX` preferred, `NON_EMPTY` fallback), when supported.
    damage: Option<damage::Damage>,
    damage_bounding_box: bool,
    damaged: bool,
    damage_rect: Option<DamageRect>,
    has_captured: bool,
    last_pixels: Vec<u8>,
    last_cursor_sig: Option<(u32, i16, i16)>,
}

impl Capture {
    pub fn connect(display: &str) -> Result<Self, CaptureError> {
        let deadline = crate::connection::now_us().map_err(|_| CaptureError::Io)? + CONNECT_US;
        let (connection, screen, server) = crate::connection::connect_blocking(display, deadline)?;
        if connection
            .query_extension(b"XWAYLAND")
            .map_err(|_| CaptureError::Unavailable)?
            .reply()
            .map_err(|_| CaptureError::Unavailable)?
            .present
        {
            return Err(CaptureError::Environment);
        }
        let version = connection
            .randr_query_version(1, 3)
            .map_err(|_| CaptureError::Unavailable)?
            .reply()
            .map_err(|_| CaptureError::Unavailable)?;
        if (version.major_version, version.minor_version) < (1, 3) {
            return Err(CaptureError::Unavailable);
        }
        let root = connection
            .setup()
            .roots
            .get(screen)
            .ok_or(CaptureError::Unavailable)?
            .root;
        connection
            .randr_select_input(
                root,
                NotifyMask::SCREEN_CHANGE
                    | NotifyMask::CRTC_CHANGE
                    | NotifyMask::OUTPUT_CHANGE
                    | NotifyMask::OUTPUT_PROPERTY,
            )
            .map_err(|_| CaptureError::Unavailable)?
            .check()
            .map_err(|_| CaptureError::Unavailable)?;
        connection
            .change_window_attributes(
                root,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
            )
            .map_err(|_| CaptureError::Unavailable)?
            .check()
            .map_err(|_| CaptureError::Unavailable)?;
        let baseline = crate::server::snapshot(&connection, screen, server)?;
        let refresh_hz = mode_refresh_hz(&connection, root, baseline.mode);
        // GetCursorImage is in every XFixes version; the version must be asked first. A server
        // without it captures as before, with no pointer.
        let has_xfixes = connection
            .xfixes_query_version(4, 0)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some();
        let shm_version = connection
            .shm_query_version()
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| (reply.major_version, reply.minor_version));
        let (damage, damage_bounding_box) = connection
            .damage_query_version(1, 1)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .and_then(|_| {
                let id = connection.generate_id().ok()?;
                if connection
                    .damage_create(id, root, damage::ReportLevel::BOUNDING_BOX)
                    .ok()
                    .and_then(|c| c.check().ok())
                    .is_some()
                {
                    return Some((Some(id), true));
                }
                let id = connection.generate_id().ok()?;
                connection
                    .damage_create(id, root, damage::ReportLevel::NON_EMPTY)
                    .ok()?
                    .check()
                    .ok()?;
                Some((Some(id), false))
            })
            .unwrap_or((None, false));
        let mut capture = Self {
            connection,
            screen,
            baseline,
            refresh_hz,
            has_xfixes,
            shm_version,
            shm: None,
            damage,
            damage_bounding_box,
            damaged: true,
            damage_rect: None,
            has_captured: false,
            last_pixels: Vec::new(),
            last_cursor_sig: None,
        };
        capture.check_events()?;
        Ok(capture)
    }

    pub fn refresh_hz(&self) -> u8 {
        self.refresh_hz
    }

    fn detach_shm(&mut self) {
        if let Some(buffer) = self.shm.take() {
            let _ = self.connection.shm_detach(buffer.seg);
            let _ = self.connection.flush();
            drop(buffer);
        }
    }

    fn ensure_shm(&mut self, needed: usize) -> Option<shm::Seg> {
        let version = self.shm_version?;
        if let Some(buffer) = &self.shm {
            if buffer.len() >= needed {
                return Some(buffer.seg);
            }
        }
        self.detach_shm();
        let allow_fd = version >= (1, 2);
        match ShmBuffer::create(&self.connection, needed, allow_fd) {
            Some(buffer) => {
                let seg = buffer.seg;
                self.shm = Some(buffer);
                Some(seg)
            }
            None => {
                self.shm_version = None;
                None
            }
        }
    }

    fn verify_snapshot(&self) -> Result<(), CaptureError> {
        let current = crate::server::snapshot(&self.connection, self.screen, self.baseline.server)?;
        if current != self.baseline {
            return Err(CaptureError::Invalidated);
        }
        Ok(())
    }

    fn check_events(&mut self) -> Result<(), CaptureError> {
        let mut geometry_event = false;
        let mut drained = false;
        let mut non_damage_events = 0usize;
        let mut saw_damage_notify = false;
        loop {
            match self
                .connection
                .poll_for_event()
                .map_err(|_| CaptureError::Unavailable)?
            {
                None => {
                    drained = true;
                    break;
                }
                Some(
                    Event::RandrNotify(_)
                    | Event::RandrScreenChangeNotify(_)
                    | Event::ConfigureNotify(_),
                ) => {
                    geometry_event = true;
                    non_damage_events += 1;
                }
                Some(Event::DamageNotify(ev)) => {
                    saw_damage_notify = true;
                    if self.damage_bounding_box {
                        if let Some(rect) = DamageRect::from_root_rect(
                            ev.area.x,
                            ev.area.y,
                            ev.area.width,
                            ev.area.height,
                            self.baseline.geometry,
                        ) {
                            self.damaged = true;
                            self.damage_rect = Some(
                                self.damage_rect
                                    .map_or(rect, |previous| previous.union(rect)),
                            );
                        }
                    } else {
                        self.damaged = true;
                        self.damage_rect = None;
                    }
                }
                Some(Event::Error(_)) => return Err(CaptureError::Unavailable),
                Some(_) => {
                    non_damage_events += 1;
                }
            }
            if non_damage_events >= 256 {
                break;
            }
        }
        if !drained {
            return Err(CaptureError::Invalidated);
        }
        // Clear off-monitor root damage so the X server resumes reporting future draws without
        // forcing an unnecessary capture of this monitor.
        if saw_damage_notify && !self.damaged {
            if let Some(damage) = self.damage {
                if self
                    .connection
                    .damage_subtract(damage, x11rb::NONE, x11rb::NONE)
                    .is_err()
                {
                    return Err(CaptureError::Unavailable);
                }
            }
        }
        if geometry_event {
            self.verify_snapshot()?;
            self.damaged = true;
            self.damage_rect = None;
        }
        Ok(())
    }

    fn layout_for(&self, depth: u8, visual_id: u32) -> Result<Layout, CaptureError> {
        let geometry = self.baseline.geometry;
        let root = &self.connection.setup().roots[self.screen];
        let visual = root
            .allowed_depths
            .iter()
            .filter(|d| d.depth == depth)
            .flat_map(|d| &d.visuals)
            .find(|v| v.visual_id == visual_id)
            .ok_or(CaptureError::Format)?;
        if visual.class != VisualClass::TRUE_COLOR || visual_id != root.root_visual {
            return Err(CaptureError::Format);
        }
        let format = self
            .connection
            .setup()
            .pixmap_formats
            .iter()
            .find(|f| f.depth == depth)
            .ok_or(CaptureError::Format)?;
        let little_endian = match self.connection.setup().image_byte_order {
            ImageOrder::LSB_FIRST => true,
            ImageOrder::MSB_FIRST => false,
            _ => return Err(CaptureError::Format),
        };
        Ok(Layout {
            width: geometry.width,
            height: geometry.height,
            depth,
            bits_per_pixel: format.bits_per_pixel,
            scanline_pad: format.scanline_pad,
            little_endian,
            masks: [visual.red_mask, visual.green_mask, visual.blue_mask],
        })
    }

    /// Captures the display, or returns `Ok(None)` when XDamage reports no change since the
    /// previous frame (and neither `force` nor a cursor change requires a new frame).
    pub fn frame(&mut self, force: bool) -> Result<Option<BgraFrame>, CaptureError> {
        self.check_events()?;
        let geometry = self.baseline.geometry;
        let damage_tracked = self.damage.is_some();
        let mut prefetched_cursor = None;
        if !force && self.has_captured && damage_tracked && !self.damaged {
            let cursor = self.cursor(geometry);
            let sig = cursor.as_ref().map(|c| (c.serial, c.x, c.y));
            if sig == self.last_cursor_sig {
                return Ok(None);
            }
            if self.last_pixels.len() == geometry.byte_len()? {
                let timestamp_us = monotonic_ns()? / 1000;
                if timestamp_us == 0 || timestamp_us > crate::MAX_TIMESTAMP_US {
                    return Err(CaptureError::Io);
                }
                self.last_cursor_sig = sig;
                return Ok(Some(BgraFrame {
                    observation: self.baseline,
                    generation: 0,
                    timestamp_us,
                    pixels: self.last_pixels.clone(),
                    cursor,
                    damage_tracked: true,
                    pixels_damaged: false,
                    damage_rect: None,
                }));
            }
            prefetched_cursor = Some(cursor);
        }

        // Clear accumulated damage immediately before reading pixels so any draw that occurs
        // concurrently with GetImage triggers a fresh DamageNotify for the next frame.
        if let Some(damage) = self.damage {
            if self
                .connection
                .damage_subtract(damage, x11rb::NONE, x11rb::NONE)
                .is_err()
            {
                return Err(CaptureError::Unavailable);
            }
        }
        let damage_rect = if damage_tracked && self.has_captured && !force {
            self.damage_rect.take()
        } else {
            self.damage_rect = None;
            None
        };
        self.damaged = false;

        let timestamp_us = monotonic_ns()? / 1000;
        if timestamp_us == 0 || timestamp_us > crate::MAX_TIMESTAMP_US {
            return Err(CaptureError::Io);
        }
        let root_window = self.connection.setup().roots[self.screen].root;
        let root_visual = self.connection.setup().roots[self.screen].root_visual;
        let expected_layout = self.layout_for(self.baseline.depth, root_visual)?;
        let needed = expected_layout.wire_size()?;

        let pixels = if let Some(pixels) = self.capture_shm(root_window, geometry, needed)? {
            pixels
        } else {
            self.capture_get_image(root_window, geometry)?
        };
        if damage_tracked {
            self.last_pixels.clone_from(&pixels);
        }

        self.check_events()?;
        let cursor = prefetched_cursor.unwrap_or_else(|| self.cursor(geometry));
        self.last_cursor_sig = cursor.as_ref().map(|c| (c.serial, c.x, c.y));
        self.has_captured = true;
        Ok(Some(BgraFrame {
            observation: self.baseline,
            generation: 0,
            timestamp_us,
            pixels,
            cursor,
            damage_tracked,
            pixels_damaged: true,
            damage_rect,
        }))
    }

    fn capture_shm(
        &mut self,
        root_window: u32,
        geometry: crate::Geometry,
        needed: usize,
    ) -> Result<Option<Vec<u8>>, CaptureError> {
        let Some(seg) = self.ensure_shm(needed) else {
            return Ok(None);
        };
        let reply = self
            .connection
            .shm_get_image(
                root_window,
                geometry.x,
                geometry.y,
                geometry.width,
                geometry.height,
                u32::MAX,
                u8::from(ImageFormat::Z_PIXMAP),
                seg,
                0,
            )
            .ok()
            .and_then(|cookie| cookie.reply().ok());
        let Some(reply) = reply else {
            // Re-check RandR geometry first: a resize produces BadMatch, which is Invalidation
            // rather than an MIT-SHM failure.
            self.verify_snapshot()?;
            self.detach_shm();
            self.shm_version = None;
            return Ok(None);
        };
        if reply.depth != self.baseline.depth {
            return Err(CaptureError::Invalidated);
        }
        let layout = self.layout_for(reply.depth, reply.visual)?;
        let (body, expected) = layout.body_and_wire_size()?;
        let buffer = self.shm.as_ref().ok_or(CaptureError::Unavailable)?;
        if expected != needed {
            return Err(CaptureError::Format);
        }
        let Ok(written) = usize::try_from(reply.size) else {
            return Err(CaptureError::Format);
        };
        if written < body || written > buffer.len() || expected > buffer.len() {
            return Err(CaptureError::Format);
        }
        let pixels = layout.convert(&buffer.as_slice()[..expected])?;
        Ok(Some(pixels))
    }

    fn capture_get_image(
        &self,
        root_window: u32,
        geometry: crate::Geometry,
    ) -> Result<Vec<u8>, CaptureError> {
        let image = match self
            .connection
            .get_image(
                ImageFormat::Z_PIXMAP,
                root_window,
                geometry.x,
                geometry.y,
                geometry.width,
                geometry.height,
                u32::MAX,
            )
            .ok()
            .and_then(|cookie| cookie.reply().ok())
        {
            Some(image) => image,
            None => {
                self.verify_snapshot()?;
                return Err(CaptureError::Unavailable);
            }
        };
        if image.depth != self.baseline.depth {
            return Err(CaptureError::Invalidated);
        }
        let layout = self.layout_for(image.depth, image.visual)?;
        layout.convert(&image.data)
    }

    /// The pointer's image and where its hotspot is in the captured output. A failed read is
    /// no pointer, never a failed capture.
    fn cursor(&self, geometry: crate::Geometry) -> Option<crate::CursorSample> {
        if !self.has_xfixes {
            return None;
        }
        let reply = self
            .connection
            .xfixes_get_cursor_image()
            .ok()?
            .reply()
            .ok()?;
        crate::CursorSample::from_argb(
            reply.cursor_serial,
            reply.x.checked_sub(geometry.x)?,
            reply.y.checked_sub(geometry.y)?,
            reply.width,
            reply.height,
            reply.xhot,
            reply.yhot,
            &reply.cursor_image,
        )
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.detach_shm();
        if let Some(damage) = self.damage.take() {
            let _ = self.connection.damage_destroy(damage);
        }
        let _ = self.connection.flush();
    }
}

/// Computes the rounded refresh rate in Hz of the active RandR mode, or 0 when unavailable.
fn mode_refresh_hz(connection: &RustConnection, root: u32, mode_id: u32) -> u8 {
    let Ok(cookie) = connection.randr_get_screen_resources_current(root) else {
        return 0;
    };
    let Ok(resources) = cookie.reply() else {
        return 0;
    };
    let Some(mode) = resources.modes.iter().find(|mode| mode.id == mode_id) else {
        return 0;
    };
    let mut vtotal = u64::from(mode.vtotal);
    if u32::from(mode.mode_flags & randr::ModeFlag::DOUBLE_SCAN) != 0 {
        vtotal = vtotal.saturating_mul(2);
    }
    if u32::from(mode.mode_flags & randr::ModeFlag::INTERLACE) != 0 {
        vtotal /= 2;
    }
    let denom = u64::from(mode.htotal).saturating_mul(vtotal);
    if mode.dot_clock == 0 || denom == 0 {
        return 0;
    }
    let hz = (u64::from(mode.dot_clock) + denom / 2) / denom;
    if hz < 24 {
        return 0;
    }
    hz.min(u64::from(crate::MAX_FRAMES_PER_SECOND)) as u8
}
