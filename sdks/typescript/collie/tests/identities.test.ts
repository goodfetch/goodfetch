// Saving and managing Saved identities (ADRs 0056, 0078 and 0092; issue 1311),
// on an Attached engine and a Daemon playing the Scripted engine's script
// (ADR 0069): `collie.identities` is reached without I/O, exposes `list`,
// `import`, `delete` and `export` (age-encrypted bundle only; no clear-text
// `storageState`), `session.saveIdentity` saves a Session and raises
// `session_not_savable` naming `state_file` on a Profile directory Session,
// and a model Client's save, import, delete and export wait in a Human pause
// (`human_pause_declined`).
import {
  Collie,
  HumanPauseDeclinedError,
  ProgramError,
  RefusedError,
  SessionNotSavableError,
} from "@goodfetch/collie";
import {
  type ClientCaseRecord,
  failure,
  recordingLogger,
  scriptedEngineEnv,
  startScriptedDaemon,
  test,
} from "@goodfetch/test-support";
import { describe, expect } from "vitest";

const EXPORT_PASSPHRASE_REF = "env:PORTAL_EXPORT_PASS";
const CANARY_SENTINEL = "gf-secret-canary-not-on-wire-1311";

const COVERS_TAGS = [
  "story:11-93",
  "operation:session.save_identity",
  "operation:identity.list",
  "operation:identity.import",
  "operation:identity.delete",
  "operation:identity.export",
  "error:session_not_savable",
  "error:human_pause_declined",
] as const;

async function playIdentities(
  open: (logger: ReturnType<typeof recordingLogger>["logger"]) => Promise<Collie>,
  clientCase: ClientCaseRecord,
): Promise<void> {
  const { logger, warned } = recordingLogger();
  const collie = await open(logger);

  // Reached without I/O before any call.
  const identities = collie.identities;

  const run = await collie.start();
  const fresh = await run.newSession({ source: null });
  const savedName = await fresh.saveIdentity("portal");
  const listed = await identities.list();
  const exported = await identities.export({
    name: "portal",
    passphrase: EXPORT_PASSPHRASE_REF,
  });
  const imported = await identities.import({
    name: "portal-copy",
    source: {
      kind: "state_file",
      path: "/tmp/portal.age",
      format: "session_export",
      key: EXPORT_PASSPHRASE_REF,
    },
  });
  const deleted = await identities.delete("portal-copy");

  const profile = await run.newSession({
    source: {
      kind: "profile_directory",
      path: "/tmp/chrome-profile",
      browser: "chromium",
      domains: ["scope.test"],
    },
  });
  const notSavable = await failure(profile.saveIdentity("unsavable"));

  const modelDeclines = [
    await failure(fresh.saveIdentity("model-save")),
    await failure(
      identities.import({
        name: "model-import",
        source: {
          kind: "state_file",
          path: "/tmp/portal.age",
          format: "session_export",
          key: EXPORT_PASSPHRASE_REF,
        },
      }),
    ),
    await failure(identities.delete("portal")),
    await failure(
      identities.export({
        name: "portal",
        passphrase: EXPORT_PASSPHRASE_REF,
      }),
    ),
  ];

  await run.finish();
  await collie.close();

  await clientCase.check(
    "saveIdentity, identities.list/export/import/delete succeed, export is age-encrypted, and no clear-text storageState member exists",
    () => {
      expect(savedName).toBe("portal");
      expect(listed).toHaveLength(1);
      expect(listed[0]).toMatchObject({
        name: "portal",
        accessMode: "standard",
        browserFamily: "chromium",
        domains: ["scope.test"],
        machineBound: true,
        proxyBound: false,
      });
      expect(listed[0]?.domainExpiries).toEqual([
        { domain: "scope.test", earliestExpiry: new Date("2027-01-01T00:00:00Z") },
      ]);
      expect(exported.bundle.startsWith("-----BEGIN AGE ENCRYPTED FILE-----")).toBe(true);
      expect(imported.name).toBe("portal-copy");
      expect(imported.sourceKind).toBe("state_file");
      expect(deleted).toEqual({ name: "portal-copy", deleted: true });
      expect("exportStorageState" in identities).toBe(false);
      expect("exportStorageState" in fresh).toBe(false);
    },
  );

  await clientCase.check(
    "a Profile directory Session raises SessionNotSavableError naming the state_file import",
    () => {
      expect(notSavable).toBeInstanceOf(SessionNotSavableError);
      expect(notSavable).toBeInstanceOf(ProgramError);
      expect(notSavable).toMatchObject({
        code: "session_not_savable",
        group: "program",
        retryable: false,
        message: expect.stringContaining("state_file"),
        details: {
          source: "profile_directory",
          alternative: "state_file",
        },
      });
    },
  );

  await clientCase.check(
    "a model Client's save, import, delete and export surface HumanPauseDeclinedError when declined in a Human pause",
    () => {
      const expectedNotes = [
        "save requires approval",
        "import requires approval",
        "delete requires approval",
        "export requires approval",
      ];
      for (let i = 0; i < modelDeclines.length; i += 1) {
        const declined = modelDeclines[i];
        expect(declined).toBeInstanceOf(HumanPauseDeclinedError);
        expect(declined).toBeInstanceOf(RefusedError);
        expect(declined).toMatchObject({
          code: "human_pause_declined",
          group: "refused",
          retryable: false,
          details: {
            person: "alice",
            note: expectedNotes[i],
          },
        });
      }
    },
  );

  await clientCase.check(
    "no Secret canary appears in returned metadata, JSON, errors or engine warnings",
    () => {
      const serialized = JSON.stringify({
        listed,
        exported,
        notSavable: String(notSavable),
        modelDeclines: modelDeclines.map(String),
      });
      expect(serialized).not.toContain(CANARY_SENTINEL);
      expect(warned).toEqual([]);
    },
  );
}

describe("identities", { tags: ["hermetic"] }, () => {
  test(
    "identities-save-manage-and-pause (attached)",
    { tags: ["client_case/identities-save-manage-and-pause", "attached", ...COVERS_TAGS] },
    async ({ testEnv, clientCase }) => {
      const env = scriptedEngineEnv(testEnv, "collie", "run/identities-save-manage-and-pause.json");
      await playIdentities(
        // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078).
        (logger) => Collie.connect({ env, logger }),
        clientCase,
      );
    },
  );

  test(
    "identities-save-manage-and-pause (daemon)",
    { tags: ["client_case/identities-save-manage-and-pause", "daemon", ...COVERS_TAGS] },
    async ({ testEnv, processes, clientCase }) => {
      const daemon = await startScriptedDaemon(
        testEnv,
        processes,
        "run/identities-save-manage-and-pause-from-a-daemon.json",
        "socket",
      );
      await playIdentities(
        // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078).
        (logger) => Collie.connect({ engine: "daemon", env: testEnv.env, logger }),
        clientCase,
      );
      const exit = await daemon.exit;
      await clientCase.check("the Daemon played its script through", () =>
        expect(exit).toMatchObject({ code: 0 }),
      );
    },
  );
});
