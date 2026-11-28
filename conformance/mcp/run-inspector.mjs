#!/usr/bin/env node
/**
 * CLI entrypoint for `just mcp-inspector <artifact>` (ADR 0070, ticket #418).
 *
 * Accepts:
 *   - `all` (default): inspects both `goodfetch-collie` and `goodfetch-foxhound`
 *   - `collie`: inspects `goodfetch-collie`
 *   - `foxhound`: inspects `goodfetch-foxhound`
 *   - `<path>`: inspects an explicit packaged binary/script path
 */
import path from "node:path";
import { PRODUCT_PROFILES, productBinaryPath, runInspectorSuite } from "./src/inspector-runner.ts";

async function main() {
  const artifact = process.argv[2] ?? "all";
  const targets =
    artifact === "all"
      ? [
          { label: "goodfetch-collie", binary: productBinaryPath("collie") },
          { label: "goodfetch-foxhound", binary: productBinaryPath("foxhound") },
        ]
      : artifact === "collie"
        ? [{ label: "goodfetch-collie", binary: productBinaryPath("collie") }]
        : artifact === "foxhound"
          ? [{ label: "goodfetch-foxhound", binary: productBinaryPath("foxhound") }]
          : [{ label: path.basename(artifact), binary: path.resolve(artifact) }];

  for (const target of targets) {
    console.log(`\n=== [mcp-inspector] ${target.label} (${target.binary}) ===`);
    const report = await runInspectorSuite({
      label: target.label,
      binary: target.binary,
      profiles: PRODUCT_PROFILES,
    });
    console.log(
      `[mcp-inspector] ${report.label} PASSED: stdio=${report.stdioToolsCount} tools, ` +
        `http=${report.httpToolsCount ?? "skipped"} tools, ` +
        `profiles=[${report.checkedProfiles.join(", ")}], ` +
        `verifiedSkills=${report.verifiedSkillUris.length}`,
    );
  }
}

main().catch((err) => {
  console.error(err instanceof Error ? err.message : String(err));
  process.exit(1);
});
