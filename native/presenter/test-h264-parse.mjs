// Builds test/h264-parse-test.cc with AddressSanitizer and UBSan and runs it: the H.264 parser, the decoder state, the
// Direct media ingest and decode backlog, presentation, glass and stall rules, and at least 100 000 random, truncated
// and mutated access units. macOS or Linux with clang.
// Usage: node native/presenter/test-h264-parse.mjs [directory of real .h264 access units]
import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const work = mkdtempSync(join(tmpdir(), "rdx-h264-parse-"));
try {
  const binary = join(work, "h264-parse-test");
  const [command, ...prefix] = process.env.CXX ? [process.env.CXX] : process.platform === "darwin" ? ["xcrun", "--sdk", "macosx", "clang++"] : ["clang++"];
  const compiled = spawnSync(command, [...prefix, "-std=c++20", "-O1", "-g", "-fno-omit-frame-pointer",
    "-fsanitize=address,undefined", "-fno-sanitize-recover=all", "-Wall", "-Wextra", "-Werror",
    "-I", fileURLToPath(new URL("src", import.meta.url)),
    fileURLToPath(new URL("test/h264-parse-test.cc", import.meta.url)), "-o", binary], { stdio: "inherit" });
  if (compiled.status !== 0 || compiled.error) throw Error("h264 parser test compilation failed");
  const ran = spawnSync(binary, process.argv.slice(2, 3), { stdio: "inherit", env: { ...process.env, ASAN_OPTIONS: "detect_leaks=0:abort_on_error=1" } });
  if (ran.status !== 0 || ran.error) throw Error("h264 parser test failed");
} finally { rmSync(work, { recursive: true, force: true }); }
