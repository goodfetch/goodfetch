// The testing kit (ADRs 0069, 0095 and 0105) exports `TestEngineOptions`
// and `TestEngine` from `@goodfetch/collie-client/testing`. The two Product
// packages share the lifecycle through `@goodfetch/collie-client/runtime`. A
// Product's kit starts an Attached engine in a temporary Goodfetch home,
// which closing it removes, with a cleared environment, `egress.offline`
// and `browser_cache.read_only` on, short durations and no project file
// unless the test names one; every host its `network.resolve` maps to
// loopback alone is the only one a Run's requests reach, live. Importing it
// reads, patches and logs nothing (ADR 0078). Rust's `testing` module of
// `goodfetch-collie-client` and Python's `goodfetch_collie_client.testing`
// are its twins.
import { access, mkdtemp, rm } from "node:fs/promises";
import { BlockList, isIP } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import type { Connection } from "./connection.ts";
import { HOME_VARIABLE, homeOf, lineOf } from "./engine-choice.ts";
import { RunNotFoundError, ValueInvalidError } from "./generated/errors.ts";
import type { Settings } from "./generated/settings.ts";
import { BROWSERS_PATH_VARIABLE, browserCache } from "./installed-executables.ts";
import { processEnvironment } from "./product-connection.ts";

/**
 * How long the test engine's calls wait where the catalog's defaults wait
 * 30 s, in milliseconds: a page's actions, navigations, waits and first
 * bytes, and a Run's close, so a test that went wrong fails in seconds. A
 * test's own settings take the place of each.
 */
const SHORT = 5_000;

/** The loopback addresses, IPv4-mapped IPv6 ones included, which `BlockList` matches. */
const LOOPBACK = new BlockList();
LOOPBACK.addSubnet("127.0.0.0", 8, "ipv4");
LOOPBACK.addAddress("::1", "ipv6");

/** What a test engine starts with, each left out for the kit's isolations alone. */
export interface TestEngineOptions {
  /**
   * The connection's settings, over the kit's: `network.resolve`'s hosts
   * mapped to loopback alone are the hosts its Runs reach, live, and a key
   * it gives, such as `timeout.navigation`, takes the place of the kit's.
   */
  readonly settings?: Settings | undefined;
  /**
   * The environment map the kit reads `GOODFETCH_HOME`,
   * `GOODFETCH_BROWSERS_PATH` and its Product's engine-path variable from,
   * and no other variable, in place of the process's own, read at
   * `start()` and never at import; the engine's own environment stays
   * cleared.
   */
  readonly env?: Readonly<Record<string, string>> | undefined;
  /**
   * The project file to read (ADR 0083), a relative one from the working
   * directory, in place of none.
   */
  readonly project?: string | undefined;
}

/**
 * A person's answer about an uncertain Effect on a `TestEngine` (ADRs 0029 and
 * 0106): exists in the testing kit only.
 */
export type ReconciliationAnswer = "happened" | "did_not_happen";

/**
 * A Product's test engine, whose connection `C` is the Product's own
 * Connection type: closing it closes the connection, then removes its
 * temporary Goodfetch home; `await using` closes it.
 */
export interface TestEngine<C> extends AsyncDisposable {
  /** The Product's connection, on which the code under test runs unchanged. */
  readonly connection: C;
  /**
   * Stands for a person's answer (`"happened"` or `"did_not_happen"`) about an
   * uncertain Effect keyed by `key` in `runId` (ADRs 0029 and 0106). Exists in
   * the testing kit only.
   */
  reconcile(runId: string, key: string, answer: ReconciliationAnswer): Promise<void>;
  /**
   * Closes the connection, then removes the temporary Goodfetch home, even
   * when closing the connection rejects.
   */
  close(): Promise<void>;
}

/** What a Product connects its test engine with (ADR 0105). */
interface TestEngineParts {
  readonly engine: "attached";
  /** The engine's private home and runtime, plus the caller's browsers and engine. */
  readonly env: Readonly<Record<string, string>>;
  /** The connection's settings, the test's over the kit's. */
  readonly settings: Settings;
  /** The project file the test named, else `null`, which reads none. */
  readonly project: string | null;
}

/** Starts the Product's Attached engine and owns its temporary Goodfetch home. */
export async function startProductTestEngine<C extends Pick<Connection, "engine" | "close">>({
  options,
  enginePathVariable,
  connect,
}: {
  readonly options: TestEngineOptions;
  readonly enginePathVariable: string;
  readonly connect: (parts: TestEngineParts) => Promise<C>;
}): Promise<TestEngine<C>> {
  const home = await mkdtemp(join(tmpdir(), "goodfetch-test-engine-"));
  try {
    const connection = await connect({
      engine: "attached",
      env: engineEnvironment(options.env ?? processEnvironment(), home, enginePathVariable),
      settings: isolated(options.settings ?? {}),
      project: options.project ?? null,
    });
    async function close(): Promise<void> {
      try {
        await connection.close();
      } finally {
        await removeHome(home);
      }
    }
    return {
      connection,
      reconcile: (runId, key, answer) =>
        reconcileRunEffect(home, connection.engine().version, runId, key, answer),
      close,
      [Symbol.asyncDispose]: close,
    };
  } catch (error) {
    await removeHome(home);
    throw error;
  }
}

/**
 * The engine's environment map, every other variable of `caller` left
 * out: `GOODFETCH_HOME` names `home`, `GOODFETCH_BROWSERS_PATH` the
 * Browser cache of `caller`, its own variable's or its Goodfetch home's,
 * and `enginePathVariable` is as `caller` sets it.
 */
export function engineEnvironment(
  caller: Readonly<Record<string, string>>,
  home: string,
  enginePathVariable: string,
): Record<string, string> {
  const environment: Record<string, string> = { [HOME_VARIABLE]: home };
  // Without a runtime directory the Linux session bus falls back to the
  // user's socket in /run/user, exposing their keychain even with a cleared env.
  if (process.platform === "linux") {
    environment["XDG_RUNTIME_DIR"] = home;
  }
  const callerHome = homeOf(caller);
  const named = caller[BROWSERS_PATH_VARIABLE];
  if (callerHome !== null) {
    environment[BROWSERS_PATH_VARIABLE] = browserCache(callerHome, caller);
  } else if (named !== undefined && named !== "") {
    environment[BROWSERS_PATH_VARIABLE] = named;
  }
  const engine = caller[enginePathVariable];
  if (engine !== undefined && engine !== "") {
    environment[enginePathVariable] = engine;
  }
  return environment;
}

/**
 * `settings` over the kit's isolations, `settings` itself left unchanged:
 * `egress.offline` on, the hosts `network.resolve` maps to loopback alone
 * as the only hosts allowed and the private hosts a page may reach,
 * `browser_cache.read_only` on, so the caller's Browser cache is left as
 * the test found it (issue 3458), and the short durations.
 */
export function isolated(settings: Settings): Settings {
  const loopback = loopbackHosts(settings.network?.resolve);
  return {
    ...settings,
    browserCache: { readOnly: true, ...settings.browserCache },
    egress: {
      offline: true,
      allowedDomains: loopback,
      privateRanges: [...loopback],
      ...settings.egress,
    },
    timeout: {
      action: SHORT,
      navigation: SHORT,
      wait: SHORT,
      firstByte: SHORT,
      close: SHORT,
      ...settings.timeout,
    },
  };
}

/** The hosts `resolve` maps to addresses that are all loopback, sorted. */
function loopbackHosts(
  resolve: { readonly [host: string]: readonly string[] } | undefined,
): string[] {
  return Object.entries(resolve ?? {})
    .filter(([, addresses]) => addresses.length > 0 && addresses.every(isLoopback))
    .map(([host]) => host)
    .toSorted();
}

/** Whether `address` is a loopback IP address, an IPv4-mapped one included. */
function isLoopback(address: string): boolean {
  const version = isIP(address);
  return version !== 0 && LOOPBACK.check(address, version === 4 ? "ipv4" : "ipv6");
}

/** Removes the temporary Goodfetch home `home` and all it holds. */
async function removeHome(home: string): Promise<void> {
  await rm(home, { recursive: true, force: true });
}

/** A row read from `effect_journal` during `TestEngine.reconcile`. */
interface EffectJournalRow {
  readonly entry: number;
  readonly state: string;
  readonly repeatable: number;
}

function readEffectJournalRow(raw: unknown): EffectJournalRow | undefined {
  if (raw === null || typeof raw !== "object") {
    return undefined;
  }
  const record: Record<string, unknown> = { ...raw };
  const { entry, state, repeatable } = record;
  if (typeof entry !== "number" || typeof state !== "string" || typeof repeatable !== "number") {
    return undefined;
  }
  return { entry, state, repeatable };
}

/**
 * Reconciles an uncertain Effect keyed by `key` in `runId`'s Run file inside a
 * `TestEngine`'s temporary `home` (ADRs 0029 and 0106). Exists in the testing
 * kit only; no SDK or engine RPC operation offers it.
 */
async function reconcileRunEffect(
  home: string,
  engineVersion: string,
  runId: string,
  key: string,
  answer: ReconciliationAnswer,
): Promise<void> {
  const runFile = join(home, lineOf(engineVersion), "runs", runId, "run.sqlite");
  try {
    await access(runFile);
  } catch {
    throw new RunNotFoundError(`TestEngine.reconcile: no Run file found for Run "${runId}"`);
  }
  const db = new DatabaseSync(runFile);
  try {
    db.exec("PRAGMA busy_timeout = 5000");
    let row = readEffectJournalRow(
      db
        .prepare(
          "SELECT entry, state, repeatable FROM effect_journal WHERE namespace = '' AND key = ? LIMIT 1",
        )
        .get(key),
    );
    if (row === undefined) {
      row = readEffectJournalRow(
        db
          .prepare(
            "SELECT entry, state, repeatable FROM effect_journal " +
              "WHERE key = ? AND (state = 'uncertain' OR (state = 'sent' AND repeatable = 0)) " +
              "ORDER BY entry LIMIT 1",
          )
          .get(key),
      );
    }
    const isUncertain =
      row !== undefined &&
      (row.state === "uncertain" || (row.state === "sent" && row.repeatable === 0));
    if (!isUncertain || row === undefined) {
      throw new ValueInvalidError(
        `TestEngine.reconcile: Effect "${key}" in Run "${runId}" is not uncertain`,
      );
    }
    if (answer === "happened") {
      db.prepare(
        "UPDATE effect_journal SET state = 'reconciled', reconciled_by = 'test-engine', reconciled_at = ? WHERE entry = ?",
      ).run(new Date().toISOString(), row.entry);
    } else {
      db.prepare("DELETE FROM effect_journal WHERE entry = ?").run(row.entry);
    }
  } finally {
    db.close();
  }
}
