// Unit tests for `scripts/build-n8n.mts` and the 4 integration package manifests
// (`integrations/{collie,foxhound}/{n8n,activepieces}/package.json`, Pack C5 / CH-24).
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, test } from "vitest";
import { buildN8nPackage } from "../../../scripts/build-n8n.mts";

const REPO_ROOT = resolve(fileURLToPath(new URL("../../..", import.meta.url)));
const N8N_TSC_BIN = join(
  REPO_ROOT,
  "integrations",
  "collie",
  "n8n",
  "node_modules",
  "typescript",
  "bin",
  "tsc",
);

function readPackageJson(relativePath: string): Record<string, unknown> {
  const parsed: unknown = JSON.parse(readFileSync(join(REPO_ROOT, relativePath), "utf8"));
  if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
    throw new TypeError(`Expected object manifest at ${relativePath}`);
  }
  const out: Record<string, unknown> = {};
  for (const [key, value] of Object.entries(parsed)) {
    out[key] = value;
  }
  return out;
}

function asRecord(value: unknown): Record<string, unknown> | undefined {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    return undefined;
  }
  const out: Record<string, unknown> = {};
  for (const [key, entry] of Object.entries(value)) {
    out[key] = entry;
  }
  return out;
}

describe("scripts/build-n8n.mts", () => {
  test("compiles CJS output, copies credential and node SVGs, and writes dist/package.json", () => {
    const pkgDir = mkdtempSync(join(tmpdir(), "gf-build-n8n-"));
    try {
      mkdirSync(join(pkgDir, "credentials"), { recursive: true });
      mkdirSync(join(pkgDir, "nodes", "SampleNode"), { recursive: true });
      writeFileSync(
        join(pkgDir, "tsconfig.build.json"),
        JSON.stringify({
          compilerOptions: {
            target: "es2022",
            module: "commonjs",
            moduleResolution: "node",
            rootDir: ".",
            outDir: "dist",
            strict: true,
            declaration: true,
            noEmitOnError: true,
          },
          include: ["index.ts"],
        }),
        "utf8",
      );
      writeFileSync(join(pkgDir, "index.ts"), "export const answer: number = 42;\n", "utf8");
      writeFileSync(join(pkgDir, "credentials", "sample.svg"), "<svg/>\n", "utf8");
      writeFileSync(join(pkgDir, "nodes", "SampleNode", "sample.svg"), "<svg/>\n", "utf8");

      const result = buildN8nPackage(pkgDir, { tscBin: N8N_TSC_BIN });

      expect(existsSync(join(result.distDir, "index.js"))).toBe(true);
      expect(existsSync(join(result.distDir, "index.d.ts"))).toBe(true);
      expect(existsSync(join(result.distDir, "credentials", "sample.svg"))).toBe(true);
      expect(existsSync(join(result.distDir, "nodes", "SampleNode", "sample.svg"))).toBe(true);
      expect(readFileSync(result.distPackageJson, "utf8")).toBe('{"type":"commonjs"}\n');
      expect(result.copiedIcons).toHaveLength(2);
    } finally {
      rmSync(pkgDir, { recursive: true, force: true });
    }
  });

  test("fails closed when credential or node SVG assets are missing", () => {
    const pkgDir = mkdtempSync(join(tmpdir(), "gf-build-n8n-missing-"));
    try {
      mkdirSync(join(pkgDir, "credentials"), { recursive: true });
      mkdirSync(join(pkgDir, "nodes", "SampleNode"), { recursive: true });
      writeFileSync(
        join(pkgDir, "tsconfig.build.json"),
        JSON.stringify({
          compilerOptions: {
            target: "es2022",
            module: "commonjs",
            rootDir: ".",
            outDir: "dist",
            strict: true,
          },
          include: ["index.ts"],
        }),
        "utf8",
      );
      writeFileSync(join(pkgDir, "index.ts"), "export const ok = true;\n", "utf8");

      expect(() => buildN8nPackage(pkgDir, { tscBin: N8N_TSC_BIN })).toThrow(
        /No credential \.svg icons found/,
      );
    } finally {
      rmSync(pkgDir, { recursive: true, force: true });
    }
  });
});

describe("integration package manifests (CH-24)", () => {
  test.for(["integrations/collie/n8n/package.json", "integrations/foxhound/n8n/package.json"])(
    "%s uses scripts/build-n8n.mts and publishes dist/ exports",
    (manifestPath) => {
      const pkg = readPackageJson(manifestPath);
      const scripts = asRecord(pkg["scripts"]);
      const publishConfig = asRecord(pkg["publishConfig"]);
      const publishExports = asRecord(publishConfig?.["exports"]);
      const rootExport = asRecord(publishExports?.["."]);

      expect(scripts?.["build"]).toBe("node ../../../scripts/build-n8n.mts");
      expect(pkg["main"]).toBe("./dist/index.js");
      expect(pkg["types"]).toBe("./dist/index.d.ts");
      expect(rootExport).toEqual({
        types: "./dist/index.d.ts",
        default: "./dist/index.js",
      });
    },
  );

  test.for([
    "integrations/collie/activepieces/package.json",
    "integrations/foxhound/activepieces/package.json",
  ])("%s exports dist/ entrypoints", (manifestPath) => {
    const pkg = readPackageJson(manifestPath);
    const exportsField = asRecord(pkg["exports"]);
    const rootExport = asRecord(exportsField?.["."]);

    expect(pkg["main"]).toBe("./dist/index.js");
    expect(pkg["types"]).toBe("./dist/index.d.ts");
    expect(rootExport).toEqual({
      types: "./dist/index.d.ts",
      default: "./dist/index.js",
    });
  });
});
