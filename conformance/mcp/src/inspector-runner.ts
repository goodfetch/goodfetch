/**
 * Pinned MCP Inspector CLI runner (`@modelcontextprotocol/inspector@2.17.0`)
 * for boot smoke (stdio + Streamable HTTP), `--strict` on every Product MCP
 * profile, and `--verify --require-digests` on served skills (ADR 0070, #418).
 */
import { spawn } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

import {
  type ProvingGroundTarget,
  cleanCollieEnv,
  makeTraceHome,
  startCollieHttp,
} from "./matrix-runner.ts";

const currentDir = path.dirname(fileURLToPath(import.meta.url));
export const MCP_CONFORMANCE_DIR: string = path.resolve(currentDir, "..");
export const REPO_ROOT: string = path.resolve(MCP_CONFORMANCE_DIR, "../..");

export const PRODUCT_PROFILES: readonly string[] = ["browser", "agent", "run", "code", "full"];

export const FOXHOUND_PROFILES: readonly string[] = [
  "crawl",
  "data",
  "browser",
  "agent",
  "run",
  "code",
  "full",
];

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
  /** Optional tool arguments passed via `--tool-arg` to `tools/call`. */
  readonly smokeToolArgs?: Readonly<Record<string, unknown>> | undefined;
  /** Optional local Proving ground exercised during boot smoke (ADR 0070). */
  readonly provingGround?: ProvingGroundTarget | undefined;
  /** Whether to also run boot smoke over Streamable HTTP (default: `true`). */
  readonly includeHttp?: boolean;
}

export interface InspectorRunReport {
  readonly label: string;
  readonly stdioToolsCount: number;
  readonly httpToolsCount: number | undefined;
  readonly provingGroundVisited: boolean;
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

export interface InspectorLaunch {
  readonly command: string;
  readonly args: readonly string[];
}

export interface InspectorLaunchOptions {
  readonly conformanceDir?: string | undefined;
  readonly execPath?: string | undefined;
}

/**
 * Resolves the pinned `mcp-inspector` CLI launcher entrypoint inside
 * `conformance/mcp/node_modules`. Resolving the package's Node `bin` entrypoint
 * lets {@link inspectorLaunch} run it directly with `process.execPath`,
 * avoiding Windows Node 24/26 `spawn EINVAL` on `.cmd` shims (CVE-2024-27980)
 * and `cmd.exe` quoting hazards on JSON `--tool-arg` flags.
 */
export function inspectorBinPath(conformanceDir: string = MCP_CONFORMANCE_DIR): string {
  const pkgDir = path.join(conformanceDir, "node_modules", "@modelcontextprotocol", "inspector");
  const pkgJsonPath = path.join(pkgDir, "package.json");
  if (!fs.existsSync(pkgJsonPath)) {
    throw new Error(`Missing package manifest for @modelcontextprotocol/inspector: ${pkgJsonPath}`);
  }
  const parsed: unknown = JSON.parse(fs.readFileSync(pkgJsonPath, "utf8"));
  const bin = isRecord(parsed) ? parsed["bin"] : undefined;
  const rel =
    typeof bin === "string"
      ? bin
      : isRecord(bin) && typeof bin["mcp-inspector"] === "string"
        ? bin["mcp-inspector"]
        : undefined;
  if (rel === undefined || rel.length === 0) {
    throw new Error(
      `Package @modelcontextprotocol/inspector (${pkgJsonPath}) has no "mcp-inspector" bin entry`,
    );
  }
  return path.resolve(pkgDir, rel);
}

/** Builds the `spawn` command + prefix args for `mcp-inspector`. */
export function inspectorLaunch(options: InspectorLaunchOptions = {}): InspectorLaunch {
  const conformanceDir = options.conformanceDir ?? MCP_CONFORMANCE_DIR;
  const execPath = options.execPath ?? process.execPath;
  return { command: execPath, args: [inspectorBinPath(conformanceDir)] };
}

/** Resolves the commit's built binary for a Product (`GOODFETCH_TEST_TOOLS` first). */
export function productBinaryPath(product: "collie" | "foxhound"): string {
  const manifestPath = process.env["GOODFETCH_TEST_TOOLS"];
  if (manifestPath && fs.existsSync(manifestPath)) {
    const manifest = parseJsonOutput(fs.readFileSync(manifestPath, "utf8"));
    const value = manifest?.[product];
    if (typeof value === "string" && value.length > 0) {
      return value;
    }
  }
  const targetDir = process.env["CARGO_TARGET_DIR"] ?? path.join(REPO_ROOT, "target");
  const ext = process.platform === "win32" ? ".exe" : "";
  const binName = product === "collie" ? "goodfetch-collie" : "goodfetch-foxhound";
  const profile = process.env["CI"] ? "ci-test" : "debug";
  const candidate = path.join(targetDir, profile, `${binName}${ext}`);
  if (fs.existsSync(candidate)) {
    return candidate;
  }
  return path.join(targetDir, "debug", `${binName}${ext}`);
}

function buildToolArgFlags(args: Readonly<Record<string, unknown>> | undefined): string[] {
  if (!args) {
    return [];
  }
  const out: string[] = [];
  for (const [key, value] of Object.entries(args)) {
    const serialized = typeof value === "string" ? value : JSON.stringify(value);
    out.push("--tool-arg", `${key}=${serialized}`);
  }
  return out;
}

function extractToolStructured(
  result: Record<string, unknown> | undefined,
): Record<string, unknown> | undefined {
  if (!result) {
    return undefined;
  }
  if (isRecord(result["structuredContent"])) {
    return result["structuredContent"];
  }
  const content = result["content"];
  if (Array.isArray(content) && content.length > 0) {
    const first: unknown = content[0];
    if (isRecord(first) && typeof first["text"] === "string") {
      return parseJsonOutput(first["text"]);
    }
  }
  return undefined;
}

async function exerciseProvingGroundOverHttp(
  label: string,
  address: string,
  token: string,
  provingGround: ProvingGroundTarget,
): Promise<void> {
  let sessionId: string | undefined;
  let nextId = 1;
  const post = async (
    payload: Record<string, unknown>,
  ): Promise<Record<string, unknown> | undefined> => {
    const headers: Record<string, string> = {
      "content-type": "application/json",
      accept: "application/json, text/event-stream",
      authorization: `Bearer ${token}`,
    };
    if (sessionId) {
      headers["mcp-session-id"] = sessionId;
    }
    const res = await fetch(address, {
      method: "POST",
      headers,
      body: JSON.stringify(payload),
    });
    const returnedSession = res.headers.get("mcp-session-id");
    if (returnedSession) {
      sessionId = returnedSession;
    }
    const text = await res.text();
    if (!res.ok) {
      throw new InspectorCheckError(
        label,
        "boot-smoke-http",
        1,
        `Proving ground HTTP POST failed (${res.status}): ${text}`,
      );
    }
    const trimmed = text.trim();
    if (!trimmed) {
      return undefined;
    }
    if (trimmed.startsWith("{")) {
      return parseJsonOutput(trimmed);
    }
    const dataLine = trimmed
      .split("\n")
      .map((l) => l.trim())
      .find((l) => l.startsWith("data:") && l.slice("data:".length).trim().startsWith("{"));
    return dataLine ? parseJsonOutput(dataLine.slice("data:".length).trim()) : undefined;
  };

  const callTool = async (
    name: string,
    args: Record<string, unknown>,
  ): Promise<Record<string, unknown>> => {
    const id = nextId;
    nextId += 1;
    const msg = await post({
      jsonrpc: "2.0",
      id,
      method: "tools/call",
      params: { name, arguments: args },
    });
    const result = extractResultRecord(msg);
    if (!result || result["isError"] === true) {
      throw new InspectorCheckError(
        label,
        "boot-smoke-http",
        1,
        `Proving ground tool \`${name}\` failed: ${JSON.stringify(msg)}`,
      );
    }
    const structured = extractToolStructured(result);
    if (!structured) {
      throw new InspectorCheckError(
        label,
        "boot-smoke-http",
        1,
        `Proving ground tool \`${name}\` returned no structured payload: ${JSON.stringify(result)}`,
      );
    }
    return structured;
  };

  await post({
    jsonrpc: "2.0",
    id: nextId++,
    method: "initialize",
    params: {
      protocolVersion: "2025-11-25",
      capabilities: {},
      clientInfo: { name: "goodfetch-mcp-inspector-pg", version: "1.0.0" },
    },
  });
  await post({ jsonrpc: "2.0", method: "notifications/initialized" });

  const obsBefore = await provingGround.countObservations();
  const started = await callTool("run_start", {
    settings: { network: { resolve: provingGround.resolve } },
  });
  const runId = started["run_id"];
  if (typeof runId !== "string" || runId.length === 0) {
    throw new InspectorCheckError(
      label,
      "boot-smoke-http",
      1,
      `Proving ground run_start returned no run_id: ${JSON.stringify(started)}`,
    );
  }
  let bodyError: unknown;
  let finishError: unknown;
  try {
    const sess = await callTool("run_new_session", { run_id: runId });
    const sessId = sess["session_id"];
    if (typeof sessId !== "string" || sessId.length === 0) {
      throw new InspectorCheckError(
        label,
        "boot-smoke-http",
        1,
        `Proving ground run_new_session returned no session_id: ${JSON.stringify(sess)}`,
      );
    }
    const page = await callTool("session_new_page", { session_id: sessId });
    const pageId = page["page_id"];
    if (typeof pageId !== "string" || pageId.length === 0) {
      throw new InspectorCheckError(
        label,
        "boot-smoke-http",
        1,
        `Proving ground session_new_page returned no page_id: ${JSON.stringify(page)}`,
      );
    }
    await callTool("page_goto", { page_id: pageId, url: provingGround.url });
    const obsAfter = await provingGround.countObservations();
    if (obsAfter <= obsBefore) {
      throw new InspectorCheckError(
        label,
        "boot-smoke-http",
        1,
        `Proving ground recorded no request during boot smoke (before=${obsBefore}, after=${obsAfter})`,
      );
    }
  } catch (err) {
    bodyError = err;
  } finally {
    try {
      await callTool("run_finish", { run_id: runId });
    } catch (err) {
      finishError = err;
    }
  }
  if (bodyError !== undefined) {
    if (finishError !== undefined) {
      const detail =
        finishError instanceof Error ? finishError.message : JSON.stringify(finishError);
      process.stderr.write(`warning: run_finish cleanup failed: ${detail}\n`);
    }
    throw bodyError;
  }
  if (finishError !== undefined) {
    throw finishError;
  }
}

async function execInspector(
  inspectorArgs: readonly string[],
  env: Record<string, string>,
): Promise<ExecResult> {
  const launch = inspectorLaunch();
  return new Promise<ExecResult>((resolve, reject) => {
    const child = spawn(
      launch.command,
      [...launch.args, "--cli", "--format", "json", "--stored-auth-only", ...inspectorArgs],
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

  const traceHome = makeTraceHome("goodfetch-mcp-inspector-", options.provingGround);
  const childEnv = cleanCollieEnv(traceHome.home);
  const smokeToolArgs: Readonly<Record<string, unknown>> | undefined =
    options.smokeToolArgs ??
    (options.provingGround && smokeToolName === "run_start"
      ? { settings: { network: { resolve: options.provingGround.resolve } } }
      : undefined);
  const toolArgFlags = buildToolArgFlags(smokeToolArgs);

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
      [
        "--method",
        "tools/call",
        "--tool-name",
        smokeToolName,
        ...toolArgFlags,
        "--",
        options.binary,
        ...baseArgs,
      ],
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
    let provingGroundVisited = false;
    if (includeHttp) {
      const srv = await startCollieHttp(options.binary, baseArgs, options.provingGround);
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
          [
            ...httpBase,
            "--method",
            "tools/call",
            "--tool-name",
            smokeToolName,
            ...toolArgFlags,
            srv.address,
          ],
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
        const httpCallObj = extractResultRecord(parseJsonOutput(httpCall.stdout));
        if (httpCallObj?.["isError"] === true) {
          throw new InspectorCheckError(
            options.label,
            "boot-smoke-http",
            1,
            `HTTP tools/call (${smokeToolName}) returned isError=true: ${httpCall.stdout}`,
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

        if (options.provingGround) {
          await exerciseProvingGroundOverHttp(
            options.label,
            srv.address,
            srv.token,
            options.provingGround,
          );
          provingGroundVisited = true;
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
      provingGroundVisited,
      checkedProfiles,
      verifiedSkillUris,
    };
  } finally {
    traceHome.cleanup();
  }
}
