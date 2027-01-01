#!/usr/bin/env node
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { closeSync, constants, fstatSync, lstatSync, openSync, readSync, realpathSync } from 'node:fs';
import { createRequire } from 'node:module';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const VERSION = '0.2.0-preview.0';
const SEMVER = /^(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)(?:-(?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*)(?:\.(?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*))*)?$/;
const NATIVE_PACKAGE = '@getrdx/rdx-darwin-arm64';
const OWNER_VARIABLE = 'RDX_LAUNCHER_OWNER_FD';
const GREETING = 'RDX-LAUNCHER-OWNER/1\n';
const MAX_BINARY = 128 * 1024 * 1024;
const CHUNK_SIZE = 64 * 1024;
const SIGNALS = ['SIGINT', 'SIGTERM', 'SIGHUP'];
const SCRIPT = realpathSync(fileURLToPath(import.meta.url));
const exact = (value, keys) => value !== null && typeof value === 'object' && !Array.isArray(value) &&
  Object.keys(value).length === keys.length && keys.every(key => Object.hasOwn(value, key));
const equal = (value, expected) => JSON.stringify(value) === JSON.stringify(expected);

function readRegular(path, maximum, executable = false) {
  let fd;
  try {
    fd = openSync(path, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
    const before = fstatSync(fd);
    if (!before.isFile() || before.size < 1 || before.size > maximum || (executable && !(before.mode & 0o111))) throw Error();
    const data = Buffer.alloc(before.size);
    let offset = 0;
    while (offset < data.length) {
      const count = readSync(fd, data, offset, data.length - offset, null);
      if (count === 0) throw Error();
      offset += count;
    }
    if (readSync(fd, Buffer.alloc(1), 0, 1, null) !== 0) throw Error();
    const after = fstatSync(fd);
    if (before.size !== after.size || before.mtimeMs !== after.mtimeMs || before.ctimeMs !== after.ctimeMs) throw Error();
    return data;
  } catch {
    throw Error(executable ? 'The native RDX executable is missing or unsafe. Reinstall this preview from its matching local tarballs.' : 'RDX package metadata is missing or invalid. Stage and reinstall the matching preview packages.');
  } finally {
    if (fd !== undefined) closeSync(fd);
  }
}

function hashRegularExecutable(path, maximum) {
  let fd;
  try {
    fd = openSync(path, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
    const before = fstatSync(fd);
    if (!before.isFile() || before.size < 1 || before.size > maximum || !(before.mode & 0o111)) throw Error();
    const chunk = Buffer.allocUnsafe(Math.min(CHUNK_SIZE, before.size));
    const hash = createHash('sha256');
    let total = 0;
    while (total < before.size) {
      const toRead = Math.min(chunk.length, before.size - total);
      const count = readSync(fd, chunk, 0, toRead, null);
      if (count === 0) throw Error();
      hash.update(count === chunk.length ? chunk : chunk.subarray(0, count));
      total += count;
    }
    if (readSync(fd, chunk, 0, 1, null) !== 0) throw Error();
    const after = fstatSync(fd);
    if (before.size !== after.size || before.mtimeMs !== after.mtimeMs || before.ctimeMs !== after.ctimeMs) throw Error();
    return { size: total, sha256: hash.digest('hex') };
  } catch {
    throw Error('The native RDX executable is missing or unsafe. Reinstall this preview from its matching local tarballs.');
  } finally {
    if (fd !== undefined) closeSync(fd);
  }
}

function readJson(path) {
  const data = readRegular(path, 16384);
  try { return JSON.parse(data.toString('utf8')); }
  catch { throw Error('RDX package metadata is invalid. Reinstall the matching preview packages.'); }
}

export function validateManifest(value) {
  if (!exact(value, ['schemaVersion', 'packageVersion', 'launcherOwnerProtocol', 'targets']) ||
      value.schemaVersion !== 1 || value.packageVersion !== VERSION || value.launcherOwnerProtocol !== 1 ||
      !exact(value.targets, ['darwin-arm64'])) throw Error('This RDX preview manifest is incompatible.');
  const target = value.targets['darwin-arm64'];
  if (!exact(target, ['package', 'packageVersion', 'binary', 'size', 'sha256', 'cliVersion', 'channel']) ||
      target.package !== NATIVE_PACKAGE || target.packageVersion !== VERSION || target.binary !== 'bin/rdx' ||
      !Number.isSafeInteger(target.size) || target.size < 1 || target.size > MAX_BINARY ||
      typeof target.sha256 !== 'string' || !/^[a-f0-9]{64}$/.test(target.sha256) ||
      typeof target.cliVersion !== 'string' || !SEMVER.test(target.cliVersion) || target.channel !== 'development') throw Error('This RDX preview target is incompatible.');
  return target;
}

export function verifiedExecutable(wrapperDirectory, platform = process.platform, arch = process.arch) {
  if (platform !== 'darwin' || arch !== 'arm64') throw Error('This private RDX preview supports Apple silicon macOS only.');
  const metadata = readJson(join(wrapperDirectory, 'package.json'));
  if (!exact(metadata, ['name', 'version', 'private', 'license', 'type', 'engines', 'bin', 'files', 'optionalDependencies']) ||
      metadata.name !== '@getrdx/rdx' || metadata.version !== VERSION || metadata.private !== true ||
      metadata.license !== 'MIT OR Apache-2.0' || metadata.type !== 'module' || !equal(metadata.engines, { node: '>=22' }) ||
      !equal(metadata.bin, { rdx: 'bin/rdx.mjs' }) || !equal(metadata.files, ['bin/rdx.mjs', 'native-manifest.json']) ||
      !equal(metadata.optionalDependencies, { [NATIVE_PACKAGE]: VERSION })) throw Error('This RDX preview package is incompatible.');
  const target = validateManifest(readJson(join(wrapperDirectory, 'native-manifest.json')));
  let metadataPath;
  try { metadataPath = createRequire(join(wrapperDirectory, 'package.json')).resolve(NATIVE_PACKAGE + '/package.json'); }
  catch { throw Error(`The optional ${NATIVE_PACKAGE}@${VERSION} package is missing. Install both matching local preview tarballs with optional dependencies enabled.`); }
  const native = readJson(metadataPath);
  if (!exact(native, ['name', 'version', 'private', 'license', 'os', 'cpu', 'files']) ||
      native.name !== target.package || native.version !== target.packageVersion || native.private !== true ||
      native.license !== 'MIT OR Apache-2.0' || !equal(native.os, ['darwin']) || !equal(native.cpu, ['arm64']) ||
      !equal(native.files, ['bin/rdx'])) throw Error('The installed native RDX package does not match this launcher.');
  let executable;
  try {
    const packageDirectory = realpathSync(dirname(metadataPath));
    const directory = lstatSync(join(packageDirectory, 'bin'));
    if (!directory.isDirectory() || directory.isSymbolicLink()) throw Error();
    executable = join(packageDirectory, target.binary);
  } catch { throw Error('The native RDX executable directory is missing or unsafe. Reinstall the matching preview packages.'); }
  const binary = hashRegularExecutable(executable, MAX_BINARY);
  if (binary.size !== target.size || binary.sha256 !== target.sha256) throw Error('The native RDX executable failed its integrity check. Reinstall the matching preview packages.');
  return executable;
}

export function runNative(executable, argv, { spawnImpl = spawn, runtime = process } = {}) {
  const parent = runtime.ppid;
  if (parent === 1) return Promise.reject(Error('The RDX launcher has lost its owning process. Run RDX again from a live terminal.'));
  return new Promise((done, reject) => {
    let child, owner, failure, parentWatch;
    const forward = signal => {
      if (child && child.exitCode === null && child.signalCode === null) {
        try { child.kill(signal); } catch { /* The exact child may already have exited. */ }
      }
    };
    const handlers = new Map(SIGNALS.map(signal => [signal, () => forward(signal)]));
    for (const [signal, handler] of handlers) runtime.on(signal, handler);
    const cleanup = () => {
      clearInterval(parentWatch);
      for (const [signal, handler] of handlers) runtime.removeListener(signal, handler);
      owner?.destroy();
    };
    try {
      child = spawnImpl(executable, argv, { shell: false, detached: false,
        stdio: ['inherit', 'inherit', 'inherit', 'pipe'], env: { ...runtime.env, [OWNER_VARIABLE]: '3' } });
      owner = child.stdio[3];
      const ownerFailed = () => {
        if (failure) return;
        failure = Error('The RDX launcher owner channel failed.');
        clearInterval(parentWatch);
        owner?.destroy();
        forward('SIGTERM');
      };
      owner.on('error', ownerFailed);
      child.once('spawn', () => owner.write(GREETING, error => { if (error) ownerFailed(); }));
      child.once('error', () => { cleanup(); reject(Error('Could not start the verified native RDX executable.')); });
      child.once('close', (code, signal) => {
        cleanup();
        if (failure) reject(failure);
        else done({ code, signal });
      });
      parentWatch = setInterval(() => {
        if (runtime.ppid !== parent) ownerFailed();
      }, 100);
    } catch {
      cleanup();
      if (child) {
        forward('SIGTERM');
        child.once('close', () => reject(Error('Could not initialize the RDX launcher owner channel.')));
      } else reject(Error('Could not start the verified native RDX executable.'));
    }
  });
}

async function main() {
  try {
    const directory = dirname(dirname(SCRIPT));
    const executable = verifiedExecutable(directory);
    const result = await runNative(executable, process.argv.slice(2));
    if (result.signal) {
      process.exitCode = 1;
      process.kill(process.pid, result.signal);
    } else process.exitCode = Number.isInteger(result.code) ? result.code : 1;
  } catch (error) {
    process.stderr.write(`rdx: ${error.message}\n`);
    process.exitCode = 1;
  }
}

if (process.argv[1] && realpathSync(resolve(process.argv[1])) === SCRIPT) await main();
