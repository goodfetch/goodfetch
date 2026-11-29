import { createServer, type Server } from "node:http";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { afterEach, describe, expect, test } from "vitest";
import {
  DOCS_ORIGIN_PLACEHOLDER,
  readDocsManifest,
  runTypeScriptSample,
  selectDocsSamples,
  writeRunnerCount,
} from "./docs-samples.ts";

const repoRoot = resolve(import.meta.dirname, "../..");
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
  test("runs a main-guarded fixture sample against a local origin, fails when expected output changes, and writes its count", async () => {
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
            origin: [3],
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
      workDir: join(dir, "work"),
      repoRoot,
    });
    expect(result.stdout.trim()).toBe("hello-proving-ground");
    expect(hits).toEqual(["/catalog"]);

    const countPath = join(dir, "counts/vitest-collie.json");
    writeRunnerCount(countPath, {
      runner: "vitest",
      product: "collie",
      count: selected.length,
    });
    expect(JSON.parse(readFileSync(countPath, "utf8"))).toEqual({
      runner: "vitest",
      product: "collie",
      count: 1,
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
        workDir: join(dir, "work-fail"),
        repoRoot,
      }),
    ).rejects.toThrow(/AssertionError|exited with/);
  });
});
