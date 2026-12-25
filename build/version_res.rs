// Builds a compiled Win32 version resource (`.res`) that the MSVC linker takes as an input, so
// an executable names the product in the taskbar, Task Manager and file properties without
// `rc.exe` or a resource crate. The layout follows Microsoft's "VS_VERSIONINFO",
// "VS_FIXEDFILEINFO", "StringFileInfo", "StringTable", "String", "VarFileInfo" and "Var"
// structure documentation, and "Resource File Formats" for the `.res` file itself. Like the
// icon's generator (`assets/icon/ico_to_res.rs`), each build script that needs it includes this
// file, but inside a module (`mod version_res { include!(..); }`), so that its helpers do not
// meet the icon generator's of the same names; the entry point is `link_exe_version`.

/// `RT_VERSION`.
const RT_VERSION: u16 = 16;
/// The id `rc.exe` gives a `VERSIONINFO` resource, and the one Windows looks for.
const VERSION_RESOURCE_ID: u16 = 1;
/// MOVEABLE | PURE, what `rc.exe` sets on a `VERSIONINFO` resource.
const VERSION_MEMORY_FLAGS: u16 = 0x0030;
/// A numeric type or name in a resource header is `0xFFFF` and then the id.
const ORDINAL_MARKER: u16 = 0xFFFF;
/// US English, the language `rc.exe` assigns without a LANGUAGE statement.
const LANGUAGE_EN_US: u16 = 0x0409;
/// Unicode, the code page a string table of UTF-16 text names.
const CODE_PAGE_UNICODE: u16 = 0x04B0;
/// The product every RDX component belongs to.
const PRODUCT_NAME: &str = "RDX";

/// A block's `wType`: 1 when its value is text, 0 when it is binary or absent.
const TYPE_BINARY: u16 = 0;
const TYPE_TEXT: u16 = 1;
const VS_FIXEDFILEINFO_LEN: u16 = 52;
const FIXED_FILE_INFO_SIGNATURE: u32 = 0xFEEF_04BD;
/// The structure version `VS_FIXEDFILEINFO` has had since it began.
const FIXED_FILE_INFO_STRUC_VERSION: u32 = 0x0001_0000;
/// Every flag bit that `dwFileFlags` is allowed to set.
const FILE_FLAGS_MASK: u32 = 0x3F;
const VS_FF_PRERELEASE: u32 = 0x2;
const VOS_NT_WINDOWS32: u32 = 0x0004_0004;
const VFT_APP: u32 = 1;

/// The version fields a package gives Cargo, as the resource needs them.
struct PackageVersion {
    full: String,
    major: u16,
    minor: u16,
    patch: u16,
    is_prerelease: bool,
}

fn version_part(name: &str) -> u16 {
    let text = std::env::var(name).unwrap_or_else(|_| panic!("Cargo provides {name}"));
    text.parse()
        .unwrap_or_else(|_| panic!("{name} is {text:?}, not a number a version resource holds"))
}

fn package_version() -> PackageVersion {
    PackageVersion {
        full: std::env::var("CARGO_PKG_VERSION").expect("Cargo provides CARGO_PKG_VERSION"),
        major: version_part("CARGO_PKG_VERSION_MAJOR"),
        minor: version_part("CARGO_PKG_VERSION_MINOR"),
        patch: version_part("CARGO_PKG_VERSION_PATCH"),
        is_prerelease: !std::env::var("CARGO_PKG_VERSION_PRE")
            .expect("Cargo provides CARGO_PKG_VERSION_PRE")
            .is_empty(),
    }
}

fn pad_to_dword(out: &mut Vec<u8>) {
    out.resize(out.len().next_multiple_of(4), 0);
}

fn utf16_nul(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// One block of a version resource: `wLength`, `wValueLength`, `wType`, the key, then the value
/// and the children, each DWORD aligned. `wLength` stops at the end of the last child or value,
/// leaving out the padding after it: the parent pads before its next child.
fn block(key: &str, value_len: u16, kind: u16, value: &[u8], children: &[Vec<u8>]) -> Vec<u8> {
    let mut out = vec![0u8; 2]; // wLength, filled in once the block is complete
    out.extend(value_len.to_le_bytes());
    out.extend(kind.to_le_bytes());
    out.extend(utf16_nul(key).into_iter().flat_map(u16::to_le_bytes));
    pad_to_dword(&mut out);
    out.extend_from_slice(value);
    for child in children {
        pad_to_dword(&mut out);
        out.extend_from_slice(child);
    }
    let length = u16::try_from(out.len()).expect("a version block is under 64 KiB");
    out[..2].copy_from_slice(&length.to_le_bytes());
    out
}

/// A `String` entry: its length is counted in UTF-16 units, the closing NUL included.
fn string_entry(key: &str, value: &str) -> Vec<u8> {
    let units = utf16_nul(value);
    let value_len = u16::try_from(units.len()).expect("a version string is under 64 Ki units");
    let bytes: Vec<u8> = units.into_iter().flat_map(u16::to_le_bytes).collect();
    block(key, value_len, TYPE_TEXT, &bytes, &[])
}

fn fixed_file_info(version: &PackageVersion) -> Vec<u8> {
    let major_minor = u32::from(version.major) << 16 | u32::from(version.minor);
    let patch = u32::from(version.patch) << 16;
    let flags = if version.is_prerelease {
        VS_FF_PRERELEASE
    } else {
        0
    };
    let fields = [
        FIXED_FILE_INFO_SIGNATURE,
        FIXED_FILE_INFO_STRUC_VERSION,
        major_minor, // dwFileVersionMS
        patch,       // dwFileVersionLS
        major_minor, // dwProductVersionMS
        patch,       // dwProductVersionLS
        FILE_FLAGS_MASK,
        flags,
        VOS_NT_WINDOWS32,
        VFT_APP,
        0, // dwFileSubtype
        0, // dwFileDateMS
        0, // dwFileDateLS
    ];
    let bytes: Vec<u8> = fields.into_iter().flat_map(u32::to_le_bytes).collect();
    assert_eq!(bytes.len(), usize::from(VS_FIXEDFILEINFO_LEN));
    bytes
}

/// The `VS_VERSIONINFO` data: the fixed numbers, the strings Explorer and Task Manager show,
/// and the language and code page that name the string table.
fn version_info(file_description: &str, binary_name: &str, version: &PackageVersion) -> Vec<u8> {
    // The string table is keyed by the language and the code page, and `Translation` lists the
    // same pair, so that both come from the two constants.
    let table_key = format!("{LANGUAGE_EN_US:04X}{CODE_PAGE_UNICODE:04X}");
    let strings = [
        string_entry("FileDescription", file_description),
        string_entry("FileVersion", &version.full),
        string_entry("InternalName", binary_name),
        string_entry("OriginalFilename", &format!("{binary_name}.exe")),
        string_entry("ProductName", PRODUCT_NAME),
        string_entry("ProductVersion", &version.full),
    ];
    let string_table = block(&table_key, 0, TYPE_TEXT, &[], &strings);
    let string_file_info = block("StringFileInfo", 0, TYPE_TEXT, &[], &[string_table]);
    let mut pair = LANGUAGE_EN_US.to_le_bytes().to_vec();
    pair.extend(CODE_PAGE_UNICODE.to_le_bytes());
    let translation = block("Translation", pair.len() as u16, TYPE_BINARY, &pair, &[]);
    let var_file_info = block("VarFileInfo", 0, TYPE_TEXT, &[], &[translation]);
    block(
        "VS_VERSION_INFO",
        VS_FIXEDFILEINFO_LEN,
        TYPE_BINARY,
        &fixed_file_info(version),
        &[string_file_info, var_file_info],
    )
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

/// What a build script for a Windows MSVC executable calls: compiles the package's version
/// into `out_dir/rdx-version.res`, with `file_description` as the name Windows shows for the
/// program, and links it into the crate's binaries. Does nothing for other targets.
pub fn link_exe_version(file_description: &str, binary_name: &str, out_dir: &str) {
    use std::{env, fs, path::Path};
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows")
        || env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc")
    {
        return;
    }
    let data = version_info(file_description, binary_name, &package_version());
    let mut res = Vec::new();
    // The empty entry is all zeros, language included: it marks the file as 32-bit.
    push_resource(&mut res, 0, 0, 0, 0, &[]);
    push_resource(
        &mut res,
        RT_VERSION,
        VERSION_RESOURCE_ID,
        VERSION_MEMORY_FLAGS,
        LANGUAGE_EN_US,
        &data,
    );
    let path = Path::new(out_dir).join("rdx-version.res");
    fs::write(&path, res).expect("the version resource could not be written");
    println!("cargo:rustc-link-arg-bins={}", path.display());
}
