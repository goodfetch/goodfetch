// J-131, "Save, list, export, import and delete a Saved identity without
// leaking a Secret canary", on the `sdk-typescript` surface (ADRs 0056, 0063,
// 0078 and 0092; issue 1311). Rust's `tests/it/journeys/j131.rs` and Python's
// `tests/journeys/test_j131.py` are its twins.
//
// Covers: story:11-93
import { lstatSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Collie, type RunSettings, SavedIdentityNotFoundError } from "@goodfetch/collie";
import {
  failure,
  journey,
  provingGroundObservations,
  provingGroundUrl,
  recordingLogger,
  test,
} from "@goodfetch/test-support";
import { expect } from "vitest";

const IDENTITY_NAME = "j131-portal";
const REIMPORTED_NAME = "j131-portal-reimported";
const PASSPHRASE_ENV = "J131_EXPORT_PASSPHRASE";
const PASSPHRASE_REF = "env:J131_EXPORT_PASSPHRASE";
const LOGIN_CANARY = "gf-j131-ts-cookie-canary-9a8b7c";
const PASSPHRASE_CANARY = "gf-j131-ts-passphrase-canary-4d5e6f";

function cookieHeaderFor(
  requests: readonly {
    readonly host: string;
    readonly target: string;
    readonly headers: readonly (readonly [string, string])[];
  }[],
  target: string,
): string | undefined {
  const req = requests.find((entry) => entry.host === "scope.test" && entry.target === target);
  if (req === undefined) {
    return undefined;
  }
  const found = req.headers.find(([name]) => name.toLowerCase() === "cookie");
  return found?.[1];
}

function collectFiles(root: string, skipDir?: string): string[] {
  const found: string[] = [];
  for (const entry of readdirSync(root)) {
    const full = join(root, entry);
    if (skipDir !== undefined && full === skipDir) {
      continue;
    }
    const stat = lstatSync(full);
    if (stat.isDirectory()) {
      found.push(...collectFiles(full, skipDir));
    } else if (stat.isFile()) {
      found.push(full);
    }
  }
  return found;
}

test(
  "J-131@sdk-typescript",
  { tags: ["browser", "J-131", "sdk-typescript", "story:11-93"] },
  journey(
    async (run) => {
      const provingGround = run.provingGround;
      if (provingGround === undefined) {
        throw new TypeError("J-131 has a Proving ground");
      }
      const loginUrl = provingGroundUrl(provingGround, "scope.test", "/storage?mark=j131-login");
      const reimportedCheckUrl = provingGroundUrl(provingGround, "scope.test", "/?pass=reimported");
      const resolve = Object.fromEntries(
        Object.entries(provingGround.resolve).map(([host, address]) => [host, [address]]),
      );
      const liveSite: RunSettings = {
        network: { resolve },
        egress: { privateRanges: Object.keys(provingGround.resolve) },
      };

      const tempDir = mkdtempSync(join(tmpdir(), "gf-j131-ts-"));
      const bundlePath = join(tempDir, "j131-portal.age");
      const { logger, warned, errored } = recordingLogger();

      let collie: Collie | undefined;
      try {
        collie = await Collie.connect({
          env: { ...run.env, [PASSPHRASE_ENV]: PASSPHRASE_CANARY },
          logger,
        });
        const client = collie;

        let listedOk = false;
        let exportedAgeBundle = false;
        let deletedAndEmpty = false;
        let reimportedCookieHeader: string | undefined;
        let bundleText = "";
        const renderedSurfaces: string[] = [];

        await run.step(
          "Log in on the Proving ground with a Secret canary cookie, save the Saved identity, and list it via `identities`",
          async () => {
            const firstRun = await client.start({ settings: liveSite });
            const session = await firstRun.newSession({ source: null });
            const page = await session.newPage();
            await page.goto(loginUrl);
            await page.evaluate(
              "({ tok }) => { document.cookie = 'j131_sid=' + tok + '; Path=/; Max-Age=86400; SameSite=Lax'; localStorage.setItem('j131_ls', tok); return true; }",
              { arg: { tok: LOGIN_CANARY } },
            );
            const savedName = await session.saveIdentity(IDENTITY_NAME);
            expect(savedName).toBe(IDENTITY_NAME);

            const listed = await client.identities.list();
            renderedSurfaces.push(JSON.stringify(listed));
            listedOk =
              listed.length === 1 &&
              listed[0]?.name === IDENTITY_NAME &&
              listed[0].domains.includes("scope.test") &&
              listed[0].cookieCount >= 1 &&
              !("exportStorageState" in client.identities);
            await firstRun.finish();
          },
        );

        await run.step(
          "Export the Saved identity to an `age`-encrypted bundle with a passphrase Secret reference, delete it, and confirm `identities.list()` is empty",
          async () => {
            const exported = await client.identities.export({
              name: IDENTITY_NAME,
              passphrase: PASSPHRASE_REF,
            });
            bundleText = exported.bundle;
            renderedSurfaces.push(JSON.stringify(exported));
            exportedAgeBundle = exported.bundle.startsWith("-----BEGIN AGE ENCRYPTED FILE-----");
            writeFileSync(bundlePath, exported.bundle, "utf8");

            const deleted = await client.identities.delete(IDENTITY_NAME);
            const afterDelete = await client.identities.list();
            const missingErr = await failure(
              client.identities.export({ name: IDENTITY_NAME, passphrase: PASSPHRASE_REF }),
            );
            expect(missingErr).toBeInstanceOf(SavedIdentityNotFoundError);
            renderedSurfaces.push(String(missingErr));
            deletedAndEmpty = deleted.deleted && afterDelete.length === 0;
          },
        );

        await run.step(
          "Import the `age`-encrypted bundle back into `identities`, open a Session from it on the Proving ground, and check that no Secret canary leaked",
          async () => {
            const imported = await client.identities.import({
              name: REIMPORTED_NAME,
              source: {
                kind: "state_file",
                path: bundlePath,
                format: "session_export",
                key: PASSPHRASE_REF,
              },
            });
            expect(imported.name).toBe(REIMPORTED_NAME);
            renderedSurfaces.push(JSON.stringify(imported));

            const secondRun = await client.start({ settings: liveSite });
            const savedSession = await secondRun.newSession({
              source: { kind: "saved_identity", name: REIMPORTED_NAME },
            });
            const page = await savedSession.newPage();
            await page.goto(reimportedCheckUrl);
            const observations = await provingGroundObservations(provingGround);
            reimportedCookieHeader = cookieHeaderFor(observations.requests, "/?pass=reimported");
            await secondRun.finish();
          },
        );

        await run.check(
          "The Saved identity is listed with its metadata, exported as an `age`-encrypted bundle (never clear-text `storageState`), deleted cleanly, and re-imported with its login cookie intact",
          () => {
            expect(listedOk).toBe(true);
            expect(exportedAgeBundle).toBe(true);
            expect(deletedAndEmpty).toBe(true);
            expect(reimportedCookieHeader).toContain(LOGIN_CANARY);
          },
        );

        await run.check(
          "No Secret canary appears in the saved identity store, exported bundle, representations, errors or logs",
          () => {
            const combined = [bundleText, ...renderedSurfaces, ...warned, ...errored].join("\n");
            for (const canary of [LOGIN_CANARY, PASSPHRASE_CANARY]) {
              expect(combined).not.toContain(canary);
            }
            const leakedFiles: string[] = [];
            const goodfetchHome = run.env.GOODFETCH_HOME;
            if (goodfetchHome !== undefined) {
              // Skip `<home>/browsers` (Playwright's Chrome for Testing cached by
              // `journey({ browser: true })`) so the canary scan checks every data
              // file Goodfetch wrote without reading 500+ MB of browser binaries.
              for (const file of collectFiles(goodfetchHome, join(goodfetchHome, "browsers"))) {
                const content = readFileSync(file).toString("latin1");
                for (const canary of [LOGIN_CANARY, PASSPHRASE_CANARY]) {
                  if (content.includes(canary)) {
                    leakedFiles.push(file);
                  }
                }
              }
            }
            expect(leakedFiles).toEqual([]);
          },
        );
      } finally {
        await collie?.close();
        rmSync(tempDir, { recursive: true, force: true });
      }
    },
    { browser: true },
  ),
);
