// Builds the Windows presenter library (../include/rdx_presenter_windows.h) with MSVC: its portable part and its
// display part for a window.
//   node native/presenter/windows/build.mjs lib <out.lib> [--static-crt]
//                                                          the x64 static library, both parts; with the static C runtime
//                                                          (/MT) for a program linked with crt-static
//   node native/presenter/windows/build.mjs libraries       the system libraries a program that links it needs, one a line
// RDX_PRESENTER_DEVELOPMENT=1 in the environment builds in the decode_error fault, which only development viewers may
// contain. The lists below are the only ones: whoever builds or links the library (the native viewer's build, the
// tests) takes its sources, flags and libraries from here.
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync } from "node:fs";
import { basename, dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const HERE = fileURLToPath(new URL(".", import.meta.url));
export const WINDOWS_PRESENTER_SOURCE = join(HERE, "src");
/** No window: the decoder, the conversion and what stands between the frame sink and the display interface. */
export const PORTABLE_SOURCES = ["presenter-core.cc", "windows-dm-decoder.cc", "video-processor.cc"];
/** The C interface over the portable part: the presenter as a frame sink of the viewer core. */
export const INTERFACE_SOURCES = ["presenter-api.cc"];
/** The display interface for a window, and the device on the adapter that drives it. */
export const DISPLAY_SOURCES = ["graphics-device.cc", "window-display.cc"];
/** The headers of the library, the parser and decoder bookkeeping it shares with the Apple one, and the frame sink. */
export const WINDOWS_PRESENTER_INCLUDES = [join(HERE, "..", "include"), WINDOWS_PRESENTER_SOURCE, join(HERE, "..", "src"),
  join(HERE, "..", "..", "..", "crates", "rdx-viewer-core", "include")];
export const WINDOWS_PRESENTER_LIBRARIES = ["d3d11", "dxgi", "dcomp", "mfplat", "mfuuid", "mf", "wmcodecdspuuid", "user32", "ole32",
  "oleaut32"];
/** What every build of the library's sources is compiled with, before its optimisation and runtime flags. */
export const WINDOWS_PRESENTER_FLAGS = ["/nologo", "/std:c++20", "/EHsc", "/W4", "/WX", "/permissive-", "/Zc:__cplusplus",
  "/DWIN32_LEAN_AND_MEAN", "/DNOMINMAX", "/DUNICODE", "/D_UNICODE", "/D_WIN32_WINNT=0x0A00"];

let msvc;
/** The x64 MSVC environment from the newest Visual Studio with the C++ tools, as vcvars64.bat sets it. */
export function msvcEnvironment() {
  if (msvc) return msvc;
  if (process.env.VCToolsInstallDir && process.env.Platform?.toLowerCase() === "x64") return (msvc = process.env);
  const programFiles = process.env["ProgramFiles(x86)"] ?? "C:\\Program Files (x86)";
  const vswhere = join(programFiles, "Microsoft Visual Studio", "Installer", "vswhere.exe");
  const found = spawnSync(vswhere, ["-latest", "-products", "*", "-requires", "Microsoft.VisualStudio.Component.VC.Tools.x86.x64",
    "-property", "installationPath"], { encoding: "utf8", windowsHide: true });
  if (found.status !== 0 || found.error) throw Error("vswhere failed");
  const installation = found.stdout.trim().split(/\r?\n/)[0];
  if (!installation) throw Error("No Visual Studio installation with the x64 C++ tools");
  const vcvars = join(installation, "VC", "Auxiliary", "Build", "vcvars64.bat");
  const output = spawnSync("cmd.exe", ["/d", "/s", "/c", `"call "${vcvars}" >nul && set"`],
    { encoding: "utf8", windowsHide: true, windowsVerbatimArguments: true });
  if (output.status !== 0 || output.error) throw Error("vcvars64.bat failed");
  const env = {};
  for (const line of output.stdout.split(/\r?\n/)) {
    const split = line.indexOf("=");
    if (split > 0) env[line.slice(0, split)] = line.slice(split + 1);
  }
  if (!env.VCToolsInstallDir) throw Error("vcvars64.bat did not set up MSVC");
  return (msvc = env);
}

function run(what, command, args) {
  const result = spawnSync(command, args, { stdio: "inherit", windowsHide: true, env: msvcEnvironment() });
  if (result.status !== 0 || result.error) throw Error(`${what} failed`);
}

/**
 * The x64 static library, both parts, at `output`. `development` builds in the decode_error fault. `staticCrt` compiles
 * against the static C runtime (/MT), which a program linked with crt-static needs and a program linked without it must
 * not have: the two runtimes in one executable are two heaps. The objects are written beside `output`, not into the
 * system's temporary directory, and removed.
 */
export function buildPresenterLibrary(output, { development = false, staticCrt = false } = {}) {
  if (process.platform !== "win32") throw Error("the Windows presenter library builds on Windows only");
  mkdirSync(dirname(output), { recursive: true });
  const work = mkdtempSync(join(dirname(output), "presenter-objects-"));
  try {
    const sources = [...PORTABLE_SOURCES, ...INTERFACE_SOURCES, ...DISPLAY_SOURCES];
    run("presenter library compilation", "cl.exe", [...WINDOWS_PRESENTER_FLAGS, "/c", "/O2", staticCrt ? "/MT" : "/MD",
      ...(development ? ["/DRDX_PRESENTER_DEVELOPMENT=1"] : []), ...WINDOWS_PRESENTER_INCLUDES.flatMap(include => ["/I", include]),
      `/Fo${work}\\`, ...sources.map(source => join(WINDOWS_PRESENTER_SOURCE, source))]);
    run("presenter library archive", "lib.exe", ["/nologo", `/OUT:${output}`,
      ...sources.map(source => join(work, `${basename(source, ".cc")}.obj`))]);
  } finally { rmSync(work, { recursive: true, force: true }); }
  return output;
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const [mode, output, ...flags] = process.argv.slice(2);
  const staticCrt = flags[0] === "--static-crt";
  const rest = flags.slice(staticCrt ? 1 : 0);
  const isLibrary = mode === "lib" && output && rest.length === 0;
  if (isLibrary) {
    buildPresenterLibrary(resolve(output), { development: process.env.RDX_PRESENTER_DEVELOPMENT === "1", staticCrt });
  } else if (mode === "libraries") {
    console.log(WINDOWS_PRESENTER_LIBRARIES.join("\n"));
  } else {
    console.error("usage: node native/presenter/windows/build.mjs lib <out.lib> [--static-crt] | libraries");
    process.exit(2);
  }
}
