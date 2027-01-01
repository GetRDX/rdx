import assert from 'node:assert/strict';
import { EventEmitter } from 'node:events';
import { createHash } from 'node:crypto';
import { chmodSync, copyFileSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { spawnSync } from 'node:child_process';
import { PassThrough } from 'node:stream';
import { fileURLToPath } from 'node:url';
import test from 'node:test';
import { runNative, validateManifest, verifiedExecutable } from '../bin/rdx.mjs';

const source = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const workspaceVersion = readFileSync(resolve(source, '../../Cargo.toml'), 'utf8')
  .match(/\[workspace\.package\][\s\S]*?^version\s*=\s*"([^"]+)"/m)?.[1];
assert.ok(workspaceVersion, 'workspace version unavailable');
const version = '0.2.0-preview.0';
const nativeName = '@getrdx/rdx-darwin-arm64';
const metadata = { name: nativeName, version, private: true, license: 'MIT OR Apache-2.0', os: ['darwin'], cpu: ['arm64'], files: ['bin/rdx'] };
const bytes = Buffer.from('#!/usr/bin/env node\nprocess.stdout.write("synthetic-native\\n");\n');
const manifest = () => ({ schemaVersion: 1, packageVersion: version, launcherOwnerProtocol: 1, targets: {
  'darwin-arm64': { package: nativeName, packageVersion: version, binary: 'bin/rdx',
    size: bytes.length, sha256: createHash('sha256').update(bytes).digest('hex'), cliVersion: workspaceVersion, channel: 'development' },
} });

function fixture(t) {
  const root = mkdtempSync(join(tmpdir(), 'rdx-npm-test-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const wrapper = join(root, 'node_modules/@getrdx/rdx');
  const native = join(root, 'node_modules', nativeName);
  for (const path of [join(wrapper, 'bin'), join(native, 'bin'), join(root, 'node_modules/.bin')]) mkdirSync(path, { recursive: true });
  copyFileSync(join(source, 'package.json'), join(wrapper, 'package.json'));
  copyFileSync(join(source, 'bin/rdx.mjs'), join(wrapper, 'bin/rdx.mjs'));
  writeFileSync(join(wrapper, 'native-manifest.json'), JSON.stringify(manifest()));
  writeFileSync(join(native, 'package.json'), JSON.stringify(metadata));
  writeFileSync(join(native, 'bin/rdx'), bytes, { mode: 0o755 });
  const link = join(root, 'node_modules/.bin/rdx');
  symlinkSync('../@getrdx/rdx/bin/rdx.mjs', link);
  return { root, wrapper, native, link };
}

test('only the exact preview manifest and owner protocol are accepted', () => {
  assert.equal(validateManifest(manifest()).package, nativeName);
  for (const mutate of [
    x => { x.extra = true; }, x => { x.launcherOwnerProtocol = 0; },
    x => { x.targets['linux-x64'] = x.targets['darwin-arm64']; },
    x => { x.targets['darwin-arm64'].packageVersion = '0.1.0'; },
    x => { x.targets['darwin-arm64'].binary = '../rdx'; },
    x => { x.targets['darwin-arm64'].size = 0; },
    x => { x.targets['darwin-arm64'].size = 129 * 1024 * 1024; },
    x => { x.targets['darwin-arm64'].sha256 = 'invalid'; },
    x => { x.targets['darwin-arm64'].cliVersion = ''; },
    x => { x.targets['darwin-arm64'].cliVersion = 'not-semver'; },
    x => { x.targets['darwin-arm64'].cliVersion = '0.2.0+build.1'; },
    x => { x.targets['darwin-arm64'].channel = 'release'; },
  ]) {
    const value = manifest(); mutate(value);
    assert.throws(() => validateManifest(value));
  }
});

test('native bytes, metadata, execute permission and fixed paths are checked before spawn', t => {
  const value = fixture(t), binary = join(value.native, 'bin/rdx');
  assert.equal(verifiedExecutable(value.wrapper, 'darwin', 'arm64'), realpathSync(binary));
  assert.throws(() => verifiedExecutable(value.wrapper, 'linux', 'x64'), /Apple silicon macOS/);
  writeFileSync(binary, Buffer.alloc(bytes.length, 1));
  assert.throws(() => verifiedExecutable(value.wrapper, 'darwin', 'arm64'), /integrity check/);
  writeFileSync(binary, bytes);
  chmodSync(binary, 0o644);
  assert.throws(() => verifiedExecutable(value.wrapper, 'darwin', 'arm64'), /missing or unsafe/);
  chmodSync(binary, 0o755);
  writeFileSync(join(value.native, 'package.json'), JSON.stringify({ ...metadata, version: '0.1.0' }));
  assert.throws(() => verifiedExecutable(value.wrapper, 'darwin', 'arm64'), /does not match/);
  writeFileSync(join(value.native, 'package.json'), JSON.stringify(metadata));
  const inert = join(value.root, 'inert'); writeFileSync(inert, bytes, { mode: 0o755 });
  rmSync(binary); symlinkSync(inert, binary);
  assert.throws(() => verifiedExecutable(value.wrapper, 'darwin', 'arm64'), /missing or unsafe/);
  rmSync(join(value.native, 'package.json'));
  assert.throws(() => verifiedExecutable(value.wrapper, 'darwin', 'arm64'), /metadata|optional/);
});

test('multi-chunk native executables pass streaming sha256 verification and reject tail corruption', t => {
  const value = fixture(t), binary = join(value.native, 'bin/rdx');
  const payload = Buffer.alloc(200 * 1024, 0x42);
  for (let i = 0; i < payload.length; i += 4099) payload[i] = i & 0xff;
  const multiManifest = manifest();
  multiManifest.targets['darwin-arm64'].size = payload.length;
  multiManifest.targets['darwin-arm64'].sha256 = createHash('sha256').update(payload).digest('hex');
  writeFileSync(join(value.wrapper, 'native-manifest.json'), JSON.stringify(multiManifest));
  writeFileSync(binary, payload, { mode: 0o755 });
  assert.equal(verifiedExecutable(value.wrapper, 'darwin', 'arm64'), realpathSync(binary));
  payload[150 * 1024] ^= 0x01;
  writeFileSync(binary, payload, { mode: 0o755 });
  assert.throws(() => verifiedExecutable(value.wrapper, 'darwin', 'arm64'), /integrity check/);
});

test('npm bin symlinks execute the entrypoint even when Node preserves the main symlink', t => {
  const value = fixture(t);
  writeFileSync(join(value.wrapper, 'native-manifest.json'), '{}');
  for (const flags of [[], ['--preserve-symlinks-main']]) {
    const result = spawnSync(process.execPath, [...flags, value.link, '--version'], { encoding: 'utf8', timeout: 5000 });
    assert.equal(result.status, 1);
    assert.match(result.stderr, /rdx: .*preview/);
    assert.equal(result.stdout, '');
  }
});

function processFixture() {
  const runtime = Object.assign(new EventEmitter(), { env: { SYNTHETIC: 'value', RDX_LAUNCHER_OWNER_FD: '99' }, ppid: 42 });
  const child = Object.assign(new EventEmitter(), { exitCode: null, signalCode: null, stdio: [null, null, null, new PassThrough()] });
  const signals = [];
  child.kill = signal => { signals.push(signal); return true; };
  return { runtime, child, signals };
}

test('argv and stdio stay intact; greeting and exact-child signal forwarding are retained', async () => {
  const { runtime, child, signals } = processFixture();
  const argv = ['space value', '雪', '"quote"', '$(inert)', '; inert', '--leading'];
  let captured;
  const result = runNative('/fixture/rdx', argv, { runtime, spawnImpl: (...args) => { captured = args; return child; } });
  child.emit('spawn');
  assert.equal(child.stdio[3].read().toString(), 'RDX-LAUNCHER-OWNER/1\n');
  assert.deepEqual(captured, ['/fixture/rdx', argv, { shell: false, detached: false,
    stdio: ['inherit', 'inherit', 'inherit', 'pipe'], env: { SYNTHETIC: 'value', RDX_LAUNCHER_OWNER_FD: '3' } }]);
  runtime.emit('SIGINT');
  assert.deepEqual(signals, ['SIGINT']);
  child.exitCode = 2; child.emit('close', 2, null);
  assert.deepEqual(await result, { code: 2, signal: null });
  assert.equal(runtime.listenerCount('SIGINT'), 0);
});

test('losing the immediate parent closes only the child owner channel', async () => {
  const { runtime, child, signals } = processFixture();
  const result = runNative('/fixture/rdx', [], { runtime, spawnImpl: () => child });
  runtime.ppid = 1;
  await new Promise(done => setTimeout(done, 150));
  assert.equal(child.stdio[3].destroyed, true);
  assert.deepEqual(signals, ['SIGTERM']);
  child.exitCode = 0; child.emit('close', 0, null);
  await assert.rejects(result, /owner channel failed/);
  await assert.rejects(runNative('/fixture/rdx', [], { runtime, spawnImpl: () => { throw Error('must not spawn'); } }), /lost its owning process/);
});

test('signal termination is preserved and spawn failures remove handlers', async () => {
  const { runtime, child } = processFixture();
  const result = runNative('/fixture/rdx', [], { runtime, spawnImpl: () => child });
  child.signalCode = 'SIGTERM'; child.emit('close', null, 'SIGTERM');
  assert.deepEqual(await result, { code: null, signal: 'SIGTERM' });
  await assert.rejects(runNative('/fixture/rdx', [], { runtime, spawnImpl: () => { throw Error('synthetic'); } }), /Could not start/);
  assert.equal(runtime.listenerCount('SIGTERM'), 0);
});
