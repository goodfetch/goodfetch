// Runs `size-limit --json` from the repository root and enforces both every
// entry's absolute ceiling and the ADR 0071 Brotli delta (+5 kB for JS/CSS
// bundles, relative 5% floored at +5 kB for large website search indexes)
// against an optional `--baseline <path>` JSON report. Exits non-zero on any breach.
import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";
import {
  evaluateSizeLimitReport,
  parseSizeLimitReport,
  resolveSizeLimitLaunch,
} from "../src/bundle-budgets.ts";

const repoRoot = resolve(fileURLToPath(new URL("../..", import.meta.url)));
const args = process.argv.slice(2);
let baselinePath: string | undefined;
for (let i = 0; i < args.length; i += 1) {
  const next = args[i + 1];
  if (args[i] === "--baseline" && next !== undefined) {
    baselinePath = resolve(next);
    i += 1;
  }
}

const sizeLimit = resolveSizeLimitLaunch({ repoRoot });
const result = spawnSync(sizeLimit.command, [...sizeLimit.args, "--json"], {
  cwd: repoRoot,
  encoding: "utf8",
  stdio: ["ignore", "pipe", "inherit"],
  shell: false,
});
if (result.error !== undefined) {
  throw result.error;
}

const headEntries = parseSizeLimitReport(result.stdout);
const baseEntries =
  baselinePath !== undefined ? parseSizeLimitReport(readFileSync(baselinePath, "utf8")) : undefined;

const evaluation = evaluateSizeLimitReport(headEntries, baseEntries);
if (!evaluation.passed || result.status !== 0) {
  for (const failure of evaluation.failures) {
    if (failure.kind === "ceiling") {
      process.stderr.write(
        `size-limit ceiling breached: ${failure.name} (${failure.size} B > ${failure.limit} B)\n`,
      );
    } else {
      process.stderr.write(
        `size-limit delta breached: ${failure.name} (+${failure.size - (failure.baseSize ?? 0)} B > +${failure.limit} B)\n`,
      );
    }
  }
  process.exit(1);
}

process.stdout.write(result.stdout);
