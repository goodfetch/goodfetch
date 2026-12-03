// `@goodfetch/collie-live-view-react` — Goodfetch Collie's React wrapper for
// `<goodfetch-live-view>` (ADRs 0031, 0090, 0095, 0149).
import {
  createElement,
  forwardRef,
  useLayoutEffect,
  useRef,
  type CSSProperties,
  type ForwardedRef,
  type ForwardRefExoticComponent,
  type RefAttributes,
} from "react";
import {
  GOODFETCH_LIVE_VIEW_TAG,
  GoodfetchLiveViewElement,
  defineLiveViewElement,
  type LiveViewConnectionEventDetail,
  type LiveViewControlEventDetail,
  type LiveViewSessionEventDetail,
} from "@goodfetch/collie-live-view";

export {
  GOODFETCH_LIVE_VIEW_TAG,
  GoodfetchLiveViewElement,
  defineLiveViewElement,
  type GoodfetchLiveViewEventMap,
  type LiveViewConnectionEventDetail,
  type LiveViewConnectionStatus,
  type LiveViewControl,
  type LiveViewControlAct,
  type LiveViewControlEventDetail,
  type LiveViewControlOutcome,
  type LiveViewControlRequestEnd,
  type LiveViewEnd,
  type LiveViewErrorObject,
  type LiveViewPauseState,
  type LiveViewReleaseReason,
  type LiveViewScreen,
  type LiveViewSessionEventDetail,
  type LiveViewTab,
  type LiveViewTier,
} from "@goodfetch/collie-live-view";

defineLiveViewElement();

/** Props for Goodfetch Collie's `<GoodfetchLiveView>` React component. */
export interface GoodfetchLiveViewProps {
  /** WebSocket URL of the Daemon's `/live-view` channel. */
  readonly url?: string | undefined;
  /** Session identifier to watch. */
  readonly session?: string | undefined;
  /** Short-lived grant token for the channel. */
  readonly token?: string | undefined;
  /** Optional CSS class name applied to `<goodfetch-live-view>`. */
  readonly className?: string | undefined;
  /** Optional inline styles applied to `<goodfetch-live-view>`. */
  readonly style?: CSSProperties | undefined;
  /** Called whenever the channel's connection state changes. */
  readonly onConnection?: ((detail: LiveViewConnectionEventDetail) => void) | undefined;
  /** Called whenever Session control state or a control request changes. */
  readonly onControl?: ((detail: LiveViewControlEventDetail) => void) | undefined;
  /** Called whenever a frame, tab list, tier, pause, or end Session event arrives. */
  readonly onSession?: ((detail: LiveViewSessionEventDetail) => void) | undefined;
}

interface CallbackBag {
  onConnection: ((detail: LiveViewConnectionEventDetail) => void) | undefined;
  onControl: ((detail: LiveViewControlEventDetail) => void) | undefined;
  onSession: ((detail: LiveViewSessionEventDetail) => void) | undefined;
}

function assignRef(
  forwarded: ForwardedRef<GoodfetchLiveViewElement>,
  node: GoodfetchLiveViewElement | null,
): void {
  if (typeof forwarded === "function") {
    forwarded(node);
  } else if (forwarded !== null) {
    forwarded.current = node;
  }
}

function isObjectRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isConnectionDetail(value: unknown): value is LiveViewConnectionEventDetail {
  return isObjectRecord(value) && typeof value["status"] === "string";
}

function isControlDetail(value: unknown): value is LiveViewControlEventDetail {
  return isObjectRecord(value) && typeof value["holder"] === "string";
}

function isSessionDetail(value: unknown): value is LiveViewSessionEventDetail {
  return isObjectRecord(value) && typeof value["kind"] === "string";
}

/**
 * React wrapper for `<goodfetch-live-view>` that syncs `url`, `session`, and
 * `token` and forwards `goodfetch-connection`, `goodfetch-control`, and
 * `goodfetch-session` events.
 */
export const GoodfetchLiveView: ForwardRefExoticComponent<
  GoodfetchLiveViewProps & RefAttributes<GoodfetchLiveViewElement>
> = forwardRef<GoodfetchLiveViewElement, GoodfetchLiveViewProps>(
  function GoodfetchLiveView(props, forwardedRef) {
    const { url, session, token, className, style, onConnection, onControl, onSession } = props;
    const elementRef = useRef<GoodfetchLiveViewElement | null>(null);
    const callbacksRef = useRef<CallbackBag>({ onConnection, onControl, onSession });
    callbacksRef.current.onConnection = onConnection;
    callbacksRef.current.onControl = onControl;
    callbacksRef.current.onSession = onSession;

    useLayoutEffect(() => {
      const element = elementRef.current;
      if (element === null) {
        return undefined;
      }

      const handleConnection = (event: Event): void => {
        if (event instanceof CustomEvent && isConnectionDetail(event.detail)) {
          callbacksRef.current.onConnection?.(event.detail);
        }
      };
      const handleControl = (event: Event): void => {
        if (event instanceof CustomEvent && isControlDetail(event.detail)) {
          callbacksRef.current.onControl?.(event.detail);
        }
      };
      const handleSession = (event: Event): void => {
        if (event instanceof CustomEvent && isSessionDetail(event.detail)) {
          callbacksRef.current.onSession?.(event.detail);
        }
      };

      element.addEventListener("goodfetch-connection", handleConnection);
      element.addEventListener("goodfetch-control", handleControl);
      element.addEventListener("goodfetch-session", handleSession);
      return () => {
        element.removeEventListener("goodfetch-connection", handleConnection);
        element.removeEventListener("goodfetch-control", handleControl);
        element.removeEventListener("goodfetch-session", handleSession);
      };
    }, []);

    return createElement(GOODFETCH_LIVE_VIEW_TAG, {
      ref: (node: GoodfetchLiveViewElement | null) => {
        elementRef.current = node;
        assignRef(forwardedRef, node);
      },
      class: className,
      style,
      url,
      session,
      token,
    });
  },
);
