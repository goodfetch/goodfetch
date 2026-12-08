// Packed-install checks for `@goodfetch/foxhound` and its coexistence with
// `@goodfetch/collie` (issue 3647; ADRs 0024, 0030, 0069, 0090, 0094, 0095).
// Stages and packs the real `@goodfetch/collie-client`, `@goodfetch/collie`,
// and `@goodfetch/foxhound` packages with their platform packages carrying
// the real commit executables, verifies zero install scripts plus `publint`
// and `@arethetypeswrong/cli`, publishes them to a local Verdaccio with no
// uplink, and installs them through each package manager (npm in Pre-merge;
// npm, pnpm, Yarn, Bun and Deno in the Release suite) into a path holding a
// space and a non-ASCII letter, with the release-age gate on and passed
// through ADR 0030's exclusion snippet.
import { execFileSync } from "node:child_process";
import {
  chmodSync,
  copyFileSync,
  cpSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  realpathSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect } from "vitest";
import { test as base } from "@goodfetch/test-support";
import {
  installPacked,
  PACKAGE_MANAGERS,
  startRegistry,
  type PackageManager,
  type Registry,
} from "@goodfetch/test-support/install";

const PREVIOUS = "0.1.0";
const PACKED = "0.2.0";

const REPO_ROOT = fileURLToPath(new URL("../../../..", import.meta.url));
const SDKS_TS = join(REPO_ROOT, "sdks", "typescript");
const PLATFORMS = [
  ["linux", "x64"],
  ["linux", "arm64"],
  ["darwin", "x64"],
  ["darwin", "arm64"],
  ["win32", "x64"],
  ["win32", "arm64"],
] as const;

const MANAGERS: readonly PackageManager[] =
  process.env["GOODFETCH_TEST_SUITE"] === "release" ? PACKAGE_MANAGERS : ["npm"];

const HOST_OS_ENV_VARS = [
  "SystemRoot",
  "SYSTEMROOT",
  "ComSpec",
  "PATHEXT",
  "WINDIR",
  "TEMP",
  "TMP",
] as const;

function attachedEnvLines(): readonly string[] {
  const allowed = JSON.stringify([...new Set(HOST_OS_ENV_VARS.map((name) => name.toLowerCase()))]);
  return [
    `const allowedOsVars = new Set(${allowed});`,
    "const env = { GOODFETCH_HOME: home };",
    "for (const [key, value] of Object.entries(process.env)) {",
    "  if (value !== undefined && allowedOsVars.has(key.toLowerCase())) {",
    "    env[key] = value;",
    "  }",
    "}",
  ];
}

interface CompiledPackages {
  readonly collieClientDist: string;
  readonly collieDist: string;
  readonly foxhoundDist: string;
}

interface StagedRelease {
  readonly packages: readonly string[];
  readonly tarballs: Readonly<Record<string, string>>;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function readJsonRecord(filePath: string): Record<string, unknown> {
  const parsed: unknown = JSON.parse(readFileSync(filePath, "utf8"));
  if (!isRecord(parsed)) {
    throw new Error(`${filePath} is not a JSON object`);
  }
  return parsed;
}

function compilePackage(packageFolder: string, outDir: string): void {
  const sourceDir = join(SDKS_TS, packageFolder);
  execFileSync(
    "pnpm",
    [
      "exec",
      "tsc",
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
      outDir,
    ],
    { cwd: REPO_ROOT, stdio: "pipe" },
  );
}

function rewriteTsPaths(manifest: Record<string, unknown>): void {
  const exportsField = manifest["exports"];
  if (isRecord(exportsField)) {
    const rewritten: Record<string, unknown> = {};
    for (const [key, value] of Object.entries(exportsField)) {
      if (typeof value === "string" && value.startsWith("./src/") && value.endsWith(".ts")) {
        const stem = value.slice("./src/".length, -".ts".length);
        rewritten[key] = {
          types: `./dist/${stem}.d.ts`,
          default: `./dist/${stem}.js`,
        };
      } else {
        rewritten[key] = value;
      }
    }
    manifest["exports"] = rewritten;
  }
  const binField = manifest["bin"];
  if (isRecord(binField)) {
    const rewritten: Record<string, unknown> = {};
    for (const [key, value] of Object.entries(binField)) {
      if (typeof value === "string" && value.startsWith("./src/") && value.endsWith(".ts")) {
        const stem = value.slice("./src/".length, -".ts".length);
        rewritten[key] = `./dist/${stem}.js`;
      } else {
        rewritten[key] = value;
      }
    }
    manifest["bin"] = rewritten;
  }
}

function stageSdkPackage(options: {
  readonly packageFolder: string;
  readonly compiledDist: string;
  readonly version: string;
  readonly optionalDependencies?: Readonly<Record<string, string>>;
  readonly dest: string;
}): void {
  const sourceDir = join(SDKS_TS, options.packageFolder);
  mkdirSync(options.dest, { recursive: true });
  cpSync(options.compiledDist, join(options.dest, "dist"), { recursive: true });
  const readme = join(sourceDir, "README.md");
  if (existsSync(readme)) {
    copyFileSync(readme, join(options.dest, "README.md"));
  }
  const manifest = readJsonRecord(join(sourceDir, "package.json"));
  delete manifest["private"];
  delete manifest["scripts"];
  delete manifest["devDependencies"];
  manifest["version"] = options.version;
  manifest["license"] = "MIT OR Apache-2.0";
  const deps = manifest["dependencies"];
  if (isRecord(deps) && "@goodfetch/collie-client" in deps) {
    deps["@goodfetch/collie-client"] = options.version;
  }
  if (options.optionalDependencies !== undefined) {
    manifest["optionalDependencies"] = options.optionalDependencies;
  }
  rewriteTsPaths(manifest);
  manifest["files"] = ["dist", "README.md"];
  writeFileSync(join(options.dest, "package.json"), `${JSON.stringify(manifest, null, 2)}\n`);
}

function shellQuote(value: string): string {
  return `'${value.replaceAll("'", "'\\''")}'`;
}

function stagePlatformPackage(options: {
  readonly productKey: "collie" | "foxhound";
  readonly executable: string;
  readonly os: string;
  readonly cpu: string;
  readonly version: string;
  readonly binarySource: string;
  readonly dest: string;
}): void {
  const binDir = join(options.dest, "bin");
  mkdirSync(binDir, { recursive: true });
  const binName = options.os === "win32" ? `${options.executable}.exe` : options.executable;
  const binPath = join(binDir, binName);
  if (options.os === process.platform && options.cpu === process.arch) {
    if (options.os === "win32") {
      // On Windows `CreateProcess` executes `.exe` directly, so stage the
      // actual compiled executable rather than a text wrapper.
      copyFileSync(options.binarySource, binPath);
    } else {
      // On POSIX wrap the real binary with `/bin/sh` so Verdaccio does not
      // ingest multi-hundred-megabyte unstripped debug executables twice per
      // run, while every invocation executes the real binary directly.
      writeFileSync(binPath, `#!/bin/sh\nexec ${shellQuote(options.binarySource)} "$@"\n`);
      chmodSync(binPath, 0o755);
    }
  } else if (options.os === "win32") {
    writeFileSync(binPath, `${options.executable} ${options.version}\n`);
  } else {
    writeFileSync(
      binPath,
      `#!/bin/sh\nprintf '%s\\n' ${shellQuote(`${options.executable} ${options.version}`)}\n`,
    );
    chmodSync(binPath, 0o755);
  }
  const manifest = {
    name: `@goodfetch/${options.productKey}-${options.os}-${options.cpu}`,
    version: options.version,
    description: `${options.productKey} executable for ${options.os}-${options.cpu}`,
    license: "MIT OR Apache-2.0",
    os: [options.os],
    cpu: [options.cpu],
    files: ["bin"],
    preferUnplugged: true,
  };
  writeFileSync(join(options.dest, "package.json"), `${JSON.stringify(manifest, null, 2)}\n`);
}

function requireExecutablePath(product: "collie" | "foxhound"): string {
  const manifestPath =
    process.env["GOODFETCH_TEST_TOOLS"] ?? join(REPO_ROOT, "target", "test-tools.json");
  if (existsSync(manifestPath)) {
    const tools = readJsonRecord(manifestPath);
    if (typeof tools[product] === "string" && existsSync(tools[product])) {
      return tools[product];
    }
  }
  const suffix = process.platform === "win32" ? ".exe" : "";
  const debugBin = join(REPO_ROOT, "target", "debug", `goodfetch-${product}${suffix}`);
  if (existsSync(debugBin)) {
    return debugBin;
  }
  throw new Error(
    `goodfetch-${product} executable not found; run \`just _test-tools --tool ${product}\``,
  );
}

function stageRelease(
  root: string,
  compiled: CompiledPackages,
  version: string,
  executables: { readonly collie: string; readonly foxhound: string },
  packTarballs: boolean,
): StagedRelease {
  const releaseDir = join(root, `release-${version}`);
  const packages: string[] = [];
  const tarballs: Record<string, string> = {};

  const clientDir = join(releaseDir, "collie-client");
  stageSdkPackage({
    packageFolder: "collie-client",
    compiledDist: compiled.collieClientDist,
    version,
    dest: clientDir,
  });
  packages.push(clientDir);

  for (const product of [
    {
      key: "collie" as const,
      executable: "goodfetch-collie",
      dist: compiled.collieDist,
      bin: executables.collie,
    },
    {
      key: "foxhound" as const,
      executable: "goodfetch-foxhound",
      dist: compiled.foxhoundDist,
      bin: executables.foxhound,
    },
  ]) {
    const optionalDeps: Record<string, string> = {};
    for (const [os, cpu] of PLATFORMS) {
      const pkgName = `@goodfetch/${product.key}-${os}-${cpu}`;
      optionalDeps[pkgName] = version;
      const platformDir = join(releaseDir, `${product.key}-${os}-${cpu}`);
      stagePlatformPackage({
        productKey: product.key,
        executable: product.executable,
        os,
        cpu,
        version,
        binarySource: product.bin,
        dest: platformDir,
      });
      packages.push(platformDir);
    }
    const productDir = join(releaseDir, product.key);
    stageSdkPackage({
      packageFolder: product.key,
      compiledDist: product.dist,
      version,
      optionalDependencies: optionalDeps,
      dest: productDir,
    });
    packages.push(productDir);
  }

  if (packTarballs) {
    const packDir = join(releaseDir, "tarballs");
    mkdirSync(packDir, { recursive: true });
    for (const [name, dir] of [
      ["@goodfetch/collie-client", clientDir],
      ["@goodfetch/foxhound", join(releaseDir, "foxhound")],
    ] as const) {
      const dest = mkdtempSync(join(packDir, "pack-"));
      execFileSync("pnpm", ["pack", "--pack-destination", dest], { cwd: dir, stdio: "pipe" });
      const [tarball] = readdirSync(dest);
      if (tarball === undefined) {
        throw new Error(`pnpm pack wrote no tarball for ${name}`);
      }
      tarballs[name] = join(dest, tarball);
    }
  }

  return { packages, tarballs };
}

function smolTomlDir(): string {
  return realpathSync(join(SDKS_TS, "collie-client", "node_modules", "smol-toml"));
}

interface HarnessFixture {
  readonly registry: Registry;
  readonly tarballs: Readonly<Record<string, string>>;
  readonly stagedDirs: readonly string[];
  readonly smokeScript: string;
  readonly attachScript: string;
  readonly dualAttachScript: string;
  readonly omitOptionalScript: string;
}

const test = base
  // oxlint-disable-next-line no-empty-pattern -- Vitest reads a fixture's dependencies from its first parameter, which must be a destructuring pattern.
  .extend("harness", { scope: "file" }, async ({}, { onCleanup }): Promise<HarnessFixture> => {
    const folder = mkdtempSync(join(tmpdir(), "goodfetch-foxhound-install-"));
    const registry = await startRegistry(join(folder, "registry"));
    onCleanup(async () => {
      await registry.close();
      rmSync(folder, { recursive: true, force: true });
    });

    const compiledDir = join(folder, "compiled");
    const compiled: CompiledPackages = {
      collieClientDist: join(compiledDir, "collie-client"),
      collieDist: join(compiledDir, "collie"),
      foxhoundDist: join(compiledDir, "foxhound"),
    };
    compilePackage("collie-client", compiled.collieClientDist);
    compilePackage("collie", compiled.collieDist);
    compilePackage("foxhound", compiled.foxhoundDist);

    const smolCopy = join(folder, "smol-toml");
    cpSync(smolTomlDir(), smolCopy, { recursive: true });
    const smolManifestPath = join(smolCopy, "package.json");
    const smolManifest = readJsonRecord(smolManifestPath);
    delete smolManifest["packageManager"];
    delete smolManifest["devEngines"];
    delete smolManifest["publishConfig"];
    writeFileSync(smolManifestPath, `${JSON.stringify(smolManifest, null, 2)}\n`);
    await registry.publish({ packages: [smolCopy], ageDays: 30 });

    const executables = {
      collie: requireExecutablePath("collie"),
      foxhound: requireExecutablePath("foxhound"),
    };
    const previous = stageRelease(folder, compiled, PREVIOUS, executables, false);
    await registry.publish({ packages: previous.packages, ageDays: 30 });

    const packed = stageRelease(folder, compiled, PACKED, executables, true);
    await registry.publish({ packages: packed.packages });

    const smokeScript = join(folder, "smoke.mjs");
    writeFileSync(
      smokeScript,
      [
        'import { strict as assert } from "node:assert";',
        'import { readFileSync } from "node:fs";',
        'import { createRequire } from "node:module";',
        'import { dirname, join } from "node:path";',
        'import { fileURLToPath } from "node:url";',
        "const [expected, ...packages] = process.argv.slice(2);",
        "for (const name of packages) {",
        "  const mod = await import(name);",
        '  if (name === "@goodfetch/collie") {',
        '    assert.equal(typeof mod.Collie?.connect, "function", "Collie.connect exported");',
        "  }",
        '  if (name === "@goodfetch/foxhound") {',
        '    assert.equal(typeof mod.Foxhound?.connect, "function", "Foxhound.connect exported");',
        '    assert.equal(typeof mod.Crawl, "function", "Crawl exported");',
        '    const testing = await import("@goodfetch/foxhound/testing");',
        '    assert.equal(typeof testing.TestEngine?.start, "function", "TestEngine.start exported");',
        '    const generated = await import("@goodfetch/foxhound/generated");',
        '    assert.equal(typeof generated.FOXHOUND_EXECUTABLE, "string", "generated subpath exported");',
        '    const mcpTools = await import("@goodfetch/foxhound/mcp-tools");',
        '    assert.equal(typeof mcpTools.FOXHOUND_MCP_TOOLS, "object", "FOXHOUND_MCP_TOOLS exported");',
        '    assert.equal(typeof mcpTools.foxhoundMcpTools, "function", "foxhoundMcpTools exported");',
        "  }",
        "  const resolved = import.meta.resolve(name);",
        '  const entry = resolved.startsWith("file:")',
        "    ? fileURLToPath(resolved)",
        "    : createRequire(import.meta.url).resolve(name);",
        '  const manifest = JSON.parse(readFileSync(join(dirname(entry), "..", "package.json"), "utf8"));',
        "  assert.equal(manifest.version, expected, `${name} version`);",
        "}",
        'process.stdout.write(`${packages.join(", ")} ${expected}\\n`);',
        "",
      ].join("\n"),
    );

    const attachScript = join(folder, "attach-foxhound.mjs");
    writeFileSync(
      attachScript,
      [
        'import { strict as assert } from "node:assert";',
        'import { Foxhound } from "@goodfetch/foxhound";',
        "const [home] = process.argv.slice(2);",
        ...attachedEnvLines(),
        "const foxhound = await Foxhound.connect({",
        '  engine: "attached",',
        "  env,",
        "});",
        "try {",
        "  const explained = await foxhound.explainSettings();",
        "  const info = foxhound.engine();",
        '  assert.equal(info.kind, "attached");',
        '  assert.equal(info.product, "foxhound");',
        '  assert.ok(Array.isArray(explained.files), "explainSettings returns files");',
        "  process.stdout.write(",
        "    JSON.stringify({ kind: info.kind, product: info.product }),",
        "  );",
        "} finally {",
        "  await foxhound.close();",
        "}",
        "",
      ].join("\n"),
    );

    const dualAttachScript = join(folder, "attach-both.mjs");
    writeFileSync(
      dualAttachScript,
      [
        'import { strict as assert } from "node:assert";',
        'import { Collie } from "@goodfetch/collie";',
        'import { Foxhound } from "@goodfetch/foxhound";',
        "const [home] = process.argv.slice(2);",
        ...attachedEnvLines(),
        'const collie = await Collie.connect({ engine: "attached", env });',
        "let collieProduct;",
        "try {",
        "  const info = collie.engine();",
        "  collieProduct = info.product;",
        '  assert.equal(info.kind, "attached");',
        "} finally {",
        "  await collie.close();",
        "}",
        'const foxhound = await Foxhound.connect({ engine: "attached", env });',
        "let foxhoundProduct;",
        "try {",
        "  const info = foxhound.engine();",
        "  foxhoundProduct = info.product;",
        '  assert.equal(info.kind, "attached");',
        "} finally {",
        "  await foxhound.close();",
        "}",
        "process.stdout.write(JSON.stringify({ collieProduct, foxhoundProduct }));",
        "",
      ].join("\n"),
    );

    const omitOptionalScript = join(folder, "omit-optional-foxhound.mjs");
    writeFileSync(
      omitOptionalScript,
      [
        'import { EngineNotFoundError, Foxhound } from "@goodfetch/foxhound";',
        "try {",
        '  await Foxhound.connect({ engine: "attached" });',
        "  process.exit(1);",
        "} catch (error) {",
        "  if (!(error instanceof EngineNotFoundError)) {",
        "    console.error(error);",
        "    process.exit(2);",
        "  }",
        "  process.stdout.write(JSON.stringify({ code: error.code, fix: error.fix }));",
        "}",
        "",
      ].join("\n"),
    );

    return {
      registry,
      tarballs: packed.tarballs,
      stagedDirs: packed.packages,
      smokeScript,
      attachScript,
      dualAttachScript,
      omitOptionalScript,
    };
  })
  // oxlint-disable-next-line no-empty-pattern -- Vitest reads a fixture's dependencies from its first parameter, which must be a destructuring pattern.
  .extend("folder", async ({}, { onCleanup }): Promise<string> => {
    const folder = mkdtempSync(join(tmpdir(), "goodfetch-foxhound-project-"));
    onCleanup(() => rmSync(folder, { recursive: true, force: true }));
    return folder;
  });

describe("packed @goodfetch/foxhound npm tarballs", { tags: ["registry"] }, () => {
  test("declare no install scripts across root and platform packages", ({ harness }) => {
    for (const dir of harness.stagedDirs) {
      const manifest = readJsonRecord(join(dir, "package.json"));
      expect(manifest["scripts"], `${String(manifest["name"])} has no scripts`).toBeUndefined();
    }
  });

  test.for(["@goodfetch/collie-client", "@goodfetch/foxhound"] as const)(
    "%s passes publint and @arethetypeswrong/cli",
    (name, { harness }) => {
      const tarball = harness.tarballs[name];
      if (tarball === undefined) {
        throw new Error(`missing packed tarball for ${name}`);
      }
      execFileSync("pnpm", ["exec", "publint", "--strict", tarball], {
        cwd: REPO_ROOT,
        stdio: "pipe",
      });
      execFileSync("pnpm", ["exec", "attw", tarball, "--profile", "esm-only"], {
        cwd: REPO_ROOT,
        stdio: "pipe",
      });
    },
  );
});

describe.each(MANAGERS)(
  "@goodfetch/foxhound installs packed with %s",
  { tags: ["registry"] },
  (manager) => {
    test("installs @goodfetch/foxhound into a path with a space and non-ASCII letter, runs smoke script, executable, and attached connection without downloading browsers", async ({
      harness,
      folder,
      processes,
    }) => {
      const project = await installPacked({
        manager,
        registry: harness.registry,
        folder,
        packages: ["@goodfetch/foxhound"],
        processes,
      });

      expect(project.folder).toMatch(/ café$/);
      expect(project.install).toMatchObject({ exit: { code: 0 } });
      expect(existsSync(join(folder, "home", ".cache", "goodfetch"))).toBe(false);

      const smoke = await project.runScript(harness.smokeScript, [PACKED, "@goodfetch/foxhound"]);
      expect(smoke).toMatchObject({
        exit: { code: 0 },
        stdout: `@goodfetch/foxhound ${PACKED}\n`,
      });

      const exe = await project.runExecutable("@goodfetch/foxhound", "goodfetch-foxhound", [
        "--version",
      ]);
      expect(exe.exit.code).toBe(0);
      expect(exe.stdout).toMatch(/^goodfetch-foxhound /);

      const goodfetchHome = join(folder, "goodfetch-home");
      mkdirSync(goodfetchHome, { recursive: true });
      const attached = await project.runScript(harness.attachScript, [goodfetchHome]);
      expect({ code: attached.exit.code, stderr: attached.stderr }).toEqual({
        code: 0,
        stderr: "",
      });
      expect(JSON.parse(attached.stdout)).toEqual({
        kind: "attached",
        product: "foxhound",
      });
    });

    test("without ADR 0030's exclusion snippet, the release-age gate holds @goodfetch/foxhound back", async ({
      harness,
      folder,
      processes,
    }) => {
      const project = await installPacked({
        manager,
        registry: harness.registry,
        folder,
        packages: ["@goodfetch/foxhound"],
        exclusion: false,
        processes,
      });

      expect(project.install).toMatchObject({ exit: { code: 0 } });
      const smoke = await project.runScript(harness.smokeScript, [PREVIOUS, "@goodfetch/foxhound"]);
      expect(smoke).toMatchObject({
        exit: { code: 0 },
        stdout: `@goodfetch/foxhound ${PREVIOUS}\n`,
      });
    });

    test("installs both Products in one environment, runs both executables, and connects both SDKs", async ({
      harness,
      folder,
      processes,
    }) => {
      const project = await installPacked({
        manager,
        registry: harness.registry,
        folder,
        packages: ["@goodfetch/collie", "@goodfetch/foxhound"],
        processes,
      });

      expect(project.install).toMatchObject({ exit: { code: 0 } });
      const smoke = await project.runScript(harness.smokeScript, [
        PACKED,
        "@goodfetch/collie",
        "@goodfetch/foxhound",
      ]);
      expect(smoke).toMatchObject({
        exit: { code: 0 },
        stdout: `@goodfetch/collie, @goodfetch/foxhound ${PACKED}\n`,
      });

      const collieExe = await project.runExecutable("@goodfetch/collie", "goodfetch-collie", [
        "--version",
      ]);
      expect(collieExe.exit.code).toBe(0);
      expect(collieExe.stdout).toMatch(/^goodfetch-collie /);

      const foxhoundExe = await project.runExecutable("@goodfetch/foxhound", "goodfetch-foxhound", [
        "--version",
      ]);
      expect(foxhoundExe.exit.code).toBe(0);
      expect(foxhoundExe.stdout).toMatch(/^goodfetch-foxhound /);

      const goodfetchHome = join(folder, "goodfetch-home");
      mkdirSync(goodfetchHome, { recursive: true });
      const dual = await project.runScript(harness.dualAttachScript, [goodfetchHome]);
      expect({ code: dual.exit.code, stderr: dual.stderr }).toEqual({
        code: 0,
        stderr: "",
      });
      expect(JSON.parse(dual.stdout)).toEqual({
        collieProduct: "collie",
        foxhoundProduct: "foxhound",
      });
    });
  },
);

describe("@goodfetch/foxhound installed with npm --omit=optional", { tags: ["registry"] }, () => {
  test("fails at first use with Goodfetch's error naming the fix", async ({
    harness,
    folder,
    processes,
  }) => {
    const project = await installPacked({
      manager: "npm",
      registry: harness.registry,
      folder,
      packages: ["@goodfetch/foxhound"],
      omitOptional: true,
      processes,
    });

    expect(project.install).toMatchObject({ exit: { code: 0 } });

    const exe = await project.runExecutable("@goodfetch/foxhound", "goodfetch-foxhound", [
      "--json",
    ]);
    expect(exe.exit.code).toBe(8);
    expect(JSON.parse(exe.stdout)).toMatchObject({
      error: {
        code: "engine_not_found",
        group: "unavailable",
        retryable: false,
        fix: expect.stringContaining("optional dependencies"),
      },
    });

    const script = await project.runScript(harness.omitOptionalScript, []);
    expect(script.exit.code).toBe(0);
    expect(JSON.parse(script.stdout)).toMatchObject({
      code: "engine_not_found",
      fix: expect.stringContaining("GOODFETCH_FOXHOUND_ENGINE_PATH"),
    });
  });
});
