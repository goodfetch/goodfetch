// The docs build's `twoslash-check` remark plugin (ADR 0068, ADR 0097):
// type-checks every `ts` and `tsx` fenced block in each Product's rendering
// against that Product's packages on `STYLE.md`'s TypeScript 6 alias, strips
// Twoslash cut markers from the rendered code, and attaches hover info.
import { createHash } from "node:crypto";
import {
  existsSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  realpathSync,
  statSync,
  type Stats,
  writeFileSync,
} from "node:fs";
import { createRequire } from "node:module";
import { dirname, join, relative, sep } from "node:path";
import { performance } from "node:perf_hooks";
import { createTwoslasher, type TS, type TwoslashInstance, type TwoslashReturn } from "twoslash";
import ts6, { type CompilerOptions as Ts6CompilerOptions } from "typescript-6";
import { visit, where, type MarkdownNode, type RemarkPlugin } from "./language-check.ts";
import { isRecord, parseTwoslashHovers, type TwoslashHover } from "./twoslash-hovers.ts";

export { parseTwoslashHovers, type TwoslashHover };
export type ProductRendering = "collie" | "foxhound";
export type TwoslashCompilerOptions = Ts6CompilerOptions;
export type TwoslashCompilerOptionOverrides = {
  [K in keyof TwoslashCompilerOptions]?: TwoslashCompilerOptions[K] | undefined;
};

export interface TwoslashCodeNode extends MarkdownNode {
  type: "code";
  lang?: string | null | undefined;
  value?: string | undefined;
  data?: {
    hProperties?: Record<string, unknown> | undefined;
    twoslashHovers?: TwoslashHover[] | undefined;
    [key: string]: unknown;
  };
}

export interface TwoslashCheckOptions {
  /** Absolute path to the rendered docs root (e.g. `target/docs-site/source/docs`). */
  docsDir: string;
  /** Absolute path to the repository root holding `sdks/typescript/`. */
  repoRoot: string;
  /** Optional JSON file path storing content-hashed Twoslash compilation outputs across builds. */
  cachePath?: string | undefined;
  /** Optional JSON file path where build-time compilation metrics are written on `write()`. */
  timingsPath?: string | undefined;
  /** Optional explicit context fingerprint override (defaults to hashing SDK TypeScript sources and toolchain versions). */
  contextFingerprint?: string | undefined;
  /** Optional TypeScript compiler option overrides merged into the effective Twoslash options. */
  compilerOptions?: TwoslashCompilerOptionOverrides | undefined;
}

export interface TwoslashProductTiming {
  readonly blocks: number;
  readonly cacheHits: number;
  readonly cacheMisses: number;
  readonly compileMs: number;
}

export interface TwoslashSlowBlock {
  readonly file: string;
  readonly line: number;
  readonly product: ProductRendering;
  readonly lang: "ts" | "tsx";
  readonly durationMs: number;
}

export interface TwoslashTimingsReport {
  readonly totalBlocks: number;
  readonly cacheHits: number;
  readonly cacheMisses: number;
  readonly totalCompileMs: number;
  readonly totalElapsedMs: number;
  readonly byProduct: Readonly<Record<ProductRendering, TwoslashProductTiming>>;
  readonly slowestBlocks: readonly TwoslashSlowBlock[];
}

export interface TwoslashCheckController {
  readonly remarkPlugin: RemarkPlugin;
  report(): TwoslashTimingsReport;
  write(): void;
}

interface CachedTwoslashEntry {
  readonly code: string;
  readonly hovers: readonly TwoslashHover[];
}

const CACHE_SCHEMA_VERSION = 3;
const MAX_PERSISTED_CACHE_ENTRIES = 8192;
const MAX_SLOWEST_BLOCKS = 10;

const require = createRequire(import.meta.url);
const NAMES_META_PATTERN = /(?:^|\s)goodfetch-names=(collie|foxhound)(?=\s|$)/;

function ts6LibDirectory(): string {
  return join(dirname(require.resolve("typescript-6/package.json")), "lib");
}

function readPackageVersion(specifier: string): string {
  try {
    const raw = readFileSync(require.resolve(specifier), "utf8");
    const parsed: unknown = JSON.parse(raw);
    if (isRecord(parsed) && typeof parsed["version"] === "string") {
      return parsed["version"];
    }
  } catch {
    // Fall back to empty version token if package metadata cannot be read.
  }
  return "unknown";
}

const EXCLUDED_SOURCE_DIRS: ReadonlySet<string> = new Set(["node_modules", "dist"]);
const EXCLUDED_TYPE_DIRS: ReadonlySet<string> = new Set(["node_modules"]);
const TEST_FILE_PATTERN = /\.(?:test|spec)\./;

function safeStat(path: string): Stats | undefined {
  try {
    return statSync(path);
  } catch {
    return undefined;
  }
}

function safeRealpath(path: string): string | undefined {
  try {
    return realpathSync(path);
  } catch {
    return undefined;
  }
}

function isDirectoryFollowingSymlinks(path: string): boolean {
  return safeStat(path)?.isDirectory() === true;
}

function isTypeScriptSourceFile(name: string): boolean {
  if (TEST_FILE_PATTERN.test(name)) {
    return false;
  }
  return (
    name.endsWith(".ts") || name.endsWith(".tsx") || name.endsWith(".mts") || name.endsWith(".cts")
  );
}

function isTypeDeclarationFile(name: string): boolean {
  return name.endsWith(".d.ts") || name.endsWith(".d.mts") || name.endsWith(".d.cts");
}

function collectFilesFollowingSymlinks(
  dir: string,
  out: string[],
  excludedDirs: ReadonlySet<string>,
  includeFile: (name: string) => boolean,
  seenDirs: Set<string> = new Set(),
): void {
  const realDir = safeRealpath(dir);
  if (realDir === undefined || seenDirs.has(realDir) || !isDirectoryFollowingSymlinks(realDir)) {
    return;
  }
  seenDirs.add(realDir);

  const entries = readdirSync(dir, { withFileTypes: true }).toSorted((a, b) =>
    a.name.localeCompare(b.name),
  );
  for (const entry of entries) {
    if (excludedDirs.has(entry.name)) {
      continue;
    }
    const full = join(dir, entry.name);
    const stat = safeStat(full);
    if (stat === undefined) {
      continue;
    }
    if (stat.isDirectory()) {
      collectFilesFollowingSymlinks(full, out, excludedDirs, includeFile, seenDirs);
    } else if (stat.isFile() && includeFile(entry.name)) {
      out.push(full);
    }
  }
}

function canonicalizeJsonValue(value: unknown): unknown {
  if (Array.isArray(value)) {
    return value.map(canonicalizeJsonValue);
  }
  if (isRecord(value)) {
    const sorted: Record<string, unknown> = {};
    for (const key of Object.keys(value).toSorted()) {
      const entry = value[key];
      if (entry !== undefined) {
        sorted[key] = canonicalizeJsonValue(entry);
      }
    }
    return sorted;
  }
  return value;
}

function resolveProductPackageDirs(repoRoot: string, product: ProductRendering): string[] {
  const dirs = [
    join(repoRoot, "sdks/typescript/collie-client"),
    join(repoRoot, "sdks/typescript", product),
  ];
  const sdkDir = join(repoRoot, "sdks/typescript");
  if (existsSync(sdkDir)) {
    const prefix = `${product}-`;
    const entries = readdirSync(sdkDir, { withFileTypes: true }).toSorted((a, b) =>
      a.name.localeCompare(b.name),
    );
    for (const entry of entries) {
      if (entry.name === "collie-client" || !entry.name.startsWith(prefix)) {
        continue;
      }
      const candidate = join(sdkDir, entry.name);
      if (isDirectoryFollowingSymlinks(candidate) && existsSync(join(candidate, "package.json"))) {
        dirs.push(candidate);
      }
    }
  }
  for (const group of ["adapters", "integrations"] as const) {
    const groupDir = join(repoRoot, group, product);
    if (!existsSync(groupDir)) {
      continue;
    }
    const entries = readdirSync(groupDir, { withFileTypes: true }).toSorted((a, b) =>
      a.name.localeCompare(b.name),
    );
    for (const entry of entries) {
      const candidate = join(groupDir, entry.name);
      if (!isDirectoryFollowingSymlinks(candidate)) {
        continue;
      }
      if (existsSync(join(candidate, "package.json"))) {
        dirs.push(candidate);
      }
    }
  }
  return dirs;
}

function discoverTypeRootPackages(typeRoots: readonly string[]): string[] {
  const discovered = new Set<string>();
  for (const root of typeRoots) {
    if (!isDirectoryFollowingSymlinks(root)) {
      continue;
    }
    for (const entry of readdirSync(root, { withFileTypes: true })) {
      if (!entry.name.startsWith(".") && isDirectoryFollowingSymlinks(join(root, entry.name))) {
        discovered.add(entry.name);
      }
    }
  }
  return [...discovered].toSorted();
}

function hashExternalTypes(
  hash: ReturnType<typeof createHash>,
  compilerOptions: TwoslashCompilerOptions,
): void {
  const typeRoots = Array.isArray(compilerOptions.typeRoots) ? compilerOptions.typeRoots : [];
  let typeNames: string[];
  if (Array.isArray(compilerOptions.types)) {
    const requested = new Set(compilerOptions.types);
    if (requested.has("*")) {
      requested.delete("*");
      for (const discovered of discoverTypeRootPackages(typeRoots)) {
        requested.add(discovered);
      }
    }
    typeNames = [...requested].toSorted();
  } else {
    typeNames = discoverTypeRootPackages(typeRoots);
  }

  for (const typeName of typeNames) {
    let resolvedDir: string | undefined;
    for (const root of typeRoots) {
      const candidate = join(root, typeName);
      if (isDirectoryFollowingSymlinks(candidate)) {
        resolvedDir = candidate;
        break;
      }
    }
    if (resolvedDir !== undefined) {
      const pkgPath = join(resolvedDir, "package.json");
      if (safeStat(pkgPath)?.isFile() === true) {
        const rawPkg = readFileSync(pkgPath);
        let version = "unknown";
        try {
          const parsed: unknown = JSON.parse(rawPkg.toString("utf8"));
          if (isRecord(parsed) && typeof parsed["version"] === "string") {
            version = parsed["version"];
          }
        } catch {
          // Keep fallback version token; raw package.json bytes are still hashed below.
        }
        hash.update(`types:${typeName}:version:${version}\0`);
        hash.update(rawPkg);
        hash.update("\0");
      } else {
        hash.update(`types:${typeName}:no-package-json\0`);
      }

      const declFiles: string[] = [];
      collectFilesFollowingSymlinks(
        resolvedDir,
        declFiles,
        EXCLUDED_TYPE_DIRS,
        isTypeDeclarationFile,
      );
      for (const declFile of declFiles) {
        const rel = relative(resolvedDir, declFile).split(sep).join("/");
        hash.update(`types:${typeName}:file:${rel}\0`);
        hash.update(readFileSync(declFile));
        hash.update("\0");
      }
    } else {
      const fallbackVersion = readPackageVersion(`@types/${typeName}/package.json`);
      hash.update(`types:${typeName}:fallback:${fallbackVersion}\0`);
    }
  }
}

function computeProductContextHash(
  repoRoot: string,
  product: ProductRendering,
  compilerOptions: TwoslashCompilerOptions,
  explicitFingerprint?: string,
): string {
  const hash = createHash("sha256");
  hash.update(`schema:${CACHE_SCHEMA_VERSION}\0`);
  hash.update(`product:${product}\0`);
  hash.update(`twoslash:${readPackageVersion("twoslash/package.json")}\0`);
  hash.update(`ts6:${readPackageVersion("typescript-6/package.json")}\0`);
  hash.update(`compilerOptions:${JSON.stringify(canonicalizeJsonValue(compilerOptions))}\0`);
  hashExternalTypes(hash, compilerOptions);
  if (explicitFingerprint !== undefined) {
    hash.update(`override:${explicitFingerprint}\0`);
    return hash.digest("hex");
  }
  const files: string[] = [];
  for (const pkgDir of resolveProductPackageDirs(repoRoot, product)) {
    const srcDir = join(pkgDir, "src");
    const sourceRoot = isDirectoryFollowingSymlinks(srcDir) ? srcDir : pkgDir;
    collectFilesFollowingSymlinks(sourceRoot, files, EXCLUDED_SOURCE_DIRS, isTypeScriptSourceFile);
  }
  for (const file of files) {
    hash.update(relative(repoRoot, file).split(sep).join("/"));
    hash.update("\0");
    hash.update(readFileSync(file));
    hash.update("\0");
  }
  return hash.digest("hex");
}

function isTwoslashHover(value: unknown): value is TwoslashHover {
  return (
    isRecord(value) &&
    typeof value["text"] === "string" &&
    (value["docs"] === undefined || typeof value["docs"] === "string") &&
    typeof value["line"] === "number" &&
    typeof value["character"] === "number" &&
    typeof value["length"] === "number" &&
    typeof value["target"] === "string"
  );
}

function isCachedEntry(value: unknown): value is CachedTwoslashEntry {
  return (
    isRecord(value) &&
    typeof value["code"] === "string" &&
    Array.isArray(value["hovers"]) &&
    value["hovers"].every(isTwoslashHover)
  );
}

function loadDiskCache(cachePath: string | undefined): Map<string, CachedTwoslashEntry> {
  const map = new Map<string, CachedTwoslashEntry>();
  if (cachePath === undefined || !existsSync(cachePath)) {
    return map;
  }
  try {
    const parsed: unknown = JSON.parse(readFileSync(cachePath, "utf8"));
    if (
      !isRecord(parsed) ||
      parsed["version"] !== CACHE_SCHEMA_VERSION ||
      !isRecord(parsed["entries"])
    ) {
      return map;
    }
    for (const [key, value] of Object.entries(parsed["entries"])) {
      if (isCachedEntry(value)) {
        map.set(key, value);
      }
    }
  } catch {
    // Ignore corrupt or partially-written cache files and rebuild cleanly.
  }
  return map;
}

function writeJsonFile(filePath: string, payload: unknown): void {
  mkdirSync(dirname(filePath), { recursive: true });
  writeFileSync(filePath, `${JSON.stringify(payload, null, 2)}\n`, "utf8");
}

function productForPath(docsDir: string, filePath: string): ProductRendering {
  const rel = relative(docsDir, filePath).split(sep).join("/");
  if (rel.startsWith("foxhound/")) {
    return "foxhound";
  }
  return "collie";
}

/**
 * Reads and strips a `goodfetch-names=<product>` meta token propagated by
 * `xtask docs-site render` for `{/* names: <product> *\/}` parts (ADR 0097).
 */
function takeNamedProduct(node: MarkdownNode): ProductRendering | undefined {
  if (typeof node.meta !== "string") {
    return undefined;
  }
  const match = NAMES_META_PATTERN.exec(node.meta);
  if (match === null) {
    return undefined;
  }
  const named: ProductRendering = match[1] === "foxhound" ? "foxhound" : "collie";
  const cleaned = node.meta.replace(NAMES_META_PATTERN, " ").trim();
  node.meta = cleaned === "" ? null : cleaned;
  return named;
}

function resolveExportTarget(target: unknown): string | undefined {
  if (typeof target === "string") {
    return target;
  }
  if (isRecord(target)) {
    for (const key of ["types", "import", "default"] as const) {
      const candidate = resolveExportTarget(target[key]);
      if (candidate !== undefined) {
        return candidate;
      }
    }
  }
  return undefined;
}

/**
 * Builds the TypeScript `paths` map for one Product's docs rendering from
 * every workspace `package.json` `exports` table belonging to that Product
 * (`collie-client`, the Product SDK and its sibling `<product>-*` SDK
 * packages, its adapters, and its integrations; CH-25).
 */
export function productPaths(
  repoRoot: string,
  product: ProductRendering,
): Record<string, string[]> {
  const collected = new Map<string, string[]>();
  for (const pkgDir of resolveProductPackageDirs(repoRoot, product)) {
    const pkgJsonPath = join(pkgDir, "package.json");
    if (!existsSync(pkgJsonPath)) {
      continue;
    }
    const parsed: unknown = JSON.parse(readFileSync(pkgJsonPath, "utf8"));
    if (!isRecord(parsed) || typeof parsed["name"] !== "string" || !isRecord(parsed["exports"])) {
      continue;
    }
    const pkgName = parsed["name"];
    for (const [subpath, target] of Object.entries(parsed["exports"])) {
      const relTarget = resolveExportTarget(target);
      if (relTarget === undefined) {
        continue;
      }
      const absTarget = join(pkgDir, relTarget);
      if (!existsSync(absTarget)) {
        continue;
      }
      const specifier = subpath === "." ? pkgName : `${pkgName}/${subpath.replace(/^\.\//, "")}`;
      collected.set(specifier, [absTarget]);
    }
  }
  const sorted: Record<string, string[]> = {};
  for (const specifier of [...collected.keys()].toSorted()) {
    const entry = collected.get(specifier);
    if (entry !== undefined) {
      sorted[specifier] = entry;
    }
  }
  return sorted;
}

function isTsModule(value: unknown): value is TS {
  return typeof value === "object" && value !== null && "createProgram" in value;
}

function buildCompilerOptions(
  repoRoot: string,
  product: ProductRendering,
  overrides?: TwoslashCompilerOptionOverrides,
): TwoslashCompilerOptions {
  const options: TwoslashCompilerOptions = {
    strict: true,
    exactOptionalPropertyTypes: true,
    noUncheckedIndexedAccess: true,
    target: ts6.ScriptTarget.ESNext,
    module: ts6.ModuleKind.ESNext,
    moduleResolution: ts6.ModuleResolutionKind.Bundler,
    jsx: ts6.JsxEmit.ReactJSX,
    noEmit: true,
    skipLibCheck: true,
    types: ["node"],
    typeRoots: [
      join(repoRoot, "website/node_modules/@types"),
      join(repoRoot, "node_modules/@types"),
    ],
    paths: productPaths(repoRoot, product),
  };
  if (overrides === undefined) {
    return options;
  }
  for (const [key, value] of Object.entries(overrides)) {
    if (value === undefined) {
      delete options[key];
    } else {
      options[key] = value;
    }
  }
  return options;
}

function buildTwoslasher(
  repoRoot: string,
  product: ProductRendering,
  compilerOptions: TwoslashCompilerOptions,
): TwoslashInstance {
  // `twoslash` types `tsModule` against the workspace's `typescript` package,
  // while STYLE.md keeps `typescript-6` (`npm:typescript@6.0.3`) as the
  // compiler-API alias for Twoslash.
  const candidate: unknown = ts6;
  if (!isTsModule(candidate)) {
    throw new Error("typescript-6 does not expose the TypeScript compiler API");
  }
  return createTwoslasher({
    tsModule: candidate,
    tsLibDirectory: ts6LibDirectory(),
    vfsRoot: join(repoRoot, "sdks/typescript", product),
    compilerOptions,
  });
}

function extractHovers(result: TwoslashReturn): TwoslashHover[] {
  return result.hovers.map((hover) => ({
    text: hover.text,
    ...(hover.docs !== undefined ? { docs: hover.docs } : {}),
    line: hover.line,
    character: hover.character,
    length: hover.length,
    target: hover.target,
  }));
}

/**
 * Creates a `twoslash-check` controller that type-checks every `ts` and `tsx`
 * code block against the active Product's SDK packages (or the named Product
 * inside `{/* names: <product> *\/}` parts), caches successful outputs by
 * content + SDK context hash, and records per-build compilation timings.
 */
export function createTwoslashCheckController(
  options: TwoslashCheckOptions,
): TwoslashCheckController {
  const instances = new Map<ProductRendering, TwoslashInstance>();
  const compilerOptionsByProduct = new Map<ProductRendering, TwoslashCompilerOptions>();
  const contextHashes = new Map<ProductRendering, string>();
  const cache = loadDiskCache(options.cachePath);
  const seenKeys = new Set<string>();
  let cacheDirty = false;

  const productStats: Record<
    ProductRendering,
    { blocks: number; cacheHits: number; cacheMisses: number; compileMs: number }
  > = {
    collie: { blocks: 0, cacheHits: 0, cacheMisses: 0, compileMs: 0 },
    foxhound: { blocks: 0, cacheHits: 0, cacheMisses: 0, compileMs: 0 },
  };
  let totalElapsedMs = 0;
  const missTimings: TwoslashSlowBlock[] = [];

  const getCompilerOptions = (product: ProductRendering): TwoslashCompilerOptions => {
    const existing = compilerOptionsByProduct.get(product);
    if (existing !== undefined) {
      return existing;
    }
    const computed = buildCompilerOptions(options.repoRoot, product, options.compilerOptions);
    compilerOptionsByProduct.set(product, computed);
    return computed;
  };

  const getContextHash = (product: ProductRendering): string => {
    const existing = contextHashes.get(product);
    if (existing !== undefined) {
      return existing;
    }
    const computed = computeProductContextHash(
      options.repoRoot,
      product,
      getCompilerOptions(product),
      options.contextFingerprint,
    );
    contextHashes.set(product, computed);
    return computed;
  };

  const getInstance = (product: ProductRendering): TwoslashInstance => {
    const existing = instances.get(product);
    if (existing !== undefined) {
      return existing;
    }
    const created = buildTwoslasher(options.repoRoot, product, getCompilerOptions(product));
    instances.set(product, created);
    return created;
  };

  const remarkPlugin: RemarkPlugin = () => (tree, file) => {
    const pageProduct = productForPath(options.docsDir, file.path);
    visit(tree, (node) => {
      if (node.type !== "code") {
        return;
      }
      const namedProduct = takeNamedProduct(node);
      const lang = (node.lang ?? "").trim();
      if (lang !== "ts" && lang !== "tsx") {
        return;
      }
      const startedAt = performance.now();
      const product = namedProduct ?? pageProduct;
      const source = node.value ?? "";
      const key = createHash("sha256")
        .update(getContextHash(product))
        .update("\0")
        .update(lang)
        .update("\0")
        .update(source)
        .digest("hex");

      const stats = productStats[product];
      stats.blocks += 1;

      const cached = cache.get(key);
      let code: string;
      let hovers: readonly TwoslashHover[];
      if (cached !== undefined) {
        stats.cacheHits += 1;
        seenKeys.add(key);
        code = cached.code;
        hovers = cached.hovers;
      } else {
        const twoslash = getInstance(product);
        const compileStart = performance.now();
        let result: TwoslashReturn;
        try {
          result = twoslash(source, lang);
        } catch (error) {
          const message = error instanceof Error ? error.message : String(error);
          throw new Error(
            `${where(file, node)} (${product} rendering): Twoslash type-check failed:\n${message}`,
            { cause: error },
          );
        }
        if (result.errors.length > 0) {
          const details = result.errors.map((err) => `TS${err.code}: ${err.text}`).join("\n");
          throw new Error(
            `${where(file, node)} (${product} rendering): Twoslash type-check failed:\n${details}`,
          );
        }
        const compileDurationMs = performance.now() - compileStart;
        stats.cacheMisses += 1;
        stats.compileMs += compileDurationMs;
        missTimings.push({
          file: relative(options.docsDir, file.path).split(sep).join("/"),
          line: node.position?.start.line ?? 0,
          product,
          lang,
          durationMs: Math.round(compileDurationMs * 100) / 100,
        });
        code = result.code;
        hovers = extractHovers(result);
        cache.set(key, { code, hovers });
        seenKeys.add(key);
        cacheDirty = true;
      }

      totalElapsedMs += performance.now() - startedAt;
      const hoverCopies = hovers.map((hover) => ({ ...hover }));
      node.value = code;
      const existingData = node.data ?? {};
      const existingProps = isRecord(existingData["hProperties"])
        ? existingData["hProperties"]
        : {};
      node.data = {
        ...existingData,
        twoslashHovers: hoverCopies,
        hProperties: {
          ...existingProps,
          "data-twoslash-hovers": JSON.stringify(hoverCopies),
        },
      };
    });
  };

  const report = (): TwoslashTimingsReport => {
    const collie = productStats.collie;
    const foxhound = productStats.foxhound;
    const slowestBlocks = [...missTimings]
      .toSorted((a, b) => b.durationMs - a.durationMs)
      .slice(0, MAX_SLOWEST_BLOCKS);
    return {
      totalBlocks: collie.blocks + foxhound.blocks,
      cacheHits: collie.cacheHits + foxhound.cacheHits,
      cacheMisses: collie.cacheMisses + foxhound.cacheMisses,
      totalCompileMs: Math.round((collie.compileMs + foxhound.compileMs) * 100) / 100,
      totalElapsedMs: Math.round(totalElapsedMs * 100) / 100,
      byProduct: {
        collie: {
          blocks: collie.blocks,
          cacheHits: collie.cacheHits,
          cacheMisses: collie.cacheMisses,
          compileMs: Math.round(collie.compileMs * 100) / 100,
        },
        foxhound: {
          blocks: foxhound.blocks,
          cacheHits: foxhound.cacheHits,
          cacheMisses: foxhound.cacheMisses,
          compileMs: Math.round(foxhound.compileMs * 100) / 100,
        },
      },
      slowestBlocks,
    };
  };

  const write = (): void => {
    if (options.cachePath !== undefined && (cacheDirty || !existsSync(options.cachePath))) {
      const entries: Record<string, CachedTwoslashEntry> = {};
      const keysToPersist =
        cache.size > MAX_PERSISTED_CACHE_ENTRIES ? [...seenKeys] : [...cache.keys()];
      for (const key of keysToPersist) {
        const entry = cache.get(key);
        if (entry !== undefined) {
          entries[key] = entry;
        }
      }
      writeJsonFile(options.cachePath, { version: CACHE_SCHEMA_VERSION, entries });
      cacheDirty = false;
    }
    if (options.timingsPath !== undefined) {
      writeJsonFile(options.timingsPath, report());
    }
  };

  return { remarkPlugin, report, write };
}

/**
 * Creates the `twoslash-check` remark plugin that type-checks every `ts` and
 * `tsx` code block against the active Product's SDK packages (or the named
 * Product inside `{/* names: <product> *\/}` parts) and attaches rendered
 * Twoslash hover data to each checked block.
 */
export function createTwoslashCheck(options: TwoslashCheckOptions): RemarkPlugin {
  return createTwoslashCheckController(options).remarkPlugin;
}
