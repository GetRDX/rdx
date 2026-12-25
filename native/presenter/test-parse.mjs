// Builds test/parse-mutation-test.mm with AddressSanitizer and UBSan and runs it: at least 100 000 truncated, mutated
// and random access units through each of the presenter's HEVC and H.264 parsers and the Direct media ingest, seeded
// from units VideoToolbox encodes on this Mac and from written ones. macOS with VideoToolbox.
// Usage: node native/presenter/test-parse.mjs [directory of captured access units, .h264 and .h265, one per file]
import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { PRESENTER_FLAGS, presenterCompiler } from "./build.mjs";

const FRAMEWORKS = ["Foundation", "CoreFoundation", "CoreMedia", "CoreVideo", "VideoToolbox"];

const work = mkdtempSync(join(tmpdir(), "rdx-presenter-parse-"));
try {
  const binary = join(work, "parse-mutation-test");
  const [command, ...prefix] = presenterCompiler("macosx");
  const compiled = spawnSync(command, [...prefix, ...PRESENTER_FLAGS, "-O1", "-g", "-fno-omit-frame-pointer",
    "-fsanitize=address,undefined", "-fno-sanitize-recover=all",
    fileURLToPath(new URL("test/parse-mutation-test.mm", import.meta.url)),
    ...FRAMEWORKS.flatMap(framework => ["-framework", framework]), "-o", binary], { stdio: "inherit" });
  if (compiled.status !== 0 || compiled.error) throw Error("presenter parse test compilation failed");
  const ran = spawnSync(binary, process.argv.slice(2, 3), { stdio: "inherit", timeout: 600_000,
    env: { ...process.env, ASAN_OPTIONS: "detect_leaks=0:abort_on_error=1" } });
  if (ran.status !== 0 || ran.error) throw Error("presenter parse test failed");
} finally { rmSync(work, { recursive: true, force: true }); }
