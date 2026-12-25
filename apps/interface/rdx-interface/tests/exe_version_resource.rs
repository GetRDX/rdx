//! Protects #725: the taskbar, Task Manager and file properties name the product, not the
//! binary. It reads the real built program through Windows' own version API, as Explorer does.
#![cfg(windows)]

use std::{ffi::c_void, os::windows::ffi::OsStrExt, ptr};
use windows_sys::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FF_PRERELEASE, VS_FIXEDFILEINFO,
    VerQueryValueW,
};

const FIXED_FILE_INFO_SIGNATURE: u32 = 0xFEEF_04BD;
const PRODUCT_NAME: &str = "RDX";

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// The program's version block, as the bytes `VerQueryValueW` reads.
fn version_block() -> Vec<u8> {
    let path: Vec<u16> = std::path::Path::new(env!("CARGO_BIN_EXE_rdx-interface"))
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    // SAFETY: `path` is a NUL-terminated wide string that outlives the call.
    let size = unsafe { GetFileVersionInfoSizeW(path.as_ptr(), ptr::null_mut()) };
    assert_ne!(size, 0, "rdx-interface.exe carries no version resource");
    let mut block = vec![0u8; size as usize];
    // SAFETY: `block` holds `size` writable bytes, which is what the call is told it may fill.
    let read = unsafe { GetFileVersionInfoW(path.as_ptr(), 0, size, block.as_mut_ptr().cast()) };
    assert_ne!(read, 0, "the version resource could not be read");
    block
}

/// A pointer to and length of one entry of the block, by its sub-block path.
fn query(block: &[u8], sub_block: &str) -> (*const c_void, u32) {
    let name = wide(sub_block);
    let mut found: *mut c_void = ptr::null_mut();
    let mut len = 0u32;
    // SAFETY: `block` is a block `GetFileVersionInfoW` filled, `name` is NUL-terminated, and
    // both out parameters are valid for writes.
    let ok = unsafe { VerQueryValueW(block.as_ptr().cast(), name.as_ptr(), &mut found, &mut len) };
    assert_ne!(ok, 0, "the version resource has no {sub_block}");
    (found, len)
}

fn string_value(block: &[u8], table: &str, key: &str) -> String {
    let (found, len) = query(block, &format!("\\StringFileInfo\\{table}\\{key}"));
    // SAFETY: on success the pointer addresses `len` UTF-16 units inside `block`, which
    // outlives this read.
    let units = unsafe { std::slice::from_raw_parts(found.cast::<u16>(), len as usize) };
    String::from_utf16_lossy(units.strip_suffix(&[0]).unwrap_or(units))
}

/// The first language and code page the resource lists, spelled as its string table is keyed.
fn string_table_name(block: &[u8]) -> String {
    let (found, len) = query(block, "\\VarFileInfo\\Translation");
    assert!(len >= 4, "the translation entry is empty");
    // SAFETY: the entry holds at least one (language, code page) pair of two u16 inside `block`.
    let pair = unsafe { std::slice::from_raw_parts(found.cast::<u16>(), 2) };
    format!("{:04x}{:04x}", pair[0], pair[1])
}

fn fixed_info(block: &[u8]) -> VS_FIXEDFILEINFO {
    let (found, len) = query(block, "\\");
    assert_eq!(len as usize, size_of::<VS_FIXEDFILEINFO>());
    // SAFETY: the root entry is a VS_FIXEDFILEINFO of that size inside `block`; it may be
    // unaligned, so it is read by value.
    unsafe { ptr::read_unaligned(found.cast::<VS_FIXEDFILEINFO>()) }
}

#[test]
fn exe_names_the_product_with_the_package_version() {
    let block = version_block();
    let table = string_table_name(&block);
    let text = |key| string_value(&block, &table, key);
    let version = env!("CARGO_PKG_VERSION");
    assert_eq!(text("FileDescription"), PRODUCT_NAME);
    assert_eq!(text("ProductName"), PRODUCT_NAME);
    assert_eq!(text("ProductVersion"), version);
    assert_eq!(text("FileVersion"), version);
}

#[test]
fn exe_fixed_version_is_the_package_version_and_flags_a_prerelease() {
    let info = fixed_info(&version_block());
    let number = |part: &str| part.parse::<u32>().expect("a numeric version part");
    let major_minor =
        number(env!("CARGO_PKG_VERSION_MAJOR")) << 16 | number(env!("CARGO_PKG_VERSION_MINOR"));
    let patch = number(env!("CARGO_PKG_VERSION_PATCH")) << 16;
    assert_eq!(info.dwSignature, FIXED_FILE_INFO_SIGNATURE);
    assert_eq!(
        (info.dwFileVersionMS, info.dwFileVersionLS),
        (major_minor, patch)
    );
    assert_eq!(
        (info.dwProductVersionMS, info.dwProductVersionLS),
        (major_minor, patch)
    );
    let is_prerelease = !env!("CARGO_PKG_VERSION_PRE").is_empty();
    assert_eq!(info.dwFileFlags & VS_FF_PRERELEASE != 0, is_prerelease);
}
