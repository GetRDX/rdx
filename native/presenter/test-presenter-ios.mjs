// Builds the iOS xcframework (build.mjs), checks each slice is for its platform, links test/presenter-ios-test.mm
// against the simulator slice as an app links it (its headers and its library, nothing else of the source tree), and
// runs that app in an iOS simulator of its own: the UIKit display in a real window, frames through the frame-sink
// path, and the picture read back from the screen. The simulator is made for the run and deleted after it.
// Usage: node native/presenter/test-presenter-ios.mjs
// Exit 77 when this Mac has no iOS SDK, simulator SDK or available iOS simulator runtime, so the check counts as not run.
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { IOS_SLICES, MINIMUM_IOS, PORTABLE_FRAMEWORKS, UIKIT_FRAMEWORKS, XCFRAMEWORK_LIBRARY, buildPresenterXcframework,
  presenterCompiler } from "./build.mjs";

const NOT_RUN_EXIT = 77;
const BUNDLE_ID = "dev.panicisreal.rdx.presenter-ios-test";
const EXECUTABLE = "RDXPresenterTest";
const LAUNCH_TIMEOUT_MS = 180_000;
// LC_BUILD_VERSION's platform numbers (mach-o/loader.h).
const PLATFORMS = { "ios-arm64": "2", "ios-arm64-simulator": "7" };

function capture(command, args, options = {}) {
  const result = spawnSync(command, args, { encoding: "utf8", ...options });
  if (result.error) throw result.error;
  return result;
}

function run(what, command, args) {
  const result = spawnSync(command, args, { stdio: "inherit" });
  if (result.status !== 0 || result.error) throw Error(`${what} failed`);
}

function notRun(reason) {
  console.log(`NOT RUN: ${reason}; the presenter's iOS simulator test did not run`);
  process.exit(NOT_RUN_EXIT);
}

/** The newest available iOS runtime and an iPhone it supports, or null. */
function simulatorChoice() {
  const listed = capture("xcrun", ["simctl", "list", "runtimes", "available", "--json"]);
  if (listed.status !== 0) return null;
  const runtimes = JSON.parse(listed.stdout).runtimes.filter(runtime => runtime.platform === "iOS" && runtime.isAvailable);
  runtimes.sort((a, b) => b.version.localeCompare(a.version, undefined, { numeric: true }));
  for (const runtime of runtimes) {
    const iphone = (runtime.supportedDeviceTypes ?? []).find(type => type.productFamily === "iPhone");
    if (iphone) return { runtime: runtime.identifier, deviceType: iphone.identifier };
  }
  return null;
}

/** Every object in each slice's library is built for that slice's platform, at the minimum iOS. */
function checkSlices(xcframework) {
  for (const slice of IOS_SLICES) {
    const library = join(xcframework, slice.name, XCFRAMEWORK_LIBRARY);
    const loads = capture("xcrun", ["otool", "-l", library]);
    if (loads.status !== 0) throw Error(`${slice.name}: no ${XCFRAMEWORK_LIBRARY} (${loads.stderr.trim()})`);
    const platforms = [...loads.stdout.matchAll(/cmd LC_BUILD_VERSION[\s\S]*?platform (\d+)[\s\S]*?minos ([0-9.]+)/g)];
    if (platforms.length === 0 || platforms.some(([, platform, minos]) => platform !== PLATFORMS[slice.name] || minos !== MINIMUM_IOS))
      throw Error(`${slice.name}: objects built for another platform or iOS version: ${platforms.map(([, p, m]) => `${p}/${m}`).join(" ")}`);
    const architectures = capture("xcrun", ["lipo", "-archs", library]).stdout.trim();
    if (architectures !== "arm64") throw Error(`${slice.name}: architectures ${architectures}, not arm64`);
  }
}

function infoPlist() {
  return `<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>${BUNDLE_ID}</string>
<key>CFBundleExecutable</key><string>${EXECUTABLE}</string>
<key>CFBundleName</key><string>${EXECUTABLE}</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleVersion</key><string>1</string>
<key>CFBundleShortVersionString</key><string>1.0</string>
<key>MinimumOSVersion</key><string>${MINIMUM_IOS}</string>
<key>UIDeviceFamily</key><array><integer>1</integer></array>
<key>UILaunchScreen</key><dict/>
<key>UIApplicationSceneManifest</key><dict><key>UIApplicationSupportsMultipleScenes</key><false/></dict>
</dict></plist>
`;
}

/** The test app, linked against the simulator slice only. */
function buildApp(xcframework, work) {
  const slice = IOS_SLICES.find(candidate => candidate.sdk === "iphonesimulator");
  const sysroot = capture("xcrun", ["--sdk", slice.sdk, "--show-sdk-path"]).stdout.trim();
  const app = join(work, `${EXECUTABLE}.app`);
  mkdirSync(app);
  writeFileSync(join(app, "Info.plist"), infoPlist());
  const [command, ...prefix] = presenterCompiler(slice.sdk);
  run("presenter iOS test compilation", command, [...prefix, "-std=c++20", "-fobjc-arc", "-Wall", "-Wextra", "-Werror", "-O1", "-g",
    "-target", slice.target, "-isysroot", sysroot, "-I", join(xcframework, slice.name, "Headers"),
    fileURLToPath(new URL("test/presenter-ios-test.mm", import.meta.url)), join(xcframework, slice.name, XCFRAMEWORK_LIBRARY),
    ...[...PORTABLE_FRAMEWORKS, ...UIKIT_FRAMEWORKS].flatMap(framework => ["-framework", framework]),
    "-o", join(app, EXECUTABLE)]);
  run("test app signature", "codesign", ["--force", "--sign", "-", "--timestamp=none", app]);
  return app;
}

/** Runs the app in a simulator made for it and returns its output. The simulator is shut down and deleted whatever happens. */
function runInSimulator(app, choice) {
  const name = `rdx-presenter-ios-test-${process.pid}`;
  const made = capture("xcrun", ["simctl", "create", name, choice.deviceType, choice.runtime]);
  if (made.status !== 0) throw Error(`simulator creation failed: ${made.stderr.trim()}`);
  const device = made.stdout.trim();
  try {
    run("simulator boot", "xcrun", ["simctl", "boot", device]);
    run("simulator boot wait", "xcrun", ["simctl", "bootstatus", device, "-b"]);
    run("test app install", "xcrun", ["simctl", "install", device, app]);
    // The app prints its checks and exits; launch with --console returns when it has.
    const launched = capture("xcrun", ["simctl", "launch", "--console", device, BUNDLE_ID], { timeout: LAUNCH_TIMEOUT_MS });
    return `${launched.stdout}${launched.stderr}`;
  } finally {
    capture("xcrun", ["simctl", "shutdown", device]);
    const deleted = capture("xcrun", ["simctl", "delete", device]);
    if (deleted.status !== 0) console.error(`could not delete the test simulator ${name}: ${deleted.stderr.trim()}`);
  }
}

const missing = IOS_SLICES.find(slice => capture("xcrun", ["--sdk", slice.sdk, "--show-sdk-path"]).status !== 0);
if (missing) notRun(`this Mac has no ${missing.sdk} SDK`);
const choice = simulatorChoice();
if (!choice) notRun("this Mac has no available iOS simulator runtime with an iPhone");
const work = mkdtempSync(join(tmpdir(), "rdx-presenter-ios-test-"));
try {
  const xcframework = buildPresenterXcframework(work);
  checkSlices(xcframework);
  const output = runInSimulator(buildApp(xcframework, work), choice);
  process.stdout.write(output);
  if (!/^presenter ios: ok$/m.test(output)) throw Error("presenter iOS test failed (no ok line from the app)");
} finally { rmSync(work, { recursive: true, force: true }); }
