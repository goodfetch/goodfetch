// Website bundle-size budget preparation and size-limit report evaluation
// (ADR 0071, spec #4664 / #4709): computes per-route JS Brotli sizes from the
// Docusaurus client manifest, selects the worst-case route JS and per-section
// x version search indexes for `.size-limit.json`, and enforces both absolute
// ceilings and the +5 kB Brotli delta limit.
import { brotliCompressSync, constants as zlibConstants } from "node:zlib";
import { copyFileSync, existsSync, mkdirSync, readdirSync, readFileSync, rmSync } from "node:fs";
import { basename, join, relative, resolve, sep } from "node:path";

/** ADR 0071: a size-limit JS/CSS entry trips at +5 kB (5,000 bytes) Brotli over base. */
export const BUNDLE_DELTA_LIMIT_BYTES: number = 5_000;

/**
 * Relative delta bound (5%) applied to large website search indexes (e.g. 650–800 kB),
 * floored by `BUNDLE_DELTA_LIMIT_BYTES` so tiny indexes still allow +5 kB.
 */
export const SEARCH_INDEX_DELTA_RATIO: number = 0.05;

export interface RouteJsMeasure {
  readonly route: string;
  readonly files: readonly string[];
  readonly brotliBytes: number;
}

export interface SearchIndexMeasure {
  readonly section: "root" | "collie" | "foxhound";
  readonly relativePath: string;
  readonly brotliBytes: number;
}

export interface PreparedWebsiteBudgets {
  readonly worstRoute: RouteJsMeasure;
  readonly worstSearchIndexes: Readonly<Record<"root" | "collie" | "foxhound", SearchIndexMeasure>>;
  readonly totalRoutes: number;
  readonly totalSearchIndexes: number;
}

export interface SizeLimitEntry {
  readonly name: string;
  readonly size: number;
  readonly sizeLimit?: number | undefined;
  readonly passed?: boolean | undefined;
}

export interface SizeLimitFailure {
  readonly name: string;
  readonly kind: "ceiling" | "delta";
  readonly size: number;
  readonly limit: number;
  readonly baseSize?: number | undefined;
}

export interface SizeLimitEvaluation {
  readonly passed: boolean;
  readonly failures: readonly SizeLimitFailure[];
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function parseJsonRecord(text: string, label: string): Record<string, unknown> {
  const parsed: unknown = JSON.parse(text);
  if (!isRecord(parsed)) {
    throw new Error(`Expected JSON object in ${label}`);
  }
  return parsed;
}

function readOrigins(manifest: Record<string, unknown>, id: string): readonly number[] {
  const origins = manifest["origins"];
  if (!isRecord(origins)) {
    return [];
  }
  const chunkIds = origins[id];
  if (!Array.isArray(chunkIds)) {
    return [];
  }
  return chunkIds.filter((item): item is number => typeof item === "number");
}

function readJsAssetFiles(manifest: Record<string, unknown>, chunkId: number): readonly string[] {
  const assets = manifest["assets"];
  if (!isRecord(assets)) {
    return [];
  }
  const entry = assets[String(chunkId)];
  if (!isRecord(entry) || !Array.isArray(entry["js"])) {
    return [];
  }
  const files: string[] = [];
  for (const item of entry["js"]) {
    if (isRecord(item) && typeof item["file"] === "string" && item["file"].endsWith(".js")) {
      files.push(item["file"]);
    }
  }
  return files;
}

/** Parses and validates a `size-limit --json` output payload at the boundary. */
export function parseSizeLimitReport(text: string): SizeLimitEntry[] {
  const parsed: unknown = JSON.parse(text);
  if (!Array.isArray(parsed)) {
    throw new Error(`size-limit did not return a JSON array: ${text}`);
  }
  const entries: SizeLimitEntry[] = [];
  for (const item of parsed) {
    if (!isRecord(item) || typeof item["name"] !== "string" || typeof item["size"] !== "number") {
      throw new Error(`Invalid size-limit report entry: ${JSON.stringify(item)}`);
    }
    const sizeLimit = typeof item["sizeLimit"] === "number" ? item["sizeLimit"] : undefined;
    const passed = typeof item["passed"] === "boolean" ? item["passed"] : undefined;
    entries.push({
      name: item["name"],
      size: item["size"],
      ...(sizeLimit !== undefined ? { sizeLimit } : {}),
      ...(passed !== undefined ? { passed } : {}),
    });
  }
  return entries;
}

function collectChunkIds(value: unknown, out: Set<string>): void {
  if (typeof value === "string") {
    out.add(value);
    return;
  }
  if (isRecord(value)) {
    for (const child of Object.values(value)) {
      collectChunkIds(child, out);
    }
  }
}

export interface ToPosixPathOptions {
  readonly filePath: string;
  readonly pathSep?: string | undefined;
}

/** Normalizes a platform-separated relative path to POSIX `/` separators. */
export function toPosixPath(options: ToPosixPathOptions): string {
  return options.filePath.split(options.pathSep ?? sep).join("/");
}

export interface SizeLimitLaunch {
  readonly command: string;
  readonly args: readonly string[];
}

export interface ResolveSizeLimitLaunchOptions {
  readonly repoRoot: string;
  readonly execPath?: string | undefined;
}

/**
 * Resolves the workspace `size-limit` CLI entrypoint from
 * `node_modules/size-limit/package.json` for direct Node execution, avoiding
 * Windows Node 24/26 `.cmd` shim `spawnSync EINVAL`.
 */
export function resolveSizeLimitLaunch(options: ResolveSizeLimitLaunchOptions): SizeLimitLaunch {
  const execPath = options.execPath ?? process.execPath;
  const pkgDir = join(options.repoRoot, "node_modules", "size-limit");
  const pkgJsonPath = join(pkgDir, "package.json");
  if (!existsSync(pkgJsonPath)) {
    throw new Error(`Missing package manifest for size-limit: ${pkgJsonPath}`);
  }
  const parsed = parseJsonRecord(readFileSync(pkgJsonPath, "utf8"), pkgJsonPath);
  const bin = parsed["bin"];
  const rel =
    typeof bin === "string"
      ? bin
      : isRecord(bin) && typeof bin["size-limit"] === "string"
        ? bin["size-limit"]
        : undefined;
  if (rel === undefined || rel.length === 0) {
    throw new Error(`Package size-limit (${pkgJsonPath}) has no "size-limit" bin entry`);
  }
  return { command: execPath, args: [resolve(pkgDir, rel)] };
}

function walkFiles(dir: string): string[] {
  const result: string[] = [];
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const full = join(dir, entry.name);
    if (entry.isDirectory()) {
      result.push(...walkFiles(full));
    } else if (entry.isFile()) {
      result.push(full);
    }
  }
  return result;
}

function classifySearchIndex(filename: string): "root" | "collie" | "foxhound" | undefined {
  if (filename === "search-index.json") {
    return "root";
  }
  if (filename === "search-index-collie.json") {
    return "collie";
  }
  if (filename === "search-index-foxhound.json") {
    return "foxhound";
  }
  return undefined;
}

/**
 * Inspects a built Docusaurus site (`buildDir` + `docusaurusDir`), finds the
 * heaviest route-specific JS chunk set and the heaviest per-section x version
 * search index for each section (`root`, `collie`, `foxhound`), and stages
 * deterministic artifact files into `budgetDir` for `.size-limit.json`.
 */
export function prepareWebsiteBudgets(options: {
  readonly buildDir: string;
  readonly docusaurusDir: string;
  readonly budgetDir: string;
}): PreparedWebsiteBudgets {
  const { buildDir, docusaurusDir, budgetDir } = options;
  const manifestPath = join(docusaurusDir, "client-manifest.json");
  const routesPath = join(docusaurusDir, "routesChunkNames.json");
  const manifest = parseJsonRecord(readFileSync(manifestPath, "utf8"), manifestPath);
  const routes = parseJsonRecord(readFileSync(routesPath, "utf8"), routesPath);

  const chunkBrotliBytes = new Map<string, number>();
  const brotliOfChunk = (relFile: string): number => {
    const cached = chunkBrotliBytes.get(relFile);
    if (cached !== undefined) {
      return cached;
    }
    const abs = join(buildDir, relFile);
    if (!existsSync(abs)) {
      throw new Error(`Manifest-referenced JS chunk missing on disk: ${abs}`);
    }
    const bytes = brotliCompressSync(readFileSync(abs), {
      params: { [zlibConstants.BROTLI_PARAM_QUALITY]: 11 },
    }).length;
    chunkBrotliBytes.set(relFile, bytes);
    return bytes;
  };

  let worstRoute: RouteJsMeasure | undefined;
  const routeEntries = Object.entries(routes);
  for (const [route, chunks] of routeEntries) {
    const ids = new Set<string>();
    collectChunkIds(chunks, ids);
    const files = new Set<string>();
    for (const id of ids) {
      for (const cid of readOrigins(manifest, id)) {
        for (const file of readJsAssetFiles(manifest, cid)) {
          files.add(file);
        }
      }
    }
    const sortedFiles = [...files].toSorted();
    // Sum each chunk's individual Brotli transfer size (quality 11), matching
    // HTTP wire delivery and `@size-limit/file`'s multi-file glob sum over
    // `target/docs-site/budget/worst-route/*.js`.
    let brotliBytes = 0;
    for (const file of sortedFiles) {
      brotliBytes += brotliOfChunk(file);
    }
    const measure: RouteJsMeasure = { route, files: sortedFiles, brotliBytes };
    if (worstRoute === undefined || measure.brotliBytes > worstRoute.brotliBytes) {
      worstRoute = measure;
    }
  }

  if (worstRoute === undefined) {
    throw new Error(`No routes found in ${routesPath}`);
  }

  const worstRouteDir = join(budgetDir, "worst-route");
  rmSync(worstRouteDir, { recursive: true, force: true });
  mkdirSync(worstRouteDir, { recursive: true });
  for (const [index, relFile] of worstRoute.files.entries()) {
    const stagedName = `${String(index).padStart(3, "0")}-${basename(relFile)}`;
    copyFileSync(join(buildDir, relFile), join(worstRouteDir, stagedName));
  }

  const allFiles = walkFiles(buildDir);
  const searchCandidates: SearchIndexMeasure[] = [];
  for (const absPath of allFiles) {
    const section = classifySearchIndex(basename(absPath));
    if (section === undefined) {
      continue;
    }
    const relPath = toPosixPath({ filePath: relative(buildDir, absPath) });
    const brotliBytes = brotliCompressSync(readFileSync(absPath)).length;
    searchCandidates.push({ section, relativePath: relPath, brotliBytes });
  }

  const pickWorst = (section: "root" | "collie" | "foxhound"): SearchIndexMeasure => {
    let best: SearchIndexMeasure | undefined;
    for (const candidate of searchCandidates) {
      if (candidate.section !== section) {
        continue;
      }
      if (best === undefined || candidate.brotliBytes > best.brotliBytes) {
        best = candidate;
      }
    }
    if (best === undefined) {
      throw new Error(`Missing built search index for section "${section}" under ${buildDir}`);
    }
    copyFileSync(
      join(buildDir, best.relativePath),
      join(budgetDir, `search-index-${section}.json`),
    );
    return best;
  };

  const worstSearchIndexes = {
    root: pickWorst("root"),
    collie: pickWorst("collie"),
    foxhound: pickWorst("foxhound"),
  } as const;

  return {
    worstRoute,
    worstSearchIndexes,
    totalRoutes: routeEntries.length,
    totalSearchIndexes: searchCandidates.length,
  };
}

function deltaLimitForEntry(
  name: string,
  baseSize: number,
  deltaLimitBytes: number,
  searchIndexDeltaRatio: number,
): number {
  if (name.startsWith("website-search-index-")) {
    return Math.max(deltaLimitBytes, Math.ceil(baseSize * searchIndexDeltaRatio));
  }
  return deltaLimitBytes;
}

/**
 * Evaluates a parsed `size-limit --json` report against both each entry's
 * absolute ceiling (`passed === false` or `size > sizeLimit`) and an optional
 * baseline report using the ADR 0071 +5 kB Brotli delta bound (or relative
 * percentage bound for large website search indexes).
 */
export function evaluateSizeLimitReport(
  headEntries: readonly SizeLimitEntry[],
  baseEntries?: readonly SizeLimitEntry[],
  deltaLimitBytes: number = BUNDLE_DELTA_LIMIT_BYTES,
  searchIndexDeltaRatio: number = SEARCH_INDEX_DELTA_RATIO,
): SizeLimitEvaluation {
  const baseByName = new Map<string, number>();
  if (baseEntries !== undefined) {
    for (const entry of baseEntries) {
      baseByName.set(entry.name, entry.size);
    }
  }

  const failures: SizeLimitFailure[] = [];
  for (const entry of headEntries) {
    const overCeiling =
      entry.passed === false || (entry.sizeLimit !== undefined && entry.size > entry.sizeLimit);
    if (overCeiling) {
      failures.push({
        name: entry.name,
        kind: "ceiling",
        size: entry.size,
        limit: entry.sizeLimit ?? entry.size,
      });
    }
    const baseSize = baseByName.get(entry.name);
    if (baseSize !== undefined) {
      const allowedDelta = deltaLimitForEntry(
        entry.name,
        baseSize,
        deltaLimitBytes,
        searchIndexDeltaRatio,
      );
      if (entry.size - baseSize > allowedDelta) {
        failures.push({
          name: entry.name,
          kind: "delta",
          size: entry.size,
          limit: allowedDelta,
          baseSize,
        });
      }
    }
  }

  return { passed: failures.length === 0, failures };
}
