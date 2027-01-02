//! Multi-codec VA-API hardware decoder (H.264, HEVC Main, AV1 Profile 0) on `VAEntrypointVLD`
//! with zero-copy DRM PRIME DMA-BUF export (`vaExportSurfaceHandle`), session-scoped surface
//! identity for EGLImage caching, and automatic CPU NV12 readback fallback.

use super::display::{open_device, open_display_matching, Buffer, Display, Image, Va};
use super::ffi::*;
use super::va_profile;
use crate::av1::{split_temporal_unit, Av1PicturePlan, Av1StreamState, Av1TuItem};
use crate::error::{Error, StreamError, Unavailable};
use crate::h264::decode::{PicturePlan, Reference, SlicePlan, StreamState};
use crate::h264::pps::Pps;
use crate::h264::slice::SliceKind;
use crate::h264::sps::Sps;
use crate::h264::Profile;
use crate::hevc::{HevcPicturePlan, HevcStreamState};
use crate::nv12::{Colour, Nv12Picture};
use crate::probe::{
    choose_av1_probe, choose_decoder, choose_hevc_probe, Av1DecodeChoice, Codec, DecodeChoice,
    HevcDecodeChoice,
};
use std::ffi::c_int;
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Monotonic VA-API decode session identifier so the viewer's EGLImage cache invalidates cleanly
/// whenever a new decode session (resolution change, codec switch, or reset) allocates fresh
/// VA surfaces.
static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

/// One exported plane of a DMA-BUF picture (luma `DRM_FORMAT_R8` or chroma `DRM_FORMAT_GR88`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DmabufPlane {
    /// Index into [`DmabufPicture::objects`].
    pub object_index: usize,
    /// DRM fourcc for this plane (`DRM_FORMAT_R8` for luma, `DRM_FORMAT_GR88` for chroma).
    pub drm_format: u32,
    /// Byte offset of this plane within its backing DMA-BUF object.
    pub offset: u32,
    /// Row pitch (stride) in bytes.
    pub pitch: u32,
    /// DRM format modifier of the backing object.
    pub modifier: u64,
}

/// Extra VA surfaces allocated for zero-copy DMA-BUF presentation so the decoder never
/// overwrites a surface still waiting in the presenter queue, bound in EGL, or scanning out.
const DMABUF_EXTRA_SLOTS: usize = 3;

/// Pins one VA-API surface slot while a zero-copy [`DmabufPicture`] is held by the presenter.
/// Dropping the last reference releases the slot for subsequent decodes.
#[derive(Debug)]
pub struct DmabufLease {
    pinned: Arc<AtomicU64>,
    slot: usize,
}

impl Drop for DmabufLease {
    fn drop(&mut self) {
        if self.slot < 64 {
            self.pinned
                .fetch_and(!(1u64 << self.slot), Ordering::Release);
        }
    }
}

/// A decoded NV12 picture exported from VA-API as DRM PRIME DMA-BUF file descriptors via
/// `vaExportSurfaceHandle(VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2, ...)`.
#[derive(Debug)]
pub struct DmabufPicture {
    /// Monotonic VA-API decode session id; changes whenever surfaces are reallocated.
    pub session_id: u64,
    /// Index of the exported `VASurfaceID` within this decode session's surface pool.
    pub surface_slot: usize,
    /// Display width in pixels (after bitstream cropping).
    pub width: u32,
    /// Display height in pixels (after bitstream cropping).
    pub height: u32,
    /// Coded surface width in pixels.
    pub coded_width: u32,
    /// Coded surface height in pixels.
    pub coded_height: u32,
    /// Left crop offset in pixels within the coded surface.
    pub crop_left: u32,
    /// Top crop offset in pixels within the coded surface.
    pub crop_top: u32,
    /// Exported DMA-BUF objects (1..=4 unique file descriptors).
    pub objects: Vec<OwnedFd>,
    /// Luma plane (Y, `DRM_FORMAT_R8`).
    pub luma: DmabufPlane,
    /// Interleaved chroma plane (UV, `DRM_FORMAT_GR88`).
    pub chroma: DmabufPlane,
    /// What the stream says of its colour, for the presenter's conversion to RGB.
    pub colour: Colour,
    /// Surface lease; clone and retain while the GPU reads this DMA-BUF.
    pub lease: Arc<DmabufLease>,
}

/// Output of [`Decoder::decode_dmabuf`]: zero-copy DMA-BUF export or automatic CPU NV12 fallback.
#[derive(Debug)]
pub enum DecodedPicture {
    Dmabuf(DmabufPicture),
    Cpu(Nv12Picture),
}

/// A multi-codec VA-API hardware decoder (H.264, HEVC Main, AV1 Profile 0).
pub struct Decoder {
    // Declared before `display`: sessions drop before `vaTerminate`.
    session: Option<Session>,
    active_codec: Codec,
    h264_state: StreamState,
    hevc_state: HevcStreamState,
    av1_state: Av1StreamState,
    choice: DecodeChoice,
    hevc_choice: Option<HevcDecodeChoice>,
    av1_choice: Option<Av1DecodeChoice>,
    display: Display,
}

// SAFETY: a Decoder owns its display and every VA object made on it; libva ties neither a
// display nor its objects to the creating thread, and every call goes through `&mut self`.
unsafe impl Send for Decoder {}

impl Decoder {
    /// Opens the first render node whose driver decodes H.264, probing HEVC Main and AV1 Profile 0
    /// decode on that same GPU so [`Self::supported_codecs`] and [`Self::set_codec`] work at runtime.
    pub fn open() -> Result<Decoder, Error> {
        let (display, choice) = open_device(choose_decoder)?;
        let hevc_choice = choose_hevc_probe(
            &display.hevc_capabilities(),
            Some(display.path.clone()),
            Some(display.driver.clone()),
        )
        .decode_main;
        let av1_choice = choose_av1_probe(
            &display.av1_capabilities(),
            Some(display.path.clone()),
            Some(display.driver.clone()),
        )
        .decode;
        Ok(Decoder {
            session: None,
            active_codec: Codec::H264,
            h264_state: StreamState::default(),
            hevc_state: HevcStreamState::default(),
            av1_state: Av1StreamState::default(),
            choice,
            hevc_choice,
            av1_choice,
            display,
        })
    }

    /// Opens the first render node whose driver decodes `codec`.
    pub fn open_codec(codec: Codec) -> Result<Decoder, Error> {
        if codec == Codec::H264 {
            return Self::open();
        }
        let (display, (h264_choice, hevc_choice, av1_choice)) = open_display_matching(|display| {
            let h264 = choose_decoder(&display.capabilities(), &display.driver);
            let hevc = choose_hevc_probe(
                &display.hevc_capabilities(),
                Some(display.path.clone()),
                Some(display.driver.clone()),
            )
            .decode_main;
            let av1 = choose_av1_probe(
                &display.av1_capabilities(),
                Some(display.path.clone()),
                Some(display.driver.clone()),
            )
            .decode;
            let matches = match codec {
                Codec::H264 => h264.is_ok(),
                Codec::Hevc => hevc.is_some(),
                Codec::Av1 => av1.is_some(),
            };
            if !matches {
                return Err(Unavailable::NoH264Decode {
                    driver: format!("{} (no {} decode)", display.driver, codec.name()),
                });
            }
            let h264_choice = h264.unwrap_or(DecodeChoice {
                profile: Profile::High,
                offered: 0,
            });
            Ok((h264_choice, hevc, av1))
        })?;
        Ok(Decoder {
            session: None,
            active_codec: codec,
            h264_state: StreamState::default(),
            hevc_state: HevcStreamState::default(),
            av1_state: Av1StreamState::default(),
            choice: h264_choice,
            hevc_choice,
            av1_choice,
            display,
        })
    }

    /// Codecs supported for hardware decode on this GPU, probed from VA-API entrypoints.
    pub fn supported_codecs(&self) -> Vec<Codec> {
        let mut codecs = Vec::with_capacity(3);
        if self.choice.offered != 0 {
            codecs.push(Codec::H264);
        }
        if self.hevc_choice.is_some() {
            codecs.push(Codec::Hevc);
        }
        if self.av1_choice.is_some() {
            codecs.push(Codec::Av1);
        }
        codecs
    }

    /// Switches the active decode codec when supported on this GPU; returns `false` otherwise.
    pub fn set_codec(&mut self, codec: Codec) -> bool {
        let supported = match codec {
            Codec::H264 => self.choice.offered != 0,
            Codec::Hevc => self.hevc_choice.is_some(),
            Codec::Av1 => self.av1_choice.is_some(),
        };
        if !supported {
            return false;
        }
        if self.active_codec != codec {
            self.active_codec = codec;
            self.session = None;
            self.reset();
        }
        true
    }

    /// The highest H.264 profile this decoder takes.
    pub fn choice(&self) -> DecodeChoice {
        self.choice
    }

    /// The render node in use.
    pub fn device(&self) -> &Path {
        &self.display.path
    }

    /// The driver's vendor string.
    pub fn driver(&self) -> &str {
        &self.display.driver
    }

    /// Decodes one access unit (H.264/HEVC Annex-B or AV1 OBU temporal unit) to CPU NV12.
    pub fn decode(&mut self, access_unit: &[u8]) -> Result<Option<Nv12Picture>, Error> {
        self.decode_with_buffer(access_unit, Vec::with_capacity)
    }

    pub fn decode_with_buffer<F>(
        &mut self,
        access_unit: &[u8],
        mut alloc_nv12: F,
    ) -> Result<Option<Nv12Picture>, Error>
    where
        F: FnMut(usize) -> Vec<u8>,
    {
        match self.decode_inner(access_unit, false, &mut alloc_nv12)? {
            Some(DecodedPicture::Cpu(pic)) => Ok(Some(pic)),
            Some(DecodedPicture::Dmabuf(_)) => unreachable!("CPU decode requested"),
            None => Ok(None),
        }
    }

    /// Decodes one access unit and exports a zero-copy DMA-BUF surface when possible, falling
    /// back automatically to CPU NV12 readback.
    pub fn decode_dmabuf(&mut self, access_unit: &[u8]) -> Result<Option<DecodedPicture>, Error> {
        self.decode_dmabuf_with_buffer(access_unit, Vec::with_capacity)
    }

    pub fn decode_dmabuf_with_buffer<F>(
        &mut self,
        access_unit: &[u8],
        mut alloc_nv12: F,
    ) -> Result<Option<DecodedPicture>, Error>
    where
        F: FnMut(usize) -> Vec<u8>,
    {
        self.decode_inner(access_unit, true, &mut alloc_nv12)
    }

    /// Forgets the stream: nothing decodes until the next key frame.
    pub fn reset(&mut self) {
        self.h264_state.reset();
        self.hevc_state.reset();
        self.av1_state.reset();
        if let Some(session) = self.session.as_mut() {
            session.prime_cache.clear();
        }
    }

    fn decode_inner<F>(
        &mut self,
        access_unit: &[u8],
        prefer_dmabuf: bool,
        alloc_nv12: &mut F,
    ) -> Result<Option<DecodedPicture>, Error>
    where
        F: FnMut(usize) -> Vec<u8>,
    {
        match self.active_codec {
            Codec::H264 => self.decode_h264(access_unit, prefer_dmabuf, alloc_nv12),
            Codec::Hevc => self.decode_hevc(access_unit, prefer_dmabuf, alloc_nv12),
            Codec::Av1 => self.decode_av1(access_unit, prefer_dmabuf, alloc_nv12),
        }
    }

    fn dmabuf_extra_slots(&self) -> usize {
        if self.display.va().lib.export_surface_handle.is_some() {
            DMABUF_EXTRA_SLOTS
        } else {
            0
        }
    }

    /// Returns the open session's live `(extra_slots, pinned_mask)` regardless of whether the
    /// current call requests DMA-BUF or CPU readback, so pinned `DmabufLease` surfaces are never
    /// overwritten when toggling `prefer_dmabuf`.
    fn live_slot_budget(&self) -> (usize, u64) {
        match self.session.as_ref() {
            Some(s) => (s.extra_slots, s.pinned.load(Ordering::Acquire)),
            None => (self.dmabuf_extra_slots(), 0),
        }
    }

    fn decode_h264<F>(
        &mut self,
        access_unit: &[u8],
        prefer_dmabuf: bool,
        alloc_nv12: &mut F,
    ) -> Result<Option<DecodedPicture>, Error>
    where
        F: FnMut(usize) -> Vec<u8>,
    {
        let (extra_slots, pinned) = self.live_slot_budget();
        let plan = match self
            .h264_state
            .plan_excluding(access_unit, pinned, extra_slots)
        {
            Ok(Some(plan)) => plan,
            Ok(None) => return Ok(None),
            Err(error) => {
                // Never fall back to decoding into a surface still pinned by a live DmabufLease.
                self.h264_state.reset();
                return Err(error.into());
            }
        };
        let Some(profile) = self.choice.config_profile(plan.sequence.profile) else {
            return Err(Error::Stream(StreamError::Unsupported(
                match plan.sequence.profile {
                    Profile::High => "this GPU does not decode H.264 High",
                    _ => "this GPU does not decode H.264 Main",
                },
            )));
        };
        let coded_w = plan.sequence.width_mbs * 16;
        let coded_h = plan.sequence.height_mbs * 16;
        let req_extra = self.dmabuf_extra_slots();
        let res = (|| {
            let session = self.ensure_session(
                va_profile(profile),
                coded_w,
                coded_h,
                plan.sequence.slots,
                plan.slot,
                plan.is_new_sequence,
                req_extra,
            )?;
            session.submit_h264(&plan)?;
            let (dw, dh) = plan.sps.display_size();
            let [crop_left, _, crop_top, _] = plan.sps.crop;
            if prefer_dmabuf && session.extra_slots >= DMABUF_EXTRA_SLOTS {
                if let Some(dmabuf) =
                    session.export_dmabuf(plan.slot, dw, dh, crop_left, crop_top, plan.sps.colour)
                {
                    return Ok(DecodedPicture::Dmabuf(dmabuf));
                }
            }
            session
                .read_cpu(
                    plan.slot,
                    dw,
                    dh,
                    crop_left,
                    crop_top,
                    plan.sps.colour,
                    alloc_nv12,
                )
                .map(DecodedPicture::Cpu)
        })();
        match res {
            Ok(picture) => {
                self.h264_state.commit(plan);
                Ok(Some(picture))
            }
            Err(error) => {
                self.h264_state.reset();
                self.session = None;
                Err(error)
            }
        }
    }

    fn decode_hevc<F>(
        &mut self,
        access_unit: &[u8],
        prefer_dmabuf: bool,
        alloc_nv12: &mut F,
    ) -> Result<Option<DecodedPicture>, Error>
    where
        F: FnMut(usize) -> Vec<u8>,
    {
        let (extra_slots, pinned) = self.live_slot_budget();
        let plan = match self
            .hevc_state
            .plan_excluding(access_unit, pinned, extra_slots)
        {
            Ok(Some(plan)) => plan,
            Ok(None) => return Ok(None),
            Err(error) => {
                // Never fall back to decoding into a surface still pinned by a live DmabufLease.
                self.hevc_state.reset();
                return Err(error.into());
            }
        };
        let req_extra = self.dmabuf_extra_slots();
        let res = (|| {
            let session = self.ensure_session(
                VA_PROFILE_HEVC_MAIN,
                plan.sequence.width,
                plan.sequence.height,
                plan.sequence.slots,
                plan.slot,
                plan.is_new_sequence,
                req_extra,
            )?;
            session.submit_hevc(&plan)?;
            let (dw, dh) = plan.sps.display_size();
            let [crop_left, _, crop_top, _] = plan.sps.crop;
            if prefer_dmabuf && session.extra_slots >= DMABUF_EXTRA_SLOTS {
                if let Some(dmabuf) =
                    session.export_dmabuf(plan.slot, dw, dh, crop_left, crop_top, plan.sps.colour)
                {
                    return Ok(DecodedPicture::Dmabuf(dmabuf));
                }
            }
            session
                .read_cpu(
                    plan.slot,
                    dw,
                    dh,
                    crop_left,
                    crop_top,
                    plan.sps.colour,
                    alloc_nv12,
                )
                .map(DecodedPicture::Cpu)
        })();
        match res {
            Ok(picture) => {
                self.hevc_state.commit(plan);
                Ok(Some(picture))
            }
            Err(error) => {
                self.hevc_state.reset();
                self.session = None;
                Err(error)
            }
        }
    }

    fn decode_av1<F>(
        &mut self,
        access_unit: &[u8],
        prefer_dmabuf: bool,
        alloc_nv12: &mut F,
    ) -> Result<Option<DecodedPicture>, Error>
    where
        F: FnMut(usize) -> Vec<u8>,
    {
        let items = match split_temporal_unit(access_unit) {
            Ok(items) => items,
            Err(error) => {
                self.av1_state.reset();
                return Err(error.into());
            }
        };
        let mut output: Option<DecodedPicture> = None;
        for item in items {
            match item {
                Av1TuItem::SequenceHeader(payload) => {
                    if let Err(error) = self.av1_state.apply_sequence_header(payload) {
                        self.av1_state.reset();
                        return Err(error.into());
                    }
                }
                Av1TuItem::Frame {
                    header_payload,
                    embedded_tile_group,
                    tile_groups,
                } => {
                    let (extra_slots, pinned) = self.live_slot_budget();
                    let plan = match self.av1_state.plan_frame_excluding(
                        header_payload,
                        embedded_tile_group,
                        &tile_groups,
                        pinned,
                        extra_slots,
                    ) {
                        Ok(Some(plan)) => plan,
                        Ok(None) => continue,
                        Err(error) => {
                            // Never fall back to decoding into a surface still pinned by a live DmabufLease.
                            self.av1_state.reset();
                            return Err(error.into());
                        }
                    };
                    let coded_w = plan.sequence.width.div_ceil(8) * 8;
                    let coded_h = plan.sequence.height.div_ceil(8) * 8;
                    let req_extra = self.dmabuf_extra_slots();
                    let res = (|| -> Result<Option<DecodedPicture>, Error> {
                        let session = self.ensure_session(
                            VA_PROFILE_AV1_PROFILE0,
                            coded_w,
                            coded_h,
                            plan.sequence.slots,
                            plan.slot,
                            plan.is_new_sequence,
                            req_extra,
                        )?;
                        session.submit_av1(&plan)?;
                        if !plan.frame.show_frame {
                            return Ok(None);
                        }
                        let dw = plan.frame.width & !1;
                        let dh = plan.frame.height & !1;
                        if prefer_dmabuf && session.extra_slots >= DMABUF_EXTRA_SLOTS {
                            if let Some(dmabuf) =
                                session.export_dmabuf(plan.slot, dw, dh, 0, 0, plan.seq.colour)
                            {
                                return Ok(Some(DecodedPicture::Dmabuf(dmabuf)));
                            }
                        }
                        session
                            .read_cpu(plan.slot, dw, dh, 0, 0, plan.seq.colour, alloc_nv12)
                            .map(|pic| Some(DecodedPicture::Cpu(pic)))
                    })();
                    match res {
                        Ok(maybe_picture) => {
                            self.av1_state.commit(plan);
                            if let Some(picture) = maybe_picture {
                                output = Some(picture);
                            }
                        }
                        Err(error) => {
                            self.av1_state.reset();
                            self.session = None;
                            return Err(error);
                        }
                    }
                }
            }
        }
        Ok(output)
    }

    #[allow(clippy::too_many_arguments)]
    fn ensure_session(
        &mut self,
        va_profile: VAProfile,
        coded_width: u32,
        coded_height: u32,
        base_slots: usize,
        needed_slot: usize,
        is_new_sequence: bool,
        extra_slots: usize,
    ) -> Result<&mut Session, Error> {
        let needs_reopen = self.session.as_ref().is_none_or(|s| {
            is_new_sequence
                || s.va_profile != va_profile
                || s.coded_width != coded_width
                || s.coded_height != coded_height
                || s.surfaces.len() <= needed_slot
        });
        if needs_reopen {
            self.session = None;
            self.session = Some(Session::open(
                self.display.va(),
                va_profile,
                coded_width,
                coded_height,
                base_slots,
                extra_slots,
            )?);
        }
        Ok(self.session.as_mut().expect("session open"))
    }
}

struct CachedPrimeExport {
    coded_width: u32,
    coded_height: u32,
    objects: Vec<OwnedFd>,
    luma: DmabufPlane,
    chroma: DmabufPlane,
}

struct PrimeSurfaceCache {
    session_id: u64,
    slots: Vec<Option<CachedPrimeExport>>,
}

impl PrimeSurfaceCache {
    fn new(session_id: u64, slot_count: usize) -> Self {
        let mut slots = Vec::with_capacity(slot_count);
        slots.resize_with(slot_count, || None);
        Self { session_id, slots }
    }

    fn clear(&mut self) {
        for slot in &mut self.slots {
            *slot = None;
        }
    }

    fn reset_session(&mut self, session_id: u64, slot_count: usize) {
        self.clear();
        self.session_id = session_id;
        self.slots.clear();
        self.slots.resize_with(slot_count, || None);
    }

    fn get_or_export<F>(
        &mut self,
        session_id: u64,
        slot: usize,
        export: F,
    ) -> Option<&CachedPrimeExport>
    where
        F: FnOnce() -> Option<CachedPrimeExport>,
    {
        if self.session_id != session_id {
            self.clear();
            return None;
        }
        if slot >= self.slots.len() {
            return None;
        }
        if self.slots[slot].is_none() {
            let entry = export()?;
            self.slots[slot] = Some(entry);
        }
        self.slots[slot].as_ref()
    }
}

/// A VA-API decode session (config, context, surface pool) for one codec + resolution.
struct Session {
    session_id: u64,
    va: Va,
    va_profile: VAProfile,
    config: VAConfigID,
    context: VAContextID,
    surfaces: Vec<VASurfaceID>,
    coded_width: u32,
    coded_height: u32,
    extra_slots: usize,
    pinned: Arc<AtomicU64>,
    image: Option<Image>,
    dmabuf_unavailable: bool,
    prime_cache: PrimeSurfaceCache,
}

impl Session {
    fn open(
        va: Va,
        va_profile: VAProfile,
        coded_width: u32,
        coded_height: u32,
        base_slots: usize,
        extra_slots: usize,
    ) -> Result<Session, Error> {
        let dmabuf_unavailable = va.lib.export_surface_handle.is_none();
        let extra_slots = if dmabuf_unavailable { 0 } else { extra_slots };
        let session_id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        let mut session = Session {
            session_id,
            va,
            va_profile,
            config: VA_INVALID_ID,
            context: VA_INVALID_ID,
            surfaces: Vec::new(),
            coded_width,
            coded_height,
            extra_slots,
            pinned: Arc::new(AtomicU64::new(0)),
            image: None,
            dmabuf_unavailable,
            prime_cache: PrimeSurfaceCache::new(session_id, 0),
        };
        let mut attribute = VAConfigAttrib {
            type_: VA_CONFIG_ATTRIB_RT_FORMAT,
            value: VA_RT_FORMAT_YUV420,
        };
        let mut config = VA_INVALID_ID;
        // SAFETY: initialized display, one attribute, and a config id to fill.
        let status = unsafe {
            (va.lib.create_config)(
                va.dpy,
                va_profile,
                VA_ENTRYPOINT_VLD,
                &mut attribute,
                1,
                &mut config,
            )
        };
        va.check(status, "vaCreateConfig")?;
        session.config = config;

        let mut surfaces = vec![VA_INVALID_SURFACE; base_slots + extra_slots];
        // SAFETY: room for `surfaces.len()` surface ids.
        let status = unsafe {
            (va.lib.create_surfaces)(
                va.dpy,
                VA_RT_FORMAT_YUV420,
                coded_width,
                coded_height,
                surfaces.as_mut_ptr(),
                surfaces.len() as u32,
                std::ptr::null_mut(),
                0,
            )
        };
        va.check(status, "vaCreateSurfaces")?;
        session
            .prime_cache
            .reset_session(session_id, surfaces.len());
        session.surfaces = surfaces;

        let mut context = VA_INVALID_ID;
        // SAFETY: config and surfaces made above.
        let status = unsafe {
            (va.lib.create_context)(
                va.dpy,
                session.config,
                coded_width as c_int,
                coded_height as c_int,
                VA_PROGRESSIVE,
                session.surfaces.as_mut_ptr(),
                session.surfaces.len() as c_int,
                &mut context,
            )
        };
        va.check(status, "vaCreateContext")?;
        session.context = context;
        Ok(session)
    }

    fn execute_decode(&self, slot: usize, buffers: Vec<Buffer>) -> Result<(), Error> {
        let surface = self.surfaces[slot];
        let mut ids: Vec<VABufferID> = buffers.iter().map(|buffer: &Buffer| buffer.id).collect();
        // SAFETY: this session's context, surface, and buffers made for them.
        unsafe {
            let status = (self.va.lib.begin_picture)(self.va.dpy, self.context, surface);
            self.va.check(status, "vaBeginPicture")?;
            let status = (self.va.lib.render_picture)(
                self.va.dpy,
                self.context,
                ids.as_mut_ptr(),
                ids.len() as c_int,
            );
            self.va.check(status, "vaRenderPicture")?;
            let status = (self.va.lib.end_picture)(self.va.dpy, self.context);
            self.va.check(status, "vaEndPicture")?;
            let status = (self.va.lib.sync_surface)(self.va.dpy, surface);
            self.va.check(status, "vaSyncSurface")
        }
    }

    fn submit_h264(&mut self, plan: &PicturePlan<'_>) -> Result<(), Error> {
        let mut buffers = Vec::with_capacity(2 + 2 * plan.slices.len());
        let picture = self.h264_picture_parameters(plan);
        buffers.push(
            self.va
                .buffer(self.context, VA_PICTURE_PARAMETER_BUFFER_TYPE, &picture)?,
        );
        let matrix = VAIQMatrixBufferH264 {
            scaling_list4x4: [[16; 16]; 6],
            scaling_list8x8: [[16; 64]; 2],
            va_reserved: [0; 4],
        };
        buffers.push(
            self.va
                .buffer(self.context, VA_IQ_MATRIX_BUFFER_TYPE, &matrix)?,
        );
        for slice in &plan.slices {
            let parameters = self.h264_slice_parameters(plan, slice)?;
            buffers.push(self.va.buffer(
                self.context,
                VA_SLICE_PARAMETER_BUFFER_TYPE,
                &parameters,
            )?);
            buffers.push(self.va.bytes_buffer(
                self.context,
                VA_SLICE_DATA_BUFFER_TYPE,
                slice.unit,
            )?);
        }
        self.execute_decode(plan.slot, buffers)
    }

    fn submit_hevc(&mut self, plan: &HevcPicturePlan<'_>) -> Result<(), Error> {
        let mut buffers = Vec::with_capacity(2 + 2 * plan.slices.len());
        let sps = &plan.sps;
        let pps = &plan.pps;
        let curr_surface =
            *self
                .surfaces
                .get(plan.slot)
                .ok_or(Error::Stream(StreamError::NeedsKeyFrame(
                    "HEVC current surface slot out of range",
                )))?;
        let mut pic: VAPictureParameterBufferHEVC = zeroed();
        pic.curr_pic = VAPictureHEVC {
            picture_id: curr_surface,
            pic_order_cnt: plan.poc,
            flags: 0,
            va_reserved: [0; 4],
        };
        pic.reference_frames = [VAPictureHEVC::INVALID; 15];
        for (entry, r) in pic.reference_frames.iter_mut().zip(&plan.references) {
            let ref_surface =
                *self
                    .surfaces
                    .get(r.slot)
                    .ok_or(Error::Stream(StreamError::NeedsKeyFrame(
                        "HEVC reference surface slot out of range",
                    )))?;
            *entry = VAPictureHEVC {
                picture_id: ref_surface,
                pic_order_cnt: r.poc,
                flags: r.rps_flags
                    & (VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE | VA_PICTURE_HEVC_RPS_ST_CURR_AFTER),
                va_reserved: [0; 4],
            };
        }
        pic.pic_width_in_luma_samples = sps.width as u16;
        pic.pic_height_in_luma_samples = sps.height as u16;
        pic.pic_fields = hevc_picture_fields(sps, pps);
        pic.sps_max_dec_pic_buffering_minus1 = sps.sps_max_dec_pic_buffering_minus1;
        pic.bit_depth_luma_minus8 = sps.bit_depth_luma_minus8;
        pic.bit_depth_chroma_minus8 = sps.bit_depth_chroma_minus8;
        pic.pcm_sample_bit_depth_luma_minus1 = sps.pcm_sample_bit_depth_luma_minus1;
        pic.pcm_sample_bit_depth_chroma_minus1 = sps.pcm_sample_bit_depth_chroma_minus1;
        pic.log2_min_luma_coding_block_size_minus3 = sps.log2_min_cb_size_minus3;
        pic.log2_diff_max_min_luma_coding_block_size = sps.log2_diff_max_min_cb_size;
        pic.log2_min_transform_block_size_minus2 = sps.log2_min_tb_size_minus2;
        pic.log2_diff_max_min_transform_block_size = sps.log2_diff_max_min_tb_size;
        pic.log2_min_pcm_luma_coding_block_size_minus3 = sps.log2_min_pcm_cb_size_minus3;
        pic.log2_diff_max_min_pcm_luma_coding_block_size = sps.log2_diff_max_min_pcm_cb_size;
        pic.max_transform_hierarchy_depth_intra = sps.max_transform_hierarchy_depth_intra;
        pic.max_transform_hierarchy_depth_inter = sps.max_transform_hierarchy_depth_inter;
        pic.init_qp_minus26 = pps.init_qp_minus26;
        pic.diff_cu_qp_delta_depth = pps.diff_cu_qp_delta_depth;
        pic.pps_cb_qp_offset = pps.cb_qp_offset;
        pic.pps_cr_qp_offset = pps.cr_qp_offset;
        pic.log2_parallel_merge_level_minus2 = pps.log2_parallel_merge_level_minus2;
        pic.num_tile_columns_minus1 = pps.num_tile_columns_minus1;
        pic.num_tile_rows_minus1 = pps.num_tile_rows_minus1;
        pic.column_width_minus1 = pps.column_width_minus1;
        pic.row_height_minus1 = pps.row_height_minus1;
        pic.slice_parsing_fields = u32::from(pps.lists_modification_present)
            | (u32::from(sps.long_term_ref_pics_present) << 1)
            | (u32::from(sps.sps_temporal_mvp_enabled) << 2)
            | (u32::from(pps.cabac_init_present) << 3)
            | (u32::from(pps.output_flag_present) << 4)
            | (u32::from(pps.dependent_slice_segments_enabled) << 5)
            | (u32::from(pps.slice_chroma_qp_offsets_present) << 6)
            | (u32::from(sps.sao_enabled) << 7)
            | (u32::from(pps.deblocking_filter_override_enabled) << 8)
            | (u32::from(pps.deblocking_filter_disabled) << 9)
            | (u32::from(pps.slice_segment_header_extension_present) << 10)
            | (u32::from(plan.is_irap) << 11)
            | (u32::from(plan.is_idr) << 12)
            | (u32::from(plan.is_intra) << 13);
        pic.log2_max_pic_order_cnt_lsb_minus4 = sps.log2_max_poc_lsb_minus4;
        pic.num_short_term_ref_pic_sets = sps.st_rps.len() as u8;
        pic.num_long_term_ref_pic_sps = sps.num_long_term_ref_pics_sps;
        pic.num_ref_idx_l0_default_active_minus1 = pps.num_ref_idx_l0_default_active_minus1;
        pic.num_ref_idx_l1_default_active_minus1 = pps.num_ref_idx_l1_default_active_minus1;
        pic.pps_beta_offset_div2 = pps.beta_offset_div2;
        pic.pps_tc_offset_div2 = pps.tc_offset_div2;
        pic.num_extra_slice_header_bits = pps.num_extra_slice_header_bits;
        pic.st_rps_bits = plan.st_rps_bits;
        buffers.push(
            self.va
                .buffer(self.context, VA_PICTURE_PARAMETER_BUFFER_TYPE, &pic)?,
        );
        if sps.scaling_list_enabled {
            let iq = hevc_default_iq_matrix();
            buffers.push(
                self.va
                    .buffer(self.context, VA_IQ_MATRIX_BUFFER_TYPE, &iq)?,
            );
        }

        let last_idx = plan.slices.len().saturating_sub(1);
        for (idx, slice) in plan.slices.iter().enumerate() {
            let h = &slice.header;
            let mut sp: VASliceParameterBufferHEVC = zeroed();
            sp.slice_data_size = u32::try_from(slice.unit.len())
                .map_err(|_| Error::Invalid("HEVC slice larger than 4 GiB"))?;
            sp.slice_data_offset = 0;
            sp.slice_data_flag = VA_SLICE_DATA_FLAG_ALL;
            sp.slice_data_byte_offset = h.slice_data_byte_offset;
            sp.slice_segment_address = h.slice_segment_address;
            sp.ref_pic_list = slice.ref_pic_list;
            sp.long_slice_flags = u32::from(idx == last_idx)
                | (u32::from(h.dependent_slice_segment) << 1)
                | (u32::from(h.slice_type) << 2)
                | (u32::from(h.slice_sao_luma_flag) << 6)
                | (u32::from(h.slice_sao_chroma_flag) << 7)
                | (u32::from(h.mvd_l1_zero_flag) << 8)
                | (u32::from(h.cabac_init_flag) << 9)
                | (u32::from(h.slice_temporal_mvp_enabled) << 10)
                | (u32::from(h.slice_deblocking_filter_disabled) << 11)
                | (u32::from(h.collocated_from_l0_flag) << 12)
                | (u32::from(h.slice_loop_filter_across_slices_enabled) << 13);
            sp.collocated_ref_idx = h.collocated_ref_idx;
            sp.num_ref_idx_l0_active_minus1 = h.num_ref_idx_l0_active_minus1;
            sp.num_ref_idx_l1_active_minus1 = h.num_ref_idx_l1_active_minus1;
            sp.slice_qp_delta = h.slice_qp_delta;
            sp.slice_cb_qp_offset = h.slice_cb_qp_offset;
            sp.slice_cr_qp_offset = h.slice_cr_qp_offset;
            sp.slice_beta_offset_div2 = h.slice_beta_offset_div2;
            sp.slice_tc_offset_div2 = h.slice_tc_offset_div2;
            sp.five_minus_max_num_merge_cand = h.five_minus_max_num_merge_cand;
            sp.slice_data_num_emu_prevn_bytes = h.slice_data_num_emu_prevn_bytes as u16;
            buffers.push(
                self.va
                    .buffer(self.context, VA_SLICE_PARAMETER_BUFFER_TYPE, &sp)?,
            );
            buffers.push(self.va.bytes_buffer(
                self.context,
                VA_SLICE_DATA_BUFFER_TYPE,
                slice.unit,
            )?);
        }
        self.execute_decode(plan.slot, buffers)
    }

    fn submit_av1(&mut self, plan: &Av1PicturePlan<'_>) -> Result<(), Error> {
        let seq = &plan.seq;
        let fh = &plan.frame;
        let curr_surface =
            *self
                .surfaces
                .get(plan.slot)
                .ok_or(Error::Stream(StreamError::NeedsKeyFrame(
                    "AV1 current surface slot out of range",
                )))?;
        let mut buffers = Vec::with_capacity(1 + 2 * plan.tile_groups.len());
        let mut pic: VADecPictureParameterBufferAV1 = zeroed();
        pic.profile = seq.profile;
        pic.order_hint_bits_minus_1 = seq.order_hint_bits_minus_1;
        pic.bit_depth_idx = 0; // 8-bit
        pic.matrix_coefficients = seq.colour.matrix;
        pic.seq_info_fields = av1_seq_info_fields(seq);
        pic.current_frame = curr_surface;
        pic.current_display_picture = curr_surface;
        pic.frame_width_minus1 = (fh.width - 1) as u16;
        pic.frame_height_minus1 = (fh.height - 1) as u16;
        pic.ref_frame_map = [VA_INVALID_SURFACE; 8];
        for (dst, slot_opt) in pic.ref_frame_map.iter_mut().zip(plan.ref_slots) {
            if let Some(slot) = slot_opt {
                *dst =
                    *self
                        .surfaces
                        .get(slot)
                        .ok_or(Error::Stream(StreamError::NeedsKeyFrame(
                            "AV1 reference surface slot out of range",
                        )))?;
            }
        }
        pic.ref_frame_idx = fh.ref_frame_idx;
        pic.primary_ref_frame = fh.primary_ref_frame;
        pic.order_hint = fh.order_hint;
        pic.tile_cols = fh.tile_cols;
        pic.tile_rows = fh.tile_rows;
        pic.width_in_sbs_minus_1 = fh.width_in_sbs_minus_1;
        pic.height_in_sbs_minus_1 = fh.height_in_sbs_minus_1;
        let total_tiles: usize = plan.tile_groups.iter().map(|tg| tg.tiles.len()).sum();
        pic.tile_count_minus_1 = u16::try_from(total_tiles.saturating_sub(1))
            .map_err(|_| Error::Stream(StreamError::NeedsKeyFrame("AV1 tile count exceeds u16")))?;
        pic.context_update_tile_id = fh.context_update_tile_id;
        pic.pic_info_fields = u32::from(fh.frame_type)
            | (u32::from(fh.show_frame) << 2)
            | (u32::from(fh.showable_frame) << 3)
            | (u32::from(fh.error_resilient_mode) << 4)
            | (u32::from(fh.disable_cdf_update) << 5)
            | (u32::from(fh.allow_screen_content_tools) << 6)
            | (u32::from(fh.force_integer_mv) << 7)
            | (u32::from(fh.allow_intrabc) << 8)
            | (u32::from(fh.allow_high_precision_mv) << 10)
            | (u32::from(fh.is_motion_mode_switchable) << 11)
            | (u32::from(fh.use_ref_frame_mvs) << 12)
            | (u32::from(fh.disable_frame_end_update_cdf) << 13)
            | (u32::from(fh.uniform_tile_spacing) << 14)
            | (u32::from(fh.allow_warped_motion) << 15);
        pic.superres_scale_denominator = 8;
        pic.interp_filter = fh.interp_filter;
        pic.filter_level = fh.filter_level;
        pic.filter_level_u = fh.filter_level_u;
        pic.filter_level_v = fh.filter_level_v;
        pic.loop_filter_info_fields = fh.sharpness_level
            | (u8::from(fh.mode_ref_delta_enabled) << 3)
            | (u8::from(fh.mode_ref_delta_update) << 4);
        pic.ref_deltas = fh.ref_deltas;
        pic.mode_deltas = fh.mode_deltas;
        pic.base_qindex = fh.base_q_idx;
        pic.y_dc_delta_q = fh.y_dc_delta_q;
        pic.u_dc_delta_q = fh.u_dc_delta_q;
        pic.u_ac_delta_q = fh.u_ac_delta_q;
        pic.v_dc_delta_q = fh.v_dc_delta_q;
        pic.v_ac_delta_q = fh.v_ac_delta_q;
        pic.qmatrix_fields = u16::from(fh.using_qmatrix)
            | (u16::from(fh.qm_y) << 1)
            | (u16::from(fh.qm_u) << 5)
            | (u16::from(fh.qm_v) << 9);
        pic.mode_control_fields = av1_mode_control_fields(fh);
        pic.cdef_damping_minus_3 = fh.cdef_damping_minus_3;
        pic.cdef_bits = fh.cdef_bits;
        pic.cdef_y_strengths = fh.cdef_y_strengths;
        pic.cdef_uv_strengths = fh.cdef_uv_strengths;
        pic.loop_restoration_fields = fh.loop_restoration_fields;
        buffers.push(
            self.va
                .buffer(self.context, VA_PICTURE_PARAMETER_BUFFER_TYPE, &pic)?,
        );

        for group in &plan.tile_groups {
            let params: Vec<VASliceParameterBufferAV1> = group
                .tiles
                .iter()
                .map(|tile| VASliceParameterBufferAV1 {
                    slice_data_size: tile.data_size,
                    slice_data_offset: tile.data_offset,
                    slice_data_flag: VA_SLICE_DATA_FLAG_ALL,
                    tile_row: tile.tile_row,
                    tile_column: tile.tile_column,
                    tg_start: group.tg_start,
                    tg_end: group.tg_end,
                    anchor_frame_idx: 0,
                    tile_idx_in_tile_list: 0,
                    va_reserved: [0; 4],
                })
                .collect();
            buffers.push(self.va.slice_buffer(
                self.context,
                VA_SLICE_PARAMETER_BUFFER_TYPE,
                &params,
            )?);
            buffers.push(self.va.bytes_buffer(
                self.context,
                VA_SLICE_DATA_BUFFER_TYPE,
                group.data,
            )?);
        }
        self.execute_decode(plan.slot, buffers)
    }

    fn h264_picture(&self, reference: &Reference) -> VAPictureH264 {
        VAPictureH264 {
            picture_id: self.surfaces[reference.slot],
            frame_idx: reference.frame_idx,
            flags: if reference.long_term {
                VA_PICTURE_H264_LONG_TERM_REFERENCE
            } else {
                VA_PICTURE_H264_SHORT_TERM_REFERENCE
            },
            top_field_order_cnt: reference.top_poc,
            bottom_field_order_cnt: reference.bottom_poc,
            va_reserved: [0; 4],
        }
    }

    fn h264_picture_parameters(&self, plan: &PicturePlan<'_>) -> VAPictureParameterBufferH264 {
        let (sps, pps) = (&plan.sps, &plan.pps);
        let mut picture: VAPictureParameterBufferH264 = zeroed();
        picture.curr_pic = VAPictureH264 {
            picture_id: self.surfaces[plan.slot],
            frame_idx: plan.long_term.unwrap_or(plan.frame_num),
            flags: match (plan.is_reference, plan.long_term) {
                (false, _) => 0,
                (true, None) => VA_PICTURE_H264_SHORT_TERM_REFERENCE,
                (true, Some(_)) => VA_PICTURE_H264_LONG_TERM_REFERENCE,
            },
            top_field_order_cnt: plan.top_poc,
            bottom_field_order_cnt: plan.bottom_poc,
            va_reserved: [0; 4],
        };
        picture.reference_frames = [VAPictureH264::INVALID; 16];
        for (entry, reference) in picture.reference_frames.iter_mut().zip(&plan.references) {
            *entry = self.h264_picture(reference);
        }
        picture.picture_width_in_mbs_minus1 = (sps.width_mbs - 1) as u16;
        picture.picture_height_in_mbs_minus1 = (sps.height_mbs - 1) as u16;
        picture.num_ref_frames = sps.max_num_ref_frames;
        picture.seq_fields = sequence_fields(sps);
        picture.pic_init_qp_minus26 = pps.pic_init_qp_minus26;
        picture.pic_init_qs_minus26 = pps.pic_init_qs_minus26;
        picture.chroma_qp_index_offset = pps.chroma_qp_index_offset;
        picture.second_chroma_qp_index_offset = pps.second_chroma_qp_index_offset;
        picture.pic_fields = picture_fields(pps, plan.is_reference);
        picture.frame_num = plan.frame_num as u16;
        picture
    }

    fn h264_slice_parameters(
        &self,
        plan: &PicturePlan<'_>,
        slice: &SlicePlan<'_>,
    ) -> Result<VASliceParameterBufferH264, Error> {
        let header = &slice.header;
        let mut parameters: VASliceParameterBufferH264 = zeroed();
        parameters.slice_data_size = u32::try_from(slice.unit.len())
            .map_err(|_| Error::Invalid("a slice is larger than 4 GiB"))?;
        parameters.slice_data_flag = VA_SLICE_DATA_FLAG_ALL;
        parameters.slice_data_bit_offset = u16::try_from(header.data_bit_offset)
            .map_err(|_| Error::Stream(StreamError::NeedsKeyFrame("a slice header is too long")))?;
        parameters.first_mb_in_slice = u16::try_from(header.first_mb).map_err(|_| {
            Error::Stream(StreamError::Unsupported(
                "a slice starting past macroblock 65 535, which VA-API cannot describe",
            ))
        })?;
        parameters.slice_type = header.slice_type % 5;
        parameters.num_ref_idx_l0_active_minus1 = match header.kind {
            SliceKind::P => header.num_ref_idx_l0_active_minus1,
            SliceKind::I => 0,
        };
        parameters.cabac_init_idc = header.cabac_init_idc;
        parameters.slice_qp_delta = header.qp_delta;
        parameters.disable_deblocking_filter_idc = header.disable_deblocking_filter_idc;
        parameters.slice_alpha_c0_offset_div2 = header.alpha_offset_div2;
        parameters.slice_beta_offset_div2 = header.beta_offset_div2;
        parameters.ref_pic_list0 = [VAPictureH264::INVALID; 32];
        parameters.ref_pic_list1 = [VAPictureH264::INVALID; 32];
        for (entry, reference) in parameters.ref_pic_list0.iter_mut().zip(&slice.list0) {
            *entry = self.h264_picture(reference);
        }
        if let (Some(table), true) = (&header.weights, plan.pps.weighted_pred) {
            parameters.luma_log2_weight_denom = table.luma_log2_denom;
            parameters.chroma_log2_weight_denom = table.chroma_log2_denom;
            parameters.luma_weight_l0_flag = u8::from(table.l0.iter().any(|w| w.luma.is_some()));
            parameters.chroma_weight_l0_flag =
                u8::from(table.l0.iter().any(|w| w.chroma.is_some()));
            let luma_default = 1i16 << table.luma_log2_denom;
            let chroma_default = 1i16 << table.chroma_log2_denom;
            for (index, weights) in table.l0.iter().enumerate() {
                let (weight, offset) = weights.luma.unwrap_or((luma_default, 0));
                parameters.luma_weight_l0[index] = weight;
                parameters.luma_offset_l0[index] = offset;
                let chroma = weights.chroma.unwrap_or([(chroma_default, 0); 2]);
                for (component, (weight, offset)) in chroma.into_iter().enumerate() {
                    parameters.chroma_weight_l0[index][component] = weight;
                    parameters.chroma_offset_l0[index][component] = offset;
                }
            }
        }
        Ok(parameters)
    }

    fn export_dmabuf(
        &mut self,
        slot: usize,
        display_width: u32,
        display_height: u32,
        crop_left: u32,
        crop_top: u32,
        colour: Colour,
    ) -> Option<DmabufPicture> {
        if self.dmabuf_unavailable || slot >= self.surfaces.len() {
            return None;
        }
        let export_fn = self.va.lib.export_surface_handle?;
        let dpy = self.va.dpy;
        let surface = self.surfaces[slot];
        let mut mark_unavailable = false;
        let cached = self.prime_cache.get_or_export(self.session_id, slot, || {
            let mut desc: VADRMPRIMESurfaceDescriptor = zeroed();
            let status = unsafe {
                export_fn(
                    dpy,
                    surface,
                    VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2,
                    VA_EXPORT_SURFACE_READ_ONLY | VA_EXPORT_SURFACE_SEPARATE_LAYERS,
                    (&mut desc as *mut VADRMPRIMESurfaceDescriptor).cast(),
                )
            };
            if status != VA_STATUS_SUCCESS {
                mark_unavailable = true;
                return None;
            }
            let count_valid = (1..=desc.objects.len() as u32).contains(&desc.num_objects);
            let num_objects = (desc.num_objects as usize).min(desc.objects.len());
            let mut objects = Vec::with_capacity(num_objects);
            let mut raw_fds = [0i32; 4];
            let mut raw_len = 0usize;
            let mut modifiers = [0u64; 4];
            let mut had_bad_fd = false;
            for (i, obj) in desc.objects[..num_objects].iter().enumerate() {
                if obj.fd < 0 || raw_fds[..raw_len].contains(&obj.fd) {
                    had_bad_fd = true;
                    continue;
                }
                raw_fds[raw_len] = obj.fd;
                raw_len += 1;
                objects.push(unsafe { OwnedFd::from_raw_fd(obj.fd) });
                modifiers[i] = obj.drm_format_modifier;
            }
            if !count_valid || had_bad_fd {
                mark_unavailable = true;
                return None;
            }
            let valid_header = desc.fourcc == VA_FOURCC_NV12
                && desc.width > 0
                && desc.height > 0
                && desc.num_layers == 2
                && !objects.is_empty();
            if !valid_header {
                mark_unavailable = true;
                return None;
            }
            let y_layer = &desc.layers[0];
            let uv_layer = &desc.layers[1];
            let y_obj = y_layer.object_index[0] as usize;
            let uv_obj = uv_layer.object_index[0] as usize;
            let valid_layers = y_layer.drm_format == DRM_FORMAT_R8
                && uv_layer.drm_format == DRM_FORMAT_GR88
                && y_layer.num_planes == 1
                && uv_layer.num_planes == 1
                && y_obj < objects.len()
                && uv_obj < objects.len()
                && y_layer.pitch[0] > 0
                && uv_layer.pitch[0] > 0;
            if !valid_layers {
                mark_unavailable = true;
                return None;
            }
            Some(CachedPrimeExport {
                coded_width: desc.width,
                coded_height: desc.height,
                objects,
                luma: DmabufPlane {
                    object_index: y_obj,
                    drm_format: y_layer.drm_format,
                    offset: y_layer.offset[0],
                    pitch: y_layer.pitch[0],
                    modifier: modifiers[y_obj],
                },
                chroma: DmabufPlane {
                    object_index: uv_obj,
                    drm_format: uv_layer.drm_format,
                    offset: uv_layer.offset[0],
                    pitch: uv_layer.pitch[0],
                    modifier: modifiers[uv_obj],
                },
            })
        });
        if mark_unavailable {
            self.dmabuf_unavailable = true;
            return None;
        }
        let cached = cached?;
        let crop_fits = crop_left
            .checked_add(display_width)
            .is_some_and(|right| right <= cached.coded_width)
            && crop_top
                .checked_add(display_height)
                .is_some_and(|bottom| bottom <= cached.coded_height);
        if !crop_fits {
            self.dmabuf_unavailable = true;
            return None;
        }
        let mut objects = Vec::with_capacity(cached.objects.len());
        for fd in &cached.objects {
            let Ok(dup) = fd.try_clone() else {
                return None;
            };
            objects.push(dup);
        }
        let coded_width = cached.coded_width;
        let coded_height = cached.coded_height;
        let luma = cached.luma;
        let chroma = cached.chroma;
        if slot < 64 {
            self.pinned.fetch_or(1u64 << slot, Ordering::AcqRel);
        }
        let lease = Arc::new(DmabufLease {
            pinned: Arc::clone(&self.pinned),
            slot,
        });
        Some(DmabufPicture {
            session_id: self.session_id,
            surface_slot: slot,
            width: display_width,
            height: display_height,
            coded_width,
            coded_height,
            crop_left,
            crop_top,
            objects,
            luma,
            chroma,
            colour,
            lease,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn read_cpu<F>(
        &mut self,
        slot: usize,
        display_width: u32,
        display_height: u32,
        crop_left: u32,
        crop_top: u32,
        colour: Colour,
        alloc_nv12: &mut F,
    ) -> Result<Nv12Picture, Error>
    where
        F: FnMut(usize) -> Vec<u8>,
    {
        let surface = self.surfaces[slot];
        let (width, height) = (self.coded_width, self.coded_height);
        let derived = Image::derive(self.va, surface);
        let image = match &derived {
            Some(image) => image,
            None => {
                if self.image.is_none() {
                    self.image = Some(Image::create(self.va, width, height)?);
                }
                let image = self.image.as_ref().expect("image created");
                // SAFETY: decoded surface of this session and image of the same size.
                let status = unsafe {
                    (self.va.lib.get_image)(
                        self.va.dpy,
                        surface,
                        0,
                        0,
                        width,
                        height,
                        image.image.image_id,
                    )
                };
                self.va.check(status, "vaGetImage")?;
                image
            }
        };
        let crop = Crop {
            left: crop_left as usize,
            top: crop_top as usize,
            width: display_width as usize,
            height: display_height as usize,
        };
        let data = image
            .with_bytes(|bytes| copy_cropped_with(&image.image, bytes, &crop, alloc_nv12))??;
        Ok(Nv12Picture {
            width: display_width,
            height: display_height,
            data,
            colour,
        })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.prime_cache.clear();
        self.image = None;
        // SAFETY: ids this session made, each given back once; invalid ones were never made.
        unsafe {
            if self.context != VA_INVALID_ID {
                (self.va.lib.destroy_context)(self.va.dpy, self.context);
            }
            if !self.surfaces.is_empty() {
                (self.va.lib.destroy_surfaces)(
                    self.va.dpy,
                    self.surfaces.as_mut_ptr(),
                    self.surfaces.len() as c_int,
                );
            }
            if self.config != VA_INVALID_ID {
                (self.va.lib.destroy_config)(self.va.dpy, self.config);
            }
        }
    }
}

struct Crop {
    left: usize,
    top: usize,
    width: usize,
    height: usize,
}

fn sequence_fields(sps: &Sps) -> u32 {
    1 | (u32::from(sps.gaps_allowed) << 3)
        | (1 << 4)
        | (u32::from(sps.direct_8x8_inference) << 6)
        | (u32::from(sps.level_idc >= 31) << 7)
        | (u32::from(sps.log2_max_frame_num - 4) << 8)
        | (u32::from(sps.poc_type) << 12)
        | (u32::from(sps.log2_max_poc_lsb.saturating_sub(4)) << 14)
}

fn picture_fields(pps: &Pps, is_reference: bool) -> u32 {
    u32::from(pps.cabac)
        | (u32::from(pps.weighted_pred) << 1)
        | (u32::from(pps.weighted_bipred_idc) << 2)
        | (u32::from(pps.transform_8x8) << 4)
        | (u32::from(pps.constrained_intra_pred) << 6)
        | (u32::from(pps.bottom_field_pic_order_in_frame_present) << 7)
        | (u32::from(pps.deblocking_filter_control_present) << 8)
        | (u32::from(pps.redundant_pic_cnt_present) << 9)
        | (u32::from(is_reference) << 10)
}

#[cfg(test)]
fn copy_cropped(layout: &VAImage, bytes: &[u8], crop: &Crop) -> Result<Vec<u8>, Error> {
    copy_cropped_with(layout, bytes, crop, &mut Vec::with_capacity)
}

fn copy_cropped_with<F>(
    layout: &VAImage,
    bytes: &[u8],
    crop: &Crop,
    alloc_nv12: &mut F,
) -> Result<Vec<u8>, Error>
where
    F: FnMut(usize) -> Vec<u8>,
{
    let (y_offset, uv_offset) = (layout.offsets[0] as usize, layout.offsets[1] as usize);
    let (y_pitch, uv_pitch) = (layout.pitches[0] as usize, layout.pitches[1] as usize);
    let too_small = || Error::Driver("an NV12 image is smaller than its picture");
    let right = crop.left.checked_add(crop.width).ok_or_else(too_small)?;
    let bottom = crop.top.checked_add(crop.height).ok_or_else(too_small)?;
    let y_end = y_pitch
        .checked_mul(bottom)
        .and_then(|n| y_offset.checked_add(n))
        .ok_or_else(too_small)?;
    let uv_end = uv_pitch
        .checked_mul(bottom / 2)
        .and_then(|n| uv_offset.checked_add(n))
        .ok_or_else(too_small)?;
    let fits = right <= y_pitch
        && right <= uv_pitch
        && bottom <= usize::from(layout.height)
        && y_end <= bytes.len()
        && uv_end <= bytes.len();
    if !fits {
        return Err(too_small());
    }
    let capacity = crop
        .width
        .checked_mul(crop.height)
        .and_then(|n| n.checked_mul(3))
        .map(|n| n / 2)
        .ok_or_else(too_small)?;
    let mut data = alloc_nv12(capacity);
    data.clear();
    if data.capacity() < capacity {
        data.reserve(capacity);
    }
    for row in crop.top..bottom {
        let start = y_offset + row * y_pitch + crop.left;
        data.extend_from_slice(&bytes[start..start + crop.width]);
    }
    for row in crop.top / 2..bottom / 2 {
        let start = uv_offset + row * uv_pitch + crop.left;
        data.extend_from_slice(&bytes[start..start + crop.width]);
    }
    Ok(data)
}

/// `VADecPictureParameterBufferAV1::seq_info_fields.fields` (`va/va_dec_av1.h`, LSB first).
/// Note `chroma_sample_position` is 1 bit at bit 14, followed by `film_grain_params_present`
/// at bit 15.
fn av1_seq_info_fields(seq: &crate::av1::Av1SequenceHeader) -> u32 {
    (u32::from(seq.use_128x128_superblock) << 1)
        | (u32::from(seq.enable_filter_intra) << 2)
        | (u32::from(seq.enable_intra_edge_filter) << 3)
        | (u32::from(seq.enable_interintra_compound) << 4)
        | (u32::from(seq.enable_masked_compound) << 5)
        | (u32::from(seq.enable_dual_filter) << 6)
        | (u32::from(seq.enable_order_hint) << 7)
        | (u32::from(seq.enable_jnt_comp) << 8)
        | (u32::from(seq.enable_cdef) << 9)
        | (u32::from(seq.mono_chrome) << 10)
        | (u32::from(seq.colour.full_range) << 11)
        | (u32::from(seq.subsampling_x) << 12)
        | (u32::from(seq.subsampling_y) << 13)
        | ((u32::from(seq.chroma_sample_position) & 1) << 14)
        | (u32::from(seq.film_grain_params_present) << 15)
}

/// `VADecPictureParameterBufferAV1::mode_control_fields.bits` (`va/va_dec_av1.h`, LSB first).
fn av1_mode_control_fields(fh: &crate::av1::Av1FrameHeader) -> u32 {
    u32::from(fh.delta_q_present)
        | ((u32::from(fh.delta_q_res) & 0x3) << 1)
        | (u32::from(fh.delta_lf_present) << 3)
        | ((u32::from(fh.delta_lf_res) & 0x3) << 4)
        | (u32::from(fh.delta_lf_multi) << 6)
        | ((u32::from(fh.tx_mode) & 0x3) << 7)
        | (u32::from(fh.reference_select) << 9)
        | (u32::from(fh.reduced_tx_set) << 10)
        | (u32::from(fh.skip_mode_present) << 11)
}

/// Default HEVC scaling lists (ITU-T H.265 Table 7-6) in raster scan order as required by
/// `VAIQMatrixBufferHEVC` (`va/va_dec_hevc.h`) when `scaling_list_enabled_flag == 1`.
fn hevc_default_iq_matrix() -> VAIQMatrixBufferHEVC {
    const INTRA_8X8: [u8; 64] = [
        16, 16, 16, 16, 17, 18, 21, 24, 16, 16, 16, 16, 17, 19, 22, 25, 16, 16, 17, 18, 20, 22, 25,
        29, 16, 16, 18, 21, 24, 27, 31, 36, 17, 17, 20, 24, 30, 35, 41, 47, 18, 19, 22, 27, 35, 44,
        54, 65, 21, 22, 25, 31, 41, 54, 70, 88, 24, 25, 29, 36, 47, 65, 88, 115,
    ];
    const INTER_8X8: [u8; 64] = [
        16, 16, 16, 16, 17, 18, 20, 24, 16, 16, 16, 17, 18, 20, 24, 25, 16, 16, 17, 18, 20, 24, 25,
        28, 16, 17, 18, 20, 24, 25, 28, 33, 17, 18, 20, 24, 25, 28, 33, 41, 18, 20, 24, 25, 28, 33,
        41, 54, 20, 24, 25, 28, 33, 41, 54, 71, 24, 25, 28, 33, 41, 54, 71, 91,
    ];
    let six = [
        INTRA_8X8, INTRA_8X8, INTRA_8X8, INTER_8X8, INTER_8X8, INTER_8X8,
    ];
    VAIQMatrixBufferHEVC {
        scaling_list_4x4: [[16; 16]; 6],
        scaling_list_8x8: six,
        scaling_list_16x16: six,
        scaling_list_32x32: [INTRA_8X8, INTER_8X8],
        scaling_list_dc_16x16: [16; 6],
        scaling_list_dc_32x32: [16; 2],
        va_reserved: [0; 4],
    }
}

/// `VAPictureParameterBufferHEVC::pic_fields.bits` (`va/va_dec_hevc.h`, LSB first).
fn hevc_picture_fields(sps: &crate::hevc::HevcSps, pps: &crate::hevc::HevcPps) -> u32 {
    u32::from(sps.chroma_format_idc & 0x3)
        | (u32::from(sps.pcm_enabled) << 3)
        | (u32::from(sps.scaling_list_enabled) << 4)
        | (u32::from(pps.transform_skip_enabled) << 5)
        | (u32::from(sps.amp_enabled) << 6)
        | (u32::from(sps.strong_intra_smoothing_enabled) << 7)
        | (u32::from(pps.sign_data_hiding_enabled) << 8)
        | (u32::from(pps.constrained_intra_pred) << 9)
        | (u32::from(pps.cu_qp_delta_enabled) << 10)
        | (u32::from(pps.weighted_pred) << 11)
        | (u32::from(pps.weighted_bipred) << 12)
        | (u32::from(pps.transquant_bypass_enabled) << 13)
        | (u32::from(pps.tiles_enabled) << 14)
        | (u32::from(pps.entropy_coding_sync_enabled) << 15)
        | (u32::from(pps.loop_filter_across_slices_enabled) << 16)
        | (u32::from(pps.loop_filter_across_tiles_enabled) << 17)
        | (u32::from(sps.pcm_loop_filter_disabled) << 18)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nv12::Colour;
    use crate::va::pack_bitfields;

    fn sps(is_set: bool) -> Sps {
        Sps {
            id: 0,
            profile_idc: 100,
            constraint_flags: 0,
            level_idc: if is_set { 31 } else { 30 },
            log2_max_frame_num: if is_set { 4 + 9 } else { 4 },
            poc_type: if is_set { 0 } else { 2 },
            log2_max_poc_lsb: if is_set { 4 + 5 } else { 0 },
            max_num_ref_frames: 1,
            gaps_allowed: is_set,
            width_mbs: 1,
            height_mbs: 1,
            direct_8x8_inference: is_set,
            crop: [0; 4],
            colour: Colour::UNTAGGED,
        }
    }

    fn pps(is_set: bool) -> Pps {
        Pps {
            id: 0,
            sps_id: 0,
            cabac: is_set,
            bottom_field_pic_order_in_frame_present: !is_set,
            num_ref_idx_l0_default_minus1: 0,
            num_ref_idx_l1_default_minus1: 0,
            weighted_pred: is_set,
            weighted_bipred_idc: if is_set { 2 } else { 1 },
            pic_init_qp_minus26: 0,
            pic_init_qs_minus26: 0,
            chroma_qp_index_offset: 0,
            deblocking_filter_control_present: is_set,
            constrained_intra_pred: !is_set,
            redundant_pic_cnt_present: is_set,
            transform_8x8: !is_set,
            second_chroma_qp_index_offset: 0,
        }
    }

    #[test]
    fn picture_parameter_bitfields_sit_where_va_h_declares_them() {
        let bit = u32::from;
        for is_set in [true, false] {
            let sps = sps(is_set);
            let expected = pack_bitfields(&[
                (2, 1),
                (1, 0),
                (1, bit(sps.gaps_allowed)),
                (1, 1),
                (1, 0),
                (1, bit(sps.direct_8x8_inference)),
                (1, bit(is_set)),
                (4, u32::from(sps.log2_max_frame_num) - 4),
                (2, u32::from(sps.poc_type)),
                (4, if is_set { 5 } else { 0 }),
                (1, 0),
            ]);
            assert_eq!(sequence_fields(&sps), expected, "{is_set}");

            let pps = pps(is_set);
            let expected = pack_bitfields(&[
                (1, bit(pps.cabac)),
                (1, bit(pps.weighted_pred)),
                (2, u32::from(pps.weighted_bipred_idc)),
                (1, bit(pps.transform_8x8)),
                (1, 0),
                (1, bit(pps.constrained_intra_pred)),
                (1, bit(pps.bottom_field_pic_order_in_frame_present)),
                (1, bit(pps.deblocking_filter_control_present)),
                (1, bit(pps.redundant_pic_cnt_present)),
                (1, bit(is_set)),
            ]);
            assert_eq!(picture_fields(&pps, is_set), expected, "{is_set}");
        }
    }

    #[test]
    fn hevc_pic_fields_sit_where_va_dec_hevc_h_declares_them() {
        let bit = u32::from;
        for is_set in [true, false] {
            let sps = crate::hevc::HevcSps {
                id: 0,
                width: 64,
                height: 64,
                chroma_format_idc: 1,
                bit_depth_luma_minus8: 0,
                bit_depth_chroma_minus8: 0,
                log2_max_poc_lsb_minus4: 4,
                sps_max_dec_pic_buffering_minus1: 1,
                log2_min_cb_size_minus3: 0,
                log2_diff_max_min_cb_size: 2,
                log2_min_tb_size_minus2: 0,
                log2_diff_max_min_tb_size: 2,
                max_transform_hierarchy_depth_inter: 0,
                max_transform_hierarchy_depth_intra: 0,
                scaling_list_enabled: is_set,
                amp_enabled: !is_set,
                sao_enabled: is_set,
                pcm_enabled: is_set,
                pcm_sample_bit_depth_luma_minus1: 0,
                pcm_sample_bit_depth_chroma_minus1: 0,
                log2_min_pcm_cb_size_minus3: 0,
                log2_diff_max_min_pcm_cb_size: 0,
                pcm_loop_filter_disabled: !is_set,
                st_rps: Vec::new(),
                long_term_ref_pics_present: false,
                num_long_term_ref_pics_sps: 0,
                sps_temporal_mvp_enabled: false,
                strong_intra_smoothing_enabled: is_set,
                crop: [0; 4],
                colour: crate::nv12::Colour::UNTAGGED,
            };
            let pps = crate::hevc::HevcPps {
                id: 0,
                sps_id: 0,
                dependent_slice_segments_enabled: false,
                output_flag_present: false,
                num_extra_slice_header_bits: 0,
                sign_data_hiding_enabled: !is_set,
                cabac_init_present: false,
                num_ref_idx_l0_default_active_minus1: 0,
                num_ref_idx_l1_default_active_minus1: 0,
                init_qp_minus26: 0,
                constrained_intra_pred: is_set,
                transform_skip_enabled: is_set,
                cu_qp_delta_enabled: !is_set,
                diff_cu_qp_delta_depth: 0,
                cb_qp_offset: 0,
                cr_qp_offset: 0,
                slice_chroma_qp_offsets_present: false,
                weighted_pred: is_set,
                weighted_bipred: !is_set,
                transquant_bypass_enabled: is_set,
                tiles_enabled: !is_set,
                entropy_coding_sync_enabled: is_set,
                num_tile_columns_minus1: 0,
                num_tile_rows_minus1: 0,
                uniform_spacing: true,
                column_width_minus1: [0; 19],
                row_height_minus1: [0; 21],
                loop_filter_across_tiles_enabled: is_set,
                loop_filter_across_slices_enabled: !is_set,
                deblocking_filter_override_enabled: false,
                deblocking_filter_disabled: false,
                beta_offset_div2: 0,
                tc_offset_div2: 0,
                lists_modification_present: false,
                log2_parallel_merge_level_minus2: 0,
                slice_segment_header_extension_present: false,
            };
            let expected = pack_bitfields(&[
                (2, u32::from(sps.chroma_format_idc)),
                (1, 0),
                (1, bit(sps.pcm_enabled)),
                (1, bit(sps.scaling_list_enabled)),
                (1, bit(pps.transform_skip_enabled)),
                (1, bit(sps.amp_enabled)),
                (1, bit(sps.strong_intra_smoothing_enabled)),
                (1, bit(pps.sign_data_hiding_enabled)),
                (1, bit(pps.constrained_intra_pred)),
                (1, bit(pps.cu_qp_delta_enabled)),
                (1, bit(pps.weighted_pred)),
                (1, bit(pps.weighted_bipred)),
                (1, bit(pps.transquant_bypass_enabled)),
                (1, bit(pps.tiles_enabled)),
                (1, bit(pps.entropy_coding_sync_enabled)),
                (1, bit(pps.loop_filter_across_slices_enabled)),
                (1, bit(pps.loop_filter_across_tiles_enabled)),
                (1, bit(sps.pcm_loop_filter_disabled)),
            ]);
            assert_eq!(hevc_picture_fields(&sps, &pps), expected, "{is_set}");
        }
    }

    fn layout(height: u16, pitch: u32) -> VAImage {
        let mut image: VAImage = zeroed();
        image.width = pitch as u16;
        image.height = height;
        image.pitches = [pitch, pitch, 0];
        image.offsets = [0, pitch * u32::from(height), 0];
        image.data_size = pitch * u32::from(height) * 3 / 2;
        image
    }

    #[test]
    fn a_crop_is_copied_out_of_a_padded_image_and_one_past_its_layout_is_refused() {
        let image = layout(4, 16);
        let bytes: Vec<u8> = (0..image.data_size + 64).map(|at| at as u8).collect();
        let mapped = image.data_size as usize;
        let crop = |left, top, width, height| Crop {
            left,
            top,
            width,
            height,
        };
        let data = copy_cropped(&image, &bytes, &crop(2, 2, 4, 2)).unwrap();
        let expected: Vec<u8> = [34..38, 50..54, 82..86].into_iter().flatten().collect();
        assert_eq!(data, expected);

        for (crop, length) in [
            (crop(14, 0, 4, 2), bytes.len()),
            (crop(0, 2, 4, 4), bytes.len()),
            (crop(0, 0, 4, 4), mapped - 1),
            (crop(usize::MAX, 0, 4, 2), bytes.len()),
            (crop(0, usize::MAX, 4, 2), bytes.len()),
        ] {
            assert!(matches!(
                copy_cropped(&image, &bytes[..length], &crop),
                Err(Error::Driver(_))
            ));
        }
        let mut overflow_image = layout(4, 16);
        overflow_image.pitches = [u32::MAX, u32::MAX, 0];
        overflow_image.offsets = [u32::MAX, u32::MAX, 0];
        assert!(matches!(
            copy_cropped(&overflow_image, &bytes, &crop(0, 0, 4, 4)),
            Err(Error::Driver(_))
        ));
    }

    #[test]
    fn av1_bitfields_sit_where_va_dec_av1_h_declares_them() {
        let bit = u32::from;
        for (csp, film_grain, skip_mode) in
            [(0u8, false, false), (2u8, false, true), (3u8, true, true)]
        {
            let seq = crate::av1::Av1SequenceHeader {
                profile: 0,
                reduced_still_picture_header: false,
                frame_width_bits_minus_1: 10,
                frame_height_bits_minus_1: 10,
                max_frame_width: 1920,
                max_frame_height: 1080,
                frame_id_numbers_present: false,
                delta_frame_id_length_minus_2: 0,
                additional_frame_id_length_minus_1: 0,
                use_128x128_superblock: film_grain,
                enable_filter_intra: !film_grain,
                enable_intra_edge_filter: film_grain,
                enable_interintra_compound: !film_grain,
                enable_masked_compound: film_grain,
                enable_warped_motion: false,
                enable_dual_filter: !film_grain,
                enable_order_hint: true,
                enable_jnt_comp: film_grain,
                enable_ref_frame_mvs: false,
                seq_force_screen_content_tools: 2,
                seq_force_integer_mv: 2,
                order_hint_bits_minus_1: 7,
                enable_superres: false,
                enable_cdef: true,
                enable_restoration: false,
                mono_chrome: false,
                subsampling_x: true,
                subsampling_y: true,
                chroma_sample_position: csp,
                separate_uv_delta_q: false,
                film_grain_params_present: film_grain,
                colour: Colour {
                    full_range: skip_mode,
                    matrix: 1,
                    primaries: 1,
                    transfer: 13,
                },
            };
            let expected_seq = pack_bitfields(&[
                (1, 0),
                (1, bit(seq.use_128x128_superblock)),
                (1, bit(seq.enable_filter_intra)),
                (1, bit(seq.enable_intra_edge_filter)),
                (1, bit(seq.enable_interintra_compound)),
                (1, bit(seq.enable_masked_compound)),
                (1, bit(seq.enable_dual_filter)),
                (1, bit(seq.enable_order_hint)),
                (1, bit(seq.enable_jnt_comp)),
                (1, bit(seq.enable_cdef)),
                (1, bit(seq.mono_chrome)),
                (1, bit(seq.colour.full_range)),
                (1, bit(seq.subsampling_x)),
                (1, bit(seq.subsampling_y)),
                (1, u32::from(csp & 1)),
                (1, bit(film_grain)),
            ]);
            assert_eq!(av1_seq_info_fields(&seq), expected_seq);

            let fh = crate::av1::Av1FrameHeader {
                frame_type: 1,
                show_frame: true,
                showable_frame: true,
                error_resilient_mode: false,
                disable_cdf_update: false,
                allow_screen_content_tools: false,
                force_integer_mv: false,
                disable_frame_end_update_cdf: false,
                width: 1920,
                height: 1080,
                order_hint: 1,
                primary_ref_frame: 0,
                refresh_frame_flags: 1,
                ref_frame_idx: [0; 7],
                allow_high_precision_mv: false,
                interp_filter: 0,
                is_motion_mode_switchable: false,
                use_ref_frame_mvs: false,
                allow_intrabc: false,
                uniform_tile_spacing: true,
                tile_cols: 1,
                tile_rows: 1,
                width_in_sbs_minus_1: [0; 63],
                height_in_sbs_minus_1: [0; 63],
                context_update_tile_id: 0,
                tile_size_bytes_minus_1: 0,
                base_q_idx: 64,
                y_dc_delta_q: 0,
                u_dc_delta_q: 0,
                u_ac_delta_q: 0,
                v_dc_delta_q: 0,
                v_ac_delta_q: 0,
                using_qmatrix: false,
                qm_y: 15,
                qm_u: 15,
                qm_v: 15,
                delta_q_present: true,
                delta_q_res: 2,
                delta_lf_present: true,
                delta_lf_res: 1,
                delta_lf_multi: film_grain,
                filter_level: [0; 2],
                filter_level_u: 0,
                filter_level_v: 0,
                sharpness_level: 0,
                mode_ref_delta_enabled: false,
                mode_ref_delta_update: false,
                ref_deltas: crate::av1::DEFAULT_LOOP_FILTER_REF_DELTAS,
                mode_deltas: [0; 2],
                cdef_damping_minus_3: 0,
                cdef_bits: 0,
                cdef_y_strengths: [0; 8],
                cdef_uv_strengths: [0; 8],
                loop_restoration_fields: 0,
                tx_mode: 2,
                reference_select: skip_mode,
                skip_mode_present: skip_mode,
                allow_warped_motion: false,
                reduced_tx_set: true,
                tile_group_offset: 0,
            };
            let expected_mode = pack_bitfields(&[
                (1, bit(fh.delta_q_present)),
                (2, u32::from(fh.delta_q_res)),
                (1, bit(fh.delta_lf_present)),
                (2, u32::from(fh.delta_lf_res)),
                (1, bit(fh.delta_lf_multi)),
                (2, u32::from(fh.tx_mode)),
                (1, bit(fh.reference_select)),
                (1, bit(fh.reduced_tx_set)),
                (1, bit(fh.skip_mode_present)),
            ]);
            assert_eq!(av1_mode_control_fields(&fh), expected_mode);
        }
    }

    #[test]
    fn hevc_default_iq_matrix_matches_h265_table_7_6() {
        let iq = hevc_default_iq_matrix();
        assert_eq!(iq.scaling_list_4x4, [[16; 16]; 6]);
        assert_eq!(iq.scaling_list_dc_16x16, [16; 6]);
        assert_eq!(iq.scaling_list_dc_32x32, [16; 2]);
        assert_eq!(iq.scaling_list_8x8[0][0], 16);
        assert_eq!(iq.scaling_list_8x8[0][63], 115);
        assert_eq!(iq.scaling_list_8x8[3][63], 91);
        assert_eq!(iq.scaling_list_32x32[0], iq.scaling_list_8x8[0]);
        assert_eq!(iq.scaling_list_32x32[1], iq.scaling_list_8x8[3]);
    }

    fn pipe_pair() -> (OwnedFd, OwnedFd) {
        let mut fds = [-1i32; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
    }

    fn pipe_closed(read_end: &OwnedFd) -> bool {
        use std::os::fd::AsRawFd;
        let mut pfd = libc::pollfd {
            fd: read_end.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pfd, 1, 0) };
        if ready <= 0 {
            return false;
        }
        let mut byte = 0u8;
        let n = unsafe { libc::read(read_end.as_raw_fd(), (&mut byte as *mut u8).cast(), 1) };
        n == 0
    }

    fn synthetic_prime(write_end: OwnedFd) -> CachedPrimeExport {
        CachedPrimeExport {
            coded_width: 64,
            coded_height: 64,
            objects: vec![write_end],
            luma: DmabufPlane {
                object_index: 0,
                drm_format: DRM_FORMAT_R8,
                offset: 0,
                pitch: 64,
                modifier: 0,
            },
            chroma: DmabufPlane {
                object_index: 0,
                drm_format: DRM_FORMAT_GR88,
                offset: 4096,
                pitch: 64,
                modifier: 0,
            },
        }
    }

    #[test]
    fn prime_surface_cache_reuses_slot_and_closes_fds_on_invalidation() {
        let mut cache = PrimeSurfaceCache::new(10, 4);
        let (read_a, write_a) = pipe_pair();
        let mut exports = 0usize;

        let first = cache
            .get_or_export(10, 1, || {
                exports += 1;
                Some(synthetic_prime(write_a))
            })
            .expect("first export");
        assert_eq!(first.coded_width, 64);
        assert_eq!(exports, 1);
        assert!(!pipe_closed(&read_a));

        let dup = first.objects[0].try_clone().expect("dup cached fd");
        drop(dup);
        assert!(!pipe_closed(&read_a));

        let second = cache
            .get_or_export(10, 1, || {
                exports += 1;
                None
            })
            .expect("cached hit");
        assert_eq!(second.coded_height, 64);
        assert_eq!(exports, 1);

        assert!(cache.get_or_export(10, 99, || None).is_none());

        assert!(cache.get_or_export(11, 1, || None).is_none());
        assert!(pipe_closed(&read_a));

        let (read_b, write_b) = pipe_pair();
        cache.reset_session(11, 2);
        assert!(cache
            .get_or_export(11, 0, || Some(synthetic_prime(write_b)))
            .is_some());
        assert!(!pipe_closed(&read_b));

        cache.reset_session(12, 2);
        assert!(pipe_closed(&read_b));
    }

    #[test]
    fn copy_cropped_with_reuses_pooled_buffer() {
        let mut layout: VAImage = zeroed();
        layout.width = 4;
        layout.height = 4;
        layout.pitches = [4, 4, 0];
        layout.offsets = [0, 16, 0];
        let src: Vec<u8> = (0u8..24).collect();
        let crop = Crop {
            left: 0,
            top: 0,
            width: 4,
            height: 4,
        };
        let reusable = Vec::with_capacity(64);
        let expected_ptr = reusable.as_ptr();
        let mut taken = Some(reusable);
        let out = copy_cropped_with(&layout, &src, &crop, &mut |_| taken.take().unwrap()).unwrap();
        assert_eq!(out.as_ptr(), expected_ptr);
        assert_eq!(out, src);

        let mut called = false;
        let bad_crop = Crop {
            left: 0,
            top: 0,
            width: 8,
            height: 4,
        };
        assert!(copy_cropped_with(&layout, &src, &bad_crop, &mut |n| {
            called = true;
            Vec::with_capacity(n)
        })
        .is_err());
        assert!(!called);
    }
}
