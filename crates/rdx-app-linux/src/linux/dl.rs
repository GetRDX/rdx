//! Shared libraries opened at run time: libepoxy's GL entry points.
//!
//! A library is never closed: the functions taken from it must outlive every caller.

use std::ffi::{c_void, CStr, CString};

pub struct Library {
    name: &'static str,
    handle: *mut c_void,
}

impl Library {
    /// Opens `name` (a file name the dynamic linker looks up), or says why it could not.
    pub fn open(name: &'static str) -> Result<Library, String> {
        let path = CString::new(name).map_err(|_| format!("{name} holds a NUL"))?;
        // SAFETY: a NUL-terminated name; RTLD_NOW resolves everything at once, RTLD_LOCAL
        // keeps the library's symbols out of the process's global namespace.
        let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if handle.is_null() {
            return Err(format!("{name} could not be loaded ({})", last_error()));
        }
        Ok(Library { name, handle })
    }

    /// The address `symbol` names: a function's, or a variable's.
    pub fn address(&self, symbol: &str) -> Result<*mut c_void, String> {
        let name = CString::new(symbol).map_err(|_| format!("{symbol} holds a NUL"))?;
        // SAFETY: an open handle and a NUL-terminated name.
        let address = unsafe { libc::dlsym(self.handle, name.as_ptr()) };
        if address.is_null() {
            return Err(format!("{} has no {symbol}", self.name));
        }
        Ok(address)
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
