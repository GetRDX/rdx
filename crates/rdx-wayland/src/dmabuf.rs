//! Linux `zwp_linux_dmabuf_v1` zero-copy capture support via dynamically loaded `libgbm.so.1`.
//!
//! DRM FourCC format mapping, layout modifier helpers, and the DMA-BUF vs `wl_shm` selection
//! policy are plain Rust and tested everywhere; the `libgbm.so.1` loader, `/dev/dri/renderD*`
//! device discovery, and `DMA_BUF_IOCTL_SYNC` CPU mapping compile on Linux only.

use crate::pixels::ShmFormat;

/// Builds a DRM FourCC code from four ASCII bytes (little-endian, matching `fourcc_code`).
pub const fn fourcc(bytes: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*bytes)
}

/// DRM FourCC `DRM_FORMAT_ARGB8888` (`AR24`): bytes `[B, G, R, A]` in little-endian memory.
pub const DRM_FORMAT_ARGB8888: u32 = fourcc(b"AR24");
/// DRM FourCC `DRM_FORMAT_XRGB8888` (`XR24`): bytes `[B, G, R, X]` in little-endian memory.
pub const DRM_FORMAT_XRGB8888: u32 = fourcc(b"XR24");
/// DRM FourCC `DRM_FORMAT_ABGR8888` (`AB24`): bytes `[R, G, B, A]` in little-endian memory.
pub const DRM_FORMAT_ABGR8888: u32 = fourcc(b"AB24");
/// DRM FourCC `DRM_FORMAT_XBGR8888` (`XB24`): bytes `[R, G, B, X]` in little-endian memory.
pub const DRM_FORMAT_XBGR8888: u32 = fourcc(b"XB24");

/// `DRM_FORMAT_MOD_LINEAR`: un-tiled linear pitch layout.
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;
/// `DRM_FORMAT_MOD_INVALID`: implicit driver-selected modifier.
pub const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// Maps a DRM FourCC code to the matching [`ShmFormat`] pixel layout for BGRA conversion.
pub fn drm_format_to_shm(format: u32) -> Option<ShmFormat> {
    match format {
        DRM_FORMAT_XRGB8888 | DRM_FORMAT_ARGB8888 => Some(ShmFormat::Xrgb8888),
        DRM_FORMAT_XBGR8888 | DRM_FORMAT_ABGR8888 => Some(ShmFormat::Xbgr8888),
        _ => None,
    }
}

/// Preference rank among supported DRM FourCC formats (lower is preferred).
///
/// Prefers native little-endian BGRA/BGRX formats (`XRGB8888` / `ARGB8888`) that avoid channel
/// swapping on CPU readback.
pub fn drm_format_rank(format: u32) -> Option<u8> {
    match format {
        DRM_FORMAT_XRGB8888 => Some(0),
        DRM_FORMAT_ARGB8888 => Some(1),
        DRM_FORMAT_XBGR8888 => Some(2),
        DRM_FORMAT_ABGR8888 => Some(3),
        _ => None,
    }
}

/// Splits a 64-bit DRM layout modifier into `(modifier_hi, modifier_lo)` for
/// `zwp_linux_buffer_params_v1::add`.
pub const fn split_modifier(modifier: u64) -> (u32, u32) {
    ((modifier >> 32) as u32, modifier as u32)
}

/// Reconstructs a 64-bit DRM layout modifier from `(modifier_hi, modifier_lo)`.
pub const fn join_modifier(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

/// Whether `modifier` is CPU-mappable directly as linear rows (`LINEAR` or implicit `INVALID`).
pub const fn is_mappable_modifier(modifier: u64) -> bool {
    modifier == DRM_FORMAT_MOD_LINEAR || modifier == DRM_FORMAT_MOD_INVALID
}

/// One `linux_dmabuf` buffer offer announced by `zwlr_screencopy_frame_v1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DmabufOffer {
    pub format: u32,
    pub width: u32,
    pub height: u32,
}

/// Chooses the preferred supported DMA-BUF offer with non-zero dimensions.
pub fn pick_dmabuf_offer(offers: &[DmabufOffer]) -> Option<DmabufOffer> {
    offers
        .iter()
        .copied()
        .filter(|offer| offer.width > 0 && offer.height > 0)
        .filter_map(|offer| drm_format_rank(offer.format).map(|rank| (rank, offer)))
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, offer)| offer)
}

/// Capture buffer path chosen for a screencopy frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapturePath {
    /// Allocate a GBM DMA-BUF buffer and import it via `zwp_linux_dmabuf_v1`.
    Dmabuf(DmabufOffer),
    /// Fall back to a `wl_shm` shared-memory buffer.
    Shm,
}

/// Decides whether a frame should use DMA-BUF capture or fall back to `wl_shm`.
pub fn select_capture_path(
    has_dmabuf_global: bool,
    has_gbm: bool,
    dmabuf_offers: &[DmabufOffer],
) -> CapturePath {
    if !has_dmabuf_global || !has_gbm {
        return CapturePath::Shm;
    }
    match pick_dmabuf_offer(dmabuf_offers) {
        Some(offer) => CapturePath::Dmabuf(offer),
        None => CapturePath::Shm,
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use crate::pixels::to_bgra;
    use crate::WaylandError;
    use std::ffi::{c_char, c_int, c_void, CString};
    use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
    use std::rc::Rc;
    use std::sync::Arc;

    // `<uapi/linux/dma-buf.h>`: `_IOW('b', 0, struct dma_buf_sync)`.
    const DMA_BUF_IOCTL_SYNC: libc::c_ulong = 0x4008_6200;
    pub(crate) const DMA_BUF_SYNC_READ: u64 = 1 << 0;
    pub(crate) const DMA_BUF_SYNC_START: u64 = 0;
    pub(crate) const DMA_BUF_SYNC_END: u64 = 1 << 2;

    // `<gbm.h>` buffer object usage and transfer flags.
    const GBM_BO_USE_RENDERING: u32 = 1 << 2;
    const GBM_BO_USE_LINEAR: u32 = 1 << 4;
    const GBM_BO_TRANSFER_READ: u32 = 1 << 0;

    /// Maximum pixel buffer size accepted (matches the `wl_shm` 256 MiB ceiling).
    const MAX_BUFFER_BYTES: usize = 256 * 1024 * 1024;

    #[repr(C)]
    struct DmaBufSync {
        flags: u64,
    }

    /// Synchronizes CPU cache coherency around reading a mapped DMA-BUF file descriptor.
    pub(crate) fn dma_buf_sync(fd: RawFd, flags: u64) -> Result<(), WaylandError> {
        let sync = DmaBufSync { flags };
        for _ in 0..8 {
            let rc = unsafe { libc::ioctl(fd, DMA_BUF_IOCTL_SYNC as _, &sync) };
            if rc == 0 {
                return Ok(());
            }
            let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if errno == libc::EINTR || errno == libc::EAGAIN {
                continue;
            }
            return Err(WaylandError::CaptureFailed);
        }
        Err(WaylandError::CaptureFailed)
    }

    /// Exported PRIME DMA-BUF handle and plane metadata for downstream zero-copy VA-API/NVENC
    /// import, with on-demand linear CPU readback fallback ([`Self::read_bgra`]).
    #[derive(Debug)]
    pub struct DmabufExport {
        pub fd: OwnedFd,
        pub width: u32,
        pub height: u32,
        pub format: u32,
        pub stride: u32,
        pub offset: u32,
        pub modifier: u64,
        pub y_invert: bool,
        /// Keeps the backing capture slot pinned while downstream consumers hold this export.
        _lease: Option<Arc<()>>,
    }

    impl DmabufExport {
        /// Maps this linear DMA-BUF fd for CPU readback bracketed by `DMA_BUF_IOCTL_SYNC` and
        /// converts rows to tightly packed opaque BGRA. Used as a clean CPU fallback when the
        /// encoder cannot import DMA-BUF directly.
        pub fn read_bgra(&self) -> Result<Vec<u8>, WaylandError> {
            if !is_mappable_modifier(self.modifier) {
                return Err(WaylandError::Format);
            }
            let shm_format = drm_format_to_shm(self.format).ok_or(WaylandError::Format)?;
            let row = (self.width as usize)
                .checked_mul(4)
                .ok_or(WaylandError::Format)?;
            if self.width == 0 || self.height == 0 || (self.stride as usize) < row {
                return Err(WaylandError::Format);
            }
            let data_len = (self.stride as usize)
                .checked_mul(self.height as usize)
                .filter(|&bytes| bytes > 0 && bytes <= MAX_BUFFER_BYTES)
                .ok_or(WaylandError::Format)?;
            let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
            let page_size = usize::try_from(page_size)
                .ok()
                .filter(|&p| p > 0)
                .ok_or(WaylandError::Allocation)?;
            let raw_offset = self.offset as usize;
            let aligned_offset = raw_offset & !(page_size - 1);
            let delta = raw_offset - aligned_offset;
            let map_len = delta
                .checked_add(data_len)
                .filter(|&len| len > 0 && len <= MAX_BUFFER_BYTES + page_size)
                .ok_or(WaylandError::Format)?;

            let fd = self.fd.as_raw_fd();
            dma_buf_sync(fd, DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ)?;
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    map_len,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    fd,
                    aligned_offset as libc::off_t,
                )
            };
            if ptr == libc::MAP_FAILED {
                let _ = dma_buf_sync(fd, DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ);
                return Err(WaylandError::Allocation);
            }
            // SAFETY: `mmap` succeeded for `map_len >= delta + data_len` readable bytes.
            let mapped =
                unsafe { std::slice::from_raw_parts((ptr as *const u8).add(delta), data_len) };
            let converted = to_bgra(
                shm_format,
                mapped,
                self.width,
                self.height,
                self.stride,
                self.y_invert,
            );
            unsafe {
                libc::munmap(ptr, map_len);
            }
            let _ = dma_buf_sync(fd, DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ);
            converted
        }
    }

    #[repr(C)]
    struct GbmDeviceRaw {
        _opaque: [u8; 0],
    }

    #[repr(C)]
    struct GbmBoRaw {
        _opaque: [u8; 0],
    }

    type FnGbmCreateDevice = unsafe extern "C" fn(c_int) -> *mut GbmDeviceRaw;
    type FnGbmDeviceDestroy = unsafe extern "C" fn(*mut GbmDeviceRaw);
    type FnGbmBoCreate =
        unsafe extern "C" fn(*mut GbmDeviceRaw, u32, u32, u32, u32) -> *mut GbmBoRaw;
    type FnGbmBoDestroy = unsafe extern "C" fn(*mut GbmBoRaw);
    type FnGbmBoGetFd = unsafe extern "C" fn(*mut GbmBoRaw) -> c_int;
    type FnGbmBoGetStride = unsafe extern "C" fn(*mut GbmBoRaw) -> u32;
    type FnGbmBoGetOffset = unsafe extern "C" fn(*mut GbmBoRaw, c_int) -> u32;
    type FnGbmBoGetModifier = unsafe extern "C" fn(*mut GbmBoRaw) -> u64;
    type FnGbmBoMap = unsafe extern "C" fn(
        *mut GbmBoRaw,
        u32,
        u32,
        u32,
        u32,
        u32,
        *mut u32,
        *mut *mut c_void,
    ) -> *mut c_void;
    type FnGbmBoUnmap = unsafe extern "C" fn(*mut GbmBoRaw, *mut c_void);

    struct GbmLib {
        _handle: *mut c_void,
        create_device: FnGbmCreateDevice,
        device_destroy: FnGbmDeviceDestroy,
        bo_create: FnGbmBoCreate,
        bo_destroy: FnGbmBoDestroy,
        bo_get_fd: FnGbmBoGetFd,
        bo_get_stride: FnGbmBoGetStride,
        bo_get_offset: FnGbmBoGetOffset,
        bo_get_modifier: FnGbmBoGetModifier,
        bo_map: FnGbmBoMap,
        bo_unmap: FnGbmBoUnmap,
    }

    unsafe fn load_symbol<T>(handle: *mut c_void, name: *const c_char) -> Option<T> {
        const { assert!(std::mem::size_of::<T>() == std::mem::size_of::<*mut c_void>()) };
        let ptr = unsafe { libc::dlsym(handle, name) };
        if ptr.is_null() {
            return None;
        }
        Some(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&ptr) })
    }

    // `libgbm.so.1` loads Mesa DRI/Gallium drivers with global/TLS state; never `dlclose` it.
    unsafe impl Send for GbmLib {}
    unsafe impl Sync for GbmLib {}

    static GBM_LIB: std::sync::OnceLock<Option<GbmLib>> = std::sync::OnceLock::new();

    impl GbmLib {
        fn get() -> Option<&'static Self> {
            GBM_LIB.get_or_init(Self::load).as_ref()
        }

        fn load() -> Option<Self> {
            let handle = unsafe {
                libc::dlopen(c"libgbm.so.1".as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL)
            };
            if handle.is_null() {
                return None;
            }
            unsafe {
                (|| -> Option<Self> {
                    Some(Self {
                        _handle: handle,
                        create_device: load_symbol(handle, c"gbm_create_device".as_ptr())?,
                        device_destroy: load_symbol(handle, c"gbm_device_destroy".as_ptr())?,
                        bo_create: load_symbol(handle, c"gbm_bo_create".as_ptr())?,
                        bo_destroy: load_symbol(handle, c"gbm_bo_destroy".as_ptr())?,
                        bo_get_fd: load_symbol(handle, c"gbm_bo_get_fd".as_ptr())?,
                        bo_get_stride: load_symbol(handle, c"gbm_bo_get_stride".as_ptr())?,
                        bo_get_offset: load_symbol(handle, c"gbm_bo_get_offset".as_ptr())?,
                        bo_get_modifier: load_symbol(handle, c"gbm_bo_get_modifier".as_ptr())?,
                        bo_map: load_symbol(handle, c"gbm_bo_map".as_ptr())?,
                        bo_unmap: load_symbol(handle, c"gbm_bo_unmap".as_ptr())?,
                    })
                })()
            }
        }
    }

    struct GbmDeviceInner {
        lib: &'static GbmLib,
        raw: *mut GbmDeviceRaw,
        _render_fd: OwnedFd,
    }

    impl Drop for GbmDeviceInner {
        fn drop(&mut self) {
            unsafe {
                (self.lib.device_destroy)(self.raw);
            }
        }
    }

    /// A dynamically loaded GBM device backed by a `/dev/dri/renderD*` DRM render node.
    pub(crate) struct GbmDevice {
        inner: Rc<GbmDeviceInner>,
    }

    impl GbmDevice {
        /// Opens the first working `/dev/dri/renderD*` node via `libgbm.so.1`, or returns `None`
        /// when `libgbm.so.1` or DRM render nodes are unavailable.
        pub(crate) fn open() -> Option<Self> {
            let lib = GbmLib::get()?;
            let mut render_nodes = render_node_paths();
            render_nodes.sort();
            for path in render_nodes {
                let Ok(c_path) = CString::new(path) else {
                    continue;
                };
                let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
                if fd < 0 {
                    continue;
                }
                let render_fd = unsafe { OwnedFd::from_raw_fd(fd) };
                let raw = unsafe { (lib.create_device)(render_fd.as_raw_fd()) };
                if !raw.is_null() {
                    return Some(Self {
                        inner: Rc::new(GbmDeviceInner {
                            lib,
                            raw,
                            _render_fd: render_fd,
                        }),
                    });
                }
            }
            None
        }

        /// Allocates a linear, CPU-mappable GBM buffer object for `offer` and exports its PRIME
        /// DMA-BUF file descriptor.
        pub(crate) fn alloc_bo(&self, offer: DmabufOffer) -> Result<GbmBo, WaylandError> {
            if offer.width == 0 || offer.height == 0 || drm_format_to_shm(offer.format).is_none() {
                return Err(WaylandError::Format);
            }
            let approx_bytes = (offer.width as usize)
                .checked_mul(offer.height as usize)
                .and_then(|pixels| pixels.checked_mul(4))
                .ok_or(WaylandError::Format)?;
            if approx_bytes == 0 || approx_bytes > MAX_BUFFER_BYTES {
                return Err(WaylandError::Format);
            }

            let lib = &self.inner.lib;
            // Prefer RENDERING | LINEAR so compositors can GPU-blit into the BO while the host
            // can still CPU-map linear rows; fall back to LINEAR-only if a driver rejects RENDERING.
            let mut raw = unsafe {
                (lib.bo_create)(
                    self.inner.raw,
                    offer.width,
                    offer.height,
                    offer.format,
                    GBM_BO_USE_RENDERING | GBM_BO_USE_LINEAR,
                )
            };
            if raw.is_null() {
                raw = unsafe {
                    (lib.bo_create)(
                        self.inner.raw,
                        offer.width,
                        offer.height,
                        offer.format,
                        GBM_BO_USE_LINEAR,
                    )
                };
            }
            if raw.is_null() {
                return Err(WaylandError::Allocation);
            }

            let raw_fd = unsafe { (lib.bo_get_fd)(raw) };
            if raw_fd < 0 {
                unsafe {
                    (lib.bo_destroy)(raw);
                }
                return Err(WaylandError::Allocation);
            }
            let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
            let stride = unsafe { (lib.bo_get_stride)(raw) };
            let offset = unsafe { (lib.bo_get_offset)(raw, 0) };
            let modifier = unsafe { (lib.bo_get_modifier)(raw) };
            // Construct `GbmBo` immediately so any subsequent validation error drops and frees `raw`.
            let bo = GbmBo {
                device: Rc::clone(&self.inner),
                raw,
                fd,
                width: offer.width,
                height: offer.height,
                format: offer.format,
                stride,
                offset,
                modifier,
            };

            let min_row = offer.width.checked_mul(4).ok_or(WaylandError::Format)?;
            let total_bytes = (stride as usize)
                .checked_mul(offer.height as usize)
                .ok_or(WaylandError::Format)?;
            if stride < min_row || total_bytes == 0 || total_bytes > MAX_BUFFER_BYTES {
                return Err(WaylandError::Format);
            }

            Ok(bo)
        }
    }

    fn render_node_paths() -> Vec<String> {
        let Ok(entries) = std::fs::read_dir("/dev/dri") else {
            return Vec::new();
        };
        entries
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| {
                let name = entry.file_name();
                let name = name.to_str()?;
                if name.starts_with("renderD") {
                    Some(format!("/dev/dri/{name}"))
                } else {
                    None
                }
            })
            .collect()
    }

    /// One allocated GBM buffer object and its exported PRIME DMA-BUF fd.
    pub(crate) struct GbmBo {
        device: Rc<GbmDeviceInner>,
        raw: *mut GbmBoRaw,
        fd: OwnedFd,
        pub(crate) width: u32,
        pub(crate) height: u32,
        pub(crate) format: u32,
        pub(crate) stride: u32,
        pub(crate) offset: u32,
        pub(crate) modifier: u64,
    }

    impl GbmBo {
        pub(crate) fn as_fd(&self) -> BorrowedFd<'_> {
            self.fd.as_fd()
        }

        /// Exports an independent dup'd PRIME DMA-BUF handle for downstream GPU import, holding
        /// `lease` so the compositor capture ring does not overwrite this buffer while in flight.
        pub(crate) fn export(
            &self,
            y_invert: bool,
            lease: Arc<()>,
        ) -> Result<DmabufExport, WaylandError> {
            let fd = self.fd.try_clone().map_err(|_| WaylandError::Allocation)?;
            Ok(DmabufExport {
                fd,
                width: self.width,
                height: self.height,
                format: self.format,
                stride: self.stride,
                offset: self.offset,
                modifier: self.modifier,
                y_invert,
                _lease: Some(lease),
            })
        }

        /// Maps the buffer for CPU reading bracketed by `DMA_BUF_IOCTL_SYNC` start/end read and
        /// converts rows into packed opaque BGRA.
        pub(crate) fn read_bgra(&self, y_invert: bool) -> Result<Vec<u8>, WaylandError> {
            let shm_format = drm_format_to_shm(self.format).ok_or(WaylandError::Format)?;
            dma_buf_sync(self.fd.as_raw_fd(), DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ)?;

            let mut map_stride = 0u32;
            let mut map_data: *mut c_void = std::ptr::null_mut();
            let ptr = unsafe {
                (self.device.lib.bo_map)(
                    self.raw,
                    0,
                    0,
                    self.width,
                    self.height,
                    GBM_BO_TRANSFER_READ,
                    &mut map_stride,
                    &mut map_data,
                )
            };

            let result = if ptr.is_null() {
                Err(WaylandError::Allocation)
            } else {
                let len = (map_stride as usize)
                    .checked_mul(self.height as usize)
                    .filter(|&bytes| bytes > 0 && bytes <= MAX_BUFFER_BYTES);
                let converted = match len {
                    Some(bytes) => {
                        let data = unsafe { std::slice::from_raw_parts(ptr as *const u8, bytes) };
                        to_bgra(
                            shm_format,
                            data,
                            self.width,
                            self.height,
                            map_stride,
                            y_invert,
                        )
                    }
                    None => Err(WaylandError::Format),
                };
                unsafe {
                    (self.device.lib.bo_unmap)(self.raw, map_data);
                }
                converted
            };

            let _ = dma_buf_sync(self.fd.as_raw_fd(), DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ);
            result
        }
    }

    impl Drop for GbmBo {
        fn drop(&mut self) {
            unsafe {
                (self.device.lib.bo_destroy)(self.raw);
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux::DmabufExport;
#[cfg(target_os = "linux")]
pub(crate) use linux::{
    dma_buf_sync, GbmBo, GbmDevice, DMA_BUF_SYNC_END, DMA_BUF_SYNC_READ, DMA_BUF_SYNC_START,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drm_fourcc_mapping_and_ranking_prefer_native_bgra_layouts() {
        assert_eq!(DRM_FORMAT_XRGB8888, 0x3432_5258);
        assert_eq!(DRM_FORMAT_ARGB8888, 0x3432_5241);
        assert_eq!(DRM_FORMAT_XBGR8888, 0x3432_4258);
        assert_eq!(DRM_FORMAT_ABGR8888, 0x3432_4241);

        assert_eq!(
            drm_format_to_shm(DRM_FORMAT_XRGB8888),
            Some(ShmFormat::Xrgb8888)
        );
        assert_eq!(
            drm_format_to_shm(DRM_FORMAT_ARGB8888),
            Some(ShmFormat::Xrgb8888)
        );
        assert_eq!(
            drm_format_to_shm(DRM_FORMAT_XBGR8888),
            Some(ShmFormat::Xbgr8888)
        );
        assert_eq!(
            drm_format_to_shm(DRM_FORMAT_ABGR8888),
            Some(ShmFormat::Xbgr8888)
        );
        // 10-bit XRGB2101010 (`XR30`) is not converted directly.
        assert_eq!(drm_format_to_shm(fourcc(b"XR30")), None);

        assert!(
            drm_format_rank(DRM_FORMAT_XRGB8888).unwrap()
                < drm_format_rank(DRM_FORMAT_ARGB8888).unwrap()
        );
        assert!(
            drm_format_rank(DRM_FORMAT_ARGB8888).unwrap()
                < drm_format_rank(DRM_FORMAT_XBGR8888).unwrap()
        );
        assert!(
            drm_format_rank(DRM_FORMAT_XBGR8888).unwrap()
                < drm_format_rank(DRM_FORMAT_ABGR8888).unwrap()
        );
    }

    #[test]
    fn modifier_splitting_joining_and_mappability_roundtrip() {
        let vendor_tiled = 0x0100_0000_0000_0001_u64;
        let (hi, lo) = split_modifier(vendor_tiled);
        assert_eq!(hi, 0x0100_0000);
        assert_eq!(lo, 0x0000_0001);
        assert_eq!(join_modifier(hi, lo), vendor_tiled);

        assert!(is_mappable_modifier(DRM_FORMAT_MOD_LINEAR));
        assert!(is_mappable_modifier(DRM_FORMAT_MOD_INVALID));
        assert!(!is_mappable_modifier(vendor_tiled));
    }

    #[test]
    fn capture_path_falls_back_to_shm_whenever_dmabuf_gbm_or_offers_are_unavailable() {
        let offers = [
            DmabufOffer {
                format: fourcc(b"XR30"),
                width: 1920,
                height: 1080,
            },
            DmabufOffer {
                format: DRM_FORMAT_ABGR8888,
                width: 1920,
                height: 1080,
            },
            DmabufOffer {
                format: DRM_FORMAT_XRGB8888,
                width: 1920,
                height: 1080,
            },
        ];

        assert_eq!(
            select_capture_path(true, true, &offers),
            CapturePath::Dmabuf(DmabufOffer {
                format: DRM_FORMAT_XRGB8888,
                width: 1920,
                height: 1080,
            })
        );
        // Missing zwp_linux_dmabuf_v1 global -> WlShm fallback.
        assert_eq!(select_capture_path(false, true, &offers), CapturePath::Shm);
        // Missing libgbm.so.1 / render node -> WlShm fallback.
        assert_eq!(select_capture_path(true, false, &offers), CapturePath::Shm);
        // No supported DRM format or zero dimensions -> WlShm fallback.
        assert_eq!(
            select_capture_path(
                true,
                true,
                &[
                    DmabufOffer {
                        format: fourcc(b"XR30"),
                        width: 1920,
                        height: 1080,
                    },
                    DmabufOffer {
                        format: DRM_FORMAT_XRGB8888,
                        width: 0,
                        height: 1080,
                    },
                ]
            ),
            CapturePath::Shm
        );
        assert_eq!(select_capture_path(true, true, &[]), CapturePath::Shm);
    }
}
