//! libva opened at run time. `libva.so.2` and `libva-drm.so.2` are loaded once per process with
//! dlopen and never unloaded, and every entry point this crate calls is resolved up front, so a
//! library that lacks one is refused before anything is called.

use super::ffi::*;
use crate::error::Unavailable;
use std::ffi::{c_char, c_int, c_uint, c_void, CStr, CString};
use std::sync::OnceLock;

const LIBVA: &str = "libva.so.2";
const LIBVA_DRM: &str = "libva-drm.so.2";

/// The libva functions this crate calls, resolved from the loaded libraries.
pub(crate) struct Library {
    pub get_display_drm: unsafe extern "C" fn(c_int) -> VADisplay,
    pub initialize: unsafe extern "C" fn(VADisplay, *mut c_int, *mut c_int) -> VAStatus,
    pub terminate: unsafe extern "C" fn(VADisplay) -> VAStatus,
    pub error_str: unsafe extern "C" fn(VAStatus) -> *const c_char,
    pub query_vendor_string: unsafe extern "C" fn(VADisplay) -> *const c_char,
    pub set_info_callback:
        unsafe extern "C" fn(VADisplay, VAMessageCallback, *mut c_void) -> VAMessageCallback,
    pub max_num_profiles: unsafe extern "C" fn(VADisplay) -> c_int,
    pub max_num_entrypoints: unsafe extern "C" fn(VADisplay) -> c_int,
    pub max_num_image_formats: unsafe extern "C" fn(VADisplay) -> c_int,
    pub query_config_profiles:
        unsafe extern "C" fn(VADisplay, *mut VAProfile, *mut c_int) -> VAStatus,
    pub query_config_entrypoints:
        unsafe extern "C" fn(VADisplay, VAProfile, *mut VAEntrypoint, *mut c_int) -> VAStatus,
    pub get_config_attributes: unsafe extern "C" fn(
        VADisplay,
        VAProfile,
        VAEntrypoint,
        *mut VAConfigAttrib,
        c_int,
    ) -> VAStatus,
    pub query_image_formats:
        unsafe extern "C" fn(VADisplay, *mut VAImageFormat, *mut c_int) -> VAStatus,
    pub create_config: unsafe extern "C" fn(
        VADisplay,
        VAProfile,
        VAEntrypoint,
        *mut VAConfigAttrib,
        c_int,
        *mut VAConfigID,
    ) -> VAStatus,
    pub destroy_config: unsafe extern "C" fn(VADisplay, VAConfigID) -> VAStatus,
    pub create_surfaces: unsafe extern "C" fn(
        VADisplay,
        c_uint,
        c_uint,
        c_uint,
        *mut VASurfaceID,
        c_uint,
        *mut c_void,
        c_uint,
    ) -> VAStatus,
    pub destroy_surfaces: unsafe extern "C" fn(VADisplay, *mut VASurfaceID, c_int) -> VAStatus,
    pub create_context: unsafe extern "C" fn(
        VADisplay,
        VAConfigID,
        c_int,
        c_int,
        c_int,
        *mut VASurfaceID,
        c_int,
        *mut VAContextID,
    ) -> VAStatus,
    pub destroy_context: unsafe extern "C" fn(VADisplay, VAContextID) -> VAStatus,
    pub create_buffer: unsafe extern "C" fn(
        VADisplay,
        VAContextID,
        VABufferType,
        c_uint,
        c_uint,
        *mut c_void,
        *mut VABufferID,
    ) -> VAStatus,
    pub destroy_buffer: unsafe extern "C" fn(VADisplay, VABufferID) -> VAStatus,
    pub map_buffer: unsafe extern "C" fn(VADisplay, VABufferID, *mut *mut c_void) -> VAStatus,
    pub unmap_buffer: unsafe extern "C" fn(VADisplay, VABufferID) -> VAStatus,
    pub begin_picture: unsafe extern "C" fn(VADisplay, VAContextID, VASurfaceID) -> VAStatus,
    pub render_picture:
        unsafe extern "C" fn(VADisplay, VAContextID, *mut VABufferID, c_int) -> VAStatus,
    pub end_picture: unsafe extern "C" fn(VADisplay, VAContextID) -> VAStatus,
    pub sync_surface: unsafe extern "C" fn(VADisplay, VASurfaceID) -> VAStatus,
    pub derive_image: unsafe extern "C" fn(VADisplay, VASurfaceID, *mut VAImage) -> VAStatus,
    pub create_image:
        unsafe extern "C" fn(VADisplay, *mut VAImageFormat, c_int, c_int, *mut VAImage) -> VAStatus,
    pub get_image: unsafe extern "C" fn(
        VADisplay,
        VASurfaceID,
        c_int,
        c_int,
        c_uint,
        c_uint,
        VAImageID,
    ) -> VAStatus,
    pub put_image: unsafe extern "C" fn(
        VADisplay,
        VASurfaceID,
        VAImageID,
        c_int,
        c_int,
        c_uint,
        c_uint,
        c_int,
        c_int,
        c_uint,
        c_uint,
    ) -> VAStatus,
    pub destroy_image: unsafe extern "C" fn(VADisplay, VAImageID) -> VAStatus,
    /// Optional (`libva >= 1.1`): exports a decoded surface as DRM PRIME DMA-BUF descriptors.
    pub export_surface_handle:
        Option<unsafe extern "C" fn(VADisplay, VASurfaceID, u32, u32, *mut c_void) -> VAStatus>,
}

/// The process's libva, loaded on first use; the same answer every time after.
pub(crate) fn library() -> Result<&'static Library, Unavailable> {
    static LIBRARY: OnceLock<Result<Library, Unavailable>> = OnceLock::new();
    LIBRARY.get_or_init(load).as_ref().map_err(Clone::clone)
}

/// A handle of dlopen, never closed: the functions taken from it must outlive every caller.
struct Handle {
    name: &'static str,
    handle: *mut c_void,
}

impl Handle {
    fn open(name: &'static str) -> Result<Handle, Unavailable> {
        let path = CString::new(name).expect("library names hold no NUL");
        // SAFETY: a NUL-terminated name; RTLD_NOW resolves everything at once, RTLD_LOCAL keeps
        // libva's symbols out of the process's global namespace.
        let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if handle.is_null() {
            return Err(Unavailable::Library {
                name,
                detail: last_dl_error(),
            });
        }
        Ok(Handle { name, handle })
    }

    /// The function `symbol` as the type `F`, an `unsafe extern "C" fn` of the header's
    /// signature.
    ///
    /// # Safety
    /// `F` must be a function pointer type matching the C declaration of `symbol`.
    unsafe fn function<F: Copy>(&self, symbol: &'static str) -> Result<F, Unavailable> {
        assert_eq!(std::mem::size_of::<F>(), std::mem::size_of::<*mut c_void>());
        let name = CString::new(symbol).expect("symbol names hold no NUL");
        // SAFETY: an open handle and a NUL-terminated name.
        let address = unsafe { libc::dlsym(self.handle, name.as_ptr()) };
        if address.is_null() {
            return Err(Unavailable::Symbol {
                library: self.name,
                symbol,
            });
        }
        // SAFETY: a non-null address of `symbol`, read as the pointer type the caller vouches
        // for; both are one pointer wide (asserted above).
        Ok(unsafe { std::mem::transmute_copy::<*mut c_void, F>(&address) })
    }
}

fn last_dl_error() -> String {
    // SAFETY: dlerror returns NULL or a NUL-terminated string valid until the next dl call on
    // this thread; it is copied at once.
    let message = unsafe { libc::dlerror() };
    if message.is_null() {
        return "no reason given".into();
    }
    // SAFETY: as above.
    unsafe { CStr::from_ptr(message) }
        .to_string_lossy()
        .into_owned()
}

fn load() -> Result<Library, Unavailable> {
    let va = Handle::open(LIBVA)?;
    let drm = Handle::open(LIBVA_DRM)?;
    // SAFETY: each type below is the function pointer type of the libva 2 declaration of the
    // symbol it is resolved for (va.h, va_drm.h).
    unsafe {
        Ok(Library {
            get_display_drm: drm.function("vaGetDisplayDRM")?,
            initialize: va.function("vaInitialize")?,
            terminate: va.function("vaTerminate")?,
            error_str: va.function("vaErrorStr")?,
            query_vendor_string: va.function("vaQueryVendorString")?,
            set_info_callback: va.function("vaSetInfoCallback")?,
            max_num_profiles: va.function("vaMaxNumProfiles")?,
            max_num_entrypoints: va.function("vaMaxNumEntrypoints")?,
            max_num_image_formats: va.function("vaMaxNumImageFormats")?,
            query_config_profiles: va.function("vaQueryConfigProfiles")?,
            query_config_entrypoints: va.function("vaQueryConfigEntrypoints")?,
            get_config_attributes: va.function("vaGetConfigAttributes")?,
            query_image_formats: va.function("vaQueryImageFormats")?,
            create_config: va.function("vaCreateConfig")?,
            destroy_config: va.function("vaDestroyConfig")?,
            create_surfaces: va.function("vaCreateSurfaces")?,
            destroy_surfaces: va.function("vaDestroySurfaces")?,
            create_context: va.function("vaCreateContext")?,
            destroy_context: va.function("vaDestroyContext")?,
            create_buffer: va.function("vaCreateBuffer")?,
            destroy_buffer: va.function("vaDestroyBuffer")?,
            map_buffer: va.function("vaMapBuffer")?,
            unmap_buffer: va.function("vaUnmapBuffer")?,
            begin_picture: va.function("vaBeginPicture")?,
            render_picture: va.function("vaRenderPicture")?,
            end_picture: va.function("vaEndPicture")?,
            sync_surface: va.function("vaSyncSurface")?,
            derive_image: va.function("vaDeriveImage")?,
            create_image: va.function("vaCreateImage")?,
            get_image: va.function("vaGetImage")?,
            put_image: va.function("vaPutImage")?,
            destroy_image: va.function("vaDestroyImage")?,
            export_surface_handle: va.function("vaExportSurfaceHandle").ok(),
        })
    }
}

impl Library {
    /// libva's own words for a status.
    pub(crate) fn describe(&self, status: VAStatus) -> String {
        // SAFETY: vaErrorStr returns a static NUL-terminated string for any status.
        let text = unsafe { (self.error_str)(status) };
        if text.is_null() {
            return "unknown error".into();
        }
        // SAFETY: as above.
        unsafe { CStr::from_ptr(text) }
            .to_string_lossy()
            .into_owned()
    }
}
