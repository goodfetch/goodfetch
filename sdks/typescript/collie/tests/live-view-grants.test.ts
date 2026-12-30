// Live view grants on an Attached engine and surface refusal checks (ADRs 0031,
// 0072, 0092, 0099 and 0149; issue 1314):
// - `session.grantLiveView(mode, ttl, { origins })` on an Attached engine
//   auto-starts the Daemon its link needs, returns `expiresAt` as a `Date` and
//   a secret-free WebSocket `url`, and `session.revokeLiveView(grant.id)` ends
//   the grant idempotently.
// - Top-level `@goodfetch/collie` exports all `LiveViewGrant*` types.
// - Generated MCP and adapter tool registries exclude `session.grant_live_view`
//   and `session.revoke_live_view`.
import { execFileSync } from "node:child_process";
import { appendFileSync, existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import {
  Collie,
  LiveViewGrantInvalidError,
  type LiveViewGrant,
  type LiveViewGrantId,
  type LiveViewGrantInvalidDetails,
  type LiveViewGrantMode,
  type LiveViewGrantRefusalReason,
  type LiveViewGrantRevoked,
} from "@goodfetch/collie";
import {
  COLLIE_MCP_PROFILES,
  COLLIE_MCP_TOOLS,
  KEPT_OFF_OPERATIONS,
} from "@goodfetch/collie-client/mcp-tools";
import { test } from "@goodfetch/test-support";
import { describe, expect } from "vitest";

const LIVE_VIEW_GRANT_OPS = ["session.grant_live_view", "session.revoke_live_view"] as const;

const COVERS_TAGS = [
  "story:11-95",
  "operation:session.grant_live_view",
  "operation:session.revoke_live_view",
] as const;

/** Compile-time check that every Live view grant type is exported from `@goodfetch/collie`. */
type ExportedLiveViewGrantTypes = {
  readonly grant: LiveViewGrant;
  readonly id: LiveViewGrantId;
  readonly mode: LiveViewGrantMode;
  readonly revoked: LiveViewGrantRevoked;
  readonly invalidDetails: LiveViewGrantInvalidDetails;
  readonly refusalReason: LiveViewGrantRefusalReason;
};

function readDaemonToken(runtimeFilePath: string): string {
  const parsed: unknown = JSON.parse(readFileSync(runtimeFilePath, "utf8"));
  if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
    throw new TypeError("expected Daemon runtime file JSON object");
  }
  const token = Reflect.get(parsed, "token");
  if (typeof token !== "string" || token.length === 0) {
    throw new TypeError("expected non-empty string token in Daemon runtime file");
  }
  return token;
}

function stopAutoStartedDaemon(env: Readonly<Record<string, string>>): void {
  const executable = env["GOODFETCH_COLLIE_ENGINE_PATH"];
  if (executable === undefined) {
    return;
  }
  try {
    execFileSync(executable, ["daemon", "stop"], { env, stdio: "ignore", timeout: 15_000 });
  } catch {
    // Already stopped or never started.
  }
}

describe("Live view grant surface exclusion", { tags: ["hermetic"] }, () => {
  test(
    "excludes session.grant_live_view and session.revoke_live_view from generated MCP and adapter tool registries",
    { tags: [...COVERS_TAGS] },
    () => {
      expect(LiveViewGrantInvalidError).toBeTypeOf("function");
      for (const op of LIVE_VIEW_GRANT_OPS) {
        expect(KEPT_OFF_OPERATIONS).toContain(op);
      }
      const projectedOps = Object.values(COLLIE_MCP_TOOLS).map((tool) => tool.operation);
      for (const op of LIVE_VIEW_GRANT_OPS) {
        expect(projectedOps).not.toContain(op);
      }
      for (const toolNames of Object.values(COLLIE_MCP_PROFILES)) {
        for (const toolName of toolNames) {
          const spec = COLLIE_MCP_TOOLS[toolName];
          expect(LIVE_VIEW_GRANT_OPS).not.toContain(spec?.operation);
        }
      }
    },
  );
});

describe("Live view grants on an Attached engine", { tags: ["browser"] }, () => {
  test.override("withBrowser", true);

  test(
    "auto-starts the Daemon, returns a secret-free URL and Date expiresAt, and revokes idempotently",
    { tags: ["attached", ...COVERS_TAGS] },
    async ({ env, testEnv }) => {
      const majorDir = join(testEnv.home, "0.0");
      const runtimeFile = join(majorDir, "daemon.json");
      appendFileSync(join(majorDir, "configuration.toml"), "\ndaemon.idle_timeout = 60000\n");
      const before = Date.now();
      const mode: ExportedLiveViewGrantTypes["mode"] = "control";

      try {
        expect(existsSync(runtimeFile)).toBe(false);
        await using collie = await Collie.connect({ engine: "attached", env });
        const run = await collie.start();
        const page = await run.newPage();
        const session = page.session();

        const grant: ExportedLiveViewGrantTypes["grant"] = await session.grantLiveView(
          mode,
          60_000,
          { origins: ["http://127.0.0.1:4321"] },
        );

        expect(existsSync(runtimeFile)).toBe(true);
        const daemonToken = readDaemonToken(runtimeFile);

        const grantId: ExportedLiveViewGrantTypes["id"] = grant.id;
        expect(grantId.length).toBeGreaterThan(0);
        expect(grant.token.length).toBeGreaterThan(0);
        expect(grant.expiresAt).toBeInstanceOf(Date);
        expect(grant.expiresAt.getTime()).toBeGreaterThan(before);
        expect(grant.url.startsWith("ws://")).toBe(true);
        expect(grant.url.endsWith("/live-view")).toBe(true);
        expect(grant.url).not.toContain(grant.token);
        expect(grant.url).not.toContain(daemonToken);
        expect(grant.url).not.toContain("?");
        expect(grant.url).not.toContain("#");

        const firstRevoke: ExportedLiveViewGrantTypes["revoked"] = await session.revokeLiveView(
          grant.id,
        );
        expect(firstRevoke).toEqual({ id: grant.id, revoked: true });

        const secondRevoke = await session.revokeLiveView(grant.id);
        expect(secondRevoke).toEqual({ id: grant.id, revoked: false });

        await run.finish();
      } finally {
        stopAutoStartedDaemon(env);
      }
    },
  );
});
