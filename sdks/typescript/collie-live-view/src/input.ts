// Input translation, touch-ID normalization, coordinate mapping, and the
// Ctrl+Alt+Shift (Control+Option+Shift on macOS) escape chord state machine
// for `<goodfetch-live-view>` (ADRs 0031, 0073, 0149; issue #987).
import type { LiveViewInput, LiveViewModifier, LiveViewPoint } from "./protocol.ts";

/** Subset of modifier keys that form the escape chord. */
type ChordModifier = "control" | "alt" | "shift";

/** Minimal keyboard event shape consumed by `EscapeChordFilter`. */
export interface KeyEventLike {
  readonly press: "down" | "up";
  readonly code: string;
  readonly key: string;
  readonly modifiers: readonly LiveViewModifier[];
  readonly repeat: boolean;
}

/** Result of feeding one key event into `EscapeChordFilter`. */
export interface EscapeChordResult {
  readonly forward: readonly LiveViewInput[];
  readonly escaped: boolean;
}

/** Minimal rect shape for mapping client coordinates onto remote page CSS pixels. */
export interface ViewportRect {
  readonly left: number;
  readonly top: number;
  readonly width: number;
  readonly height: number;
}

/** Minimal modifier-flag event shape. */
export interface ModifierEventLike {
  readonly altKey: boolean;
  readonly ctrlKey: boolean;
  readonly metaKey: boolean;
  readonly shiftKey: boolean;
}

/** Minimal composing-key event shape (handles WebKit/Safari keyCode 229). */
export interface ComposingKeyEventLike {
  readonly isComposing: boolean;
  readonly keyCode: number;
  readonly key: string;
}

/** Returns `"Control+Option+Shift"` on macOS platforms and `"Ctrl+Alt+Shift"` elsewhere. */
export function escapeChordLabel(platform?: string): string {
  const value = platform ?? detectPlatform();
  return /(?:mac|iphone|ipad|ipod)/i.test(value) ? "Control+Option+Shift" : "Ctrl+Alt+Shift";
}

/** Detects the current platform string safely in both browser and SSR environments. */
export function detectPlatform(): string {
  if (typeof navigator === "undefined") {
    return "";
  }
  const nav: unknown = navigator;
  if (typeof nav === "object" && nav !== null) {
    const uaData: unknown = Reflect.get(nav, "userAgentData");
    if (typeof uaData === "object" && uaData !== null) {
      const uaPlatform: unknown = Reflect.get(uaData, "platform");
      if (typeof uaPlatform === "string" && uaPlatform !== "") {
        return uaPlatform;
      }
    }
    const platform: unknown = Reflect.get(nav, "platform");
    if (typeof platform === "string" && platform !== "") {
      return platform;
    }
    const userAgent: unknown = Reflect.get(nav, "userAgent");
    if (typeof userAgent === "string") {
      return userAgent;
    }
  }
  return "";
}

/** Extracts active modifiers from a keyboard or pointer DOM event in deterministic order. */
export function modifiersFromEvent(event: ModifierEventLike): readonly LiveViewModifier[] {
  const modifiers: LiveViewModifier[] = [];
  if (event.altKey) {
    modifiers.push("alt");
  }
  if (event.ctrlKey) {
    modifiers.push("control");
  }
  if (event.metaKey) {
    modifiers.push("meta");
  }
  if (event.shiftKey) {
    modifiers.push("shift");
  }
  return modifiers;
}

/** Returns `true` while an IME composition is active (covering Safari/WebKit keyCode 229). */
export function isComposingKeyEvent(
  event: ComposingKeyEventLike,
  trackingComposing: boolean,
): boolean {
  return trackingComposing || event.isComposing || event.keyCode === 229 || event.key === "Process";
}

/** Maps a client coordinate inside `rect` to clamped remote page CSS pixels. */
export function mapClientPoint(
  clientX: number,
  clientY: number,
  rect: ViewportRect,
  frameWidth: number,
  frameHeight: number,
): { readonly x: number; readonly y: number } | null {
  if (rect.width <= 0 || rect.height <= 0 || frameWidth <= 0 || frameHeight <= 0) {
    return null;
  }
  const rawX = ((clientX - rect.left) / rect.width) * frameWidth;
  const rawY = ((clientY - rect.top) / rect.height) * frameHeight;
  return {
    x: Math.min(frameWidth, Math.max(0, rawX)),
    y: Math.min(frameHeight, Math.max(0, rawY)),
  };
}

/**
 * Normalizes arbitrary browser `Touch.identifier` integers (which may be
 * negative or large on WebKit) into small non-negative `u32` IDs expected by
 * `goodfetch-protocol`'s `LiveViewPoint.id`.
 */
export class TouchIdNormalizer {
  readonly #ids = new Map<number, number>();
  #nextId = 0;

  /** Maps a list of active touches to protocol `LiveViewPoint` entries and prunes ended IDs. */
  mapPoints(
    touches: readonly {
      readonly identifier: number;
      readonly clientX: number;
      readonly clientY: number;
    }[],
    rect: ViewportRect,
    frameWidth: number,
    frameHeight: number,
  ): readonly LiveViewPoint[] {
    const activeIdentifiers = new Set<number>();
    const points: LiveViewPoint[] = [];
    for (const touch of touches) {
      activeIdentifiers.add(touch.identifier);
      let id = this.#ids.get(touch.identifier);
      if (id === undefined) {
        id = this.#nextId;
        this.#nextId += 1;
        this.#ids.set(touch.identifier, id);
      }
      const mapped = mapClientPoint(touch.clientX, touch.clientY, rect, frameWidth, frameHeight);
      if (mapped !== null) {
        points.push({ id, x: mapped.x, y: mapped.y });
      }
    }
    for (const existing of this.#ids.keys()) {
      if (!activeIdentifiers.has(existing)) {
        this.#ids.delete(existing);
      }
    }
    if (this.#ids.size === 0) {
      this.#nextId = 0;
    }
    return points;
  }

  reset(): void {
    this.#ids.clear();
    this.#nextId = 0;
  }
}

function chordModifierOf(key: string, code: string): ChordModifier | null {
  if (key === "Control" || code === "ControlLeft" || code === "ControlRight") {
    return "control";
  }
  if (key === "Alt" || code === "AltLeft" || code === "AltRight") {
    return "alt";
  }
  if (key === "Shift" || code === "ShiftLeft" || code === "ShiftRight") {
    return "shift";
  }
  return null;
}

function toKeyInput(event: KeyEventLike): LiveViewInput {
  return event.modifiers.length > 0
    ? {
        device: "key",
        press: event.press,
        code: event.code,
        key: event.key,
        modifiers: event.modifiers,
      }
    : {
        device: "key",
        press: event.press,
        code: event.code,
        key: event.key,
      };
}

/**
 * Pure state machine for the Live view escape chord:
 * `Ctrl+Alt+Shift` (`Control+Option+Shift` on macOS) pressed and released
 * together in any order with no other key.
 *
 * Candidate chord modifiers are buffered until either:
 * - all three are pressed and released with no other key → `escaped: true`,
 *   nothing forwarded to the remote page; or
 * - any other key is pressed, or a partial set is released → every buffered
 *   key event is flushed in exact order so every non-chord key reaches the page.
 */
export class EscapeChordFilter {
  readonly #held = new Set<ChordModifier>();
  #buffered: LiveViewInput[] = [];
  #armed = false;
  #spoiled = false;

  handleKey(event: KeyEventLike): EscapeChordResult {
    const mod = chordModifierOf(event.key, event.code);
    const input = toKeyInput(event);

    if (event.press === "down") {
      if (mod !== null && !this.#spoiled && !event.modifiers.includes("meta")) {
        if (event.repeat) {
          return { forward: [], escaped: false };
        }
        this.#held.add(mod);
        this.#buffered.push(input);
        if (this.#held.size === 3) {
          this.#armed = true;
        }
        return { forward: [], escaped: false };
      }

      if (this.#held.size > 0 || mod !== null) {
        this.#spoiled = true;
      }
      this.#armed = false;
      const forward = this.#flushWith(input);
      return { forward, escaped: false };
    }

    // `press === "up"`
    if (mod !== null) {
      this.#held.delete(mod);
      if (this.#armed) {
        this.#buffered.push(input);
        if (this.#held.size === 0) {
          this.reset();
          return { forward: [], escaped: true };
        }
        return { forward: [], escaped: false };
      }

      const forward = this.#flushWith(input);
      if (this.#held.size === 0) {
        this.#spoiled = false;
      }
      return { forward, escaped: false };
    }

    const forward = this.#flushWith(input);
    return { forward, escaped: false };
  }

  reset(): void {
    this.#held.clear();
    this.#buffered = [];
    this.#armed = false;
    this.#spoiled = false;
  }

  #flushWith(input: LiveViewInput): readonly LiveViewInput[] {
    if (this.#buffered.length === 0) {
      return [input];
    }
    const flushed = [...this.#buffered, input];
    this.#buffered = [];
    return flushed;
  }
}
