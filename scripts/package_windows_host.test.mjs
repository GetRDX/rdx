import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { mkdtemp, mkdir, readFile, readdir, rm, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { readValidated, writeAtomic } from "./package_windows_app.mjs";
import { archiveBundle, executableArchitecture, treeDigest } from "./windows_component_archive.mjs";
import { mediaArchitecture, parseArgs, startupArchitecture, validateHostComponent } from "./package_windows_host.mjs";

function pe(dll = false) {
  const bytes = Buffer.alloc(0x400);
  bytes.writeUInt16LE(0x5a4d, 0);
  bytes.writeUInt32LE(0x80, 0x3c);
  bytes.writeUInt32LE(0x4550, 0x80);
  bytes.writeUInt16LE(0x8664, 0x84);
  bytes.writeUInt16LE(1, 0x86);
  bytes.writeUInt16LE(240, 0x94);
  bytes.writeUInt16LE(dll ? 0x2002 : 0x0002, 0x96);
  bytes.writeUInt16LE(0x20b, 0x98);
  bytes.writeUInt16LE(2, 0xdc);
  bytes.writeUInt32LE(0x1000, 0xa8);
  bytes.writeUInt32LE(2, 0x104);
  bytes.writeUInt32LE(0x1100, 0x110);
  bytes.writeUInt32LE(40, 0x114);
  bytes.writeUInt32LE(0x200, 0x190);
  bytes.writeUInt32LE(0x1000, 0x194);
  bytes.writeUInt32LE(0x200, 0x198);
  bytes.writeUInt32LE(0x200, 0x19c);
  bytes.writeUInt32LE(0x20000000, 0x1ac);
  bytes.writeUInt32LE(0x1140, 0x30c);
  bytes.write("KERNEL32.dll\0", 0x340, "ascii");
  return bytes;
}

test("host staging accepts only explicit channel and local component paths", () => {
  assert.deepEqual(parseArgs(["--channel", "development", "--host", "C:\\stage\\rdx-host.exe",
    "--media", "C:\\stage\\rdx_media.dll", "--startup", "C:\\stage\\rdx-startup.exe"]),
  { channel: "development", host: "C:\\stage\\rdx-host.exe", media: "C:\\stage\\rdx_media.dll",
    startup: "C:\\stage\\rdx-startup.exe" });
  assert.equal(parseArgs(["--help"]), null);
  for (const args of [[], ["--channel", "release"], ["--channel", "other", "--host", "C:\\rdx-host.exe",
    "--media", "C:\\rdx_media.dll"], ["--channel", "development", "--host", "rdx-host.exe",
    "--media", "C:\\rdx_media.dll"], ["--channel", "development", "--host", "\\\\server\\rdx-host.exe",
    "--media", "C:\\rdx_media.dll"], ["--channel", "development", "--host", "C:\\wrong.exe",
    "--media", "C:\\rdx_media.dll"], ["--channel", "development", "--host", "C:\\rdx-host.exe",
    "--media", "C:\\rdx_media.dll", "--channel", "release"]]) assert.throws(() => parseArgs(args));
  assert.throws(() => parseArgs(["--channel", "development", "--host", "C:\\rdx-host.exe",
    "--media", "C:\\rdx_media.dll", "--startup", "C:\\wrong.exe"]));
});

test("startup owner requires x64 GUI PE and system imports", () => {
  assert.deepEqual(startupArchitecture(pe()).imports, ["KERNEL32.dll"]);
  const consoleOwner = pe(); consoleOwner.writeUInt16LE(3, 0xdc);
  const wrongMachine = pe(); wrongMachine.writeUInt16LE(0x14c, 0x84);
  for (const bytes of [pe(true), consoleOwner, wrongMachine, Buffer.alloc(0)])
    assert.throws(() => startupArchitecture(bytes));
});

test("media boundary requires a bounded x64 DLL with system imports", () => {
  assert.deepEqual(mediaArchitecture(pe(true)).imports, ["KERNEL32.dll"]);
  for (const bytes of [Buffer.alloc(0), pe(false), pe(true).subarray(0, 100)])
    assert.throws(() => mediaArchitecture(bytes));
  const wrongMachine = pe(true); wrongMachine.writeUInt16LE(0x14c, 0x84);
  assert.throws(() => mediaArchitecture(wrongMachine));
});

test("host identity rejects wrong protocol, channel, architecture, and schema", () => {
  const identity = { component: "host", version: "0.1.0", channel: "development", architecture: "x86_64",
    control_protocol: 4, session_protocol: 4, media_abi: 6 };
  assert.deepEqual(validateHostComponent(JSON.stringify(identity), { channel: "development", version: "0.1.0" }),
    { schema_version: 1, ...identity });
  for (const value of [{ ...identity, channel: "release" }, { ...identity, control_protocol: 5 },
    { ...identity, architecture: "aarch64" }, { ...identity, unexpected: true }])
    assert.throws(() => validateHostComponent(JSON.stringify(value), { channel: "development", version: "0.1.0" }));
  const owner = { ...identity, component: "startup-owner" };
  assert.deepEqual(validateHostComponent(JSON.stringify(owner), { channel: "development", version: "0.1.0",
    component: "startup-owner", schemaVersion: 2 }), { schema_version: 2, ...owner });
  for (const value of [{ ...owner, component: "host" }, { ...owner, session_protocol: 2 },
    { ...owner, unexpected: true }]) assert.throws(() => validateHostComponent(JSON.stringify(value),
    { channel: "development", version: "0.1.0", component: "startup-owner", schemaVersion: 2 }));
});

test("host archive has deterministic exact fixed tree and digest", async () => {
  const scratch = await mkdtemp(join(tmpdir(), "rdx-host-package-test-"));
  try {
    const bundle = join(scratch, "bundle");
    await mkdir(bundle);
    const entries = [];
    for (const [name, value] of [["rdx-component.json", "{}\n"], ["rdx-host.exe", "host fixture"],
      ["rdx-startup.exe", "startup fixture"], ["rdx_media.dll", "media fixture"]]) {
      await writeFile(join(bundle, name), value);
      const bytes = Buffer.from(value);
      entries.push({ path: name, type: "file", size: bytes.length,
        sha256: createHash("sha256").update(bytes).digest("hex") });
    }
    const root = "rdx-host-development-win32-x64";
    const first = join(scratch, "first.tar.gz");
    const second = join(scratch, "second.tar.gz");
    await archiveBundle(bundle, entries, first, root);
    await archiveBundle(bundle, entries, second, root);
    assert.deepEqual(await readFile(first), await readFile(second));
    assert.deepEqual(execFileSync("tar", ["-tzf", first], { encoding: "utf8" }).trimEnd().split(/\r?\n/),
      [`${root}/`, ...entries.map(entry => `${root}/${entry.path}`)]);
    assert.match(treeDigest(entries, root), /^[0-9a-f]{64}$/);
  } finally {
    await rm(scratch, { recursive: true, force: true });
  }
});

test("host PE components validate once from memory, reject symlinks, and stage atomically without source TOCTOU", async () => {
  const scratch = await mkdtemp(join(tmpdir(), "rdx-host-toctou-test-"));
  try {
    const bundle = join(scratch, "bundle");
    await mkdir(bundle);
    for (const [name, bytes, check] of [
      ["rdx-host.exe", pe(false), executableArchitecture],
      ["rdx_media.dll", pe(true), mediaArchitecture],
      ["rdx-startup.exe", pe(false), startupArchitecture],
    ]) {
      const source = join(scratch, name);
      await writeFile(source, bytes);
      const validated = await readValidated(source, check);
      await writeFile(source, Buffer.from("mutated-after-check"));
      const staged = await writeAtomic(bundle, name, validated.bytes);
      assert.deepEqual(await readFile(staged), bytes);
      assert.equal(createHash("sha256").update(await readFile(staged)).digest("hex"), validated.sha256);
    }
    assert.deepEqual((await readdir(bundle)).sort(), ["rdx-host.exe", "rdx-startup.exe", "rdx_media.dll"]);
    const link = join(scratch, "rdx-host-link.exe");
    await symlink(join(bundle, "rdx-host.exe"), link);
    await assert.rejects(readValidated(link, executableArchitecture), /ordinary/);
  } finally {
    await rm(scratch, { recursive: true, force: true });
  }
});
