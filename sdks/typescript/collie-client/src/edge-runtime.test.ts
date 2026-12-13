// The edge rule and runtime detection (ADR 0049, issue #1319): markers are
// passed in as globals and environment maps, never patched onto this process's
// globals (ADR 0062).
import { describe, expect, test } from "vitest";
import { ClientConnection } from "./client-connection.ts";
import {
  detectEdgeRuntime,
  edgeRuntimeOf,
  refuseHandlersOnEdge,
  refuseLocalEngineOnEdge,
  type EdgeGlobals,
  type HandlersCall,
} from "./edge-runtime.ts";
import {
  CapabilityUnavailableError,
  EdgeHandlersUnsupportedError,
  SettingInvalidError,
  collieErrorClasses,
} from "./generated/errors.ts";
import { isRecord } from "./framing.ts";
import { collieOperationClasses, collieOperationNames } from "./generated/operations.ts";
import { settingsOnWire } from "./generated/settings.ts";
import type { EdgeRuntime } from "./generated/types.ts";
import {
  openEngine,
  openOver,
  processEnvironment,
  type ExtraHandlers,
  type ProductPackage,
} from "./product-connection.ts";
import type { Transport } from "./rpc.ts";

/** Deno's globals, its environment holding only `variables`. */
function denoWith(variables: Readonly<Record<string, string>>): EdgeGlobals {
  return { Deno: { env: { get: (name: string) => variables[name] } } };
}

/** An environment map whose entries live only on its prototype, never as own properties. */
function inheritedEnv(proto: Readonly<Record<string, string>>): Readonly<Record<string, string>> {
  const map: Record<string, string> = {};
  Object.setPrototypeOf(map, proto);
  return map;
}

/** A `process.env`-shaped Proxy that throws `PermissionDenied` on every access, as Deno without `--allow-env` does. */
function permissionDeniedEnv(): Readonly<Record<string, string | undefined>> {
  const base: Readonly<Record<string, string | undefined>> = {};
  return new Proxy(base, {
    get() {
      throw new Error("PermissionDenied: Requires env access");
    },
    ownKeys() {
      throw new Error("PermissionDenied: Requires env access to <all>");
    },
    getOwnPropertyDescriptor() {
      throw new Error("PermissionDenied: Requires env access");
    },
  });
}

const CRAWL_START: HandlersCall = {
  operation: "crawl.start",
  names: { "crawl.start": "crawl.start" },
  handlerKind: "crawl_handler",
  handlers: "the crawl's handlers",
};

const ALL_EDGE_RUNTIMES: readonly {
  readonly id: EdgeRuntime;
  readonly label: string;
  readonly globals: EdgeGlobals;
  readonly env?: Readonly<Record<string, string>>;
}[] = [
  {
    id: "cloudflare_workers",
    label: "Cloudflare Workers",
    globals: { navigator: { userAgent: "Cloudflare-Workers" } },
    env: {},
  },
  {
    id: "vercel_edge",
    label: "Vercel's edge runtime",
    globals: { EdgeRuntime: "edge-runtime" },
    env: {},
  },
  {
    id: "vercel_functions",
    label: "Vercel Functions",
    globals: {},
    env: { VERCEL: "1" },
  },
  {
    id: "deno_deploy",
    label: "Deno Deploy",
    globals: {},
    env: { DENO_DEPLOYMENT_ID: "a1b2c3" },
  },
];

const TEST_PRODUCT: ProductPackage = {
  needs: "collie",
  name: "Collie",
  package: "@goodfetch/collie",
  executable: "collie",
  enginePathVariable: "GOODFETCH_COLLIE_ENGINE_PATH",
  errorClasses: collieErrorClasses,
  operationNames: collieOperationNames,
  operationClasses: collieOperationClasses,
  moduleUrl: import.meta.url,
  settingsOnWire,
};

/** The error `run` throws synchronously, or `undefined` when it passes. */
function thrownBy(run: () => void): unknown {
  try {
    run();
  } catch (error) {
    return error;
  }
  return undefined;
}

/** The error `promise` rejects with, or `undefined` when it resolves. */
async function rejectedBy(promise: Promise<unknown>): Promise<unknown> {
  try {
    await promise;
  } catch (error) {
    return error;
  }
  return undefined;
}

/**
 * An in-memory JSON-RPC transport that records every client request and
 * answers `hello` and each configured operation, proving no engine call is
 * refused locally when allowed.
 */
function scriptedTransport(answers: Readonly<Record<string, unknown>>): {
  readonly transport: Transport;
  readonly methods: string[];
} {
  const methods: string[] = [];
  const encoder = new TextEncoder();
  const decoder = new TextDecoder();
  let controller: ReadableStreamDefaultController<Uint8Array> | undefined;
  let buffer = "";

  const readable = new ReadableStream<Uint8Array>({
    start(ctrl) {
      controller = ctrl;
    },
  });

  const writable = new WritableStream<Uint8Array>({
    write(chunk) {
      buffer += decoder.decode(chunk, { stream: true });
      const lines = buffer.split("\n");
      buffer = lines.pop() ?? "";
      for (const line of lines) {
        if (line.trim() === "") continue;
        const parsed: unknown = JSON.parse(line);
        if (!isRecord(parsed) || typeof parsed["method"] !== "string") continue;
        const method = parsed["method"];
        methods.push(method);
        const id = parsed["id"];
        if (typeof id !== "number" && typeof id !== "string") continue;
        const result =
          method === "hello"
            ? {
                protocol_version: "0.1",
                product: "collie",
                product_version: "0.0.0",
                engine_instance: "edge-test-instance",
              }
            : (answers[method] ?? {});
        controller?.enqueue(encoder.encode(`${JSON.stringify({ jsonrpc: "2.0", id, result })}\n`));
      }
    },
    close() {
      controller?.close();
    },
  });

  return { transport: { readable, writable }, methods };
}

describe("the edge runtime a program runs on", { tags: ["story:13-43", "story:11-7"] }, () => {
  test("is Cloudflare Workers by workerd's user agent", () => {
    expect(edgeRuntimeOf({ navigator: { userAgent: "Cloudflare-Workers" } })).toBe(
      "cloudflare_workers",
    );
  });

  test("is Vercel's edge runtime by its `EdgeRuntime` global", () => {
    expect(edgeRuntimeOf({ EdgeRuntime: "edge-runtime" })).toBe("vercel_edge");
    expect(edgeRuntimeOf({ EdgeRuntime: "edge-runtime" }, { VERCEL: "1" })).toBe("vercel_edge");
    expect(edgeRuntimeOf({ EdgeRuntime: "" })).toBeUndefined();
  });

  test("is Vercel Functions only when `VERCEL` is enabled, never `0`, `false`, empty, or inherited", () => {
    expect(edgeRuntimeOf({}, { VERCEL: "1" })).toBe("vercel_functions");
    expect(edgeRuntimeOf({}, { VERCEL: "true" })).toBe("vercel_functions");
    expect(edgeRuntimeOf({}, { VERCEL: "" })).toBeUndefined();
    expect(edgeRuntimeOf({}, { VERCEL: "0" })).toBeUndefined();
    expect(edgeRuntimeOf({}, { VERCEL: "false" })).toBeUndefined();
    expect(edgeRuntimeOf({}, { VERCEL: "FALSE" })).toBeUndefined();
    expect(edgeRuntimeOf({}, inheritedEnv({ VERCEL: "1" }))).toBeUndefined();
    expect(detectEdgeRuntime(inheritedEnv({ VERCEL: "1" }), {})).toBeUndefined();
    expect(edgeRuntimeOf({ process: { env: inheritedEnv({ VERCEL: "1" }) } })).toBeUndefined();
  });

  test("is Deno Deploy by its deployment ID", () => {
    expect(edgeRuntimeOf({}, { DENO_DEPLOYMENT_ID: "a1b2c3" })).toBe("deno_deploy");
    expect(edgeRuntimeOf({}, { DENO_DEPLOYMENT_ID: "" })).toBeUndefined();
    expect(edgeRuntimeOf({}, inheritedEnv({ DENO_DEPLOYMENT_ID: "a1b2c3" }))).toBeUndefined();
    expect(detectEdgeRuntime(inheritedEnv({ DENO_DEPLOYMENT_ID: "a1b2c3" }), {})).toBeUndefined();
    expect(edgeRuntimeOf(denoWith({ DENO_DEPLOYMENT_ID: "a1b2c3" }))).toBe("deno_deploy");
  });

  test("is none on this Node process", () => {
    expect(edgeRuntimeOf(globalThis)).toBeUndefined();
    expect(edgeRuntimeOf({}, {})).toBeUndefined();
    expect(detectEdgeRuntime({}, {})).toBeUndefined();
  });

  test("is none on Deno outside Deploy, even where Deno refuses to read the environment", () => {
    expect(edgeRuntimeOf(denoWith({}))).toBeUndefined();
    const refusing: EdgeGlobals = {
      Deno: {
        env: {
          get: () => {
            throw new Error("Requires env access to DENO_DEPLOYMENT_ID");
          },
        },
      },
    };
    expect(edgeRuntimeOf(refusing)).toBeUndefined();
  });

  test("does not throw PermissionDenied when process.env refuses access, and still checks Deno.env", async () => {
    const refusingEnv = permissionDeniedEnv();
    expect(detectEdgeRuntime(undefined, { process: { env: refusingEnv } })).toBeUndefined();
    expect(
      detectEdgeRuntime(undefined, {
        process: { env: refusingEnv },
        Deno: { env: { get: (name) => (name === "DENO_DEPLOYMENT_ID" ? "dep-1" : undefined) } },
      }),
    ).toBe("deno_deploy");
    expect(processEnvironment({ process: { env: refusingEnv } })).toEqual({});

    const explicitRemoteErr = await rejectedBy(
      openEngine(
        TEST_PRODUCT,
        { engine: { url: "not-a-valid-url", token: "tok" }, project: null },
        undefined,
        { process: { env: refusingEnv } },
      ),
    );
    expect(explicitRemoteErr).toBeInstanceOf(SettingInvalidError);

    const denoHandlerErr = await rejectedBy(
      openEngine(
        TEST_PRODUCT,
        {
          engine: { url: "ws://127.0.0.1:1", token: "tok" },
          project: null,
          extractors: { own: async () => ({ markdown: "", metadata: {}, text: "" }) },
        },
        undefined,
        {
          process: { env: refusingEnv },
          Deno: { env: { get: (name) => (name === "DENO_DEPLOYMENT_ID" ? "dep-1" : undefined) } },
        },
      ),
    );
    expect(denoHandlerErr).toBeInstanceOf(EdgeHandlersUnsupportedError);
    expect(denoHandlerErr).toMatchObject({
      code: "edge_handlers_unsupported",
      details: { handler_kind: "plugin", runtime: "deno_deploy", operation: "connect" },
    });
  });

  test("honors an explicit empty env map without leaking Deno.env", () => {
    expect(detectEdgeRuntime({}, denoWith({ DENO_DEPLOYMENT_ID: "a1b2c3" }))).toBeUndefined();
  });
});

describe(
  "code the engine would call while no call is in flight, asked for on an edge runtime",
  { tags: ["story:13-43", "story:11-7", "error:edge_handlers_unsupported"] },
  () => {
    test("fails with `edge_handlers_unsupported`, naming a Recipe on the Daemon", () => {
      const refused = thrownBy(() =>
        refuseHandlersOnEdge(CRAWL_START, { EdgeRuntime: "edge-runtime" }),
      );

      expect(refused).toBeInstanceOf(EdgeHandlersUnsupportedError);
      expect(refused).toMatchObject({
        code: "edge_handlers_unsupported",
        group: "program",
        retryable: false,
        operation: "crawl.start",
        message: expect.stringMatching(
          /^crawl\.start: the crawl's handlers .*Recipe on the Daemon/,
        ),
        fix: expect.stringContaining("Recipe on the Daemon"),
        details: {
          handler_kind: "crawl_handler",
          runtime: "vercel_edge",
          operation: "crawl.start",
        },
        typedDetails: {
          handlerKind: "crawl_handler",
          runtime: "vercel_edge",
        },
      });
    });

    for (const runtime of ALL_EDGE_RUNTIMES) {
      test(`on ${runtime.label}: refuses Plugin map, modelProviders and resolveSecret with caller spelling, handler_kind, runtime and operation`, () => {
        const cases = [
          {
            handlerKind: "plugin" as const,
            option: "extractors",
          },
          {
            handlerKind: "model_provider" as const,
            option: "modelProviders",
          },
          {
            handlerKind: "resolve_secret" as const,
            option: "resolveSecret",
          },
        ];

        for (const item of cases) {
          const refused = thrownBy(() =>
            refuseHandlersOnEdge(
              {
                operation: "connect",
                names: collieOperationNames,
                handlerKind: item.handlerKind,
                handlers: `\`${item.option}\``,
                ...(runtime.env === undefined ? {} : { env: runtime.env }),
              },
              runtime.globals,
            ),
          );

          expect(refused).toBeInstanceOf(EdgeHandlersUnsupportedError);
          expect(refused).toMatchObject({
            code: "edge_handlers_unsupported",
            group: "program",
            retryable: false,
            operation: "connect",
            message: expect.stringContaining(item.option),
            fix: expect.stringContaining("Recipe"),
            details: {
              handler_kind: item.handlerKind,
              runtime: runtime.id,
              operation: "connect",
            },
            typedDetails: {
              handlerKind: item.handlerKind,
              runtime: runtime.id,
            },
          });
        }
      });
    }

    for (const runtime of ALL_EDGE_RUNTIMES) {
      test(`openEngine on ${runtime.id} refuses Plugin map, modelProviders, resolveSecret, fetchBackends and sinks before any message`, async () => {
        const remote = { url: "ws://127.0.0.1:1", token: "unused-token" };

        const pluginErr = await rejectedBy(
          openEngine(
            TEST_PRODUCT,
            {
              engine: remote,
              env: runtime.env,
              project: null,
              extractors: { own: async () => ({ markdown: "", metadata: {}, text: "" }) },
            },
            undefined,
            runtime.globals,
          ),
        );
        expect(pluginErr).toBeInstanceOf(EdgeHandlersUnsupportedError);
        expect(pluginErr).toMatchObject({
          code: "edge_handlers_unsupported",
          operation: "connect",
          message: expect.stringContaining("extractors"),
          fix: expect.stringContaining("Recipe"),
          details: { handler_kind: "plugin", runtime: runtime.id, operation: "connect" },
          typedDetails: { handlerKind: "plugin", runtime: runtime.id },
        });

        const modelErr = await rejectedBy(
          openEngine(
            TEST_PRODUCT,
            {
              engine: remote,
              env: runtime.env,
              project: null,
              modelProviders: {
                own: async () => ({ text: "" }),
              },
            },
            undefined,
            runtime.globals,
          ),
        );
        expect(modelErr).toBeInstanceOf(EdgeHandlersUnsupportedError);
        expect(modelErr).toMatchObject({
          code: "edge_handlers_unsupported",
          operation: "connect",
          message: expect.stringContaining("modelProviders"),
          fix: expect.stringContaining("Recipe"),
          details: { handler_kind: "model_provider", runtime: runtime.id, operation: "connect" },
          typedDetails: { handlerKind: "model_provider", runtime: runtime.id },
        });

        const secretErr = await rejectedBy(
          openEngine(
            TEST_PRODUCT,
            {
              engine: remote,
              env: runtime.env,
              project: null,
              resolveSecret: async () => "value",
            },
            undefined,
            runtime.globals,
          ),
        );
        expect(secretErr).toBeInstanceOf(EdgeHandlersUnsupportedError);
        expect(secretErr).toMatchObject({
          code: "edge_handlers_unsupported",
          operation: "connect",
          message: expect.stringContaining("resolveSecret"),
          fix: expect.stringContaining("Recipe"),
          details: { handler_kind: "resolve_secret", runtime: runtime.id, operation: "connect" },
          typedDetails: { handlerKind: "resolve_secret", runtime: runtime.id },
        });

        const fetchExtra: ExtraHandlers = {
          extraHandlers: { fetch: ["own"] },
          extraOptionNames: { fetch: "fetchBackends" },
        };
        const fetchErr = await rejectedBy(
          openEngine(
            TEST_PRODUCT,
            { engine: remote, env: runtime.env, project: null },
            fetchExtra,
            runtime.globals,
          ),
        );
        expect(fetchErr).toBeInstanceOf(EdgeHandlersUnsupportedError);
        expect(fetchErr).toMatchObject({
          code: "edge_handlers_unsupported",
          operation: "connect",
          message: expect.stringContaining("fetchBackends"),
          fix: expect.stringContaining("Recipe"),
          details: { handler_kind: "plugin", runtime: runtime.id, operation: "connect" },
          typedDetails: { handlerKind: "plugin", runtime: runtime.id },
        });

        const sinkExtra: ExtraHandlers = {
          extraHandlers: { fetch: [], sink: ["own"] },
          extraOptionNames: { fetch: "fetchBackends", sink: "sinks" },
        };
        const sinkErr = await rejectedBy(
          openEngine(
            TEST_PRODUCT,
            { engine: remote, env: runtime.env, project: null },
            sinkExtra,
            runtime.globals,
          ),
        );
        expect(sinkErr).toBeInstanceOf(EdgeHandlersUnsupportedError);
        expect(sinkErr).toMatchObject({
          code: "edge_handlers_unsupported",
          operation: "connect",
          message: expect.stringContaining("sinks"),
          fix: expect.stringContaining("Recipe"),
          details: { handler_kind: "plugin", runtime: runtime.id, operation: "connect" },
          typedDetails: { handlerKind: "plugin", runtime: runtime.id },
        });
      });
    }

    test("honors an explicit held non-edge runtime: undefined without re-probing globals, while direct calls without runtime still read process.env", () => {
      expect(
        thrownBy(() =>
          refuseHandlersOnEdge(
            { ...CRAWL_START, runtime: undefined },
            denoWith({ DENO_DEPLOYMENT_ID: "dep-1" }),
          ),
        ),
      ).toBeUndefined();
      expect(
        thrownBy(() =>
          refuseHandlersOnEdge(
            { ...CRAWL_START, runtime: undefined },
            { EdgeRuntime: "edge-runtime", process: { env: { VERCEL: "1" } } },
          ),
        ),
      ).toBeUndefined();

      const vercelRefused = thrownBy(() =>
        refuseHandlersOnEdge(CRAWL_START, { process: { env: { VERCEL: "1" } } }),
      );
      expect(vercelRefused).toBeInstanceOf(EdgeHandlersUnsupportedError);
      expect(vercelRefused).toMatchObject({
        code: "edge_handlers_unsupported",
        details: { handler_kind: "crawl_handler", runtime: "vercel_functions" },
      });

      const denoRefused = thrownBy(() =>
        refuseHandlersOnEdge(CRAWL_START, { process: { env: { DENO_DEPLOYMENT_ID: "dep-1" } } }),
      );
      expect(denoRefused).toBeInstanceOf(EdgeHandlersUnsupportedError);
      expect(denoRefused).toMatchObject({
        code: "edge_handlers_unsupported",
        details: { handler_kind: "crawl_handler", runtime: "deno_deploy" },
      });
    });

    test("passes on this Node process", async () => {
      expect(thrownBy(() => refuseHandlersOnEdge(CRAWL_START))).toBeUndefined();

      const { transport, methods } = scriptedTransport({});
      const connection = await openOver(TEST_PRODUCT, transport, {
        extractors: { own: async () => ({ markdown: "", metadata: {}, text: "" }) },
        modelProviders: {
          own: async () => ({ text: "" }),
        },
        resolveSecret: async () => "value",
      });
      try {
        expect(connection.edgeRuntime()).toBeUndefined();
        expect(methods).toEqual(["hello"]);
      } finally {
        await connection.close();
      }
    });
  },
);

describe(
  "engine: attached and engine: daemon on an edge runtime",
  { tags: ["story:13-43"] },
  () => {
    for (const runtime of ALL_EDGE_RUNTIMES) {
      test(`on ${runtime.label}: engine: attached and engine: daemon fail with capability_unavailable naming engine and the runtime`, () => {
        for (const choice of ["attached", "daemon"] as const) {
          const refused = thrownBy(() =>
            refuseLocalEngineOnEdge(choice, runtime.id, collieOperationNames),
          );

          expect(refused).toBeInstanceOf(CapabilityUnavailableError);
          expect(refused).toMatchObject({
            code: "capability_unavailable",
            group: "unavailable",
            retryable: false,
            operation: "connect",
            message: expect.stringMatching(new RegExp(`engine.*${choice}.*${runtime.id}`)),
            details: {
              key: "engine",
              layer: "run",
              kind: choice,
              runtime: runtime.id,
            },
            typedDetails: {
              key: "engine",
              layer: "run",
              kind: choice,
            },
          });
        }

        const autoWithoutUrl = thrownBy(() =>
          refuseLocalEngineOnEdge("auto", runtime.id, collieOperationNames),
        );
        expect(autoWithoutUrl).toBeInstanceOf(CapabilityUnavailableError);
        expect(autoWithoutUrl).toMatchObject({
          code: "capability_unavailable",
          group: "unavailable",
          retryable: false,
          operation: "connect",
          message: expect.stringMatching(new RegExp(`engine.*auto.*GOODFETCH_URL.*${runtime.id}`)),
          details: {
            key: "engine",
            layer: "run",
            kind: "auto",
            runtime: runtime.id,
          },
          typedDetails: {
            key: "engine",
            layer: "run",
            kind: "auto",
          },
        });
        expect(
          thrownBy(() =>
            refuseLocalEngineOnEdge("auto", runtime.id, collieOperationNames, {
              GOODFETCH_URL: "",
            }),
          ),
        ).toBeInstanceOf(CapabilityUnavailableError);
        expect(
          thrownBy(() =>
            refuseLocalEngineOnEdge(
              "auto",
              runtime.id,
              collieOperationNames,
              inheritedEnv({ GOODFETCH_URL: "wss://daemon.example.com" }),
            ),
          ),
        ).toBeInstanceOf(CapabilityUnavailableError);
        expect(
          thrownBy(() =>
            refuseLocalEngineOnEdge("auto", runtime.id, collieOperationNames, {
              GOODFETCH_URL: "wss://daemon.example.com",
            }),
          ),
        ).toBeUndefined();
        expect(
          thrownBy(() =>
            refuseLocalEngineOnEdge(
              { url: "wss://daemon.example.com", token: "tok" },
              runtime.id,
              collieOperationNames,
            ),
          ),
        ).toBeUndefined();
      });
    }

    for (const runtime of ALL_EDGE_RUNTIMES) {
      test(`openEngine on ${runtime.id} fails with capability_unavailable for attached, daemon, and auto/omitted without GOODFETCH_URL before touching the host`, async () => {
        for (const choice of ["attached", "daemon", "auto", undefined] as const) {
          const expectedKind = choice ?? "auto";
          const refused = await rejectedBy(
            openEngine(
              TEST_PRODUCT,
              {
                ...(choice === undefined ? {} : { engine: choice }),
                env: runtime.env,
                project: null,
              },
              undefined,
              runtime.globals,
            ),
          );

          expect(refused).toBeInstanceOf(CapabilityUnavailableError);
          expect(refused).toMatchObject({
            code: "capability_unavailable",
            operation: "connect",
            message: expect.stringMatching(new RegExp(`engine.*${expectedKind}.*${runtime.id}`)),
            details: { key: "engine", layer: "run", kind: expectedKind, runtime: runtime.id },
            typedDetails: { key: "engine", layer: "run", kind: expectedKind },
          });
        }

        const withUrlErr = await rejectedBy(
          openEngine(
            TEST_PRODUCT,
            {
              env: { ...runtime.env, GOODFETCH_URL: "wss://daemon.example.com" },
              project: null,
            },
            undefined,
            runtime.globals,
          ),
        );
        expect(withUrlErr).toBeInstanceOf(SettingInvalidError);
        expect(withUrlErr).toMatchObject({
          code: "setting_invalid",
          details: { key: "GOODFETCH_TOKEN" },
        });
      });
    }
  },
);

describe(
  "request-scoped handlers on an edge Connection are not refused",
  { tags: ["story:13-43"] },
  () => {
    for (const runtime of ALL_EDGE_RUNTIMES) {
      test(`on ${runtime.label}: page.on, page.route, session.route, login (session.on_login) and locator actions reach the engine`, async () => {
        const { transport, methods } = scriptedTransport({
          "run.start": { run_id: "run-edge-1", started_as: "new" },
          "run.new_page": { page_id: "page-edge-1", session_id: "sess-edge-1" },
          "page.on": {},
          "page.route": {},
          "session.route": {},
          "session.on_login": {},
          "locator.click": {},
          "run.stop": { run_id: "run-edge-1", status: "stopped" },
        });
        const connection = await ClientConnection.open({
          transport,
          needs: "collie",
          errorClasses: collieErrorClasses,
          operationNames: collieOperationNames,
          edgeRuntime: runtime.id,
        });
        try {
          expect(connection.edgeRuntime()).toBe(runtime.id);
          const run = await connection.start();
          const page = await run.newPage();

          const sub = page.on("console", () => {});
          sub.close();

          await connection.call("page.route", {
            page_id: "page-edge-1",
            url: "https://example.com/*",
          });
          await connection.call("session.route", {
            session_id: "sess-edge-1",
            url: "https://example.com/*",
          });
          await connection.call("session.on_login", {
            session_id: "sess-edge-1",
          });
          await page.locator("button").click();

          expect(methods).toEqual(
            expect.arrayContaining([
              "page.on",
              "page.route",
              "session.route",
              "session.on_login",
              "locator.click",
            ]),
          );
        } finally {
          await connection.close();
        }
      });
    }
  },
);
