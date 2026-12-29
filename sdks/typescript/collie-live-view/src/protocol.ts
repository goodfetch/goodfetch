// Wire contract for Goodfetch Collie's Live view WebSocket channel
// (`crates/goodfetch-protocol/src/live_view.rs`; ADRs 0031, 0149).

/** A viewer's viewport dimensions sent to the engine. */
export interface LiveViewScreen {
  readonly width: number;
  readonly height: number;
  readonly devicePixelRatio: number;
}

/** A tier a Session is captured by. */
export type LiveViewTier = "window" | "screencast";

/** Who holds a Session's control. */
export type LiveViewControl = "automation" | "waiting" | "you" | "another";

/** What a viewer does with the control of a Session. */
export type LiveViewControlAct = "take" | "hand_back" | "force" | "grant" | "deny";

/** Result returned for a viewer's `take` control act. */
export type LiveViewControlOutcome =
  | { readonly status: "granted" }
  | {
      readonly status: "queued";
      readonly holder: string;
      readonly pendingRequester?: string | undefined;
    };

/** Why a viewer lost control of a Session. */
export type LiveViewReleaseReason = "idle" | "forced" | "granted" | "pause_resolved";

/** Why a pending control request ended without granting control. */
export type LiveViewControlRequestEnd = "denied" | "dropped";

/** Why a channel ended. */
export type LiveViewEnd =
  | "session_closed"
  | "capture_lost"
  | "daemon_stopping"
  | "grant_expired"
  | "grant_revoked";

/** One tab of a Session. */
export interface LiveViewTab {
  readonly page: string;
  readonly paused: boolean;
}

/** The engine step that raised a Human pause. */
export type LiveViewEngineStep =
  | "login_recovery"
  | "challenge_ladder"
  | "approval"
  | "browser_offline";

/** Who raised a Human pause (`PauseOrigin` in `goodfetch-protocol`). */
export type LiveViewPauseOrigin =
  | { readonly by: "program" }
  | { readonly by: "agent" }
  | { readonly by: "engine"; readonly step: LiveViewEngineStep };

/** An active Human pause on the Session. */
export interface LiveViewPauseState {
  readonly id: string;
  readonly page?: string | undefined;
  readonly reason?: string | undefined;
  readonly until?: string | undefined;
  readonly raisedBy?: LiveViewPauseOrigin | undefined;
  readonly since?: string | undefined;
  readonly deadline?: string | undefined;
}

/** Error payload carried on a channel `error` message. */
export interface LiveViewErrorObject {
  readonly code: string;
  readonly message: string;
}

/** What a pointer, key, or touch finger did. */
export type LiveViewPress = "down" | "up" | "move";

/** A modifier key held during an input. */
export type LiveViewModifier = "alt" | "control" | "meta" | "shift";

/** One finger's place on the shown page, in CSS pixels. */
export interface LiveViewPoint {
  readonly id: number;
  readonly x: number;
  readonly y: number;
}

/** A viewer's input in the shown page, in the order it happened. */
export type LiveViewInput =
  | {
      readonly device: "pointer";
      readonly press: LiveViewPress;
      readonly x: number;
      readonly y: number;
      readonly button?: number | undefined;
      readonly click: number;
      readonly modifiers?: readonly LiveViewModifier[] | undefined;
    }
  | {
      readonly device: "wheel";
      readonly x: number;
      readonly y: number;
      readonly deltaX: number;
      readonly deltaY: number;
    }
  | {
      readonly device: "key";
      readonly press: "down" | "up";
      readonly code: string;
      readonly key: string;
      readonly modifiers?: readonly LiveViewModifier[] | undefined;
    }
  | {
      readonly device: "composition";
      readonly text: string;
      readonly ended: boolean;
    }
  | {
      readonly device: "touch";
      readonly press: LiveViewPress;
      readonly points: readonly LiveViewPoint[];
    };

/** One step of a channel's WebRTC negotiation, either way. */
export type LiveViewSignal =
  | { readonly step: "offer"; readonly sdp: string }
  | { readonly step: "answer"; readonly sdp: string }
  | { readonly step: "candidate"; readonly candidate: string };

/** A message a viewer sends on the Live view channel. */
export type LiveViewViewerMessage =
  | {
      readonly kind: "open";
      readonly token: string;
      readonly session: string;
      readonly screen: LiveViewScreen;
    }
  | {
      readonly kind: "screen";
      readonly screen: LiveViewScreen;
    }
  | {
      readonly kind: "acknowledge";
      readonly frame: number;
    }
  | {
      readonly kind: "signal";
      readonly signal: LiveViewSignal;
    }
  | {
      readonly kind: "input";
      readonly input: LiveViewInput;
    }
  | {
      readonly kind: "control";
      readonly act: LiveViewControlAct;
    }
  | {
      readonly kind: "tab";
      readonly page: string;
    };

/** A message the engine sends on the Live view channel. */
export type LiveViewEngineMessage =
  | {
      readonly kind: "opened";
      readonly session: string;
      readonly tier: LiveViewTier;
    }
  | {
      readonly kind: "tier";
      readonly tier: LiveViewTier;
    }
  | {
      readonly kind: "frame";
      readonly frame: number;
      readonly page: string;
      readonly width: number;
      readonly height: number;
      readonly data: string;
    }
  | {
      readonly kind: "tabs";
      readonly tabs: readonly LiveViewTab[];
      readonly shown: string | null;
    }
  | {
      readonly kind: "signal";
      readonly signal: LiveViewSignal;
    }
  | {
      readonly kind: "control";
      readonly holder: LiveViewControl;
      readonly holderName?: string | undefined;
    }
  | {
      readonly kind: "control_result";
      readonly outcome: LiveViewControlOutcome;
    }
  | {
      readonly kind: "control_request";
      readonly requester: string;
    }
  | {
      readonly kind: "control_request_ended";
      readonly reason: LiveViewControlRequestEnd;
    }
  | {
      readonly kind: "idle_warning";
    }
  | {
      readonly kind: "released";
      readonly reason: LiveViewReleaseReason;
    }
  | {
      readonly kind: "pause";
      readonly pause: LiveViewPauseState | null;
    }
  | {
      readonly kind: "redirect";
      readonly url: string;
      readonly token: string;
      readonly owner: string;
    }
  | {
      readonly kind: "error";
      readonly error: LiveViewErrorObject;
    }
  | {
      readonly kind: "ended";
      readonly reason: LiveViewEnd;
    };

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isString(value: unknown): value is string {
  return typeof value === "string";
}

function isFiniteNumber(value: unknown): value is number {
  return typeof value === "number" && Number.isFinite(value);
}

function isTier(value: unknown): value is LiveViewTier {
  return value === "window" || value === "screencast";
}

function isControl(value: unknown): value is LiveViewControl {
  return value === "automation" || value === "waiting" || value === "you" || value === "another";
}

function isReleaseReason(value: unknown): value is LiveViewReleaseReason {
  return (
    value === "idle" || value === "forced" || value === "granted" || value === "pause_resolved"
  );
}

function isControlRequestEnd(value: unknown): value is LiveViewControlRequestEnd {
  return value === "denied" || value === "dropped";
}

function isEndReason(value: unknown): value is LiveViewEnd {
  return (
    value === "session_closed" ||
    value === "capture_lost" ||
    value === "daemon_stopping" ||
    value === "grant_expired" ||
    value === "grant_revoked"
  );
}

function parseControlOutcome(raw: unknown): LiveViewControlOutcome | null {
  if (!isRecord(raw)) {
    return null;
  }
  if (raw["status"] === "granted") {
    return { status: "granted" };
  }
  if (raw["status"] === "queued" && isString(raw["holder"])) {
    const pending = raw["pending_requester"];
    if (pending === undefined || pending === null) {
      return { status: "queued", holder: raw["holder"] };
    }
    if (isString(pending)) {
      return { status: "queued", holder: raw["holder"], pendingRequester: pending };
    }
  }
  return null;
}

function parseTabs(raw: unknown): readonly LiveViewTab[] | null {
  if (!Array.isArray(raw)) {
    return null;
  }
  const tabs: LiveViewTab[] = [];
  for (const item of raw) {
    if (!isRecord(item) || !isString(item["page"])) {
      return null;
    }
    const paused = item["paused"];
    if (paused !== undefined && typeof paused !== "boolean") {
      return null;
    }
    tabs.push({ page: item["page"], paused: paused === true });
  }
  return tabs;
}

function isEngineStep(value: unknown): value is LiveViewEngineStep {
  return (
    value === "login_recovery" ||
    value === "challenge_ladder" ||
    value === "approval" ||
    value === "browser_offline"
  );
}

function parsePauseOrigin(raw: unknown): LiveViewPauseOrigin | undefined {
  if (!isRecord(raw)) {
    return undefined;
  }
  if (raw["by"] === "program") {
    return { by: "program" };
  }
  if (raw["by"] === "agent") {
    return { by: "agent" };
  }
  if (raw["by"] === "engine" && isEngineStep(raw["step"])) {
    return { by: "engine", step: raw["step"] };
  }
  return undefined;
}

function parsePause(raw: Record<string, unknown>): LiveViewPauseState | null {
  const id = raw["pause"];
  if (id === undefined || id === null) {
    return null;
  }
  if (!isString(id)) {
    return null;
  }
  const state: {
    id: string;
    page?: string | undefined;
    reason?: string | undefined;
    until?: string | undefined;
    raisedBy?: LiveViewPauseOrigin | undefined;
    since?: string | undefined;
    deadline?: string | undefined;
  } = { id };
  if (isString(raw["page"])) {
    state.page = raw["page"];
  }
  if (isString(raw["reason"])) {
    state.reason = raw["reason"];
  }
  if (isString(raw["until"])) {
    state.until = raw["until"];
  }
  const raisedBy = parsePauseOrigin(raw["raised_by"]);
  if (raisedBy !== undefined) {
    state.raisedBy = raisedBy;
  }
  if (isString(raw["since"])) {
    state.since = raw["since"];
  }
  if (isString(raw["deadline"])) {
    state.deadline = raw["deadline"];
  }
  return state;
}

function parseSignal(raw: unknown): LiveViewSignal | null {
  if (!isRecord(raw) || !isString(raw["step"])) {
    return null;
  }
  switch (raw["step"]) {
    case "offer":
      return isString(raw["sdp"]) ? { step: "offer", sdp: raw["sdp"] } : null;
    case "answer":
      return isString(raw["sdp"]) ? { step: "answer", sdp: raw["sdp"] } : null;
    case "candidate":
      return isString(raw["candidate"]) ? { step: "candidate", candidate: raw["candidate"] } : null;
    default:
      return null;
  }
}

/** Parses one JSON text frame from the engine; returns `null` when malformed or unrecognized. */
export function parseEngineMessage(raw: string): LiveViewEngineMessage | null {
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    return null;
  }
  if (!isRecord(parsed) || !isString(parsed["kind"])) {
    return null;
  }
  switch (parsed["kind"]) {
    case "opened":
      if (isString(parsed["session"]) && isTier(parsed["tier"])) {
        return { kind: "opened", session: parsed["session"], tier: parsed["tier"] };
      }
      return null;
    case "tier":
      if (isTier(parsed["tier"])) {
        return { kind: "tier", tier: parsed["tier"] };
      }
      return null;
    case "frame":
      if (
        isFiniteNumber(parsed["frame"]) &&
        isString(parsed["page"]) &&
        isFiniteNumber(parsed["width"]) &&
        isFiniteNumber(parsed["height"]) &&
        isString(parsed["data"])
      ) {
        return {
          kind: "frame",
          frame: parsed["frame"],
          page: parsed["page"],
          width: parsed["width"],
          height: parsed["height"],
          data: parsed["data"],
        };
      }
      return null;
    case "tabs": {
      const tabs = parseTabs(parsed["tabs"]);
      const shown = parsed["shown"];
      if (tabs !== null && (shown === undefined || shown === null || isString(shown))) {
        return { kind: "tabs", tabs, shown: isString(shown) ? shown : null };
      }
      return null;
    }
    case "signal": {
      const signal = parseSignal(parsed["signal"]);
      return signal === null ? null : { kind: "signal", signal };
    }
    case "control": {
      if (!isControl(parsed["holder"])) {
        return null;
      }
      const holderName = parsed["holder_name"];
      if (holderName === undefined || holderName === null) {
        return { kind: "control", holder: parsed["holder"] };
      }
      if (isString(holderName)) {
        return { kind: "control", holder: parsed["holder"], holderName };
      }
      return null;
    }
    case "control_result": {
      const outcome = parseControlOutcome(parsed["outcome"]);
      return outcome === null ? null : { kind: "control_result", outcome };
    }
    case "control_request":
      return isString(parsed["requester"])
        ? { kind: "control_request", requester: parsed["requester"] }
        : null;
    case "control_request_ended":
      return isControlRequestEnd(parsed["reason"])
        ? { kind: "control_request_ended", reason: parsed["reason"] }
        : null;
    case "idle_warning":
      return { kind: "idle_warning" };
    case "released":
      return isReleaseReason(parsed["reason"])
        ? { kind: "released", reason: parsed["reason"] }
        : null;
    case "pause":
      return { kind: "pause", pause: parsePause(parsed) };
    case "redirect":
      if (isString(parsed["url"]) && isString(parsed["token"]) && isString(parsed["owner"])) {
        return {
          kind: "redirect",
          url: parsed["url"],
          token: parsed["token"],
          owner: parsed["owner"],
        };
      }
      return null;
    case "error": {
      const err = parsed["error"];
      if (!isRecord(err) || !isString(err["message"])) {
        return null;
      }
      const data = err["data"];
      const code =
        isRecord(data) && isString(data["code"])
          ? data["code"]
          : isFiniteNumber(err["code"])
            ? String(err["code"])
            : null;
      if (code === null) {
        return null;
      }
      return { kind: "error", error: { code, message: err["message"] } };
    }
    case "ended":
      return isEndReason(parsed["reason"]) ? { kind: "ended", reason: parsed["reason"] } : null;
    default:
      return null;
  }
}

function serializeInput(input: LiveViewInput): Record<string, unknown> {
  switch (input.device) {
    case "pointer":
      return {
        device: "pointer",
        press: input.press,
        x: input.x,
        y: input.y,
        ...(input.button === undefined ? {} : { button: input.button }),
        click: input.click,
        ...(input.modifiers !== undefined && input.modifiers.length > 0
          ? { modifiers: input.modifiers }
          : {}),
      };
    case "wheel":
      return {
        device: "wheel",
        x: input.x,
        y: input.y,
        delta_x: input.deltaX,
        delta_y: input.deltaY,
      };
    case "key":
      return {
        device: "key",
        press: input.press,
        code: input.code,
        key: input.key,
        ...(input.modifiers !== undefined && input.modifiers.length > 0
          ? { modifiers: input.modifiers }
          : {}),
      };
    case "composition":
      return {
        device: "composition",
        text: input.text,
        ended: input.ended,
      };
    case "touch":
      return {
        device: "touch",
        press: input.press,
        points: input.points.map((point) => ({
          id: point.id,
          x: point.x,
          y: point.y,
        })),
      };
    default: {
      const exhaustive: never = input;
      return exhaustive;
    }
  }
}

/** Serializes a viewer message to the engine's snake_case wire format. */
export function serializeViewerMessage(message: LiveViewViewerMessage): string {
  switch (message.kind) {
    case "open":
      return JSON.stringify({
        kind: "open",
        token: message.token,
        session: message.session,
        screen: {
          width: Math.max(1, Math.round(message.screen.width)),
          height: Math.max(1, Math.round(message.screen.height)),
          device_pixel_ratio:
            Number.isFinite(message.screen.devicePixelRatio) && message.screen.devicePixelRatio > 0
              ? message.screen.devicePixelRatio
              : 1,
        },
      });
    case "screen":
      return JSON.stringify({
        kind: "screen",
        screen: {
          width: Math.max(1, Math.round(message.screen.width)),
          height: Math.max(1, Math.round(message.screen.height)),
          device_pixel_ratio:
            Number.isFinite(message.screen.devicePixelRatio) && message.screen.devicePixelRatio > 0
              ? message.screen.devicePixelRatio
              : 1,
        },
      });
    case "acknowledge":
      return JSON.stringify({ kind: "acknowledge", frame: message.frame });
    case "signal":
      return JSON.stringify({ kind: "signal", signal: message.signal });
    case "input":
      return JSON.stringify({ kind: "input", input: serializeInput(message.input) });
    case "control":
      return JSON.stringify({ kind: "control", act: message.act });
    case "tab":
      return JSON.stringify({ kind: "tab", page: message.page });
    default: {
      const exhaustive: never = message;
      return exhaustive;
    }
  }
}
