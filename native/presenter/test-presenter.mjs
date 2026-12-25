// Builds test/presenter-api-test.mm with the library's portable part, AddressSanitizer and UBSan, and runs it: the
// presenter driven through its C interface with a recording display, no window and no Node-API, and the scaling filters
// drawn offscreen on the GPU. macOS with a GPU and VideoToolbox; it needs no GUI session.
// Usage: node native/presenter/test-presenter.mjs [--filter auto|bilinear|sharp] [--measure]
//   --filter F  also checks, on the static_text_v1 pattern at 1236x800 -> 2472x1600 and 1728x1117 -> 3456x2234, that
//               filter F draws the text no further from the native-size render than bilinear does (luma PSNR).
//   --measure   prints what the filter (sharp unless --filter says another) costs against bilinear at those two sizes:
//               GPU draw time p50 and p90 and the verdict on SHARP_FILTER_BUDGET_MS. It never fails the run: the times
//               belong to the machine and to what else it runs, so the gate does not depend on them. This is GPU draw
//               time, not the spec's dm_decoded_to_present (a declared departure, docs/superpowers/specs/CONTRACTS.md).
//               Run it on the viewer Mac; over budget, or below bilinear on text, means `auto` must mean bilinear
//               (quality-controls design, section 7).
import { spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { PORTABLE_FRAMEWORKS, PORTABLE_SOURCES, PRESENTER_FLAGS, PRESENTER_SOURCE, presenterCompiler } from "./build.mjs";

const FILTERS = ["auto", "bilinear", "sharp"];
const TEST_FRAMEWORKS = [...PORTABLE_FRAMEWORKS, "CoreText"];
const CONSTS = fileURLToPath(new URL("../../crates/rdx-direct-media/src/consts.rs", import.meta.url));

function parseArguments(argv) {
  const parsed = { filter: null, measure: false };
  for (let i = 0; i < argv.length; i++) {
    if (argv[i] === "--measure" && !parsed.measure) parsed.measure = true;
    else if (argv[i] === "--filter" && parsed.filter === null && FILTERS.includes(argv[i + 1])) parsed.filter = argv[++i];
    else throw Error(`usage: node native/presenter/test-presenter.mjs [--filter ${FILTERS.join("|")}] [--measure]`);
  }
  return parsed;
}

/** A number constant of crates/rdx-direct-media/src/consts.rs, the one place the filter's two numbers are defined. */
function constant(name) {
  const found = readFileSync(CONSTS, "utf8").match(new RegExp(`pub const ${name}: f64 = ([0-9.]+);`));
  if (!found) throw Error(`${name} not found in ${CONSTS}`);
  return Number(found[1]);
}

/** video.h keeps its own copy of RCAS_SHARPNESS (the shader is a runtime string and cannot read Rust). */
function assertSharpnessMirrored() {
  const header = readFileSync(join(PRESENTER_SOURCE, "video.h"), "utf8");
  const found = header.match(/kRcasSharpness = ([0-9.]+)f;/);
  if (!found || Number(found[1]) !== constant("RCAS_SHARPNESS"))
    throw Error("video.h kRcasSharpness differs from RCAS_SHARPNESS in crates/rdx-direct-media/src/consts.rs");
}

const { filter, measure } = parseArguments(process.argv.slice(2));
assertSharpnessMirrored();
const work = mkdtempSync(join(tmpdir(), "rdx-presenter-test-"));
try {
  const binary = join(work, "presenter-api-test");
  const [command, ...prefix] = presenterCompiler("macosx");
  const compiled = spawnSync(command, [...prefix, ...PRESENTER_FLAGS, "-O1", "-g", "-fno-omit-frame-pointer",
    "-fsanitize=address,undefined", "-fno-sanitize-recover=all", "-DRDX_PRESENTER_DEVELOPMENT=1",
    "-DRDX_PRESENTER_AV1_DIAGNOSTICS=1",
    ...PORTABLE_SOURCES.map(source => join(PRESENTER_SOURCE, source)),
    fileURLToPath(new URL("test/presenter-api-test.mm", import.meta.url)),
    ...TEST_FRAMEWORKS.flatMap(framework => ["-framework", framework]), "-o", binary], { stdio: "inherit" });
  if (compiled.status !== 0 || compiled.error) throw Error("presenter library test compilation failed");
  const options = [...(filter ? ["--filter", filter] : []),
    ...(measure ? ["--measure", "--budget-ms", String(constant("SHARP_FILTER_BUDGET_MS"))] : [])];
  // System frameworks are not instrumented: a use-after-free inside them shows only if freed memory is cleared.
  const ran = spawnSync(binary, options, { stdio: "inherit", timeout: 600_000,
    env: { ...process.env, ASAN_OPTIONS: "detect_leaks=0:abort_on_error=1:max_free_fill_size=4096:free_fill_byte=0" } });
  if (ran.status !== 0 || ran.error) throw Error("presenter library test failed");
} finally { rmSync(work, { recursive: true, force: true }); }
