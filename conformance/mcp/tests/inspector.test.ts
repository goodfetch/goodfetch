// MCP Inspector CLI integration tests (ADR 0070, ticket #418):
// verifies boot smoke (stdio + Streamable HTTP), `--strict` on all profiles,
// and `--verify --require-digests` on skills for both Products' commit
// executables (`goodfetch-collie` and `goodfetch-foxhound`), plus clean and
// failing fixture servers proving each check catches the failure it exists for.
import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { describe, expect, test } from "vitest";
import {
  InspectorCheckError,
  PRODUCT_PROFILES,
  productBinaryPath,
  runInspectorSuite,
} from "../src/inspector-runner.ts";

function writeFixtureScript(mode: "clean" | "boot-fail" | "strict-fail" | "missing-digest"): {
  dir: string;
  scriptPath: string;
  cleanup: () => void;
} {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), `goodfetch-mcp-insp-fix-${mode}-`));
  const scriptPath = path.join(dir, "fixture-server.mjs");

  const skillText = [
    "---",
    "name: fixture-skill",
    "description: A fixture skill for MCP Inspector verification.",
    "---",
    "",
    "# Fixture Skill",
    "",
    "Verified by MCP Inspector.",
    "",
  ].join("\n");
  const digest = `sha256:${crypto.createHash("sha256").update(skillText, "utf8").digest("hex")}`;
  const size = Buffer.byteLength(skillText, "utf8");

  const source =
    mode === "boot-fail"
      ? `process.stderr.write("fatal boot failure\\n"); process.exit(2);\n`
      : `import readline from "node:readline";
const MODE = ${JSON.stringify(mode)};
const SKILL_URI = "goodfetch://skills/fixture-skill/SKILL.md";
const SKILL_TEXT = ${JSON.stringify(skillText)};
const SKILL_DIGEST = ${JSON.stringify(digest)};
const SKILL_SIZE = ${JSON.stringify(size)};

const toolDef = MODE === "strict-fail"
  ? {
      name: "bad_schema_tool",
      description: "Tool with bare boolean subschema that fails --strict with error severity",
      inputSchema: {
        type: "object",
        properties: {
          broken: true,
        },
      },
    }
  : {
      name: "ping_fixture",
      description: "Clean fixture tool",
      inputSchema: { type: "object", properties: {} },
    };

const skillDef = MODE === "missing-digest"
  ? {
      uri: SKILL_URI,
      frontmatter: { name: "fixture-skill", description: "A fixture skill for MCP Inspector verification." },
      resources: "dynamic",
    }
  : {
      uri: SKILL_URI,
      frontmatter: { name: "fixture-skill", description: "A fixture skill for MCP Inspector verification." },
      resources: [{ uri: SKILL_URI, digest: SKILL_DIGEST, size: SKILL_SIZE }],
    };

const rl = readline.createInterface({ input: process.stdin });
rl.on("line", (line) => {
  if (!line.trim()) return;
  const req = JSON.parse(line);
  if (req.id === undefined) return;
  const reply = (result) => process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id: req.id, result }) + "\\n");
  switch (req.method) {
    case "initialize":
      reply({
        protocolVersion: "2025-11-25",
        capabilities: {
          tools: {},
          resources: {},
          extensions: { "io.modelcontextprotocol/skills": {} },
        },
        serverInfo: { name: "inspector-fixture", version: "1.0.0" },
      });
      break;
    case "tools/list":
      reply({ tools: [toolDef] });
      break;
    case "tools/call":
      reply({ content: [{ type: "text", text: JSON.stringify({ ok: true }) }] });
      break;
    case "resources/list":
      reply({ resources: [{ uri: SKILL_URI, name: "fixture-skill", mimeType: "text/markdown", size: SKILL_SIZE }] });
      break;
    case "resources/read":
      reply({ contents: [{ uri: SKILL_URI, mimeType: "text/markdown", text: SKILL_TEXT }] });
      break;
    case "skills/list":
      reply({ skills: [skillDef] });
      break;
    case "skills/get":
      reply({ skill: skillDef });
      break;
    default:
      process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id: req.id, error: { code: -32601, message: "not found" } }) + "\\n");
  }
});
`;

  fs.writeFileSync(scriptPath, source, "utf8");
  return {
    dir,
    scriptPath,
    cleanup: () => {
      fs.rmSync(dir, { recursive: true, force: true });
    },
  };
}

describe("MCP Inspector CLI runs (#418)", () => {
  test("real commit artifact: goodfetch-collie passes boot smoke, --strict on all profiles, and --verify --require-digests", async () => {
    const report = await runInspectorSuite({
      label: "goodfetch-collie",
      binary: productBinaryPath("collie"),
      profiles: PRODUCT_PROFILES,
    });
    expect(report.stdioToolsCount).toBeGreaterThan(0);
    expect(report.httpToolsCount).toBeGreaterThan(0);
    expect(report.checkedProfiles).toEqual(PRODUCT_PROFILES);
    expect(report.verifiedSkillUris.length).toBeGreaterThan(0);
  });

  test("real commit artifact: goodfetch-foxhound passes boot smoke, --strict on all profiles, and --verify --require-digests", async () => {
    const report = await runInspectorSuite({
      label: "goodfetch-foxhound",
      binary: productBinaryPath("foxhound"),
      profiles: PRODUCT_PROFILES,
    });
    expect(report.stdioToolsCount).toBeGreaterThan(0);
    expect(report.httpToolsCount).toBeGreaterThan(0);
    expect(report.checkedProfiles).toEqual(PRODUCT_PROFILES);
    expect(report.verifiedSkillUris.length).toBeGreaterThan(0);
  });

  test("clean fixture passes boot smoke, --strict, and --verify --require-digests", async () => {
    const fixture = writeFixtureScript("clean");
    try {
      const report = await runInspectorSuite({
        label: "clean-fixture",
        binary: process.execPath,
        baseArgs: [fixture.scriptPath],
        profiles: [],
        smokeToolName: "ping_fixture",
        includeHttp: false,
      });
      expect(report.stdioToolsCount).toBe(1);
      expect(report.checkedProfiles).toEqual(["default"]);
      expect(report.verifiedSkillUris).toEqual(["goodfetch://skills/fixture-skill/SKILL.md"]);
    } finally {
      fixture.cleanup();
    }
  });

  test("fixture that fails to boot fails the recipe", async () => {
    const fixture = writeFixtureScript("boot-fail");
    try {
      await expect(
        runInspectorSuite({
          label: "boot-fail-fixture",
          binary: process.execPath,
          baseArgs: [fixture.scriptPath],
          profiles: [],
          smokeToolName: "ping_fixture",
          includeHttp: false,
        }),
      ).rejects.toSatisfy(
        (err: unknown) => err instanceof InspectorCheckError && err.phase === "boot-smoke-stdio",
      );
    } finally {
      fixture.cleanup();
    }
  });

  test("fixture profile that fails --strict fails the recipe with exit 6", async () => {
    const fixture = writeFixtureScript("strict-fail");
    try {
      await expect(
        runInspectorSuite({
          label: "strict-fail-fixture",
          binary: process.execPath,
          baseArgs: [fixture.scriptPath],
          profiles: [],
          smokeToolName: "bad_schema_tool",
          includeHttp: false,
        }),
      ).rejects.toSatisfy(
        (err: unknown) =>
          err instanceof InspectorCheckError &&
          err.phase === "strict-profile" &&
          err.exitCode === 6,
      );
    } finally {
      fixture.cleanup();
    }
  });

  test("fixture skill with missing digest fails --verify --require-digests with exit 9", async () => {
    const fixture = writeFixtureScript("missing-digest");
    try {
      await expect(
        runInspectorSuite({
          label: "missing-digest-fixture",
          binary: process.execPath,
          baseArgs: [fixture.scriptPath],
          profiles: [],
          smokeToolName: "ping_fixture",
          includeHttp: false,
        }),
      ).rejects.toSatisfy(
        (err: unknown) =>
          err instanceof InspectorCheckError && err.phase === "verify-skills" && err.exitCode === 9,
      );
    } finally {
      fixture.cleanup();
    }
  });
});
