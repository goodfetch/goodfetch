// Surface runners for Journey variants on `mcp-stdio`, `mcp-http`, `skills`,
// `adapter-*`, and `integration-*` (ADRs 0063, 0069, 0070; ticket #1549).
//
// Each runner drives the shipped artifact of the Journey's Product (`run.engine`)
// inside the Journey's isolated home (`run.testEnv`), keeping `journey()`'s
// step/check/oracle/document derivation unchanged.
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import readline from "node:readline";
import type { DaemonDescription } from "./daemon.ts";
import { TestSupportError } from "./errors.ts";
import {
  runN8nWorkflow,
  startActivepieces,
  type ActivepiecesStartOptions,
  type N8nWorkflowOptions,
  type N8nWorkflowResult,
  type StartedActivepieces,
} from "./integrations.ts";
import type { JourneyRun } from "./journey.ts";
import type { RecordedProcess } from "./process-record.ts";
import type { ProvingGroundDescription } from "./proving-ground.ts";

/** One MCP tool descriptor returned by `tools/list`. */
export interface McpJourneyTool {
  readonly name: string;
  readonly description?: string | undefined;
}

/** One MCP skill descriptor returned by `skills/list` / `skills/get`. */
export interface McpJourneySkill {
  readonly uri: string;
  readonly name: string;
  readonly description: string;
  readonly contents: string;
}

/** A lightweight JSON-RPC MCP client bound to a Journey's Product server. */
export interface McpJourneyClient {
  /** The negotiated MCP protocol version. */
  readonly protocolVersion: string;
  /** The server's `serverInfo.name` from `initialize`. */
  readonly serverName: string;
  /** Lists the tools exposed by the active MCP profile. */
  listTools(): Promise<readonly McpJourneyTool[]>;
  /** Calls a tool and returns its parsed JSON-RPC `result` object. */
  callTool(name: string, args?: Record<string, unknown>): Promise<Record<string, unknown>>;
  /** Lists the server's resources. */
  listResources(): Promise<readonly { readonly uri: string }[]>;
  /** Reads a text resource by URI. */
  readResource(uri: string): Promise<string>;
  /** Lists skills advertised by `skills/list`. */
  listSkills(): Promise<
    readonly { readonly uri: string; readonly name: string; readonly description: string }[]
  >;
  /** Reads one skill's metadata via `skills/get`. */
  getSkill(uri: string): Promise<Record<string, unknown>>;
  /** Closes the underlying MCP transport and child process. */
  close(): Promise<void>;
}

/** Options for starting an MCP Journey client on `run`. */
export interface McpJourneyOptions {
  /** MCP profile to serve (e.g. `"browser"`). Defaults to the server's default profile. */
  readonly profile?: string | undefined;
  /** Protocol version to propose in `initialize` (default: `"2025-11-25"`). */
  readonly protocolVersion?: string | undefined;
  /** Optional override executable (e.g. `#414`'s `goodfetch-mcp-fixture-server`). */
  readonly executable?: string | undefined;
  /** Extra args passed instead of `["mcp", "--attached"]` when `executable` is overridden. */
  readonly args?: readonly string[] | undefined;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/**
 * Writes `0.0/configuration.toml` inside `run.testEnv.home` so an MCP server
 * can reach the Journey's Proving ground (`egress.private_ranges` + `network.resolve`)
 * without loosening model-level tool settings (ADR 0014).
 */
export function configureJourneyProvingGroundAccess(run: JourneyRun): void {
  if (!run.provingGround) {
    return;
  }
  const configDir = join(run.testEnv.home, "0.0");
  mkdirSync(configDir, { recursive: true });
  const hosts = Object.keys(run.provingGround.resolve);
  const ranges = hosts.map((h) => JSON.stringify(h)).join(", ");
  const lines = ['version = "0.1"', "", "[settings.egress]", `private_ranges = [${ranges}]`, ""];
  lines.push("[settings.network.resolve]");
  for (const [host, addr] of Object.entries(run.provingGround.resolve)) {
    lines.push(`${JSON.stringify(host)} = [${JSON.stringify(addr)}]`);
  }
  lines.push("");
  writeFileSync(join(configDir, "configuration.toml"), lines.join("\n"));
}

/** Returns a clean env map for spawning `run.engine` without unrelated `GOODFETCH_*` vars. */
function cleanJourneyEnv(run: JourneyRun): Record<string, string> {
  const env: Record<string, string> = {};
  for (const [key, value] of Object.entries(run.testEnv.env)) {
    if (!key.startsWith("GOODFETCH_") || key === "GOODFETCH_HOME") {
      env[key] = value;
    }
  }
  env["GOODFETCH_HOME"] = run.testEnv.home;
  return env;
}

function parseJsonRpcStrict(line: string): Record<string, unknown> {
  if (line.length === 0 || line !== line.trim()) {
    throw new TestSupportError(
      "mcp_strict_stdout",
      `non-JSON-RPC whitespace/empty stdout line: ${JSON.stringify(line)}`,
    );
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(line);
  } catch (error) {
    throw new TestSupportError("mcp_strict_stdout", `non-JSON stdout line: ${line}`, {
      cause: error,
    });
  }
  if (!isRecord(parsed) || parsed["jsonrpc"] !== "2.0") {
    throw new TestSupportError("mcp_strict_stdout", `stdout line is not JSON-RPC 2.0: ${line}`);
  }
  return parsed;
}

/**
 * Starts the Journey's Product MCP server over stdio (`mcp-stdio`) with strict
 * JSON-RPC stdout framing and completes the MCP `initialize` handshake.
 */
export async function startMcpStdioJourneyClient(
  run: JourneyRun,
  options: McpJourneyOptions = {},
): Promise<McpJourneyClient> {
  configureJourneyProvingGroundAccess(run);
  const protocolVersion = options.protocolVersion ?? "2025-11-25";
  const defaultArgs = [
    "mcp",
    "--attached",
    ...(options.profile ? ["--profile", options.profile] : []),
  ];
  const proc: RecordedProcess = options.executable
    ? run.spawn(options.executable, options.args ?? [], {
        env: cleanJourneyEnv(run),
        cwd: run.testEnv.folder,
      })
    : run.command(options.args ?? defaultArgs);

  return attachStdioClient(proc, protocolVersion);
}

/** Attaches a strict-stdout MCP JSON-RPC client to an already-spawned stdio process. */
export async function attachStdioClient(
  proc: RecordedProcess,
  protocolVersion: string = "2025-11-25",
): Promise<McpJourneyClient> {
  proc.child.stderr.resume();
  const rl = readline.createInterface({ input: proc.child.stdout });
  const pending = new Map<
    number,
    { resolve: (value: Record<string, unknown>) => void; reject: (err: Error) => void }
  >();
  let strictFailure: Error | undefined;
  let nextId = 1;

  rl.on("line", (line) => {
    try {
      const msg = parseJsonRpcStrict(line);
      const id = msg["id"];
      if (typeof id === "number") {
        const entry = pending.get(id);
        if (entry) {
          pending.delete(id);
          if (msg["error"] !== undefined) {
            entry.reject(new Error(`MCP JSON-RPC error: ${JSON.stringify(msg["error"])}`));
          } else if (isRecord(msg["result"])) {
            entry.resolve(msg["result"]);
          } else {
            entry.reject(new Error(`MCP reply missing result object: ${line}`));
          }
        }
      }
    } catch (err) {
      const failure = err instanceof Error ? err : new Error(String(err));
      strictFailure = failure;
      for (const entry of pending.values()) {
        entry.reject(failure);
      }
      pending.clear();
    }
  });

  const request = async (
    method: string,
    params: Record<string, unknown>,
  ): Promise<Record<string, unknown>> => {
    if (strictFailure) {
      throw strictFailure;
    }
    const id = nextId;
    nextId += 1;
    const replyPromise = new Promise<Record<string, unknown>>((resolve, reject) => {
      const timer = setTimeout(() => {
        pending.delete(id);
        reject(new Error(`timed out waiting for MCP stdio reply to ${method}`));
      }, 30_000);
      pending.set(id, {
        resolve: (value) => {
          clearTimeout(timer);
          resolve(value);
        },
        reject: (err) => {
          clearTimeout(timer);
          reject(err);
        },
      });
    });
    proc.child.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", id, method, params })}\n`);
    return replyPromise;
  };

  const notify = (method: string, params?: Record<string, unknown>): void => {
    const payload =
      params === undefined ? { jsonrpc: "2.0", method } : { jsonrpc: "2.0", method, params };
    proc.child.stdin.write(`${JSON.stringify(payload)}\n`);
  };

  const closeProc = async (forceTerminate: boolean): Promise<void> => {
    rl.close();
    proc.child.stdin.end();
    if (forceTerminate) {
      proc.child.kill("SIGTERM");
    }
    let timer: ReturnType<typeof setTimeout> | undefined;
    try {
      await Promise.race([
        proc.exit,
        new Promise<void>((resolve) => {
          timer = setTimeout(() => {
            proc.child.kill(forceTerminate ? "SIGKILL" : "SIGTERM");
            resolve();
          }, 2_000);
        }),
      ]);
      if (proc.child.exitCode === null && proc.child.signalCode === null) {
        proc.child.kill("SIGKILL");
        await proc.exit;
      }
    } finally {
      if (timer !== undefined) {
        clearTimeout(timer);
      }
    }
  };

  let init: Record<string, unknown>;
  try {
    init = await request("initialize", {
      protocolVersion,
      capabilities: { extensions: { "io.modelcontextprotocol/skills": {} } },
      clientInfo: { name: "goodfetch-journey-mcp-stdio", version: "1.0.0" },
    });
    notify("notifications/initialized");
  } catch (err) {
    await closeProc(true);
    throw err;
  }

  const negotiated =
    typeof init["protocolVersion"] === "string" ? init["protocolVersion"] : protocolVersion;
  const serverInfo = init["serverInfo"];
  const serverName =
    isRecord(serverInfo) && typeof serverInfo["name"] === "string" ? serverInfo["name"] : "";

  return buildClientFacade({
    protocolVersion: negotiated,
    serverName,
    request,
    close: async () => {
      await closeProc(false);
      if (strictFailure) {
        throw strictFailure;
      }
    },
  });
}

/**
 * Starts the Journey's Product MCP server over Streamable HTTP (`mcp-http`),
 * reads its `{ address, token }` startup JSON, and completes `initialize`.
 */
export async function startMcpHttpJourneyClient(
  run: JourneyRun,
  options: McpJourneyOptions = {},
): Promise<McpJourneyClient> {
  configureJourneyProvingGroundAccess(run);
  const protocolVersion = options.protocolVersion ?? "2025-11-25";
  const defaultArgs = [
    "mcp",
    "--attached",
    "--http",
    "127.0.0.1:0",
    ...(options.profile ? ["--profile", options.profile] : []),
  ];
  const proc: RecordedProcess = options.executable
    ? run.spawn(options.executable, options.args ?? ["--http", "127.0.0.1:0"], {
        env: cleanJourneyEnv(run),
        cwd: run.testEnv.folder,
      })
    : run.command(options.args ?? defaultArgs);
  proc.child.stdin.end();
  proc.child.stderr.resume();

  const startup = await new Promise<{ address: string; token: string }>((resolve, reject) => {
    const rl = readline.createInterface({ input: proc.child.stdout });
    const timer = setTimeout(() => {
      rl.close();
      reject(new Error("timed out waiting for MCP HTTP startup JSON"));
    }, 15_000);
    rl.once("line", (line) => {
      clearTimeout(timer);
      rl.close();
      try {
        const parsed: unknown = JSON.parse(line);
        if (
          isRecord(parsed) &&
          typeof parsed["address"] === "string" &&
          typeof parsed["token"] === "string"
        ) {
          resolve({ address: parsed["address"], token: parsed["token"] });
        } else {
          reject(new Error(`unexpected MCP HTTP startup JSON: ${line}`));
        }
      } catch (err) {
        reject(new Error(`invalid MCP HTTP startup JSON: ${line} (${String(err)})`));
      }
    });
  });

  let sessionId: string | undefined;
  let nextId = 1;

  const post = async (
    payload: Record<string, unknown>,
  ): Promise<Record<string, unknown> | undefined> => {
    const headers: Record<string, string> = {
      "content-type": "application/json",
      accept: "application/json, text/event-stream",
      authorization: `Bearer ${startup.token}`,
    };
    if (sessionId) {
      headers["mcp-session-id"] = sessionId;
    }
    const res = await fetch(startup.address, {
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
      throw new Error(`MCP HTTP POST failed (${res.status}): ${text}`);
    }
    const trimmed = text.trim();
    if (!trimmed) {
      return undefined;
    }
    if (trimmed.startsWith("{")) {
      const parsed: unknown = JSON.parse(trimmed);
      return isRecord(parsed) ? parsed : undefined;
    }
    const dataLine = trimmed
      .split("\n")
      .map((l) => l.trim())
      .find((l) => l.startsWith("data:") && l.slice("data:".length).trim().startsWith("{"));
    if (!dataLine) {
      return undefined;
    }
    const parsed: unknown = JSON.parse(dataLine.slice("data:".length).trim());
    return isRecord(parsed) ? parsed : undefined;
  };

  const request = async (
    method: string,
    params: Record<string, unknown>,
  ): Promise<Record<string, unknown>> => {
    const id = nextId;
    nextId += 1;
    const msg = await post({ jsonrpc: "2.0", id, method, params });
    if (!msg) {
      throw new Error(`MCP HTTP reply to ${method} was empty`);
    }
    if (msg["error"] !== undefined) {
      throw new Error(`MCP HTTP error for ${method}: ${JSON.stringify(msg["error"])}`);
    }
    if (!isRecord(msg["result"])) {
      throw new Error(`MCP HTTP reply to ${method} missing result: ${JSON.stringify(msg)}`);
    }
    return msg["result"];
  };

  const closeHttpProc = async (): Promise<void> => {
    proc.child.kill("SIGTERM");
    let timer: ReturnType<typeof setTimeout> | undefined;
    try {
      await Promise.race([
        proc.exit,
        new Promise<void>((resolve) => {
          timer = setTimeout(() => {
            proc.child.kill("SIGKILL");
            resolve();
          }, 2_000);
        }),
      ]);
      if (proc.child.exitCode === null && proc.child.signalCode === null) {
        proc.child.kill("SIGKILL");
        await proc.exit;
      }
    } finally {
      if (timer !== undefined) {
        clearTimeout(timer);
      }
    }
  };

  let init: Record<string, unknown>;
  try {
    init = await request("initialize", {
      protocolVersion,
      capabilities: { extensions: { "io.modelcontextprotocol/skills": {} } },
      clientInfo: { name: "goodfetch-journey-mcp-http", version: "1.0.0" },
    });
    await post({ jsonrpc: "2.0", method: "notifications/initialized" });
  } catch (err) {
    await closeHttpProc();
    throw err;
  }

  const negotiated =
    typeof init["protocolVersion"] === "string" ? init["protocolVersion"] : protocolVersion;
  const serverInfo = init["serverInfo"];
  const serverName =
    isRecord(serverInfo) && typeof serverInfo["name"] === "string" ? serverInfo["name"] : "";

  return buildClientFacade({
    protocolVersion: negotiated,
    serverName,
    request,
    close: closeHttpProc,
  });
}

function buildClientFacade(options: {
  protocolVersion: string;
  serverName: string;
  request: (method: string, params: Record<string, unknown>) => Promise<Record<string, unknown>>;
  close: () => Promise<void>;
}): McpJourneyClient {
  return {
    protocolVersion: options.protocolVersion,
    serverName: options.serverName,
    listTools: async () => {
      const res = await options.request("tools/list", {});
      const raw = res["tools"];
      if (!Array.isArray(raw)) {
        return [];
      }
      const tools: McpJourneyTool[] = [];
      for (const item of raw) {
        if (isRecord(item) && typeof item["name"] === "string") {
          tools.push({
            name: item["name"],
            ...(typeof item["description"] === "string"
              ? { description: item["description"] }
              : {}),
          });
        }
      }
      return tools;
    },
    callTool: async (name, args = {}) => options.request("tools/call", { name, arguments: args }),
    listResources: async () => {
      const res = await options.request("resources/list", {});
      const raw = res["resources"];
      if (!Array.isArray(raw)) {
        return [];
      }
      const out: { uri: string }[] = [];
      for (const item of raw) {
        if (isRecord(item) && typeof item["uri"] === "string") {
          out.push({ uri: item["uri"] });
        }
      }
      return out;
    },
    readResource: async (uri) => {
      const res = await options.request("resources/read", { uri });
      const contents = res["contents"];
      if (Array.isArray(contents)) {
        for (const item of contents) {
          if (isRecord(item) && typeof item["text"] === "string") {
            return item["text"];
          }
        }
      }
      throw new Error(`resource ${uri} returned no text content`);
    },
    listSkills: async () => {
      const res = await options.request("skills/list", {});
      const raw = res["skills"];
      if (!Array.isArray(raw)) {
        return [];
      }
      const out: { uri: string; name: string; description: string }[] = [];
      for (const item of raw) {
        if (!isRecord(item) || typeof item["uri"] !== "string") {
          continue;
        }
        const fm = item["frontmatter"];
        const name = isRecord(fm) && typeof fm["name"] === "string" ? fm["name"] : "";
        const description =
          isRecord(fm) && typeof fm["description"] === "string" ? fm["description"] : "";
        out.push({ uri: item["uri"], name, description });
      }
      return out;
    },
    getSkill: async (uri) => options.request("skills/get", { uri }),
    close: options.close,
  };
}

/**
 * Discovers and reads all skills a host would install from the Journey's
 * Product executable over MCP (`skills` surface, ADR 0070, #1549).
 */
export async function readInstalledSkillsOverMcp(
  run: JourneyRun,
): Promise<readonly McpJourneySkill[]> {
  const client = await startMcpStdioJourneyClient(run);
  try {
    const listed = await client.listSkills();
    const skills: McpJourneySkill[] = [];
    for (const item of listed) {
      await client.getSkill(item.uri);
      const contents = await client.readResource(item.uri);
      skills.push({
        uri: item.uri,
        name: item.name,
        description: item.description,
        contents,
      });
    }
    return skills;
  } finally {
    await client.close();
  }
}

/** One scripted tool call emitted by an adapter agent loop (ADR 0070, #424, #1549). */
export interface ScriptedAdapterToolCall {
  readonly toolName: string;
  readonly input: Record<string, unknown>;
}

/** One recorded tool turn executed through an adapter's tool loop. */
export interface ScriptedAdapterTurnResult {
  readonly toolName: string;
  readonly input: Record<string, unknown>;
  readonly output: unknown;
}

/** Context passed to a Framework adapter Journey runner (`adapter-*`, ADR 0070). */
export interface AdapterJourneyContext {
  readonly run: JourneyRun;
  /** Isolated environment carrying `GOODFETCH_HOME` and the Product's engine path for the adapter's SDK. */
  readonly env: Readonly<Record<string, string>>;
  /** Executable path of the Journey's Product (`run.engine`). */
  readonly engine: string;
  /** Live Proving ground started on the Journey's seed, when configured. */
  readonly provingGround: ProvingGroundDescription | undefined;
  /**
   * Drives a scripted sequence of tool calls through a framework adapter's
   * tool map (each entry exposing an async `execute(input)`), proving the
   * tool-loop wiring against the Journey's real Attached engine.
   */
  readonly runScriptedToolLoop: (
    tools: Readonly<
      Record<string, { readonly execute: (input: Record<string, unknown>) => Promise<unknown> }>
    >,
    script: (history: readonly ScriptedAdapterTurnResult[]) => ScriptedAdapterToolCall | undefined,
  ) => Promise<readonly ScriptedAdapterTurnResult[]>;
}

const executeScriptedToolLoop: AdapterJourneyContext["runScriptedToolLoop"] = async (
  tools,
  script,
) => {
  const history: ScriptedAdapterTurnResult[] = [];
  for (let step = 0; step < 64; step += 1) {
    const nextCall = script(history);
    if (nextCall === undefined) {
      return history;
    }
    const tool = tools[nextCall.toolName];
    if (tool === undefined) {
      throw new TestSupportError(
        "adapter_tool_missing",
        `scripted adapter turn requested unknown tool \`${nextCall.toolName}\``,
      );
    }
    const output = await tool.execute(nextCall.input);
    history.push({ toolName: nextCall.toolName, input: nextCall.input, output });
  }
  throw new TestSupportError(
    "adapter_loop_limit",
    "scripted adapter tool loop exceeded 64 turns without finishing",
  );
};

/**
 * Runs a Framework adapter Journey variant (`adapter-*`, ADR 0070) in the
 * Journey's isolated home, configured for the Proving ground so the adapter's
 * framework agent loop and scripted model connect to a real Attached engine.
 */
export async function runAdapterJourney<T>(
  run: JourneyRun,
  driver: (ctx: AdapterJourneyContext) => Promise<T>,
): Promise<T> {
  configureJourneyProvingGroundAccess(run);
  const env: Record<string, string> = {
    ...cleanJourneyEnv(run),
    ...run.env,
  };
  return driver({
    run,
    env,
    engine: run.engine,
    provingGround: run.provingGround,
    runScriptedToolLoop: executeScriptedToolLoop,
  });
}

/** Context passed to an Integration Journey runner (`integration-*`, ADR 0070, #426). */
export interface IntegrationJourneyContext {
  readonly run: JourneyRun;
  readonly env: Readonly<Record<string, string>>;
  /** The real Daemon started in the Journey's home with its HTTP JSON-RPC listener enabled. */
  readonly daemon: DaemonDescription;
  /** Base URL of the Daemon HTTP JSON-RPC listener (`http://127.0.0.1:<port>`). */
  readonly httpUrl: string;
  /** Bearer token accepted by the Daemon HTTP listener. */
  readonly httpToken: string;
  /** Sends one JSON-RPC 2.0 request to the Daemon HTTP listener with its Bearer token. */
  readonly rpc: (
    method: string,
    params?: Record<string, unknown>,
  ) => Promise<Record<string, unknown>>;
  /** Imports and runs an n8n workflow in the pinned n8n image bridged to this Daemon HTTP listener. */
  readonly runN8nWorkflow: (
    options: Omit<N8nWorkflowOptions, "daemonHttp">,
  ) => Promise<N8nWorkflowResult>;
  /** Starts the pinned Activepieces container bridged to this Daemon HTTP listener. */
  readonly startActivepieces: (
    options?: Omit<ActivepiecesStartOptions, "daemonHttp">,
  ) => Promise<StartedActivepieces>;
}

/**
 * Runs an Integration Journey variant (`integration-*`, ADR 0070) against the
 * Journey's real Daemon HTTP listener (`goodfetch-test-env --daemon --http-listener`),
 * exposing typed RPC and the pinned n8n / Activepieces container runners (#426).
 */
export async function runIntegrationJourney<T>(
  run: JourneyRun,
  driver: (ctx: IntegrationJourneyContext) => Promise<T>,
): Promise<T> {
  configureJourneyProvingGroundAccess(run);
  const daemon = run.daemon;
  if (daemon === undefined || daemon.http === undefined || daemon.http_token === undefined) {
    throw new TestSupportError(
      "daemon_not_requested",
      `Integration Journey ${run.id}@${run.surface} requires a started Daemon with an HTTP listener`,
    );
  }
  const httpUrl = daemon.http;
  const httpToken = daemon.http_token;
  let nextId = 1;
  const rpc = async (
    method: string,
    params: Record<string, unknown> = {},
  ): Promise<Record<string, unknown>> => {
    const id = nextId;
    nextId += 1;
    const res = await fetch(`${httpUrl}/v1/rpc`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        "goodfetch-protocol": "0.1",
        "goodfetch-product": run.product,
        "goodfetch-form": "catalog",
        authorization: `Bearer ${httpToken}`,
      },
      body: JSON.stringify({ jsonrpc: "2.0", id, method, params }),
    });
    const text = await res.text();
    if (!res.ok) {
      throw new TestSupportError(
        "integration_rpc_failed",
        `Daemon HTTP RPC \`${method}\` failed (${res.status}): ${text}`,
      );
    }
    const parsed: unknown = JSON.parse(text);
    if (!isRecord(parsed)) {
      throw new TestSupportError(
        "integration_rpc_failed",
        `Daemon HTTP RPC \`${method}\` returned non-object JSON: ${text}`,
      );
    }
    if (parsed["error"] !== undefined) {
      throw new TestSupportError(
        "integration_rpc_failed",
        `Daemon HTTP RPC \`${method}\` returned error: ${JSON.stringify(parsed["error"])}`,
      );
    }
    if (!isRecord(parsed["result"])) {
      throw new TestSupportError(
        "integration_rpc_failed",
        `Daemon HTTP RPC \`${method}\` missing result object: ${text}`,
      );
    }
    return parsed["result"];
  };
  return driver({
    run,
    env: cleanJourneyEnv(run),
    daemon,
    httpUrl,
    httpToken,
    rpc,
    runN8nWorkflow: (opts) => runN8nWorkflow({ ...opts, daemonHttp: httpUrl }),
    startActivepieces: (opts = {}) => startActivepieces({ ...opts, daemonHttp: httpUrl }),
  });
}
