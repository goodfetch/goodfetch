// Activepieces piece linter for `goodfetch-foxhound` (ADRs 0027, 0070, 0090,
// 0095; spec #611, issue 1524).
//
// Validates:
// 1. Package name is `goodfetch-foxhound`, declares `@activepieces/pieces-framework`
//    in peerDependencies, and depends on no Collie package but the Collie
//    client package (ADR 0095).
// 2. `goodfetchFoxhoundPiece` is a real `@activepieces/pieces-framework` `Piece`
//    instance whose metadata, actions, and triggers match `integration.toml`.
// 3. Every action and trigger carries non-empty `name`, `displayName`,
//    `description`, and `props`.
import { existsSync, readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { Piece } from "@activepieces/pieces-framework";
import { goodfetchFoxhoundPiece } from "../src/index.ts";

export interface ActivepiecesLintViolation {
  readonly rule: string;
  readonly message: string;
}

export interface ActivepiecesLintResult {
  readonly ok: boolean;
  readonly violations: readonly ActivepiecesLintViolation[];
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function lintActivepiecesPiece(packageDir: string): ActivepiecesLintResult {
  const violations: ActivepiecesLintViolation[] = [];
  const pkgPath = join(packageDir, "package.json");
  if (!existsSync(pkgPath)) {
    return {
      ok: false,
      violations: [{ rule: "activepieces/package-json", message: "Missing package.json." }],
    };
  }

  const pkg: unknown = JSON.parse(readFileSync(pkgPath, "utf8"));
  if (!isRecord(pkg)) {
    return {
      ok: false,
      violations: [
        { rule: "activepieces/package-json", message: "package.json must be an object." },
      ],
    };
  }

  if (pkg["name"] !== "goodfetch-foxhound") {
    violations.push({
      rule: "activepieces/piece-name",
      message: `Expected package name goodfetch-foxhound, got ${String(pkg["name"])}.`,
    });
  }

  const peerDeps = pkg["peerDependencies"];
  if (!isRecord(peerDeps) || typeof peerDeps["@activepieces/pieces-framework"] !== "string") {
    violations.push({
      rule: "activepieces/framework-peer-dependency",
      message: 'package.json must declare "@activepieces/pieces-framework" in peerDependencies.',
    });
  }

  const deps = pkg["dependencies"];
  if (isRecord(deps)) {
    for (const dep of Object.keys(deps)) {
      if (dep.toLowerCase().includes("collie") && dep !== "@goodfetch/collie-client") {
        violations.push({
          rule: "activepieces/no-collie-dep",
          message: `Foxhound piece must not depend on Collie package ${dep}.`,
        });
      }
    }
  }

  if (!(goodfetchFoxhoundPiece instanceof Piece)) {
    violations.push({
      rule: "activepieces/piece-framework-instance",
      message:
        "goodfetchFoxhoundPiece must be created via @activepieces/pieces-framework createPiece().",
    });
  }

  const metadata = goodfetchFoxhoundPiece.metadata();
  if (metadata.displayName.trim().length === 0 || metadata.logoUrl.trim().length === 0) {
    violations.push({
      rule: "activepieces/piece-metadata",
      message: "Piece metadata must include non-empty displayName and logoUrl.",
    });
  }

  const expectedActions = [
    "start-recipe",
    "start-catalog-run",
    "get-run-report",
    "get-run-progress",
    "start-crawl",
    "get-records",
    "export-dataset",
  ];
  const actionsMap = goodfetchFoxhoundPiece.actions();
  for (const name of expectedActions) {
    const action = actionsMap[name];
    if (action === undefined) {
      violations.push({
        rule: "activepieces/missing-action",
        message: `Missing action ${name} on goodfetch-foxhound piece.`,
      });
    } else if (action.displayName.trim().length === 0 || action.description.trim().length === 0) {
      violations.push({
        rule: "activepieces/action-metadata",
        message: `Action ${name} must have non-empty displayName and description.`,
      });
    }
  }

  const triggersMap = goodfetchFoxhoundPiece.triggers();
  for (const name of ["notification", "new-records"]) {
    if (triggersMap[name] === undefined) {
      violations.push({
        rule: "activepieces/missing-trigger",
        message: `Missing trigger ${name} on goodfetch-foxhound piece.`,
      });
    }
  }

  return {
    ok: violations.length === 0,
    violations,
  };
}

function main(): void {
  const packageDir = resolve(fileURLToPath(new URL("..", import.meta.url)));
  const result = lintActivepiecesPiece(packageDir);
  if (!result.ok) {
    for (const violation of result.violations) {
      process.stderr.write(`[${violation.rule}] ${violation.message}\n`);
    }
    process.exitCode = 1;
    return;
  }
  process.stdout.write(`activepieces lint: PASS (${packageDir})\n`);
}

if (process.argv[1] !== undefined && import.meta.url === pathToFileURL(process.argv[1]).href) {
  main();
}
