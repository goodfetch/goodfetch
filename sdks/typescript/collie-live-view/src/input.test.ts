// Covers: story:12-46, story:12-47, story:12-48 (ADRs 0031, 0073, 0149).
import { describe, expect, test } from "vitest";
import {
  EscapeChordFilter,
  TouchIdNormalizer,
  escapeChordLabel,
  isComposingKeyEvent,
  mapClientPoint,
  modifiersFromEvent,
} from "./input.ts";
import type { LiveViewInput } from "./protocol.ts";

describe("escapeChordLabel", () => {
  test(
    "labels Ctrl+Alt+Shift on Linux/Windows and Control+Option+Shift on macOS",
    {
      tags: ["story:12-48"],
    },
    () => {
      expect(escapeChordLabel("Linux x86_64")).toBe("Ctrl+Alt+Shift");
      expect(escapeChordLabel("Win32")).toBe("Ctrl+Alt+Shift");
      expect(escapeChordLabel("MacIntel")).toBe("Control+Option+Shift");
      expect(escapeChordLabel("macOS")).toBe("Control+Option+Shift");
    },
  );
});

describe("EscapeChordFilter", () => {
  test(
    "triggers escape and forwards nothing when Ctrl+Alt+Shift are pressed and released in any order",
    { tags: ["story:12-48"] },
    () => {
      const filter = new EscapeChordFilter();
      const forwarded: LiveViewInput[] = [];
      let escapedCount = 0;

      const step = (
        press: "down" | "up",
        code: string,
        key: string,
        modifiers: readonly ("alt" | "control" | "meta" | "shift")[],
        repeat = false,
      ): void => {
        const res = filter.handleKey({ press, code, key, modifiers, repeat });
        forwarded.push(...res.forward);
        if (res.escaped) {
          escapedCount += 1;
        }
      };

      // Sequence 1: Control -> Alt -> Shift, released Shift -> Alt -> Control.
      step("down", "ControlLeft", "Control", ["control"]);
      step("down", "AltLeft", "Alt", ["alt", "control"]);
      step("down", "ShiftLeft", "Shift", ["alt", "control", "shift"]);
      step("down", "ShiftLeft", "Shift", ["alt", "control", "shift"], true);
      step("up", "ShiftLeft", "Shift", ["alt", "control"]);
      step("up", "AltLeft", "Alt", ["control"]);
      step("up", "ControlLeft", "Control", []);

      expect(escapedCount).toBe(1);
      expect(forwarded).toEqual([]);

      // Sequence 2: Shift -> Control -> Alt, released Control -> Shift -> Alt.
      step("down", "ShiftRight", "Shift", ["shift"]);
      step("down", "ControlRight", "Control", ["control", "shift"]);
      step("down", "AltRight", "Alt", ["alt", "control", "shift"]);
      step("up", "ControlRight", "Control", ["alt", "shift"]);
      step("up", "ShiftRight", "Shift", ["alt"]);
      step("up", "AltRight", "Alt", []);

      expect(escapedCount).toBe(2);
      expect(forwarded).toEqual([]);
    },
  );

  test(
    "forwards every non-chord key intact, including Ctrl+Alt+Shift+D, Shift+A, and lone modifier taps",
    { tags: ["story:12-46", "story:12-48"] },
    () => {
      const filter = new EscapeChordFilter();
      const forwarded: LiveViewInput[] = [];
      let escaped = false;

      const feed = (
        press: "down" | "up",
        code: string,
        key: string,
        modifiers: readonly ("alt" | "control" | "meta" | "shift")[] = [],
      ): void => {
        const res = filter.handleKey({ press, code, key, modifiers, repeat: false });
        forwarded.push(...res.forward);
        escaped = escaped || res.escaped;
      };

      // Ctrl+Alt+Shift+D reaches the page in full order.
      feed("down", "ControlLeft", "Control", ["control"]);
      feed("down", "AltLeft", "Alt", ["alt", "control"]);
      feed("down", "ShiftLeft", "Shift", ["alt", "control", "shift"]);
      feed("down", "KeyD", "D", ["alt", "control", "shift"]);
      feed("up", "KeyD", "D", ["alt", "control", "shift"]);
      feed("up", "ShiftLeft", "Shift", ["alt", "control"]);
      feed("up", "AltLeft", "Alt", ["control"]);
      feed("up", "ControlLeft", "Control", []);

      expect(escaped).toBe(false);
      expect(forwarded).toHaveLength(8);
      expect(forwarded[3]).toEqual({
        device: "key",
        press: "down",
        code: "KeyD",
        key: "D",
        modifiers: ["alt", "control", "shift"],
      });

      // Lone Shift tap reaches the page.
      forwarded.length = 0;
      feed("down", "ShiftLeft", "Shift", ["shift"]);
      feed("up", "ShiftLeft", "Shift", []);
      expect(escaped).toBe(false);
      expect(forwarded).toEqual([
        { device: "key", press: "down", code: "ShiftLeft", key: "Shift", modifiers: ["shift"] },
        { device: "key", press: "up", code: "ShiftLeft", key: "Shift" },
      ]);

      // Partial chord (Ctrl+Shift without Alt) reaches the page.
      forwarded.length = 0;
      feed("down", "ControlLeft", "Control", ["control"]);
      feed("down", "ShiftLeft", "Shift", ["control", "shift"]);
      feed("up", "ShiftLeft", "Shift", ["control"]);
      feed("up", "ControlLeft", "Control", []);
      expect(escaped).toBe(false);
      expect(forwarded).toHaveLength(4);

      // Tab and Escape reach the page directly.
      forwarded.length = 0;
      feed("down", "Tab", "Tab");
      feed("up", "Tab", "Tab");
      feed("down", "Escape", "Escape");
      feed("up", "Escape", "Escape");
      expect(escaped).toBe(false);
      expect(forwarded.map((item) => (item.device === "key" ? item.key : ""))).toEqual([
        "Tab",
        "Tab",
        "Escape",
        "Escape",
      ]);
    },
  );

  test(
    "does not falsely fire escape when Shift was spoiled by a letter before Ctrl+Alt joined",
    { tags: ["story:12-48"] },
    () => {
      const filter = new EscapeChordFilter();
      let escaped = false;

      const feed = (
        press: "down" | "up",
        code: string,
        key: string,
        modifiers: readonly ("alt" | "control" | "meta" | "shift")[],
      ): void => {
        const res = filter.handleKey({ press, code, key, modifiers, repeat: false });
        escaped = escaped || res.escaped;
      };

      feed("down", "ShiftLeft", "Shift", ["shift"]);
      feed("down", "KeyA", "A", ["shift"]);
      feed("up", "KeyA", "A", ["shift"]);
      feed("down", "ControlLeft", "Control", ["control", "shift"]);
      feed("down", "AltLeft", "Alt", ["alt", "control", "shift"]);
      feed("up", "AltLeft", "Alt", ["control", "shift"]);
      feed("up", "ControlLeft", "Control", ["shift"]);
      feed("up", "ShiftLeft", "Shift", []);

      expect(escaped).toBe(false);
    },
  );
});

describe("TouchIdNormalizer and coordinate mapping", () => {
  test(
    "normalizes negative and large WebKit touch identifiers to non-negative u32 IDs and maps coordinates",
    { tags: ["story:12-47"] },
    () => {
      const normalizer = new TouchIdNormalizer();
      const rect = { left: 10, top: 20, width: 400, height: 200 };

      const first = normalizer.mapPoints(
        [
          { identifier: -987654321, clientX: 210, clientY: 120 },
          { identifier: 5_000_000_000, clientX: 410, clientY: 220 },
        ],
        rect,
        800,
        400,
      );
      expect(first).toEqual([
        { id: 0, x: 400, y: 200 },
        { id: 1, x: 800, y: 400 },
      ]);

      // Lifting first finger keeps second finger's normalized ID stable.
      const remaining = normalizer.mapPoints(
        [{ identifier: 5_000_000_000, clientX: 110, clientY: 70 }],
        rect,
        800,
        400,
      );
      expect(remaining).toEqual([{ id: 1, x: 200, y: 100 }]);

      // Lifting last finger resets IDs and produces empty list.
      expect(normalizer.mapPoints([], rect, 800, 400)).toEqual([]);
      expect(
        normalizer.mapPoints([{ identifier: -42, clientX: 10, clientY: 20 }], rect, 800, 400),
      ).toEqual([{ id: 0, x: 0, y: 0 }]);

      expect(
        mapClientPoint(10, 20, { left: 0, top: 0, width: 0, height: 100 }, 800, 600),
      ).toBeNull();
    },
  );

  test(
    "detects composing key events (including Safari keyCode 229) and extracts modifiers",
    { tags: ["story:12-46"] },
    () => {
      expect(isComposingKeyEvent({ isComposing: true, keyCode: 13, key: "Enter" }, false)).toBe(
        true,
      );
      expect(isComposingKeyEvent({ isComposing: false, keyCode: 229, key: "Enter" }, false)).toBe(
        true,
      );
      expect(isComposingKeyEvent({ isComposing: false, keyCode: 13, key: "Enter" }, true)).toBe(
        true,
      );
      expect(isComposingKeyEvent({ isComposing: false, keyCode: 13, key: "Enter" }, false)).toBe(
        false,
      );
      expect(
        modifiersFromEvent({ altKey: true, ctrlKey: false, metaKey: true, shiftKey: true }),
      ).toEqual(["alt", "meta", "shift"]);
    },
  );
});
