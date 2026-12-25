// Turns an `.ico` file into a compiled Win32 resource (`.res`) that the MSVC linker takes as
// an input, so an executable carries its icon without `rc.exe` or a resource crate. Each
// build script that needs it `include!`s this file; the layout follows Microsoft's
// "Resource File Formats" (RESOURCEHEADER) and "Icons" (GRPICONDIR) documentation.

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
/// The group's id. Explorer and the taskbar show the icon group with the lowest id.
const GROUP_ICON_ID: u16 = 1;
/// US English, the language `rc.exe` assigns without a LANGUAGE statement.
const LANGUAGE_EN_US: u16 = 0x0409;
/// MOVEABLE | DISCARDABLE, what `rc.exe` sets on an icon image.
const ICON_MEMORY_FLAGS: u16 = 0x1010;
/// MOVEABLE | PURE | DISCARDABLE, what `rc.exe` sets on an icon group.
const GROUP_MEMORY_FLAGS: u16 = 0x1030;
/// A numeric type or name in a resource header is `0xFFFF` and then the id.
const ORDINAL_MARKER: u16 = 0xFFFF;
/// The `.ico` entry and the group entry share their first 12 bytes (dimensions, colours, planes,
/// bit count, byte count); the last field is `dwImageOffset` (4) or `nId` (2).
const ENTRY_FIELDS_LEN: usize = 12;
const ICO_ENTRY_LEN: usize = 16;
const ICO_HEADER_LEN: usize = 6;

fn read_u16(bytes: &[u8], at: usize) -> Result<u16, String> {
    bytes
        .get(at..at + 2)
        .map(|field| u16::from_le_bytes([field[0], field[1]]))
        .ok_or_else(|| "the icon file is truncated".to_owned())
}

fn read_u32(bytes: &[u8], at: usize) -> Result<u32, String> {
    bytes
        .get(at..at + 4)
        .map(|field| u32::from_le_bytes([field[0], field[1], field[2], field[3]]))
        .ok_or_else(|| "the icon file is truncated".to_owned())
}

fn pad_to_dword(out: &mut Vec<u8>) {
    out.resize(out.len().next_multiple_of(4), 0);
}

/// Appends one resource: its header (numeric type and name), then its data, each DWORD
/// aligned.
fn push_resource(out: &mut Vec<u8>, kind: u16, id: u16, flags: u16, language: u16, data: &[u8]) {
    const HEADER_LEN: u32 = 32;
    out.extend((data.len() as u32).to_le_bytes());
    out.extend(HEADER_LEN.to_le_bytes());
    for field in [ORDINAL_MARKER, kind, ORDINAL_MARKER, id] {
        out.extend(field.to_le_bytes());
    }
    out.extend(0u32.to_le_bytes()); // DataVersion
    out.extend(flags.to_le_bytes());
    out.extend(language.to_le_bytes());
    out.extend(0u32.to_le_bytes()); // Version
    out.extend(0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    pad_to_dword(out);
}

/// Builds the `.res` for an `.ico`: the empty first resource every `.res` starts with, one
/// `RT_ICON` per image (ids 1..=n, in file order) and one `RT_GROUP_ICON` that lists them.
pub fn ico_to_res(ico: &[u8]) -> Result<Vec<u8>, String> {
    if read_u16(ico, 0)? != 0 || read_u16(ico, 2)? != 1 {
        return Err("not an icon file".to_owned());
    }
    let count = usize::from(read_u16(ico, 4)?);
    if count == 0 {
        return Err("the icon file holds no images".to_owned());
    }
    let mut res = Vec::new();
    // The empty entry is all zeros, language included: it marks the file as 32-bit.
    push_resource(&mut res, 0, 0, 0, 0, &[]);
    let mut group = Vec::new();
    group.extend_from_slice(&ico[..ICO_HEADER_LEN]);
    for index in 0..count {
        let entry = ICO_HEADER_LEN + index * ICO_ENTRY_LEN;
        let size = read_u32(ico, entry + 8)? as usize;
        let offset = read_u32(ico, entry + 12)? as usize;
        let image = offset
            .checked_add(size)
            .and_then(|end| ico.get(offset..end))
            .ok_or_else(|| "an icon image lies outside the file".to_owned())?;
        let id = u16::try_from(index + 1).map_err(|_| "too many icon images".to_owned())?;
        push_resource(
            &mut res,
            RT_ICON,
            id,
            ICON_MEMORY_FLAGS,
            LANGUAGE_EN_US,
            image,
        );
        group.extend_from_slice(&ico[entry..entry + ENTRY_FIELDS_LEN]);
        group.extend(id.to_le_bytes());
    }
    push_resource(
        &mut res,
        RT_GROUP_ICON,
        GROUP_ICON_ID,
        GROUP_MEMORY_FLAGS,
        LANGUAGE_EN_US,
        &group,
    );
    Ok(res)
}

/// What a build script for a Windows MSVC executable calls: compiles the icon into
/// `out_dir/rdx-icon.res` and links it into the crate's binaries. Does nothing for other
/// targets.
pub fn link_exe_icon(manifest_dir: &str, out_dir: &str) {
    use std::{env, fs, path::Path};
    let icon = Path::new(manifest_dir).join("../../assets/icon/rdx.ico");
    let generator = Path::new(manifest_dir).join("../../assets/icon/ico_to_res.rs");
    println!("cargo:rerun-if-changed={}", icon.display());
    println!("cargo:rerun-if-changed={}", generator.display());
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows")
        || env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc")
    {
        return;
    }
    let ico = fs::read(&icon).expect("the RDX icon is unreadable");
    let res = ico_to_res(&ico).expect("the RDX icon is not a valid .ico");
    let path = Path::new(out_dir).join("rdx-icon.res");
    fs::write(&path, res).expect("the icon resource could not be written");
    println!("cargo:rustc-link-arg-bins={}", path.display());
}
