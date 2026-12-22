import { createServer, type Server } from "node:http";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { afterEach, describe, expect, test } from "vitest";
import {
  checkTypeScriptSampleStatic,
  discoverWorkspaceGoodfetchPackages,
  DOCS_ONLINE_ORIGIN,
  DOCS_ORIGIN_PLACEHOLDER,
  materializeSample,
  readDocsManifest,
  resolveNodeToolLaunch,
  runTypeScriptSample,
  selectDocsSamples,
  writeRunnerCount,
} from "./docs-samples.ts";

const repoRoot = resolve(import.meta.dirname, "../../..");
const tempDirs: string[] = [];
const servers: Server[] = [];

function makeTempDir(): string {
  const dir = mkdtempSync(join(tmpdir(), "goodfetch-ts-docs-samples-"));
  tempDirs.push(dir);
  return dir;
}

async function startLocalOrigin(body: string): Promise<{ origin: string; hits: string[] }> {
  const hits: string[] = [];
  const server = createServer((req, res) => {
    hits.push(req.url ?? "/");
    res.writeHead(200, { "content-type": "text/plain" });
    res.end(body);
  });
  servers.push(server);
  await new Promise<void>((resolveReady) => {
    server.listen(0, "127.0.0.1", () => resolveReady());
  });
  const address = server.address();
  if (address === null || typeof address === "string") {
    throw new Error("expected an IP address from local HTTP server");
  }
  return { origin: `http://127.0.0.1:${address.port}`, hits };
}

afterEach(async () => {
  while (servers.length > 0) {
    const server = servers.pop();
    if (server !== undefined) {
      await new Promise<void>((resolveClose) => {
        server.close(() => resolveClose());
      });
    }
  }
  while (tempDirs.length > 0) {
    const dir = tempDirs.pop();
    if (dir !== undefined) {
      rmSync(dir, { recursive: true, force: true });
    }
  }
});

describe("docs-samples TypeScript runner", () => {
  test("runs a main-guarded fixture sample against a local origin, resolves @goodfetch/*, fails on mutation, and writes count", async () => {
    const { origin, hits } = await startLocalOrigin("hello-proving-ground");
    const dir = makeTempDir();
    const manifestDir = join(dir, "docs-samples");
    const sampleRel = "typescript/collie/docs/fixture/line_1.ts";
    const sampleAbs = join(manifestDir, sampleRel);
    mkdirSync(join(manifestDir, "typescript/collie/docs/fixture"), { recursive: true });
    writeFileSync(
      sampleAbs,
      [
        'import { strictEqual } from "node:assert";',
        'import { Collie } from "@goodfetch/collie";',
        "void Collie;",
        "if (import.meta.main) {",
        `  const res = await fetch("${DOCS_ORIGIN_PLACEHOLDER}/catalog");`,
        "  const text = await res.text();",
        '  strictEqual(text, "hello-proving-ground");',
        "  console.log(text);",
        "}",
        "",
      ].join("\n"),
    );
    const manifestPath = join(manifestDir, "manifest.json");
    writeFileSync(
      manifestPath,
      JSON.stringify({
        samples: [
          {
            page: "docs/fixture.md",
            rendering: "collie",
            line: 1,
            language: "ts",
            markers: [],
            runner: "vitest",
            product: "collie",
            check: "run",
            file: sampleRel,
            origin: [5],
          },
        ],
      }),
    );

    const manifest = readDocsManifest(manifestPath);
    const selected = selectDocsSamples(manifest, {
      runner: "vitest",
      product: "collie",
      check: "run",
    });
    expect(selected).toHaveLength(1);

    const result = await runTypeScriptSample(sampleAbs, {
      origin,
      repoRoot,
    });
    expect(result.stdout.trim()).toBe("hello-proving-ground");
    expect(hits).toEqual(["/catalog"]);

    const countPath = join(dir, "counts/vitest-collie.json");
    writeRunnerCount(countPath, {
      runner: "vitest",
      product: "collie",
      count: selected.length,
      run_id: "gate-test-run",
    });
    expect(JSON.parse(readFileSync(countPath, "utf8"))).toEqual({
      runner: "vitest",
      product: "collie",
      count: 1,
      run_id: "gate-test-run",
    });

    // Mutate expected output so the sample fails when output changes.
    writeFileSync(
      sampleAbs,
      [
        'import { strictEqual } from "node:assert";',
        "if (import.meta.main) {",
        `  const res = await fetch("${DOCS_ORIGIN_PLACEHOLDER}/catalog");`,
        "  const text = await res.text();",
        '  strictEqual(text, "different-expected-output");',
        "}",
        "",
      ].join("\n"),
    );
    await expect(
      runTypeScriptSample(sampleAbs, {
        origin,
        repoRoot,
      }),
    ).rejects.toThrow(/AssertionError|exited with/);
  });

  test("executes Vitest snippets with passWithNoTests=false and without clobbering outer reports", async () => {
    const dir = makeTempDir();
    const junitPath = join(repoRoot, "target/junit/vitest.xml");
    const caseLogPath = join(repoRoot, "target/case-logs/vitest.jsonl");
    const hadJunit = existsSync(junitPath);
    const hadCaseLog = existsSync(caseLogPath);
    const beforeJunit = hadJunit ? readFileSync(junitPath, "utf8") : undefined;
    const beforeCaseLog = hadCaseLog ? readFileSync(caseLogPath, "utf8") : undefined;

    const snippetPath = join(dir, "line_58.ts");
    writeFileSync(
      snippetPath,
      [
        'import { expect as assertThat, test } from "vitest";',
        'import { Collie } from "@goodfetch/collie";',
        'test("runs a real vitest assertion", () => {',
        "  assertThat(typeof Collie).toBe('function');",
        `  assertThat("${DOCS_ORIGIN_PLACEHOLDER}").toContain("127.0.0.1");`,
        "});",
        "",
      ].join("\n"),
    );

    const passed = await runTypeScriptSample(snippetPath, {
      origin: "http://127.0.0.1:43210",
      repoRoot,
    });
    expect(passed.stdout).toMatch(/1 passed/);
    const afterJunit = existsSync(junitPath) ? readFileSync(junitPath, "utf8") : undefined;
    const afterCaseLog = existsSync(caseLogPath) ? readFileSync(caseLogPath, "utf8") : undefined;
    expect(afterJunit).toBe(beforeJunit);
    // Sibling Vitest workers may concurrently append entries to the shared
    // outer case log during a parallel suite run, so verify the inner snippet
    // neither truncated/overwrote the outer log nor wrote its own test into it.
    expect((afterCaseLog ?? "").startsWith(beforeCaseLog ?? "")).toBe(true);
    expect(afterCaseLog ?? "").not.toContain("runs a real vitest assertion");

    // Mutated assertion must actually fail (never vacuously exit 0).
    writeFileSync(
      snippetPath,
      [
        'import { expect as assertThat, test } from "vitest";',
        'test("fails on mutated expectation", () => {',
        "  assertThat(1).toBe(2);",
        "});",
        "",
      ].join("\n"),
    );
    await expect(
      runTypeScriptSample(snippetPath, {
        origin: "http://127.0.0.1:43210",
        repoRoot,
      }),
    ).rejects.toThrow(/exited with/);
  });

  test("strips ambient GOODFETCH_* env vars and never injects GOODFETCH_DOCS_ORIGIN", async () => {
    const dir = makeTempDir();
    const samplePath = join(dir, "check-env.ts");
    writeFileSync(
      samplePath,
      [
        "const gf = Object.fromEntries(",
        '  Object.entries(process.env).filter(([k]) => k.startsWith("GOODFETCH_")),',
        ");",
        "console.log(JSON.stringify(gf));",
        "",
      ].join("\n"),
    );
    const prev = process.env["GOODFETCH_AMBIENT_LEAK"];
    process.env["GOODFETCH_AMBIENT_LEAK"] = "must-be-stripped";
    try {
      const result = await runTypeScriptSample(samplePath, {
        origin: "http://127.0.0.1:43210",
        repoRoot,
        env: { GOODFETCH_HOME: join(dir, "home") },
      });
      const seen: unknown = JSON.parse(result.stdout.trim());
      expect(seen).toEqual({ GOODFETCH_HOME: join(dir, "home") });
    } finally {
      if (prev === undefined) {
        delete process.env["GOODFETCH_AMBIENT_LEAK"];
      } else {
        process.env["GOODFETCH_AMBIENT_LEAK"] = prev;
      }
    }
  });

  test("materializeSample refuses online Proving ground origin", () => {
    const dir = makeTempDir();
    const bad = join(dir, "online.ts");
    writeFileSync(bad, `export const url = "${DOCS_ONLINE_ORIGIN}/catalog";\n`);
    expect(() => materializeSample(bad, join(dir, "out.ts"), "http://127.0.0.1:1")).toThrow(
      /online origin/,
    );
  });

  test("discoverWorkspaceGoodfetchPackages derives all @goodfetch/* packages dynamically from pnpm-workspace.yaml", () => {
    const packages = new Map(discoverWorkspaceGoodfetchPackages(repoRoot));
    expect(packages.get("collie")).toBe("sdks/typescript/collie");
    expect(packages.get("collie-client")).toBe("sdks/typescript/collie-client");
    expect(packages.get("foxhound")).toBe("sdks/typescript/foxhound");
    expect(packages.get("foxhound-ai-sdk")).toBe("adapters/foxhound/ai-sdk");
    expect(packages.get("foxhound-langchain")).toBe("adapters/foxhound/langchain");
    expect(packages.get("foxhound-mastra")).toBe("adapters/foxhound/mastra");
    expect(packages.get("collie-integrations-core")).toBe("integrations/collie/core");
    expect(packages.get("foxhound-integrations-core")).toBe("integrations/foxhound/core");
    expect(packages.has("collie-ai-sdk-lowest-version")).toBe(false);
  });

  test("checkTypeScriptSampleStatic accepts valid README no_run TS/TSX blocks and rejects broken syntax or online origins", async () => {
    const dir = makeTempDir();
    const validReadmeBlock = join(dir, "readme-no-run.ts");
    writeFileSync(
      validReadmeBlock,
      [
        'import { Collie } from "@goodfetch/collie";',
        'import { collieTools } from "@goodfetch/collie-ai-sdk";',
        'import { generateText } from "ai";',
        "await using collie = await Collie.connect();",
        'const tools = collieTools(collie, { profile: "browser" });',
        'const result = await generateText({ model, tools, prompt: "Read title." });',
        "",
      ].join("\n"),
    );
    await expect(
      checkTypeScriptSampleStatic(validReadmeBlock, { repoRoot }),
    ).resolves.toBeUndefined();

    const validTsx = join(dir, "snippet.tsx");
    writeFileSync(validTsx, 'export const badge = <span>{"ok"}</span>;\n');
    await expect(checkTypeScriptSampleStatic(validTsx, { repoRoot })).resolves.toBeUndefined();

    const brokenBlock = join(dir, "broken-no-run.ts");
    writeFileSync(brokenBlock, 'import { Collie } from "@goodfetch/collie";\nconst bad: = ;\n');
    await expect(checkTypeScriptSampleStatic(brokenBlock, { repoRoot })).rejects.toThrow(
      /failed static check/,
    );

    const onlineBlock = join(dir, "online-no-run.ts");
    writeFileSync(onlineBlock, `export const url = "${DOCS_ONLINE_ORIGIN}/catalog";\n`);
    await expect(checkTypeScriptSampleStatic(onlineBlock, { repoRoot })).rejects.toThrow(
      /online origin/,
    );
  });

  test("resolveNodeToolLaunch resolves vitest and oxlint package JS bins for direct Node execution", () => {
    const vitestLaunch = resolveNodeToolLaunch({ repoRoot, packageName: "vitest" });
    expect(vitestLaunch).toEqual({
      command: process.execPath,
      args: [resolve(repoRoot, "node_modules/vitest/vitest.mjs")],
    });

    const oxlintLaunch = resolveNodeToolLaunch({ repoRoot, packageName: "oxlint" });
    expect(oxlintLaunch).toEqual({
      command: process.execPath,
      args: [resolve(repoRoot, "node_modules/oxlint/bin/oxlint")],
    });

    // Supports packages whose `bin` field is a plain string as well as an object map.
    const dir = makeTempDir();
    const pkgDir = join(dir, "node_modules", "sample-cli");
    mkdirSync(pkgDir, { recursive: true });
    writeFileSync(
      join(pkgDir, "package.json"),
      JSON.stringify({ name: "sample-cli", bin: "./cli.mjs" }),
    );
    expect(
      resolveNodeToolLaunch({
        repoRoot: dir,
        packageName: "sample-cli",
        execPath: "/custom/node",
      }),
    ).toEqual({
      command: "/custom/node",
      args: [resolve(pkgDir, "cli.mjs")],
    });

    expect(() => resolveNodeToolLaunch({ repoRoot: dir, packageName: "missing-pkg" })).toThrow(
      /Missing package manifest/,
    );
  });
});
