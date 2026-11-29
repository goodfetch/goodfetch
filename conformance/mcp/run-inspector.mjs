#!/usr/bin/env node
/**
 * CLI entrypoint for `just mcp-inspector <artifact>` (ADR 0070, ticket #418).
 *
 * Accepts:
 *   - `all` (default): inspects both `goodfetch-collie` and `goodfetch-foxhound`
 *   - `collie`: inspects `goodfetch-collie`
 *   - `foxhound`: inspects `goodfetch-foxhound`
 *   - `oci:<image>`: inspects a Linux OCI image via `docker`/`podman` (Linux only)
 *   - `archive:<path>`: unpacks a `.tar.xz`/`.tar.gz`/`.tgz`/`.zip` archive and inspects its Product binary
 *   - `npm:<path>`: inspects an unpacked npm package directory or `.tgz` tarball's bin entrypoint
 *   - `pypi:<path>`: inspects an installed console script, binary, or unpacked wheel directory
 *   - `<path>`: inspects an explicit executable path
 */
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import {
  FOXHOUND_PROFILES,
  PRODUCT_PROFILES,
  productBinaryPath,
  runInspectorSuite,
} from "./src/inspector-runner.ts";

function findExecutableInTree(root) {
  const candidates = ["goodfetch-collie", "goodfetch-foxhound"];
  const ext = process.platform === "win32" ? ".exe" : "";
  const queue = [root];
  while (queue.length > 0) {
    const dir = queue.shift();
    if (!dir) {
      continue;
    }
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
      const full = path.join(dir, entry.name);
      if (entry.isDirectory()) {
        queue.push(full);
      } else if (entry.isFile()) {
        for (const base of candidates) {
          if (entry.name === `${base}${ext}` || entry.name === base) {
            return full;
          }
        }
      }
    }
  }
  return undefined;
}

function detectContainerEngine() {
  for (const engine of ["docker", "podman"]) {
    try {
      execFileSync(engine, ["info"], { stdio: "ignore", timeout: 5_000 });
      return engine;
    } catch {
      // Try next container engine.
    }
  }
  throw new Error("no container engine (`docker` or `podman`) available for oci:<image>");
}

function resolveArtifactTarget(spec) {
  if (spec === "collie") {
    return [{ label: "goodfetch-collie", binary: productBinaryPath("collie") }];
  }
  if (spec === "foxhound") {
    return [{ label: "goodfetch-foxhound", binary: productBinaryPath("foxhound") }];
  }
  if (spec === "all") {
    return [
      { label: "goodfetch-collie", binary: productBinaryPath("collie") },
      { label: "goodfetch-foxhound", binary: productBinaryPath("foxhound") },
    ];
  }
  if (spec.startsWith("oci:")) {
    if (process.platform !== "linux") {
      throw new Error(`OCI image inspection (${spec}) is supported on Linux only (ADR 0070)`);
    }
    const image = spec.slice("oci:".length);
    if (!image) {
      throw new Error("oci:<image> requires a non-empty image reference");
    }
    const engine = detectContainerEngine();
    return [
      {
        label: spec,
        binary: engine,
        baseArgs: ["run", "--rm", "-i", image, "mcp", "--attached"],
        includeHttp: false,
      },
    ];
  }
  if (spec.startsWith("archive:")) {
    const archivePath = path.resolve(spec.slice("archive:".length));
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "goodfetch-mcp-insp-arch-"));
    if (archivePath.endsWith(".zip")) {
      execFileSync("unzip", ["-oq", archivePath, "-d", tmpDir], { stdio: "pipe" });
    } else {
      execFileSync("tar", ["-xf", archivePath, "-C", tmpDir], { stdio: "pipe" });
    }
    const found = findExecutableInTree(tmpDir);
    if (!found) {
      fs.rmSync(tmpDir, { recursive: true, force: true });
      throw new Error(`no Goodfetch Product executable found inside archive ${archivePath}`);
    }
    return [
      {
        label: `archive:${path.basename(archivePath)}`,
        binary: found,
        cleanup: () => fs.rmSync(tmpDir, { recursive: true, force: true }),
      },
    ];
  }
  if (spec.startsWith("npm:")) {
    const npmPath = path.resolve(spec.slice("npm:".length));
    let dir = npmPath;
    let cleanup;
    if (fs.statSync(npmPath).isFile()) {
      const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "goodfetch-mcp-insp-npm-"));
      execFileSync("tar", ["-xf", npmPath, "-C", tmpDir], { stdio: "pipe" });
      dir = path.join(tmpDir, "package");
      cleanup = () => fs.rmSync(tmpDir, { recursive: true, force: true });
    }
    const pkg = JSON.parse(fs.readFileSync(path.join(dir, "package.json"), "utf8"));
    const binEntry =
      typeof pkg.bin === "string"
        ? pkg.bin
        : typeof pkg.bin === "object" && pkg.bin !== null
          ? Object.values(pkg.bin)[0]
          : undefined;
    if (typeof binEntry !== "string") {
      cleanup?.();
      throw new Error(`npm package at ${npmPath} declares no bin entrypoint`);
    }
    return [
      {
        label: `npm:${pkg.name ?? path.basename(npmPath)}`,
        binary: path.resolve(dir, binEntry),
        cleanup,
      },
    ];
  }
  if (spec.startsWith("pypi:")) {
    const pypiPath = path.resolve(spec.slice("pypi:".length));
    if (fs.statSync(pypiPath).isFile() && !pypiPath.endsWith(".whl")) {
      return [{ label: `pypi:${path.basename(pypiPath)}`, binary: pypiPath }];
    }
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "goodfetch-mcp-insp-pypi-"));
    if (pypiPath.endsWith(".whl")) {
      execFileSync("unzip", ["-oq", pypiPath, "-d", tmpDir], { stdio: "pipe" });
      const found = findExecutableInTree(tmpDir);
      if (!found) {
        fs.rmSync(tmpDir, { recursive: true, force: true });
        throw new Error(`no Goodfetch Product executable found inside wheel ${pypiPath}`);
      }
      return [
        {
          label: `pypi:${path.basename(pypiPath)}`,
          binary: found,
          cleanup: () => fs.rmSync(tmpDir, { recursive: true, force: true }),
        },
      ];
    }
    fs.rmSync(tmpDir, { recursive: true, force: true });
    const found = findExecutableInTree(pypiPath);
    if (!found) {
      throw new Error(`no Goodfetch Product executable found in ${pypiPath}`);
    }
    return [{ label: `pypi:${path.basename(pypiPath)}`, binary: found }];
  }
  return [{ label: path.basename(spec), binary: path.resolve(spec) }];
}

async function main() {
  const artifact = process.argv[2] ?? "all";
  const targets = resolveArtifactTarget(artifact);

  for (const target of targets) {
    try {
      console.log(`\n=== [mcp-inspector] ${target.label} (${target.binary}) ===`);
      const isFoxhound =
        target.label.includes("foxhound") || path.basename(target.binary).includes("foxhound");
      const report = await runInspectorSuite({
        label: target.label,
        binary: target.binary,
        ...(target.baseArgs ? { baseArgs: target.baseArgs } : {}),
        ...(target.includeHttp === undefined ? {} : { includeHttp: target.includeHttp }),
        profiles: isFoxhound ? FOXHOUND_PROFILES : PRODUCT_PROFILES,
      });
      console.log(
        `[mcp-inspector] ${report.label} PASSED: stdio=${report.stdioToolsCount} tools, ` +
          `http=${report.httpToolsCount ?? "skipped"} tools, ` +
          `profiles=[${report.checkedProfiles.join(", ")}], ` +
          `verifiedSkills=${report.verifiedSkillUris.length}`,
      );
    } finally {
      target.cleanup?.();
    }
  }
}

main().catch((err) => {
  console.error(err instanceof Error ? err.message : String(err));
  process.exit(1);
});
