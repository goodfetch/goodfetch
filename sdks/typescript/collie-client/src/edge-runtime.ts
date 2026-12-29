// Edge and serverless runtimes are Clients only (ADR 0049): Cloudflare Workers,
// Vercel Functions (Edge or Node.js runtime) and Deno Deploy end what a program
// runs with its request, so code the engine would call while no call of the
// program is in flight (a crawl's handlers, an SDK handler, a Model provider,
// `resolveSecret`, a Hook in code, a lent page) has nowhere to run. A member
// that takes such code refuses it here, before anything is sent, with
// `edge_handlers_unsupported`; that code runs as a Recipe on the Daemon
// instead. `engine: "attached"`, `engine: "daemon"`, and `engine: "auto"`
// without `GOODFETCH_URL` fail there with `capability_unavailable`. The markers
// are read at `connect()` from globals and the environment map, with no Node
// built-in, since an edge runtime has none.
import type { EngineChoice } from "./engine-choice.ts";
import {
  markLocalValidation,
  runtimeMessage,
  spelledOperation,
  type OperationNames,
} from "./goodfetch-error.ts";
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
  readonly process?:
    | { readonly env?: Readonly<Record<string, string | undefined>> | undefined }
    | undefined;
}

/** Whether `value` is a non-empty string. */
function isNonEmpty(value: unknown): value is string {
  return typeof value === "string" && value !== "";
}

/** Whether `VERCEL` enables Vercel Functions (`"1"` or `"true"`, never `""`, `"0"`, or `"false"`). */
function isVercelEnabled(value: unknown): boolean {
  return value === "1" || (typeof value === "string" && value.toLowerCase() === "true");
}

/** Own property `key` of `env`, never prototype-inherited keys. */
function ownEnvValue(
  env: Readonly<Record<string, string | undefined>> | undefined,
  key: string,
): string | undefined {
  if (env === undefined) {
    return undefined;
  }
  return Object.hasOwn(env, key) ? env[key] : undefined;
}

/**
 * Reads a single own variable from `globals.process.env`, returning
 * `undefined` when absent or reading it is refused (such as Deno without
 * `--allow-env`). Never enumerates `process.env`.
 */
function safeProcessEnvVar(globals: EdgeGlobals, key: string): string | undefined {
  try {
    return ownEnvValue(globals.process?.env, key);
  } catch {
    return undefined;
  }
}

/**
 * The edge runtime `globals` and `env` belong to, or `undefined` off one:
 * workerd's user agent, Vercel's non-empty `EdgeRuntime` global, an enabled
 * `VERCEL` in the environment (covering Vercel Functions on Node.js too), or
 * Deno Deploy's `DENO_DEPLOYMENT_ID` in the environment or `Deno.env`.
 *
 * When `env` is explicitly passed (ADR 0062), environment markers are read from
 * `env` alone; when omitted, `VERCEL` and `DENO_DEPLOYMENT_ID` are read safely
 * from `globals.process.env` and `globals.Deno.env`.
 */
export function edgeRuntimeOf(
  globals: EdgeGlobals,
  env?: Readonly<Record<string, string>>,
): EdgeRuntime | undefined {
  if (globals.navigator?.userAgent === "Cloudflare-Workers") {
    return "cloudflare_workers";
  }
  if (isNonEmpty(globals.EdgeRuntime)) {
    return "vercel_edge";
  }
  if (env !== undefined) {
    if (isVercelEnabled(ownEnvValue(env, "VERCEL"))) {
      return "vercel_functions";
    }
    if (isNonEmpty(ownEnvValue(env, "DENO_DEPLOYMENT_ID"))) {
      return "deno_deploy";
    }
    return undefined;
  }
  if (isVercelEnabled(safeProcessEnvVar(globals, "VERCEL"))) {
    return "vercel_functions";
  }
  if (isNonEmpty(safeProcessEnvVar(globals, "DENO_DEPLOYMENT_ID"))) {
    return "deno_deploy";
  }
  if (denoDeploymentId(globals) !== undefined) {
    return "deno_deploy";
  }
  return undefined;
}

/**
 * Detects the edge runtime at `connect()` (ADR 0049): when `env` is explicitly
 * passed (ADR 0062), reads environment markers from `env` alone; when omitted,
 * reads `VERCEL` and `DENO_DEPLOYMENT_ID` safely from `globals.process.env`
 * and falls back to `globals.Deno.env`.
 */
export function detectEdgeRuntime(
  env?: Readonly<Record<string, string>>,
  globals: EdgeGlobals = globalThis,
): EdgeRuntime | undefined {
  return edgeRuntimeOf(globals, env);
}

/** Deno Deploy's deployment ID, or `undefined` outside Deploy or where Deno refuses to read the environment. */
function denoDeploymentId(globals: EdgeGlobals): string | undefined {
  try {
    const id = globals.Deno?.env?.get?.("DENO_DEPLOYMENT_ID");
    return isNonEmpty(id) ? id : undefined;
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
  /** The edge runtime detected at `connect()` and held on the Connection; when the property is present (including `undefined`), its verdict is honored without re-probing `globals` or `env`. */
  readonly runtime?: EdgeRuntime | undefined;
  /** Explicit environment map for direct detection when `runtime` is omitted (ADR 0062). */
  readonly env?: Readonly<Record<string, string>> | undefined;
}

/**
 * Fails with `edge_handlers_unsupported` when `runtime` (held on the
 * Connection) or `globals`/`env` belong to an edge runtime, before the member
 * sends anything; passes anywhere else.
 */
export function refuseHandlersOnEdge(input: HandlersCall, globals: EdgeGlobals = globalThis): void {
  const { operation, names, handlerKind, handlers } = input;
  const runtime = "runtime" in input ? input.runtime : edgeRuntimeOf(globals, input.env);
  if (runtime === undefined) {
    return;
  }
  throw markLocalValidation(
    new EdgeHandlersUnsupportedError(
      runtimeMessage(
        `${handlers} would run after the request, which ${RUNTIME_NAMES[runtime]} ends with what it runs`,
        { operation: spelledOperation(names, operation), fix: FIX },
      ),
      {
        operation,
        fix: FIX,
        details: { handler_kind: handlerKind, runtime, operation },
      },
    ),
  );
}

/**
 * Fails with `capability_unavailable` when `choice` asks for a local engine
 * (`attached`, `daemon`, or `auto` without `GOODFETCH_URL`) on an edge or
 * serverless runtime (ADRs 0049, 0083).
 */
export function refuseLocalEngineOnEdge(
  choice: EngineChoice,
  runtime: EdgeRuntime,
  names: OperationNames,
  env?: Readonly<Record<string, string>>,
): void {
  if (typeof choice === "object") {
    return;
  }
  let subject: string;
  switch (choice) {
    case "auto":
      if (isNonEmpty(ownEnvValue(env, "GOODFETCH_URL"))) {
        return;
      }
      subject = `engine: "auto" without GOODFETCH_URL`;
      break;
    case "attached":
    case "daemon":
      subject = `engine: "${choice}"`;
      break;
    default: {
      const unknown: never = choice;
      return unknown;
    }
  }
  throw new CapabilityUnavailableError(
    runtimeMessage(
      `${subject} is not available on ${RUNTIME_NAMES[runtime]} (${runtime}), which holds no local engine executable and cannot reach a local Daemon`,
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
