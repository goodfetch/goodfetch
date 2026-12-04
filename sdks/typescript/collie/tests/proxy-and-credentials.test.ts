// One proxy per Session and basic-auth credentials as settings (ADRs 0088 and
// 0092; issue 1322):
// - Scripted engine (attached and daemon): `proxy.server`, `proxy.bypass`,
//   `proxy.username`, `proxy.password` and `session.http_credentials` serialize
//   in their wire shapes; empty `domains` fails `setting_invalid`; model-client
//   attempts to set `proxy.server` or `session.http_credentials` fail
//   `setting_locked`; no password canary leaks.
// - Type-checking check: omitting `domains` from `session.httpCredentials`
//   fails TypeScript compilation (`@ts-expect-error`).
// - Proving ground (attached): `proxy.server` routes through the authenticated
//   forward proxy while `proxy.bypass` skips it; `session.httpCredentials`
//   answers HTTP 401 Basic auth for its `domains` only; empty `domains` fails
//   engine validation; zero password canaries appear in errors, logs or files.
import { appendFileSync, readdirSync, readFileSync, statSync } from "node:fs";
import { join } from "node:path";
import {
  Collie,
  ProgramError,
  RefusedError,
  type SessionSettings,
  SettingInvalidError,
  SettingLockedError,
} from "@goodfetch/collie";
import {
  type ClientCaseRecord,
  failure,
  provingGroundObservations,
  provingGroundUrl,
  recordingLogger,
  scriptedEngineEnv,
  startScriptedDaemon,
  test,
} from "@goodfetch/test-support";
import { describe, expect } from "vitest";

const CANARY_SENTINEL = "gf-secret-canary-not-on-wire-1322";
const PROXY_PASS_ENV = "GF_TS_1322_PROXY_PASS";
const BASIC_PASS_ENV = "GF_TS_1322_BASIC_PASS";
const BASIC_PASS_CANARY = "gf-ts-1322-basic-pass-canary-7e8f9a";

const COVERS_TAGS = [
  "story:11-103",
  "setting:proxy.server",
  "setting:proxy.bypass",
  "setting:proxy.username",
  "setting:proxy.password",
  "setting:session.http_credentials",
  "error:setting_locked",
  "error:setting_invalid",
] as const;

// Compile-time check: `domains` is required on every `session.httpCredentials` entry.
export const missingDomainsMustFailTypeCheck: SessionSettings = {
  session: {
    httpCredentials: [
      // @ts-expect-error -- `domains` is required on `session.httpCredentials` (ADR 0092; issue 1322).
      { username: "alice", password: "env:BASIC_PASS_REF" },
    ],
  },
};

function collectFilesSkippingBrowsers(root: string): string[] {
  const browsersDir = join(root, "browsers");
  const found: string[] = [];
  const walk = (dir: string): void => {
    if (dir === browsersDir) {
      return;
    }
    for (const entry of readdirSync(dir)) {
      const full = join(dir, entry);
      const stat = statSync(full);
      if (stat.isDirectory()) {
        walk(full);
      } else if (stat.isFile()) {
        found.push(full);
      }
    }
  };
  walk(root);
  return found;
}

async function playProxyAndCredentials(
  open: (logger: ReturnType<typeof recordingLogger>["logger"]) => Promise<Collie>,
  clientCase: ClientCaseRecord,
): Promise<void> {
  const { logger, warned } = recordingLogger();
  const collie = await open(logger);
  const run = await collie.start();

  await run.newSession({
    settings: {
      proxy: {
        server: "http://proxy.example.test:3128",
        bypass: "scope.test, .internal.test",
        username: "proxy-user",
        password: "env:PROXY_PASS_REF",
      },
      session: {
        httpCredentials: [
          {
            username: "alice",
            password: "env:BASIC_PASS_REF",
            domains: ["statuses.test"],
          },
        ],
      },
    },
  });

  const emptyDomains = await failure(
    run.newSession({
      settings: {
        session: {
          httpCredentials: [
            {
              username: "alice",
              password: "env:BASIC_PASS_REF",
              domains: [],
            },
          ],
        },
      },
    }),
  );

  const lockedProxy = await failure(
    run.newSession({
      settings: {
        proxy: {
          server: "http://proxy.example.test:3128",
        },
      },
    }),
  );

  const lockedCredentials = await failure(
    run.newSession({
      settings: {
        session: {
          httpCredentials: [
            {
              username: "alice",
              password: "env:BASIC_PASS_REF",
              domains: ["statuses.test"],
            },
          ],
        },
      },
    }),
  );

  await run.finish();
  await collie.close();

  await clientCase.check(
    "empty domains in session.httpCredentials raises SettingInvalidError",
    () => {
      expect(emptyDomains).toBeInstanceOf(SettingInvalidError);
      expect(emptyDomains).toBeInstanceOf(ProgramError);
      expect(emptyDomains).toMatchObject({
        code: "setting_invalid",
        group: "program",
        retryable: false,
        details: {
          key: "session.http_credentials",
          layer: "run",
        },
      });
    },
  );

  await clientCase.check(
    "a Client acting for a model cannot set proxy.server or session.httpCredentials (SettingLockedError)",
    () => {
      for (const [error, key] of [
        [lockedProxy, "proxy.server"],
        [lockedCredentials, "session.http_credentials"],
      ] as const) {
        expect(error).toBeInstanceOf(SettingLockedError);
        expect(error).toBeInstanceOf(RefusedError);
        expect(error).toMatchObject({
          code: "setting_locked",
          group: "refused",
          retryable: false,
          details: {
            key,
            layer: "run",
          },
        });
      }
    },
  );

  await clientCase.check("no password canary appears in errors or engine warnings", () => {
    const rendered = [emptyDomains, lockedProxy, lockedCredentials].map(String).join("\n");
    expect(rendered).not.toContain(CANARY_SENTINEL);
    expect(warned).toEqual([]);
  });
}

describe(
  "One proxy per Session and http_credentials (Scripted engine)",
  { tags: ["hermetic"] },
  () => {
    test(
      "session-proxy-and-http-credentials (attached)",
      { tags: ["client_case/session-proxy-and-http-credentials", "attached", ...COVERS_TAGS] },
      async ({ testEnv, clientCase }) => {
        const env = scriptedEngineEnv(
          testEnv,
          "collie",
          "run/session-proxy-and-http-credentials.json",
        );
        await playProxyAndCredentials(
          // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078).
          (logger) => Collie.connect({ env, logger }),
          clientCase,
        );
      },
    );

    test(
      "session-proxy-and-http-credentials (daemon)",
      { tags: ["client_case/session-proxy-and-http-credentials", "daemon", ...COVERS_TAGS] },
      async ({ testEnv, processes, clientCase }) => {
        const daemon = await startScriptedDaemon(
          testEnv,
          processes,
          "run/session-proxy-and-http-credentials-from-a-daemon.json",
          "socket",
        );
        await playProxyAndCredentials(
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
  },
);

describe(
  "One proxy per Session and http_credentials on Proving ground",
  { tags: ["browser"] },
  () => {
    test.override("provingGroundSeed", 1322);
    test.override("withBrowser", true);

    test(
      "routes through forward proxy, skips bypass host, answers Basic auth for listed domains only, and leaks zero password canaries",
      { tags: [...COVERS_TAGS] },
      async ({ env, provingGround }) => {
        const home = env.GOODFETCH_HOME;
        if (home === undefined) {
          throw new Error("GOODFETCH_HOME must be set");
        }
        // ADR 0092: `session.http_credentials` answers only HTTPS challenges; trust
        // the Proving ground's CA for `statuses.test`.
        appendFileSync(
          join(home, "0.0", "configuration.toml"),
          `\ntls.trusted_cas."statuses.test" = [${JSON.stringify(provingGround.ca)}]\n`,
        );

        const proxyAddr = provingGround.fixtures.proxies.residential;
        if (proxyAddr === undefined) {
          throw new Error("Proving ground residential proxy missing");
        }
        const proxyUser = provingGround.fixtures.proxy_credentials.username;
        const proxyPass = provingGround.fixtures.proxy_credentials.password;

        const provingGroundPort = provingGround.address.slice(
          provingGround.address.lastIndexOf(":") + 1,
        );
        const proxiedUrl = provingGroundUrl(provingGround, "catalog.test", "/");
        const bypassedUrl = provingGroundUrl(provingGround, "scope.test", "/storage?mark=ts1322");
        const authListedUrl = `https://statuses.test:${provingGroundPort}/errors/401?case=listed`;
        const authUnlistedUrl = `https://statuses.test:${provingGroundPort}/errors/401?case=unlisted`;

        const { logger, warned, errored } = recordingLogger();
        const collieEnv = {
          ...env,
          [PROXY_PASS_ENV]: proxyPass,
          [BASIC_PASS_ENV]: BASIC_PASS_CANARY,
        };
        // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078).
        await using collie = await Collie.connect({ env: collieEnv, logger });
        const run = await collie.start();

        // 1. Proxied Session with bypass.
        const proxiedSession = await run.newSession({
          settings: {
            proxy: {
              server: `http://${proxyAddr}`,
              bypass: "scope.test",
              username: proxyUser,
              password: `env:${PROXY_PASS_ENV}`,
            },
          },
        });
        const proxiedPage = await proxiedSession.newPage();
        await proxiedPage.goto(proxiedUrl);
        await proxiedPage.goto(bypassedUrl);
        await proxiedSession.close();

        // 2. HTTP Basic credentials for listed domain.
        const listedSession = await run.newSession({
          settings: {
            session: {
              httpCredentials: [
                {
                  username: "alice",
                  password: `env:${BASIC_PASS_ENV}`,
                  domains: ["statuses.test"],
                },
              ],
            },
          },
        });
        const listedPage = await listedSession.newPage();
        await failure(listedPage.goto(authListedUrl)).catch(() => undefined);
        await listedSession.close();

        // 3. HTTP Basic credentials for another domain do NOT answer statuses.test.
        const unlistedSession = await run.newSession({
          settings: {
            session: {
              httpCredentials: [
                {
                  username: "alice",
                  password: `env:${BASIC_PASS_ENV}`,
                  domains: ["other.test"],
                },
              ],
            },
          },
        });
        const unlistedPage = await unlistedSession.newPage();
        await failure(unlistedPage.goto(authUnlistedUrl)).catch(() => undefined);
        await unlistedSession.close();

        // 4. Empty domains fails engine validation.
        const invalid = await failure(
          run.newSession({
            settings: {
              session: {
                httpCredentials: [
                  {
                    username: "alice",
                    password: `env:${BASIC_PASS_ENV}`,
                    domains: [],
                  },
                ],
              },
            },
          }),
        );
        expect(invalid).toBeInstanceOf(SettingInvalidError);
        expect(invalid).toMatchObject({ code: "setting_invalid" });

        await run.finish();

        const observations = await provingGroundObservations(provingGround);
        const relays: { proxy: string; target: string }[] = Array.isArray(observations.relays)
          ? observations.relays.flatMap((entry: unknown) => {
              if (
                typeof entry === "object" &&
                entry !== null &&
                "proxy" in entry &&
                "target" in entry &&
                typeof entry.proxy === "string" &&
                typeof entry.target === "string"
              ) {
                return [{ proxy: entry.proxy, target: entry.target }];
              }
              return [];
            })
          : [];
        expect(
          relays.some(
            (relay) => relay.proxy === "residential" && relay.target.includes("catalog.test"),
          ),
        ).toBe(true);
        expect(relays.some((relay) => relay.target.includes("scope.test"))).toBe(false);

        const hasBasicAuth = (target: string): boolean =>
          observations.requests
            .filter((req) => req.host.split(":")[0] === "statuses.test" && req.target === target)
            .some((req) =>
              req.headers.some(
                ([name, value]) =>
                  name.toLowerCase() === "authorization" && value.startsWith("Basic "),
              ),
            );
        expect(hasBasicAuth("/errors/401?case=listed")).toBe(true);
        expect(hasBasicAuth("/errors/401?case=unlisted")).toBe(false);

        const rendered = [String(invalid), ...warned, ...errored].join("\n");
        for (const secret of [proxyPass, BASIC_PASS_CANARY]) {
          expect(rendered).not.toContain(secret);
        }
        const leakedFiles: string[] = [];
        for (const file of collectFilesSkippingBrowsers(home)) {
          const text = readFileSync(file).toString("latin1");
          if (text.includes(proxyPass) || text.includes(BASIC_PASS_CANARY)) {
            leakedFiles.push(file);
          }
        }
        expect(leakedFiles).toEqual([]);
      },
    );
  },
);
