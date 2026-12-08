// Edge and serverless runtimes are Clients only (ADR 0049): Cloudflare Workers,
// Vercel Functions (Edge or Node.js runtime) and Deno Deploy end what a program
// runs with its request, so code the engine would call while no call of the
// program is in flight (a crawl's handlers, an SDK handler, a Model provider,
// `resolveSecret`, a Hook in code, a lent page) has nowhere to run. A member
// that takes such code refuses it here, before anything is sent, with
// `edge_handlers_unsupported`; that code runs as a Recipe on the Daemon
// instead. `engine: "attached"` and `engine: "daemon"` fail there with
// `capability_unavailable`. The markers are read at `connect()` from globals
// and the environment map, with no Node built-in, since an edge runtime has
// none.
import type { EngineChoice } from "./engine-choice.ts";
import { runtimeMessage, spelledOperation, type OperationNames } from "./goodfetch-error.ts";
import { CapabilityUnavailableError, EdgeHandlersUnsupportedError } from "./generated/errors.ts";
import type { EdgeHandlerKind, EdgeRuntime } from "./generated/types.ts";

export type { EdgeHandlerKind, EdgeRuntime };

/** Each edge runtime's name in a message. */
const RUNTIME_NAMES: Readonly<Record<EdgeRuntime, string>> = {
  cloudflare_workers: "Cloudflare Workers",
  vercel_edge: "Vercel's edge runtime",
  vercel_functions: "Vercel Functions",
  deno_deploy: "Deno Deploy",
};

const FIX =
  "Run that code as a Recipe on the Daemon, and start or poll its Run from the edge function.";

const LOCAL_ENGINE_FIX =
  "Connect to an Exposed Daemon with `engine: { url, token }` or `GOODFETCH_URL` and `GOODFETCH_TOKEN`.";

/** The globals that tell an edge runtime, as each runtime defines them. */
export interface EdgeGlobals {
  readonly navigator?: { readonly userAgent?: unknown } | undefined;
  readonly EdgeRuntime?: unknown;
  readonly Deno?: { readonly env?: { readonly get?: (name: string) => unknown } } | undefined;
}

/** Whether `value` is a non-empty string. */
function nonEmpty(value: unknown): value is string {
  return typeof value === "string" && value !== "";
}

/**
 * The edge runtime `globals` and `env` belong to, or `undefined` off one:
 * workerd's user agent, Vercel's `EdgeRuntime` global, `VERCEL` in the
 * environment map (covering Vercel Functions on Node.js too), or Deno Deploy's
 * `DENO_DEPLOYMENT_ID` in the environment map or `Deno.env`.
 */
export function edgeRuntimeOf(
  globals: EdgeGlobals,
  env?: Readonly<Record<string, string>>,
): EdgeRuntime | undefined {
  if (globals.navigator?.userAgent === "Cloudflare-Workers") {
    return "cloudflare_workers";
  }
  if (typeof globals.EdgeRuntime === "string") {
    return "vercel_edge";
  }
  if (nonEmpty(env?.["VERCEL"])) {
    return "vercel_functions";
  }
  if (nonEmpty(env?.["DENO_DEPLOYMENT_ID"])) {
    return "deno_deploy";
  }
  if (env === undefined && denoDeploymentId(globals) !== undefined) {
    return "deno_deploy";
  }
  return undefined;
}

/**
 * Detects the edge runtime at `connect()` (ADR 0049): when `env` is explicitly
 * passed (ADR 0062), reads environment markers from `env` alone; when omitted,
 * reads `process.env` (when present) and falls back to `Deno.env`.
 */
export function detectEdgeRuntime(
  env?: Readonly<Record<string, string>>,
  globals: EdgeGlobals = globalThis,
): EdgeRuntime | undefined {
  if (env !== undefined) {
    return edgeRuntimeOf(globals, env);
  }
  const fromProcess = edgeRuntimeOf(globals, safeProcessEnv());
  if (fromProcess !== undefined) {
    return fromProcess;
  }
  return denoDeploymentId(globals) === undefined ? undefined : "deno_deploy";
}

/** `process.env` as a string map when `process` exists, else an empty map. */
function safeProcessEnv(): Readonly<Record<string, string>> {
  if (typeof process === "undefined" || process.env === undefined) {
    return {};
  }
  const result: Record<string, string> = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (value !== undefined) {
      result[key] = value;
    }
  }
  return result;
}

/** Deno Deploy's deployment ID, or `undefined` outside Deploy or where Deno refuses to read the environment. */
function denoDeploymentId(globals: EdgeGlobals): string | undefined {
  try {
    const id = globals.Deno?.env?.get?.("DENO_DEPLOYMENT_ID");
    return nonEmpty(id) ? id : undefined;
  } catch {
    return undefined;
  }
}

/** A member's call that hands the engine code to call while no call is in flight. */
export interface HandlersCall {
  /** The member's operation, by its catalog name, such as `connect` or `crawl.start`. */
  readonly operation: string;
  /** The Product's operation names in TypeScript form, which head the message. */
  readonly names: OperationNames;
  /** The kind of handler refused (`handler_kind` in details), an open value type. */
  readonly handlerKind: EdgeHandlerKind;
  /** The option or handlers in the caller's spelling (ADR 0099), such as `` `extractors` `` or "the crawl's handlers". */
  readonly handlers: string;
  /** The edge runtime detected at `connect()` and held on the Connection; falls back to `edgeRuntimeOf(globals, env)` when omitted. */
  readonly runtime?: EdgeRuntime | undefined;
}

/**
 * Fails with `edge_handlers_unsupported` when `runtime` (held on the
 * Connection) or `globals`/`env` belong to an edge runtime, before the member
 * sends anything; passes anywhere else.
 */
export function refuseHandlersOnEdge(
  { operation, names, handlerKind, handlers, runtime: held }: HandlersCall,
  globals: EdgeGlobals = globalThis,
  env?: Readonly<Record<string, string>>,
): void {
  const runtime = held ?? edgeRuntimeOf(globals, env);
  if (runtime === undefined) {
    return;
  }
  throw new EdgeHandlersUnsupportedError(
    runtimeMessage(
      `${handlers} would run after the request, which ${RUNTIME_NAMES[runtime]} ends with what it runs`,
      { operation: spelledOperation(names, operation), fix: FIX },
    ),
    {
      operation,
      fix: FIX,
      details: { handler_kind: handlerKind, runtime, operation },
    },
  );
}

/**
 * Fails with `capability_unavailable` when `choice` asks for a local engine
 * (`attached` or `daemon`) on an edge or serverless runtime (ADRs 0049, 0083).
 */
export function refuseLocalEngineOnEdge(
  choice: EngineChoice,
  runtime: EdgeRuntime,
  names: OperationNames,
): void {
  if (choice !== "attached" && choice !== "daemon") {
    return;
  }
  throw new CapabilityUnavailableError(
    runtimeMessage(
      `engine: "${choice}" is not available on ${RUNTIME_NAMES[runtime]} (${runtime}), which holds no local engine executable and cannot reach a local Daemon`,
      { operation: spelledOperation(names, "connect"), fix: LOCAL_ENGINE_FIX },
    ),
    {
      operation: "connect",
      fix: LOCAL_ENGINE_FIX,
      details: {
        key: "engine",
        layer: "run",
        kind: choice,
        runtime,
        fix: LOCAL_ENGINE_FIX,
      },
    },
  );
}
