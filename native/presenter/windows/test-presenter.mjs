// Builds test/presenter-api-test.cc with the library's portable part and its C interface, with AddressSanitizer and
// the development fault, and runs it over a frame directory that test/encode-frames.cc writes: the
// presenter driven through its C interface with a recording display, no window and no endpoint. Windows x64 with a
// GPU and Media Foundation; it needs no desktop, so it also runs in a service session.
// Usage: node native/presenter/windows/test-presenter.mjs
//        node native/presenter/windows/test-presenter.mjs window-test   builds test/window-display-test.cc, the check
//                                                                       of the display part on a real window, into
//                                                                       target/window-display-test and runs nothing
import { spawnSync } from "node:child_process";
import { mkdirSync, rmSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { DISPLAY_SOURCES, INTERFACE_SOURCES, PORTABLE_SOURCES, WINDOWS_PRESENTER_FLAGS, WINDOWS_PRESENTER_INCLUDES,
  WINDOWS_PRESENTER_LIBRARIES, WINDOWS_PRESENTER_SOURCE, msvcEnvironment } from "./build.mjs";

if (process.platform !== "win32") {
  console.log("NOT RUN: the Windows presenter library's test needs Windows");
  process.exit(77);
}
const ROOT = fileURLToPath(new URL("../../..", import.meta.url));
const ENCODER = fileURLToPath(new URL("test/encode-frames.cc", import.meta.url));
// In the checkout's own target directory, so that nothing is written outside the working tree.
const work = join(ROOT, "target", "windows-presenter-test");
const WIDTH = 640, HEIGHT = 360;
const LIBRARIES = WINDOWS_PRESENTER_LIBRARIES.map(library => `${library}.lib`);

function run(what, command, args, options = {}) {
  const result = spawnSync(command, args, { stdio: "inherit", windowsHide: true, env: msvcEnvironment(), ...options });
  if (result.status !== 0 || result.error) throw Error(`${what} failed`);
}

/** encode-frames.exe in `directory`, and a frame directory it wrote there. */
function encodeFrames(directory) {
  const encoder = join(directory, "encode-frames.exe");
  run("encode-frames compilation", "cl.exe", [...WINDOWS_PRESENTER_FLAGS, "/O2", "/MD", `/Fo${directory}\\`, `/Fe${encoder}`, ENCODER,
    "/link", ...LIBRARIES]);
  const frames = join(directory, "frames");
  run("encode-frames", encoder, ["--out", frames, "--frames", "30", "--width", String(WIDTH), "--height", String(HEIGHT),
    "--kbps", "4000"]);
  return frames;
}

if (process.argv[2] === "window-test") {
  // Only built: it needs a desktop, so whoever is signed in runs it (test/window-display-test.cc says how).
  const directory = join(ROOT, "target", "window-display-test");
  rmSync(directory, { recursive: true, force: true });
  mkdirSync(directory, { recursive: true });
  const frames = encodeFrames(directory);
  const binary = join(directory, "window-display-test.exe");
  run("window display test compilation", "cl.exe", [...WINDOWS_PRESENTER_FLAGS, "/O2", "/MD",
    ...WINDOWS_PRESENTER_INCLUDES.flatMap(include => ["/I", include]), `/Fo${directory}\\`, `/Fe${binary}`,
    ...[...PORTABLE_SOURCES, ...INTERFACE_SOURCES, ...DISPLAY_SOURCES].map(source => join(WINDOWS_PRESENTER_SOURCE, source)),
    fileURLToPath(new URL("test/window-display-test.cc", import.meta.url)), "/link", ...LIBRARIES, "dwmapi.lib", "gdi32.lib"]);
  console.log(`built: "${binary}" "${frames}" <result.json>`);
  process.exit(0);
}

rmSync(work, { recursive: true, force: true });
mkdirSync(work, { recursive: true });
try {
  const frames = encodeFrames(work);
  const binary = join(work, "presenter-api-test.exe");
  run("presenter library test compilation", "cl.exe", [...WINDOWS_PRESENTER_FLAGS, "/Zi", "/Od", "/MD", "/fsanitize=address",
    "/DRDX_PRESENTER_DEVELOPMENT=1", ...WINDOWS_PRESENTER_INCLUDES.flatMap(include => ["/I", include]),
    `/Fo${work}\\`, `/Fd${work}\\`, `/Fe${binary}`,
    ...[...PORTABLE_SOURCES, ...INTERFACE_SOURCES].map(source => join(WINDOWS_PRESENTER_SOURCE, source)),
    fileURLToPath(new URL("test/presenter-api-test.cc", import.meta.url)), "/link", ...LIBRARIES]);
  run("presenter library test", binary, [frames, String(WIDTH), String(HEIGHT)], { timeout: 300_000 });
} finally { rmSync(work, { recursive: true, force: true }); }
