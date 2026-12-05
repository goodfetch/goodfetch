// A scope's `settings` (ADR 0083) on the Scripted engine as the Attached
// engine: `connect()`'s own reach the engine in `hello`, a Run's own sit
// over them in their three states, a key left out inheriting, `null`
// clearing and a value setting, and `explainSettings()` on the Connection
// and on the Run answers what each runs with, naming each key's layer,
// origin, the Durability level whose preset gave it and the layer that
// locked it; each setting the engine refuses says how to fix it, a
// configuration-only key passed in code naming the file that sets it.
import { Collie } from "@goodfetch/collie";
import {
  ClosedError,
  type ExplainedSetting,
  ProgramError,
  RefusedError,
  SettingInvalidError,
  SettingLockedError,
  SettingNotApplicableError,
  SettingUnknownError,
} from "@goodfetch/collie-client";
import {
  type ClientCaseRecord,
  failure,
  recordingLogger,
  scriptedEngineEnv,
  startScriptedDaemon,
  test,
} from "@goodfetch/test-support";
import { describe, expect } from "vitest";

const KEYS = ["checkpoint.interval", "timeout.navigation", "timeout.wait"];

/** The Scripted engine's user configuration and Operator policy files. */
const CONFIGURATION = "/home/user/.config/goodfetch/1/configuration.toml";
const POLICY = "/home/user/.config/goodfetch/1/operator-policy.toml";

/** Each explained setting as its key, value and layer. */
function keyed(settings: readonly ExplainedSetting[]): unknown[] {
  return settings.map(({ key, value, layer }) => [key, value, layer]);
}

/** A Durability level, a key of its preset and a key set in code. */
const SOURCED = ["run_state.batch.sync", "run_state.durability", "timeout.wait"];

/** Each explained setting as its key, value, layer, origin, preset and lock. */
function sourced(settings: readonly ExplainedSetting[]): unknown[] {
  return settings.map(({ key, value, layer, origin, preset, lockedBy }) => [
    key,
    value,
    layer,
    origin ?? null,
    preset ?? null,
    lockedBy ?? null,
  ]);
}

/**
 * What both explanations answer under the Operator policy's lock on
 * `run_state.durability`, with `timeout.wait` at `wait`.
 */
function underTheLock(wait: number): unknown[] {
  const level = { key: "run_state.durability", value: "full" };
  return [
    ["run_state.batch.sync", "each", "operator_policy", null, level, "operator_policy"],
    ["run_state.durability", "full", "operator_policy", null, null, "operator_policy"],
    ["timeout.wait", wait, "run", "settings", null, null],
  ];
}

const SESSION_EXPLAIN_KEYS = [
  "browser.color_scheme",
  "browser.headless",
  "browser.locale",
  "browser.timezone_id",
  "session.source",
  "timeout.wait",
];

/**
 * Each explained setting of a Session as its key, value, layer, origin, lock
 * and `yieldsTo`.
 */
function sessionExplained(settings: readonly ExplainedSetting[]): unknown[] {
  return settings.map(({ key, value, layer, origin, lockedBy, yieldsTo }) => [
    key,
    value,
    layer,
    origin ?? null,
    lockedBy ?? null,
    yieldsTo ?? null,
  ]);
}

async function playSessionExplain(
  open: (logger: ReturnType<typeof recordingLogger>["logger"]) => Promise<Collie>,
  clientCase: ClientCaseRecord,
): Promise<void> {
  const { logger, warned } = recordingLogger();
  const collie = await open(logger);
  const run = await collie.start({
    settings: {
      browser: { colorScheme: "light", locale: "fr-FR", timezoneId: "Europe/Paris" },
    },
  });
  const session = await run.newSession({
    source: { kind: "state_file", path: "auth.json" },
    settings: { browser: { colorScheme: "dark" } },
  });
  const explained = await session.explainSettings(SESSION_EXPLAIN_KEYS);
  await session.close();
  const afterClose = await failure(session.explainSettings(SESSION_EXPLAIN_KEYS));
  await run.finish();
  await collie.close();

  const source = { kind: "state_file", path: "auth.json" };
  const yieldsTo = { key: "session.source", value: source, layer: "run", origin: "argument" };
  await clientCase.check(
    "Session explainSettings() names its own values over its Run's and Connection's, locks, and the identity-fixing setting inherited browser.* values yielded to",
    () =>
      expect(sessionExplained(explained.settings)).toEqual([
        ["browser.color_scheme", "dark", "run", "settings", null, null],
        ["browser.headless", true, "operator_policy", null, "operator_policy", null],
        ["browser.locale", "fr-FR", "run", "settings", null, yieldsTo],
        ["browser.timezone_id", "Europe/Paris", "run", "settings", null, yieldsTo],
        ["session.source", source, "run", "argument", null, null],
        ["timeout.wait", 3_000, "run", "settings", null, null],
      ]),
  );
  await clientCase.check("a closed Session refuses explainSettings() with closed unsent", () => {
    expect(afterClose).toBeInstanceOf(ClosedError);
    expect(afterClose).toBeInstanceOf(ProgramError);
  });
  await clientCase.check(
    "the Scripted engine saw every call as expected, so it wrote no warning",
    () => expect(warned).toEqual([]),
  );
}

describe(
  "A scope's settings on the Scripted engine as the Attached engine",
  { tags: ["hermetic"] },
  () => {
    test(
      "a Run's own settings inherit, clear and set over its Connection's, as explainSettings() answers",
      { tags: ["client_case/settings-three-states", "attached", "story:11-70", "story:11-72"] },
      async ({ testEnv, clientCase }) => {
        const env = scriptedEngineEnv(testEnv, "collie", "run/settings-three-states.json");
        const { logger } = recordingLogger();
        // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078), not a browser's.
        const collie = await Collie.connect({
          env,
          logger,
          settings: {
            timeout: { navigation: 1_000, wait: 3_000 },
            checkpoint: { interval: 60_000 },
          },
        });

        const connection = await collie.explainSettings(KEYS);
        const run = await collie.start({
          settings: { timeout: { wait: 5_000 }, checkpoint: { interval: null } },
        });
        const own = await run.explainSettings(KEYS);
        await run.finish();
        await collie.close();

        await clientCase.check("the Connection explains the settings its hello carried", () =>
          expect(keyed(connection.settings)).toEqual([
            ["checkpoint.interval", 60_000, "run"],
            ["timeout.navigation", 1_000, "run"],
            ["timeout.wait", 3_000, "run"],
          ]),
        );
        await clientCase.check(
          "the Run inherits what it leaves out, clears with null and sets with a value",
          () =>
            expect(keyed(own.settings)).toEqual([
              ["checkpoint.interval", null, "run"],
              ["timeout.navigation", 1_000, "run"],
              ["timeout.wait", 5_000, "run"],
            ]),
        );
      },
    );

    test(
      "explainSettings() names each key's layer, origin, the preset that gave it and the layer that locked it",
      { tags: ["client_case/settings-explained-with-their-source", "attached", "story:11-74"] },
      async ({ testEnv, clientCase }) => {
        const env = scriptedEngineEnv(
          testEnv,
          "collie",
          "run/settings-explained-with-their-source.json",
        );
        const { logger } = recordingLogger();
        // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078), not a browser's.
        const collie = await Collie.connect({
          env,
          logger,
          settings: { timeout: { wait: 3_000 } },
        });

        const connection = await collie.explainSettings(SOURCED);
        const run = await collie.start({ settings: { timeout: { wait: 5_000 } } });
        const own = await run.explainSettings(SOURCED);
        await run.finish();
        await collie.close();

        await clientCase.check(
          "the Connection names the preset a key came from, the lock on its level and a key's origin",
          () => expect(sourced(connection.settings)).toEqual(underTheLock(3_000)),
        );
        await clientCase.check("the Run explains the same sources over its own value", () =>
          expect(sourced(own.settings)).toEqual(underTheLock(5_000)),
        );
      },
    );

    test(
      "Session explainSettings() reports value, layer, origin, lock and the identity-fixing setting",
      { tags: ["client_case/session-settings-explained", "attached", "story:11-74"] },
      async ({ testEnv, clientCase }) => {
        const env = scriptedEngineEnv(testEnv, "collie", "run/session-settings-explained.json");
        await playSessionExplain(
          // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078), not a browser's.
          (logger) => Collie.connect({ env, logger, settings: { timeout: { wait: 3_000 } } }),
          clientCase,
        );
      },
    );

    test(
      "Session explainSettings() reports value, layer, origin, lock and the identity-fixing setting (daemon)",
      { tags: ["client_case/session-settings-explained", "daemon", "story:11-74"] },
      async ({ testEnv, processes, clientCase }) => {
        const daemon = await startScriptedDaemon(
          testEnv,
          processes,
          "run/session-settings-explained-from-a-daemon.json",
          "socket",
        );
        await playSessionExplain(
          (logger) =>
            // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078), not a browser's.
            Collie.connect({
              engine: "daemon",
              env: testEnv.env,
              logger,
              settings: { timeout: { wait: 3_000 } },
            }),
          clientCase,
        );
        const exit = await daemon.exit;
        await clientCase.check("the Daemon played its script through", () =>
          expect(exit).toMatchObject({ code: 0 }),
        );
      },
    );

    test(
      "each setting the engine refuses says how to fix it, a configuration-only key naming its file",
      {
        tags: [
          "client_case/settings-refusals-say-how-to-fix",
          "attached",
          "story:11-71",
          "story:11-76",
          "error:setting_not_applicable",
          "error:setting_unknown",
          "error:setting_invalid",
          "error:setting_locked",
        ],
      },
      async ({ testEnv, clientCase }) => {
        const { logger } = recordingLogger();
        const refusedEnv = scriptedEngineEnv(
          testEnv,
          "collie",
          "run/settings-configuration-only-key-refused.json",
        );
        const notApplicable = await failure(
          // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078), not a browser's.
          Collie.connect({
            env: refusedEnv,
            logger,
            // @ts-expect-error a configuration-only key is no key of `connect()`'s settings
            settings: { storage: { lowFree: 1_000 } },
          }),
        );
        const env = scriptedEngineEnv(
          testEnv,
          "collie",
          "run/settings-refusals-say-how-to-fix.json",
        );
        // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078), not a browser's.
        const collie = await Collie.connect({ env, logger });
        const explained = await collie.explainSettings(["storage.low_free"]);
        const unknown = await failure(
          // @ts-expect-error a misspelled key is no key of a Run's settings
          collie.start({ settings: { timeout: { navigations: 1_000 } } }),
        );
        // @ts-expect-error a duration is a number of milliseconds
        const invalid = await failure(collie.start({ settings: { timeout: { wait: "soon" } } }));
        const locked = await failure(
          collie.start({ settings: { timeout: { navigation: 1_000 } } }),
        );
        await collie.close();

        await clientCase.check(
          "a configuration-only key passed in code is refused at connect() with setting_not_applicable naming its file",
          () => {
            expect(notApplicable).toBeInstanceOf(SettingNotApplicableError);
            expect(notApplicable).toBeInstanceOf(ProgramError);
            expect(notApplicable).toMatchObject({
              code: "setting_not_applicable",
              group: "program",
              details: { key: "storage.low_free" },
              fix: `set \`storage.low_free\` in user configuration, \`${CONFIGURATION}\`, or an Operator policy, \`${POLICY}\``,
            });
          },
        );
        await clientCase.check(
          "explainSettings() still reports the configuration-only key, from its file",
          () =>
            expect(keyed(explained.settings)).toEqual([
              ["storage.low_free", 1_000, "user_configuration"],
            ]),
        );
        await clientCase.check("a misspelled key names its closest neighbour", () => {
          expect(unknown).toBeInstanceOf(SettingUnknownError);
          expect(unknown).toBeInstanceOf(ProgramError);
          expect(unknown).toMatchObject({
            group: "program",
            details: { key: "timeout.navigations", closest: "timeout.navigation" },
          });
        });
        await clientCase.check("a value of the wrong type names the type the setting takes", () => {
          expect(invalid).toBeInstanceOf(SettingInvalidError);
          expect(invalid).toBeInstanceOf(ProgramError);
          expect(invalid).toMatchObject({
            group: "program",
            details: {
              key: "timeout.wait",
              reason: expect.stringContaining("expected a whole number of milliseconds"),
            },
          });
        });
        await clientCase.check("a locked key names the layer that locked it", () => {
          expect(locked).toBeInstanceOf(SettingLockedError);
          expect(locked).toBeInstanceOf(RefusedError);
          expect(locked).toMatchObject({
            group: "refused",
            limit: { key: "timeout.navigation", value: 10_000, layer: "operator_policy" },
          });
        });
      },
    );
  },
);
