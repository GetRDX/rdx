//! Multi-codec VA-API hardware encoder (H.264, HEVC Main, AV1 Profile 0) on `EncSlice` /
//! `EncSliceLP` with multi-reference DPB, Reference Picture Invalidation (RPI), packed parameter
//! sets / sequence header, and zero-copy DRM PRIME DMA-BUF VPP input.

use super::display::{open_display_matching, Buffer, Display, Image, Va};
use super::ffi::*;
use super::va_profile;
use super::vpp::{DmabufInput, VppConverter};
use crate::annexb::ParameterSets;
use crate::av1::{
    write_frame_header_obu, write_temporal_delimiter, Av1FramePlan, Av1Planner,
    Av1SequenceHeaderCache, DEFAULT_LOOP_FILTER_REF_DELTAS, INTER_FRAME, KEY_FRAME,
};
use crate::error::{Error, Unavailable};
use crate::h264::sps::{EncoderSequence, ENCODER_LOG2_MAX_FRAME_NUM, ENCODER_LOG2_MAX_POC_LSB};
use crate::hevc::{
    HevcFramePlan, HevcParameterSets, HevcPlanner, LOG2_DIFF_MAX_MIN_CB, LOG2_DIFF_MAX_MIN_TB,
    LOG2_MIN_CB_SIZE, LOG2_MIN_TB_SIZE, NAL_IDR_W_RADL, NAL_TRAIL_R, SLICE_I as HEVC_SLICE_I,
    SLICE_P as HEVC_SLICE_P,
};
use crate::nv12::{convert, BgraFrame, Matrix, Nv12Target};
use crate::plan::{EncodedFrame, EncoderSettings, FramePlan, Planner, Rate};
use crate::probe::{
    choose_av1_probe, choose_encoder, choose_hevc_probe, Av1EncodeChoice, Codec, EncodeChoice,
    HevcEncodeChoice,
};
use std::ffi::{c_int, c_void};
use std::path::Path;

/// The GOP length rate control is told of when no intra period is set: key frames then come only
/// on request, and drivers plan their bit budget over a long run of inter frames.
const GOP_HINT: u32 = 3_600;
/// The rate control window (200 ms): bounds single-frame bursts on constrained links instead of
/// allowing full 1-second HRD spikes.
const WINDOW_MS: u32 = 200;
/// rc_flags.disable_frame_skip: never drop a frame over budget.
const RC_DISABLE_FRAME_SKIP: u32 = 1 << 1;
/// Initial QP for H.264 / HEVC slices (`init_qp_minus26 = 0`).
const PIC_INIT_QP: u8 = 26;

enum CodecState {
    H264 {
        planner: Planner,
        parameter_sets: ParameterSets,
        choice: EncodeChoice,
    },
    Hevc {
        planner: HevcPlanner,
        parameter_sets: HevcParameterSets,
        choice: HevcEncodeChoice,
    },
    Av1 {
        planner: Box<Av1Planner>,
        header_cache: Av1SequenceHeaderCache,
        choice: Av1EncodeChoice,
    },
}

#[derive(Clone, Copy)]
enum InputSource<'a> {
    Cpu(&'a BgraFrame<'a>),
    Dmabuf(&'a DmabufInput),
}

/// A hardware video encoder (H.264, HEVC, or AV1) on this machine's GPU via VA-API.
pub struct Encoder {
    // Declared before `vpp` and `display`: sessions and VPP drop before `vaTerminate`.
    session: Option<Session>,
    vpp: Option<VppConverter>,
    vpp_unavailable: bool,
    state: CodecState,
    intra_period: u32,
    display: Display,
}

// SAFETY: an Encoder owns its display and every VA object made on it; libva ties neither a
// display nor its objects to the creating thread, and every call goes through `&mut self`.
unsafe impl Send for Encoder {}

impl Encoder {
    /// Opens the first render node whose driver encodes H.264 at a constant bit rate.
    pub fn open(settings: EncoderSettings) -> Result<Encoder, Error> {
        Self::open_codec(Codec::H264, settings)
    }

    /// Opens the first render node whose driver encodes `codec` (H.264, HEVC Main, or AV1
    /// Profile 0) at a constant bit rate.
    pub fn open_codec(codec: Codec, settings: EncoderSettings) -> Result<Encoder, Error> {
        let intra_period = settings
            .intra_period
            .map_or(GOP_HINT, |period| period.get());
        match codec {
            Codec::H264 => {
                let (display, choice) = open_display_matching(|display| {
                    choose_encoder(&display.capabilities(), &display.driver)
                })?;
                let planner = Planner::new(
                    &settings,
                    choice.profile,
                    choice.packs_parameter_sets(),
                    choice.max_ref_frames,
                )?;
                Ok(Encoder {
                    session: None,
                    vpp: None,
                    vpp_unavailable: false,
                    state: CodecState::H264 {
                        planner,
                        parameter_sets: ParameterSets::default(),
                        choice,
                    },
                    intra_period,
                    display,
                })
            }
            Codec::Hevc => {
                let (display, choice) = open_display_matching(|display| {
                    let probe = choose_hevc_probe(
                        &display.hevc_capabilities(),
                        Some(display.path.clone()),
                        Some(display.driver.clone()),
                    );
                    probe.encode_main.ok_or_else(|| Unavailable::NoH264Encode {
                        driver: format!("{} (no HEVC Main CBR encode)", display.driver),
                    })
                })?;
                let planner = HevcPlanner::new(
                    &settings,
                    choice.packs_parameter_sets(),
                    choice.max_ref_frames,
                )?;
                Ok(Encoder {
                    session: None,
                    vpp: None,
                    vpp_unavailable: false,
                    state: CodecState::Hevc {
                        planner,
                        parameter_sets: HevcParameterSets::default(),
                        choice,
                    },
                    intra_period,
                    display,
                })
            }
            Codec::Av1 => {
                let (display, choice) = open_display_matching(|display| {
                    let probe = choose_av1_probe(
                        &display.av1_capabilities(),
                        Some(display.path.clone()),
                        Some(display.driver.clone()),
                    );
                    probe.encode.ok_or_else(|| Unavailable::NoH264Encode {
                        driver: format!("{} (no AV1 Profile 0 CBR encode)", display.driver),
                    })
                })?;
                let planner = Av1Planner::new(
                    &settings,
                    choice.packs_sequence_header(),
                    choice.max_ref_frames,
                )?;
                Ok(Encoder {
                    session: None,
                    vpp: None,
                    vpp_unavailable: false,
                    state: CodecState::Av1 {
                        planner: Box::new(planner),
                        header_cache: Av1SequenceHeaderCache::default(),
                        choice,
                    },
                    intra_period,
                    display,
                })
            }
        }
    }

    /// The codec this encoder instance produces.
    pub fn codec(&self) -> Codec {
        match &self.state {
            CodecState::H264 { .. } => Codec::H264,
            CodecState::Hevc { .. } => Codec::Hevc,
            CodecState::Av1 { .. } => Codec::Av1,
        }
    }

    /// The H.264 profile and entrypoint in use (valid when `codec() == Codec::H264`).
    pub fn choice(&self) -> EncodeChoice {
        match &self.state {
            CodecState::H264 { choice, .. } => *choice,
            CodecState::Hevc { choice, .. } => EncodeChoice {
                profile: crate::Profile::High,
                low_power: choice.low_power,
                packed_headers: choice.packed_headers,
                max_ref_frames: choice.max_ref_frames,
            },
            CodecState::Av1 { choice, .. } => EncodeChoice {
                profile: crate::Profile::High,
                low_power: choice.low_power,
                packed_headers: choice.packed_headers,
                max_ref_frames: choice.max_ref_frames,
            },
        }
    }

    /// The render node in use.
    pub fn device(&self) -> &Path {
        &self.display.path
    }

    /// The driver's vendor string.
    pub fn driver(&self) -> &str {
        &self.display.driver
    }

    /// Encodes one CPU BGRA frame.
    pub fn encode(&mut self, frame: &BgraFrame<'_>) -> Result<EncodedFrame, Error> {
        self.encode_tagged(frame, 0)
    }

    /// Encodes one CPU BGRA frame tagged with `capture_us` for RPI reference invalidation.
    pub fn encode_tagged(
        &mut self,
        frame: &BgraFrame<'_>,
        capture_us: i64,
    ) -> Result<EncodedFrame, Error> {
        self.encode_source(
            InputSource::Cpu(frame),
            frame.width(),
            frame.height(),
            capture_us,
        )
    }

    /// Encodes a Linux DRM PRIME DMA-BUF frame zero-copy via VA-API VPP (GPU CSC + scaling +
    /// optional vertical mirror) into `target_width` x `target_height`. Returns an error if VPP
    /// or PRIME import is unavailable so the caller can fall back to CPU readback.
    pub fn encode_dmabuf(
        &mut self,
        dmabuf: &DmabufInput,
        target_width: u32,
        target_height: u32,
        capture_us: i64,
    ) -> Result<EncodedFrame, Error> {
        if self.vpp_unavailable {
            return Err(Error::Driver("VA-API VPP DMA-BUF import is unavailable"));
        }
        if self.vpp.is_none() {
            match VppConverter::open(self.display.va()) {
                Ok(vpp) => self.vpp = Some(vpp),
                Err(error) => {
                    self.vpp_unavailable = true;
                    return Err(error);
                }
            }
        }
        self.encode_source(
            InputSource::Dmabuf(dmabuf),
            target_width,
            target_height,
            capture_us,
        )
    }

    /// The next frame is a key frame / IDR picture.
    pub fn request_key_frame(&mut self) {
        match &mut self.state {
            CodecState::H264 { planner, .. } => planner.request_key_frame(),
            CodecState::Hevc { planner, .. } => planner.request_key_frame(),
            CodecState::Av1 { planner, .. } => planner.request_key_frame(),
        }
    }

    /// Invalidates all unacknowledged reference frames captured after `acked_capture_us` (RPI).
    /// Returns `true` when an acknowledged reference survives so recovery proceeds without a key
    /// frame; returns `false` and schedules a key frame otherwise.
    pub fn invalidate_after(&mut self, acked_capture_us: i64) -> bool {
        match &mut self.state {
            CodecState::H264 { planner, .. } => planner.invalidate_after(acked_capture_us),
            CodecState::Hevc { planner, .. } => planner.invalidate_after(acked_capture_us),
            CodecState::Av1 { planner, .. } => planner.invalidate_after(acked_capture_us),
        }
    }

    /// Updates bitrate, frame rate, and QP cap from the next frame on.
    pub fn set_rate(&mut self, bitrate_bps: u32, fps: u32, max_qp: u8) -> Result<(), Error> {
        match &mut self.state {
            CodecState::H264 { planner, .. } => planner.set_rate(bitrate_bps, fps, max_qp),
            CodecState::Hevc { planner, .. } => planner.set_rate(bitrate_bps, fps, max_qp),
            CodecState::Av1 { planner, .. } => planner.set_rate(bitrate_bps, fps, max_qp),
        }
    }

    fn restart_planner(&mut self) {
        self.session = None;
        match &mut self.state {
            CodecState::H264 { planner, .. } => planner.restart(),
            CodecState::Hevc { planner, .. } => planner.restart(),
            CodecState::Av1 { planner, .. } => planner.restart(),
        }
    }

    fn encode_source(
        &mut self,
        source: InputSource<'_>,
        width: u32,
        height: u32,
        capture_us: i64,
    ) -> Result<EncodedFrame, Error> {
        let va = self.display.va();
        let intra_period = self.intra_period;
        let result = (|| -> Result<EncodedFrame, Error> {
            match &mut self.state {
                CodecState::H264 {
                    planner,
                    parameter_sets,
                    choice,
                } => {
                    let plan = planner.plan_tagged(width, height, capture_us)?;
                    let recon_surfaces = planner.recon_surface_count();
                    let coded_w = plan.sequence.width_mbs() * 16;
                    let coded_h = plan.sequence.height_mbs() * 16;
                    if plan.is_new_size || self.session.is_none() {
                        self.session = None;
                        self.session = Some(Session::open(
                            va,
                            va_profile(choice.profile),
                            choice.low_power,
                            choice.packed_headers,
                            coded_w,
                            coded_h,
                            recon_surfaces,
                        )?);
                    }
                    let session = self.session.as_mut().expect("session open");
                    let matrix = if choice.packs_parameter_sets() {
                        Matrix::Bt709
                    } else {
                        Matrix::Bt601
                    };
                    upload_input(
                        session,
                        self.vpp.as_ref(),
                        source,
                        matrix,
                        plan.sequence.width,
                        plan.sequence.height,
                    )?;
                    let coded = session.encode_h264(&plan, choice.profile, intra_period)?;
                    let data = parameter_sets.complete(coded).map_err(|_| {
                        Error::Driver("an IDR picture came out without SPS and PPS")
                    })?;
                    Ok(EncodedFrame {
                        data,
                        key: plan.idr,
                        recovery: plan.idr,
                        width: plan.sequence.width,
                        height: plan.sequence.height,
                    })
                }
                CodecState::Hevc {
                    planner,
                    parameter_sets,
                    choice,
                } => {
                    let plan = planner.plan_tagged(width, height, capture_us)?;
                    let recon_surfaces = planner.recon_surface_count();
                    let coded_w = plan.sequence.coded_width();
                    let coded_h = plan.sequence.coded_height();
                    if plan.is_new_size || self.session.is_none() {
                        self.session = None;
                        self.session = Some(Session::open(
                            va,
                            VA_PROFILE_HEVC_MAIN,
                            choice.low_power,
                            choice.packed_headers,
                            coded_w,
                            coded_h,
                            recon_surfaces,
                        )?);
                    }
                    let session = self.session.as_mut().expect("session open");
                    let matrix = if choice.packs_parameter_sets() {
                        Matrix::Bt709
                    } else {
                        Matrix::Bt601
                    };
                    upload_input(
                        session,
                        self.vpp.as_ref(),
                        source,
                        matrix,
                        plan.sequence.width,
                        plan.sequence.height,
                    )?;
                    let coded = session.encode_hevc(&plan, intra_period)?;
                    let data = parameter_sets
                        .complete(coded)
                        .map_err(|_| Error::Driver("an HEVC IDR came out without VPS/SPS/PPS"))?;
                    Ok(EncodedFrame {
                        data,
                        key: plan.idr,
                        recovery: plan.recovery,
                        width: plan.sequence.width,
                        height: plan.sequence.height,
                    })
                }
                CodecState::Av1 {
                    planner,
                    header_cache,
                    choice,
                } => {
                    let plan = planner.plan_tagged(width, height, capture_us)?;
                    let recon_surfaces = planner.recon_surface_count();
                    let coded_w = plan.sequence.width.div_ceil(8) * 8;
                    let coded_h = plan.sequence.height.div_ceil(8) * 8;
                    if plan.is_new_size || self.session.is_none() {
                        self.session = None;
                        self.session = Some(Session::open(
                            va,
                            VA_PROFILE_AV1_PROFILE0,
                            choice.low_power,
                            choice.packed_headers,
                            coded_w,
                            coded_h,
                            recon_surfaces,
                        )?);
                    }
                    let session = self.session.as_mut().expect("session open");
                    let matrix = Matrix::Bt709;
                    upload_input(
                        session,
                        self.vpp.as_ref(),
                        source,
                        matrix,
                        plan.sequence.width,
                        plan.sequence.height,
                    )?;
                    let coded =
                        session.encode_av1(&plan, intra_period, choice.packs_frame_header())?;
                    let data = header_cache.complete(coded, plan.is_key).map_err(|_| {
                        Error::Driver("an AV1 key frame came out without sequence header")
                    })?;
                    Ok(EncodedFrame {
                        data,
                        key: plan.is_key,
                        recovery: plan.recovery,
                        width: plan.sequence.width,
                        height: plan.sequence.height,
                    })
                }
            }
        })();
        if result.is_err() {
            if matches!(source, InputSource::Dmabuf(_)) && !matches!(result, Err(Error::Invalid(_)))
            {
                self.vpp_unavailable = true;
            }
            self.restart_planner();
        }
        result
    }
}

fn upload_input(
    session: &mut Session,
    vpp: Option<&VppConverter>,
    source: InputSource<'_>,
    matrix: Matrix,
    target_w: u32,
    target_h: u32,
) -> Result<(), Error> {
    match source {
        InputSource::Cpu(frame) => session.upload(frame, matrix),
        InputSource::Dmabuf(dmabuf) => {
            let vpp = vpp.ok_or(Error::Driver("VPP converter not open"))?;
            vpp.convert(dmabuf, session.input_surface(), target_w, target_h, matrix)
        }
    }
}

/// How CPU BGRA reaches the input surface.
enum Upload {
    Derive,
    PutImage(Image),
}

/// A codec-agnostic VA-API encode session (config, context, recon + input surfaces, coded buffer).
struct Session {
    va: Va,
    config: VAConfigID,
    context: VAContextID,
    /// `0..recon_surfaces` are reconstructed reference slots; `surfaces[recon_surfaces]` is the input.
    surfaces: Vec<VASurfaceID>,
    recon_surfaces: usize,
    coded: Option<Buffer>,
    upload: Upload,
    coded_width: u32,
    coded_height: u32,
    applied_rate: Option<Rate>,
}

impl Session {
    fn open(
        va: Va,
        profile: VAProfile,
        low_power: bool,
        packed_headers: u32,
        coded_width: u32,
        coded_height: u32,
        recon_surfaces: usize,
    ) -> Result<Session, Error> {
        let total_surfaces = recon_surfaces + 1;
        let mut session = Session {
            va,
            config: VA_INVALID_ID,
            context: VA_INVALID_ID,
            surfaces: Vec::new(),
            recon_surfaces,
            coded: None,
            upload: Upload::Derive,
            coded_width,
            coded_height,
            applied_rate: None,
        };
        let mut attributes = vec![
            VAConfigAttrib {
                type_: VA_CONFIG_ATTRIB_RT_FORMAT,
                value: VA_RT_FORMAT_YUV420,
            },
            VAConfigAttrib {
                type_: VA_CONFIG_ATTRIB_RATE_CONTROL,
                value: VA_RC_CBR,
            },
        ];
        if packed_headers != 0 {
            attributes.push(VAConfigAttrib {
                type_: VA_CONFIG_ATTRIB_ENC_PACKED_HEADERS,
                value: packed_headers,
            });
        }
        let entrypoint = if low_power {
            VA_ENTRYPOINT_ENC_SLICE_LP
        } else {
            VA_ENTRYPOINT_ENC_SLICE
        };
        let mut config = VA_INVALID_ID;
        // SAFETY: initialized display, attributes to read, and a config id to fill.
        let status = unsafe {
            (va.lib.create_config)(
                va.dpy,
                profile,
                entrypoint,
                attributes.as_mut_ptr(),
                attributes.len() as c_int,
                &mut config,
            )
        };
        va.check(status, "vaCreateConfig")?;
        session.config = config;

        let mut surfaces = vec![VA_INVALID_SURFACE; total_surfaces];
        // SAFETY: room for `total_surfaces` surface ids; no surface attributes.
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
        session.surfaces = surfaces;

        let mut context = VA_INVALID_ID;
        // SAFETY: config and surfaces made above, and a context id to fill.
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

        let coded_bytes = coded_width * coded_height * 3 / 2 + (64 << 10);
        let mut coded = VA_INVALID_ID;
        // SAFETY: a coded buffer the driver fills.
        let status = unsafe {
            (va.lib.create_buffer)(
                va.dpy,
                session.context,
                VA_ENC_CODED_BUFFER_TYPE,
                coded_bytes,
                1,
                std::ptr::null_mut(),
                &mut coded,
            )
        };
        va.check(status, "vaCreateBuffer")?;
        session.coded = Some(Buffer::adopt(va, coded));
        Ok(session)
    }

    fn input_surface(&self) -> VASurfaceID {
        self.surfaces[self.recon_surfaces]
    }

    fn coded_id(&self) -> VABufferID {
        self.coded
            .as_ref()
            .expect("open session has coded buffer")
            .id
    }

    /// Converts CPU `frame` into the input surface.
    fn upload(&mut self, frame: &BgraFrame<'_>, matrix: Matrix) -> Result<(), Error> {
        let (width, height) = (self.coded_width, self.coded_height);
        let input = self.input_surface();
        let write = |image: &Image| {
            image
                .with_bytes(|bytes| write_nv12(&image.image, bytes, frame, matrix, width, height))?
        };
        if matches!(self.upload, Upload::Derive) {
            if let Some(image) = Image::derive(self.va, input) {
                return write(&image);
            }
            self.upload = Upload::PutImage(Image::create(self.va, width, height)?);
        }
        let Upload::PutImage(image) = &self.upload else {
            unreachable!("upload path just chosen");
        };
        write(image)?;
        // SAFETY: input surface and image of the same size, both of this display.
        let status = unsafe {
            (self.va.lib.put_image)(
                self.va.dpy,
                input,
                image.image.image_id,
                0,
                0,
                width,
                height,
                0,
                0,
                width,
                height,
            )
        };
        self.va.check(status, "vaPutImage")
    }

    fn submit_and_read(&self, buffers: Vec<Buffer>) -> Result<Vec<u8>, Error> {
        let input = self.input_surface();
        let coded = self.coded_id();
        let mut ids: Vec<VABufferID> = buffers.iter().map(|buffer| buffer.id).collect();
        // SAFETY: this session's context, input surface, and buffers made for them.
        unsafe {
            let status = (self.va.lib.begin_picture)(self.va.dpy, self.context, input);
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
            let status = (self.va.lib.sync_surface)(self.va.dpy, input);
            self.va.check(status, "vaSyncSurface")?;
        }
        drop(buffers);
        self.read_coded(coded)
    }

    fn encode_h264(
        &mut self,
        plan: &FramePlan,
        profile: crate::Profile,
        intra_period: u32,
    ) -> Result<Vec<u8>, Error> {
        let coded = self.coded_id();
        let mut buffers: Vec<Buffer> = Vec::with_capacity(10);
        if plan.idr {
            let sequence = sequence_parameters(&plan.sequence, plan.rate, intra_period);
            buffers.push(self.va.buffer(
                self.context,
                VA_ENC_SEQUENCE_PARAMETER_BUFFER_TYPE,
                &sequence,
            )?);
        }
        let send_rate = needs_rate_control(self.applied_rate, plan.rate, plan.idr);
        if send_rate {
            self.push_rate_control(&mut buffers, plan.rate)?;
        }
        if let Some((sps, pps)) = &plan.parameter_sets {
            self.push_packed(&mut buffers, VA_ENC_PACKED_HEADER_TYPE_SEQUENCE, sps, true)?;
            self.push_packed(&mut buffers, VA_ENC_PACKED_HEADER_TYPE_PICTURE, pps, true)?;
        }
        let picture = self.h264_picture_parameters(plan, profile, coded);
        buffers.push(self.va.buffer(
            self.context,
            VA_ENC_PICTURE_PARAMETER_BUFFER_TYPE,
            &picture,
        )?);
        let slice = self.h264_slice_parameters(plan);
        buffers.push(
            self.va
                .buffer(self.context, VA_ENC_SLICE_PARAMETER_BUFFER_TYPE, &slice)?,
        );
        let output = self.submit_and_read(buffers)?;
        if send_rate {
            self.applied_rate = Some(plan.rate);
        }
        Ok(output)
    }

    fn encode_hevc(&mut self, plan: &HevcFramePlan, intra_period: u32) -> Result<Vec<u8>, Error> {
        let coded = self.coded_id();
        let mut buffers: Vec<Buffer> = Vec::with_capacity(12);
        if plan.idr {
            let mut seq: VAEncSequenceParameterBufferHEVC = zeroed();
            seq.general_profile_idc = 1; // Main
            seq.general_level_idc = plan.sequence.level_idc;
            seq.general_tier_flag = 0;
            seq.intra_period = intra_period;
            seq.intra_idr_period = intra_period;
            seq.ip_period = 1;
            seq.bits_per_second = plan.rate.bitrate_bps;
            seq.pic_width_in_luma_samples = plan.sequence.coded_width() as u16;
            seq.pic_height_in_luma_samples = plan.sequence.coded_height() as u16;
            // chroma_format_idc=1 (bits 0..2), strong_intra_smoothing=1 (bit 10), low_delay_seq=1 (bit 16)
            seq.seq_fields = 1 | (1 << 10) | (1 << 16);
            seq.log2_min_luma_coding_block_size_minus3 = LOG2_MIN_CB_SIZE - 3;
            seq.log2_diff_max_min_luma_coding_block_size = LOG2_DIFF_MAX_MIN_CB;
            seq.log2_min_transform_block_size_minus2 = LOG2_MIN_TB_SIZE - 2;
            seq.log2_diff_max_min_transform_block_size = LOG2_DIFF_MAX_MIN_TB;
            seq.max_transform_hierarchy_depth_inter = 0;
            seq.max_transform_hierarchy_depth_intra = 0;
            buffers.push(self.va.buffer(
                self.context,
                VA_ENC_SEQUENCE_PARAMETER_BUFFER_TYPE,
                &seq,
            )?);
        }
        let send_rate = needs_rate_control(self.applied_rate, plan.rate, plan.idr);
        if send_rate {
            self.push_rate_control(&mut buffers, plan.rate)?;
        }
        if let Some((vps, sps, pps)) = &plan.parameter_sets {
            self.push_packed(&mut buffers, VA_ENC_PACKED_HEADER_TYPE_SEQUENCE, vps, true)?;
            self.push_packed(&mut buffers, VA_ENC_PACKED_HEADER_TYPE_SEQUENCE, sps, true)?;
            self.push_packed(&mut buffers, VA_ENC_PACKED_HEADER_TYPE_PICTURE, pps, true)?;
        }
        let mut pic: VAEncPictureParameterBufferHEVC = zeroed();
        pic.decoded_curr_pic = VAPictureHEVC {
            picture_id: self.surfaces[plan.recon_slot],
            pic_order_cnt: plan.poc,
            flags: 0,
            va_reserved: [0; 4],
        };
        pic.reference_frames = [VAPictureHEVC::INVALID; 15];
        for (entry, r) in pic.reference_frames.iter_mut().zip(&plan.references) {
            *entry = VAPictureHEVC {
                picture_id: self.surfaces[r.slot],
                pic_order_cnt: r.poc,
                flags: VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE,
                va_reserved: [0; 4],
            };
        }
        pic.coded_buf = coded;
        pic.collocated_ref_pic_index = 0xff;
        pic.pic_init_qp = PIC_INIT_QP;
        pic.num_ref_idx_l0_default_active_minus1 =
            plan.sequence.max_num_ref_frames.saturating_sub(1);
        pic.nal_unit_type = if plan.idr {
            NAL_IDR_W_RADL
        } else {
            NAL_TRAIL_R
        };
        // va_enc_hevc.h pic_fields: idr_pic_flag (bit 0), coding_type (bits 1..=3: 1=I, 2=P),
        // reference_pic_flag (bit 4 = 1), cu_qp_delta_enabled_flag (bit 9 = 1),
        // pps_loop_filter_across_slices_enabled_flag (bit 16 = 1).
        let coding_type: u32 = if plan.idr { 1 } else { 2 };
        pic.pic_fields = u32::from(plan.idr) | (coding_type << 1) | (1 << 4) | (1 << 9) | (1 << 16);
        buffers.push(
            self.va
                .buffer(self.context, VA_ENC_PICTURE_PARAMETER_BUFFER_TYPE, &pic)?,
        );

        let mut slice: VAEncSliceParameterBufferHEVC = zeroed();
        slice.slice_segment_address = 0;
        slice.num_ctu_in_slice = plan.sequence.width_ctus() * plan.sequence.height_ctus();
        slice.slice_type = if plan.idr { HEVC_SLICE_I } else { HEVC_SLICE_P };
        let l0_active_minus1 = plan.references.len().saturating_sub(1) as u8;
        slice.num_ref_idx_l0_active_minus1 = l0_active_minus1;
        slice.ref_pic_list0 = [VAPictureHEVC::INVALID; 15];
        slice.ref_pic_list1 = [VAPictureHEVC::INVALID; 15];
        for (entry, r) in slice.ref_pic_list0.iter_mut().zip(&plan.references) {
            *entry = VAPictureHEVC {
                picture_id: self.surfaces[r.slot],
                pic_order_cnt: r.poc,
                flags: VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE,
                va_reserved: [0; 4],
            };
        }
        slice.max_num_merge_cand = 5;
        // va_enc_hevc.h slice_fields: last_slice_of_pic_flag (bit 0 = 1),
        // num_ref_idx_active_override_flag (bit 7),
        // slice_loop_filter_across_slices_enabled_flag (bit 12 = 1; bits 10..=11 are
        // slice_deblocking_filter_disabled_flag).
        let override_refs =
            !plan.idr && l0_active_minus1 != plan.sequence.max_num_ref_frames.saturating_sub(1);
        slice.slice_fields = 1 | (u32::from(override_refs) << 7) | (1 << 12);
        buffers.push(
            self.va
                .buffer(self.context, VA_ENC_SLICE_PARAMETER_BUFFER_TYPE, &slice)?,
        );
        let output = self.submit_and_read(buffers)?;
        if send_rate {
            self.applied_rate = Some(plan.rate);
        }
        Ok(output)
    }

    fn encode_av1(
        &mut self,
        plan: &Av1FramePlan,
        intra_period: u32,
        packs_frame_header: bool,
    ) -> Result<Vec<u8>, Error> {
        const AV1_BASE_QINDEX: u8 = 128;
        const AV1_FILTER_LEVEL: [u8; 2] = [1, 1];
        const AV1_CDEF_DAMPING_MINUS_3: u8 = 2;

        let coded = self.coded_id();
        let mut buffers: Vec<Buffer> = Vec::with_capacity(14);
        if plan.is_key {
            let mut seq: VAEncSequenceParameterBufferAV1 = zeroed();
            seq.seq_profile = 0;
            seq.seq_level_idx = plan.sequence.level_idx;
            seq.seq_tier = 0;
            seq.intra_period = intra_period;
            seq.ip_period = 1;
            seq.bits_per_second = plan.rate.bitrate_bps;
            // va_enc_av1.h seq_fields: enable_order_hint (bit 8 = 1), enable_cdef (bit 12 = 1),
            // subsampling_x (bit 17 = 1), subsampling_y (bit 18 = 1)
            seq.seq_fields = (1 << 8) | (1 << 12) | (1 << 17) | (1 << 18);
            seq.order_hint_bits_minus_1 = 7;
            buffers.push(self.va.buffer(
                self.context,
                VA_ENC_SEQUENCE_PARAMETER_BUFFER_TYPE,
                &seq,
            )?);
        }
        let send_rate = needs_rate_control(self.applied_rate, plan.rate, plan.is_key);
        if send_rate {
            self.push_rate_control(&mut buffers, plan.rate)?;
        }
        if let Some(seq_obu) = &plan.sequence_header_obu {
            let td = write_temporal_delimiter();
            let mut packed_seq = Vec::with_capacity(td.len() + seq_obu.len());
            packed_seq.extend_from_slice(&td);
            packed_seq.extend_from_slice(seq_obu);
            self.push_packed(
                &mut buffers,
                VA_ENC_PACKED_HEADER_TYPE_SEQUENCE,
                &packed_seq,
                false,
            )?;
        }
        let packed_fh = write_frame_header_obu(
            plan,
            AV1_BASE_QINDEX,
            AV1_FILTER_LEVEL,
            AV1_CDEF_DAMPING_MINUS_3,
        );
        let mut pic: VAEncPictureParameterBufferAV1 = zeroed();
        pic.frame_width_minus_1 = (plan.sequence.width - 1) as u16;
        pic.frame_height_minus_1 = (plan.sequence.height - 1) as u16;
        pic.reconstructed_frame = self.surfaces[plan.recon_slot];
        pic.coded_buf = coded;
        pic.reference_frames = [VA_INVALID_SURFACE; 8];
        for (dst, slot_opt) in pic.reference_frames.iter_mut().zip(plan.ref_slots) {
            if let Some(slot) = slot_opt {
                *dst = self.surfaces[slot];
            }
        }
        pic.ref_frame_idx = plan.ref_frame_idx;
        pic.primary_ref_frame = plan.primary_ref_frame;
        pic.order_hint = plan.order_hint;
        pic.refresh_frame_flags = plan.refresh_frame_flags;
        if !plan.is_key {
            // search_idx0 = LAST_FRAME (1) in bits 0..3 of ref_frame_ctrl_l0.
            pic.ref_frame_ctrl_l0 = 1;
        }
        // va_enc_av1.h picture_flags: frame_type (bits 0..1), error_resilient_mode (bit 2),
        // reduced_tx_set (bit 8 = 1), enable_frame_obu (bit 9). When packing OBU_FRAME_HEADER
        // via VAEncPackedHeaderPicture, enable_frame_obu = 0 so the driver emits OBU_TILE_GROUP.
        let ftype = u32::from(if plan.is_key { KEY_FRAME } else { INTER_FRAME });
        let enable_frame_obu =
            !packs_frame_header && packed_fh.tile_cols == 1 && packed_fh.tile_rows == 1;
        pic.picture_flags =
            ftype | (u32::from(plan.is_key) << 2) | (1 << 8) | (u32::from(enable_frame_obu) << 9);
        pic.num_tile_groups_minus1 = 0;
        pic.filter_level = AV1_FILTER_LEVEL;
        pic.ref_deltas = DEFAULT_LOOP_FILTER_REF_DELTAS;
        pic.tile_cols = packed_fh.tile_cols;
        pic.tile_rows = packed_fh.tile_rows;
        pic.width_in_sbs_minus_1 = packed_fh.width_in_sbs_minus_1;
        pic.height_in_sbs_minus_1 = packed_fh.height_in_sbs_minus_1;
        pic.superres_scale_denominator = 8;
        pic.base_qindex = AV1_BASE_QINDEX;
        pic.min_base_qindex = 12;
        pic.max_base_qindex = if plan.rate.max_qp == 0 {
            255
        } else {
            (u32::from(plan.rate.max_qp) * 5).min(255) as u8
        };
        // va_enc_av1.h mode_control_flags: tx_mode = 2 (TX_MODE_SELECT) at bits 7..8.
        pic.mode_control_flags = 2 << 7;
        pic.cdef_damping_minus_3 = AV1_CDEF_DAMPING_MINUS_3;
        pic.cdef_bits = 0;
        // va_enc_av1.h tile_group_obu_hdr_info: obu_has_size_field (bit 1 = 1).
        pic.tile_group_obu_hdr_info = 1 << 1;
        if packs_frame_header {
            pic.bit_offset_qindex = packed_fh.bit_offset_qindex;
            pic.bit_offset_segmentation = packed_fh.bit_offset_segmentation;
            pic.bit_offset_loopfilter_params = packed_fh.bit_offset_loopfilter_params;
            pic.bit_offset_cdef_params = packed_fh.bit_offset_cdef_params;
            pic.size_in_bits_cdef_params = packed_fh.size_in_bits_cdef_params;
            pic.byte_offset_frame_hdr_obu_size = packed_fh.byte_offset_frame_hdr_obu_size;
            pic.size_in_bits_frame_hdr_obu = packed_fh.size_in_bits_frame_hdr_obu;
            self.push_packed(
                &mut buffers,
                VA_ENC_PACKED_HEADER_TYPE_PICTURE,
                &packed_fh.obu,
                false,
            )?;
        }
        buffers.push(
            self.va
                .buffer(self.context, VA_ENC_PICTURE_PARAMETER_BUFFER_TYPE, &pic)?,
        );

        let total_tiles = usize::from(packed_fh.tile_cols) * usize::from(packed_fh.tile_rows);
        let tg = VAEncTileGroupBufferAV1 {
            tg_start: 0,
            tg_end: total_tiles.saturating_sub(1) as u8,
            va_reserved: [0; 4],
        };
        buffers.push(
            self.va
                .buffer(self.context, VA_ENC_SLICE_PARAMETER_BUFFER_TYPE, &tg)?,
        );
        let output = self.submit_and_read(buffers)?;
        if send_rate {
            self.applied_rate = Some(plan.rate);
        }
        Ok(output)
    }

    /// Rate control, frame rate and HRD, sent with every frame so a new rate applies at once.
    fn push_rate_control(&self, buffers: &mut Vec<Buffer>, rate: Rate) -> Result<(), Error> {
        let rate_control = VAEncMiscParameter {
            type_: VA_ENC_MISC_PARAMETER_TYPE_RATE_CONTROL,
            parameter: VAEncMiscParameterRateControl {
                bits_per_second: rate.bitrate_bps,
                target_percentage: 100,
                window_size: WINDOW_MS,
                rc_flags: RC_DISABLE_FRAME_SKIP,
                max_qp: u32::from(rate.max_qp),
                ..Default::default()
            },
        };
        buffers.push(self.va.buffer(
            self.context,
            VA_ENC_MISC_PARAMETER_BUFFER_TYPE,
            &rate_control,
        )?);
        let frame_rate = VAEncMiscParameter {
            type_: VA_ENC_MISC_PARAMETER_TYPE_FRAME_RATE,
            parameter: VAEncMiscParameterFrameRate {
                framerate: rate.fps,
                ..Default::default()
            },
        };
        buffers.push(self.va.buffer(
            self.context,
            VA_ENC_MISC_PARAMETER_BUFFER_TYPE,
            &frame_rate,
        )?);
        let buffer_size = ((u64::from(rate.bitrate_bps) * u64::from(WINDOW_MS)) / 1_000)
            .clamp(64_000, u64::from(rate.bitrate_bps)) as u32;
        let hrd = VAEncMiscParameter {
            type_: VA_ENC_MISC_PARAMETER_TYPE_HRD,
            parameter: VAEncMiscParameterHRD {
                buffer_size,
                initial_buffer_fullness: buffer_size / 2,
                ..Default::default()
            },
        };
        buffers.push(
            self.va
                .buffer(self.context, VA_ENC_MISC_PARAMETER_BUFFER_TYPE, &hrd)?,
        );
        Ok(())
    }

    /// Pushes a packed header (`annexb_start_code = true` prepends `00 00 00 01` with
    /// `has_emulation_bytes = 0`; `false` sends raw AV1 OBU bytes with `has_emulation_bytes = 1`).
    fn push_packed(
        &self,
        buffers: &mut Vec<Buffer>,
        kind: u32,
        unit: &[u8],
        annexb_start_code: bool,
    ) -> Result<(), Error> {
        let mut data = Vec::with_capacity(unit.len() + 4);
        if annexb_start_code {
            data.extend_from_slice(&[0, 0, 0, 1]);
        }
        data.extend_from_slice(unit);
        let parameter = VAEncPackedHeaderParameterBuffer {
            type_: kind,
            bit_length: (data.len() * 8) as u32,
            has_emulation_bytes: u8::from(!annexb_start_code),
            va_reserved: [0; 4],
        };
        buffers.push(self.va.buffer(
            self.context,
            VA_ENC_PACKED_HEADER_PARAMETER_BUFFER_TYPE,
            &parameter,
        )?);
        buffers.push(self.va.bytes_buffer(
            self.context,
            VA_ENC_PACKED_HEADER_DATA_BUFFER_TYPE,
            &data,
        )?);
        Ok(())
    }

    fn h264_picture_parameters(
        &self,
        plan: &FramePlan,
        profile: crate::Profile,
        coded: VABufferID,
    ) -> VAEncPictureParameterBufferH264 {
        let mut picture: VAEncPictureParameterBufferH264 = zeroed();
        picture.curr_pic = VAPictureH264 {
            picture_id: self.surfaces[plan.recon_slot],
            frame_idx: plan.frame_num,
            flags: 0,
            top_field_order_cnt: plan.poc as i32,
            bottom_field_order_cnt: plan.poc as i32,
            va_reserved: [0; 4],
        };
        picture.reference_frames = [VAPictureH264::INVALID; 16];
        for (entry, reference) in picture.reference_frames.iter_mut().zip(&plan.references) {
            *entry = self.reference_picture(reference.slot, reference.frame_num, reference.poc);
        }
        picture.coded_buf = coded;
        picture.frame_num = plan.frame_num as u16;
        picture.pic_init_qp = PIC_INIT_QP;
        picture.num_ref_idx_l0_active_minus1 = 0;
        picture.pic_fields = picture_fields(plan.idr, profile);
        picture
    }

    fn h264_slice_parameters(&self, plan: &FramePlan) -> VAEncSliceParameterBufferH264 {
        const SLICE_P: u8 = 0;
        const SLICE_I: u8 = 2;
        let mut slice: VAEncSliceParameterBufferH264 = zeroed();
        slice.num_macroblocks = plan.sequence.width_mbs() * plan.sequence.height_mbs();
        slice.macroblock_info = VA_INVALID_ID;
        slice.slice_type = if plan.idr { SLICE_I } else { SLICE_P };
        slice.idr_pic_id = plan.idr_pic_id;
        slice.pic_order_cnt_lsb = (plan.poc % (1 << ENCODER_LOG2_MAX_POC_LSB)) as u16;
        slice.num_ref_idx_active_override_flag = u8::from(plan.references.len() > 1);
        slice.num_ref_idx_l0_active_minus1 = plan.references.len().saturating_sub(1) as u8;
        slice.ref_pic_list0 = [VAPictureH264::INVALID; 32];
        slice.ref_pic_list1 = [VAPictureH264::INVALID; 32];
        for (entry, reference) in slice.ref_pic_list0.iter_mut().zip(&plan.references) {
            *entry = self.reference_picture(reference.slot, reference.frame_num, reference.poc);
        }
        slice
    }

    fn reference_picture(&self, slot: usize, frame_num: u32, poc: u32) -> VAPictureH264 {
        VAPictureH264 {
            picture_id: self.surfaces[slot],
            frame_idx: frame_num,
            flags: VA_PICTURE_H264_SHORT_TERM_REFERENCE,
            top_field_order_cnt: poc as i32,
            bottom_field_order_cnt: poc as i32,
            va_reserved: [0; 4],
        }
    }

    /// The coded buffer's segments, joined.
    fn read_coded(&self, coded: VABufferID) -> Result<Vec<u8>, Error> {
        let mut segment: *mut c_void = std::ptr::null_mut();
        // SAFETY: the session's coded buffer, after the picture's surface synced.
        let status = unsafe { (self.va.lib.map_buffer)(self.va.dpy, coded, &mut segment) };
        self.va.check(status, "vaMapBuffer")?;
        let mut data = Vec::new();
        let mut overflowed = false;
        while !segment.is_null() {
            // SAFETY: mapped coded buffer is a linked list of VACodedBufferSegment.
            let current = unsafe { &*segment.cast::<VACodedBufferSegment>() };
            overflowed |= current.status & VA_CODED_BUF_STATUS_SLICE_OVERFLOW_MASK != 0;
            if !current.buf.is_null() && current.size > 0 {
                // SAFETY: `current.size` readable bytes at `current.buf`.
                data.extend_from_slice(unsafe {
                    std::slice::from_raw_parts(current.buf.cast::<u8>(), current.size as usize)
                });
            }
            segment = current.next;
        }
        // SAFETY: mapped above; nothing read from it is used past here.
        let status = unsafe { (self.va.lib.unmap_buffer)(self.va.dpy, coded) };
        self.va.check(status, "vaUnmapBuffer")?;
        if overflowed {
            return Err(Error::Driver("a frame overflowed its coded buffer"));
        }
        Ok(data)
    }
}

fn needs_rate_control(applied: Option<Rate>, next: Rate, is_key: bool) -> bool {
    is_key || applied != Some(next)
}

impl Drop for Session {
    fn drop(&mut self) {
        self.coded = None;
        self.upload = Upload::Derive;
        // SAFETY: ids this session made, each given back once; invalid ones were never made.
        unsafe {
            if self.context != VA_INVALID_ID {
                (self.va.lib.destroy_context)(self.va.dpy, self.context);
            }
            if !self.surfaces.is_empty() && self.surfaces[0] != VA_INVALID_SURFACE {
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

/// The sequence parameters, sent with every IDR picture; their fields agree with `h264::sps::write`.
fn sequence_parameters(
    sequence: &EncoderSequence,
    rate: Rate,
    intra_period: u32,
) -> VAEncSequenceParameterBufferH264 {
    let mut parameters: VAEncSequenceParameterBufferH264 = zeroed();
    parameters.level_idc = sequence.level_idc;
    parameters.intra_period = intra_period;
    parameters.intra_idr_period = intra_period;
    parameters.ip_period = 1;
    parameters.bits_per_second = rate.bitrate_bps;
    parameters.max_num_ref_frames = u32::from(sequence.max_num_ref_frames.max(1));
    parameters.picture_width_in_mbs = sequence.width_mbs() as u16;
    parameters.picture_height_in_mbs = sequence.height_mbs() as u16;
    parameters.seq_fields = SEQUENCE_FIELDS;
    let (right, bottom) = sequence.crop_right_bottom();
    if right > 0 || bottom > 0 {
        parameters.frame_cropping_flag = 1;
        parameters.frame_crop_right_offset = right;
        parameters.frame_crop_bottom_offset = bottom;
    }
    parameters.vui_parameters_present_flag = 1;
    parameters.vui_fields = VUI_FIELDS;
    parameters
}

const SEQUENCE_FIELDS: u32 = 1
    | (1 << 2)
    | (1 << 5)
    | ((ENCODER_LOG2_MAX_FRAME_NUM as u32 - 4) << 6)
    | ((ENCODER_LOG2_MAX_POC_LSB as u32 - 4) << 12);

const VUI_FIELDS: u32 = (1 << 2) | (15 << 3) | (15 << 8) | (1 << 15);

fn picture_fields(idr: bool, profile: crate::Profile) -> u32 {
    u32::from(idr)
        | (1 << 1)
        | (u32::from(profile.is_cabac()) << 3)
        | (u32::from(profile.has_transform_8x8()) << 8)
        | (1 << 9)
}

fn write_nv12(
    layout: &VAImage,
    bytes: &mut [u8],
    frame: &BgraFrame<'_>,
    matrix: Matrix,
    width: u32,
    height: u32,
) -> Result<(), Error> {
    let (width, height) = (width as usize, height as usize);
    let (y_offset, uv_offset) = (layout.offsets[0] as usize, layout.offsets[1] as usize);
    let (y_pitch, uv_pitch) = (layout.pitches[0] as usize, layout.pitches[1] as usize);
    let y_end = y_offset + y_pitch * height;
    let uv_end = uv_offset + uv_pitch * (height / 2);
    let fits = usize::from(layout.width) >= width
        && usize::from(layout.height) >= height
        && y_pitch >= width
        && uv_pitch >= width
        && (y_end <= uv_offset || uv_end <= y_offset)
        && y_end.max(uv_end) <= bytes.len();
    if !fits {
        return Err(Error::Driver("an NV12 image is smaller than its surface"));
    }
    let (y, uv) = if y_offset < uv_offset {
        let (head, tail) = bytes.split_at_mut(uv_offset);
        (&mut head[y_offset..y_end], &mut tail[..uv_end - uv_offset])
    } else {
        let (head, tail) = bytes.split_at_mut(y_offset);
        (&mut tail[..y_end - y_offset], &mut head[uv_offset..uv_end])
    };
    let target = Nv12Target {
        y,
        y_pitch,
        uv,
        uv_pitch,
        width,
        height,
    };
    convert(frame, target, matrix);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::va::pack_bitfields;
    use crate::Profile;

    #[test]
    fn encoder_parameter_bitfields_sit_where_va_h_declares_them() {
        let sequence = EncoderSequence {
            profile: Profile::High,
            level_idc: 40,
            width: 1920,
            height: 1080,
            max_num_ref_frames: 4,
        };
        let rate = Rate::new(5_000_000, 30, 0).unwrap();
        let parameters = sequence_parameters(&sequence, rate, GOP_HINT);
        assert_eq!(parameters.max_num_ref_frames, 4);
        let seq_fields = pack_bitfields(&[
            (2, 1),
            (1, 1),
            (1, 0),
            (1, 0),
            (1, 1),
            (4, u32::from(ENCODER_LOG2_MAX_FRAME_NUM) - 4),
            (2, 0),
            (4, u32::from(ENCODER_LOG2_MAX_POC_LSB) - 4),
            (1, 0),
        ]);
        assert_eq!(parameters.seq_fields, seq_fields);
        let vui_fields = pack_bitfields(&[
            (1, 0),
            (1, 0),
            (1, 1),
            (5, 15),
            (5, 15),
            (1, 0),
            (1, 0),
            (1, 1),
        ]);
        assert_eq!(parameters.vui_fields, vui_fields);
        assert_eq!(
            (
                parameters.picture_width_in_mbs,
                parameters.picture_height_in_mbs
            ),
            (120, 68)
        );
        assert_eq!(
            (
                parameters.frame_cropping_flag,
                parameters.frame_crop_bottom_offset
            ),
            (1, 4)
        );

        for (idr, profile) in [
            (true, Profile::High),
            (false, Profile::Main),
            (true, Profile::ConstrainedBaseline),
        ] {
            let expected = pack_bitfields(&[
                (1, u32::from(idr)),
                (2, 1),
                (1, u32::from(profile != Profile::ConstrainedBaseline)),
                (1, 0),
                (2, 0),
                (1, 0),
                (1, u32::from(profile == Profile::High)),
                (1, 1),
                (1, 0),
                (1, 0),
                (1, 0),
            ]);
            assert_eq!(picture_fields(idr, profile), expected, "{idr} {profile:?}");
        }
    }

    fn layout(height: u16, pitch: u32, uv_offset: u32, data_size: u32) -> VAImage {
        let mut image: VAImage = zeroed();
        image.width = pitch as u16;
        image.height = height;
        image.pitches = [pitch, pitch, 0];
        image.offsets = [0, uv_offset, 0];
        image.data_size = data_size;
        image
    }

    #[test]
    fn a_frame_converts_into_a_padded_image_and_one_that_cannot_hold_it_is_refused() {
        let white = vec![255u8; 4 * 4 * 4];
        let frame = BgraFrame::new(&white, 4, 4, 16).unwrap();
        let image = layout(4, 8, 32, 48);
        let mut bytes = vec![0u8; 48];
        write_nv12(&image, &mut bytes, &frame, Matrix::Bt709, 4, 4).unwrap();
        for row in 0..4 {
            assert_eq!(bytes[row * 8..row * 8 + 4], [235; 4], "luma row {row}");
            assert_eq!(
                bytes[row * 8 + 4..row * 8 + 8],
                [0; 4],
                "padding of row {row}"
            );
        }
        for row in 0..2 {
            let at = 32 + row * 8;
            assert_eq!(bytes[at..at + 4], [128; 4], "chroma row {row}");
            assert_eq!(bytes[at + 4..at + 8], [0; 4], "padding of chroma row {row}");
        }

        for (image, length) in [
            (layout(4, 3, 32, 48), 48),
            (layout(2, 8, 32, 48), 48),
            (layout(4, 8, 16, 48), 48),
            (layout(4, 8, 32, 47), 47),
        ] {
            let mut bytes = vec![0u8; length];
            assert!(matches!(
                write_nv12(&image, &mut bytes, &frame, Matrix::Bt709, 4, 4),
                Err(Error::Driver(_))
            ));
        }
    }

    #[test]
    fn needs_rate_control_skips_unchanged_p_frames() {
        let rate_a = Rate::new(8_000_000, 60, 36).unwrap();
        let rate_b = Rate::new(12_000_000, 60, 36).unwrap();
        let rate_fps = Rate::new(8_000_000, 120, 36).unwrap();
        let rate_qp = Rate::new(8_000_000, 60, 40).unwrap();

        assert!(needs_rate_control(None, rate_a, false));
        assert!(needs_rate_control(None, rate_a, true));
        assert!(!needs_rate_control(Some(rate_a), rate_a, false));
        assert!(needs_rate_control(Some(rate_a), rate_a, true));
        assert!(needs_rate_control(Some(rate_a), rate_b, false));
        assert!(needs_rate_control(Some(rate_a), rate_fps, false));
        assert!(needs_rate_control(Some(rate_a), rate_qp, false));
    }
}
