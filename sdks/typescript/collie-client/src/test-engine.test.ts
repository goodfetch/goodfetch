// The testing kit's isolations (ADR 0105): the test engine's lifetime,
// settings and environment. Rust's unit tests of `goodfetch-collie-client`'s and
// `goodfetch-collie`'s `testing` modules and Python's `test_testing_kit.py`
// are their twins.
import { existsSync } from "node:fs";
import { stat } from "node:fs/promises";
import { join } from "node:path";
import { playScript, protocolCounts, type InMemoryTransport } from "@goodfetch/test-support";
import { describe, expect, test } from "vitest";
import { ClientConnection } from "./client-connection.ts";
import { checkDeploymentVariables } from "./deployment-variables.ts";
import { collieErrorClasses, collieOperationNames, type Product } from "./generated/index.ts";
import type { Settings } from "./generated/settings.ts";
import { engineEnvironment, isolated, startProductTestEngine } from "./test-engine.ts";

/** Collie's engine-path variable. */
const ENGINE_PATH = "GOODFETCH_COLLIE_ENGINE_PATH";

/** Runtime variables in the private home on each supported OS (ADR 0024). */
function runtime(home: string): Readonly<Record<string, string>> | undefined {
  const variables: Record<string, Record<string, string>> = {
    linux: { XDG_RUNTIME_DIR: home },
    darwin: {},
    win32: {},
  };
  return variables[process.platform];
}

/** The kit's five durations, in milliseconds. */
const SHORT_TIMEOUTS = {
  action: 5_000,
  navigation: 5_000,
  wait: 5_000,
  firstByte: 5_000,
  close: 5_000,
};

function openScripted(transport: InMemoryTransport, needs: Product): Promise<ClientConnection> {
  return ClientConnection.open({
    transport,
    needs,
    errorClasses: collieErrorClasses,
    operationNames: collieOperationNames,
  });
}

describe("a Product test engine", () => {
  test.for<{ needs: Product; enginePathVariable: string; script: string }>([
    {
      needs: "collie",
      enginePathVariable: ENGINE_PATH,
      script: "connect/refused-not-in-product.json",
    },
    {
      needs: "foxhound",
      enginePathVariable: "GOODFETCH_FOXHOUND_ENGINE_PATH",
      script: "connect/foxhound-refused-by-collie.json",
    },
  ])(
    "cleans the isolated home when opening $needs fails",
    async ({ needs, enginePathVariable, script }) => {
      const played = playScript(script);
      const env = {
        GOODFETCH_HOME: "/caller",
        GOODFETCH_COLLIE_ENGINE_PATH: "/collie",
        GOODFETCH_FOXHOUND_ENGINE_PATH: "/foxhound",
      };
      let home = "";
      const opening = startProductTestEngine({
        enginePathVariable,
        options: { env, project: "project.toml" },
        async connect(parts) {
          home = parts.env["GOODFETCH_HOME"] ?? "";
          expect((await stat(home)).isDirectory()).toBe(true);
          expect(parts.engine).toBe("attached");
          expect(parts.project).toBe("project.toml");
          expect(parts.settings.egress?.offline).toBe(true);
          expect(parts.env).toEqual({
            GOODFETCH_HOME: home,
            ...runtime(home),
            GOODFETCH_BROWSERS_PATH: join("/caller", "browsers"),
            [enginePathVariable]: `/${needs}`,
          });
          return openScripted(played.transport, needs);
        },
      });

      await expect(opening).rejects.toMatchObject({ code: "not_in_product", details: { needs } });
      expect(played.done()).toEqual({ kind: "closed" });
      await expect(stat(home)).rejects.toMatchObject({ code: "ENOENT" });
    },
  );

  test("disposal waits for close and removes the home even when close fails", async () => {
    const played = playScript("run/abort-refused.json");
    const closing = Promise.withResolvers<void>();
    const release = Promise.withResolvers<void>();
    // Let the Scripted engine answer the abort, then hold EOF until we inspect the home.
    const readable = played.transport.readable.pipeThrough(
      new TransformStream<Uint8Array, Uint8Array>({
        flush() {
          closing.resolve();
          return release.promise;
        },
      }),
    );
    let home = "";
    const kit = await startProductTestEngine({
      enginePathVariable: ENGINE_PATH,
      options: { env: {} },
      connect(parts) {
        home = parts.env["GOODFETCH_HOME"] ?? "";
        expect(parts.project).toBeNull();
        return openScripted({ readable, writable: played.transport.writable }, "collie");
      },
    });

    try {
      await kit.connection.start({ runId: "nightly" });
      expect((await stat(home)).isDirectory()).toBe(true);
    } finally {
      const aborting = played.until((messages) =>
        protocolCounts(messages).requests.includes("run.abort"),
      );
      const disposed = kit[Symbol.asyncDispose]();
      try {
        await aborting;
        expect(existsSync(home)).toBe(true);
        await closing.promise;
        expect((await stat(home)).isDirectory()).toBe(true);
      } finally {
        release.resolve();
        await expect(disposed).rejects.toMatchObject({ code: "run_state_unavailable" });
      }
    }
    expect(played.done()).toEqual({ kind: "finished" });
    await expect(stat(home)).rejects.toMatchObject({ code: "ENOENT" });
  });

  test("reconciling an Effect for a missing Run fails with run_not_found", async () => {
    const played = playScript("connect/reached-attached.json");
    await using kit = await startProductTestEngine({
      enginePathVariable: ENGINE_PATH,
      options: { env: {} },
      connect: () => openScripted(played.transport, "collie"),
    });

    await expect(kit.reconcile("missing", "action", "happened")).rejects.toMatchObject({
      code: "run_not_found",
    });
  });
});

test.for([
  { key: "GOODFETCH_🌍🌍🌍🌍🌍", suggestion: { closest: "GOODFETCH_HOME" } },
  { key: "GOODFETCH_🌍🌍🌍🌍🌍🌍", suggestion: {} },
])("deployment spelling suggestions use a code point threshold for $key", ({ key, suggestion }) => {
  expect(() => checkDeploymentVariables({ [key]: "value" })).toThrow(
    expect.objectContaining({ code: "setting_unknown", details: { key, ...suggestion } }),
  );
});

describe("the test engine's settings", () => {
  test("allow and reach only the hosts resolve maps to loopback alone", () => {
    const settings = isolated({
      network: {
        resolve: {
          "app.test": ["127.0.0.1"],
          "api.test": ["::1"],
          "mapped.test": ["::ffff:127.0.0.1"],
          "mixed.test": ["127.0.0.1", "192.0.2.1"],
          "public.test": ["192.0.2.7"],
          "empty.test": [],
        },
      },
    });

    const loopback = ["api.test", "app.test", "mapped.test"];
    expect(settings.egress).toEqual({
      offline: true,
      allowedDomains: loopback,
      privateRanges: loopback,
    });
  });

  test("allow no host with no resolve, and make the five durations short", () => {
    expect(isolated({})).toEqual({
      browserCache: { readOnly: true },
      egress: { offline: true, allowedDomains: [], privateRanges: [] },
      timeout: SHORT_TIMEOUTS,
    });
  });

  test("take a test's own key in place of the kit's, its settings left unchanged", () => {
    const given: Settings = {
      browserCache: { readOnly: false },
      egress: { offline: false, allowedDomains: ["*"] },
      timeout: { navigation: 60_000 },
    };

    const settings = isolated(given);

    expect(settings).toEqual({
      browserCache: { readOnly: false },
      egress: { offline: false, allowedDomains: ["*"], privateRanges: [] },
      timeout: { ...SHORT_TIMEOUTS, navigation: 60_000 },
    });
    expect(given).toEqual({
      browserCache: { readOnly: false },
      egress: { offline: false, allowedDomains: ["*"] },
      timeout: { navigation: 60_000 },
    });
  });
});

describe("the test engine's environment", () => {
  test("holds its home and the caller's browsers and engine alone", () => {
    const caller = {
      GOODFETCH_HOME: "/caller/home",
      [ENGINE_PATH]: "/opt/goodfetch-collie",
      GOODFETCH_URL: "ws://127.0.0.1:1",
      PATH: "/usr/bin",
      XDG_RUNTIME_DIR: "/caller/runtime",
      DBUS_SESSION_BUS_ADDRESS: "unix:path=/caller/runtime/bus",
    };

    expect(engineEnvironment(caller, "/tmp/test-home", ENGINE_PATH)).toEqual({
      GOODFETCH_HOME: "/tmp/test-home",
      ...runtime("/tmp/test-home"),
      GOODFETCH_BROWSERS_PATH: join("/caller/home", "browsers"),
      [ENGINE_PATH]: "/opt/goodfetch-collie",
    });
  });

  test("names the caller's GOODFETCH_BROWSERS_PATH in place of its home's cache", () => {
    const caller = {
      GOODFETCH_HOME: "/caller/home",
      GOODFETCH_BROWSERS_PATH: "/prepared/browsers",
    };

    expect(engineEnvironment(caller, "/tmp/test-home", ENGINE_PATH)).toEqual({
      GOODFETCH_HOME: "/tmp/test-home",
      ...runtime("/tmp/test-home"),
      GOODFETCH_BROWSERS_PATH: "/prepared/browsers",
    });
  });
});
