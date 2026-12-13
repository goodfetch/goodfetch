// Website bundle-size budget preparation and size-limit report evaluation
// (ADR 0071, spec #4664 / #4709): computes per-route JS Brotli sizes from the
// Docusaurus client manifest, selects the worst-case route JS and per-section
// x version search indexes for `.size-limit.json`, and enforces both absolute
// ceilings and the +5 kB Brotli delta limit.
import { brotliCompressSync } from "node:zlib";
import {
  copyFileSync,
  existsSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  writeFileSync,
} from "node:fs";
import { basename, join, relative } from "node:path";

/** Maximum allowed route-specific JavaScript payload (82 KiB Brotli). */
export const MAX_ROUTE_JS_BROTLI_BYTES: number = 82 * 1024;

/** ADR 0071: a size-limit entry trips at +5 kB (5,000 bytes) Brotli over base. */
export const BUNDLE_DELTA_LIMIT_BYTES: number = 5_000;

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

  const brotliCache = new Map<string, number>();
  const brotliOf = (relFile: string): number => {
    const cached = brotliCache.get(relFile);
    if (cached !== undefined) {
      return cached;
    }
    const abs = join(buildDir, relFile);
    if (!existsSync(abs)) {
      throw new Error(`Manifest-referenced JS chunk missing on disk: ${abs}`);
    }
    const bytes = brotliCompressSync(readFileSync(abs)).length;
    brotliCache.set(relFile, bytes);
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
    let brotliBytes = 0;
    for (const file of sortedFiles) {
      brotliBytes += brotliOf(file);
    }
    const measure: RouteJsMeasure = { route, files: sortedFiles, brotliBytes };
    if (worstRoute === undefined || measure.brotliBytes > worstRoute.brotliBytes) {
      worstRoute = measure;
    }
  }

  if (worstRoute === undefined) {
    throw new Error(`No routes found in ${routesPath}`);
  }

  mkdirSync(budgetDir, { recursive: true });
  const worstRouteBuffers = worstRoute.files.map((file) => readFileSync(join(buildDir, file)));
  writeFileSync(join(budgetDir, "worst-route.js"), Buffer.concat(worstRouteBuffers));

  const allFiles = walkFiles(buildDir);
  const searchCandidates: SearchIndexMeasure[] = [];
  for (const absPath of allFiles) {
    const section = classifySearchIndex(basename(absPath));
    if (section === undefined) {
      continue;
    }
    const relPath = relative(buildDir, absPath);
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

/**
 * Evaluates a parsed `size-limit --json` report against both each entry's
 * absolute ceiling (`passed === false` or `size > sizeLimit`) and an optional
 * baseline report using the ADR 0071 +5 kB Brotli delta bound.
 */
export function evaluateSizeLimitReport(
  headEntries: readonly SizeLimitEntry[],
  baseEntries?: readonly SizeLimitEntry[],
  deltaLimitBytes: number = BUNDLE_DELTA_LIMIT_BYTES,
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
    if (baseSize !== undefined && entry.size - baseSize > deltaLimitBytes) {
      failures.push({
        name: entry.name,
        kind: "delta",
        size: entry.size,
        limit: deltaLimitBytes,
        baseSize,
      });
    }
  }

  return { passed: failures.length === 0, failures };
}
