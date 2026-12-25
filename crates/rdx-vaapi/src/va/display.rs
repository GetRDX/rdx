//! A VA display on a GPU render node, what its driver offers for H.264, and the small guards
//! that give back what libva hands out.

use super::ffi::*;
use super::library::{library, Library};
use crate::error::{Error, Unavailable};
use crate::h264::Profile;
use crate::probe::{
    choose_av1_probe, choose_hevc_probe, Av1Capability, Av1Probe, Av1Profile, Capability,
    Entrypoint, HevcCapability, HevcProbe, HevcProfile, RT_FORMAT_YUV420,
};
use std::ffi::{c_int, c_void, CStr};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

/// Render nodes are /dev/dri/renderD128 and up (the kernel's DRM minor numbers 128-191).
const DRI: &str = "/dev/dri";

/// libva and a display: what every call takes. Copied into each guard, which never outlives
/// the [`Display`] it came from (the owners drop guards first).
#[derive(Clone, Copy)]
pub(crate) struct Va {
    pub lib: &'static Library,
    pub dpy: VADisplay,
}

impl Va {
    pub(crate) fn check(&self, status: VAStatus, call: &'static str) -> Result<(), Error> {
        if status == VA_STATUS_SUCCESS {
            return Ok(());
        }
        Err(Error::Va {
            call,
            status,
            detail: self.lib.describe(status),
        })
    }

    /// A parameter buffer holding a copy of `data`.
    pub(crate) fn buffer<T: Copy>(
        &self,
        context: VAContextID,
        kind: VABufferType,
        data: &T,
    ) -> Result<Buffer, Error> {
        let size = std::mem::size_of::<T>() as u32;
        self.buffer_from(context, kind, (data as *const T).cast(), size)
    }

    /// A data buffer holding a copy of `bytes`.
    pub(crate) fn bytes_buffer(
        &self,
        context: VAContextID,
        kind: VABufferType,
        bytes: &[u8],
    ) -> Result<Buffer, Error> {
        let size = u32::try_from(bytes.len())
            .map_err(|_| Error::Invalid("a buffer is larger than 4 GiB"))?;
        self.buffer_from_many(context, kind, bytes.as_ptr().cast(), size, 1)
    }

    pub(crate) fn slice_buffer<T>(
        &self,
        context: VAContextID,
        kind: VABufferType,
        items: &[T],
    ) -> Result<Buffer, Error> {
        let size = u32::try_from(std::mem::size_of::<T>())
            .map_err(|_| Error::Invalid("a buffer element is larger than 4 GiB"))?;
        let count =
            u32::try_from(items.len()).map_err(|_| Error::Invalid("too many buffer elements"))?;
        self.buffer_from_many(context, kind, items.as_ptr().cast(), size, count)
    }

    fn buffer_from(
        &self,
        context: VAContextID,
        kind: VABufferType,
        data: *const c_void,
        size: u32,
    ) -> Result<Buffer, Error> {
        self.buffer_from_many(context, kind, data, size, 1)
    }

    fn buffer_from_many(
        &self,
        context: VAContextID,
        kind: VABufferType,
        data: *const c_void,
        size: u32,
        num_elements: u32,
    ) -> Result<Buffer, Error> {
        let mut id = VA_INVALID_ID;
        // SAFETY: `data` points at `size * num_elements` readable bytes, which libva copies before
        // returning; it never writes through the pointer of a buffer created with data.
        let status = unsafe {
            (self.lib.create_buffer)(
                self.dpy,
                context,
                kind,
                size,
                num_elements,
                data.cast_mut(),
                &mut id,
            )
        };
        self.check(status, "vaCreateBuffer")?;
        Ok(Buffer { va: *self, id })
    }
}

/// A VA buffer, destroyed when dropped.
pub(crate) struct Buffer {
    va: Va,
    pub id: VABufferID,
}

impl Buffer {
    /// Takes over a buffer `va` created without data, such as a coded buffer.
    pub(crate) fn adopt(va: Va, id: VABufferID) -> Buffer {
        Buffer { va, id }
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        // SAFETY: a buffer this display created and nothing else destroys.
        unsafe { (self.va.lib.destroy_buffer)(self.va.dpy, self.id) };
    }
}

/// A VA image, destroyed when dropped.
pub(crate) struct Image {
    va: Va,
    pub image: VAImage,
}

impl Image {
    /// The image of a surface's own memory, when the driver can map it and it is NV12.
    pub(crate) fn derive(va: Va, surface: VASurfaceID) -> Option<Image> {
        let mut image: VAImage = zeroed();
        // SAFETY: a surface of this display and a VAImage to fill.
        let status = unsafe { (va.lib.derive_image)(va.dpy, surface, &mut image) };
        if status != VA_STATUS_SUCCESS {
            return None;
        }
        let derived = Image { va, image };
        (derived.image.format.fourcc == VA_FOURCC_NV12).then_some(derived)
    }

    /// An NV12 image of its own, `width` x `height`, to copy a surface through.
    pub(crate) fn create(va: Va, width: u32, height: u32) -> Result<Image, Error> {
        let mut format = nv12_format(va)?;
        let mut image: VAImage = zeroed();
        // SAFETY: a format the driver listed and a VAImage to fill.
        let status = unsafe {
            (va.lib.create_image)(
                va.dpy,
                &mut format,
                width as c_int,
                height as c_int,
                &mut image,
            )
        };
        va.check(status, "vaCreateImage")?;
        Ok(Image { va, image })
    }

    /// The image's bytes, mapped, for the duration of `use_bytes`.
    pub(crate) fn with_bytes<R>(&self, use_bytes: impl FnOnce(&mut [u8]) -> R) -> Result<R, Error> {
        let mut data: *mut c_void = std::ptr::null_mut();
        // SAFETY: the image's own buffer.
        let status = unsafe { (self.va.lib.map_buffer)(self.va.dpy, self.image.buf, &mut data) };
        self.va.check(status, "vaMapBuffer")?;
        if data.is_null() {
            // SAFETY: mapped above.
            unsafe { (self.va.lib.unmap_buffer)(self.va.dpy, self.image.buf) };
            return Err(Error::Driver("an image was mapped at no address"));
        }
        // SAFETY: a mapped image buffer holds data_size bytes until it is unmapped below, and
        // nothing else touches it meanwhile.
        let bytes = unsafe {
            std::slice::from_raw_parts_mut(data.cast::<u8>(), self.image.data_size as usize)
        };
        let result = use_bytes(bytes);
        // SAFETY: mapped above; `bytes` is not used past here.
        let status = unsafe { (self.va.lib.unmap_buffer)(self.va.dpy, self.image.buf) };
        self.va.check(status, "vaUnmapBuffer")?;
        Ok(result)
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        // SAFETY: an image this display created or derived and nothing else destroys.
        unsafe { (self.va.lib.destroy_image)(self.va.dpy, self.image.image_id) };
    }
}

/// The driver's own description of NV12, as vaCreateImage wants it.
fn nv12_format(va: Va) -> Result<VAImageFormat, Error> {
    // SAFETY: an initialized display.
    let most = unsafe { (va.lib.max_num_image_formats)(va.dpy) }.max(0) as usize;
    let mut formats = vec![VAImageFormat::default(); most];
    let mut count: c_int = 0;
    // SAFETY: room for as many formats as the driver says it has.
    let status = unsafe { (va.lib.query_image_formats)(va.dpy, formats.as_mut_ptr(), &mut count) };
    va.check(status, "vaQueryImageFormats")?;
    formats.truncate(count.max(0) as usize);
    formats
        .into_iter()
        .find(|format| format.fourcc == VA_FOURCC_NV12)
        .ok_or(Error::Driver("it has no NV12 image format"))
}

/// An initialized VA display on one render node. Terminated, and the node closed, when dropped.
pub(crate) struct Display {
    va: Va,
    pub path: PathBuf,
    pub driver: String,
    /// Kept open for as long as the display: libva uses its descriptor.
    _node: File,
}

// SAFETY: a VA display may be used from any thread; the encoder and decoder that own one call it
// from one thread at a time (they are not Sync).
unsafe impl Send for Display {}

impl Display {
    pub(crate) fn open(lib: &'static Library, path: &Path) -> Result<Display, Unavailable> {
        let node = File::options()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|error| Unavailable::RenderNode {
                path: path.to_owned(),
                detail: error.to_string(),
            })?;
        // SAFETY: an open render node; libva keeps the descriptor, which `_node` holds open.
        let dpy = unsafe { (lib.get_display_drm)(node.as_raw_fd()) };
        if dpy.is_null() {
            return Err(Unavailable::Initialize {
                path: path.to_owned(),
                status: -1,
                detail: "vaGetDisplayDRM gave no display".into(),
            });
        }
        // libva prints its version and driver path on every start; a host's output is no place
        // for that. Errors still print.
        // SAFETY: a display that is not yet initialized; no callback context is needed.
        unsafe { (lib.set_info_callback)(dpy, None, std::ptr::null_mut()) };
        let (mut major, mut minor) = (0, 0);
        // SAFETY: a display and two integers to fill.
        let status = unsafe { (lib.initialize)(dpy, &mut major, &mut minor) };
        if status != VA_STATUS_SUCCESS {
            // SAFETY: a display whose initialization failed is still terminated, to free it.
            unsafe { (lib.terminate)(dpy) };
            return Err(Unavailable::Initialize {
                path: path.to_owned(),
                status,
                detail: lib.describe(status),
            });
        }
        // SAFETY: an initialized display; the string is the driver's and is copied at once.
        let vendor = unsafe { (lib.query_vendor_string)(dpy) };
        let driver = if vendor.is_null() {
            "unknown driver".to_owned()
        } else {
            // SAFETY: a NUL-terminated string owned by the driver.
            unsafe { CStr::from_ptr(vendor) }
                .to_string_lossy()
                .into_owned()
        };
        Ok(Display {
            va: Va { lib, dpy },
            path: path.to_owned(),
            driver,
            _node: node,
        })
    }

    pub(crate) fn va(&self) -> Va {
        self.va
    }

    /// The H.264 profiles and entrypoints the driver offers, with their attributes.
    pub(crate) fn capabilities(&self) -> Vec<Capability> {
        let mut found = Vec::new();
        for (profile, va_profile) in [
            (
                Profile::ConstrainedBaseline,
                VA_PROFILE_H264_CONSTRAINED_BASELINE,
            ),
            (Profile::Main, VA_PROFILE_H264_MAIN),
            (Profile::High, VA_PROFILE_H264_HIGH),
        ] {
            if !self.profiles().contains(&va_profile) {
                continue;
            }
            for va_entrypoint in self.entrypoints(va_profile) {
                let entrypoint = match va_entrypoint {
                    VA_ENTRYPOINT_VLD => Entrypoint::Decode,
                    VA_ENTRYPOINT_ENC_SLICE => Entrypoint::Encode,
                    VA_ENTRYPOINT_ENC_SLICE_LP => Entrypoint::EncodeLowPower,
                    _ => continue,
                };
                let [rt_formats, rate_controls, packed_headers, max_ref_frames] =
                    self.attributes(va_profile, va_entrypoint);
                found.push(Capability {
                    profile,
                    entrypoint,
                    // A driver that does not report RT formats takes libva's default, 4:2:0.
                    rt_formats: rt_formats.unwrap_or(RT_FORMAT_YUV420),
                    rate_controls: rate_controls.unwrap_or(0),
                    packed_headers: packed_headers.unwrap_or(0),
                    max_ref_frames: max_ref_frames.unwrap_or(0),
                });
            }
        }
        found
    }

    /// The HEVC profiles and entrypoints the driver offers (Main 4:2:0, Main 10, Main 4:4:4,
    /// and SCC Main 4:4:4), with their attributes.
    pub(crate) fn hevc_capabilities(&self) -> Vec<HevcCapability> {
        let profiles = self.profiles();
        let mut found = Vec::new();
        for (profile, va_profile) in [
            (HevcProfile::Main, VA_PROFILE_HEVC_MAIN),
            (HevcProfile::Main10, VA_PROFILE_HEVC_MAIN10),
            (HevcProfile::Main444, VA_PROFILE_HEVC_MAIN444),
            (HevcProfile::SccMain444, VA_PROFILE_HEVC_SCC_MAIN444),
        ] {
            if !profiles.contains(&va_profile) {
                continue;
            }
            for va_entrypoint in self.entrypoints(va_profile) {
                let entrypoint = match va_entrypoint {
                    VA_ENTRYPOINT_VLD => Entrypoint::Decode,
                    VA_ENTRYPOINT_ENC_SLICE => Entrypoint::Encode,
                    VA_ENTRYPOINT_ENC_SLICE_LP => Entrypoint::EncodeLowPower,
                    _ => continue,
                };
                let [rt_formats, rate_controls, packed_headers, max_ref_frames] =
                    self.attributes(va_profile, va_entrypoint);
                found.push(HevcCapability {
                    profile,
                    entrypoint,
                    // A driver that does not report RT formats defaults to 4:2:0 for Main;
                    // 10-bit and 4:4:4 profiles must explicitly advertise their RT format.
                    rt_formats: rt_formats.unwrap_or(if profile == HevcProfile::Main {
                        RT_FORMAT_YUV420
                    } else {
                        0
                    }),
                    rate_controls: rate_controls.unwrap_or(0),
                    packed_headers: packed_headers.unwrap_or(0),
                    max_ref_frames: max_ref_frames.unwrap_or(0),
                });
            }
        }
        found
    }

    /// The AV1 profiles and entrypoints the driver offers (Main Profile 0), with their attributes.
    pub(crate) fn av1_capabilities(&self) -> Vec<Av1Capability> {
        if !self.profiles().contains(&VA_PROFILE_AV1_PROFILE0) {
            return Vec::new();
        }
        let mut found = Vec::new();
        for va_entrypoint in self.entrypoints(VA_PROFILE_AV1_PROFILE0) {
            let entrypoint = match va_entrypoint {
                VA_ENTRYPOINT_VLD => Entrypoint::Decode,
                VA_ENTRYPOINT_ENC_SLICE => Entrypoint::Encode,
                VA_ENTRYPOINT_ENC_SLICE_LP => Entrypoint::EncodeLowPower,
                _ => continue,
            };
            let [rt_formats, rate_controls, packed_headers, max_ref_frames] =
                self.attributes(VA_PROFILE_AV1_PROFILE0, va_entrypoint);
            found.push(Av1Capability {
                profile: Av1Profile::Profile0,
                entrypoint,
                rt_formats: rt_formats.unwrap_or(RT_FORMAT_YUV420),
                rate_controls: rate_controls.unwrap_or(0),
                packed_headers: packed_headers.unwrap_or(0),
                max_ref_frames: max_ref_frames.unwrap_or(0),
            });
        }
        found
    }

    fn profiles(&self) -> Vec<VAProfile> {
        let va = self.va;
        // SAFETY: an initialized display.
        let most = unsafe { (va.lib.max_num_profiles)(va.dpy) }.max(0) as usize;
        let mut profiles = vec![0; most];
        let mut count: c_int = 0;
        // SAFETY: room for as many profiles as the driver says it has.
        let status =
            unsafe { (va.lib.query_config_profiles)(va.dpy, profiles.as_mut_ptr(), &mut count) };
        if status != VA_STATUS_SUCCESS {
            return Vec::new();
        }
        profiles.truncate((count.max(0) as usize).min(most));
        profiles
    }

    fn entrypoints(&self, profile: VAProfile) -> Vec<VAEntrypoint> {
        let va = self.va;
        // SAFETY: an initialized display.
        let most = unsafe { (va.lib.max_num_entrypoints)(va.dpy) }.max(0) as usize;
        let mut entrypoints = vec![0; most];
        let mut count: c_int = 0;
        // SAFETY: room for as many entrypoints as the driver says it has.
        let status = unsafe {
            (va.lib.query_config_entrypoints)(va.dpy, profile, entrypoints.as_mut_ptr(), &mut count)
        };
        if status != VA_STATUS_SUCCESS {
            return Vec::new();
        }
        entrypoints.truncate((count.max(0) as usize).min(most));
        entrypoints
    }

    /// RT formats, rate controls, packed headers and max ref frames; None for one the driver
    /// does not report.
    fn attributes(&self, profile: VAProfile, entrypoint: VAEntrypoint) -> [Option<u32>; 4] {
        let va = self.va;
        let mut attributes = [
            VA_CONFIG_ATTRIB_RT_FORMAT,
            VA_CONFIG_ATTRIB_RATE_CONTROL,
            VA_CONFIG_ATTRIB_ENC_PACKED_HEADERS,
            VA_CONFIG_ATTRIB_ENC_MAX_REF_FRAMES,
        ]
        .map(|type_| VAConfigAttrib { type_, value: 0 });
        // SAFETY: four attributes to fill.
        let status = unsafe {
            (va.lib.get_config_attributes)(
                va.dpy,
                profile,
                entrypoint,
                attributes.as_mut_ptr(),
                attributes.len() as c_int,
            )
        };
        if status != VA_STATUS_SUCCESS {
            return [None; 4];
        }
        attributes.map(|attribute| {
            (attribute.value != VA_ATTRIB_NOT_SUPPORTED).then_some(attribute.value)
        })
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        // SAFETY: an initialized display whose configs, contexts, surfaces and buffers its owner
        // gave back first.
        unsafe { (self.va.lib.terminate)(self.va.dpy) };
    }
}

/// The render nodes of this computer, lowest number first.
pub(crate) fn render_nodes() -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(DRI) else {
        return Vec::new();
    };
    let mut nodes: Vec<(u32, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let number = name.to_str()?.strip_prefix("renderD")?.parse().ok()?;
            Some((number, entry.path()))
        })
        .collect();
    nodes.sort();
    nodes.into_iter().map(|(_, path)| path).collect()
}

/// The first render node whose driver `choose` accepts, with its choice; else the first reason
/// a node gave.
pub(crate) fn open_device<T>(
    choose: impl Fn(&[Capability], &str) -> Result<T, Unavailable>,
) -> Result<(Display, T), Unavailable> {
    let lib = library()?;
    let mut first_reason = None;
    for path in render_nodes() {
        let chosen = Display::open(lib, &path).and_then(|display| {
            let choice = choose(&display.capabilities(), &display.driver)?;
            Ok((display, choice))
        });
        match chosen {
            Ok(found) => return Ok(found),
            Err(reason) => {
                first_reason.get_or_insert(reason);
            }
        }
    }
    Err(first_reason.unwrap_or(Unavailable::NoRenderNode))
}

/// Probes the first render node that exposes any HEVC encode or decode capability (preferring a
/// node that encodes HEVC 4:4:4 or Main, else the first node with any HEVC support).
pub(crate) fn probe_hevc() -> HevcProbe {
    let Ok(lib) = library() else {
        return HevcProbe::default();
    };
    let mut first_any = None;
    for path in render_nodes() {
        let Ok(display) = Display::open(lib, &path) else {
            continue;
        };
        let caps = display.hevc_capabilities();
        let probe = choose_hevc_probe(&caps, Some(path), Some(display.driver.clone()));
        if probe.encode_444.is_some() || probe.encode_main.is_some() {
            return probe;
        }
        if probe.any_supported() {
            first_any.get_or_insert(probe);
        }
    }
    first_any.unwrap_or_default()
}

/// Probes the first render node that exposes any AV1 encode or decode capability (preferring a
/// node that encodes AV1, else the first node with AV1 decode).
pub(crate) fn probe_av1() -> Av1Probe {
    let Ok(lib) = library() else {
        return Av1Probe::default();
    };
    let mut first_any = None;
    for path in render_nodes() {
        let Ok(display) = Display::open(lib, &path) else {
            continue;
        };
        let caps = display.av1_capabilities();
        let probe = choose_av1_probe(&caps, Some(path), Some(display.driver.clone()));
        if probe.encode.is_some() {
            return probe;
        }
        if probe.any_supported() {
            first_any.get_or_insert(probe);
        }
    }
    first_any.unwrap_or_default()
}

/// Opens the first render node whose `choose` accepts the display; returns the display and choice.
pub(crate) fn open_display_matching<T>(
    mut choose: impl FnMut(&Display) -> Result<T, Unavailable>,
) -> Result<(Display, T), Unavailable> {
    let lib = library()?;
    let mut first_reason = None;
    for path in render_nodes() {
        let chosen = Display::open(lib, &path).and_then(|display| {
            let choice = choose(&display)?;
            Ok((display, choice))
        });
        match chosen {
            Ok(found) => return Ok(found),
            Err(reason) => {
                first_reason.get_or_insert(reason);
            }
        }
    }
    Err(first_reason.unwrap_or(Unavailable::NoRenderNode))
}
