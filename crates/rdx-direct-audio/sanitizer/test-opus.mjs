// Builds the libopus that `opusic-sys` bundles (the version crates/rdx-direct-audio/Cargo.toml pins) with
// AddressSanitizer and UBSan, and opus-mutation-test.c against it, and runs it: at least 100 000 real, mutated and
// random frames through the decoder the RDX app uses for a host's AUDIO bodies. The build has the hardening Direct
// audio's build has (OPUS_HARDENING on, DRED and OSCE off) and libopus's own assertions on, which a malformed frame
// must never trip either. macOS or Linux with clang and CMake. The sources come from Cargo's registry, so a checkout
// whose crates were never fetched has none: the run is then skipped (exit 77) and says so, except where CI is set, where
// it fails.
// Usage: node crates/rdx-direct-audio/sanitizer/test-opus.mjs
import { spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, readdirSync, readFileSync, rmSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const HERE = fileURLToPath(new URL(".", import.meta.url));
const NOT_RUN_EXIT = 77;
const SANITIZE = ["-fsanitize=address,undefined", "-fno-sanitize-recover=all", "-fno-omit-frame-pointer", "-g", "-O1"];

function notRun(reason) {
  if (process.env.CI) {
    console.error(`FAIL: ${reason}, and CI is set, so this is not skipped`);
    process.exit(1);
  }
  console.log(`SKIP: ${reason}`);
  process.exit(NOT_RUN_EXIT);
}

/** The libopus sources of the pinned opusic-sys, from any registry of Cargo's home. */
function opusSources() {
  const manifest = readFileSync(join(HERE, "..", "Cargo.toml"), "utf8");
  const pinned = manifest.match(/^opusic-sys = "=([0-9.]+)"$/m);
  if (!pinned) throw Error("crates/rdx-direct-audio/Cargo.toml pins no opusic-sys version");
  const registries = join(process.env.CARGO_HOME ?? join(homedir(), ".cargo"), "registry", "src");
  const found = existsSync(registries) ? readdirSync(registries)
    .map(registry => join(registries, registry, `opusic-sys-${pinned[1]}`, "opus"))
    .find(directory => existsSync(join(directory, "CMakeLists.txt"))) : undefined;
  if (!found) notRun(`the sources of opusic-sys ${pinned[1]} are not in Cargo's registry (cargo fetch)`);
  return found;
}

function run(what, command, args, options = {}) {
  const result = spawnSync(command, args, { stdio: "inherit", ...options });
  if (result.error || result.status !== 0) throw Error(`${what} failed`);
}

const sources = opusSources();
if (spawnSync("cmake", ["--version"], { stdio: "ignore" }).status !== 0) notRun("cmake is not installed");
const [cc, ...prefix] = process.env.CC ? [process.env.CC] : process.platform === "darwin" ? ["xcrun", "--sdk", "macosx", "clang"] : ["clang"];
const work = mkdtempSync(join(tmpdir(), "rdx-opus-sanitizer-"));
try {
  const build = join(work, "opus");
  const compiler = process.platform === "darwin"
    ? spawnSync("xcrun", ["--sdk", "macosx", "--find", "clang"], { encoding: "utf8" }).stdout.trim() : cc;
  run("libopus configuration", "cmake", ["-S", sources, "-B", build, "-DCMAKE_BUILD_TYPE=Debug",
    `-DCMAKE_C_COMPILER=${process.env.CC ?? compiler}`, `-DCMAKE_C_FLAGS=${SANITIZE.join(" ")}`,
    "-DOPUS_HARDENING=ON", "-DOPUS_ASSERTIONS=ON", "-DOPUS_DRED=OFF", "-DOPUS_OSCE=OFF", "-DOPUS_BUILD_TESTING=OFF",
    "-DOPUS_BUILD_PROGRAMS=OFF", "-DOPUS_INSTALL_PKG_CONFIG_MODULE=OFF", "-DOPUS_INSTALL_CMAKE_CONFIG_MODULE=OFF",
    // As opusic-sys builds it for an arm64 target, whose features include NEON: its NEON code, chosen at build time.
    ...(process.arch === "arm64" ? ["-DOPUS_ARM_PRESUME_NEON=ON", "-DOPUS_ARM_MAY_HAVE_NEON=ON"] : [])],
  { stdio: ["ignore", "ignore", "inherit"] });
  run("libopus build", "cmake", ["--build", build, "--parallel", "4"], { stdio: ["ignore", "ignore", "inherit"] });
  const binary = join(work, "opus-mutation-test");
  run("opus mutation test compilation", cc, [...prefix, "-std=c11", ...SANITIZE, "-Wall", "-Wextra", "-Werror",
    "-I", join(sources, "include"), join(HERE, "opus-mutation-test.c"), join(build, "libopus.a"), "-lm", "-o", binary]);
  run("opus mutation test", binary, [], { timeout: 600_000,
    env: { ...process.env, ASAN_OPTIONS: "detect_leaks=0:abort_on_error=1" } });
} finally { rmSync(work, { recursive: true, force: true }); }
