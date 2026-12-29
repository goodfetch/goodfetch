// Runs extracted TypeScript docs code samples from `target/docs-samples/`
// against a local Proving ground origin (ADR 0068, ADR 0097).
import { execFile } from "node:child_process";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { basename, dirname, extname, join, resolve } from "node:path";
import { promisify } from "node:util";
import { afterAll, describe, expect } from "vitest";
import { test } from "./fixtures.ts";
import { productEnv } from "./product-env.ts";

const execFileAsync = promisify(execFile);

export const DOCS_ORIGIN_PLACEHOLDER = "__GOODFETCH_DOCS_ORIGIN__";
export const DOCS_ONLINE_ORIGIN = "https://proving-ground.goodfetch.dev";
const DOCS_PROVING_GROUND_HOST = "search.test";

/**
 * Returns the local Proving ground origin (`http://search.test:<port>`)
 * reachable through `ProvingGroundDescription::reaching()` (`network.resolve`
 * and `egress.private_ranges`).
 */
export function provingGroundDocsOrigin(address: string): string {
  const colon = address.lastIndexOf(":");
  const port = colon === -1 ? "" : address.slice(colon);
  return `http://${DOCS_PROVING_GROUND_HOST}${port}`;
}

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
  readonly run_id?: string | undefined;
}

/**
 * Returns the external per-run counts directory for docs-samples runner
 * reports (`GOODFETCH_DOCS_SAMPLES_COUNTS_DIR` when set, otherwise
 * `<repoRoot>/target/docs-samples-counts`).
 */
export function docsSamplesCountsDir(repoRoot: string): string {
  const override = process.env["GOODFETCH_DOCS_SAMPLES_COUNTS_DIR"];
  if (override !== undefined && override.length > 0) {
    return override;
  }
  return join(repoRoot, "target/docs-samples-counts");
}

/** Returns the active docs-samples run ID when set via `GOODFETCH_DOCS_SAMPLES_RUN_ID`. */
export function activeDocsSamplesRunId(): string | undefined {
  const value = process.env["GOODFETCH_DOCS_SAMPLES_RUN_ID"];
  return value !== undefined && value.length > 0 ? value : undefined;
}

export interface DocsSamplesSuiteOptions {
  readonly product: DocsSampleProduct;
  readonly repoRoot: string;
}

export interface CheckTypeScriptSampleStaticOptions {
  readonly repoRoot: string;
  readonly timeoutMs?: number | undefined;
}

export interface NodeToolLaunch {
  readonly command: string;
  readonly args: readonly string[];
}

export interface ResolveNodeToolLaunchOptions {
  readonly repoRoot: string;
  readonly packageName: string;
  readonly binName?: string | undefined;
  readonly execPath?: string | undefined;
}

/**
 * Resolves a workspace `node_modules` package's Node CLI entrypoint from its
 * `package.json` `bin` field and returns a direct `execPath` launch, avoiding
 * Windows `PATH` `pnpm` lookup (`ENOENT`) and Node 24/26 `.cmd` shim `EINVAL`.
 */
export function resolveNodeToolLaunch(options: ResolveNodeToolLaunchOptions): NodeToolLaunch {
  const binName = options.binName ?? options.packageName;
  const execPath = options.execPath ?? process.execPath;
  const pkgDir = join(options.repoRoot, "node_modules", options.packageName);
  const pkgJsonPath = join(pkgDir, "package.json");
  if (!existsSync(pkgJsonPath)) {
    throw new Error(`Missing package manifest for ${options.packageName}: ${pkgJsonPath}`);
  }
  const parsed: unknown = JSON.parse(readFileSync(pkgJsonPath, "utf8"));
  const bin = isRecord(parsed) ? parsed["bin"] : undefined;
  const rel =
    typeof bin === "string"
      ? bin
      : isRecord(bin) && typeof bin[binName] === "string"
        ? bin[binName]
        : undefined;
  if (rel === undefined || rel.length === 0) {
    throw new Error(
      `Package ${options.packageName} (${pkgJsonPath}) has no "${binName}" bin entry`,
    );
  }
  return { command: execPath, args: [resolve(pkgDir, rel)] };
}

const workspaceGoodfetchPackagesCache = new Map<string, readonly (readonly [string, string])[]>();

function parseWorkspacePackageGlobs(yamlText: string): string[] {
  const globs: string[] = [];
  let inPackages = false;
  for (const rawLine of yamlText.split(/\r?\n/)) {
    const trimmed = rawLine.trim();
    if (trimmed === "" || trimmed.startsWith("#")) {
      continue;
    }
    if (!rawLine.startsWith(" ") && !rawLine.startsWith("\t")) {
      if (trimmed === "packages:") {
        inPackages = true;
        continue;
      }
      if (inPackages) {
        break;
      }
      continue;
    }
    if (!inPackages) {
      continue;
    }
    const itemMatch = /^-\s+(.+)$/.exec(trimmed);
    if (itemMatch === null || itemMatch[1] === undefined) {
      continue;
    }
    const value = itemMatch[1]
      .replace(/\s+#.*$/, "")
      .trim()
      .replace(/^["']|["']$/g, "");
    if (value.length > 0 && !value.startsWith("!")) {
      globs.push(value);
    }
  }
  return globs;
}

function expandWorkspacePattern(repoRoot: string, pattern: string): string[] {
  const segments = pattern.split("/").filter((segment) => segment.length > 0);
  let current = [""];
  for (const segment of segments) {
    const next: string[] = [];
    for (const relBase of current) {
      const absBase = relBase === "" ? repoRoot : join(repoRoot, relBase);
      if (!existsSync(absBase)) {
        continue;
      }
      if (segment === "*") {
        for (const entry of readdirSync(absBase, { withFileTypes: true })) {
          if (entry.isDirectory() && !entry.name.startsWith(".") && entry.name !== "node_modules") {
            next.push(relBase === "" ? entry.name : `${relBase}/${entry.name}`);
          }
        }
      } else {
        const candidateRel = relBase === "" ? segment : `${relBase}/${segment}`;
        if (existsSync(join(repoRoot, candidateRel))) {
          next.push(candidateRel);
        }
      }
    }
    current = next;
  }
  return current;
}

/**
 * Discovers every `@goodfetch/*` workspace package (returning `[shortName, relDir]`
 * pairs) dynamically from `pnpm-workspace.yaml` (CH-28), excluding nested test
 * harnesses under `/tests/`.
 */
export function discoverWorkspaceGoodfetchPackages(
  repoRoot: string,
): readonly (readonly [string, string])[] {
  const cached = workspaceGoodfetchPackagesCache.get(repoRoot);
  if (cached !== undefined) {
    return cached;
  }
  const workspacePath = join(repoRoot, "pnpm-workspace.yaml");
  const globs = parseWorkspacePackageGlobs(readFileSync(workspacePath, "utf8"));
  const byName = new Map<string, string>();
  for (const pattern of globs) {
    for (const relDir of expandWorkspacePattern(repoRoot, pattern)) {
      if (relDir.includes("/tests/")) {
        continue;
      }
      const pkgJsonPath = join(repoRoot, relDir, "package.json");
      if (!existsSync(pkgJsonPath)) {
        continue;
      }
      const parsed: unknown = JSON.parse(readFileSync(pkgJsonPath, "utf8"));
      if (!isRecord(parsed) || typeof parsed["name"] !== "string") {
        continue;
      }
      const pkgName = parsed["name"];
      if (!pkgName.startsWith("@goodfetch/")) {
        continue;
      }
      const shortName = pkgName.slice("@goodfetch/".length);
      if (shortName.length > 0 && !byName.has(shortName)) {
        byName.set(shortName, relDir);
      }
    }
  }
  const discovered: readonly (readonly [string, string])[] = [...byName.entries()].toSorted(
    ([left], [right]) => left.localeCompare(right),
  );
  workspaceGoodfetchPackagesCache.set(repoRoot, discovered);
  return discovered;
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
 * Builds a child process environment with all ambient `GOODFETCH_*` variables
 * stripped before merging `extra`, so SDKs and executables only see allowlisted
 * deployment variables (ADR 0034, ADR 0059).
 */
function buildChildEnv(
  extra: Readonly<Record<string, string | undefined>> | undefined,
): NodeJS.ProcessEnv {
  const env: NodeJS.ProcessEnv = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (!key.startsWith("GOODFETCH_")) {
      env[key] = value;
    }
  }
  if (extra !== undefined) {
    for (const [key, value] of Object.entries(extra)) {
      env[key] = value;
    }
  }
  return env;
}

/**
 * Prepares a temporary run directory under `target/docs-samples/run/` with
 * `"type": "module"` and symlinks to workspace `@goodfetch/*` packages and
 * `vitest`, so Node ESM and nested Vitest resolve workspace packages even when
 * `target/` is a symlink outside the repository root.
 */
function prepareRunDirectory(repoRoot: string): string {
  const runRoot = join(repoRoot, "target/docs-samples-run");
  mkdirSync(runRoot, { recursive: true });
  const runDir = mkdtempSync(join(runRoot, "sample-"));
  writeFileSync(join(runDir, "package.json"), '{\n  "type": "module"\n}\n');
  const scopeDir = join(runDir, "node_modules/@goodfetch");
  mkdirSync(scopeDir, { recursive: true });
  // Windows junctions work without Administrator/Developer Mode and require absolute targets.
  const linkType = process.platform === "win32" ? "junction" : "dir";
  for (const [pkgName, relDir] of discoverWorkspaceGoodfetchPackages(repoRoot)) {
    const absTarget = resolve(repoRoot, relDir);
    if (existsSync(absTarget)) {
      symlinkSync(absTarget, join(scopeDir, pkgName), linkType);
    }
  }
  const rootVitest = resolve(repoRoot, "node_modules/vitest");
  if (existsSync(rootVitest)) {
    symlinkSync(rootVitest, join(runDir, "node_modules/vitest"), linkType);
  }
  const reactPkg = resolve(repoRoot, "sdks/typescript/collie-live-view-react/node_modules/react");
  if (existsSync(reactPkg)) {
    symlinkSync(reactPkg, join(runDir, "node_modules/react"), linkType);
  }
  return runDir;
}

function vitestFileName(sourcePath: string): string {
  const base = basename(sourcePath);
  if (/\.test\.[cm]?[jt]sx?$/.test(base)) {
    return base;
  }
  const ext = extname(base) || ".ts";
  const stem = base.slice(0, base.length - ext.length);
  return `${stem}.test${ext}`;
}

/**
 * Executes one extracted TypeScript docs sample in isolation against `origin`.
 * Program samples guarded by `import.meta.main` and standalone scripts run via
 * `node <file>`; Vitest snippets run via `vitest run` with a dedicated minimal
 * config (`passWithNoTests: false`, no JUnit/case-log clobbering).
 */
export async function runTypeScriptSample(
  sourcePath: string,
  options: RunTypeScriptSampleOptions,
): Promise<SampleRunResult> {
  const runDir = prepareRunDirectory(options.repoRoot);
  const env = buildChildEnv(options.env);
  const timeout = options.timeoutMs ?? 60_000;

  try {
    const raw = readFileSync(sourcePath, "utf8");
    const usesVitest = /from\s+["']vitest["']/.test(raw);
    const fileName = usesVitest ? vitestFileName(sourcePath) : basename(sourcePath);
    const targetPath = join(runDir, fileName);
    materializeSample(sourcePath, targetPath, options.origin);

    if (usesVitest) {
      const configPath = join(runDir, "vitest.config.mjs");
      writeFileSync(
        configPath,
        [
          "export default {",
          "  test: {",
          `    root: ${JSON.stringify(runDir)},`,
          '    include: ["**/*.test.{ts,tsx}"],',
          "    passWithNoTests: false,",
          '    reporters: ["default"],',
          "  },",
          "};",
          "",
        ].join("\n"),
      );
      const vitestLaunch = resolveNodeToolLaunch({
        repoRoot: options.repoRoot,
        packageName: "vitest",
      });
      const { stdout, stderr } = await execFileAsync(
        vitestLaunch.command,
        [...vitestLaunch.args, "run", "--config", configPath],
        { cwd: options.repoRoot, env, timeout },
      );
      return { stdout, stderr };
    }
    const { stdout, stderr } = await execFileAsync(process.execPath, [targetPath], {
      cwd: runDir,
      env,
      timeout,
    });
    return { stdout, stderr };
  } catch (error) {
    const details = error instanceof Error ? error.message : String(error);
    throw new Error(`TypeScript docs sample ${sourcePath} exited with failure:\n${details}`, {
      cause: error,
    });
  } finally {
    rmSync(runDir, { recursive: true, force: true, maxRetries: 10 });
  }
}

/**
 * Statically syntax-checks and lints one extracted TypeScript `no_run` /
 * `Check::Static` docs or README sample (BUG-09), refusing any leftover online
 * Proving ground origin and running `oxlint` with an isolated non-type-aware
 * config so files under gitignored `target/docs-samples/` are always checked.
 */
export async function checkTypeScriptSampleStatic(
  sourcePath: string,
  options: CheckTypeScriptSampleStaticOptions,
): Promise<void> {
  const raw = readFileSync(sourcePath, "utf8");
  if (raw.includes(DOCS_ONLINE_ORIGIN)) {
    throw new Error(`${sourcePath}: still contains online origin ${DOCS_ONLINE_ORIGIN}`);
  }
  const oxlintLaunch = resolveNodeToolLaunch({
    repoRoot: options.repoRoot,
    packageName: "oxlint",
  });
  const runRoot = join(options.repoRoot, "target/docs-samples-run");
  mkdirSync(runRoot, { recursive: true });
  const configPath = join(runRoot, "oxlint-static.json");
  if (!existsSync(configPath)) {
    writeFileSync(
      configPath,
      `${JSON.stringify(
        {
          categories: { correctness: "error" },
          rules: { "no-unused-vars": "off" },
        },
        null,
        2,
      )}\n`,
    );
  }
  const timeout = options.timeoutMs ?? 60_000;
  try {
    await execFileAsync(
      oxlintLaunch.command,
      [
        ...oxlintLaunch.args,
        "--config",
        configPath,
        "--disable-nested-config",
        "--no-ignore",
        "--deny-warnings",
        sourcePath,
      ],
      { cwd: options.repoRoot, timeout },
    );
  } catch (error) {
    const details = error instanceof Error ? error.message : String(error);
    throw new Error(
      `TypeScript static docs sample ${sourcePath} failed static check:\n${details}`,
      {
        cause: error,
      },
    );
  }
}

/** Writes a runner case-count report for `xtask docs-samples check --runner-counts`. */
export function writeRunnerCount(outputPath: string, report: RunnerCountReport): void {
  mkdirSync(dirname(outputPath), { recursive: true });
  writeFileSync(outputPath, `${JSON.stringify(report, null, 2)}\n`);
}

/** Reads an optional JSON array of changed extracted sample files from `GOODFETCH_DOCS_SAMPLES_FILTER`. */
export function readSamplesFilterFromEnv(): ReadonlySet<string> | null {
  const filterPath = process.env["GOODFETCH_DOCS_SAMPLES_FILTER"];
  if (filterPath === undefined || filterPath === "") {
    return null;
  }
  const parsed: unknown = JSON.parse(readFileSync(filterPath, "utf8"));
  if (!Array.isArray(parsed) || !parsed.every((item) => typeof item === "string")) {
    throw new Error(`${filterPath}: expected a JSON array of sample file paths`);
  }
  return new Set(parsed);
}

function isLiveViewSample(product: DocsSampleProduct, sample: DocsSampleEntry): boolean {
  return (
    product === "collie" && (sample.page.includes("live-view") || sample.page.includes("live_view"))
  );
}

/**
 * Registers the Vitest integration suite for a Product's extracted TypeScript
 * docs samples, including a fixture check against a real local Proving ground
 * and runner case-count emission for `xtask docs-samples check`.
 */
export function defineDocsSamplesSuite(options: DocsSamplesSuiteOptions): void {
  const { product, repoRoot } = options;
  const manifestDir = join(repoRoot, "target/docs-samples");
  const manifestPath = join(manifestDir, "manifest.json");
  const filterSet = readSamplesFilterFromEnv();
  const manifest = existsSync(manifestPath) ? readDocsManifest(manifestPath) : null;
  const allSamples =
    manifest === null
      ? []
      : selectDocsSamples(manifest, {
          runner: "vitest",
          product,
          check: "run",
        });
  const allStaticSamples =
    manifest === null
      ? []
      : selectDocsSamples(manifest, {
          runner: "vitest",
          product,
          check: "static",
        });
  const samples =
    filterSet === null
      ? allSamples
      : allSamples.filter((entry) => entry.file !== null && filterSet.has(entry.file));
  const staticSamples =
    filterSet === null
      ? allStaticSamples
      : allStaticSamples.filter((entry) => entry.file !== null && filterSet.has(entry.file));
  const label = product === "collie" ? "Collie" : "Foxhound";
  if (filterSet !== null && samples.length === 0 && staticSamples.length === 0) {
    throw new Error(
      `GOODFETCH_DOCS_SAMPLES_FILTER matched 0 ${label} TypeScript docs samples (manifest=${manifestPath})`,
    );
  }
  const pkgName = product === "collie" ? "@goodfetch/collie" : "@goodfetch/foxhound";

  describe(`${label} TypeScript docs samples`, { tags: ["browser"] }, () => {
    test.override("provingGroundSeed", 1);
    test.override("withBrowser", true);

    let executed = 0;

    afterAll(() => {
      if (filterSet === null && existsSync(manifestPath)) {
        const runId = activeDocsSamplesRunId();
        writeRunnerCount(join(docsSamplesCountsDir(repoRoot), `vitest-${product}.json`), {
          runner: "vitest",
          product,
          count: executed,
          ...(runId === undefined ? {} : { run_id: runId }),
        });
      }
    });

    if (filterSet === null) {
      test("fixture sample passes against local Proving ground and fails when expected output changes", async ({
        testEnv,
        provingGround,
      }) => {
        const origin = provingGroundDocsOrigin(provingGround.address);
        const env = productEnv(testEnv, product);
        const fixturePath = join(testEnv.folder, `fixture-${product}.ts`);

        writeFileSync(
          fixturePath,
          [
            'import { notStrictEqual } from "node:assert";',
            `import { ${label} } from "${pkgName}";`,
            "if (import.meta.main) {",
            `  await using sdk = await ${label}.connect();`,
            "  const run = await sdk.start();",
            "  const page = await run.newPage();",
            `  await page.goto("${DOCS_ORIGIN_PLACEHOLDER}/");`,
            '  const title = String(await page.evaluate("() => document.title"));',
            "  await run.finish();",
            '  notStrictEqual(title, "");',
            "  console.log(title);",
            "}",
            "",
          ].join("\n"),
        );
        const result = await runTypeScriptSample(fixturePath, { origin, repoRoot, env });
        expect(result.stdout.trim()).not.toBe("");

        writeFileSync(
          fixturePath,
          [
            'import { strictEqual } from "node:assert";',
            `import { ${label} } from "${pkgName}";`,
            "if (import.meta.main) {",
            `  await using sdk = await ${label}.connect();`,
            "  const run = await sdk.start();",
            "  const page = await run.newPage();",
            `  await page.goto("${DOCS_ORIGIN_PLACEHOLDER}/");`,
            '  const title = String(await page.evaluate("() => document.title"));',
            "  await run.finish();",
            '  strictEqual(title, "impossible-mutated-title");',
            "}",
            "",
          ].join("\n"),
        );
        await expect(runTypeScriptSample(fixturePath, { origin, repoRoot, env })).rejects.toThrow(
          /AssertionError|exited with/,
        );
      });
    }

    const runSample = async (
      sample: DocsSampleEntry,
      testEnv: Parameters<typeof productEnv>[0],
      provingGroundAddress: string,
    ): Promise<void> => {
      expect(sample.file).not.toBeNull();
      const sourcePath = join(manifestDir, sample.file ?? "");
      const origin = provingGroundDocsOrigin(provingGroundAddress);
      const env = productEnv(testEnv, product);
      await runTypeScriptSample(sourcePath, {
        origin,
        repoRoot,
        env,
      });
      executed += 1;
    };

    const regularSamples = samples.filter((sample) => !isLiveViewSample(product, sample));
    const liveViewSamples = samples.filter((sample) => isLiveViewSample(product, sample));

    for (const sample of regularSamples) {
      test(`${sample.page}:${sample.line}`, async ({ testEnv, provingGround }) => {
        await runSample(sample, testEnv, provingGround.address);
      });
    }

    for (const group of liveViewSamples.length > 0 ? [liveViewSamples] : []) {
      describe("live view", () => {
        test.override("withDaemon", true);

        for (const sample of group) {
          test(`${sample.page}:${sample.line}`, async ({ testEnv, provingGround, daemon }) => {
            expect(daemon.token).not.toBe("");
            await runSample(sample, testEnv, provingGround.address);
          });
        }
      });
    }

    for (const sample of staticSamples) {
      test(`${sample.page}:${sample.line} (static)`, async () => {
        expect(sample.file).not.toBeNull();
        const sourcePath = join(manifestDir, sample.file ?? "");
        await checkTypeScriptSampleStatic(sourcePath, { repoRoot });
        executed += 1;
      });
    }
  });
}
