// MCP Inspector CLI integration tests (ADR 0070, ticket #418):
// verifies boot smoke (stdio + Streamable HTTP against the Proving ground),
// `--strict` on all profiles, and `--verify --require-digests` on skills for
// both Products' commit executables (`goodfetch-collie` and `goodfetch-foxhound`),
// plus clean and failing fixture servers and `run-inspector.mjs` CLI checks.
import { spawn } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { provingGroundObservations, taskStartUrl, test, toolPath } from "@goodfetch/test-support";
import { describe, expect } from "vitest";
import {
  FOXHOUND_PROFILES,
  InspectorCheckError,
  PRODUCT_PROFILES,
  REPO_ROOT,
  runInspectorSuite,
} from "../src/inspector-runner.ts";

const INSPECTOR_SEED = 418;
const RUN_INSPECTOR = path.join(REPO_ROOT, "conformance/mcp/run-inspector.mjs");

function writeFixtureScript(
  mode:
    | "clean"
    | "boot-fail"
    | "strict-fail"
    | "strict-profile-fail"
    | "missing-digest"
    | "http-error",
): {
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
      : `import http from "node:http";
import readline from "node:readline";
const MODE = ${JSON.stringify(mode)};
const SKILL_URI = "goodfetch://skills/fixture-skill/SKILL.md";
const SKILL_TEXT = ${JSON.stringify(skillText)};
const SKILL_DIGEST = ${JSON.stringify(digest)};
const SKILL_SIZE = ${JSON.stringify(size)};

const profileIdx = process.argv.indexOf("--profile");
const activeProfile = profileIdx >= 0 ? process.argv[profileIdx + 1] : undefined;
const isHttp = process.argv.includes("--http");

const badToolDef = {
  name: "bad_schema_tool",
  description: "Tool with bare boolean subschema that fails --strict with error severity",
  inputSchema: {
    type: "object",
    properties: {
      broken: true,
    },
  },
};
const cleanToolDef = {
  name: "ping_fixture",
  description: "Clean fixture tool",
  inputSchema: { type: "object", properties: {} },
};
const toolDef =
  MODE === "strict-fail" || (MODE === "strict-profile-fail" && activeProfile === "bad-profile")
    ? badToolDef
    : cleanToolDef;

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

function handleRequest(req, viaHttp) {
  switch (req.method) {
    case "initialize":
      return {
        result: {
          protocolVersion: "2025-11-25",
          capabilities: {
            tools: {},
            resources: {},
            extensions: { "io.modelcontextprotocol/skills": {} },
          },
          serverInfo: { name: "inspector-fixture", version: "1.0.0" },
        },
      };
    case "tools/list":
      return { result: { tools: [toolDef] } };
    case "tools/call":
      if (viaHttp && MODE === "http-error") {
        return { result: { isError: true, content: [{ type: "text", text: "http tool failed" }] } };
      }
      return { result: { content: [{ type: "text", text: JSON.stringify({ ok: true }) }] } };
    case "resources/list":
      return { result: { resources: [{ uri: SKILL_URI, name: "fixture-skill", mimeType: "text/markdown", size: SKILL_SIZE }] } };
    case "resources/read":
      return { result: { contents: [{ uri: SKILL_URI, mimeType: "text/markdown", text: SKILL_TEXT }] } };
    case "skills/list":
      return { result: { skills: [skillDef] } };
    case "skills/get":
      return { result: { skill: skillDef } };
    default:
      return { error: { code: -32601, message: "not found" } };
  }
}

if (isHttp) {
  const token = "fixture-http-token";
  const server = http.createServer((req, res) => {
    if (req.method === "GET" || req.method === "DELETE") {
      res.writeHead(200);
      res.end();
      return;
    }
    let body = "";
    req.on("data", (chunk) => { body += chunk.toString("utf8"); });
    req.on("end", () => {
      const parsed = JSON.parse(body);
      if (parsed.id === undefined) {
        res.writeHead(202);
        res.end();
        return;
      }
      const outcome = handleRequest(parsed, true);
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ jsonrpc: "2.0", id: parsed.id, ...outcome }));
    });
  });
  server.listen(0, "127.0.0.1", () => {
    const addr = server.address();
    process.stdout.write(JSON.stringify({ address: \`http://127.0.0.1:\${addr.port}/mcp\`, token }) + "\\n");
  });
} else {
  const rl = readline.createInterface({ input: process.stdin });
  rl.on("line", (line) => {
    if (!line.trim()) return;
    const req = JSON.parse(line);
    if (req.id === undefined) return;
    const outcome = handleRequest(req, false);
    process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id: req.id, ...outcome }) + "\\n");
  });
}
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

function runInspectorCli(
  args: readonly string[],
): Promise<{ readonly code: number; readonly stdout: string; readonly stderr: string }> {
  return new Promise((resolve, reject) => {
    const child = spawn(process.execPath, [RUN_INSPECTOR, ...args], {
      cwd: REPO_ROOT,
      stdio: ["ignore", "pipe", "pipe"],
    });
    let stdout = "";
    let stderr = "";
    child.stdout.on("data", (chunk: Buffer) => {
      stdout += chunk.toString("utf8");
    });
    child.stderr.on("data", (chunk: Buffer) => {
      stderr += chunk.toString("utf8");
    });
    child.on("error", reject);
    child.once("exit", (code) => {
      resolve({ code: code ?? 1, stdout, stderr });
    });
  });
}

describe("MCP Inspector CLI runs (#418)", { tags: ["hermetic"] }, () => {
  test.override("provingGroundSeed", INSPECTOR_SEED);

  test("real commit artifact: goodfetch-collie passes boot smoke (with Proving ground), --strict on all profiles, and --verify --require-digests", async ({
    provingGround,
    testEnv,
  }) => {
    const url = await taskStartUrl(provingGround, "catalog/2");
    const resolve = Object.fromEntries(
      Object.entries(provingGround.resolve).map(([host, addr]) => [host, [addr]]),
    );
    const report = await runInspectorSuite({
      label: "goodfetch-collie",
      binary: toolPath(testEnv.tools, "collie"),
      profiles: PRODUCT_PROFILES,
      provingGround: {
        url,
        resolve,
        privateRanges: Object.keys(provingGround.resolve),
        countObservations: async () =>
          (await provingGroundObservations(provingGround)).requests.length,
      },
    });
    expect(report.stdioToolsCount).toBeGreaterThan(0);
    expect(report.httpToolsCount).toBeGreaterThan(0);
    expect(report.provingGroundVisited).toBe(true);
    expect(report.checkedProfiles).toEqual(PRODUCT_PROFILES);
    expect(report.verifiedSkillUris.length).toBeGreaterThan(0);
  });

  // Covers: story:11-1134, mcp-profile:crawl, mcp-profile:data
  test("real commit artifact: goodfetch-foxhound passes boot smoke (with Proving ground), --strict on all profiles, and --verify --require-digests", async ({
    provingGround,
    testEnv,
  }) => {
    const url = await taskStartUrl(provingGround, "catalog/2");
    const resolve = Object.fromEntries(
      Object.entries(provingGround.resolve).map(([host, addr]) => [host, [addr]]),
    );
    const report = await runInspectorSuite({
      label: "goodfetch-foxhound",
      binary: toolPath(testEnv.tools, "foxhound"),
      profiles: FOXHOUND_PROFILES,
      provingGround: {
        url,
        resolve,
        privateRanges: Object.keys(provingGround.resolve),
        countObservations: async () =>
          (await provingGroundObservations(provingGround)).requests.length,
      },
    });
    expect(report.stdioToolsCount).toBeGreaterThan(0);
    expect(report.httpToolsCount).toBeGreaterThan(0);
    expect(report.provingGroundVisited).toBe(true);
    expect(report.checkedProfiles).toEqual(FOXHOUND_PROFILES);
    expect(report.verifiedSkillUris.length).toBeGreaterThan(0);
  });

  test("clean fixture passes boot smoke (stdio + HTTP), --strict, and --verify --require-digests", async () => {
    const fixture = writeFixtureScript("clean");
    try {
      const report = await runInspectorSuite({
        label: "clean-fixture",
        binary: process.execPath,
        baseArgs: [fixture.scriptPath],
        profiles: ["clean-profile"],
        smokeToolName: "ping_fixture",
        includeHttp: true,
      });
      expect(report.stdioToolsCount).toBe(1);
      expect(report.httpToolsCount).toBe(1);
      expect(report.checkedProfiles).toEqual(["clean-profile"]);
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

  test("fixture returning isError=true on HTTP boot smoke fails boot-smoke-http", async () => {
    const fixture = writeFixtureScript("http-error");
    try {
      await expect(
        runInspectorSuite({
          label: "http-error-fixture",
          binary: process.execPath,
          baseArgs: [fixture.scriptPath],
          profiles: [],
          smokeToolName: "ping_fixture",
          includeHttp: true,
        }),
      ).rejects.toSatisfy(
        (err: unknown) => err instanceof InspectorCheckError && err.phase === "boot-smoke-http",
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

  test("named --profile failing --strict fails strict-profile with exit 6", async () => {
    const fixture = writeFixtureScript("strict-profile-fail");
    try {
      await expect(
        runInspectorSuite({
          label: "strict-named-profile-fixture",
          binary: process.execPath,
          baseArgs: [fixture.scriptPath],
          profiles: ["good-profile", "bad-profile"],
          smokeToolName: "ping_fixture",
          includeHttp: false,
        }),
      ).rejects.toSatisfy(
        (err: unknown) =>
          err instanceof InspectorCheckError &&
          err.phase === "strict-profile" &&
          err.exitCode === 6 &&
          err.message.includes("bad-profile"),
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

  test("run-inspector.mjs CLI rejects missing artifact path and empty oci: spec", async () => {
    const missing = await runInspectorCli(["/nonexistent/goodfetch-missing-binary"]);
    expect(missing.code).not.toBe(0);
    expect(missing.stderr).toContain("artifact binary not found");

    const badOci = await runInspectorCli(["oci:"]);
    expect(badOci.code).not.toBe(0);
    expect(badOci.stderr).toMatch(/oci:|Linux only/);
  });
});
