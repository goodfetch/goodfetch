// Surface runners for Journey variants on `mcp-stdio`, `mcp-http`, `skills`,
// `adapter-*`, and `integration-*` (ADRs 0063, 0069, 0070; ticket #1549).
//
// Each runner drives the shipped artifact of the Journey's Product (`run.engine`)
// inside the Journey's isolated home (`run.testEnv`), keeping `journey()`'s
// step/check/oracle/document derivation unchanged.
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import readline from "node:readline";
import { TestSupportError } from "./errors.ts";
import type { JourneyRun } from "./journey.ts";
import type { RecordedProcess } from "./process-record.ts";

/** One MCP tool descriptor returned by `tools/list`. */
export interface McpJourneyTool {
  readonly name: string;
  readonly description?: string;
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
  const args = options.args
    ? [...options.args]
    : ["mcp", "--attached", ...(options.profile ? ["--profile", options.profile] : [])];
  const proc: RecordedProcess = options.executable
    ? run.command([]) // unused placeholder; replaced below when spawning via run.command
    : run.command(args);

  if (options.executable) {
    // End placeholder if custom executable was provided.
    proc.child.kill("SIGTERM");
    throw new TestSupportError(
      "mcp_stdio_start",
      "custom executable must be spawned via startMcpStdioOnProcess",
    );
  }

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

  const init = await request("initialize", {
    protocolVersion,
    capabilities: { extensions: { "io.modelcontextprotocol/skills": {} } },
    clientInfo: { name: "goodfetch-journey-mcp-stdio", version: "1.0.0" },
  });
  notify("notifications/initialized");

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
      rl.close();
      proc.child.stdin.end();
      await Promise.race([
        proc.exit,
        new Promise<void>((resolve) => {
          setTimeout(() => {
            proc.child.kill("SIGTERM");
            resolve();
          }, 2_000);
        }),
      ]);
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
  const args = [
    "mcp",
    "--attached",
    "--http",
    "127.0.0.1:0",
    ...(options.profile ? ["--profile", options.profile] : []),
  ];
  const proc = run.command(args);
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

  const init = await request("initialize", {
    protocolVersion,
    capabilities: { extensions: { "io.modelcontextprotocol/skills": {} } },
    clientInfo: { name: "goodfetch-journey-mcp-http", version: "1.0.0" },
  });
  await post({ jsonrpc: "2.0", method: "notifications/initialized" });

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
      proc.child.kill("SIGTERM");
      await Promise.race([
        proc.exit,
        new Promise<void>((resolve) => {
          setTimeout(() => {
            proc.child.kill("SIGKILL");
            resolve();
          }, 2_000);
        }),
      ]);
    },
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

/** Context passed to a Framework adapter Journey runner (`adapter-*`). */
export interface AdapterJourneyContext {
  readonly run: JourneyRun;
  readonly env: Readonly<Record<string, string>>;
  readonly mcp: McpJourneyClient;
}

/**
 * Runs a Framework adapter Journey variant (`adapter-*`) against the Journey's
 * Product executable in its isolated home with an active MCP client handle.
 */
export async function runAdapterJourney<T>(
  run: JourneyRun,
  driver: (ctx: AdapterJourneyContext) => Promise<T>,
  options: McpJourneyOptions = {},
): Promise<T> {
  const mcp = await startMcpStdioJourneyClient(run, options);
  try {
    return await driver({ run, env: cleanJourneyEnv(run), mcp });
  } finally {
    await mcp.close();
  }
}

/** Context passed to an Integration Journey runner (`integration-*`). */
export interface IntegrationJourneyContext {
  readonly run: JourneyRun;
  readonly env: Readonly<Record<string, string>>;
  readonly mcpHttp: McpJourneyClient;
}

/**
 * Runs an Integration Journey variant (`integration-*`) against the Journey's
 * Product HTTP server in its isolated home.
 */
export async function runIntegrationJourney<T>(
  run: JourneyRun,
  driver: (ctx: IntegrationJourneyContext) => Promise<T>,
  options: McpJourneyOptions = {},
): Promise<T> {
  const mcpHttp = await startMcpHttpJourneyClient(run, options);
  try {
    return await driver({ run, env: cleanJourneyEnv(run), mcpHttp });
  } finally {
    await mcpHttp.close();
  }
}
