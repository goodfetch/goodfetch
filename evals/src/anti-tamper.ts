// Anti-tamper immutable Evaluation harness extraction & parity verification
// (spec #4665, ticket #4718): extracts grading harness files from an immutable
// `git archive <ref>` snapshot (default `origin/main`) and fails closed on any
// modified, missing, or injected working-tree harness file.
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  existsSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join, posix, relative, resolve, sep } from "node:path";
import { EvalError } from "./errors.ts";

/** Default git reference for immutable release harness snapshots. */
export const DEFAULT_IMMUTABLE_HARNESS_REF = "origin/main";

/** Default repository subpath containing the grading harness source files. */
export const DEFAULT_HARNESS_SUBPATH = "evals/src";

/** Options for immutable harness extraction and parity checks. */
export interface ImmutableHarnessOptions {
  readonly repoRoot?: string | undefined;
  readonly ref?: string | undefined;
  readonly harnessSubpath?: string | undefined;
  /** Predicate choosing which relative paths belong to the grading harness. */
  readonly includeFile?: ((relativePosixPath: string) => boolean) | undefined;
}

/** Extracted immutable git-archive snapshot of the grading harness. */
export interface ImmutableHarnessSnapshot {
  readonly ref: string;
  readonly commitSha: string;
  readonly harnessSubpath: string;
  readonly extractDir: string;
  /** Map of repository-relative POSIX paths to lowercase SHA-256 hex digests. */
  readonly files: Readonly<Record<string, string>>;
  /** Aggregate SHA-256 digest of the canonical sorted `(path, sha256)` manifest. */
  readonly manifestSha256: string;
  /** Removes the temporary extraction directory. */
  readonly cleanup: () => void;
}

/** One discrepancy between the immutable snapshot and the working tree. */
export interface HarnessDiscrepancy {
  readonly path: string;
  readonly kind: "modified" | "missing_in_working_tree" | "extra_in_working_tree";
  readonly expectedSha256: string | null;
  readonly actualSha256: string | null;
}

/** Result of comparing working-tree harness files against the immutable archive. */
export interface HarnessParityReport {
  readonly passed: boolean;
  readonly ref: string;
  readonly commitSha: string;
  readonly manifestSha256: string;
  readonly discrepancies: readonly HarnessDiscrepancy[];
}

function defaultIncludeHarnessFile(relPosixPath: string): boolean {
  return relPosixPath.endsWith(".ts") && !relPosixPath.endsWith(".test.ts");
}

function toPosixPath(relPath: string): string {
  return relPath.split(sep).join(posix.sep);
}

function sha256File(filePath: string): string {
  return createHash("sha256").update(readFileSync(filePath)).digest("hex");
}

function computeManifestSha256(files: Readonly<Record<string, string>>): string {
  const hash = createHash("sha256");
  hash.update("goodfetch.harness_manifest.v1\0");
  for (const filePath of Object.keys(files).toSorted()) {
    hash.update(`${filePath}\0${files[filePath]}\n`);
  }
  return hash.digest("hex");
}

function hashDirectoryTree(
  rootDir: string,
  subpath: string,
  includeFile: (relPosixPath: string) => boolean,
): Record<string, string> {
  const baseDir = resolve(rootDir, subpath);
  if (!existsSync(baseDir)) {
    return {};
  }
  const result: Record<string, string> = {};
  const stack: string[] = [baseDir];
  while (stack.length > 0) {
    const current = stack.pop();
    if (current === undefined) {
      continue;
    }
    const entries = readdirSync(current).toSorted();
    for (const entry of entries) {
      const fullPath = join(current, entry);
      const stats = statSync(fullPath);
      if (stats.isDirectory()) {
        stack.push(fullPath);
      } else if (stats.isFile()) {
        const relPosix = toPosixPath(relative(rootDir, fullPath));
        if (includeFile(relPosix)) {
          result[relPosix] = sha256File(fullPath);
        }
      }
    }
  }
  return result;
}

function resolveRepoRoot(explicitRoot?: string): string {
  if (explicitRoot !== undefined) {
    return resolve(explicitRoot);
  }
  return execFileSync("git", ["rev-parse", "--show-toplevel"], {
    encoding: "utf8",
    stdio: ["ignore", "pipe", "pipe"],
  }).trim();
}

function resolveCommitSha(repoRoot: string, ref: string): string {
  try {
    return execFileSync("git", ["rev-parse", "--verify", `${ref}^{commit}`], {
      cwd: repoRoot,
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
    }).trim();
  } catch (error) {
    throw new EvalError(
      "harness_tampered",
      `cannot resolve immutable harness ref "${ref}" in ${repoRoot}`,
      { cause: error },
    );
  }
}

/**
 * Extracts the Evaluation harness subpath from an immutable `git archive <ref>`
 * snapshot into a fresh temporary directory and hashes every grading file.
 */
export function extractImmutableHarness(
  options: ImmutableHarnessOptions = {},
): ImmutableHarnessSnapshot {
  const repoRoot = resolveRepoRoot(options.repoRoot);
  const ref = options.ref ?? DEFAULT_IMMUTABLE_HARNESS_REF;
  const harnessSubpath = options.harnessSubpath ?? DEFAULT_HARNESS_SUBPATH;
  const includeFile = options.includeFile ?? defaultIncludeHarnessFile;
  const commitSha = resolveCommitSha(repoRoot, ref);

  const extractDir = mkdtempSync(join(tmpdir(), "goodfetch-eval-harness-"));
  const tarPath = join(extractDir, ".harness.tar");
  try {
    const archiveBytes = execFileSync(
      "git",
      ["archive", "--format=tar", commitSha, "--", harnessSubpath],
      {
        cwd: repoRoot,
        maxBuffer: 64 * 1024 * 1024,
        stdio: ["ignore", "pipe", "pipe"],
      },
    );
    writeFileSync(tarPath, archiveBytes);
    execFileSync("tar", ["-xf", tarPath, "-C", extractDir], {
      stdio: ["ignore", "pipe", "pipe"],
    });
    rmSync(tarPath, { force: true });

    const files = hashDirectoryTree(extractDir, harnessSubpath, includeFile);
    if (Object.keys(files).length === 0) {
      throw new EvalError(
        "harness_tampered",
        `immutable archive for ${ref} (${commitSha}) produced zero harness files under ${harnessSubpath}`,
      );
    }
    const manifestSha256 = computeManifestSha256(files);
    return {
      ref,
      commitSha,
      harnessSubpath,
      extractDir,
      files,
      manifestSha256,
      cleanup: () => {
        rmSync(extractDir, { recursive: true, force: true });
      },
    };
  } catch (error) {
    rmSync(extractDir, { recursive: true, force: true });
    if (error instanceof EvalError) {
      throw error;
    }
    throw new EvalError(
      "harness_tampered",
      `failed to extract immutable harness from git archive ${ref} (${commitSha})`,
      { cause: error },
    );
  }
}

/**
 * Compares the working-tree grading harness against the immutable `git archive`
 * snapshot and reports every modified, missing, or extra file.
 */
export function verifyHarnessParity(options: ImmutableHarnessOptions = {}): HarnessParityReport {
  const repoRoot = resolveRepoRoot(options.repoRoot);
  const harnessSubpath = options.harnessSubpath ?? DEFAULT_HARNESS_SUBPATH;
  const includeFile = options.includeFile ?? defaultIncludeHarnessFile;
  const snapshot = extractImmutableHarness({
    repoRoot,
    ref: options.ref,
    harnessSubpath,
    includeFile,
  });
  try {
    const workingFiles = hashDirectoryTree(repoRoot, harnessSubpath, includeFile);
    const allPaths = new Set([...Object.keys(snapshot.files), ...Object.keys(workingFiles)]);
    const discrepancies: HarnessDiscrepancy[] = [];

    for (const filePath of [...allPaths].toSorted()) {
      const expected = snapshot.files[filePath] ?? null;
      const actual = workingFiles[filePath] ?? null;
      if (expected !== null && actual === null) {
        discrepancies.push({
          path: filePath,
          kind: "missing_in_working_tree",
          expectedSha256: expected,
          actualSha256: null,
        });
      } else if (expected === null && actual !== null) {
        discrepancies.push({
          path: filePath,
          kind: "extra_in_working_tree",
          expectedSha256: null,
          actualSha256: actual,
        });
      } else if (expected !== actual) {
        discrepancies.push({
          path: filePath,
          kind: "modified",
          expectedSha256: expected,
          actualSha256: actual,
        });
      }
    }

    return {
      passed: discrepancies.length === 0,
      ref: snapshot.ref,
      commitSha: snapshot.commitSha,
      manifestSha256: snapshot.manifestSha256,
      discrepancies,
    };
  } finally {
    snapshot.cleanup();
  }
}

/**
 * Fails closed with `EvalError("harness_tampered")` if the working-tree harness
 * deviates from the immutable `git archive <ref>` snapshot.
 */
export function assertImmutableHarnessParity(
  options: ImmutableHarnessOptions = {},
): HarnessParityReport {
  const report = verifyHarnessParity(options);
  if (!report.passed) {
    const summary = report.discrepancies.map((item) => `${item.kind}:${item.path}`).join(", ");
    throw new EvalError(
      "harness_tampered",
      `working-tree harness differs from immutable ${report.ref} (${report.commitSha}): ${summary}`,
    );
  }
  return report;
}

/**
 * Extracts an immutable `git archive <ref>` harness snapshot, verifies
 * working-tree parity fail-closed, runs `fn` against the extracted immutable
 * snapshot, and cleans up the temporary directory in `finally`.
 */
export async function runWithImmutableHarness<T>(
  options: ImmutableHarnessOptions,
  fn: (snapshot: ImmutableHarnessSnapshot) => Promise<T>,
): Promise<T> {
  assertImmutableHarnessParity(options);
  const snapshot = extractImmutableHarness(options);
  try {
    return await fn(snapshot);
  } finally {
    snapshot.cleanup();
  }
}
