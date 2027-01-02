import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { mkdir, mkdtemp, readFile, readdir, rm, stat, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { treeDigest } from "./windows_component_archive.mjs";
import { appExecutable, cliHoldsPin, componentManifest, interfaceExecutable, interfaceManifest, packageApp,
  packageInterface, parseArgs, pinCatalog, readValidated, writeAtomic } from "./package_windows_app.mjs";

const APP = "C:\\stage\\rdx-app-windows.exe";
const WITH_INTERFACE = "C:\\stage\\rdx-interface.exe";
const ROOT_NAME = "rdx-app-development-win32-x64";

// A minimal PE32+ x64 image: one executable section, the import table at its start, `imports` named in it.
function pe({ imports = ["KERNEL32.dll", "USER32.dll"], subsystem = 2, dll = false, machine = 0x8664 } = {}) {
  const bytes = Buffer.alloc(0x400);
  bytes.writeUInt16LE(0x5a4d, 0);
  bytes.writeUInt32LE(0x80, 0x3c);
  bytes.writeUInt32LE(0x4550, 0x80);
  bytes.writeUInt16LE(machine, 0x84);
  bytes.writeUInt16LE(1, 0x86);
  bytes.writeUInt16LE(240, 0x94);
  bytes.writeUInt16LE(dll ? 0x2002 : 0x0002, 0x96);
  bytes.writeUInt16LE(0x20b, 0x98);
  bytes.writeUInt16LE(subsystem, 0xdc);
  bytes.writeUInt32LE(0x1000, 0xa8);
  bytes.writeUInt32LE(2, 0x104);
  bytes.writeUInt32LE(0x1100, 0x110);
  bytes.writeUInt32LE((imports.length + 1) * 20, 0x114);
  bytes.writeUInt32LE(0x200, 0x190);
  bytes.writeUInt32LE(0x1000, 0x194);
  bytes.writeUInt32LE(0x200, 0x198);
  bytes.writeUInt32LE(0x200, 0x19c);
  bytes.writeUInt32LE(0x20000000, 0x1ac);
  imports.forEach((name, index) => {
    const nameAt = 0x380 + index * 32;
    bytes.writeUInt32LE(0x1000 + nameAt - 0x200, 0x300 + index * 20 + 12);
    bytes.write(`${name}\0`, nameAt, "ascii");
  });
  return bytes;
}

const sha256 = bytes => createHash("sha256").update(bytes).digest("hex");

// The application manifest GPUI embeds, reduced to what the interface check reads.
function manifestXml({ level = "asInvoker", uiAccess = ' uiAccess="false"', commonControls = "6.0.0.0" } = {}) {
  const dependency = commonControls === null ? "" : `
  <dependency><dependentAssembly>
    <assemblyIdentity type='win32' name='Microsoft.Windows.Common-Controls' version='${commonControls}' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'/>
  </dependentAssembly></dependency>`;
  return `<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">${dependency}
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3"><security><requestedPrivileges>
    <requestedExecutionLevel level="${level}"${uiAccess} />
  </requestedPrivileges></security></trustInfo>
</assembly>`;
}

// A PE image followed by an embedded manifest, as the resource section holds it.
const withManifest = (bytes, xml = manifestXml()) => Buffer.concat([bytes, Buffer.from(xml, "latin1")]);
const INTERFACE_IMPORTS = ["KERNEL32.dll", "comctl32.dll", "icuuc.dll", "winmm.dll"];

test("staging takes the development or release channel and absolute local paths, and a release app names its source", () => {
  const withInterface = ["--with-interface", WITH_INTERFACE];
  assert.deepEqual(parseArgs(["--channel", "development", "--app", APP, ...withInterface, "--out", "D:\\work\\app"]),
    { mode: "stage", channel: "development", app: APP, withInterface: WITH_INTERFACE, out: "D:\\work\\app" });
  assert.deepEqual(parseArgs(["--channel", "release", "--app", APP, ...withInterface, "--out", "D:\\work\\app",
    "--base-url", "https://dl.example.test"]),
    { mode: "stage", channel: "release", app: APP, withInterface: WITH_INTERFACE, out: "D:\\work\\app",
      baseUrl: "https://dl.example.test" });
  assert.deepEqual(parseArgs(["--verify-cli", "D:\\work\\rdx.exe", "--catalog", "D:\\work\\app-catalog.json"]),
    { mode: "verify-cli", cli: "D:\\work\\rdx.exe", catalog: "D:\\work\\app-catalog.json" });
  assert.equal(parseArgs(["--help"]), null);
  for (const args of [[],
    ["--channel", "release", "--app", APP, ...withInterface, "--out", "D:\\work\\app"],
    ["--channel", "beta", "--app", APP, ...withInterface, "--out", "D:\\work\\app", "--base-url", "https://dl.example.test"],
    ["--channel", "development", "--app", "rdx-app-windows.exe", ...withInterface, "--out", "D:\\work\\app"],
    ["--channel", "development", "--app", "\\\\server\\share\\rdx-app-windows.exe", ...withInterface, "--out", "D:\\work\\app"],
    ["--channel", "development", "--app", "C:\\stage\\rdx-host.exe", ...withInterface, "--out", "D:\\work\\app"],
    ["--channel", "development", "--app", APP, ...withInterface, "--out", "work\\app"],
    ["--channel", "development", "--app", APP, ...withInterface],
    ["--channel", "development", "--app", APP, ...withInterface, "--out", "D:\\work\\app", "--channel", "development"],
    // The app package always carries the interface, and only the interface's own program.
    ["--channel", "development", "--app", APP, "--out", "D:\\work\\app"],
    ["--channel", "development", "--app", APP, "--with-interface", "C:\\stage\\rdx-app-windows.exe", "--out", "D:\\work\\app"],
    ["--channel", "development", "--app", APP, "--with-interface", "rdx-interface.exe", "--out", "D:\\work\\app"],
    ["--channel", "development", "--app", APP, ...withInterface, "--out", "D:\\work\\app", "--with-interface", WITH_INTERFACE],
    ["--verify-cli", "D:\\work\\rdx.exe"]])
    assert.throws(() => parseArgs(args), undefined, JSON.stringify(args));
});

test("the manifest carries the protocol versions the CLI compiles", () => {
  assert.deepEqual(componentManifest("0.1.0"), {
    component: "app", version: "0.1.0", channel: "development", architecture: "x86_64",
    control_protocol: 5, owner_wire: 2, session_protocol: 4, direct_version: 2,
  });
  const absent = () => "pub const OTHER: u8 = 1;\n";
  assert.throws(() => componentManifest("0.1.0", absent));
  const twice = () => "pub const CONTROL_PROTOCOL: u8 = 5;\npub const CONTROL_PROTOCOL: u8 = 6;\n";
  assert.throws(() => componentManifest("0.1.0", twice));
});

test("the manifest reads the same protocol versions from a checkout whose sources have CRLF line endings", () => {
  const crlf = relative => readFileSync(new URL(`../${relative}`, import.meta.url), "utf8").replace(/\n/g, "\r\n");
  assert.deepEqual(componentManifest("0.1.0", crlf), componentManifest("0.1.0"));
});

test("the executable is a native x64 GUI program that links the C runtime statically", () => {
  assert.deepEqual(appExecutable(withManifest(pe())).imports, ["KERNEL32.dll", "USER32.dll"]);
  assert.equal(appExecutable(withManifest(pe({ imports: ["KERNEL32.dll", "d3d11.dll", "api-ms-win-core-synch-l1-2-0.dll"] }))).imports.length, 3);
  // The app's sound thread joins the "Audio" MMCSS class through avrt.dll (window/win/sound.rs).
  assert.equal(appExecutable(withManifest(pe({ imports: ["KERNEL32.dll", "AVRT.dll", "CRYPT32.dll"] }))).imports.length, 3);
  // Its edit fields place the input method's composition and candidate windows (kit/win/host.rs).
  assert.equal(appExecutable(withManifest(pe({ imports: ["KERNEL32.dll", "IMM32.dll"] }))).imports.length, 2);
  for (const [why, bytes] of [
    ["a DLL", withManifest(pe({ dll: true }))],
    ["a console program", withManifest(pe({ subsystem: 3 }))],
    ["x86", withManifest(pe({ machine: 0x14c }))],
    ["the dynamic C runtime", withManifest(pe({ imports: ["KERNEL32.dll", "VCRUNTIME140.dll"] }))],
    ["the C++ runtime", withManifest(pe({ imports: ["KERNEL32.dll", "MSVCP140.dll"] }))],
    ["the universal C runtime", withManifest(pe({ imports: ["KERNEL32.dll", "api-ms-win-crt-runtime-l1-1-0.dll"] }))],
    ["ucrtbase", withManifest(pe({ imports: ["KERNEL32.dll", "ucrtbase.dll"] }))],
    ["the media library", withManifest(pe({ imports: ["KERNEL32.dll", "rdx_media.dll"] }))],
    ["nothing", Buffer.alloc(0)],
  ]) assert.throws(() => appExecutable(bytes), undefined, why);
  for (const [why, xml] of [
    ["no manifest", null],
    ["a manifest without the common controls", manifestXml({ commonControls: null })],
    ["common controls version 5", manifestXml({ commonControls: "5.0.0.0" })],
  ]) assert.throws(() => appExecutable(xml === null ? pe() : withManifest(pe(), xml)), /Common-Controls/, why);
});

async function extracted(archive, scratch, root = ROOT_NAME) {
  const directory = join(scratch, "extracted");
  await mkdir(directory);
  execFileSync("tar", ["-xzf", archive, "-C", directory]);
  const entries = [];
  for (const name of (await readdir(join(directory, root))).sort()) {
    const bytes = await readFile(join(directory, root, name));
    entries.push({ path: name, type: "file", size: bytes.length, sha256: sha256(bytes) });
  }
  return entries;
}

test("the archive holds the app, the interface and the manifest under one root, and the pin describes exactly that archive", async () => {
  const scratch = await mkdtemp(join(tmpdir(), "rdx-app-package-test-"));
  try {
    const source = join(scratch, "rdx-app-windows.exe");
    const image = withManifest(pe());
    await writeFile(source, image);
    const interfaceSource = join(scratch, "rdx-interface.exe");
    const interfaceImage = withManifest(pe({ imports: INTERFACE_IMPORTS }));
    await writeFile(interfaceSource, interfaceImage);
    const stage = (name, extra = {}) => packageApp({ app: source, withInterface: interfaceSource, channel: "development",
      out: join(scratch, name), version: "0.1.0", ...extra });
    const first = await stage("first");
    const archive = join(scratch, "first", "app.app.tar.gz");
    assert.deepEqual(execFileSync("tar", ["-tzf", archive], { encoding: "utf8" }).trimEnd().split(/\r?\n/),
      [`${ROOT_NAME}/`, `${ROOT_NAME}/rdx-app-windows.exe`, `${ROOT_NAME}/rdx-component.json`,
        `${ROOT_NAME}/rdx-interface.exe`]);

    const entries = await extracted(archive, scratch);
    assert.equal(entries[1].path, "rdx-component.json");
    assert.deepEqual(entries[0], { path: "rdx-app-windows.exe", type: "file", size: image.length, sha256: sha256(image) });
    assert.deepEqual(entries[2], { path: "rdx-interface.exe", type: "file", size: interfaceImage.length,
      sha256: sha256(interfaceImage) });
    // The interface adds no manifest of its own: the folder stays the app's component.
    assert.deepEqual(JSON.parse(await readFile(join(scratch, "extracted", ROOT_NAME, "rdx-component.json"), "utf8")),
      componentManifest("0.1.0"));

    const { pin } = first;
    assert.equal(pin.tree_sha256, treeDigest(entries, ROOT_NAME));
    assert.equal(pin.archive_sha256, sha256(await readFile(archive)));
    assert.equal(pin.compressed_bytes, (await stat(archive)).size);
    assert.deepEqual([pin.component, pin.app_name, pin.url, pin.rust_target, pin.component_architecture],
      ["app", ROOT_NAME, "", "x86_64-pc-windows-msvc", "x86_64"]);
    assert.deepEqual([pin.control_protocol, pin.owner_wire, pin.session_protocol, pin.direct_version], [5, 2, 4, 2]);
    assert.ok(pin.max_file_bytes >= interfaceImage.length && pin.max_entries >= 4);
    assert.deepEqual(JSON.parse(await readFile(join(scratch, "first", "app-catalog.json"), "utf8")),
      JSON.parse(pinCatalog(pin)));
    assert.equal(JSON.parse(pinCatalog(pin)).channel, "development");

    const second = await stage("second");
    assert.equal(second.pin.archive_sha256, pin.archive_sha256);
    assert.equal(second.pin.tree_sha256, pin.tree_sha256);
    await assert.rejects(stage("second"));

    // The app's pin covers the interface: another interface is another pin.
    await writeFile(interfaceSource, withManifest(pe({ imports: ["KERNEL32.dll", "comctl32.dll", "icuuc.dll", "GDI32.dll"] })));
    const changed = await stage("changed");
    assert.notEqual(changed.pin.tree_sha256, pin.tree_sha256);
    assert.notEqual(changed.pin.archive_sha256, pin.archive_sha256);
  } finally {
    await rm(scratch, { recursive: true, force: true });
  }
});

test("an app package takes no interface that would ask for elevation or carry a C runtime", async () => {
  const scratch = await mkdtemp(join(tmpdir(), "rdx-app-interface-refused-test-"));
  try {
    const source = join(scratch, "rdx-app-windows.exe");
    await writeFile(source, withManifest(pe()));
    const interfaceSource = join(scratch, "rdx-interface.exe");
    for (const [why, bytes, message] of [
      ["requireAdministrator", withManifest(pe(), manifestXml({ level: "requireAdministrator" })), /asInvoker/],
      ["the dynamic C runtime", withManifest(pe({ imports: ["KERNEL32.dll", "VCRUNTIME140.dll"] })), /C runtime/],
    ]) {
      await writeFile(interfaceSource, bytes);
      await assert.rejects(packageApp({ app: source, withInterface: interfaceSource, channel: "development",
        out: join(scratch, why.replaceAll(" ", "-")), version: "0.1.0" }), message, why);
    }
  } finally {
    await rm(scratch, { recursive: true, force: true });
  }
});

test("a release app is staged under the release root, and its manifest, pin and catalog say release", async () => {
  const scratch = await mkdtemp(join(tmpdir(), "rdx-app-release-test-"));
  try {
    const source = join(scratch, "rdx-app-windows.exe");
    await writeFile(source, withManifest(pe()));
    const interfaceSource = join(scratch, "rdx-interface.exe");
    await writeFile(interfaceSource, withManifest(pe({ imports: INTERFACE_IMPORTS })));
    const { pin, archive } = await packageApp({ app: source, withInterface: interfaceSource, channel: "release",
      out: join(scratch, "release"), version: "0.1.0", baseUrl: "https://dl.example.test" });
    const root = "rdx-app-win32-x64";
    assert.deepEqual(execFileSync("tar", ["-tzf", archive], { encoding: "utf8" }).trimEnd().split(/\r?\n/),
      [`${root}/`, `${root}/rdx-app-windows.exe`, `${root}/rdx-component.json`, `${root}/rdx-interface.exe`]);
    const manifest = JSON.parse(execFileSync("tar", ["-xzOf", archive, `${root}/rdx-component.json`], { encoding: "utf8" }));
    assert.equal(manifest.channel, "release");
    assert.equal(pin.app_name, root);
    assert.equal(pin.url, `https://dl.example.test/components/archive-${pin.archive_sha256}.tar.gz`);
    const catalog = JSON.parse(await readFile(join(scratch, "release", "app-catalog.json"), "utf8"));
    assert.equal(catalog.channel, "release");
    assert.deepEqual(catalog.artifacts, [pin]);
    await assert.rejects(packageApp({ app: source, withInterface: interfaceSource, channel: "beta",
      out: join(scratch, "beta"), version: "0.1.0" }));
  } finally {
    await rm(scratch, { recursive: true, force: true });
  }
});

test("a CLI holds the pin only if it was compiled with this app's pin, not an earlier one", async () => {
  const scratch = await mkdtemp(join(tmpdir(), "rdx-app-pin-test-"));
  try {
    const source = join(scratch, "rdx-app-windows.exe");
    await writeFile(source, withManifest(pe()));
    const withInterface = join(scratch, "rdx-interface.exe");
    await writeFile(withInterface, withManifest(pe()));
    const current = (await packageApp({ app: source, withInterface, channel: "development", out: join(scratch, "a"),
      version: "0.1.0" })).pin;
    await writeFile(source, withManifest(pe({ imports: ["KERNEL32.dll", "USER32.dll", "GDI32.dll"] })));
    const earlier = (await packageApp({ app: source, withInterface, channel: "development", out: join(scratch, "b"),
      version: "0.1.0" })).pin;
    assert.notEqual(earlier.tree_sha256, current.tree_sha256);

    const compiled = pin => Buffer.concat([Buffer.from("MZ cli bytes "), Buffer.from(pinCatalog(pin)), Buffer.from(" tail")]);
    cliHoldsPin(compiled(current), current);
    assert.throws(() => cliHoldsPin(compiled(earlier), current), /pin/);
    assert.throws(() => cliHoldsPin(Buffer.from("MZ a CLI built without the variable"), current), /pin/);
  } finally {
    await rm(scratch, { recursive: true, force: true });
  }
});

test("with a base URL the pin names where its archive is published, by the archive's digest", async () => {
  const stage = ["--channel", "development", "--app", APP, "--with-interface", WITH_INTERFACE, "--out", "D:\\work\\app"];
  assert.deepEqual(parseArgs([...stage, "--base-url", "https://dl.example/dev//"]),
    { mode: "stage", channel: "development", app: APP, withInterface: WITH_INTERFACE, out: "D:\\work\\app",
      baseUrl: "https://dl.example/dev" });
  for (const base of ["http://dl.example/dev", "dl.example", "https://user:pw\u0040dl.example", "https://dl.example/a?b=1",
    "https://dl.example/a#f", "https://dl.example/a b"])
    assert.throws(() => parseArgs([...stage, "--base-url", base]), undefined, base);
  assert.throws(() => parseArgs(["--verify-cli", "D:\\work\\rdx.exe", "--catalog", "D:\\work\\app-catalog.json",
    "--base-url", "https://dl.example"]));
  const scratch = await mkdtemp(join(tmpdir(), "rdx-app-source-test-"));
  try {
    const source = join(scratch, "rdx-app-windows.exe");
    await writeFile(source, withManifest(pe()));
    const withInterface = join(scratch, "rdx-interface.exe");
    await writeFile(withInterface, withManifest(pe()));
    const { pin } = await packageApp({ app: source, withInterface, channel: "development", out: join(scratch, "app"),
      version: "0.1.0", baseUrl: "https://dl.example/dev" });
    assert.equal(pin.url, `https://dl.example/dev/components/archive-${pin.archive_sha256}.tar.gz`);
    assert.deepEqual(JSON.parse(await readFile(join(scratch, "app", "app-catalog.json"), "utf8")).artifacts[0], pin);
    const { pin: ghPin } = await packageApp({ app: source, withInterface, channel: "release", out: join(scratch, "gh-app"),
      version: "0.3.0", baseUrl: "https://github.com/GetRDX/rdx/releases" });
    assert.equal(ghPin.url, `https://github.com/GetRDX/rdx/releases/download/v0.3.0/update-component-${ghPin.archive_sha256}.tar.gz`);
  } finally {
    await rm(scratch, { recursive: true, force: true });
  }
});

const INTERFACE = "C:\\stage\\rdx-interface.exe";
const INTERFACE_ROOTS = { development: "rdx-interface-development-win32-x64", release: "rdx-interface-win32-x64" };

test("the interface is staged by its own option, which cannot join the app's and names no download", () => {
  assert.deepEqual(parseArgs(["--channel", "development", "--interface", INTERFACE, "--out", "D:\\work\\interface"]),
    { mode: "stage", component: "interface", channel: "development", interface: INTERFACE, out: "D:\\work\\interface" });
  assert.equal(parseArgs(["--channel", "release", "--interface", INTERFACE, "--out", "D:\\work\\interface"]).channel,
    "release");
  const stage = ["--channel", "development", "--out", "D:\\work\\interface"];
  for (const args of [
    [...stage, "--interface", INTERFACE, "--app", APP],
    [...stage, "--interface", INTERFACE, "--base-url", "https://dl.example.test"],
    [...stage, "--interface", "C:\\stage\\rdx-app-windows.exe"],
    [...stage, "--interface", "rdx-interface.exe"],
    ["--channel", "beta", "--out", "D:\\work\\interface", "--interface", INTERFACE]])
    assert.throws(() => parseArgs(args), undefined, JSON.stringify(args));
  assert.equal(parseArgs([...stage, "--interface", "C:\\stage\\RDX-Interface.EXE"]).interface,
    "C:\\stage\\RDX-Interface.EXE");
});

test("the interface may import the three system libraries the app may not, and never asks for more rights than its starter has", () => {
  assert.equal(interfaceExecutable(withManifest(pe({ imports: INTERFACE_IMPORTS }))).imports.length, 4);
  for (const dll of ["WINTRUST.dll", "WTSAPI32.dll", "SECUR32.dll", "NETAPI32.dll", "NCRYPT.dll"])
    assert.ok(interfaceExecutable(withManifest(pe({ imports: ["KERNEL32.dll", dll] }))), dll);
  assert.ok(interfaceExecutable(withManifest(pe({ imports: ["KERNEL32.dll", "api-ms-win-core-synch-l1-2-0.dll"] }))));
  assert.ok(interfaceExecutable(withManifest(pe(), manifestXml({ uiAccess: "" }))));
  assert.ok(interfaceExecutable(withManifest(pe(), manifestXml().replaceAll('"', "'"))));
  const rights = /asInvoker without uiAccess/;
  for (const [why, bytes, message] of [
    ["the dynamic C runtime", withManifest(pe({ imports: ["KERNEL32.dll", "VCRUNTIME140.dll"] })), /C runtime/],
    ["the universal C runtime", withManifest(pe({ imports: ["KERNEL32.dll", "api-ms-win-crt-runtime-l1-1-0.dll"] })), /C runtime/],
    ["a library that is not the system's", withManifest(pe({ imports: ["KERNEL32.dll", "rdx_media.dll"] })), /not a system library/],
    ["a console program", withManifest(pe({ subsystem: 3 })), /GUI/],
    ["requireAdministrator", withManifest(pe(), manifestXml({ level: "requireAdministrator" })), rights],
    ["highestAvailable", withManifest(pe(), manifestXml({ level: "highestAvailable" })), rights],
    ["uiAccess", withManifest(pe(), manifestXml({ uiAccess: ' uiAccess="true"' })), rights],
    ["uiAccess in single quotes", withManifest(pe(), manifestXml({ uiAccess: " uiAccess='true'" })), rights],
    ["no manifest", pe(), rights],
    ["two manifests", withManifest(withManifest(pe())), rights],
    ["two execution levels", withManifest(pe(), manifestXml().replace("</requestedPrivileges>",
      '<requestedExecutionLevel level="asInvoker" /></requestedPrivileges>')), rights],
    ["a manifest without a level", withManifest(pe(), manifestXml().replace(/<requestedExecutionLevel[^>]*>/, "")), rights],
  ]) assert.throws(() => interfaceExecutable(bytes), message, why);
  // The app keeps its own, shorter list.
  for (const name of ["comctl32.dll", "icuuc.dll", "winmm.dll"])
    assert.throws(() => appExecutable(withManifest(pe({ imports: ["KERNEL32.dll", name] }))), /not a system library/, name);
});

test("the interface manifest records its component identity without an app bridge version", () => {
  assert.deepEqual(interfaceManifest("0.1.0"), {
    component: "interface", version: "0.1.0", channel: "development", architecture: "x86_64",
  });
  assert.equal(interfaceManifest("0.1.0", undefined, "release").channel, "release");
  assert.throws(() => interfaceManifest("0.1.0", undefined, "beta"));
});

test("an interface archive holds the program and its manifest under its channel's root, pins nothing, and its report describes that archive", async () => {
  const scratch = await mkdtemp(join(tmpdir(), "rdx-interface-package-test-"));
  try {
    const source = join(scratch, "rdx-interface.exe");
    const image = withManifest(pe({ imports: INTERFACE_IMPORTS }));
    await writeFile(source, image);
    for (const channel of ["development", "release"]) {
      const root = INTERFACE_ROOTS[channel];
      const out = join(scratch, channel);
      const staged = await packageInterface({ interface: source, channel, out, version: "0.1.0" });
      assert.deepEqual(execFileSync("tar", ["-tzf", staged.archive], { encoding: "utf8" }).trimEnd().split(/\r?\n/),
        [`${root}/`, `${root}/rdx-component.json`, `${root}/rdx-interface.exe`]);
      assert.deepEqual((await readdir(join(out, "bundle"))).sort(), ["rdx-component.json", "rdx-interface.exe"]);
      assert.deepEqual((await readdir(out)).sort(), ["bundle", "interface.app.tar.gz", "report.json"]);

      const entries = await extracted(staged.archive, await mkdtemp(join(scratch, `x-${channel}-`)), root);
      assert.deepEqual(entries.find(entry => entry.path === "rdx-interface.exe"),
        { path: "rdx-interface.exe", type: "file", size: image.length, sha256: sha256(image) });
      const report = JSON.parse(await readFile(join(out, "report.json"), "utf8"));
      assert.deepEqual(report.component, interfaceManifest("0.1.0", undefined, channel));
      assert.deepEqual([report.schema_version, report.outcome, report.channel, report.target, report.signing,
        report.installation, report.version],
        [1, "staged_unauthenticated", channel, "windows-x64", "not_performed", "not_performed", "0.1.0"]);
      assert.deepEqual(report.archive, { file: "interface.app.tar.gz", sha256: sha256(await readFile(staged.archive)),
        compressed_bytes: (await stat(staged.archive)).size, expanded_bytes: report.archive.expanded_bytes,
        tree_sha256: treeDigest(entries, root), entries: 2 });
      assert.ok(report.archive.expanded_bytes > image.length);
    }
    await assert.rejects(packageInterface({ interface: source, channel: "development", out: join(scratch, "development"),
      version: "0.1.0" }));
    await writeFile(source, withManifest(pe(), manifestXml({ level: "requireAdministrator" })));
    await assert.rejects(packageInterface({ interface: source, channel: "development", out: join(scratch, "refused"),
      version: "0.1.0" }), /asInvoker/);
  } finally {
    await rm(scratch, { recursive: true, force: true });
  }
});

test("validated PE buffers are hashed and written atomically without re-reading the source path or following symlinks", async () => {
  const scratch = await mkdtemp(join(tmpdir(), "rdx-app-toctou-test-"));
  try {
    const source = join(scratch, "rdx-app-windows.exe");
    const original = withManifest(pe());
    await writeFile(source, original);
    const loaded = await readValidated(source, appExecutable);
    assert.equal(loaded.sha256, sha256(original));
    assert.equal(loaded.size, original.length);
    // Swapping the source file after validation cannot alter the staged bytes or hash.
    await writeFile(source, Buffer.from("tampered-after-validation"));
    const bundle = join(scratch, "bundle");
    await mkdir(bundle);
    const written = await writeAtomic(bundle, "rdx-app-windows.exe", loaded.bytes);
    assert.deepEqual(await readFile(written), original);
    assert.equal(sha256(await readFile(written)), loaded.sha256);
    assert.deepEqual(await readdir(bundle), ["rdx-app-windows.exe"]);
    // Symlinks are refused at validation time and before any output directory is created.
    const link = join(scratch, "link-app.exe");
    await symlink(written, link);
    await assert.rejects(readValidated(link, appExecutable), /ordinary/);
    const interfaceSource = join(scratch, "rdx-interface.exe");
    await writeFile(interfaceSource, withManifest(pe({ imports: INTERFACE_IMPORTS })));
    const refusedOut = join(scratch, "refused-link");
    await assert.rejects(packageApp({ app: link, withInterface: interfaceSource, channel: "development",
      out: refusedOut, version: "0.1.0" }), /ordinary/);
    await assert.rejects(stat(refusedOut));
  } finally {
    await rm(scratch, { recursive: true, force: true });
  }
});
