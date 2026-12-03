// WebSocket channel controller for Goodfetch Collie's Live view (ADRs 0031, 0149).
import {
  parseEngineMessage,
  serializeViewerMessage,
  type LiveViewControl,
  type LiveViewControlAct,
  type LiveViewControlOutcome,
  type LiveViewControlRequestEnd,
  type LiveViewEnd,
  type LiveViewEngineMessage,
  type LiveViewErrorObject,
  type LiveViewPauseState,
  type LiveViewReleaseReason,
  type LiveViewScreen,
  type LiveViewTab,
  type LiveViewTier,
  type LiveViewViewerMessage,
} from "./protocol.ts";

/** Connection lifecycle state emitted on `goodfetch-connection`. */
export type LiveViewConnectionStatus = "connecting" | "connected" | "disconnected" | "error";

/** Payload of a `goodfetch-connection` event. */
export interface LiveViewConnectionEventDetail {
  readonly status: LiveViewConnectionStatus;
  readonly session?: string;
  readonly tier?: LiveViewTier;
  readonly reason?: LiveViewEnd;
  readonly error?: LiveViewErrorObject;
}

/** Payload of a `goodfetch-control` event. */
export interface LiveViewControlEventDetail {
  readonly holder: LiveViewControl;
  readonly holderName?: string;
  readonly outcome?: LiveViewControlOutcome;
  readonly requester?: string;
  readonly requestEnded?: LiveViewControlRequestEnd;
  readonly idleWarning?: boolean;
  readonly releasedReason?: LiveViewReleaseReason;
}

/** Payload of a `goodfetch-session` event. */
export type LiveViewSessionEventDetail =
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
      readonly kind: "tier";
      readonly tier: LiveViewTier;
    }
  | {
      readonly kind: "pause";
      readonly pause: LiveViewPauseState | null;
    }
  | {
      readonly kind: "ended";
      readonly reason: LiveViewEnd;
    };

/** Configuration for opening a `LiveViewChannel`. */
export interface LiveViewChannelOptions {
  readonly url: string;
  readonly session: string;
  readonly token: string;
  readonly screen: LiveViewScreen;
  readonly onConnection?: (detail: LiveViewConnectionEventDetail) => void;
  readonly onControl?: (detail: LiveViewControlEventDetail) => void;
  readonly onSession?: (detail: LiveViewSessionEventDetail) => void;
}

const MAX_REDIRECTS = 3;

/** Manages a single Live view WebSocket channel and translates wire frames into typed events. */
export class LiveViewChannel {
  readonly #session: string;
  readonly #onConnection: ((detail: LiveViewConnectionEventDetail) => void) | undefined;
  readonly #onControl: ((detail: LiveViewControlEventDetail) => void) | undefined;
  readonly #onSession: ((detail: LiveViewSessionEventDetail) => void) | undefined;

  #url: string;
  #token: string;
  #screen: LiveViewScreen;
  #socket: WebSocket | null = null;
  #status: LiveViewConnectionStatus = "disconnected";
  #holder: LiveViewControl = "automation";
  #holderName: string | undefined = undefined;
  #redirects = 0;
  #endedReason: LiveViewEnd | undefined = undefined;
  #closing = false;

  constructor(options: LiveViewChannelOptions) {
    this.#url = options.url;
    this.#session = options.session;
    this.#token = options.token;
    this.#screen = options.screen;
    this.#onConnection = options.onConnection;
    this.#onControl = options.onControl;
    this.#onSession = options.onSession;
  }

  /** Current connection status. */
  get status(): LiveViewConnectionStatus {
    return this.#status;
  }

  /** Current control holder. */
  get holder(): LiveViewControl {
    return this.#holder;
  }

  /** Opens the WebSocket channel and sends the initial `open` message with the grant token. */
  open(): void {
    if (this.#socket !== null) {
      return;
    }
    this.#closing = false;
    this.#endedReason = undefined;
    this.#openSocket(this.#url, this.#token);
  }

  /** Closes the WebSocket channel cleanly. */
  disconnect(): void {
    this.#closing = true;
    const socket = this.#socket;
    this.#socket = null;
    if (socket !== null) {
      socket.close();
    }
    if (this.#status !== "disconnected") {
      this.#setStatus({ status: "disconnected" });
    }
  }

  /** Sends an acknowledgement for a rendered frame number. */
  acknowledge(frame: number): void {
    this.#send({ kind: "acknowledge", frame });
  }

  /** Updates the engine with the viewer's current viewport size. */
  sendScreen(screen: LiveViewScreen): void {
    this.#screen = screen;
    if (this.#status === "connected") {
      this.#send({ kind: "screen", screen });
    }
  }

  /** Requests control of the Session. */
  takeControl(): void {
    this.#sendControl("take");
  }

  /** Hands control of the Session back. */
  handBack(): void {
    this.#sendControl("hand_back");
  }

  /** Forces control as an operator. */
  forceControl(): void {
    this.#sendControl("force");
  }

  /** Grants a pending control request from another viewer. */
  grantControlRequest(): void {
    this.#sendControl("grant");
  }

  /** Denies a pending control request from another viewer. */
  denyControlRequest(): void {
    this.#sendControl("deny");
  }

  /** Switches the shown tab to `page`. */
  selectTab(page: string): void {
    this.#send({ kind: "tab", page });
  }

  #sendControl(act: LiveViewControlAct): void {
    this.#send({ kind: "control", act });
  }

  #openSocket(url: string, token: string): void {
    this.#setStatus({ status: "connecting", session: this.#session });
    let socket: WebSocket;
    try {
      socket = new WebSocket(url);
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      this.#setStatus({
        status: "error",
        error: { code: "connection_failed", message },
      });
      return;
    }
    this.#socket = socket;

    socket.addEventListener("open", () => {
      if (this.#socket !== socket) {
        return;
      }
      this.#send({
        kind: "open",
        token,
        session: this.#session,
        screen: this.#screen,
      });
    });

    socket.addEventListener("message", (event) => {
      if (this.#socket !== socket || typeof event.data !== "string") {
        return;
      }
      const message = parseEngineMessage(event.data);
      if (message !== null) {
        this.#handleMessage(socket, message);
      }
    });

    socket.addEventListener("error", () => {
      if (this.#socket !== socket || this.#closing) {
        return;
      }
      this.#setStatus({
        status: "error",
        error: { code: "connection_error", message: "WebSocket transport error" },
      });
    });

    socket.addEventListener("close", () => {
      if (this.#socket !== socket) {
        return;
      }
      this.#socket = null;
      if (!this.#closing && this.#status !== "disconnected") {
        const detail: LiveViewConnectionEventDetail =
          this.#endedReason === undefined
            ? { status: "disconnected" }
            : { status: "disconnected", reason: this.#endedReason };
        this.#setStatus(detail);
      }
    });
  }

  #handleMessage(socket: WebSocket, message: LiveViewEngineMessage): void {
    switch (message.kind) {
      case "opened":
        this.#setStatus({
          status: "connected",
          session: message.session,
          tier: message.tier,
        });
        break;
      case "tier":
        this.#onSession?.({ kind: "tier", tier: message.tier });
        break;
      case "frame":
        this.#onSession?.({
          kind: "frame",
          frame: message.frame,
          page: message.page,
          width: message.width,
          height: message.height,
          data: message.data,
        });
        break;
      case "tabs":
        this.#onSession?.({
          kind: "tabs",
          tabs: message.tabs,
          shown: message.shown,
        });
        break;
      case "control": {
        this.#holder = message.holder;
        this.#holderName = message.holderName;
        const detail: LiveViewControlEventDetail =
          message.holderName === undefined
            ? { holder: message.holder }
            : { holder: message.holder, holderName: message.holderName };
        this.#onControl?.(detail);
        break;
      }
      case "control_result":
        this.#onControl?.(this.#controlDetail({ outcome: message.outcome }));
        break;
      case "control_request":
        this.#onControl?.(this.#controlDetail({ requester: message.requester }));
        break;
      case "control_request_ended":
        this.#onControl?.(this.#controlDetail({ requestEnded: message.reason }));
        break;
      case "idle_warning":
        this.#onControl?.(this.#controlDetail({ idleWarning: true }));
        break;
      case "released":
        this.#holder = "waiting";
        this.#holderName = undefined;
        this.#onControl?.({ holder: "waiting", releasedReason: message.reason });
        break;
      case "pause":
        this.#onSession?.({ kind: "pause", pause: message.pause });
        break;
      case "redirect":
        if (this.#redirects >= MAX_REDIRECTS) {
          this.#setStatus({
            status: "error",
            error: { code: "redirect_limit", message: "Too many Live view redirects" },
          });
          this.disconnect();
          return;
        }
        this.#redirects += 1;
        this.#url = message.url;
        this.#token = message.token;
        this.#socket = null;
        socket.close();
        this.#openSocket(message.url, message.token);
        break;
      case "error":
        this.#setStatus({ status: "error", error: message.error });
        break;
      case "ended":
        this.#endedReason = message.reason;
        this.#onSession?.({ kind: "ended", reason: message.reason });
        this.#setStatus({ status: "disconnected", reason: message.reason });
        break;
    }
  }

  #controlDetail(
    extra: Partial<Omit<LiveViewControlEventDetail, "holder" | "holderName">>,
  ): LiveViewControlEventDetail {
    return {
      holder: this.#holder,
      ...(this.#holderName === undefined ? {} : { holderName: this.#holderName }),
      ...extra,
    };
  }

  #setStatus(detail: LiveViewConnectionEventDetail): void {
    this.#status = detail.status;
    this.#onConnection?.(detail);
  }

  #send(message: LiveViewViewerMessage): void {
    const socket = this.#socket;
    if (socket !== null && socket.readyState === WebSocket.OPEN) {
      socket.send(serializeViewerMessage(message));
    }
  }
}
