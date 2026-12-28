import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { mkdtemp, mkdir, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { gunzipSync } from "node:zlib";
import { archiveBundle, executableArchitecture, systemDependencies, treeDigest } from "./windows_component_archive.mjs";

function pe({ machine = 0x8664, characteristics = 0x0002, entry = 0x1000,
  importName = "KERNEL32.dll", importSize = 40, sectionFlags = 0x20000000,
  directoryCount = 2, delayImportRva = 0, delayImportSize = 0 } = {}) {
  const bytes = Buffer.alloc(0x400);
  bytes.writeUInt16LE(0x5a4d, 0);
  bytes.writeUInt32LE(0x80, 0x3c);
  bytes.writeUInt32LE(0x4550, 0x80);
  bytes.writeUInt16LE(machine, 0x84);
  bytes.writeUInt16LE(1, 0x86);
  bytes.writeUInt16LE(240, 0x94);
  bytes.writeUInt16LE(characteristics, 0x96);
  bytes.writeUInt16LE(0x20b, 0x98);
  bytes.writeUInt32LE(entry, 0xa8);
  bytes.writeUInt32LE(directoryCount, 0x104);
  bytes.writeUInt32LE(0x1100, 0x110);
  bytes.writeUInt32LE(importSize, 0x114);
  bytes.writeUInt32LE(delayImportRva, 0x170);
  bytes.writeUInt32LE(delayImportSize, 0x174);
  bytes.writeUInt32LE(0x200, 0x190);
  bytes.writeUInt32LE(0x1000, 0x194);
  bytes.writeUInt32LE(0x200, 0x198);
  bytes.writeUInt32LE(0x200, 0x19c);
  bytes.writeUInt32LE(sectionFlags, 0x1ac);
  bytes.writeUInt32LE(0x1140, 0x30c);
  bytes.write(`${importName}\0`, 0x340, "ascii");
  return bytes;
}

test("PE boundary accepts x64 executable with bounded entry and import table", () => {
  assert.deepEqual(executableArchitecture(pe()), { component: "x86_64", imports: ["KERNEL32.dll"] });
  assert.deepEqual(systemDependencies(executableArchitecture(pe({ importName: "api-ms-win-core-file-l1-2-0.dll" })).imports),
    ["api-ms-win-core-file-l1-2-0.dll"]);
  assert.deepEqual(executableArchitecture(pe({ importName: "chrome_elf.dll" })).imports, ["chrome_elf.dll"]);
  assert.deepEqual(executableArchitecture(pe({ directoryCount: 14 })).imports, ["KERNEL32.dll"]);
  assert.throws(() => systemDependencies(["chrome_elf.dll"]), /chrome_elf\.dll/);
  // LAN discovery links the DNS-SD service API in the host.
  assert.deepEqual(systemDependencies(["DNSAPI.dll", "SHCORE.dll", "WINTRUST.dll", "kernel32.dll"]), ["DNSAPI.dll", "SHCORE.dll", "WINTRUST.dll", "kernel32.dll"]);
  // Windows N editions lack Media Foundation, so the host resolves it at run time instead (docs/direct.md section 8.6).
  assert.throws(() => systemDependencies(["MFPlat.DLL", "kernel32.dll"]));
  // Direct audio resolves its multimedia scheduler and audio activation libraries the same way (audio_loopback.cpp).
  assert.throws(() => systemDependencies(["AVRT.dll", "kernel32.dll"]));
  assert.throws(() => systemDependencies(["MMDevApi.dll", "kernel32.dll"]));
});

test("PE boundary rejects malformed and non-x64 executable inputs", () => {
  const badSignature = pe(); badSignature.writeUInt32LE(0, 0x80);
  const outsidePE = pe(); outsidePE.writeUInt32LE(0x3ff, 0x3c);
  const badMagic = pe(); badMagic.writeUInt16LE(0x10b, 0x98);
  const smallOptional = pe(); smallOptional.writeUInt16LE(120, 0x94);
  const rawOutside = pe(); rawOutside.writeUInt32LE(0x300, 0x19c);
  const importOutside = pe(); importOutside.writeUInt32LE(0x2000, 0x110);
  const importNameOutside = pe(); importNameOutside.writeUInt32LE(0x2000, 0x30c);
  const noImportTerminator = pe(); noImportTerminator.writeUInt32LE(1, 0x314);
  const truncatedDirectories = pe({ directoryCount: 14 }); truncatedDirectories.writeUInt16LE(128, 0x94);
  for (const bytes of [Buffer.alloc(0), Buffer.alloc(0xff), pe({ machine: 0x14c }),
    pe({ characteristics: 0x2002 }), pe({ characteristics: 0 }), pe({ entry: 0x2000 }),
    pe({ sectionFlags: 0 }), pe({ importSize: 20 }), pe({ importName: "..\\evil.dll" }),
    pe({ directoryCount: 14, delayImportRva: 0x1200, delayImportSize: 40 }),
    pe({ directoryCount: 14, delayImportSize: 40 }), pe({ directoryCount: 17 }), truncatedDirectories,
    badSignature, outsidePE, badMagic, smallOptional, rawOutside, importOutside,
    importNameOutside, noImportTerminator]) assert.throws(() => executableArchitecture(bytes));
});

test("a component imports only system libraries with no local runtime dependency", () => {
  assert.deepEqual(systemDependencies(["KERNEL32.dll", "bcrypt.dll", "bcryptprimitives.dll", "api-ms-win-core-file-l1-2-0.dll"]),
    ["KERNEL32.dll", "bcrypt.dll", "bcryptprimitives.dll", "api-ms-win-core-file-l1-2-0.dll"]);
  assert.deepEqual(systemDependencies(["ComBase.dll"]), ["ComBase.dll"]);
  for (const names of [[], ["chrome_elf.dll"], ["rdx-media.dll"], ["C:\\tmp\\kernel32.dll"], ["vcruntime140d.dll"]])
    assert.throws(() => systemDependencies(names));
});

test("component archive has deterministic bytes and exact root, files, and tree digest", async () => {
  const scratch = await mkdtemp(join(tmpdir(), "rdx-windows-package-test-"));
  try {
    const bundle = join(scratch, "bundle");
    await mkdir(join(bundle, "resources"), { recursive: true });
    await writeFile(join(bundle, "rdx-app-windows.exe"), "executable fixture");
    await writeFile(join(bundle, "resources", "rdx-component.json"), "{}\n");
    const entries = [
      { path: "rdx-app-windows.exe", type: "file", size: 18,
        sha256: createHash("sha256").update("executable fixture").digest("hex") },
      { path: "resources", type: "directory" },
      { path: "resources/rdx-component.json", type: "file", size: 3,
        sha256: createHash("sha256").update("{}\n").digest("hex") },
    ];
    const root = "rdx-app-development-win32-x64";
    const first = join(scratch, "first.tar.gz");
    const second = join(scratch, "second.tar.gz");
    const expanded = await archiveBundle(bundle, entries, first, root);
    assert.equal(expanded, await archiveBundle(bundle, entries, second, root));
    assert.deepEqual(await readFile(first), await readFile(second));
    assert.equal(gunzipSync(await readFile(first)).length, expanded);
    const listed = execFileSync("tar", ["-tzf", first], { encoding: "utf8" }).trimEnd().split(/\r?\n/);
    assert.deepEqual(listed, [`${root}/`, `${root}/rdx-app-windows.exe`, `${root}/resources/`,
      `${root}/resources/rdx-component.json`]);
    const extracted = join(scratch, "extracted");
    await mkdir(extracted);
    execFileSync("tar", ["-xzf", first, "-C", extracted]);
    assert.equal((await readFile(join(extracted, root, "rdx-app-windows.exe"), "utf8")), "executable fixture");
    assert.equal((await readFile(join(extracted, root, "resources", "rdx-component.json"), "utf8")), "{}\n");
    assert.equal(treeDigest(entries, root), treeDigest(entries.map(entry => ({ ...entry, mode: 0o777 })), root));
  } finally {
    await rm(scratch, { recursive: true, force: true });
  }
});
