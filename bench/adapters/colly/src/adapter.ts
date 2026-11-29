// Colly (Go, async mode) competitor adapter launcher (spec #152, #181).
// Delegates directly to the Go binary built by `just bench-build-colly`.
// Fails explicitly when the binary is absent (no silent HTTP fallback).
import { spawn } from "node:child_process";
import { existsSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { serveCompetitorAdapter } from "../../../src/adapter-runtime.ts";

const here = dirname(fileURLToPath(import.meta.url));
const repoRoot = resolve(here, "../../../..");
const collyBinary =
  process.env["GOODFETCH_BENCH_COLLY_BIN"] ?? resolve(repoRoot, "target/bench-colly");

if (existsSync(collyBinary)) {
  const child = spawn(collyBinary, [], { stdio: "inherit" });
  child.on("error", (error) => {
    process.stderr.write(`failed to start colly binary ${collyBinary}: ${error.message}\n`);
    process.exit(1);
  });
  child.on("exit", (code) => {
    process.exit(code ?? 1);
  });
} else {
  const message = `colly binary not found at ${collyBinary}; build it with 'just bench-build-colly'`;
  serveCompetitorAdapter({
    capabilities: ["crawl"],
    maxConcurrency: 8,
    prepare() {
      throw new Error(message);
    },
    run() {
      return Promise.reject(new Error(message));
    },
  });
}
