#!/usr/bin/env node
import { createHash, randomBytes } from "node:crypto";
import { constants, createReadStream, readFileSync } from "node:fs";
import { lstat, mkdir, open, readFile, readdir, rename, rm, stat, writeFile } from "node:fs/promises";
import { dirname, join, win32 } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { archiveBundle, executableArchitecture, treeDigest } from "./windows_component_archive.mjs";

const ROOT = dirname(dirname(fileURLToPath(import.meta.url)));
// The archive's root on each channel, as the CLI names it (crates/rdx/src/windows_component_archive.rs, `names`).
const APP_ROOTS = { development: "rdx-app-development-win32-x64", release: "rdx-app-win32-x64" };
const APP_ROOT = APP_ROOTS.development;
const APP_EXECUTABLE = "rdx-app-windows.exe";
const INTERFACE_ROOTS = { development: "rdx-interface-development-win32-x64", release: "rdx-interface-win32-x64" };
const INTERFACE_EXECUTABLE = "rdx-interface.exe";
// What each component's archive is called in --out, its root on each channel and the program it holds.
const APP = { roots: APP_ROOTS, executable: APP_EXECUTABLE, archive: "app.app.tar.gz" };
const INTERFACE = { roots: INTERFACE_ROOTS, executable: INTERFACE_EXECUTABLE, archive: "interface.app.tar.gz" };
const MANIFEST = "rdx-component.json";
const TARGET = "x86_64-pc-windows-msvc";
const HELP = `Stage the Windows x64 RDX app as a component archive of its channel and write the pin for it.

Usage: node scripts/package_windows_app.mjs --channel development|release --app C:\\absolute\\rdx-app-windows.exe --with-interface C:\\absolute\\rdx-interface.exe --out D:\\absolute\\new-directory [--base-url https://host/path]
       node scripts/package_windows_app.mjs --channel development|release --interface C:\\absolute\\rdx-interface.exe --out D:\\absolute\\new-directory
       node scripts/package_windows_app.mjs --verify-cli D:\\absolute\\rdx.exe --catalog D:\\absolute\\app-catalog.json

The executable must be a native x64 GUI program built with the static C runtime, so that it imports only
system libraries. The archive holds that executable, the GPUI interface's rdx-interface.exe (--with-interface, checked
as --interface below checks it) and ${MANIFEST} under ${APP_ROOT}/ (${APP_ROOTS.release}/ for release) and nothing
else: the interface travels in the app's own folder, so the app's pin covers it. ${MANIFEST} stays the app's.
--out must not exist; it receives app.app.tar.gz, app-catalog.json (the pin, in the form the CLI compiles in),
report.json and the staged bundle. The pin is computed from the final archive, so a release build signs the executable
before it is staged (scripts/windows/build_release.ps1).
Without --base-url the pin names no source and the CLI installs the app only from its seeded cache; with it the pin
names <base>/components/archive-<sha256>.tar.gz, where scripts/windows/package_dev_dist.ps1 collects the archive to be
published, and the CLI downloads it from there and verifies it against the pin.
--interface stages the GPUI interface instead, the same way, under ${INTERFACE_ROOTS.development}/
(${INTERFACE_ROOTS.release}/ for release) as interface.app.tar.gz. It takes neither --app nor --base-url: no CLI
pins that archive alone (the app's package holds the interface), so no pin or catalog is written. report.json
describes the archive, and the executable must also hold one application manifest that requests
asInvoker without uiAccess, so that it never asks for elevation. Besides the app's libraries it may import
comctl32, icuuc and winmm (scripts/windows/build_interface.ps1).
--verify-cli checks that a CLI holds this pin: the whole pin, as app-catalog.json holds it, was compiled in.
Staging does not install, sign, launch or qualify a release.
`;

// What the app and interface may import: the libraries a build of them imports on Windows 11 (the drawn kit,
// DirectComposition, Media Foundation for the decoder, sockets and the system's random source), shcore for DPI,
// userenv for the profile folder the Tailscale lookup reads from the process token, dwmapi for the rounded corners
// of a window that shows one application, oleacc and propsys for the caption bar's accessible object (MSAA; propsys
// for its VARIANT conversions), and wintrust, wtsapi32, secur32, netapi32, ncrypt for in-process `rdx-ops`
// (Authenticode checks, scheduled tasks, TLS platform verification). The C runtime is not on this list: it is linked
// in (+crt-static), and a program that still imports vcruntime140.dll, the universal runtime or ucrtbase.dll would
// need a redistributable installed.
const SYSTEM_DLLS = new Set([
  "advapi32.dll", "avrt.dll", "bcrypt.dll", "bcryptprimitives.dll", "combase.dll", "crypt32.dll", "d2d1.dll", "d3d11.dll", "dcomp.dll",
  "dnsapi.dll", "dwmapi.dll", "dwrite.dll", "dxgi.dll", "gdi32.dll", "imm32.dll", "iphlpapi.dll", "kernel32.dll", "mfplat.dll",
  "ncrypt.dll", "netapi32.dll", "ntdll.dll", "ole32.dll", "oleacc.dll", "oleaut32.dll", "propsys.dll", "secur32.dll", "shcore.dll",
  "shell32.dll", "uiautomationcore.dll", "user32.dll", "userenv.dll", "wintrust.dll", "ws2_32.dll", "wtsapi32.dll",
]);
// What only the interface imports, all system libraries: common controls version 6 (through its manifest), the
// system's ICU (Windows 10 version 1703 and later) and winmm for the timer resolution.
const INTERFACE_DLLS = new Set(["comctl32.dll", "icuuc.dll", "winmm.dll"]);
const C_RUNTIME = /^(?:vcruntime|msvcp|msvcr|concrt|vcomp)[0-9a-z_]*\.dll$|^ucrtbase\.dll$|^api-ms-win-crt-/i;

export function parseArgs(args) {
  if (args.length === 1 && args[0] === "--help") return null;
  const options = {};
  for (let index = 0; index < args.length; index += 2) {
    const key = args[index];
    if (!["--channel", "--app", "--interface", "--with-interface", "--out", "--base-url", "--verify-cli", "--catalog"].includes(key) ||
        !args[index + 1] || key in options)
      throw new Error("Provide each option once; see --help");
    options[key] = args[index + 1];
  }
  const local = (key, name) => {
    const value = options[key];
    if (!value || !/^[A-Za-z]:[\\/]/.test(value) || !win32.isAbsolute(value) ||
        (name && win32.basename(value).toLowerCase() !== name))
      throw new Error(`${key} must be an absolute local path${name ? ` to ${name}` : ""}`);
    return value;
  };
  if ("--verify-cli" in options) {
    if (Object.keys(options).length !== 2) throw new Error("--verify-cli takes only --catalog");
    return { mode: "verify-cli", cli: local("--verify-cli", "rdx.exe"), catalog: local("--catalog") };
  }
  const channel = options["--channel"];
  const isInterface = "--interface" in options;
  if (!Object.hasOwn(APP_ROOTS, channel))
    throw new Error(`The Windows ${isInterface ? "interface" : "app"} is built for the development or release channel`);
  if (isInterface) {
    if ("--app" in options || "--base-url" in options || "--with-interface" in options ||
        Object.keys(options).length !== 3)
      throw new Error("Provide one --channel, --interface and --out, and no --app or --base-url; see --help");
    return { mode: "stage", component: "interface", channel, interface: local("--interface", INTERFACE_EXECUTABLE),
      out: local("--out") };
  }
  const baseUrl = "--base-url" in options ? componentBaseUrl(options["--base-url"]) : undefined;
  if (Object.keys(options).length !== (baseUrl ? 5 : 4))
    throw new Error("Provide one --channel, --app, --with-interface and --out; see --help");
  // A release pin always names where the CLI downloads it: a release CLI is never seeded by hand.
  if (channel === "release" && !baseUrl) throw new Error("A release app needs --base-url");
  return { mode: "stage", channel, app: local("--app", APP_EXECUTABLE),
    withInterface: local("--with-interface", INTERFACE_EXECUTABLE), out: local("--out"), ...(baseUrl && { baseUrl }) };
}

/** A base the CLI would download from: HTTPS with a host and no credentials, query, fragment or blanks, without a
 * trailing slash, as dev_common.ps1's ConvertTo-ComponentBaseUrl takes it. */
export function componentBaseUrl(text) {
  let url;
  try { url = new URL(text); } catch { url = null; }
  if (!url || url.protocol !== "https:" || !url.hostname || url.username || url.password || /[?#\s]/.test(text))
    throw new Error(`--base-url must be an absolute https URL without credentials, query, fragment or spaces: ${text}`);
  return text.replace(/\/+$/, "");
}

const readFromRoot = relative => readFileSync(join(ROOT, relative), "utf8");

/** One `pub const NAME: <type> = N;` of a source file, which must be there exactly once (CRLF checkouts included). */
function constant(readSource, relative, name, type) {
  const source = readSource(relative).replace(/\r\n/g, "\n");
  const found = [...source.matchAll(new RegExp(`^pub const ${name}: ${type} = ([0-9]+);[ \\t]*$`, "gm"))];
  if (found.length !== 1) throw new Error(`Component protocol constant ${name} is unavailable`);
  return Number(found[0][1]);
}

/** The protocol versions the app speaks, read from the constants the CLI compiles, as scripts/app/bundle.py does. */
export function componentManifest(version, readSource = readFromRoot, channel = "development") {
  if (!Object.hasOwn(APP_ROOTS, channel)) throw new Error("Unsupported app channel");
  const u8 = (relative, name) => constant(readSource, relative, name, "u8");
  return {
    component: "app", version, channel, architecture: "x86_64",
    control_protocol: u8("crates/rdx-control/src/viewer.rs", "CONTROL_PROTOCOL"),
    owner_wire: u8("crates/rdx-control/src/client_owner/wire.rs", "PROTOCOL"),
    session_protocol: u8("crates/rdx-protocol/src/lib.rs", "SESSION_PROTOCOL"),
    direct_version: u8("crates/rdx-direct-media/src/v2.rs", "DM_VERSION_2"),
  };
}

/** What `rdx-component.json` says of the Windows interface (which links `rdx-ops` directly in-process). */
export function interfaceManifest(version, _readSource = readFromRoot, channel = "development") {
  if (!Object.hasOwn(INTERFACE_ROOTS, channel)) throw new Error("Unsupported interface channel");
  return {
    component: "interface", version, channel, architecture: "x86_64",
  };
}

/** A component's executable: x64, a GUI program, and nothing imported but system libraries and no C runtime. */
function guiExecutable(bytes, what, extraDlls = new Set()) {
  const info = executableArchitecture(bytes);
  const pe = bytes.readUInt32LE(0x3c);
  if (bytes.readUInt16LE(pe + 24 + 68) !== 2) throw new Error(`The ${what} must be a native x64 GUI executable`);
  for (const name of info.imports) {
    const lower = name.toLowerCase();
    if (C_RUNTIME.test(name)) throw new Error(`The ${what} imports the C runtime (${name}); build it with +crt-static`);
    if (!SYSTEM_DLLS.has(lower) && !extraDlls.has(lower) && !/^(?:api-ms-win|ext-ms-win)-[a-z0-9-]+\.dll$/i.test(name))
      throw new Error(`The ${what} imports a library that is not a system library (${name})`);
  }
  return info;
}

const APPLICATION_MANIFEST =
  /<assembly\s[^>]*xmlns\s*=\s*["']urn:schemas-microsoft-com:asm\.v1["'][^>]*>[\s\S]*?<\/assembly>/g;

/** The launch alert is a task dialog, which exists only in common controls version 6: without this dependency in the
 * app's one embedded manifest the function is not found and the alert silently does not appear (issue 722). */
function assertCommonControlsSix(bytes) {
  const refuse = detail => {
    throw new Error("The app's task dialogs need Microsoft.Windows.Common-Controls version 6: its one application " +
      `manifest must depend on it (${detail})`);
  };
  const manifests = [...bytes.toString("latin1").matchAll(APPLICATION_MANIFEST)];
  if (manifests.length !== 1) refuse(`the image holds ${manifests.length} application manifests, not one`);
  const attribute = (element, name) => element.match(new RegExp(`\\b${name}\\s*=\\s*(["'])(.*?)\\1`))?.[2];
  const found = [...manifests[0][0].matchAll(/<dependentAssembly\b[\s\S]*?<assemblyIdentity\b[^>]*>/g)]
    .map(match => match[0].match(/<assemblyIdentity\b[^>]*>/)[0])
    .filter(identity => attribute(identity, "name") === "Microsoft.Windows.Common-Controls");
  if (found.length !== 1) refuse(`it has ${found.length} such dependencies, not one`);
  if (!/^6\./.test(attribute(found[0], "version") ?? "")) refuse(`its version is ${attribute(found[0], "version") ?? "absent"}`);
}

/** The app's executable: the common check, and the manifest rule above. */
export function appExecutable(bytes) {
  const info = guiExecutable(bytes, "app");
  assertCommonControlsSix(bytes);
  return info;
}

/** The interface never asks for elevation: its one embedded manifest has one execution level, asInvoker, and no uiAccess. */
function assertRunsAsInvoker(bytes) {
  const refuse = detail => {
    throw new Error("The interface must run with the rights of whoever starts it: its manifest must request " +
      `asInvoker without uiAccess (${detail})`);
  };
  const manifests = [...bytes.toString("latin1").matchAll(APPLICATION_MANIFEST)];
  if (manifests.length !== 1) refuse(`the image holds ${manifests.length} application manifests, not one`);
  const levels = [...manifests[0][0].matchAll(/<requestedExecutionLevel\b[^>]*>/g)];
  if (levels.length !== 1) refuse(`it has ${levels.length} requestedExecutionLevel elements, not one`);
  const attribute = name => levels[0][0].match(new RegExp(`\\b${name}\\s*=\\s*(["'])(.*?)\\1`))?.[2];
  if (attribute("level") !== "asInvoker") refuse(`its level is ${attribute("level") ?? "absent"}`);
  const uiAccess = attribute("uiAccess");
  if (uiAccess !== undefined && !/^false$/i.test(uiAccess)) refuse(`its uiAccess is ${uiAccess}`);
}

/** The interface's executable: the app's check, three more system libraries, and the manifest rule above. */
export function interfaceExecutable(bytes) {
  const info = guiExecutable(bytes, "interface", INTERFACE_DLLS);
  assertRunsAsInvoker(bytes);
  return info;
}

/** The one pin the CLI compiles for the app, in the shape of its ArtifactPin. */
function appPin({ manifest, entries, archive, baseUrl }) {
  const root = APP_ROOTS[manifest.channel];
  const isGithubReleases = Boolean(
    baseUrl && /^https:\/\/github\.com\/[A-Za-z0-9._-]+\/[A-Za-z0-9._-]+\/releases$/.test(baseUrl)
  );
  const url = isGithubReleases
    ? `${baseUrl}/download/v${manifest.version}/update-component-${archive.sha256}.tar.gz`
    : baseUrl
      ? `${baseUrl}/components/archive-${archive.sha256}.tar.gz`
      : "";
  return {
    component: manifest.component, version: manifest.version, rust_target: TARGET,
    component_architecture: manifest.architecture, control_protocol: manifest.control_protocol,
    owner_wire: manifest.owner_wire, session_protocol: manifest.session_protocol, direct_version: manifest.direct_version,
    app_name: root, url,
    compressed_bytes: archive.compressedBytes, archive_sha256: archive.sha256,
    tree_sha256: treeDigest(entries, root), max_expanded_bytes: archive.expandedBytes,
    max_entries: entries.length + 1, max_file_bytes: Math.max(...entries.map(entry => entry.size)),
    max_path_bytes: 255, max_depth: 16,
  };
}

export function pinCatalog(pin, channel = "development") {
  if (!Object.hasOwn(APP_ROOTS, channel)) throw new Error("Unsupported app channel");
  return JSON.stringify({ schema_version: 1, channel, artifacts: [pin] });
}

/** A CLI holds a pin only if the whole pin was compiled in, as the catalog file embeds it; one built without the pin, or with an earlier, does not. */
export function cliHoldsPin(cliBytes, pin) {
  if (!cliBytes.includes(JSON.stringify(pin)))
    throw new Error("The CLI was not compiled with this app's pin");
}

async function sha256(path) {
  const hash = createHash("sha256");
  for await (const chunk of createReadStream(path)) hash.update(chunk);
  return hash.digest("hex");
}

async function ordinary(path) {
  const metadata = await lstat(path);
  if (!metadata.isFile() || metadata.isSymbolicLink() || metadata.size === 0 || metadata.size > 1024 ** 3)
    throw new Error("Expected a bounded ordinary component file");
}

/** Reads a bounded ordinary file once (refusing symlinks), validates its bytes, and returns the exact buffer and digest. */
export async function readValidated(path, check) {
  const meta = await lstat(path);
  if (!meta.isFile() || meta.isSymbolicLink() || meta.size === 0 || meta.size > 1024 ** 3)
    throw new Error("Expected a bounded ordinary component file");
  const flags = constants.O_RDONLY | (constants.O_NOFOLLOW ?? 0);
  const handle = await open(path, flags);
  let bytes;
  try {
    const opened = await handle.stat();
    if (!opened.isFile() || opened.size === 0 || opened.size > 1024 ** 3 ||
        (process.platform !== "win32" && (opened.dev !== meta.dev || opened.ino !== meta.ino)))
      throw new Error("Expected a bounded ordinary component file");
    bytes = await handle.readFile();
    if (bytes.length !== opened.size)
      throw new Error("Component file changed while reading");
  } finally {
    await handle.close();
  }
  const info = check(bytes);
  return { bytes, size: bytes.length, sha256: createHash("sha256").update(bytes).digest("hex"), info };
}

/** Writes bytes into `directory/name` via a sibling exclusive temp file and atomic rename. */
export async function writeAtomic(directory, name, bytes) {
  const temporary = join(directory, `.${name}.${process.pid}.${randomBytes(6).toString("hex")}.tmp`);
  const target = join(directory, name);
  try {
    await writeFile(temporary, bytes, { flag: "wx" });
    await rename(temporary, target);
  } catch (error) {
    await rm(temporary, { force: true }).catch(() => {});
    throw error;
  }
  return target;
}

function workspaceVersion() {
  const version = readFileSync(join(ROOT, "Cargo.toml"), "utf8")
    .match(/\[workspace\.package\][\s\S]*?^version\s*=\s*"([^"]+)"/m)?.[1];
  if (!version) throw new Error("Workspace version unavailable");
  return version;
}

/** Stages one component's executable and manifest as its archive in `out`, checking and reporting as it goes.
 * `companions` are further programs of the same folder, each `{ name, source, check }`, staged and checked like
 * the executable. `finish` is given what the archive is and returns the rest of the report and of the result. */
async function stageComponent(kind, { source, companions = [], channel, out, version, check, manifestFor, finish }) {
  const root = kind.roots[channel];
  const programs = [{ name: kind.executable, source, check }, ...companions];
  const validated = [];
  for (const program of programs) {
    const loaded = await readValidated(program.source, program.check);
    validated.push({ name: program.name, ...loaded });
  }
  const manifest = manifestFor(version, channel);
  const manifestBytes = Buffer.from(JSON.stringify(manifest, null, 2) + "\n", "utf8");
  const expectedFiles = new Map([
    ...validated.map(item => [item.name, { size: item.size, sha256: item.sha256 }]),
    [MANIFEST, { size: manifestBytes.length, sha256: createHash("sha256").update(manifestBytes).digest("hex") }],
  ]);
  await mkdir(dirname(out), { recursive: true });
  await mkdir(out);
  const report = { schema_version: 1, outcome: "in_progress", channel, target: "windows-x64",
    signing: "not_performed", installation: "not_performed" };
  try {
    const bundle = join(out, "bundle");
    await mkdir(bundle);
    for (const item of validated) await writeAtomic(bundle, item.name, item.bytes);
    await writeAtomic(bundle, MANIFEST, manifestBytes);
    const names = (await readdir(bundle)).sort();
    if (JSON.stringify(names) !== JSON.stringify([...expectedFiles.keys()].sort()))
      throw new Error("Unexpected app package inventory");
    const entries = [];
    for (const name of names) {
      await ordinary(join(bundle, name));
      const entry = { path: name, type: "file", size: (await stat(join(bundle, name))).size,
        sha256: await sha256(join(bundle, name)) };
      const expected = expectedFiles.get(name);
      if (entry.size !== expected.size || entry.sha256 !== expected.sha256)
        throw new Error("Packaged component differs from its validated bytes");
      entries.push(entry);
    }
    const archive = join(out, kind.archive);
    const expandedBytes = await archiveBundle(bundle, entries, archive, root);
    const { reported, returned } = await finish({ manifest, entries, root, archive: {
      file: kind.archive, compressedBytes: (await stat(archive)).size, sha256: await sha256(archive), expandedBytes } });
    Object.assign(report, { outcome: "staged_unauthenticated", version, component: manifest, ...reported });
    return { out, bundle, archive, ...returned };
  } catch (error) {
    report.outcome = "failed";
    report.failure = error.message;
    throw error;
  } finally {
    await writeFile(join(out, "report.json"), JSON.stringify(report, null, 2) + "\n");
  }
}

/** The app's folder: the app and, beside it, the interface a plain launch starts, under the app's one manifest. */
export async function packageApp({ app, withInterface, channel, out, version = workspaceVersion(), baseUrl }) {
  if (!Object.hasOwn(APP_ROOTS, channel)) throw new Error("The Windows app is built for the development or release channel");
  return stageComponent(APP, { source: app, channel, out, version, check: appExecutable,
    companions: [{ name: INTERFACE_EXECUTABLE, source: withInterface, check: interfaceExecutable }],
    manifestFor: (appVersion, appChannel) => componentManifest(appVersion, undefined, appChannel),
    finish: async ({ manifest, entries, archive }) => {
      const pin = appPin({ manifest, entries, baseUrl, archive });
      await writeFile(join(out, "app-catalog.json"), pinCatalog(pin, channel) + "\n");
      return { reported: { pin }, returned: { pin } };
    } });
}

/** The interface is pinned by no CLI yet, so it has an archive and a report but no pin and no catalog. */
export async function packageInterface({ interface: program, channel, out, version = workspaceVersion() }) {
  if (!Object.hasOwn(INTERFACE_ROOTS, channel))
    throw new Error("The Windows interface is built for the development or release channel");
  return stageComponent(INTERFACE, { source: program, channel, out, version, check: interfaceExecutable,
    manifestFor: (interfaceVersion, interfaceChannel) =>
      interfaceManifest(interfaceVersion, undefined, interfaceChannel),
    finish: async ({ entries, root, archive }) => ({ returned: {}, reported: { archive: {
      file: archive.file, sha256: archive.sha256, compressed_bytes: archive.compressedBytes,
      expanded_bytes: archive.expandedBytes, tree_sha256: treeDigest(entries, root), entries: entries.length } } }) });
}

async function main(args) {
  const options = parseArgs(args);
  if (!options) { console.log(HELP); return; }
  if (options.mode === "verify-cli") {
    const pin = JSON.parse(await readFile(options.catalog, "utf8")).artifacts[0];
    cliHoldsPin(await readFile(options.cli), pin);
    console.log("The CLI holds the app's pin.");
    return;
  }
  if (process.platform !== "win32" || process.arch !== "x64") throw new Error("Native Windows x64 is required");
  if (options.component === "interface") {
    await packageInterface(options);
    const { archive } = JSON.parse(await readFile(join(options.out, "report.json"), "utf8"));
    console.log(`Native Windows interface staged (${archive.compressed_bytes} bytes, tree ${archive.tree_sha256}).`);
    return;
  }
  const { pin } = await packageApp(options);
  console.log(`Native Windows app staged (${pin.compressed_bytes} bytes, tree ${pin.tree_sha256}).`);
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
  try {
    await main(process.argv.slice(2));
  } catch (error) {
    console.error(error.message);
    process.exitCode = 1;
  }
}
