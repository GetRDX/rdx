#!/usr/bin/env node
/**
 * The RDX app's own Mach-O identity.
 *
 * macOS tracks Local Network permission by the main executable's UUID as well as by the code signature, and an
 * executable whose UUID changes with every link looks like a new program to it (Apple TN3179, TN3178). codesign
 * keeps the UUID and Apple has no tool to set it, so the bundle step rewrites it here, before anything is hashed or
 * signed, to one derived from the identifier, the executable's path and the architecture: one channel gives one UUID
 * in every build. Screen Recording and Accessibility are unaffected: TCC matches the code signature's designated
 * requirement, which names the identifier and the certificate, never the UUID.
 */
import { createHash } from "node:crypto";
import { lstat, readFile, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

const ARCHITECTURES = { 0x0100000c: { 0: "arm64" }, 0x01000007: { 3: "x86_64" } };
const CAPABILITY_BITS = 0xff000000;
const MACHO_64 = 0xfeedfacf;
const UNIVERSAL = 0xcafebabe;
const EXECUTABLE = 2;
const LC_UUID = 0x1b;
const LC_UUID_SIZE = 24;
const HEADER_SIZE = 32;
const UNIVERSAL_ENTRY_SIZE = 20;
const UUID_SIZE = 16;
// Random, and fixed for good: the retired Electron viewer's namespace, which the app has always used. Changing it
// changes every app's identity, and each Mac asks again.
const NAMESPACE = Buffer.from("b854326340534111b06781348ad7d63f", "hex");

/**
 * RFC 9562 version 5 (name-based, SHA-1) over the namespace and "<bundle id>\0<path in the bundle>\0<architecture>",
 * with the version and variant bits set.
 */
function derivedUuid(bundleId, path, architecture) {
  const uuid = createHash("sha1").update(NAMESPACE).update([bundleId, path, architecture].join("\0")).digest().subarray(0, UUID_SIZE);
  uuid[6] = (uuid[6] & 0x0f) | 0x50;
  uuid[8] = (uuid[8] & 0x3f) | 0x80;
  return uuid;
}

const formatUuid = uuid => uuid.toString("hex").toUpperCase().replace(/^(.{8})(.{4})(.{4})(.{4})(.{12})$/, "$1-$2-$3-$4-$5");

/** Where each Mach-O of a thin or universal file lies. A universal header is big-endian whatever its slices are. */
function slices(bytes) {
  if (bytes.length < HEADER_SIZE) throw new Error("shorter than a Mach-O header");
  if (bytes.readUInt32LE(0) === MACHO_64) return [{ offset: 0, size: bytes.length }];
  if (bytes.readUInt32BE(0) !== UNIVERSAL) throw new Error("not a thin or universal 64-bit little-endian Mach-O file");
  const count = bytes.readUInt32BE(4);
  const table = 8 + count * UNIVERSAL_ENTRY_SIZE;
  if (count < 1 || table > bytes.length) throw new Error("universal header lists no slices it holds");
  return Array.from({ length: count }, (_, index) => {
    const [cpu, offset, size] = [0, 8, 12].map(field => bytes.readUInt32BE(8 + index * UNIVERSAL_ENTRY_SIZE + field));
    if (offset < table || size < HEADER_SIZE || offset + size > bytes.length) throw new Error("universal slice lies outside the file");
    return { offset, size, cpu };
  });
}

/** Offsets, in one thin Mach-O, of the UUID bytes of every LC_UUID load command. */
function uuidOffsets(macho) {
  const end = HEADER_SIZE + macho.readUInt32LE(20);
  if (end > macho.length) throw new Error("load commands run past the end of the file");
  const found = [];
  let cursor = HEADER_SIZE;
  for (let remaining = macho.readUInt32LE(16); remaining > 0; remaining -= 1) {
    const size = cursor + 8 <= end ? macho.readUInt32LE(cursor + 4) : 0;
    if (size < 8 || size % 8 || cursor + size > end) throw new Error("malformed load command");
    if (macho.readUInt32LE(cursor) === LC_UUID) {
      if (size !== LC_UUID_SIZE) throw new Error("LC_UUID has an unexpected size");
      found.push(cursor + 8);
    }
    cursor += size;
  }
  return found;
}

/** One slice's architecture and where its UUID is. Anything but an executable with exactly one LC_UUID is refused. */
function sliceUuid(bytes, { offset, size, cpu }) {
  const macho = bytes.subarray(offset, offset + size);
  if (macho.readUInt32LE(0) !== MACHO_64) throw new Error("universal slice is not 64-bit little-endian Mach-O");
  const architecture = ARCHITECTURES[macho.readUInt32LE(4)]?.[(macho.readUInt32LE(8) & ~CAPABILITY_BITS) >>> 0];
  if (!architecture || (cpu !== undefined && cpu !== macho.readUInt32LE(4))) throw new Error("unrecognised architecture");
  if (macho.readUInt32LE(12) !== EXECUTABLE) throw new Error("not an executable");
  const found = uuidOffsets(macho);
  if (found.length !== 1) throw new Error(found.length ? "more than one LC_UUID load command" : "no LC_UUID load command");
  return { architecture, offset: offset + found[0] };
}

function machoUuids(bytes) {
  const found = slices(bytes).map(slice => sliceUuid(bytes, slice));
  if (new Set(found.map(({ architecture }) => architecture)).size !== found.length) throw new Error("universal file repeats an architecture");
  return found;
}

/** A refusal names a place in the bundle. A filesystem error's own text holds the absolute path, so only its code is kept. */
const refusal = (place, error) => new Error(`${place}: ${error.code ? `cannot be read (${error.code})` : error.message}`);

async function readExecutable(bundle, path) {
  try {
    if (!(await lstat(join(bundle, path))).isFile()) throw new Error("not a regular file");
    const bytes = await readFile(join(bundle, path));
    return { bytes, uuids: machoUuids(bytes) };
  } catch (error) {
    throw refusal(path, error);
  }
}

// A name may hold parentheses: Electron's helpers are "<App> Helper (GPU)" and the like.
function executablePath(identifier, name) {
  if (!/^[A-Za-z0-9.-]+$/.test(identifier) || !/^[A-Za-z0-9][A-Za-z0-9 _()-]*$/.test(name))
    throw new Error("invalid app identity");
  return `Contents/MacOS/${name}`;
}

/** Rewrite each LC_UUID of the app's executable to the one derived for it. Every slice is read before any byte is written. */
export async function stampAppIdentity(bundle, identifier, name) {
  const path = executablePath(identifier, name);
  const { bytes, uuids } = await readExecutable(bundle, path);
  for (const { architecture, offset } of uuids) derivedUuid(identifier, path, architecture).copy(bytes, offset);
  await writeFile(join(bundle, path), bytes);
}

/** What the app's executable carries, and a failure for each slice whose UUID is not the derived one. */
export async function checkAppIdentity(bundle, identifier, name) {
  const path = executablePath(identifier, name);
  const { bytes, uuids } = await readExecutable(bundle, path);
  const result = { executables: [], failures: [] };
  for (const { architecture, offset } of uuids) {
    const uuid = bytes.subarray(offset, offset + UUID_SIZE);
    result.executables.push({ path, architecture, uuid: formatUuid(uuid) });
    if (!uuid.equals(derivedUuid(identifier, path, architecture)))
      result.failures.push(`${path} (${architecture}): its UUID is not the one derived for this identifier, executable and architecture`);
  }
  return result;
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
  try {
    const [action, bundle, identifier, name, ...extra] = process.argv.slice(2);
    if (!["stamp", "check", "inspect"].includes(action) || !bundle || !identifier || !name || extra.length)
      throw new Error("usage: identity.mjs stamp|check|inspect BUNDLE IDENTIFIER EXECUTABLE");
    if (action === "stamp") await stampAppIdentity(bundle, identifier, name);
    const report = await checkAppIdentity(bundle, identifier, name);
    console.log(JSON.stringify(report));
    if (action !== "inspect" && report.failures.length) process.exitCode = 1;
  } catch (error) {
    console.error(error.code ? `app identity file unavailable (${error.code})` : error.message);
    process.exitCode = 1;
  }
}
