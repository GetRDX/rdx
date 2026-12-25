//! The system's openh264, opened at run time and, once taken, never closed: the functions taken
//! from it must outlive every encoder and decoder. Only a library that was taken is kept; where
//! none was, the next call looks again, so openh264 installed while a process runs (the app's
//! one instance) is found at its next session.

use crate::abi::{check, DecoderHandle, EncoderHandle, Release, Version, KNOWN};
use std::ffi::{c_int, c_long, c_void, CStr, CString};
use std::sync::{Mutex, PoisonError};

/// The library's four constructors and destructors, of one release line of [`KNOWN`] whose
/// version it reported.
pub(crate) struct Codec {
    pub release: Release,
    pub version: Version,
    pub create_encoder: unsafe extern "C" fn(*mut *mut EncoderHandle) -> c_int,
    pub destroy_encoder: unsafe extern "C" fn(*mut EncoderHandle),
    pub create_decoder: unsafe extern "C" fn(*mut *mut DecoderHandle) -> c_long,
    pub destroy_decoder: unsafe extern "C" fn(*mut DecoderHandle),
}

impl Codec {
    /// What the logs call it: "openh264 2.4.1 (libopenh264.so.7)".
    pub fn name(&self) -> String {
        format!("openh264 {} ({})", self.version, self.release.file)
    }
}

/// The openh264 of this computer: the newest line of [`KNOWN`] whose library loads and reports a
/// version of that line. Err says why none did, line by line; the next call looks again.
pub(crate) fn codec() -> Result<&'static Codec, String> {
    static CODEC: Mutex<Option<&'static Codec>> = Mutex::new(None);
    let mut taken = CODEC.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(codec) = *taken {
        return Ok(codec);
    }
    let mut reasons = Vec::new();
    for release in KNOWN {
        match load(release) {
            Ok(codec) => {
                // Kept for the life of the process, as its library is.
                let codec: &'static Codec = Box::leak(Box::new(codec));
                *taken = Some(codec);
                return Ok(codec);
            }
            Err(reason) => reasons.push(reason),
        }
    }
    Err(format!(
        "no openh264 RDX takes was found ({})",
        reasons.join("; ")
    ))
}

/// What [`codec`] found, for a log line: its name, or why there is none.
pub fn describe() -> Result<String, String> {
    codec().map(Codec::name)
}

fn load(release: Release) -> Result<Codec, String> {
    let library = Library::open(release.file)?;
    // SAFETY: each type is the C declaration of its symbol in every release of KNOWN
    // (codec_api.h): `void WelsGetCodecVersionEx (OpenH264Version*)`, `int WelsCreateSVCEncoder
    // (ISVCEncoder**)`, `void WelsDestroySVCEncoder (ISVCEncoder*)`, `long WelsCreateDecoder
    // (ISVCDecoder**)`, `void WelsDestroyDecoder (ISVCDecoder*)`.
    let codec = unsafe {
        let version_of: unsafe extern "C" fn(*mut Version) =
            library.function("WelsGetCodecVersionEx")?;
        let mut version = Version::default();
        version_of(&mut version);
        check(&release, version)?;
        Codec {
            release,
            version,
            create_encoder: library.function("WelsCreateSVCEncoder")?,
            destroy_encoder: library.function("WelsDestroySVCEncoder")?,
            create_decoder: library.function("WelsCreateDecoder")?,
            destroy_decoder: library.function("WelsDestroyDecoder")?,
        }
    };
    // Taken: its functions are now the codec's, so the library stays open for good.
    std::mem::forget(library);
    Ok(codec)
}

/// A shared library opened by file name, closed again when dropped: one that was taken is
/// forgotten instead.
struct Library {
    name: &'static str,
    handle: *mut c_void,
}

impl Library {
    fn open(name: &'static str) -> Result<Library, String> {
        let path = CString::new(name).map_err(|_| format!("{name} holds a NUL"))?;
        // SAFETY: a NUL-terminated name; RTLD_LOCAL keeps the library's symbols out of the
        // process's global namespace.
        let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if handle.is_null() {
            return Err(format!("{name} could not be loaded ({})", last_error()));
        }
        Ok(Library { name, handle })
    }

    /// The function `symbol` as the type `F`.
    ///
    /// # Safety
    ///
    /// `F` must be the `unsafe extern "C" fn` type of the C declaration of `symbol`.
    unsafe fn function<F: Copy>(&self, symbol: &str) -> Result<F, String> {
        assert_eq!(size_of::<F>(), size_of::<*mut c_void>());
        let name = CString::new(symbol).map_err(|_| format!("{symbol} holds a NUL"))?;
        // SAFETY: an open handle and a NUL-terminated name.
        let address = unsafe { libc::dlsym(self.handle, name.as_ptr()) };
        if address.is_null() {
            return Err(format!("{} has no {symbol}", self.name));
        }
        // SAFETY: a non-null address of `symbol`, read as the pointer type the caller vouches
        // for; both are one pointer wide (asserted above).
        Ok(unsafe { std::mem::transmute_copy::<*mut c_void, F>(&address) })
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: a handle this library opened, closed once; nothing taken from a library that
        // is dropped (one that was refused) is kept.
        unsafe { libc::dlclose(self.handle) };
    }
}

fn last_error() -> String {
    // SAFETY: dlerror returns NULL or a NUL-terminated string valid until the next dl call on
    // this thread; it is copied at once.
    let message = unsafe { libc::dlerror() };
    if message.is_null() {
        return "no reason given".to_owned();
    }
    // SAFETY: as above.
    unsafe { CStr::from_ptr(message) }
        .to_string_lossy()
        .into_owned()
}
