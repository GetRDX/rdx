#!/usr/bin/env node
import { spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { createReadStream } from "node:fs";
import { lstat, mkdir, mkdtemp, readFile, realpath, readdir, stat, writeFile } from "node:fs/promises";
import { dirname, join, relative, resolve, win32 } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { readValidated, writeAtomic } from "./package_windows_app.mjs";
import { archiveBundle, executableArchitecture, systemDependencies, treeDigest } from "./windows_component_archive.mjs";

const ROOT = dirname(dirname(fileURLToPath(import.meta.url)));
const NAMES = { development: "rdx-host-development-win32-x64", release: "rdx-host-win32-x64" };
const HELP = `Stage a Windows x64 RDX host component from locally built binaries.
Run from the saved project's .codex directory.

Usage: node ../scripts/package_windows_host.mjs --channel development|release --host C:\\absolute\\rdx-host.exe --media C:\\absolute\\rdx_media.dll --startup C:\\absolute\\rdx-startup.exe

The host and startup owner must expose --component-info. The host must link to the supplied media DLL.
Retains an unauthenticated archive and private report under target/windows/host/<channel>/stage-*.
Staging does not sign, install, host, or qualify a release catalog.
`;

/** The arguments, refused when they name no staging. */
export function parseArgs(args) {
  if (args.length === 1 && args[0] === "--help") return null;
  const options = {};
  for (let index = 0; index < args.length; index += 2) {
    const key = args[index];
    if (!["--channel", "--host", "--media", "--startup"].includes(key) || !args[index + 1] || key in options)
      throw new Error("Provide one --channel, --host, --media, and --startup; see --help");
    options[key] = args[index + 1];
  }
  if (!Object.hasOwn(NAMES, options["--channel"])) throw new Error("Unsupported host channel");
  for (const [key, name] of [["--host", "rdx-host.exe"], ["--media", "rdx_media.dll"], ["--startup", "rdx-startup.exe"]]) {
    const value = options[key];
    if (!value || !/^[A-Za-z]:[\\/]/.test(value) || !win32.isAbsolute(value) ||
        win32.basename(value).toLowerCase() !== name)
      throw new Error(`${key} must be an absolute local path to ${name}`);
  }
  return { channel: options["--channel"], host: options["--host"], media: options["--media"], startup: options["--startup"] };
}

export function mediaArchitecture(bytes) {
  if (bytes.length < 0x100 || bytes.readUInt16LE(0) !== 0x5a4d) throw new Error("Expected PE32+ x64 media DLL");
  const pe = bytes.readUInt32LE(0x3c);
  if (pe < 0x40 || pe > bytes.length - 26 || bytes.readUInt32LE(pe) !== 0x4550 ||
      !(bytes.readUInt16LE(pe + 22) & 0x2000)) throw new Error("Expected PE32+ x64 media DLL");
  const copy = Buffer.from(bytes);
  copy.writeUInt16LE(copy.readUInt16LE(pe + 22) & ~0x2000, pe + 22);
  return executableArchitecture(copy);
}

export function startupArchitecture(bytes) {
  const info = executableArchitecture(bytes);
  const pe = bytes.readUInt32LE(0x3c);
  if (bytes.readUInt16LE(pe + 24 + 68) !== 2)
    throw new Error("Startup owner must be a native x64 GUI executable");
  return info;
}

export function validateHostComponent(output, { channel, version, component = "host", schemaVersion = 1 }) {
  if (Buffer.byteLength(output) > 4096) throw new Error("Host component identity exceeded its output bound");
  let value;
  try { value = JSON.parse(output); } catch { throw new Error("Host component identity is malformed"); }
  const keys = ["component", "version", "channel", "architecture", "control_protocol", "session_protocol", "media_abi"];
  if (!value || Array.isArray(value) || typeof value !== "object" ||
      JSON.stringify(Object.keys(value).sort()) !== JSON.stringify(keys.sort()))
    throw new Error("Host component identity has an unexpected schema");
  const expected = { component, version, channel, architecture: "x86_64",
    control_protocol: 4, session_protocol: 4, media_abi: 6 };
  for (const [key, wanted] of Object.entries(expected))
    if (value[key] !== wanted) throw new Error(`Host component identity mismatch for ${key}`);
  return { schema_version: schemaVersion, ...value };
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

async function run(command, args, { cwd, log, timeout = 10000 } = {}) {
  const child = spawn(command, args, { cwd, windowsHide: true, stdio: ["ignore", "pipe", "pipe"] });
  const chunks = [];
  let size = 0;
  let overflow = false;
  child.stdout.on("data", bytes => { size += bytes.length; if (size <= 4096) chunks.push(bytes); else overflow = true; });
  child.stderr.on("data", bytes => { size += bytes.length; overflow = true; });
  const timer = setTimeout(() => { if (child.pid) child.kill(); }, timeout);
  try {
    const result = await new Promise(resolve => {
      child.once("error", error => resolve({ error }));
      child.once("close", code => resolve({ code }));
    });
    const output = Buffer.concat(chunks).toString("utf8");
    if (log) await writeFile(log, output);
    if (result.error || result.code !== 0 || overflow) throw new Error("Host component identity command failed");
    return output;
  } finally { clearTimeout(timer); }
}

async function sourceChain(path) {
  let current = resolve(path);
  for (;;) {
    const metadata = await lstat(current);
    if (metadata.isSymbolicLink()) throw new Error("Reparse point in source path");
    const parent = dirname(current);
    if (parent === current) break;
    current = parent;
  }
}

export async function stage({ channel, host, media, startup }) {
  if (process.platform !== "win32" || process.arch !== "x64") throw new Error("Native Windows x64 is required");
  parseArgs(["--channel", channel, "--host", host, "--media", media, "--startup", startup]);
  const common = resolve(ROOT, (await run("git", ["-C", ROOT, "rev-parse", "--git-common-dir"],
    { cwd: process.cwd() })).trim());
  const saved = join(dirname(common), ".codex");
  if ((await realpath(process.cwd())).toLowerCase() !== (await realpath(saved)).toLowerCase())
    throw new Error("Run staging from the saved project's .codex directory");
  const base = join(ROOT, "target/windows/host", channel);
  await mkdir(base, { recursive: true });
  const staging = await mkdtemp(join(base, "stage-"));
  const report = { schema_version: 2, outcome: "in_progress", channel, target: "windows-x64",
    signing: "not_performed", installation: "not_performed", host_verification: "not_performed",
    hashes: {} };
  try {
    await sourceChain(host); await sourceChain(media); await sourceChain(startup);
    const hostValidated = await readValidated(host, executableArchitecture);
    const mediaValidated = await readValidated(media, mediaArchitecture);
    const startupValidated = await readValidated(startup, startupArchitecture);
    if (hostValidated.info.imports.some(name => name.toLowerCase() === "rdx_media.dll"))
      throw new Error("Host imports rdx_media.dll; it must not link the media library");
    systemDependencies(hostValidated.info.imports);
    systemDependencies(mediaValidated.info.imports);
    systemDependencies(startupValidated.info.imports);
    const workspace = await readFile(join(ROOT, "Cargo.toml"), "utf8");
    const version = workspace.match(/\[workspace\.package\][\s\S]*?^version\s*=\s*"([^"]+)"/m)?.[1];
    if (!version) throw new Error("Workspace version unavailable");
    const bundle = join(staging, "bundle");
    await mkdir(bundle);
    for (const [name, validated] of [
      ["rdx-host.exe", hostValidated],
      ["rdx_media.dll", mediaValidated],
      ["rdx-startup.exe", startupValidated],
    ]) await writeAtomic(bundle, name, validated.bytes);
    const manifest = validateHostComponent(await run(join(bundle, "rdx-host.exe"), ["--component-info"],
      { cwd: saved, log: join(staging, "component-info.log") }), { channel, version, schemaVersion: 2 });
    validateHostComponent(await run(join(bundle, "rdx-startup.exe"), ["--component-info"],
      { cwd: saved, log: join(staging, "startup-component-info.log") }),
    { channel, version, component: "startup-owner", schemaVersion: 2 });
    const manifestBytes = Buffer.from(JSON.stringify(manifest, null, 2) + "\n", "utf8");
    await writeAtomic(bundle, "rdx-component.json", manifestBytes);
    const expectedFiles = new Map([
      ["rdx-component.json", { size: manifestBytes.length, sha256: createHash("sha256").update(manifestBytes).digest("hex") }],
      ["rdx-host.exe", { size: hostValidated.size, sha256: hostValidated.sha256 }],
      ["rdx-startup.exe", { size: startupValidated.size, sha256: startupValidated.sha256 }],
      ["rdx_media.dll", { size: mediaValidated.size, sha256: mediaValidated.sha256 }],
    ]);
    const names = (await readdir(bundle)).sort();
    if (JSON.stringify(names) !== JSON.stringify(["rdx-component.json", "rdx-host.exe", "rdx-startup.exe", "rdx_media.dll"]))
      throw new Error("Unexpected host package inventory");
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
    const root = NAMES[channel];
    const archive = join(staging, "host.app.tar.gz");
    const expandedBytes = await archiveBundle(bundle, entries, archive, root);
    report.version = version;
    report.component = manifest;
    report.package = { file: "host.app.tar.gz", compressed_bytes: (await stat(archive)).size,
      expanded_bytes: expandedBytes, tree_sha256: treeDigest(entries, root),
      manifest_sha256: entries[0].sha256, host_sha256: entries[1].sha256,
      startup_sha256: entries[2].sha256, media_sha256: entries[3].sha256 };
    report.hashes.archive = await sha256(archive);
    report.outcome = "staged_unauthenticated";
    console.log(`Native Windows host staged. Private report: ${relative(ROOT, join(staging, "report.json"))}`);
    return { staging, bundle, archive };
  } catch (error) {
    report.outcome = "failed";
    report.failure = error.message;
    throw error;
  } finally {
    await writeFile(join(staging, "report.json"), JSON.stringify(report, null, 2) + "\n");
  }
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
  try {
    const options = parseArgs(process.argv.slice(2));
    if (options) await stage(options); else console.log(HELP);
  } catch (error) {
    console.error(error.message);
    process.exitCode = 1;
  }
}
