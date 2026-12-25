// Builds the presenter library (include/rdx_presenter.h): its portable part for any Apple target, its AppKit part for
// macOS and its UIKit part for iOS.
//   node native/presenter/build.mjs ios-check          compiles the portable and UIKit parts for the iOS SDK and for its
//                                                      simulator (compile only, no output); exit 77 when this Mac has
//                                                      either SDK missing, so the check counts as not run
//   node native/presenter/build.mjs macos <out.a>       the macOS arm64 static library, both parts
//   node native/presenter/build.mjs xcframework [<dir>] the iOS library, portable and UIKit parts, as
//                                                      <dir>/RDXPresenter.xcframework (default: target/presenter-ios at
//                                                      the repository's root) with the slices ios-arm64 and
//                                                      ios-arm64-simulator, its headers and a module map
//   node native/presenter/build.mjs frameworks [ios]    the frameworks a program that links the macOS library (or the iOS
//                                                      one) needs, one a line
// RDX_PRESENTER_DEVELOPMENT=1 builds the decode_error fault into `macos` and `xcframework`, which only development builds
// may contain.
// The lists below are the only ones: whoever builds or links the library (the native viewer's build
// script, the sanitizer test, the iOS app through the xcframework) takes its sources, flags and frameworks from
// here.
import { spawnSync } from "node:child_process";
import { copyFileSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { basename, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const HERE = fileURLToPath(new URL(".", import.meta.url));
export const PRESENTER_INCLUDE = join(HERE, "include");
export const PRESENTER_SOURCE = join(HERE, "src");
// The viewer core's frame interface, which presenter-sink.mm stands the presenter behind. A header only: the library
// calls nothing of the core.
const FRAME_SINK_INCLUDE = join(HERE, "..", "..", "crates", "rdx-viewer-core", "include");
const REPOSITORY = join(HERE, "..", "..");
/** No AppKit and no UIKit: every Apple target. */
export const PORTABLE_SOURCES = ["video.mm", "direct-presenter.mm", "presenter-sink.mm"];
/** The display interface for a macOS window. */
export const APPKIT_SOURCES = ["appkit-display.mm"];
export const PORTABLE_FRAMEWORKS = ["Foundation", "QuartzCore", "Metal", "CoreVideo", "CoreMedia", "VideoToolbox", "CoreGraphics",
  "CoreFoundation"];
export const APPKIT_FRAMEWORKS = ["AppKit", "IOSurface"];
/** The display interface for a UIKit view. */
export const UIKIT_SOURCES = ["uikit-display.mm"];
export const UIKIT_FRAMEWORKS = ["UIKit"];
const NOT_RUN_EXIT = 77;
/** The oldest iOS the iOS library is built for and the portable part is checked against. */
export const MINIMUM_IOS = "16.0";
/** The iOS library's slices: a device and the simulator, both arm64. */
export const IOS_SLICES = [
  { name: "ios-arm64", sdk: "iphoneos", target: `arm64-apple-ios${MINIMUM_IOS}` },
  { name: "ios-arm64-simulator", sdk: "iphonesimulator", target: `arm64-apple-ios${MINIMUM_IOS}-simulator` },
];
export const XCFRAMEWORK_NAME = "RDXPresenter.xcframework";
/** The library in each slice of the xcframework. */
export const XCFRAMEWORK_LIBRARY = "librdx_presenter.a";
const DEFAULT_XCFRAMEWORK_DIRECTORY = join(REPOSITORY, "target", "presenter-ios");
/** What an iOS program includes: the presenter's, the UIKit part's and the frame sink's with the core's frame interface it
 * includes, which also declares the core's attach and detach. */
const IOS_HEADERS = [join(PRESENTER_INCLUDE, "rdx_presenter.h"), join(PRESENTER_INCLUDE, "rdx_presenter_sink.h"),
  join(PRESENTER_INCLUDE, "rdx_presenter_uikit.h"), join(FRAME_SINK_INCLUDE, "rdx_frame_sink.h")];
/** What every build of the library's sources is compiled with, the sanitizer test's included. */
export const PRESENTER_FLAGS = ["-std=c++20", "-fobjc-arc", "-Wall", "-Wextra", "-Werror", "-I", PRESENTER_INCLUDE, "-I", PRESENTER_SOURCE, "-I", FRAME_SINK_INCLUDE];

function run(what, command, args) {
  const result = spawnSync(command, args, { stdio: "inherit" });
  if (result.status !== 0 || result.error) throw Error(`${what} failed`);
}

/** xcrun resolves the compiler and the SDK from one developer directory. */
export function presenterCompiler(sdk) { return process.env.CXX ? [process.env.CXX] : ["xcrun", "--sdk", sdk, "clang++"]; }

/** Compiles each of `sources` (names in src/) into `work` and returns the object files. */
function compileObjects({ sdk, flags, sources, work }) {
  const [command, ...prefix] = presenterCompiler(sdk);
  return sources.map(source => {
    const object = join(work, `${basename(source, ".mm")}.o`);
    run(`${source} compilation`, command, [...prefix, ...PRESENTER_FLAGS, ...flags, "-c", join(PRESENTER_SOURCE, source), "-o", object]);
    return object;
  });
}

/**
 * The macOS arm64 static library, both parts, at `output`. `development` builds in the decode_error fault
 * (RDX_PRESENTER_DEVELOPMENT), which only development viewers may contain.
 */
export function buildPresenterLibrary(output, { minimumMacos, development = false }) {
  const work = mkdtempSync(join(tmpdir(), "rdx-presenter-"));
  try {
    const objects = compileObjects({ sdk: "macosx", sources: [...PORTABLE_SOURCES, ...APPKIT_SOURCES], work,
      flags: ["-O2", "-arch", "arm64", `-mmacosx-version-min=${minimumMacos}`, ...(development ? ["-DRDX_PRESENTER_DEVELOPMENT=1"] : [])] });
    run("presenter library archive", "xcrun", ["libtool", "-static", "-o", output, ...objects]);
  } finally { rmSync(work, { recursive: true, force: true }); }
  return output;
}

/** The SDK's path, or null when this Mac has none of that name. */
function sdkPath(sdk) {
  const found = spawnSync("xcrun", ["--sdk", sdk, "--show-sdk-path"], { encoding: "utf8" });
  return found.status === 0 && !found.error && found.stdout.trim() ? found.stdout.trim() : null;
}

/** The flags of one iOS slice. The target and the SDK are named outright: an SDKROOT in the environment (the build Mac's
 * points at macOS) must not turn this into a macOS build. */
function sliceFlags(slice, sysroot, development) {
  return ["-O2", "-target", slice.target, "-isysroot", sysroot, ...(development ? ["-DRDX_PRESENTER_DEVELOPMENT=1"] : [])];
}

/** Compiles the portable and UIKit parts for each iOS slice, with and without the development fault. The missing SDK's name
 * when this Mac lacks one, else null. */
export function checkPortableForIos() {
  const sysroots = IOS_SLICES.map(slice => sdkPath(slice.sdk));
  const missing = IOS_SLICES.find((slice, index) => !sysroots[index]);
  if (missing) return missing.sdk;
  const work = mkdtempSync(join(tmpdir(), "rdx-presenter-ios-"));
  try {
    IOS_SLICES.forEach((slice, index) => {
      for (const development of [false, true])
        compileObjects({ sdk: slice.sdk, sources: [...PORTABLE_SOURCES, ...UIKIT_SOURCES], work, flags: sliceFlags(slice, sysroots[index], development) });
    });
  } finally { rmSync(work, { recursive: true, force: true }); }
  return null;
}

/** The module map of the xcframework's headers, so that Swift imports the library as `RDXPresenter` and links what it
 * needs. */
function moduleMap() {
  return [
    "module RDXPresenter {",
    ...IOS_HEADERS.map(header => `  header "${basename(header)}"`),
    "  export *",
    "  link \"c++\"",
    ...[...PORTABLE_FRAMEWORKS, ...UIKIT_FRAMEWORKS].map(framework => `  link framework "${framework}"`),
    "}",
    "",
  ].join("\n");
}

/**
 * The iOS library, portable and UIKit parts, as `directory`/RDXPresenter.xcframework, replacing one that is there: a
 * static library and the headers with their module map for each of IOS_SLICES. `development` builds in the decode_error
 * fault (RDX_PRESENTER_DEVELOPMENT). Returns the xcframework's path.
 */
export function buildPresenterXcframework(directory, { development = false } = {}) {
  const output = join(directory, XCFRAMEWORK_NAME);
  const work = mkdtempSync(join(tmpdir(), "rdx-presenter-xcframework-"));
  try {
    const headers = join(work, "Headers");
    mkdirSync(headers);
    for (const header of IOS_HEADERS) copyFileSync(header, join(headers, basename(header)));
    writeFileSync(join(headers, "module.modulemap"), moduleMap());
    const libraries = IOS_SLICES.map(slice => {
      const sysroot = sdkPath(slice.sdk);
      if (!sysroot) throw Error(`this Mac has no ${slice.sdk} SDK (xcrun --sdk ${slice.sdk}), which the ${slice.name} slice needs`);
      const sliceWork = join(work, slice.name);
      mkdirSync(sliceWork);
      const objects = compileObjects({ sdk: slice.sdk, sources: [...PORTABLE_SOURCES, ...UIKIT_SOURCES], work: sliceWork,
        flags: sliceFlags(slice, sysroot, development) });
      const library = join(sliceWork, XCFRAMEWORK_LIBRARY);
      run(`${slice.name} archive`, "xcrun", ["libtool", "-static", "-o", library, ...objects]);
      return library;
    });
    mkdirSync(directory, { recursive: true });
    rmSync(output, { recursive: true, force: true });
    run("xcframework", "xcrun", ["xcodebuild", "-create-xcframework",
      ...libraries.flatMap(library => ["-library", library, "-headers", headers]), "-output", output]);
  } finally { rmSync(work, { recursive: true, force: true }); }
  return output;
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const [mode, argument] = process.argv.slice(2);
  const development = process.env.RDX_PRESENTER_DEVELOPMENT === "1";
  if (mode === "ios-check") {
    const missing = checkPortableForIos();
    if (missing) {
      console.log(`NOT RUN: this Mac has no ${missing} SDK (xcrun --sdk ${missing}); the presenter's portable and UIKit parts were not compiled for iOS`);
      process.exit(NOT_RUN_EXIT);
    }
    console.log(`presenter portable and UIKit parts: compile for the iOS SDK and its simulator (arm64, iOS ${MINIMUM_IOS})`);
  } else if (mode === "macos" && argument) {
    buildPresenterLibrary(resolve(argument), { minimumMacos: "13.0", development });
  } else if (mode === "xcframework") {
    console.log(buildPresenterXcframework(resolve(argument ?? DEFAULT_XCFRAMEWORK_DIRECTORY), { development }));
  } else if (mode === "frameworks" && (argument === undefined || argument === "ios")) {
    console.log([...PORTABLE_FRAMEWORKS, ...(argument === "ios" ? UIKIT_FRAMEWORKS : APPKIT_FRAMEWORKS)].join("\n"));
  } else {
    console.error("usage: node native/presenter/build.mjs ios-check | macos <out.a> | xcframework [<dir>] | frameworks [ios]");
    process.exit(2);
  }
}
