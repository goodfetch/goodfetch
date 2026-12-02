// Cookies and page storage in the SDKs only (ADRs 0011, 0092 and 0099; issue
// 1317):
// - Scripted engine (attached and daemon): `session.cookies(urls?)`,
//   `addCookies`, `clearCookies(filter?)`, `page.localStorage` and
//   `page.sessionStorage`, session cookie `expires === null` vs persistent
//   `Date`, and `domain_not_allowed` outside a bound source's `domains`.
// - Proving ground (attached): read, add and clear cookies and storage on a
//   real Proving ground page; a cookie outside a bound source's domains is
//   refused with `DomainNotAllowedError`.
// - Generated surface exclusion: none of the five SDK-only operations appears
//   in the generated MCP/adapter tool registries.
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Collie, DomainNotAllowedError, RefusedError } from "@goodfetch/collie";
import {
  COLLIE_MCP_PROFILES,
  COLLIE_MCP_TOOLS,
  KEPT_OFF_OPERATIONS,
} from "@goodfetch/collie-client/mcp-tools";
import {
  type ClientCaseRecord,
  failure,
  provingGroundUrl,
  recordingLogger,
  scriptedEngineEnv,
  startScriptedDaemon,
  test,
} from "@goodfetch/test-support";
import { describe, expect } from "vitest";

const PERSISTENT_EXPIRY = new Date("2027-06-15T12:30:00Z");

const SDK_ONLY_STORAGE_OPS = [
  "session.cookies",
  "session.add_cookies",
  "session.clear_cookies",
  "page.local_storage",
  "page.session_storage",
] as const;

const COVERS_TAGS = [
  "story:11-100",
  "operation:session.cookies",
  "operation:session.add_cookies",
  "operation:session.clear_cookies",
  "operation:page.local_storage",
  "operation:page.session_storage",
  "error:domain_not_allowed",
] as const;

async function playCookiesAndStorage(
  open: (logger: ReturnType<typeof recordingLogger>["logger"]) => Promise<Collie>,
  clientCase: ClientCaseRecord,
): Promise<void> {
  const { logger, warned } = recordingLogger();
  const collie = await open(logger);
  const run = await collie.start();
  const session = await run.newSession({ source: null });
  // oxlint-disable-next-line no-restricted-properties -- testing Session.addCookies itself (ADR 0092; issue 1317).
  await session.addCookies([
    {
      name: "session_tok",
      value: "ephemeral",
      domain: "scope.test",
      path: "/",
      httpOnly: false,
      secure: false,
      sameSite: "lax",
    },
    {
      name: "persistent_tok",
      value: "kept",
      domain: "scope.test",
      path: "/",
      expires: PERSISTENT_EXPIRY,
      httpOnly: true,
      secure: false,
      sameSite: "strict",
    },
  ]);

  const cookies = await session.cookies({ urls: ["https://scope.test/"] });
  await session.clearCookies({ name: "session_tok", domain: "scope.test", path: "/" });

  const page = await session.newPage();
  await page.localStorage({ kind: "set_item", key: "theme", value: "dark" });
  const localGet = await page.localStorage({ kind: "get_item", key: "theme" });
  const localItems = await page.localStorage({ kind: "items" });
  await page.localStorage({ kind: "remove_item", key: "theme" });
  await page.localStorage({ kind: "clear" });

  await page.sessionStorage({ kind: "set_item", key: "tab_step", value: "2" });
  const sessionItems = await page.sessionStorage({ kind: "items" });
  await page.sessionStorage({ kind: "clear" });

  const bound = await run.newSession({
    source: {
      kind: "profile_directory",
      path: "/tmp/chrome-profile",
      browser: "chromium",
      domains: ["scope.test"],
    },
  });
  const domainRefused = await failure(
    // oxlint-disable-next-line no-restricted-properties -- testing Session.addCookies domain refusal itself (ADR 0092; issue 1317).
    bound.addCookies([
      {
        name: "foreign",
        value: "blocked",
        domain: "other.test",
        path: "/",
      },
    ]),
  );

  await run.finish();
  await collie.close();

  await clientCase.check(
    "session cookies decode expires as null and persistent cookies as Date, never -1",
    () => {
      expect(cookies).toHaveLength(2);
      expect(cookies[0]?.name).toBe("session_tok");
      expect(cookies[0]?.expires).toBeNull();
      expect(cookies[1]?.name).toBe("persistent_tok");
      expect(cookies[1]?.expires).toBeInstanceOf(Date);
      expect(cookies[1]?.expires?.toISOString()).toBe("2027-06-15T12:30:00.000Z");
    },
  );

  await clientCase.check(
    "localStorage and sessionStorage round-trip items, get_item, set_item, remove_item and clear",
    () => {
      expect(localGet).toEqual({ kind: "item", value: "dark" });
      expect(localItems).toEqual({ kind: "items", items: { theme: "dark" } });
      expect(sessionItems).toEqual({ kind: "items", items: { tab_step: "2" } });
    },
  );

  await clientCase.check(
    "adding a cookie outside a bound source's domains raises DomainNotAllowedError",
    () => {
      expect(domainRefused).toBeInstanceOf(DomainNotAllowedError);
      expect(domainRefused).toBeInstanceOf(RefusedError);
      expect(domainRefused).toMatchObject({
        code: "domain_not_allowed",
        group: "refused",
        retryable: false,
        details: {
          domain: "other.test",
          source: "profile_directory",
          allowed: ["scope.test"],
        },
      });
    },
  );

  await clientCase.check(
    "the Scripted engine saw the exact wire sequence with zero warnings",
    () => {
      expect(warned).toEqual([]);
    },
  );
}

describe("Cookies and page storage (SDK-only)", { tags: ["hermetic"] }, () => {
  test(
    "cookies-and-page-storage-sdk-only (attached)",
    { tags: ["client_case/cookies-and-page-storage-sdk-only", "attached", ...COVERS_TAGS] },
    async ({ testEnv, clientCase }) => {
      const env = scriptedEngineEnv(
        testEnv,
        "collie",
        "run/cookies-and-page-storage-sdk-only.json",
      );
      await playCookiesAndStorage(
        // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078).
        (logger) => Collie.connect({ env, logger }),
        clientCase,
      );
    },
  );

  test(
    "cookies-and-page-storage-sdk-only (daemon)",
    { tags: ["client_case/cookies-and-page-storage-sdk-only", "daemon", ...COVERS_TAGS] },
    async ({ testEnv, processes, clientCase }) => {
      const daemon = await startScriptedDaemon(
        testEnv,
        processes,
        "run/cookies-and-page-storage-sdk-only-from-a-daemon.json",
        "socket",
      );
      await playCookiesAndStorage(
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

  test(
    "generated MCP and adapter tool registries exclude all five SDK-only cookie and storage operations",
    { tags: ["story:11-100"] },
    () => {
      for (const op of SDK_ONLY_STORAGE_OPS) {
        expect(KEPT_OFF_OPERATIONS).toContain(op);
      }
      const projectedOps = Object.values(COLLIE_MCP_TOOLS).map((tool) => tool.operation);
      for (const op of SDK_ONLY_STORAGE_OPS) {
        expect(projectedOps).not.toContain(op);
      }
      for (const toolNames of Object.values(COLLIE_MCP_PROFILES)) {
        for (const toolName of toolNames) {
          const spec = COLLIE_MCP_TOOLS[toolName];
          expect(SDK_ONLY_STORAGE_OPS).not.toContain(spec?.operation);
        }
      }
    },
  );
});

describe("Cookies and page storage on Proving ground", { tags: ["browser"] }, () => {
  test.override("provingGroundSeed", 1317);
  test.override("withBrowser", true);

  test(
    "reads, adds and clears cookies and storage, distinguishes session null vs persistent Date expires, and refuses out-of-domain cookies",
    { tags: [...COVERS_TAGS] },
    async ({ env, provingGround }) => {
      const storageUrl = provingGroundUrl(provingGround, "scope.test", "/storage?mark=ts1317");
      const profileDir = mkdtempSync(join(tmpdir(), "gf-ts-1317-profile-"));
      mkdirSync(join(profileDir, "Default"), { recursive: true });
      writeFileSync(
        join(profileDir, "Default", "Preferences"),
        JSON.stringify({ intl: { accept_languages: "en-US" } }),
      );
      writeFileSync(join(profileDir, "Last Version"), "135.0.0.0");

      try {
        // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078).
        await using collie = await Collie.connect({ env });
        const run = await collie.start();
        const session = await run.newSession({ source: null });
        const page = await session.newPage();
        await page.goto(storageUrl);

        // oxlint-disable-next-line no-restricted-properties -- testing Session.addCookies itself on Proving ground (ADR 0092; issue 1317).
        await session.addCookies([
          {
            name: "ts_session_tok",
            value: "ephemeral",
            domain: "scope.test",
            path: "/",
            httpOnly: false,
            secure: false,
            sameSite: "lax",
          },
          {
            name: "ts_persistent_tok",
            value: "kept",
            domain: "scope.test",
            path: "/",
            expires: PERSISTENT_EXPIRY,
            httpOnly: true,
            secure: false,
            sameSite: "strict",
          },
        ]);

        const listed = await session.cookies({ urls: [storageUrl] });
        const sessCookie = listed.find((c) => c.name === "ts_session_tok");
        const persCookie = listed.find((c) => c.name === "ts_persistent_tok");
        expect(sessCookie?.value).toBe("ephemeral");
        expect(sessCookie?.expires).toBeNull();
        expect(persCookie?.value).toBe("kept");
        expect(persCookie?.expires).toBeInstanceOf(Date);
        expect(persCookie?.expires?.getUTCFullYear()).toBe(2027);

        await session.clearCookies({ name: "ts_session_tok", domain: "scope.test", path: "/" });
        const afterClear = await session.cookies({ urls: [storageUrl] });
        expect(afterClear.find((c) => c.name === "ts_session_tok")).toBeUndefined();
        expect(afterClear.find((c) => c.name === "ts_persistent_tok")).toBeDefined();

        await page.localStorage({ kind: "set_item", key: "ts_ls", value: "v1" });
        expect(await page.localStorage({ kind: "get_item", key: "ts_ls" })).toEqual({
          kind: "item",
          value: "v1",
        });
        await page.localStorage({ kind: "remove_item", key: "ts_ls" });
        expect(await page.localStorage({ kind: "get_item", key: "ts_ls" })).toEqual({
          kind: "item",
          value: null,
        });

        await page.sessionStorage({ kind: "set_item", key: "ts_ss", value: "s1" });
        expect(await page.sessionStorage({ kind: "items" })).toEqual({
          kind: "items",
          items: { ts_ss: "s1" },
        });
        await page.sessionStorage({ kind: "clear" });
        expect(await page.sessionStorage({ kind: "items" })).toEqual({
          kind: "items",
          items: {},
        });

        const bound = await run.newSession({
          source: {
            kind: "profile_directory",
            path: profileDir,
            browser: "chromium",
            domains: ["scope.test"],
          },
        });
        const refused = await failure(
          // oxlint-disable-next-line no-restricted-properties -- testing Session.addCookies domain refusal on Proving ground (ADR 0092; issue 1317).
          bound.addCookies([{ name: "bad", value: "1", domain: "other.test", path: "/" }]),
        );
        expect(refused).toBeInstanceOf(DomainNotAllowedError);
        expect(refused).toMatchObject({ code: "domain_not_allowed" });

        await run.finish();
      } finally {
        rmSync(profileDir, { recursive: true, force: true });
      }
    },
  );
});
