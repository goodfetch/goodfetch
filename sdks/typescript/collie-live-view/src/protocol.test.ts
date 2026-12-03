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
          }),
        ),
      ).toEqual({
        kind: "pause",
        pause: {
          id: "pause-1",
          page: "page-1",
          reason: "sign in",
          until: "url contains /home",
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

      expect(
        parseEngineMessage(
          JSON.stringify({
            kind: "error",
            error: { code: "live_view_grant_invalid", message: "grant expired" },
          }),
        ),
      ).toEqual({
        kind: "error",
        error: { code: "live_view_grant_invalid", message: "grant expired" },
      });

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

  test("serializes viewer messages to the wire schema", { tags: ["story:12-60"] }, () => {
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
  });
});
