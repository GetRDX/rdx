//! Points the `rdx` URL scheme at this executable for this account, in
//! `HKEY_CURRENT_USER\Software\Classes`, which needs no administrator rights
//! ([`crate::window::scheme`] has the values). Only a value that differs is written. A
//! failure is said once in the log and is no failure of the app, which runs without the
//! scheme.

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{ERROR_SUCCESS, WIN32_ERROR};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
    KEY_QUERY_VALUE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE,
};

use super::bridge::debug_line;
use crate::window::scheme::{values, Value};

/// What the log says this module's line is of.
const LOG: &str = "scheme";

/// Makes the scheme start this executable, as the app starts.
pub fn register() {
    if let Err(reason) = point_at_this_executable() {
        debug_line(LOG, &format!("the rdx scheme was not registered: {reason}"));
    }
}

pub(super) fn point_at_this_executable() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|error| error.kind().to_string())?;
    let exe = exe.to_str().ok_or("the app's path is not Unicode")?;
    let values = values(exe).ok_or("the app's path cannot be quoted")?;
    for value in &values {
        write_if_different(value).map_err(|error| format!("{}: {error}", value.key))?;
    }
    Ok(())
}

/// An open key of this account's, closed when dropped.
struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: the key this value opened, closed once.
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

/// Opens `path` under `HKEY_CURRENT_USER`, made where it is missing.
fn open(path: &str) -> windows::core::Result<Key> {
    let path = HSTRING::from(path);
    let mut key = HKEY::default();
    // SAFETY: a key of this account's, with a name and a result that live for the call.
    unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            &path,
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_QUERY_VALUE | KEY_SET_VALUE,
            None,
            &mut key,
            None,
        )
    }
    .ok()?;
    Ok(Key(key))
}

fn write_if_different(value: &Value) -> windows::core::Result<()> {
    let key = open(value.key)?;
    let name = HSTRING::from(value.name);
    let wanted: Vec<u16> = value.data.encode_utf16().collect();
    if read(&key, &name).as_deref() == Some(wanted.as_slice()) {
        return Ok(());
    }
    let bytes: Vec<u8> = wanted
        .iter()
        .chain(std::iter::once(&0))
        .flat_map(|unit| unit.to_le_bytes())
        .collect();
    // SAFETY: a string value of the key opened above, with data that lives for the call.
    unsafe { RegSetValueExW(key.0, &name, None, REG_SZ, Some(&bytes)) }.ok()
}

/// The string `name` of `key` holds, without its terminator; None where it holds none.
fn read(key: &Key, name: &HSTRING) -> Option<Vec<u16>> {
    let mut kind = REG_VALUE_TYPE::default();
    let mut size = 0u32;
    // SAFETY: asks only the size and kind, into locals that live for the call.
    let asked =
        unsafe { RegQueryValueExW(key.0, name, None, Some(&mut kind), None, Some(&mut size)) };
    if !is_string(asked, kind) {
        return None;
    }
    let mut data = vec![0u16; (size as usize).div_ceil(2)];
    let mut filled = u32::try_from(data.len() * 2).ok()?;
    // SAFETY: the data goes into a buffer of `filled` bytes that lives for the call.
    let read = unsafe {
        RegQueryValueExW(
            key.0,
            name,
            None,
            Some(&mut kind),
            Some(data.as_mut_ptr().cast()),
            Some(&mut filled),
        )
    };
    if !is_string(read, kind) {
        return None;
    }
    data.truncate(filled as usize / 2);
    while data.last() == Some(&0) {
        data.pop();
    }
    Some(data)
}

fn is_string(status: WIN32_ERROR, kind: REG_VALUE_TYPE) -> bool {
    status == ERROR_SUCCESS && kind == REG_SZ
}
