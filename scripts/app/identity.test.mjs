import assert from "node:assert/strict";
import { mkdtemp, mkdir, readFile, readdir, stat, writeFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import test from "node:test";
import { stampAppIdentity, checkAppIdentity } from "./identity.mjs";

const ARM64 = 0x0100000c;
const X86_64 = 0x01000007;
const X86_64_ALL = 3;

// What macOS remembers each app by. Computed independently with Python's uuid.uuid5 over
// "<bundle id>\0<path in the bundle>\0<architecture>" in the namespace the retired viewer used; a change here makes
// every Mac ask for Local Network access again.
const PINNED = {
  development: { identifier: "dev.panicisreal.rdx.app.development", name: "RDX Development",
    arm64: "08F25800-9A7B-5748-923F-D25037BAEDDA", x86_64: "BD5A6109-A5E2-5594-A912-D49EEFB8511E" },
  release: { identifier: "dev.panicisreal.rdx.app.release", name: "RDX", arm64: "B4E7BB6F-BF53-56A7-AB26-B05F61B1438B" },
};

/** One load command, padded by its caller to the 8-byte alignment 64-bit Mach-O requires. */
function command(type, payload) {
  const header = Buffer.alloc(8);
  header.writeUInt32LE(type, 0);
  header.writeUInt32LE(8 + payload.length, 4);
  return Buffer.concat([header, payload]);
}
const SEGMENT = command(0x19, Buffer.alloc(64, 0x11));
const LINKER_UUID = Buffer.alloc(16, 0x4c);
const uuidCommand = (uuid = LINKER_UUID) => command(0x1b, uuid);
// Where a fixture built as [SEGMENT, uuidCommand, SEGMENT] holds its 16 UUID bytes.
const UUID_OFFSET = 32 + SEGMENT.length + 8;

/** A thin Mach-O: header, load commands, then bytes standing in for code. */
function thin(commands, { cpu = ARM64, subtype = 0, kind = 2, magic = 0xfeedfacf } = {}) {
  const body = Buffer.concat(commands);
  const header = Buffer.alloc(32);
  [magic, cpu, subtype, kind, commands.length, body.length, 0x00200085, 0].forEach((value, index) => header.writeUInt32LE(value, index * 4));
  return Buffer.concat([header, body, Buffer.alloc(48, 0xc0)]);
}
const executable = options => thin([SEGMENT, uuidCommand(), SEGMENT], options);

/** A universal file: a big-endian header with one entry per slice, then the slices. */
function fat(slices, { magic = 0xcafebabe, cpus = slices.map(slice => slice.readUInt32LE(4)) } = {}) {
  const header = Buffer.alloc(8 + slices.length * 20);
  header.writeUInt32BE(magic, 0);
  header.writeUInt32BE(slices.length, 4);
  let offset = header.length;
  slices.forEach((slice, index) => {
    [cpus[index], slice.readUInt32LE(8), offset, slice.length, 3].forEach((value, field) => header.writeUInt32BE(value, 8 + index * 20 + field * 4));
    offset += slice.length;
  });
  return Buffer.concat([header, ...slices]);
}

const uuidAt = (bytes, offset = UUID_OFFSET) => bytes.subarray(offset, offset + 16).toString("hex").toUpperCase()
  .replace(/^(.{8})(.{4})(.{4})(.{4})(.{12})$/, "$1-$2-$3-$4-$5");

/** An app bundle whose executable is `bytes`, beside a framework the stamp must leave alone. */
async function appBundle(t, name, bytes) {
  const bundle = await mkdtemp(join(tmpdir(), "rdx-app-uuid-"));
  t.after(() => rm(bundle, { recursive: true, force: true }));
  for (const [path, contents] of [[`Contents/MacOS/${name}`, bytes], ["Contents/Frameworks/Other.dylib", executable({ kind: 6 })]]) {
    await mkdir(dirname(join(bundle, path)), { recursive: true });
    await writeFile(join(bundle, path), contents, { mode: 0o755 });
  }
  return bundle;
}

async function snapshot(directory, prefix = "") {
  const found = {};
  for (const entry of (await readdir(directory, { withFileTypes: true })).sort((a, b) => a.name.localeCompare(b.name))) {
    const path = join(directory, entry.name);
    if (entry.isDirectory()) Object.assign(found, await snapshot(path, `${prefix}${entry.name}/`));
    else found[`${prefix}${entry.name}`] = { bytes: await readFile(path), mode: (await stat(path)).mode };
  }
  return found;
}

test("each channel's app gets the UUID every earlier build stamped, and a changed one fails the check", async t => {
  for (const { identifier, name, arm64 } of Object.values(PINNED)) {
    const bundle = await appBundle(t, name, executable());
    await stampAppIdentity(bundle, identifier, name);
    const file = join(bundle, "Contents/MacOS", name);
    const stamped = await readFile(file);
    assert.equal(uuidAt(stamped), arm64);
    assert.deepEqual((await checkAppIdentity(bundle, identifier, name)).failures, []);
    stamped[UUID_OFFSET] ^= 1;
    await writeFile(file, stamped);
    assert.equal((await checkAppIdentity(bundle, identifier, name)).failures.length, 1);
  }
});

test("app UUID varies with identifier, executable path and architecture", async t => {
  const seen = new Set();
  for (const [identifier, name, cpu, subtype] of [
    ["dev.panicisreal.rdx.app.development", "RDX Development", ARM64, 0],
    ["invalid.identity", "RDX Development", ARM64, 0],
    ["dev.panicisreal.rdx.app.development", "Other", ARM64, 0],
    ["dev.panicisreal.rdx.app.development", "RDX Development", X86_64, X86_64_ALL],
  ]) {
    const bundle = await appBundle(t, name, executable({ cpu, subtype }));
    await stampAppIdentity(bundle, identifier, name);
    seen.add(uuidAt(await readFile(join(bundle, "Contents/MacOS", name))));
  }
  assert.equal(seen.size, 4);
});

test("a universal executable gets one name-based UUID per slice, and nothing but those bytes changes", async t => {
  const { identifier, name, arm64, x86_64 } = PINNED.development;
  const slices = [executable(), executable({ cpu: X86_64, subtype: X86_64_ALL })];
  const bundle = await appBundle(t, name, fat(slices));
  const before = await snapshot(bundle);
  await stampAppIdentity(bundle, identifier, name);
  const after = await snapshot(bundle);
  const path = `Contents/MacOS/${name}`;
  const header = 8 + 2 * 20;
  const offsets = [header + UUID_OFFSET, header + slices[0].length + UUID_OFFSET];
  const found = offsets.map(offset => uuidAt(after[path].bytes, offset));
  assert.deepEqual(found, [arm64, x86_64]);
  // RFC 9562 version 5 (name-based, SHA-1) in the RFC variant, which is what dyld and dwarfdump expect of any UUID.
  for (const uuid of found) assert.match(uuid, /^[0-9A-F]{8}-[0-9A-F]{4}-5[0-9A-F]{3}-[89AB][0-9A-F]{3}-[0-9A-F]{12}$/);
  assert.deepEqual(Object.keys(after), Object.keys(before));
  for (const [file, { bytes, mode }] of Object.entries(after)) {
    assert.equal(mode, before[file].mode, file);
    const expected = Buffer.from(before[file].bytes);
    if (file === path) for (const offset of offsets) bytes.copy(expected, offset, offset, offset + 16);
    assert.ok(bytes.equals(expected), file);
  }
  assert.deepEqual((await checkAppIdentity(bundle, identifier, name)).failures, []);
});

test("an executable that is not a recognised 64-bit little-endian Mach-O with one LC_UUID is refused, with nothing stamped", async t => {
  const arm64 = executable();
  const sized = (bytes, offset, value) => { const copy = Buffer.from(bytes); copy.writeUInt32LE(value, offset); return copy; };
  // Each case with the reason it must be refused for, so none passes because of an unrelated defect in its fixture.
  const unrecognised = [
    [/no LC_UUID/, thin([SEGMENT, SEGMENT])],
    [/more than one LC_UUID/, thin([uuidCommand(), uuidCommand()])],
    [/LC_UUID has an unexpected size/, thin([command(0x1b, Buffer.alloc(24, 1))])],
    [/not a thin or universal 64-bit little-endian/, executable({ magic: 0xfeedface })],
    [/not a thin or universal 64-bit little-endian/, executable({ magic: 0xcffaedfe })],
    [/not a thin or universal 64-bit little-endian/, Buffer.alloc(64, "#!/bin/sh\n")],
    [/not a thin or universal 64-bit little-endian/, fat([arm64], { magic: 0xcafebabf })],
    [/shorter than a Mach-O header/, arm64.subarray(0, 16)],
    [/not an executable/, executable({ kind: 6 })],
    [/unrecognised architecture/, executable({ subtype: 2 })],
    [/unrecognised architecture/, executable({ cpu: 7 })],
    [/unrecognised architecture/, fat([arm64], { cpus: [X86_64] })],
    [/load commands run past the end/, arm64.subarray(0, UUID_OFFSET + 8)],
    [/malformed load command/, sized(arm64, 16, 4)],
    [/malformed load command/, sized(arm64, 36, 0)],
    [/lists no slices/, Buffer.concat([fat([]), Buffer.alloc(64)])],
    [/slice lies outside the file/, fat([arm64]).subarray(0, 100)],
    [/repeats an architecture/, fat([arm64, executable()])],
  ];
  const { identifier, name } = PINNED.development;
  const path = `Contents/MacOS/${name}`;
  for (const [index, [reason, bytes]] of unrecognised.entries()) {
    const bundle = await appBundle(t, name, bytes);
    const before = await snapshot(bundle);
    const refusal = error => error.message.startsWith(`${path}: `) && reason.test(error.message);
    await assert.rejects(stampAppIdentity(bundle, identifier, name), refusal, `case ${index}`);
    assert.deepEqual(await snapshot(bundle), before, `case ${index}`);
    await assert.rejects(checkAppIdentity(bundle, identifier, name), refusal, `case ${index}`);
  }
});

test("what cannot be read is named by its place in the bundle, never by its absolute path", async t => {
  const { identifier, name } = PINNED.development;
  const bundle = await appBundle(t, name, executable());
  await rm(join(bundle, "Contents/MacOS", name));
  const refusal = error => error.message === `Contents/MacOS/${name}: cannot be read (ENOENT)`;
  await assert.rejects(stampAppIdentity(bundle, identifier, name), refusal);
  await assert.rejects(checkAppIdentity(bundle, identifier, name), refusal);
});

// The Electron interface stamps its four helpers too: each is an app of its own whose executable's name carries its
// role in parentheses, as Electron's packager names them. A name that could reach outside Contents/MacOS stays refused.
test("a helper whose name carries its role in parentheses is stamped, and a name with a path in it is refused", async t => {
  const identifier = "dev.panicisreal.rdx.interface.development.helper.gpu";
  const name = "RDX Interface Helper (GPU)";
  const bundle = await appBundle(t, name, executable());
  await stampAppIdentity(bundle, identifier, name);
  assert.deepEqual((await checkAppIdentity(bundle, identifier, name)).failures, []);
  assert.notEqual(uuidAt(await readFile(join(bundle, "Contents/MacOS", name))), uuidAt(executable()));
  for (const bad of ["../RDX Interface", "Helper/(GPU)", "(GPU)", "Helper (GPU)\n"]) {
    await assert.rejects(stampAppIdentity(bundle, identifier, bad), /invalid app identity/, bad);
  }
});
