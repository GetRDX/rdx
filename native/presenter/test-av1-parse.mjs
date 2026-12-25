// Builds test/av1-parse-test.cc with AddressSanitizer and UBSan and runs it: the AV1 OBU and sequence header parser,
// the decoder configuration record, the key frame rule, the Direct media ingest's AV1 rules, and at least 100 000
// random, truncated and mutated temporal units. macOS or Linux with clang (or CXX=g++).
// Usage: node native/presenter/test-av1-parse.mjs [directory of real temporal units, one per .av1 file]
import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const work = mkdtempSync(join(tmpdir(), "rdx-av1-parse-"));
try {
  const binary = join(work, "av1-parse-test");
  const [command, ...prefix] = process.env.CXX ? [process.env.CXX] : process.platform === "darwin" ? ["xcrun", "--sdk", "macosx", "clang++"] : ["clang++"];
  const compiled = spawnSync(command, [...prefix, "-std=c++20", "-O1", "-g", "-fno-omit-frame-pointer",
    "-fsanitize=address,undefined", "-fno-sanitize-recover=all", "-Wall", "-Wextra", "-Werror",
    "-I", fileURLToPath(new URL("src", import.meta.url)),
    fileURLToPath(new URL("test/av1-parse-test.cc", import.meta.url)), "-o", binary], { stdio: "inherit" });
  if (compiled.status !== 0 || compiled.error) throw Error("AV1 parser test compilation failed");
  const ran = spawnSync(binary, process.argv.slice(2, 3), { stdio: "inherit", env: { ...process.env, ASAN_OPTIONS: "detect_leaks=0:abort_on_error=1" } });
  if (ran.status !== 0 || ran.error) throw Error("AV1 parser test failed");
} finally { rmSync(work, { recursive: true, force: true }); }
