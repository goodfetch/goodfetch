// Covers: story:12-60 (ADRs 0031, 0149).
import { describe, expect, test } from "vitest";
import { parseEngineMessage, serializeViewerMessage } from "./protocol.ts";

describe("Live view channel protocol", () => {
  test(
    "parses opened, frame, control, session, and terminal engine messages",
    { tags: ["story:12-60"] },
    () => {
      expect(
        parseEngineMessage(
          JSON.stringify({ kind: "opened", session: "ses-1", tier: "screencast" }),
        ),
      ).toEqual({
        kind: "opened",
        session: "ses-1",
        tier: "screencast",
      });

      expect(
        parseEngineMessage(
          JSON.stringify({
            kind: "frame",
            frame: 7,
            page: "page-1",
            width: 1280,
            height: 720,
            data: "AAAA",
          }),
        ),
      ).toEqual({
        kind: "frame",
        frame: 7,
        page: "page-1",
        width: 1280,
        height: 720,
        data: "AAAA",
      });

      expect(
        parseEngineMessage(
          JSON.stringify({ kind: "control", holder: "you", holder_name: "alice" }),
        ),
      ).toEqual({
        kind: "control",
        holder: "you",
        holderName: "alice",
      });

      expect(
        parseEngineMessage(
          JSON.stringify({
            kind: "control_result",
            outcome: { status: "queued", holder: "bob", pending_requester: "carol" },
          }),
        ),
      ).toEqual({
        kind: "control_result",
        outcome: { status: "queued", holder: "bob", pendingRequester: "carol" },
      });

      expect(
        parseEngineMessage(
          JSON.stringify({
            kind: "tabs",
            tabs: [{ page: "page-1", paused: true }],
            shown: "page-1",
          }),
        ),
      ).toEqual({
        kind: "tabs",
        tabs: [{ page: "page-1", paused: true }],
        shown: "page-1",
      });

      expect(
        parseEngineMessage(
          JSON.stringify({
            kind: "pause",
            pause: "pause-1",
            page: "page-1",
            reason: "sign in",
            until: "url contains /home",
            raised_by: { by: "program" },
          }),
        ),
      ).toEqual({
        kind: "pause",
        pause: {
          id: "pause-1",
          page: "page-1",
          reason: "sign in",
          until: "url contains /home",
          raisedBy: { by: "program" },
        },
      });

      expect(
        parseEngineMessage(
          JSON.stringify({
            kind: "pause",
            pause: "pause-agent",
            raised_by: { by: "agent" },
          }),
        ),
      ).toEqual({
        kind: "pause",
        pause: {
          id: "pause-agent",
          raisedBy: { by: "agent" },
        },
      });

      expect(
        parseEngineMessage(
          JSON.stringify({
            kind: "pause",
            pause: "pause-engine",
            raised_by: { by: "engine", step: "login_recovery" },
          }),
        ),
      ).toEqual({
        kind: "pause",
        pause: {
          id: "pause-engine",
          raisedBy: { by: "engine", step: "login_recovery" },
        },
      });

      expect(parseEngineMessage(JSON.stringify({ kind: "pause" }))).toEqual({
        kind: "pause",
        pause: null,
      });

      expect(
        parseEngineMessage(
          JSON.stringify({
            kind: "redirect",
            url: "ws://127.0.0.1:9999/live-view",
            token: "tok-2",
            owner: "node-b",
          }),
        ),
      ).toEqual({
        kind: "redirect",
        url: "ws://127.0.0.1:9999/live-view",
        token: "tok-2",
        owner: "node-b",
      });

      // Real engine `ErrorObject`: numeric JSON-RPC `code` + Goodfetch error code in `data.code`.
      expect(
        parseEngineMessage(
          JSON.stringify({
            kind: "error",
            error: {
              code: -32000,
              message: "Live view grant invalid (expired)",
              data: {
                code: "live_view_grant_invalid",
                retryable: false,
                reason: "expired",
              },
            },
          }),
        ),
      ).toEqual({
        kind: "error",
        error: {
          code: "live_view_grant_invalid",
          message: "Live view grant invalid (expired)",
        },
      });

      // Fallback to stringified numeric JSON-RPC `code` when `data.code` is absent.
      expect(
        parseEngineMessage(
          JSON.stringify({
            kind: "error",
            error: { code: -32602, message: "invalid params" },
          }),
        ),
      ).toEqual({
        kind: "error",
        error: { code: "-32602", message: "invalid params" },
      });

      // Rejects error objects missing both `data.code` and numeric `code`.
      expect(
        parseEngineMessage(
          JSON.stringify({
            kind: "error",
            error: { message: "missing code" },
          }),
        ),
      ).toBeNull();

      expect(
        parseEngineMessage(JSON.stringify({ kind: "ended", reason: "grant_expired" })),
      ).toEqual({
        kind: "ended",
        reason: "grant_expired",
      });
    },
  );

  test("rejects malformed or unknown payloads at the boundary", { tags: ["story:12-60"] }, () => {
    expect(parseEngineMessage("not-json")).toBeNull();
    expect(parseEngineMessage(JSON.stringify({ kind: "opened", session: 123 }))).toBeNull();
    expect(parseEngineMessage(JSON.stringify({ kind: "unknown_future_kind" }))).toBeNull();
  });

  test(
    "serializes viewer messages to the wire schema",
    { tags: ["story:12-60", "story:12-46", "story:12-47"] },
    () => {
      const raw = serializeViewerMessage({
        kind: "open",
        token: "tok-1",
        session: "ses-1",
        screen: { width: 800, height: 600, devicePixelRatio: 2 },
      });
      expect(JSON.parse(raw)).toEqual({
        kind: "open",
        token: "tok-1",
        session: "ses-1",
        screen: { width: 800, height: 600, device_pixel_ratio: 2 },
      });

      expect(
        JSON.parse(
          serializeViewerMessage({
            kind: "input",
            input: {
              device: "key",
              press: "down",
              code: "KeyQ",
              key: "a",
              modifiers: ["shift"],
            },
          }),
        ),
      ).toEqual({
        kind: "input",
        input: {
          device: "key",
          press: "down",
          code: "KeyQ",
          key: "a",
          modifiers: ["shift"],
        },
      });

      expect(
        JSON.parse(
          serializeViewerMessage({
            kind: "input",
            input: {
              device: "composition",
              text: "日本語",
              ended: true,
            },
          }),
        ),
      ).toEqual({
        kind: "input",
        input: {
          device: "composition",
          text: "日本語",
          ended: true,
        },
      });

      expect(
        JSON.parse(
          serializeViewerMessage({
            kind: "input",
            input: {
              device: "touch",
              press: "down",
              points: [{ id: 0, x: 12, y: 34 }],
            },
          }),
        ),
      ).toEqual({
        kind: "input",
        input: {
          device: "touch",
          press: "down",
          points: [{ id: 0, x: 12, y: 34 }],
        },
      });

      expect(
        JSON.parse(
          serializeViewerMessage({
            kind: "input",
            input: {
              device: "wheel",
              x: 100,
              y: 200,
              deltaX: 0,
              deltaY: 120,
            },
          }),
        ),
      ).toEqual({
        kind: "input",
        input: {
          device: "wheel",
          x: 100,
          y: 200,
          delta_x: 0,
          delta_y: 120,
        },
      });
    },
  );
});
