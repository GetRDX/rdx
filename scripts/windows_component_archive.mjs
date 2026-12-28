/**
 * The Windows component archive both packagers share (`package_windows_host.mjs`, `package_windows_app.mjs`): the PE
 * boundary an executable must pass, the system libraries it may import, and the deterministic USTAR-in-gzip archive
 * with the tree digest the CLI pins (`crates/rdx/src/windows_component_archive.rs`).
 */
import { createHash } from "node:crypto";
import { createReadStream, createWriteStream } from "node:fs";
import { join } from "node:path";
import { Readable } from "node:stream";
import { pipeline } from "node:stream/promises";
import { createGzip } from "node:zlib";

const SYSTEM_DLLS = new Set([
  "advapi32.dll", "bcrypt.dll", "bcryptprimitives.dll", "cabinet.dll", "combase.dll", "comctl32.dll",
  "comdlg32.dll", "crypt32.dll",
  "d3d11.dll", "dbghelp.dll", "dnsapi.dll", "dwmapi.dll", "dxgi.dll", "gdi32.dll", "imm32.dll", "iphlpapi.dll", "kernel32.dll",
  "msdmo.dll", "msvcp140.dll", "msvcrt.dll", "ncrypt.dll", "netapi32.dll", "ntdll.dll", "ole32.dll",
  "oleaut32.dll", "opengl32.dll", "psapi.dll", "rpcrt4.dll", "secur32.dll", "setupapi.dll",
  "shcore.dll", "shell32.dll", "shlwapi.dll", "ucrtbase.dll", "user32.dll", "userenv.dll", "version.dll",
  "vcruntime140.dll", "vcruntime140_1.dll", "winhttp.dll", "winmm.dll", "wintrust.dll", "ws2_32.dll", "wtsapi32.dll",
]);

/** A bounded PE32+ x86_64 executable with an entry in executable code, an import table and no delay imports. */
export function executableArchitecture(bytes) {
  const fail = () => { throw new Error("Expected a bounded PE32+ x86_64 executable"); };
  if (bytes.length < 0x100 || bytes.readUInt16LE(0) !== 0x5a4d) fail();
  const pe = bytes.readUInt32LE(0x3c);
  if (pe < 0x40 || pe > bytes.length - 24 || bytes.readUInt32LE(pe) !== 0x4550) fail();
  const coff = pe + 4;
  const sections = bytes.readUInt16LE(coff + 2);
  const optionalSize = bytes.readUInt16LE(coff + 16);
  const characteristics = bytes.readUInt16LE(coff + 18);
  const optional = coff + 20;
  if (bytes.readUInt16LE(coff) !== 0x8664 || !sections || sections > 96 ||
      !(characteristics & 0x0002) || (characteristics & 0x2000) || optionalSize < 128 ||
      optional > bytes.length - optionalSize || bytes.readUInt16LE(optional) !== 0x20b ||
      optional + optionalSize + sections * 40 > bytes.length) fail();
  const directoryCount = bytes.readUInt32LE(optional + 108);
  if (directoryCount < 2 || directoryCount > Math.floor((optionalSize - 112) / 8)) fail();
  if (directoryCount > 13) {
    const delayImportDirectory = optional + 112 + 13 * 8;
    if (bytes.readUInt32LE(delayImportDirectory) !== 0 || bytes.readUInt32LE(delayImportDirectory + 4) !== 0) fail();
  }
  const entry = bytes.readUInt32LE(optional + 16);
  const sectionTable = optional + optionalSize;
  const sectionHeaders = [];
  for (let index = 0; index < sections; index++) {
    const start = sectionTable + index * 40;
    const virtualSize = bytes.readUInt32LE(start + 8);
    const virtualAddress = bytes.readUInt32LE(start + 12);
    const rawSize = bytes.readUInt32LE(start + 16);
    const rawOffset = bytes.readUInt32LE(start + 20);
    if (rawSize && (rawOffset > bytes.length || rawSize > bytes.length - rawOffset)) fail();
    sectionHeaders.push({ virtualSize, virtualAddress, rawSize, rawOffset, flags: bytes.readUInt32LE(start + 36) });
  }
  const offsetFor = (rva, count) => {
    const section = sectionHeaders.find(item => rva >= item.virtualAddress &&
      rva - item.virtualAddress <= item.rawSize && count <= item.rawSize - (rva - item.virtualAddress));
    if (!section) fail();
    return section.rawOffset + rva - section.virtualAddress;
  };
  if (!entry || !sectionHeaders.some(item => (item.flags & 0x20000000) &&
      entry >= item.virtualAddress && entry - item.virtualAddress < Math.min(item.virtualSize, item.rawSize))) fail();
  const importRva = bytes.readUInt32LE(optional + 120);
  const importSize = bytes.readUInt32LE(optional + 124);
  if (!importRva || importSize < 40 || importSize > 1024 * 1024) fail();
  const imports = [];
  let terminated = false;
  for (let index = 0; index + 20 <= importSize; index += 20) {
    const descriptor = offsetFor(importRva + index, 20);
    const fields = Array.from({ length: 5 }, (_, field) => bytes.readUInt32LE(descriptor + field * 4));
    if (fields.every(value => value === 0)) { terminated = true; break; }
    const nameOffset = offsetFor(fields[3], 1);
    const end = bytes.indexOf(0, nameOffset);
    if (end < 0 || end - nameOffset > 127) fail();
    const name = bytes.toString("ascii", nameOffset, end);
    offsetFor(fields[3], end - nameOffset + 1);
    if (!/^[A-Za-z0-9_.-]+\.(?:dll|drv)$/i.test(name) || name.includes("..")) fail();
    imports.push(name);
  }
  if (!terminated || !imports.length) fail();
  return { component: "x86_64", imports: [...new Set(imports)].sort() };
}

export function systemDependencies(imports) {
  const disallowed = imports.filter(name => !SYSTEM_DLLS.has(name.toLowerCase()) &&
      !/^(api-ms-win|ext-ms-win)-[a-z0-9-]+\.dll$/i.test(name));
  if (!imports.length || disallowed.length) {
    const suffix = disallowed.length ? `: ${disallowed.join(", ")}` : "";
    throw new Error(`A component imports a non-system or unsupported library${suffix}`);
  }
  return imports;
}

export function treeDigest(entries, rootName) {
  const rows = [ [rootName, "directory"], ...entries.map(entry => entry.type === "directory"
    ? [`${rootName}/${entry.path}`, "directory"]
    : [`${rootName}/${entry.path}`, "file", entry.size, entry.sha256]) ];
  rows.sort((left, right) => {
    if (left[0] < right[0]) return -1;
    if (left[0] > right[0]) return 1;
    return 0;
  });
  return createHash("sha256").update(JSON.stringify(rows), "utf8").digest("hex");
}

function tarHeader(name, size, directory) {
  if (!/^[\x20-\x7e]+$/.test(name)) throw new Error("Archive path must be printable ASCII");
  const header = Buffer.alloc(512);
  const path = directory ? `${name}/` : name;
  let basename = path;
  let prefix = "";
  if (Buffer.byteLength(path) > 100) {
    const slash = path.lastIndexOf("/", Math.min(path.length - 2, 155));
    if (slash < 1) throw new Error("Archive path exceeds USTAR bounds");
    prefix = path.slice(0, slash);
    basename = path.slice(slash + 1);
  }
  if (Buffer.byteLength(basename) > 100 || Buffer.byteLength(prefix) > 155) throw new Error("Archive path exceeds USTAR bounds");
  header.write(basename, 0, "ascii");
  header.write(prefix, 345, "ascii");
  const octal = (value, offset, width) => {
    const digits = value.toString(8);
    if (digits.length > width - 1) throw new Error("Archive member exceeds USTAR size bounds");
    header.write(digits.padStart(width - 1, "0"), offset, "ascii");
  };
  octal(directory || /\.exe$/i.test(name) ? 0o755 : 0o644, 100, 8);
  octal(0, 108, 8);
  octal(0, 116, 8);
  octal(size, 124, 12);
  octal(0, 136, 12);
  header.fill(0x20, 148, 156);
  header[156] = directory ? 0x35 : 0x30;
  header.write("ustar", 257, "ascii");
  header.write("00", 263, "ascii");
  octal(header.reduce((sum, byte) => sum + byte, 0), 148, 8);
  return header;
}

export async function archiveBundle(bundle, entries, archive, rootName) {
  let expandedBytes = 0;
  async function* blocks() {
    for (const entry of [{ path: "", type: "directory" }, ...entries]) {
      const name = entry.path ? `${rootName}/${entry.path}` : rootName;
      const directory = entry.type === "directory";
      const size = directory ? 0 : entry.size;
      expandedBytes += 512 + Math.ceil(size / 512) * 512;
      yield tarHeader(name, size, directory);
      if (directory) continue;
      for await (const bytes of createReadStream(join(bundle, entry.path))) yield bytes;
      const padding = (512 - size % 512) % 512;
      if (padding) yield Buffer.alloc(padding);
    }
    expandedBytes += 1024;
    yield Buffer.alloc(1024);
  }
  await pipeline(Readable.from(blocks()), createGzip({ mtime: 0 }), createWriteStream(archive, { flags: "wx" }));
  return expandedBytes;
}
