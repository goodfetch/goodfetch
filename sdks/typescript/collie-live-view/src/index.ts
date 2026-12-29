// `@goodfetch/collie-live-view` — Goodfetch Collie's `<goodfetch-live-view>`
// web component (ADRs 0031, 0090, 0095, 0149).
import { defineLiveViewElement } from "./element.ts";

export {
  LiveViewChannel,
  isLiveViewConnectionDetail,
  isLiveViewControlDetail,
  isLiveViewSessionDetail,
  type LiveViewChannelOptions,
  type LiveViewConnectionEventDetail,
  type LiveViewConnectionStatus,
  type LiveViewControlEventDetail,
  type LiveViewSessionEventDetail,
} from "./channel.ts";
export {
  GOODFETCH_LIVE_VIEW_TAG,
  GoodfetchLiveViewElement,
  defineLiveViewElement,
  type GoodfetchLiveViewEventMap,
} from "./element.ts";
export {
  parseEngineMessage,
  serializeViewerMessage,
  type LiveViewControl,
  type LiveViewControlAct,
  type LiveViewControlOutcome,
  type LiveViewControlRequestEnd,
  type LiveViewEnd,
  type LiveViewEngineMessage,
  type LiveViewEngineStep,
  type LiveViewErrorObject,
  type LiveViewInput,
  type LiveViewModifier,
  type LiveViewPauseOrigin,
  type LiveViewPauseState,
  type LiveViewPoint,
  type LiveViewPress,
  type LiveViewReleaseReason,
  type LiveViewScreen,
  type LiveViewSignal,
  type LiveViewTab,
  type LiveViewTier,
  type LiveViewViewerMessage,
} from "./protocol.ts";

defineLiveViewElement();
