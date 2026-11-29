// Runs extracted TypeScript docs code samples from `target/docs-samples/`
// against a local Proving ground origin (ADR 0068, ADR 0097).
import { execFile } from "node:child_process";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { basename, dirname, join } from "node:path";
import { promisify } from "node:util";

const execFileAsync = promisify(execFile);

export const DOCS_ORIGIN_PLACEHOLDER = "__GOODFETCH_DOCS_ORIGIN__";
export const DOCS_ONLINE_ORIGIN = "https://proving-ground.goodfetch.dev";

export type DocsSampleCheck = "run" | "static" | "listed";
export type DocsSampleProduct = "collie" | "foxhound";

export interface DocsSampleEntry {
  readonly page: string;
  readonly rendering: string;
  readonly line: number;
  readonly language: string;
  readonly markers: readonly string[];
  readonly runner: string;
  readonly product: DocsSampleProduct;
  readonly check: DocsSampleCheck;
  readonly file: string | null;
  readonly origin: readonly number[];
}

export interface DocsSamplesManifest {
  readonly samples: readonly DocsSampleEntry[];
}

export interface SelectDocsSamplesOptions {
  readonly runner: string;
  readonly product: DocsSampleProduct;
  readonly check?: DocsSampleCheck | undefined;
}

export interface RunTypeScriptSampleOptions {
  readonly origin: string;
  readonly workDir: string;
  readonly repoRoot: string;
  readonly env?: Readonly<Record<string, string | undefined>> | undefined;
  readonly timeoutMs?: number | undefined;
}

export interface SampleRunResult {
  readonly stdout: string;
  readonly stderr: string;
}

export interface RunnerCountReport {
  readonly runner: string;
  readonly product: DocsSampleProduct;
  readonly count: number;
  readonly check?: DocsSampleCheck | undefined;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** Reads and validates `target/docs-samples/manifest.json`. */
export function readDocsManifest(manifestPath: string): DocsSamplesManifest {
  const parsed: unknown = JSON.parse(readFileSync(manifestPath, "utf8"));
  if (!isRecord(parsed) || !Array.isArray(parsed["samples"])) {
    throw new Error(`${manifestPath}: expected an object with a \`samples\` array`);
  }
  const samples: DocsSampleEntry[] = [];
  for (const item of parsed["samples"]) {
    if (!isRecord(item)) {
      throw new Error(`${manifestPath}: sample entry is not an object`);
    }
    const product = item["product"];
    const check = item["check"];
    if (product !== "collie" && product !== "foxhound") {
      throw new Error(`${manifestPath}: invalid product ${String(product)}`);
    }
    if (check !== "run" && check !== "static" && check !== "listed") {
      throw new Error(`${manifestPath}: invalid check ${String(check)}`);
    }
    samples.push({
      page: String(item["page"]),
      rendering: String(item["rendering"]),
      line: Number(item["line"]),
      language: String(item["language"]),
      markers: Array.isArray(item["markers"]) ? item["markers"].map(String) : [],
      runner: String(item["runner"]),
      product,
      check,
      file: typeof item["file"] === "string" ? item["file"] : null,
      origin: Array.isArray(item["origin"]) ? item["origin"].map(Number) : [],
    });
  }
  return { samples };
}

/** Selects manifest entries for one runner and Product. */
export function selectDocsSamples(
  manifest: DocsSamplesManifest,
  options: SelectDocsSamplesOptions,
): readonly DocsSampleEntry[] {
  const wantedCheck = options.check ?? "run";
  return manifest.samples.filter(
    (entry) =>
      entry.runner === options.runner &&
      entry.product === options.product &&
      entry.check === wantedCheck,
  );
}

/**
 * Copies `sourcePath` to `targetPath` with `__GOODFETCH_DOCS_ORIGIN__`
 * replaced by `origin`, refusing any sample that still holds the online origin.
 */
export function materializeSample(sourcePath: string, targetPath: string, origin: string): string {
  const raw = readFileSync(sourcePath, "utf8");
  const substituted = raw.replaceAll(DOCS_ORIGIN_PLACEHOLDER, origin);
  if (substituted.includes(DOCS_ONLINE_ORIGIN)) {
    throw new Error(`${sourcePath}: still contains online origin ${DOCS_ONLINE_ORIGIN}`);
  }
  mkdirSync(dirname(targetPath), { recursive: true });
  writeFileSync(targetPath, substituted);
  return substituted;
}

/**
 * Executes one extracted TypeScript docs sample in isolation against `origin`.
 * Program samples guarded by `import.meta.main` and standalone scripts run via
 * `node <file>`; Vitest snippets run via `pnpm exec vitest run <file>`.
 */
export async function runTypeScriptSample(
  sourcePath: string,
  options: RunTypeScriptSampleOptions,
): Promise<SampleRunResult> {
  const targetPath = join(options.workDir, basename(sourcePath));
  const content = materializeSample(sourcePath, targetPath, options.origin);
  const env: NodeJS.ProcessEnv = {
    ...process.env,
    ...options.env,
    GOODFETCH_DOCS_ORIGIN: options.origin,
  };
  const timeout = options.timeoutMs ?? 60_000;
  const usesVitest = /from\s+["']vitest["']/.test(content);

  try {
    if (usesVitest) {
      const { stdout, stderr } = await execFileAsync(
        "pnpm",
        ["exec", "vitest", "run", targetPath],
        { cwd: options.repoRoot, env, timeout },
      );
      return { stdout, stderr };
    }
    const { stdout, stderr } = await execFileAsync(process.execPath, [targetPath], {
      cwd: options.repoRoot,
      env,
      timeout,
    });
    return { stdout, stderr };
  } catch (error) {
    const details = error instanceof Error ? error.message : String(error);
    throw new Error(`TypeScript docs sample ${sourcePath} exited with failure:\n${details}`, {
      cause: error,
    });
  }
}

/** Writes a runner case-count report for `xtask docs-samples check --runner-counts`. */
export function writeRunnerCount(outputPath: string, report: RunnerCountReport): void {
  mkdirSync(dirname(outputPath), { recursive: true });
  writeFileSync(outputPath, `${JSON.stringify(report, null, 2)}\n`);
}
