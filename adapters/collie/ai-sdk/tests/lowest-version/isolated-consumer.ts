// Isolated lowest-peer consumer compiler and runner (ADR 0070; CH-21):
// emits a workspace TS adapter and its `@goodfetch/*` SDK dependencies into a
// temporary directory outside the repository, symlinks ONLY the pinned lowest
// peer from `tests/lowest-version/node_modules`, compiles an isolated consumer
// against the emitted `.d.ts` with zero casts, and runs the compiled JS.
import { execFileSync, spawnSync } from "node:child_process";
import {
  mkdirSync,
  mkdtempSync,
  readFileSync,
  realpathSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, posix, resolve, win32 } from "node:path";
import { createRequire } from "node:module";

const REPO_ROOT = resolve(import.meta.dirname, "../../../../..");
const TSC_SCRIPT = join(REPO_ROOT, "node_modules", "typescript", "bin", "tsc");
const DIR_SYMLINK_TYPE: "dir" | "junction" = process.platform === "win32" ? "junction" : "dir";
// Upstream lowest-peer `.d.ts` files (notably `@mastra/core@1.0.0`, ~24k lines)
// emit several megabytes of diagnostics under `--skipLibCheck false`.
const OWN_DECLARATION_MAX_BUFFER = 64 * 1024 * 1024;
const FILE_DIAGNOSTIC_RE = /^(.+?)\(\d+,\d+\):\s+(?:error|warning)\s+TS\d+:/;
const GLOBAL_DIAGNOSTIC_RE = /^(?:error|warning)\s+TS\d+:/;

/** Configuration for compiling and running an isolated lowest-peer consumer. */
export interface IsolatedLowestPeerSpec {
  readonly product: "collie" | "foxhound";
  readonly adapter: "ai-sdk" | "langchain" | "mastra";
  readonly peerPackage: "ai" | "@langchain/core" | "@mastra/core";
  readonly lowestVersionDir: string;
  readonly consumerSource: string;
  /**
   * Enables `exactOptionalPropertyTypes` in the isolated consumer `tsconfig.json`.
   * Defaults to `true`; `@mastra/core@1.0.0`'s own `Tool` class is incompatible
   * with its own `ToolsInput` under `exactOptionalPropertyTypes: true`.
   */
  readonly exactOptionalPropertyTypes?: boolean | undefined;
}

/** Result returned by {@link runIsolatedLowestPeerConsumer}. */
export interface IsolatedConsumerResult {
  readonly output: unknown;
  readonly adapterPeerVersion: string;
  readonly consumerPeerVersion: string;
}

/** Options for compiling an isolated lowest-peer consumer project. */
export interface CompileIsolatedConsumerOptions {
  /**
   * Enables `exactOptionalPropertyTypes` in the isolated consumer `tsconfig.json`.
   * Defaults to `true`; `@mastra/core@1.0.0`'s own `Tool` class is incompatible
   * with its own `ToolsInput` under `exactOptionalPropertyTypes: true`.
   */
  readonly exactOptionalPropertyTypes?: boolean | undefined;
}

/** Narrowing guard for non-null, non-array plain objects. */
function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** Reads the `version` string from a `package.json` file. */
export function readPkgVersion(pkgJsonPath: string): string {
  const parsed: unknown = JSON.parse(readFileSync(pkgJsonPath, "utf8"));
  if (!isRecord(parsed)) {
    throw new TypeError(`expected package.json object at ${pkgJsonPath}`);
  }
  const version = parsed["version"];
  if (typeof version !== "string") {
    throw new TypeError(`missing version in ${pkgJsonPath}`);
  }
  return version;
}

function formatExecFailure(command: string, error: unknown): Error {
  if (isRecord(error)) {
    const stdout = typeof error["stdout"] === "string" ? error["stdout"] : "";
    const stderr = typeof error["stderr"] === "string" ? error["stderr"] : "";
    const details = [stdout.trim(), stderr.trim()].filter((part) => part.length > 0).join("\n");
    if (details.length > 0) {
      return new Error(`${command} failed:\n${details}`, { cause: error });
    }
  }
  return new Error(`${command} failed`, { cause: error });
}

function runTsc(args: readonly string[], cwd: string): void {
  try {
    execFileSync(process.execPath, [TSC_SCRIPT, ...args], {
      cwd,
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
    });
  } catch (error: unknown) {
    throw formatExecFailure(`tsc ${args.join(" ")}`, error);
  }
}

function stageSdkPackage(sdkFolder: string, packageName: string, nodeModulesDir: string): void {
  const sourceDir = join(REPO_ROOT, "sdks", "typescript", sdkFolder);
  const targetDir = join(nodeModulesDir, ...packageName.split("/"));
  const distDir = join(targetDir, "dist");
  mkdirSync(distDir, { recursive: true });

  runTsc(
    [
      "-p",
      join(sourceDir, "tsconfig.json"),
      "--noEmit",
      "false",
      "--declaration",
      "true",
      "--emitDeclarationOnly",
      "false",
      "--rewriteRelativeImportExtensions",
      "true",
      "--rootDir",
      join(sourceDir, "src"),
      "--outDir",
      distDir,
    ],
    REPO_ROOT,
  );

  const sourceManifest: unknown = JSON.parse(readFileSync(join(sourceDir, "package.json"), "utf8"));
  if (!isRecord(sourceManifest) || !isRecord(sourceManifest["exports"])) {
    throw new TypeError(`expected exports map in ${sourceDir}/package.json`);
  }
  const exportsMap: Record<string, unknown> = {};
  for (const [subpath, target] of Object.entries(sourceManifest["exports"])) {
    if (typeof target === "string" && target.startsWith("./src/") && target.endsWith(".ts")) {
      const stem = target.slice("./src/".length, -".ts".length);
      exportsMap[subpath] = {
        types: `./dist/${stem}.d.ts`,
        default: `./dist/${stem}.js`,
      };
    } else {
      exportsMap[subpath] = target;
    }
  }
  writeFileSync(
    join(targetDir, "package.json"),
    JSON.stringify(
      {
        name: packageName,
        version:
          typeof sourceManifest["version"] === "string" ? sourceManifest["version"] : "0.0.0",
        type: "module",
        exports: exportsMap,
      },
      null,
      2,
    ),
    "utf8",
  );
}

function stageAdapterPackage(
  product: "collie" | "foxhound",
  adapter: "ai-sdk" | "langchain" | "mastra",
  nodeModulesDir: string,
): string {
  const adapterDir = join(REPO_ROOT, "adapters", product, adapter);
  const packageName = `@goodfetch/${product}-${adapter}`;
  const targetDir = join(nodeModulesDir, ...packageName.split("/"));
  const distDir = join(targetDir, "dist");
  mkdirSync(distDir, { recursive: true });

  runTsc(
    [
      "-p",
      join(adapterDir, "tsconfig.json"),
      "--noEmit",
      "false",
      "--declaration",
      "true",
      "--emitDeclarationOnly",
      "false",
      "--rewriteRelativeImportExtensions",
      "true",
      "--rootDir",
      join(REPO_ROOT, "adapters"),
      "--outDir",
      distDir,
    ],
    REPO_ROOT,
  );

  const entryRel = `./dist/${product}/${adapter}/src/index`;
  writeFileSync(
    join(targetDir, "package.json"),
    JSON.stringify(
      {
        name: packageName,
        version: "0.0.0",
        type: "module",
        exports: {
          ".": {
            types: `${entryRel}.d.ts`,
            default: `${entryRel}.js`,
          },
        },
      },
      null,
      2,
    ),
    "utf8",
  );

  return join(distDir, product, adapter, "src", "index.js");
}

function linkDirectory(target: string, linkPath: string): void {
  mkdirSync(dirname(linkPath), { recursive: true });
  symlinkSync(target, linkPath, DIR_SYMLINK_TYPE);
}

interface TscDiagnostic {
  readonly file: string | undefined;
  readonly lines: string[];
}

function parseTscDiagnostics(output: string): {
  readonly diagnostics: readonly TscDiagnostic[];
  readonly unexpectedLines: readonly string[];
} {
  const diagnostics: TscDiagnostic[] = [];
  const unexpectedLines: string[] = [];
  let current: TscDiagnostic | undefined;

  for (const rawLine of output.split(/\r?\n/)) {
    if (rawLine.trim().length === 0) {
      current = undefined;
      continue;
    }
    const fileMatch = FILE_DIAGNOSTIC_RE.exec(rawLine);
    if (fileMatch?.[1] !== undefined) {
      current = { file: fileMatch[1], lines: [rawLine] };
      diagnostics.push(current);
      continue;
    }
    if (GLOBAL_DIAGNOSTIC_RE.test(rawLine)) {
      current = { file: undefined, lines: [rawLine] };
      diagnostics.push(current);
      continue;
    }
    if (/^\s+/.test(rawLine) && current !== undefined) {
      current.lines.push(rawLine);
      continue;
    }
    current = undefined;
    unexpectedLines.push(rawLine);
  }

  return { diagnostics, unexpectedLines };
}

/** Inputs for {@link isOwnedDiagnosticFile}. */
export interface OwnedDiagnosticFileOptions {
  readonly rawPath: string;
  readonly projectDir: string;
  readonly realProjectDir: string;
  readonly platform?: NodeJS.Platform;
  readonly resolveRealPath?: ((filePath: string) => string) | undefined;
}

function normalizePathForCompare(filePath: string, platform: NodeJS.Platform): string {
  const slashes = filePath.replaceAll("\\", "/");
  if (platform === "win32") {
    return slashes
      .replace(/^\/\/\?\/UNC\//i, "//")
      .replace(/^\/\/\?\//, "")
      .toLowerCase();
  }
  return slashes;
}

/**
 * Reports whether a `tsc` diagnostic file path belongs to the isolated
 * consumer (`consumer.ts`) or any staged `@goodfetch/*` declaration under
 * `projectDir` / `realProjectDir`, handling Windows 8.3 short paths
 * (`RUNNER~1` vs `runneradmin`), verbatim prefixes (`\\?\` / `\\?\UNC\`),
 * drive-letter casing, and `/` vs `\` slashes.
 */
export function isOwnedDiagnosticFile(options: OwnedDiagnosticFileOptions): boolean {
  const { rawPath, projectDir, realProjectDir } = options;
  const platform = options.platform ?? process.platform;
  const resolveRealPath = options.resolveRealPath ?? realpathSync.native;
  const pathImpl = platform === "win32" ? win32 : posix;

  const normalizedRel = normalizePathForCompare(rawPath, platform).replace(/^\.\//, "");
  if (normalizedRel === "consumer.ts" || normalizedRel.startsWith("node_modules/@goodfetch/")) {
    return true;
  }

  const candidateBases = new Set<string>([projectDir, realProjectDir]);
  for (const base of [projectDir, realProjectDir]) {
    try {
      candidateBases.add(resolveRealPath(base));
    } catch {
      // Base may be synthetic in unit tests or unavailable on disk.
    }
  }
  const candidates = new Set<string>();
  for (const base of candidateBases) {
    const absPath = pathImpl.resolve(base, rawPath);
    candidates.add(normalizePathForCompare(absPath, platform));
    try {
      candidates.add(normalizePathForCompare(resolveRealPath(absPath), platform));
    } catch {
      // Path may not exist on disk (e.g. synthetic unit-test paths or virtual TS paths).
    }
  }

  for (const base of candidateBases) {
    const consumerAbs = normalizePathForCompare(pathImpl.resolve(base, "consumer.ts"), platform);
    const ownedPrefix = `${normalizePathForCompare(pathImpl.resolve(base, "node_modules", "@goodfetch"), platform)}/`;
    for (const candidate of candidates) {
      if (candidate === consumerAbs || candidate.startsWith(ownedPrefix)) {
        return true;
      }
    }
  }
  return false;
}

/**
 * Type-checks the isolated consumer project with `--skipLibCheck false` so
 * broken `@goodfetch/*` `.d.ts` declarations (e.g. `TS2305` missing peer
 * exports or `TS2707` invalid peer generic arity) are never silently collapsed
 * to `any`, while ignoring diagnostics that originate solely inside external
 * third-party peer `.d.ts` files.
 */
function verifyOwnedDeclarations(projectDir: string, tsconfigPath: string): void {
  const args = [
    "-p",
    tsconfigPath,
    "--noEmit",
    "true",
    "--skipLibCheck",
    "false",
    "--pretty",
    "false",
  ];
  const result = spawnSync(process.execPath, [TSC_SCRIPT, ...args], {
    cwd: projectDir,
    encoding: "utf8",
    maxBuffer: OWN_DECLARATION_MAX_BUFFER,
    stdio: ["ignore", "pipe", "pipe"],
  });

  if (result.error !== undefined) {
    throw new Error(`tsc ${args.join(" ")} failed to execute`, { cause: result.error });
  }
  if (result.signal !== null) {
    throw new Error(`tsc ${args.join(" ")} terminated by signal ${result.signal}`);
  }
  if (result.status === 0) {
    return;
  }

  const combined = [result.stdout.trim(), result.stderr.trim()]
    .filter((part) => part.length > 0)
    .join("\n");
  const { diagnostics, unexpectedLines } = parseTscDiagnostics(combined);
  const realProjectDir = realpathSync.native(projectDir);
  const owned = diagnostics.filter(
    (diag) =>
      diag.file === undefined ||
      isOwnedDiagnosticFile({ rawPath: diag.file, projectDir, realProjectDir }),
  );

  if (owned.length > 0) {
    const formatted = owned.map((diag) => diag.lines.join("\n")).join("\n");
    throw new Error(
      `tsc ${args.join(" ")} found diagnostics in consumer or @goodfetch/* declarations:\n${formatted}`,
    );
  }

  if (diagnostics.length === 0 || unexpectedLines.length > 0) {
    const detail = unexpectedLines.length > 0 ? unexpectedLines.join("\n") : combined;
    throw new Error(
      `tsc ${args.join(" ")} exited with status ${String(result.status)} without parseable third-party diagnostics:\n${detail}`,
    );
  }
}

/**
 * Writes `tsconfig.json` for an isolated lowest-peer consumer project,
 * compiles `consumer.ts`, and verifies that neither `consumer.ts` nor any
 * staged `node_modules/@goodfetch/**` declaration file produces diagnostics
 * under `--skipLibCheck false`.
 */
export function compileIsolatedConsumer(
  projectDir: string,
  options?: CompileIsolatedConsumerOptions,
): void {
  const canonicalProjectDir = realpathSync.native(projectDir);
  const tsconfigPath = join(canonicalProjectDir, "tsconfig.json");
  writeFileSync(
    tsconfigPath,
    JSON.stringify(
      {
        compilerOptions: {
          target: "es2024",
          lib: ["es2024", "dom"],
          module: "nodenext",
          moduleResolution: "nodenext",
          strict: true,
          noUncheckedIndexedAccess: true,
          exactOptionalPropertyTypes: options?.exactOptionalPropertyTypes ?? true,
          verbatimModuleSyntax: true,
          erasableSyntaxOnly: true,
          noEmit: false,
          outDir: "out",
          skipLibCheck: true,
          types: ["node"],
        },
        include: ["consumer.ts"],
      },
      null,
      2,
    ),
    "utf8",
  );

  runTsc(["-p", tsconfigPath], canonicalProjectDir);
  verifyOwnedDeclarations(canonicalProjectDir, tsconfigPath);
}

/**
 * Emits the adapter's `.d.ts` + `.js` and its `@goodfetch/*` SDK dependencies
 * into a temporary directory outside the workspace, links only the pinned
 * lowest peer from `tests/lowest-version/node_modules`, compiles `consumerSource`
 * with `tsc`, and runs the compiled consumer in Node.
 */
export function runIsolatedLowestPeerConsumer(
  spec: IsolatedLowestPeerSpec,
): IsolatedConsumerResult {
  const tempDir = realpathSync.native(
    mkdtempSync(join(tmpdir(), `goodfetch-lowest-${spec.product}-${spec.adapter}-`)),
  );
  try {
    const nodeModulesDir = join(tempDir, "node_modules");
    mkdirSync(nodeModulesDir, { recursive: true });

    stageSdkPackage("collie-client", "@goodfetch/collie-client", nodeModulesDir);
    if (spec.product === "collie") {
      stageSdkPackage("collie", "@goodfetch/collie", nodeModulesDir);
    } else {
      stageSdkPackage("foxhound", "@goodfetch/foxhound", nodeModulesDir);
    }
    const adapterEntryJs = stageAdapterPackage(spec.product, spec.adapter, nodeModulesDir);

    linkDirectory(
      join(REPO_ROOT, "sdks", "typescript", "collie-client", "node_modules", "smol-toml"),
      join(nodeModulesDir, "smol-toml"),
    );
    linkDirectory(
      join(REPO_ROOT, "node_modules", "@types", "node"),
      join(nodeModulesDir, "@types", "node"),
    );
    linkDirectory(
      join(spec.lowestVersionDir, "node_modules", ...spec.peerPackage.split("/")),
      join(nodeModulesDir, ...spec.peerPackage.split("/")),
    );

    writeFileSync(
      join(tempDir, "package.json"),
      JSON.stringify({ name: "lowest-peer-consumer", private: true, type: "module" }, null, 2),
      "utf8",
    );

    const consumerTsPath = join(tempDir, "consumer.ts");
    writeFileSync(consumerTsPath, spec.consumerSource, "utf8");

    compileIsolatedConsumer(tempDir, {
      exactOptionalPropertyTypes: spec.exactOptionalPropertyTypes,
    });

    const adapterRequire = createRequire(adapterEntryJs);
    const consumerEntryJs = join(tempDir, "out", "consumer.js");
    const consumerRequire = createRequire(consumerEntryJs);
    const adapterPeerVersion = readPkgVersion(
      adapterRequire.resolve(`${spec.peerPackage}/package.json`),
    );
    const consumerPeerVersion = readPkgVersion(
      consumerRequire.resolve(`${spec.peerPackage}/package.json`),
    );

    const resultPath = join(tempDir, "result.json");
    try {
      execFileSync(process.execPath, [consumerEntryJs, resultPath], {
        cwd: tempDir,
        encoding: "utf8",
        stdio: ["ignore", "pipe", "pipe"],
      });
    } catch (error: unknown) {
      throw formatExecFailure(`node ${consumerEntryJs}`, error);
    }

    const output: unknown = JSON.parse(readFileSync(resultPath, "utf8"));
    return { output, adapterPeerVersion, consumerPeerVersion };
  } finally {
    rmSync(tempDir, { recursive: true, force: true });
  }
}
