/**
 * TypeScript MCP client matrix runner for `@modelcontextprotocol/sdk` (v1) and
 * `@modelcontextprotocol/client` (v2) over stdio (with strict JSON-RPC stdout
 * framing) and Streamable HTTP (ADR 0070, ticket #416).
 */
import { type ChildProcess, spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import readline from "node:readline";
import { fileURLToPath } from "node:url";

import {
  Client as V2Client,
  PROTOCOL_VERSION_META_KEY,
  StreamableHTTPClientTransport as V2HttpTransport,
} from "@modelcontextprotocol/client";
import { Client as V1Client } from "@modelcontextprotocol/sdk/client/index.js";
import { StreamableHTTPClientTransport as V1HttpTransport } from "@modelcontextprotocol/sdk/client/streamableHttp.js";
import type { Transport as V1Transport } from "@modelcontextprotocol/sdk/shared/transport.js";
import {
  JSONRPCMessageSchema as V1JsonRpcMessageSchema,
  type JSONRPCMessage as V1JsonRpcMessage,
} from "@modelcontextprotocol/sdk/types.js";

export type TsClientKind = "typescript-v1" | "typescript-v2";
export type McpTransportKind = "stdio" | "http";
export type McpRevision = "2025-03-26" | "2025-06-18" | "2025-11-25" | "2026-07-28";

export interface MatrixCell {
  readonly client: TsClientKind;
  readonly transport: McpTransportKind;
  readonly revision: McpRevision;
}

export interface ProvingGroundTarget {
  readonly url: string;
  readonly resolve: Readonly<Record<string, readonly string[]>>;
  readonly privateRanges: readonly string[];
  readonly countObservations: () => Promise<number>;
}

export interface MatrixRunOptions {
  /** Executable path (defaults to `target/debug/goodfetch-collie`). */
  readonly binary?: string;
  /** Extra args passed before transport flags (defaults to `["mcp", "--attached"]`). */
  readonly baseArgs?: readonly string[];
  /** Live Proving ground target used for the Effect + Read tool calls. */
  readonly provingGround: ProvingGroundTarget;
}

export interface MatrixCellResult {
  readonly cell: MatrixCell;
  readonly negotiatedVersion: string;
  readonly toolCount: number;
  readonly pageText: string;
  readonly docsPreview: string;
  readonly cancelledCleanly: boolean;
}

export class MatrixCellError extends Error {
  readonly cell: MatrixCell;

  constructor(cell: MatrixCell, detail: string, cause?: unknown) {
    super(`[${cell.client} / ${cell.transport} / ${cell.revision}] ${detail}`, { cause });
    this.name = "MatrixCellError";
    this.cell = cell;
  }
}

export class StrictStdoutError extends Error {
  readonly offendingLine: string;

  constructor(offendingLine: string, reason: string) {
    super(`StrictStdout violation (${reason}): ${JSON.stringify(offendingLine)}`);
    this.name = "StrictStdoutError";
    this.offendingLine = offendingLine;
  }
}

const currentDir = path.dirname(fileURLToPath(import.meta.url));
export const REPO_ROOT: string = path.resolve(currentDir, "../../..");

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function parseJsonObject(raw: string): Record<string, unknown> | undefined {
  try {
    const parsed: unknown = JSON.parse(raw);
    return isRecord(parsed) ? parsed : undefined;
  } catch {
    return undefined;
  }
}

/** Resolves the commit's `goodfetch-collie` binary path (`GOODFETCH_TEST_TOOLS` first). */
export function collieBinaryPath(): string {
  const manifestPath = process.env["GOODFETCH_TEST_TOOLS"];
  if (manifestPath && fs.existsSync(manifestPath)) {
    const manifest = parseJsonObject(fs.readFileSync(manifestPath, "utf8"));
    const collie = manifest?.["collie"];
    if (typeof collie === "string" && collie.length > 0) {
      return collie;
    }
  }
  const targetDir = process.env["CARGO_TARGET_DIR"] ?? path.join(REPO_ROOT, "target");
  const ext = process.platform === "win32" ? ".exe" : "";
  const profile = process.env["CI"] ? "ci-test" : "debug";
  const candidate = path.join(targetDir, profile, `goodfetch-collie${ext}`);
  if (fs.existsSync(candidate)) {
    return candidate;
  }
  return path.join(targetDir, "debug", `goodfetch-collie${ext}`);
}

/**
 * Returns a clean child environment with all inherited `GOODFETCH_*` variables
 * stripped (so `GOODFETCH_LAZYFS` etc. from the shell never trigger
 * `setting_unknown` in `goodfetch-collie`), preserving a non-empty
 * `GOODFETCH_BROWSERS_PATH` so `goodfetch-collie` finds a pre-populated
 * Browser cache, plus the isolated `GOODFETCH_HOME`.
 */
export function cleanCollieEnv(
  home: string,
  sourceEnv: Readonly<Record<string, string | undefined>> = process.env,
): Record<string, string> {
  const env: Record<string, string> = {};
  for (const [key, value] of Object.entries(sourceEnv)) {
    if (value !== undefined && !key.startsWith("GOODFETCH_")) {
      env[key] = value;
    }
  }
  const browsersPath = sourceEnv["GOODFETCH_BROWSERS_PATH"];
  if (browsersPath !== undefined && browsersPath.length > 0) {
    env["GOODFETCH_BROWSERS_PATH"] = browsersPath;
  }
  env["GOODFETCH_HOME"] = home;
  return env;
}

/**
 * Creates an isolated temporary `GOODFETCH_HOME` configured with `trace` logging
 * and optional Proving ground `network.resolve` + `egress.private_ranges` settings
 * (MCP tools act for a model and cannot widen `egress.private_ranges` per call).
 */
export function makeTraceHome(
  prefix: string,
  provingGround?: Pick<ProvingGroundTarget, "resolve" | "privateRanges">,
): { home: string; cleanup: () => void } {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), prefix));
  fs.mkdirSync(path.join(home, "0.0"), { recursive: true });
  const lines = ['version = "0.1"', "", "[settings.log]", 'level = "trace"', ""];
  if (provingGround && provingGround.privateRanges.length > 0) {
    const ranges = provingGround.privateRanges.map((h) => JSON.stringify(h)).join(", ");
    lines.push("[settings.egress]", `private_ranges = [${ranges}]`, "");
    lines.push("[settings.network.resolve]");
    for (const [host, addrs] of Object.entries(provingGround.resolve)) {
      const addrList = addrs.map((a) => JSON.stringify(a)).join(", ");
      lines.push(`${JSON.stringify(host)} = [${addrList}]`);
    }
    lines.push("");
  }
  fs.writeFileSync(path.join(home, "0.0", "configuration.toml"), lines.join("\n"));
  return {
    home,
    cleanup: () => {
      fs.rmSync(home, { recursive: true, force: true, maxRetries: 10, retryDelay: 50 });
    },
  };
}

/** Validates that a single stdio stdout line is a well-formed JSON-RPC 2.0 message. */
export function validateJsonRpcLine(line: string): V1JsonRpcMessage {
  if (line.length === 0 || line !== line.trim()) {
    throw new StrictStdoutError(line, "empty or whitespace-padded stdout line");
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(line);
  } catch {
    throw new StrictStdoutError(line, "invalid JSON on stdout");
  }
  if (!isRecord(parsed)) {
    throw new StrictStdoutError(line, "stdout JSON value is not an object");
  }
  if (parsed["jsonrpc"] !== "2.0") {
    throw new StrictStdoutError(line, "stdout JSON object missing jsonrpc: '2.0'");
  }
  const checked = V1JsonRpcMessageSchema.safeParse(parsed);
  if (!checked.success) {
    throw new StrictStdoutError(
      line,
      `stdout JSON object is not a valid JSON-RPC 2.0 message: ${checked.error.message}`,
    );
  }
  return checked.data;
}

interface StartedHttpServer {
  readonly address: string;
  readonly token: string;
  readonly stderr: () => string;
  readonly close: () => Promise<void>;
}

/** Starts `goodfetch-collie mcp --attached --http 127.0.0.1:0` in an isolated trace home. */
export async function startCollieHttp(
  binary: string,
  baseArgs: readonly string[],
  provingGround?: Pick<ProvingGroundTarget, "resolve" | "privateRanges">,
): Promise<StartedHttpServer> {
  const { home, cleanup } = makeTraceHome("goodfetch-mcp-matrix-http-", provingGround);
  const child = spawn(binary, [...baseArgs, "--http", "127.0.0.1:0"], {
    env: cleanCollieEnv(home),
    stdio: ["ignore", "pipe", "pipe"],
  });

  let stderrBuf = "";
  child.stderr.on("data", (chunk: Buffer) => {
    stderrBuf += chunk.toString("utf8");
  });

  let startup: unknown;
  try {
    startup = await new Promise<unknown>((resolve, reject) => {
      const rl = readline.createInterface({ input: child.stdout });
      const timer = setTimeout(() => {
        rl.close();
        reject(
          new Error(`timed out waiting for ${binary} HTTP startup JSON; stderr:\n${stderrBuf}`),
        );
      }, 15_000);
      rl.once("line", (line) => {
        clearTimeout(timer);
        rl.close();
        try {
          resolve(JSON.parse(line));
        } catch (err) {
          reject(new Error(`invalid HTTP startup JSON: ${line} (${String(err)})`));
        }
      });
      child.once("exit", (code, signal) => {
        clearTimeout(timer);
        rl.close();
        reject(new Error(`${binary} exited early (${code ?? signal}); stderr:\n${stderrBuf}`));
      });
    });
  } catch (err) {
    child.kill("SIGKILL");
    cleanup();
    throw err;
  }

  if (
    !isRecord(startup) ||
    typeof startup["address"] !== "string" ||
    typeof startup["token"] !== "string"
  ) {
    child.kill("SIGKILL");
    cleanup();
    throw new Error(`unexpected HTTP startup record: ${JSON.stringify(startup)}`);
  }

  const address = startup["address"];
  const token = startup["token"];

  const close = async (): Promise<void> => {
    if (child.exitCode === null && child.signalCode === null) {
      child.kill("SIGTERM");
      await new Promise<void>((resolve) => {
        const timer = setTimeout(() => {
          child.kill("SIGKILL");
          resolve();
        }, 3_000);
        child.once("exit", () => {
          clearTimeout(timer);
          resolve();
        });
      });
    }
    cleanup();
  };

  return { address, token, stderr: () => stderrBuf, close };
}

/**
 * A thin JSON-RPC stdio transport that enforces `StrictStdout` on every line
 * emitted by the child process, catching any non-JSON-RPC byte immediately.
 * Compatible with both `@modelcontextprotocol/sdk` v1 and `@modelcontextprotocol/client` v2.
 */
class StrictStdioTransport {
  private readonly command: string;
  private readonly args: readonly string[];
  private readonly env: Record<string, string>;
  private readonly pinInitializeVersion: McpRevision | undefined;
  private negotiatedVersionValue: string | undefined;
  private child: ChildProcess | undefined;
  private rl: readline.Interface | undefined;
  private stderrBuf = "";
  private violation: StrictStdoutError | undefined;

  onclose?: () => void;
  onerror?: (error: Error) => void;
  onmessage?: (message: V1JsonRpcMessage) => void;

  constructor(options: {
    command: string;
    args: readonly string[];
    env: Record<string, string>;
    pinInitializeVersion?: McpRevision;
  }) {
    this.command = options.command;
    this.args = options.args;
    this.env = options.env;
    this.pinInitializeVersion = options.pinInitializeVersion;
  }

  async start(): Promise<void> {
    const child = spawn(this.command, [...this.args], {
      env: this.env,
      stdio: ["pipe", "pipe", "pipe"],
    });
    this.child = child;
    child.stderr.on("data", (chunk: Buffer) => {
      this.stderrBuf += chunk.toString("utf8");
    });
    child.on("error", (err) => {
      this.onerror?.(err);
    });
    child.on("close", () => {
      this.onclose?.();
    });

    const rl = readline.createInterface({ input: child.stdout });
    this.rl = rl;
    rl.on("line", (line) => {
      try {
        const parsed = validateJsonRpcLine(line);
        if ("result" in parsed && typeof parsed.result["protocolVersion"] === "string") {
          this.negotiatedVersionValue = parsed.result["protocolVersion"];
        }
        this.onmessage?.(parsed);
      } catch (err) {
        const strictErr =
          err instanceof StrictStdoutError ? err : new StrictStdoutError(line, String(err));
        this.violation = strictErr;
        this.onerror?.(strictErr);
      }
    });
  }

  async send(message: V1JsonRpcMessage): Promise<void> {
    if (this.violation) {
      throw this.violation;
    }
    const stdin = this.child?.stdin;
    if (!stdin) {
      throw new Error("stdio child stdin is not open");
    }
    const outbound = this.maybeRewriteInitialize(message);
    const payload = `${JSON.stringify(outbound)}\n`;
    await new Promise<void>((resolve, reject) => {
      stdin.write(payload, (err) => {
        if (err) reject(err);
        else resolve();
      });
    });
  }

  async close(): Promise<void> {
    this.rl?.close();
    const child = this.child;
    if (child && child.exitCode === null) {
      child.stdin?.end();
      await new Promise<void>((resolve) => {
        const timer = setTimeout(() => {
          child.kill("SIGTERM");
          const killTimer = setTimeout(() => {
            child.kill("SIGKILL");
            resolve();
          }, 2_000);
          child.once("exit", () => {
            clearTimeout(killTimer);
            resolve();
          });
        }, 2_000);
        child.once("exit", () => {
          clearTimeout(timer);
          resolve();
        });
      });
    }
  }

  assertCleanStdout(): void {
    if (this.violation) {
      throw this.violation;
    }
  }

  get stderr(): string {
    return this.stderrBuf;
  }

  get negotiatedVersion(): string | undefined {
    return this.negotiatedVersionValue;
  }

  private maybeRewriteInitialize(message: V1JsonRpcMessage): V1JsonRpcMessage {
    if (
      this.pinInitializeVersion &&
      "method" in message &&
      message.method === "initialize" &&
      "params" in message &&
      typeof message.params === "object" &&
      message.params !== null
    ) {
      return {
        ...message,
        params: {
          ...message.params,
          protocolVersion: this.pinInitializeVersion,
        },
      };
    }
    return message;
  }
}

/** Wraps a v1 HTTP transport so `initialize` pins the cell's exact `protocolVersion`. */
function wrapV1TransportWithRevision(inner: V1Transport, revision: McpRevision): V1Transport {
  const wrapper: V1Transport = {
    start: () => inner.start(),
    close: () => inner.close(),
    ...(inner.setProtocolVersion
      ? {
          setProtocolVersion: (version: string) => {
            inner.setProtocolVersion?.(version);
          },
        }
      : {}),
    send: async (message, options) => {
      if (
        "method" in message &&
        message.method === "initialize" &&
        "params" in message &&
        typeof message.params === "object" &&
        message.params !== null
      ) {
        const rewritten: V1JsonRpcMessage = {
          ...message,
          params: {
            ...message.params,
            protocolVersion: revision,
          },
        };
        await inner.send(rewritten, options);
        return;
      }
      await inner.send(message, options);
    },
  };
  Object.defineProperty(wrapper, "sessionId", {
    get: () => inner.sessionId,
    set: (value: string | undefined) => {
      inner.sessionId = value;
    },
    enumerable: true,
  });
  Object.defineProperty(wrapper, "onmessage", {
    get: () => inner.onmessage,
    set: (fn: V1Transport["onmessage"]) => {
      // oxlint-disable-next-line unicorn/prefer-add-event-listener -- MCP Transport exposes callback properties, not EventTarget.
      inner.onmessage = fn;
    },
  });
  Object.defineProperty(wrapper, "onerror", {
    get: () => inner.onerror,
    set: (fn: V1Transport["onerror"]) => {
      // oxlint-disable-next-line unicorn/prefer-add-event-listener -- MCP Transport exposes callback properties, not EventTarget.
      inner.onerror = fn;
    },
  });
  Object.defineProperty(wrapper, "onclose", {
    get: () => inner.onclose,
    set: (fn: V1Transport["onclose"]) => {
      // oxlint-disable-next-line unicorn/prefer-add-event-listener -- MCP Transport exposes callback properties, not EventTarget.
      inner.onclose = fn;
    },
  });
  return wrapper;
}

/** Verifies `StrictStdout` catches non-JSON-RPC lines on a child's stdout. */
export async function checkStrictStdioChild(
  command: string,
  args: readonly string[],
  env: Record<string, string>,
): Promise<void> {
  const transport = new StrictStdioTransport({ command, args, env });
  let caught: Error | undefined;
  // oxlint-disable-next-line unicorn/prefer-add-event-listener -- MCP Transport exposes callback properties, not EventTarget.
  transport.onerror = (err) => {
    caught = err;
  };
  await transport.start();
  await new Promise<void>((resolve) => {
    const timer = setTimeout(resolve, 3_000);
    // oxlint-disable-next-line unicorn/prefer-add-event-listener -- MCP Transport exposes callback properties, not EventTarget.
    transport.onclose = () => {
      clearTimeout(timer);
      resolve();
    };
  });
  await transport.close();
  transport.assertCleanStdout();
  if (caught) {
    throw caught;
  }
}

function extractStructured(result: unknown, label: string): Record<string, unknown> {
  if (!isRecord(result)) {
    throw new Error(`${label}: expected object tool result`);
  }
  if (result["isError"] === true) {
    throw new Error(`${label}: tool returned isError=true: ${JSON.stringify(result)}`);
  }
  const structured = result["structuredContent"];
  if (isRecord(structured)) {
    return structured;
  }
  // Older MCP revisions (e.g. 2025-03-26) may only parse `content[0].text` in v1 SDK.
  const content = result["content"];
  if (Array.isArray(content) && content.length > 0) {
    const first: unknown = content[0];
    if (isRecord(first) && typeof first["text"] === "string") {
      const parsed = parseJsonObject(first["text"]);
      if (parsed) {
        return parsed;
      }
    }
  }
  throw new Error(`${label}: missing structuredContent and JSON text: ${JSON.stringify(result)}`);
}

interface UnifiedMcpClient {
  readonly negotiatedVersion: () => string | undefined;
  readonly listTools: () => Promise<readonly { name: string }[]>;
  readonly callTool: (
    name: string,
    args: Record<string, unknown>,
    signal?: AbortSignal,
  ) => Promise<unknown>;
  readonly listResources: () => Promise<readonly { uri: string }[]>;
  readonly readResource: (uri: string) => Promise<string>;
  readonly close: () => Promise<void>;
}

async function exerciseSession(
  cell: MatrixCell,
  client: UnifiedMcpClient,
  provingGround: ProvingGroundTarget,
): Promise<MatrixCellResult> {
  const negotiated = client.negotiatedVersion();
  if (negotiated !== cell.revision) {
    throw new MatrixCellError(
      cell,
      `expected negotiated protocolVersion ${cell.revision}, got ${String(negotiated)}`,
    );
  }

  // 1. tools/list
  const tools = await client.listTools();
  const toolNames = new Set(tools.map((t) => t.name));
  for (const required of [
    "run_start",
    "run_new_session",
    "session_new_page",
    "page_goto",
    "page_read",
    "run_report",
    "run_finish",
  ]) {
    if (!toolNames.has(required)) {
      throw new MatrixCellError(cell, `tools/list missing expected tool \`${required}\``);
    }
  }

  // 2. Effect + Read tools against the Proving ground
  const obsBefore = await provingGround.countObservations();
  const started = extractStructured(
    await client.callTool("run_start", {
      settings: { network: { resolve: provingGround.resolve } },
    }),
    "run_start",
  );
  const runId = started["run_id"];
  if (typeof runId !== "string" || runId.length === 0) {
    throw new MatrixCellError(
      cell,
      `run_start returned invalid run_id: ${JSON.stringify(started)}`,
    );
  }

  const session = extractStructured(
    await client.callTool("run_new_session", { run_id: runId }),
    "run_new_session",
  );
  const sessionId = session["session_id"];
  if (typeof sessionId !== "string" || sessionId.length === 0) {
    throw new MatrixCellError(cell, "run_new_session returned invalid session_id");
  }

  const opened = extractStructured(
    await client.callTool("session_new_page", { session_id: sessionId }),
    "session_new_page",
  );
  const pageId = opened["page_id"];
  if (typeof pageId !== "string" || pageId.length === 0) {
    throw new MatrixCellError(cell, "session_new_page returned invalid page_id");
  }

  // Effect: navigate to the Proving ground page
  extractStructured(
    await client.callTool("page_goto", {
      page_id: pageId,
      url: provingGround.url,
    }),
    "page_goto",
  );

  // Read tool: read the product title from the Proving ground page
  const readRes = extractStructured(
    await client.callTool("page_read", {
      page_id: pageId,
      fields: {
        name: { locator: { kind: "css", selector: "h1.name" } },
      },
    }),
    "page_read",
  );
  const valuesObj = readRes["values"];
  const nameValue = isRecord(valuesObj) ? valuesObj["name"] : undefined;
  if (typeof nameValue !== "string" || nameValue.trim().length === 0) {
    throw new MatrixCellError(
      cell,
      `page_read returned no product name for Proving ground page: ${JSON.stringify(readRes)}`,
    );
  }
  const pageText = nameValue;

  const obsAfter = await provingGround.countObservations();
  if (obsAfter <= obsBefore) {
    throw new MatrixCellError(
      cell,
      `Proving ground recorded no request (before=${obsBefore}, after=${obsAfter})`,
    );
  }

  // 3. Cancel a long call (`run_report` on a still-live Run blocks until the Run ends)
  const controller = new AbortController();
  const cancelTimer = setTimeout(() => {
    controller.abort(new Error("matrix cancel test"));
  }, 250);
  let cancelledCleanly = false;
  try {
    await client.callTool("run_report", { run_id: runId }, controller.signal);
    throw new MatrixCellError(cell, "run_report on a live Run unexpectedly returned before cancel");
  } catch (err) {
    if (err instanceof MatrixCellError) {
      throw err;
    }
    if (!controller.signal.aborted) {
      throw new MatrixCellError(
        cell,
        `run_report failed before cancel signal fired: ${err instanceof Error ? err.message : String(err)}`,
        err,
      );
    }
    cancelledCleanly = true;
  } finally {
    clearTimeout(cancelTimer);
  }

  // Finish the Run to confirm the session is still healthy after cancellation.
  extractStructured(await client.callTool("run_finish", { run_id: runId }), "run_finish");

  // 4. Read a docs resource
  const resources = await client.listResources();
  if (!resources.some((r) => r.uri === "goodfetch://docs/llms.txt")) {
    throw new MatrixCellError(cell, "resources/list missing `goodfetch://docs/llms.txt`");
  }
  const docsText = await client.readResource("goodfetch://docs/llms.txt");
  if (!docsText.includes("Goodfetch Collie") && !docsText.includes("Goodfetch Foxhound")) {
    throw new MatrixCellError(
      cell,
      `docs resource missing expected title: ${docsText.slice(0, 120)}`,
    );
  }

  return {
    cell,
    negotiatedVersion: negotiated,
    toolCount: tools.length,
    pageText: pageText.slice(0, 120),
    docsPreview: docsText.slice(0, 80),
    cancelledCleanly,
  };
}

/** Runs one TypeScript matrix cell (`typescript-v1` or `typescript-v2`, `stdio` or `http`). */
export async function runTsMatrixCell(
  cell: MatrixCell,
  options: MatrixRunOptions,
): Promise<MatrixCellResult> {
  const binary = options.binary ?? collieBinaryPath();
  const baseArgs = options.baseArgs ?? ["mcp", "--attached"];

  try {
    if (cell.client === "typescript-v1") {
      return await runV1Cell(cell, binary, baseArgs, options.provingGround);
    }
    return await runV2Cell(cell, binary, baseArgs, options.provingGround);
  } catch (err) {
    if (err instanceof MatrixCellError) {
      throw err;
    }
    throw new MatrixCellError(cell, err instanceof Error ? err.message : String(err), err);
  }
}

function emptyStderr(): string {
  return "";
}

async function runV1Cell(
  cell: MatrixCell,
  binary: string,
  baseArgs: readonly string[],
  provingGround: ProvingGroundTarget,
): Promise<MatrixCellResult> {
  const client = new V1Client(
    { name: `goodfetch-matrix-${cell.client}`, version: "1.0.0" },
    { capabilities: {} },
  );

  let cleanup: (() => Promise<void>) | undefined;
  let strictStdio: StrictStdioTransport | undefined;
  let getStderr: () => string = emptyStderr;
  let negotiatedVersion: string | undefined;

  if (cell.transport === "stdio") {
    const traceHome = makeTraceHome("goodfetch-mcp-v1-stdio-", provingGround);
    strictStdio = new StrictStdioTransport({
      command: binary,
      args: baseArgs,
      env: cleanCollieEnv(traceHome.home),
      pinInitializeVersion: cell.revision,
    });
    const stdioRef = strictStdio;
    getStderr = () => stdioRef.stderr;
    cleanup = async () => {
      await client.close();
      await strictStdio?.close();
      traceHome.cleanup();
    };
    try {
      await client.connect(strictStdio);
    } catch (err) {
      await cleanup();
      const stderrText = getStderr().trim();
      throw new MatrixCellError(
        cell,
        `${err instanceof Error ? err.message : String(err)}${stderrText ? `\nstderr:\n${stderrText}` : ""}`,
        err,
      );
    }
    negotiatedVersion = strictStdio.negotiatedVersion;
  } else {
    const srv = await startCollieHttp(binary, baseArgs, provingGround);
    getStderr = srv.stderr;
    const httpTransport = new V1HttpTransport(new URL(srv.address), {
      requestInit: {
        headers: { Authorization: `Bearer ${srv.token}` },
      },
    });
    const wrapped = wrapV1TransportWithRevision(httpTransport, cell.revision);
    cleanup = async () => {
      await client.close();
      await srv.close();
    };
    try {
      await client.connect(wrapped);
    } catch (err) {
      await cleanup();
      const stderrText = getStderr().trim();
      throw new MatrixCellError(
        cell,
        `${err instanceof Error ? err.message : String(err)}${stderrText ? `\nstderr:\n${stderrText}` : ""}`,
        err,
      );
    }
    negotiatedVersion = httpTransport.protocolVersion;
  }

  try {
    const unified: UnifiedMcpClient = {
      negotiatedVersion: () => negotiatedVersion,
      listTools: async () => (await client.listTools()).tools,
      callTool: async (name, args, signal) =>
        client.callTool({ name, arguments: args }, undefined, signal ? { signal } : undefined),
      listResources: async () => (await client.listResources()).resources,
      readResource: async (uri) => {
        const res = await client.readResource({ uri });
        const first = res.contents[0];
        if (!first || !("text" in first) || typeof first.text !== "string") {
          throw new Error(`resource ${uri} returned no text content`);
        }
        return first.text;
      },
      close: async () => {
        await client.close();
      },
    };
    const result = await exerciseSession(cell, unified, provingGround);
    strictStdio?.assertCleanStdout();
    return result;
  } catch (err) {
    const stderrText = getStderr().trim();
    if (stderrText) {
      const baseMsg = err instanceof Error ? err.message : String(err);
      throw new MatrixCellError(cell, `${baseMsg}\nstderr:\n${stderrText}`, err);
    }
    throw err;
  } finally {
    await cleanup();
  }
}

async function runV2Cell(
  cell: MatrixCell,
  binary: string,
  baseArgs: readonly string[],
  provingGround: ProvingGroundTarget,
): Promise<MatrixCellResult> {
  const versionNegotiation =
    cell.revision === "2026-07-28"
      ? { mode: { pin: "2026-07-28" as const } }
      : { mode: "legacy" as const };

  const client = new V2Client(
    { name: `goodfetch-matrix-${cell.client}`, version: "1.0.0" },
    { capabilities: {}, versionNegotiation },
  );

  let cleanup: (() => Promise<void>) | undefined;
  let strictStdio: StrictStdioTransport | undefined;
  let getStderr: () => string = emptyStderr;

  if (cell.transport === "stdio") {
    const traceHome = makeTraceHome("goodfetch-mcp-v2-stdio-", provingGround);
    strictStdio = new StrictStdioTransport({
      command: binary,
      args: baseArgs,
      env: cleanCollieEnv(traceHome.home),
      ...(cell.revision === "2026-07-28" ? {} : { pinInitializeVersion: cell.revision }),
    });
    const stdioRef = strictStdio;
    getStderr = () => stdioRef.stderr;
    cleanup = async () => {
      await client.close();
      await strictStdio?.close();
      traceHome.cleanup();
    };
    try {
      await client.connect(strictStdio);
    } catch (err) {
      await cleanup();
      const stderrText = getStderr().trim();
      throw new MatrixCellError(
        cell,
        `${err instanceof Error ? err.message : String(err)}${stderrText ? `\nstderr:\n${stderrText}` : ""}`,
        err,
      );
    }
  } else {
    const srv = await startCollieHttp(binary, baseArgs, provingGround);
    getStderr = srv.stderr;
    const httpTransport = new V2HttpTransport(new URL(srv.address), {
      requestInit: {
        headers: { Authorization: `Bearer ${srv.token}` },
      },
    });
    cleanup = async () => {
      await client.close();
      await srv.close();
    };
    try {
      await client.connect(httpTransport);
    } catch (err) {
      await cleanup();
      const stderrText = getStderr().trim();
      throw new MatrixCellError(
        cell,
        `${err instanceof Error ? err.message : String(err)}${stderrText ? `\nstderr:\n${stderrText}` : ""}`,
        err,
      );
    }
  }

  try {
    const unified: UnifiedMcpClient = {
      negotiatedVersion: () => client.getNegotiatedProtocolVersion(),
      listTools: async () => (await client.listTools()).tools,
      callTool: async (name, args, signal) =>
        client.callTool({ name, arguments: args }, signal ? { signal } : undefined),
      listResources: async () => (await client.listResources()).resources,
      readResource: async (uri) => {
        const res = await client.readResource({ uri });
        const first = res.contents[0];
        if (!first || !("text" in first) || typeof first.text !== "string") {
          throw new Error(`resource ${uri} returned no text content`);
        }
        return first.text;
      },
      close: async () => {
        await client.close();
      },
    };
    const result = await exerciseSession(cell, unified, provingGround);
    strictStdio?.assertCleanStdout();
    return result;
  } catch (err) {
    const stderrText = getStderr().trim();
    if (stderrText) {
      const baseMsg = err instanceof Error ? err.message : String(err);
      throw new MatrixCellError(cell, `${baseMsg}\nstderr:\n${stderrText}`, err);
    }
    throw err;
  } finally {
    await cleanup();
  }
}

export interface NegotiationReport {
  readonly unsupportedOlderReplyVersion: string;
  readonly unknownNewerReplyVersion: string;
  readonly missingMetaRejected: boolean;
  readonly staleMetaRejected: boolean;
}

/**
 * Verifies the three MCP version negotiation edge cases from ADR 0070 over
 * Streamable HTTP against `goodfetch-collie mcp`:
 * - unsupported older revision (`2024-11-05`) -> server answers its default supported revision (`2025-11-25`)
 * - unknown newer revision (`2099-01-01`) -> server answers `2025-11-25` on `initialize`
 * - `2026-07-28` request with missing or stale `_meta["io.modelcontextprotocol/protocolVersion"]` -> rejected
 */
export async function runHttpNegotiationCases(
  binary: string = collieBinaryPath(),
  baseArgs: readonly string[] = ["mcp", "--attached"],
): Promise<NegotiationReport> {
  const srv = await startCollieHttp(binary, baseArgs);
  try {
    const postJsonRpc = async (
      body: Record<string, unknown>,
      extraHeaders: Record<string, string> = {},
    ): Promise<{ status: number; json: Record<string, unknown> | undefined }> => {
      const res = await fetch(srv.address, {
        method: "POST",
        headers: {
          "content-type": "application/json",
          accept: "application/json, text/event-stream",
          authorization: `Bearer ${srv.token}`,
          ...extraHeaders,
        },
        body: JSON.stringify(body),
      });
      const text = await res.text();
      const trimmed = text.trim();
      let parsed: Record<string, unknown> | undefined;
      if (trimmed.startsWith("{")) {
        parsed = parseJsonObject(trimmed);
      } else {
        // Parse first non-empty SSE `data: {...}` line (skipping SSE priming `data:` events).
        const dataLine = trimmed
          .split("\n")
          .map((l) => l.trim())
          .find((l) => l.startsWith("data:") && l.slice("data:".length).trim().startsWith("{"));
        if (dataLine) {
          parsed = parseJsonObject(dataLine.slice("data:".length).trim());
        }
      }
      return { status: res.status, json: parsed };
    };

    const readProtocolVersion = (
      reply: { status: number; json: Record<string, unknown> | undefined },
      label: string,
    ): string => {
      const result = reply.json?.["result"];
      const version = isRecord(result) ? result["protocolVersion"] : undefined;
      if (typeof version !== "string") {
        throw new Error(`${label} initialize gave no protocolVersion: ${JSON.stringify(reply)}`);
      }
      return version;
    };

    // 1. Unsupported older revision (`2024-11-05`) on `initialize`
    const older = await postJsonRpc({
      jsonrpc: "2.0",
      id: 1,
      method: "initialize",
      params: {
        protocolVersion: "2024-11-05",
        capabilities: {},
        clientInfo: { name: "negotiation-older", version: "1.0.0" },
      },
    });
    const olderVersion = readProtocolVersion(older, "older revision");

    // 2. Unknown newer revision (`2099-01-01`) on `initialize`
    const newer = await postJsonRpc({
      jsonrpc: "2.0",
      id: 2,
      method: "initialize",
      params: {
        protocolVersion: "2099-01-01",
        capabilities: {},
        clientInfo: { name: "negotiation-newer", version: "1.0.0" },
      },
    });
    const newerVersion = readProtocolVersion(newer, "newer revision");

    // 3. `2026-07-28` request with missing `_meta["io.modelcontextprotocol/protocolVersion"]`
    const missingMeta = await postJsonRpc({
      jsonrpc: "2.0",
      id: 3,
      method: "tools/list",
      params: {},
    });
    const missingMetaRejected =
      missingMeta.status >= 400 || missingMeta.json?.["error"] !== undefined;

    // 4. `2026-07-28` request with stale `_meta["io.modelcontextprotocol/protocolVersion"]`
    const staleMeta = await postJsonRpc({
      jsonrpc: "2.0",
      id: 4,
      method: "tools/list",
      params: {
        _meta: {
          [PROTOCOL_VERSION_META_KEY]: "2024-11-05",
        },
      },
    });
    const staleMetaRejected = staleMeta.status >= 400 || staleMeta.json?.["error"] !== undefined;

    return {
      unsupportedOlderReplyVersion: olderVersion,
      unknownNewerReplyVersion: newerVersion,
      missingMetaRejected,
      staleMetaRejected,
    };
  } finally {
    await srv.close();
  }
}
