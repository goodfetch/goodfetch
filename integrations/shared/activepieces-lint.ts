import { existsSync, readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import {
  readIntegrationManifest,
  type IntegrationManifest,
} from "@goodfetch/test-support/integration-manifest";
import { isRecord } from "./errors.ts";

export interface ActivepiecesLintViolation {
  readonly rule: string;
  readonly message: string;
}

export interface ActivepiecesLintResult {
  readonly ok: boolean;
  readonly violations: readonly ActivepiecesLintViolation[];
}

interface PieceMember {
  readonly displayName: string;
  readonly description: string;
}

interface Piece {
  metadata(): { readonly displayName: string; readonly logoUrl: string };
  actions(): Readonly<Record<string, PieceMember>>;
  triggers(): Readonly<Record<string, PieceMember>>;
}

function lintMembers(
  kind: "action" | "trigger",
  packageName: string,
  expected: ReadonlySet<string>,
  actual: Readonly<Record<string, PieceMember>>,
): ActivepiecesLintViolation[] {
  const violations: ActivepiecesLintViolation[] = [];
  for (const name of expected) {
    if (!Object.hasOwn(actual, name)) {
      violations.push({
        rule: `activepieces/missing-${kind}`,
        message: `Missing ${kind} ${name} on ${packageName} piece.`,
      });
    }
  }
  for (const [name, member] of Object.entries(actual)) {
    if (!expected.has(name)) {
      violations.push({
        rule: `activepieces/unexpected-${kind}`,
        message: `${packageName} exports ${kind} ${name} absent from integration.toml.`,
      });
    }
    if (member.displayName.trim().length === 0 || member.description.trim().length === 0) {
      violations.push({
        rule: `activepieces/${kind}-metadata`,
        message: `${kind} ${name} must have non-empty displayName and description.`,
      });
    }
  }
  return violations;
}

export function lintPiece(
  packageDir: string,
  product: "Collie" | "Foxhound",
  piece: Piece | undefined,
): ActivepiecesLintResult {
  const packageName = `goodfetch-${product.toLowerCase()}`;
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

  if (pkg["name"] !== packageName) {
    violations.push({
      rule: "activepieces/piece-name",
      message: `Expected package name ${packageName}, got ${String(pkg["name"])}.`,
    });
  }

  const peerDeps = pkg["peerDependencies"];
  if (!isRecord(peerDeps) || typeof peerDeps["@activepieces/pieces-framework"] !== "string") {
    violations.push({
      rule: "activepieces/framework-peer-dependency",
      message: 'package.json must declare "@activepieces/pieces-framework" in peerDependencies.',
    });
  }

  const other = product === "Collie" ? "Foxhound" : "Collie";
  const deps = pkg["dependencies"];
  if (isRecord(deps)) {
    for (const dep of Object.keys(deps)) {
      // Both Products build on the Collie client (ADR 0095).
      if (dep !== "@goodfetch/collie-client" && dep.toLowerCase().includes(other.toLowerCase())) {
        violations.push({
          rule: `activepieces/no-${other.toLowerCase()}-dep`,
          message: `${product} piece must not depend on ${other} package ${dep}.`,
        });
      }
    }
  }

  if (!piece) {
    violations.push({
      rule: "activepieces/piece-framework-instance",
      message: `goodfetch${product}Piece must be created via @activepieces/pieces-framework createPiece().`,
    });
    return { ok: false, violations };
  }

  const metadata = piece.metadata();
  if (metadata.displayName.trim().length === 0 || metadata.logoUrl.trim().length === 0) {
    violations.push({
      rule: "activepieces/piece-metadata",
      message: "Piece metadata must include non-empty displayName and logoUrl.",
    });
  }

  let manifest: IntegrationManifest;
  try {
    manifest = readIntegrationManifest(packageDir);
  } catch (error) {
    violations.push({ rule: "activepieces/integration-manifest", message: String(error) });
    return { ok: false, violations };
  }

  violations.push(
    ...lintMembers("action", packageName, manifest.actions, piece.actions()),
    ...lintMembers("trigger", packageName, manifest.triggers, piece.triggers()),
  );
  return { ok: violations.length === 0, violations };
}

export function runActivepiecesLint(
  script: string,
  lint: (packageDir: string) => ActivepiecesLintResult,
): void {
  if (process.argv[1] === undefined || script !== pathToFileURL(process.argv[1]).href) {
    return;
  }
  const packageDir = resolve(fileURLToPath(new URL("..", script)));
  const result = lint(packageDir);
  if (!result.ok) {
    for (const violation of result.violations) {
      process.stderr.write(`[${violation.rule}] ${violation.message}\n`);
    }
    process.exitCode = 1;
    return;
  }
  process.stdout.write(`activepieces lint: PASS (${packageDir})\n`);
}
