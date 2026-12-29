// Covers: story:12-60 (ADRs 0024, 0068, 0090, 0095).
// Compiles and packs `@goodfetch/collie-live-view` and
// `@goodfetch/collie-live-view-react` as published tarballs at a Product
// version, then validates each with `publint --strict` and
// `@arethetypeswrong/cli` (`--profile esm-only`).
import { execFileSync } from "node:child_process";
import { cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, test } from "vitest";

const REPO_ROOT = fileURLToPath(new URL("../../../..", import.meta.url));
const SDKS_TS = join(REPO_ROOT, "sdks", "typescript");
const PRODUCT_VERSION = "0.1.0";

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function stageAndPack(
  packageFolder: string,
  stageRoot: string,
): { readonly dir: string; readonly tarball: string } {
  const sourceDir = join(SDKS_TS, packageFolder);
  const pkgDir = join(stageRoot, packageFolder);
  const distDir = join(pkgDir, "dist");
  mkdirSync(distDir, { recursive: true });

  execFileSync(
    "pnpm",
    [
      "exec",
      "tsc",
      "-p",
      join(sourceDir, "tsconfig.json"),
      "--noEmit",
      "false",
      "--emitDeclarationOnly",
      "false",
      "--rewriteRelativeImportExtensions",
      "true",
      "--rootDir",
      join(sourceDir, "src"),
      "--outDir",
      distDir,
    ],
    { cwd: REPO_ROOT, stdio: "pipe" },
  );

  const parsed: unknown = JSON.parse(readFileSync(join(sourceDir, "package.json"), "utf8"));
  if (!isRecord(parsed)) {
    throw new Error(`Expected JSON object in ${packageFolder}/package.json`);
  }
  const raw: Record<string, unknown> = { ...parsed };
  delete raw["private"];
  delete raw["scripts"];
  delete raw["devDependencies"];
  raw["version"] = PRODUCT_VERSION;
  raw["exports"] = {
    ".": {
      types: "./dist/index.d.ts",
      default: "./dist/index.js",
    },
  };
  raw["files"] = ["dist", "README.md"];

  const deps = raw["dependencies"];
  if (isRecord(deps) && "@goodfetch/collie-live-view" in deps) {
    deps["@goodfetch/collie-live-view"] = PRODUCT_VERSION;
  }

  writeFileSync(join(pkgDir, "package.json"), `${JSON.stringify(raw, null, 2)}\n`);
  const readmePath = join(sourceDir, "README.md");
  try {
    cpSync(readmePath, join(pkgDir, "README.md"));
  } catch {
    // README is checked separately; keep staging resilient while writing.
  }

  const packedOut = execFileSync("npm", ["pack", "--pack-destination", stageRoot], {
    cwd: pkgDir,
    encoding: "utf8",
    stdio: ["ignore", "pipe", "pipe"],
  }).trim();
  const tarballName = packedOut.split(/\r?\n/).at(-1);
  if (tarballName === undefined || tarballName === "") {
    throw new Error(`npm pack returned no tarball name for ${packageFolder}`);
  }
  return { dir: pkgDir, tarball: join(stageRoot, tarballName) };
}

describe("Live view npm packaging", { tags: ["hermetic"] }, () => {
  test(
    "both @goodfetch/collie-live-view and @goodfetch/collie-live-view-react build and pass publint and attw",
    { tags: ["story:12-60"] },
    () => {
      const stageRoot = mkdtempSync(join(tmpdir(), "goodfetch-live-view-pack-"));
      try {
        for (const folder of ["collie-live-view", "collie-live-view-react"]) {
          const { tarball } = stageAndPack(folder, stageRoot);
          expect(tarball.endsWith(".tgz")).toBe(true);
          execFileSync("pnpm", ["exec", "publint", "--strict", tarball], {
            cwd: REPO_ROOT,
            stdio: "pipe",
          });
          execFileSync("pnpm", ["exec", "attw", tarball, "--profile", "esm-only"], {
            cwd: REPO_ROOT,
            stdio: "pipe",
          });
        }
      } finally {
        rmSync(stageRoot, { recursive: true, force: true });
      }
    },
  );
});
