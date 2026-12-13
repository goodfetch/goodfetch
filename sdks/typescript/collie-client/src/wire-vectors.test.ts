// Rust-generated wire-format golden vectors (`crates/goodfetch-protocol/generated/wire_vectors.json`),
// serialized directly from `goodfetch-protocol`'s serde types by `xtask codegen`.
// Python's `test_wire_vectors.py` is its twin.
import { readFileSync } from "node:fs";
import { describe, expect, test } from "vitest";
import { errorOfReply, replyOfError } from "./errors.ts";
import {
  collieErrorClasses,
  InternalError,
  LiveViewViewerLimitError,
  PageError,
  SettingInvalidError,
  type PauseOrigin,
  type RunProgress,
} from "./generated/index.ts";
import { collieWire } from "./generated/wire.ts";
import { fromWire } from "./wire.ts";

interface WireVectors {
  readonly generated_by: string;
  readonly error_objects: {
    readonly setting_invalid_full: Readonly<Record<string, unknown>>;
    readonly protocol_parse_error: Readonly<Record<string, unknown>>;
    readonly unknown_future_page_error: Readonly<Record<string, unknown>>;
  };
  readonly error_responses: {
    readonly numbered_id: {
      readonly jsonrpc: string;
      readonly id: number;
      readonly error: Readonly<Record<string, unknown>>;
    };
    readonly null_id: {
      readonly jsonrpc: string;
      readonly id: null;
      readonly error: Readonly<Record<string, unknown>>;
    };
  };
  readonly pause_origins: Readonly<Record<string, PauseOrigin>>;
  readonly run_progress: {
    readonly paused_live: Readonly<Record<string, unknown>>;
    readonly stopped_absent: Readonly<Record<string, unknown>>;
  };
  readonly live_view_engine_messages: Readonly<Record<string, Readonly<Record<string, unknown>>>>;
  readonly live_view_viewer_messages: Readonly<Record<string, Readonly<Record<string, unknown>>>>;
}

// oxlint-disable-next-line typescript/no-unsafe-type-assertion -- `xtask codegen` emits these golden vectors directly from `goodfetch-protocol`'s Rust types.
const vectors = JSON.parse(
  readFileSync(
    new URL("../../../../crates/goodfetch-protocol/generated/wire_vectors.json", import.meta.url),
    "utf8",
  ),
) as WireVectors;

describe("Rust wire-format golden vectors", () => {
  test("parses Rust-serialized ErrorObject vectors and round-trips setting_invalid", () => {
    const settingInvalid = errorOfReply(
      vectors.error_objects.setting_invalid_full,
      collieErrorClasses,
    );
    expect(settingInvalid).toBeInstanceOf(SettingInvalidError);
    expect({
      code: settingInvalid.code,
      group: settingInvalid.group,
      retryable: settingInvalid.retryable,
      fix: settingInvalid.fix,
      operation: settingInvalid.operation,
      callId: settingInvalid.callId,
      runId: settingInvalid.runId,
      target: settingInvalid.target,
      url: settingInvalid.url,
      observed: settingInvalid.observed,
      limit: settingInvalid.limit,
      callLog: settingInvalid.callLog,
      details: settingInvalid.details,
    }).toStrictEqual({
      code: "setting_invalid",
      group: "program",
      retryable: false,
      fix: "Pass a timeout of 1 ms or more.",
      operation: "page.goto",
      callId: "call-7",
      runId: "run-3",
      target: "page.getByRole('button', { name: 'Buy' })",
      url: "https://shop.example/cart",
      observed: "a button that is disabled",
      limit: { key: "timeout", value: 0, layer: "run", origin: "argument" },
      callLog: ["waiting for getByRole('button')", "  locator resolved to <button>"],
      details: { reason: "below_least" },
    });
    expect(replyOfError(settingInvalid)).toStrictEqual(vectors.error_objects.setting_invalid_full);

    const parseError = errorOfReply(vectors.error_objects.protocol_parse_error, collieErrorClasses);
    expect(parseError).toBeInstanceOf(InternalError);
    expect(parseError.code).toBe("parse_error");
    expect(parseError.group).toBe("internal");
    expect(parseError.retryable).toBe(false);

    const unknownPage = errorOfReply(
      vectors.error_objects.unknown_future_page_error,
      collieErrorClasses,
    );
    expect(unknownPage).toBeInstanceOf(PageError);
    expect(unknownPage.code).toBe("a_code_from_a_newer_engine");
    expect(unknownPage.group).toBe("page");
    expect(unknownPage.retryable).toBe(true);
    expect(unknownPage.details).toStrictEqual({ future_field: "kept" });

    expect(vectors.error_responses.numbered_id.jsonrpc).toBe("2.0");
    expect(vectors.error_responses.numbered_id.id).toBe(7);
    expect(vectors.error_responses.null_id.id).toBeNull();
  });

  test("matches every Rust-serialized PauseOrigin variant", () => {
    expect(vectors.pause_origins).toStrictEqual({
      program: { by: "program" },
      engine_login_recovery: { by: "engine", step: "login_recovery" },
      engine_challenge_ladder: { by: "engine", step: "challenge_ladder" },
      engine_approval: { by: "engine", step: "approval" },
      engine_browser_offline: { by: "engine", step: "browser_offline" },
    });
  });

  test("decodes Rust-serialized RunProgress with nested HumanPause, PauseOrigin, and Date fields", () => {
    // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- `fromWire` returns `unknown` after applying `collieWire`'s `RunProgress` table.
    const live = fromWire(
      vectors.run_progress.paused_live,
      { type: "RunProgress" },
      collieWire.types,
    ) as RunProgress;

    expect(live.runId).toBe("run-golden-1");
    expect(live.position).toBe(3);
    expect(live.at).toStrictEqual(new Date("2026-11-19T08:30:00.123Z"));
    expect(live.checkpointAt).toStrictEqual(new Date("2026-11-19T08:25:00.000Z"));
    expect(live.writer).toBe("live");
    expect(live.lifecycle).toBe("running");
    expect(live.last).toBe(false);
    expect(live["queued"]).toBe(4);
    expect(live.pauses).toStrictEqual([
      {
        session: "session-1",
        page: "page-1",
        reason: "confirm checkout",
        until: "url matches /done",
        raisedBy: { by: "program" },
        since: new Date("2026-11-19T08:28:00.000Z"),
        deadline: new Date("2026-11-19T08:40:00.000Z"),
      },
      {
        session: "session-1",
        page: "page-2",
        reason: "page check waiting",
        raisedBy: { by: "engine", step: "challenge_ladder" },
        since: new Date("2026-11-19T08:29:00.000Z"),
      },
    ]);

    // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- `fromWire` returns `unknown` after applying `collieWire`'s `RunProgress` table.
    const stopped = fromWire(
      vectors.run_progress.stopped_absent,
      { type: "RunProgress" },
      collieWire.types,
    ) as RunProgress;

    expect(stopped.writer).toBe("none");
    expect(stopped.lifecycle).toBe("stopped");
    expect(stopped.stopReason).toStrictEqual({ kind: "timeout" });
    expect(stopped.last).toBe(true);
    expect(stopped.checkpointAt).toBeUndefined();
    expect(stopped.pauses).toStrictEqual([]);
  });

  test("parses Rust-serialized LiveViewEngineMessage.error and message discriminants", () => {
    const engineError = vectors.live_view_engine_messages["error"];
    expect(engineError?.["kind"]).toBe("error");

    const parsed = errorOfReply(engineError?.["error"], collieErrorClasses);
    expect(parsed).toBeInstanceOf(LiveViewViewerLimitError);
    expect(parsed.code).toBe("live_view_viewer_limit");
    expect(parsed.retryable).toBe(true);
    expect(parsed.limit).toStrictEqual({
      key: "live_view.max_viewers",
      value: 10,
      layer: "default",
    });

    expect(vectors.live_view_engine_messages["opened"]?.["kind"]).toBe("opened");
    expect(vectors.live_view_engine_messages["tabs"]?.["kind"]).toBe("tabs");
    expect(vectors.live_view_engine_messages["pause"]?.["kind"]).toBe("pause");
    expect(vectors.live_view_engine_messages["redirect"]?.["kind"]).toBe("redirect");
    expect(vectors.live_view_engine_messages["ended"]?.["kind"]).toBe("ended");

    expect(vectors.live_view_viewer_messages["open"]?.["kind"]).toBe("open");
    expect(vectors.live_view_viewer_messages["control_take"]?.["kind"]).toBe("control");
    expect(vectors.live_view_viewer_messages["pause_done"]?.["kind"]).toBe("pause");
    expect(vectors.live_view_viewer_messages["pause_decline"]?.["kind"]).toBe("pause");
  });
});
