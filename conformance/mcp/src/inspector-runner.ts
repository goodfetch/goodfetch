/**
 * Pinned MCP Inspector CLI runner (`@modelcontextprotocol/inspector@2.17.0`)
 * for boot smoke (stdio + Streamable HTTP), `--strict` on every Product MCP
 * profile, and `--verify --require-digests` on served skills (ADR 0070, #418).
 */
import { spawn } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

import { cleanCollieEnv, makeTraceHome, startCollieHttp } from "./matrix-runner.ts";

const currentDir = path.dirname(fileURLToPath(import.meta.url));
export const MCP_CONFORMANCE_DIR: string = path.resolve(currentDir, "..");
export const REPO_ROOT: string = path.resolve(MCP_CONFORMANCE_DIR, "../..");

export const PRODUCT_PROFILES: readonly string[] = ["browser", "agent", "run", "code", "full"];

export type InspectorPhase =
  | "boot-smoke-stdio"
  | "boot-smoke-http"
  | "strict-profile"
  | "verify-skills";

export class InspectorCheckError extends Error {
  readonly artifact: string;
  readonly phase: InspectorPhase;
  readonly exitCode: number;

  constructor(artifact: string, phase: InspectorPhase, exitCode: number, detail: string) {
    super(`[mcp-inspector / ${artifact} / ${phase}] exit ${exitCode}: ${detail}`);
    this.name = "InspectorCheckError";
    this.artifact = artifact;
    this.phase = phase;
    this.exitCode = exitCode;
  }
}

export interface InspectorRunOptions {
  /** Human-readable artifact label (e.g. `"goodfetch-collie"`, `"goodfetch-foxhound"`). */
  readonly label: string;
  /** Executable path to inspect. */
  readonly binary: string;
  /** Base arguments before transport/profile flags (default: `["mcp", "--attached"]`). */
  readonly baseArgs?: readonly string[];
  /** MCP profiles to verify with `--strict` (default: `PRODUCT_PROFILES`; pass `[]` to run default profile once without `--profile`). */
  readonly profiles?: readonly string[];
  /** Tool name to invoke during boot smoke `tools/call` (default: `"run_start"`). */
  readonly smokeToolName?: string;
  /** Whether to also run boot smoke over Streamable HTTP (default: `true`). */
  readonly includeHttp?: boolean;
}

export interface InspectorRunReport {
  readonly label: string;
  readonly stdioToolsCount: number;
  readonly httpToolsCount: number | undefined;
  readonly checkedProfiles: readonly string[];
  readonly verifiedSkillUris: readonly string[];
}

interface ExecResult {
  readonly code: number;
  readonly stdout: string;
  readonly stderr: string;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** Resolves the pinned `mcp-inspector` CLI binary inside `conformance/mcp/node_modules`. */
export function inspectorBinPath(): string {
  const ext = process.platform === "win32" ? ".cmd" : "";
  return path.join(MCP_CONFORMANCE_DIR, "node_modules", ".bin", `mcp-inspector${ext}`);
}

/** Resolves the commit's built binary for a Product (`goodfetch-collie` or `goodfetch-foxhound`). */
export function productBinaryPath(product: "collie" | "foxhound"): string {
  const targetDir = process.env["CARGO_TARGET_DIR"] ?? path.join(REPO_ROOT, "target");
  const ext = process.platform === "win32" ? ".exe" : "";
  const binName = product === "collie" ? "goodfetch-collie" : "goodfetch-foxhound";
  return path.join(targetDir, "debug", `${binName}${ext}`);
}

async function execInspector(
  inspectorArgs: readonly string[],
  env: Record<string, string>,
): Promise<ExecResult> {
  const bin = inspectorBinPath();
  return new Promise<ExecResult>((resolve, reject) => {
    const child = spawn(
      bin,
      ["--cli", "--format", "json", "--stored-auth-only", ...inspectorArgs],
      {
        cwd: REPO_ROOT,
        env,
        stdio: ["ignore", "pipe", "pipe"],
      },
    );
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

function parseJsonOutput(raw: string): Record<string, unknown> | undefined {
  const trimmed = raw.trim();
  if (!trimmed) {
    return undefined;
  }
  try {
    const parsed: unknown = JSON.parse(trimmed);
    return isRecord(parsed) ? parsed : undefined;
  } catch {
    return undefined;
  }
}

function extractResultRecord(
  obj: Record<string, unknown> | undefined,
): Record<string, unknown> | undefined {
  if (!obj) {
    return undefined;
  }
  return isRecord(obj["result"]) ? obj["result"] : obj;
}

function parseNdjsonObjects(raw: string): Record<string, unknown>[] {
  const out: Record<string, unknown>[] = [];
  for (const line of raw.split("\n")) {
    const trimmed = line.trim();
    if (!trimmed.startsWith("{")) {
      continue;
    }
    const obj = parseJsonOutput(trimmed);
    if (obj) {
      out.push(obj);
    }
  }
  return out;
}

/**
 * Runs the full MCP Inspector suite on an artifact:
 * 1. Boot smoke over stdio: `tools/list`, `tools/call`, `resources/list`
 * 2. Optional boot smoke over Streamable HTTP: `tools/list`, `tools/call`, `resources/list`
 * 3. `--strict` on `tools/list` for each configured profile
 * 4. `--verify --require-digests` on `skills/list` and each skill via `skills/get`
 */
export async function runInspectorSuite(options: InspectorRunOptions): Promise<InspectorRunReport> {
  const baseArgs = options.baseArgs ?? ["mcp", "--attached"];
  const profiles = options.profiles ?? PRODUCT_PROFILES;
  const smokeToolName = options.smokeToolName ?? "run_start";
  const includeHttp = options.includeHttp ?? true;

  if (!fs.existsSync(options.binary)) {
    throw new InspectorCheckError(
      options.label,
      "boot-smoke-stdio",
      127,
      `artifact binary not found: ${options.binary}`,
    );
  }

  const traceHome = makeTraceHome("goodfetch-mcp-inspector-");
  const childEnv = cleanCollieEnv(traceHome.home);

  try {
    // 1. Boot smoke over stdio: tools/list, tools/call, resources/list
    const stdioList = await execInspector(
      ["--method", "tools/list", "--", options.binary, ...baseArgs],
      childEnv,
    );
    if (stdioList.code !== 0) {
      throw new InspectorCheckError(
        options.label,
        "boot-smoke-stdio",
        stdioList.code,
        `tools/list failed:\n${stdioList.stderr || stdioList.stdout}`,
      );
    }
    const stdioListObj = extractResultRecord(parseJsonOutput(stdioList.stdout));
    const stdioTools = Array.isArray(stdioListObj?.["tools"]) ? stdioListObj["tools"] : undefined;
    if (!stdioTools || stdioTools.length === 0) {
      throw new InspectorCheckError(
        options.label,
        "boot-smoke-stdio",
        1,
        `tools/list returned no tools: ${stdioList.stdout.slice(0, 200)}`,
      );
    }

    const stdioCall = await execInspector(
      ["--method", "tools/call", "--tool-name", smokeToolName, "--", options.binary, ...baseArgs],
      childEnv,
    );
    if (stdioCall.code !== 0) {
      throw new InspectorCheckError(
        options.label,
        "boot-smoke-stdio",
        stdioCall.code,
        `tools/call (${smokeToolName}) failed:\n${stdioCall.stderr || stdioCall.stdout}`,
      );
    }
    const stdioCallObj = extractResultRecord(parseJsonOutput(stdioCall.stdout));
    if (stdioCallObj?.["isError"] === true) {
      throw new InspectorCheckError(
        options.label,
        "boot-smoke-stdio",
        1,
        `tools/call (${smokeToolName}) returned isError=true: ${stdioCall.stdout}`,
      );
    }

    const stdioResources = await execInspector(
      ["--method", "resources/list", "--", options.binary, ...baseArgs],
      childEnv,
    );
    if (stdioResources.code !== 0) {
      throw new InspectorCheckError(
        options.label,
        "boot-smoke-stdio",
        stdioResources.code,
        `resources/list failed:\n${stdioResources.stderr || stdioResources.stdout}`,
      );
    }

    // 2. Boot smoke over Streamable HTTP
    let httpToolsCount: number | undefined;
    if (includeHttp) {
      const srv = await startCollieHttp(options.binary, baseArgs);
      try {
        const httpBase = ["--transport", "http", "--header", `Authorization: Bearer ${srv.token}`];
        const httpList = await execInspector(
          [...httpBase, "--method", "tools/list", srv.address],
          childEnv,
        );
        if (httpList.code !== 0) {
          throw new InspectorCheckError(
            options.label,
            "boot-smoke-http",
            httpList.code,
            `HTTP tools/list failed:\n${httpList.stderr || httpList.stdout}`,
          );
        }
        const httpListObj = extractResultRecord(parseJsonOutput(httpList.stdout));
        const httpTools = Array.isArray(httpListObj?.["tools"]) ? httpListObj["tools"] : undefined;
        if (!httpTools || httpTools.length === 0) {
          throw new InspectorCheckError(
            options.label,
            "boot-smoke-http",
            1,
            `HTTP tools/list returned no tools: ${httpList.stdout.slice(0, 200)}`,
          );
        }
        httpToolsCount = httpTools.length;

        const httpCall = await execInspector(
          [...httpBase, "--method", "tools/call", "--tool-name", smokeToolName, srv.address],
          childEnv,
        );
        if (httpCall.code !== 0) {
          throw new InspectorCheckError(
            options.label,
            "boot-smoke-http",
            httpCall.code,
            `HTTP tools/call (${smokeToolName}) failed:\n${httpCall.stderr || httpCall.stdout}`,
          );
        }

        const httpResources = await execInspector(
          [...httpBase, "--method", "resources/list", srv.address],
          childEnv,
        );
        if (httpResources.code !== 0) {
          throw new InspectorCheckError(
            options.label,
            "boot-smoke-http",
            httpResources.code,
            `HTTP resources/list failed:\n${httpResources.stderr || httpResources.stdout}`,
          );
        }
      } finally {
        await srv.close();
      }
    }

    // 3. `--strict` on every profile (or default profile when `profiles` is empty)
    const checkedProfiles: string[] = [];
    if (profiles.length === 0) {
      const strictRes = await execInspector(
        ["--method", "tools/list", "--strict", "--", options.binary, ...baseArgs],
        childEnv,
      );
      if (strictRes.code !== 0) {
        throw new InspectorCheckError(
          options.label,
          "strict-profile",
          strictRes.code,
          `--strict failed:\n${strictRes.stderr || strictRes.stdout}`,
        );
      }
      checkedProfiles.push("default");
    } else {
      for (const profile of profiles) {
        const strictRes = await execInspector(
          [
            "--method",
            "tools/list",
            "--strict",
            "--",
            options.binary,
            ...baseArgs,
            "--profile",
            profile,
          ],
          childEnv,
        );
        if (strictRes.code !== 0) {
          throw new InspectorCheckError(
            options.label,
            "strict-profile",
            strictRes.code,
            `--strict failed on profile \`${profile}\`:\n${strictRes.stderr || strictRes.stdout}`,
          );
        }
        checkedProfiles.push(profile);
      }
    }

    // 4. `--verify --require-digests` on `skills/list` and each skill's `skills/get`
    const skillsList = await execInspector(
      [
        "--method",
        "skills/list",
        "--verify",
        "--require-digests",
        "--",
        options.binary,
        ...baseArgs,
      ],
      childEnv,
    );
    if (skillsList.code !== 0) {
      throw new InspectorCheckError(
        options.label,
        "verify-skills",
        skillsList.code,
        `skills/list --verify --require-digests failed:\n${skillsList.stderr || skillsList.stdout}`,
      );
    }

    const skillReports = parseNdjsonObjects(skillsList.stdout);
    const verifiedSkillUris: string[] = [];
    for (const report of skillReports) {
      if (report["ok"] !== true || report["outcome"] !== "verified") {
        throw new InspectorCheckError(
          options.label,
          "verify-skills",
          1,
          `skill failed verification: ${JSON.stringify(report)}`,
        );
      }
      const uri = report["uri"];
      if (typeof uri === "string") {
        const getRes = await execInspector(
          [
            "--method",
            "skills/get",
            "--uri",
            uri,
            "--verify",
            "--require-digests",
            "--",
            options.binary,
            ...baseArgs,
          ],
          childEnv,
        );
        if (getRes.code !== 0) {
          throw new InspectorCheckError(
            options.label,
            "verify-skills",
            getRes.code,
            `skills/get --uri ${uri} --verify --require-digests failed:\n${getRes.stderr || getRes.stdout}`,
          );
        }
        verifiedSkillUris.push(uri);
      }
    }

    if (verifiedSkillUris.length === 0) {
      throw new InspectorCheckError(
        options.label,
        "verify-skills",
        13,
        `skills/list returned no verified skills:\n${skillsList.stdout}`,
      );
    }

    return {
      label: options.label,
      stdioToolsCount: stdioTools.length,
      httpToolsCount,
      checkedProfiles,
      verifiedSkillUris,
    };
  } finally {
    traceHome.cleanup();
  }
}
