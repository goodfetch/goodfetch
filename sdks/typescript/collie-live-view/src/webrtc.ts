// Viewer-side WebRTC negotiation and JPEG fallback state machine for
// `<goodfetch-live-view>` (ADRs 0031, 0130).
import type { LiveViewSignal } from "./protocol.ts";

/** Minimal `RTCPeerConnection` surface used by `LiveViewWebRtcSession`. */
export interface LiveViewRtcPeer {
  readonly iceConnectionState: RTCIceConnectionState;
  readonly localDescription: { readonly sdp?: string | undefined } | null;
  addTransceiver(trackOrKind: "video", init: RTCRtpTransceiverInit): unknown;
  getTransceivers(): readonly { readonly mid: string | null }[];
  createOffer(): Promise<RTCSessionDescriptionInit>;
  setLocalDescription(description: RTCSessionDescriptionInit): Promise<void>;
  setRemoteDescription(description: RTCSessionDescriptionInit): Promise<void>;
  addIceCandidate(candidate: RTCIceCandidateInit): Promise<void>;
  addEventListener(
    type: "icecandidate",
    listener: (event: { readonly candidate: { readonly candidate: string } | null }) => void,
  ): void;
  addEventListener(
    type: "track",
    listener: (event: {
      readonly track: MediaStreamTrack;
      readonly streams: readonly MediaStream[];
    }) => void,
  ): void;
  addEventListener(type: "iceconnectionstatechange", listener: () => void): void;
  close(): void;
}

/** Minimal `<video>` surface used by `LiveViewWebRtcSession`. */
export interface LiveViewVideoSurface {
  srcObject: MediaProvider | null;
  hidden: boolean | string;
  readonly paused: boolean;
  readonly videoWidth: number;
  readonly videoHeight: number;
  play(): Promise<void>;
  addEventListener(type: "loadedmetadata" | "resize" | "playing", listener: () => void): void;
  removeEventListener(type: "loadedmetadata" | "resize" | "playing", listener: () => void): void;
}

/** Minimal `<canvas>` surface used by `LiveViewWebRtcSession`. */
export interface LiveViewCanvasSurface {
  hidden: boolean | string;
}

/** Metadata from an incoming JPEG `frame` message on the Live view channel. */
export interface LiveViewJpegFrameInfo {
  readonly frame?: number | undefined;
  readonly width?: number | undefined;
  readonly height?: number | undefined;
}

/** Dependencies for one `<goodfetch-live-view>` WebRTC session. */
export interface LiveViewWebRtcSessionOptions {
  readonly video: LiveViewVideoSurface;
  readonly canvas: LiveViewCanvasSurface;
  readonly sendSignal: (signal: LiveViewSignal) => void;
  /**
   * Fallback notification of decoded `<video>` pixel dimensions on
   * `loadedmetadata`, `resize`, and `playing`. Callers should treat these as a
   * fallback only when no remote CSS viewport dimensions were received on the
   * channel, since the video stream may be downscaled or HiDPI.
   */
  readonly onVideoDimensions?: ((width: number, height: number) => void) | undefined;
  readonly createPeer?: (() => LiveViewRtcPeer | null) | undefined;
  /**
   * Maximum milliseconds to wait for an `answer` after sending `offer` before
   * closing the negotiating peer as a silent engine fallback. Defaults to 10s.
   */
  readonly answerTimeoutMs?: number | undefined;
}

const DEFAULT_ANSWER_TIMEOUT_MS = 10_000;

function defaultCreatePeer(): LiveViewRtcPeer | null {
  if (typeof RTCPeerConnection === "undefined") {
    return null;
  }
  try {
    return new RTCPeerConnection({ iceServers: [] });
  } catch {
    return null;
  }
}

/**
 * Manages one viewer's `RTCPeerConnection` lifecycle alongside `<canvas>` JPEG
 * rendering:
 * - Queues local `icecandidate` signals until after the `offer` is sent.
 * - Queues remote `candidate` signals until after `setRemoteDescription(answer)`.
 * - Keeps a negotiating peer alive across pre-offer JPEG frames while continuing
 *   to render on `<canvas>` until ICE connects or `<video>` starts playing.
 * - Falls back cleanly to `<canvas>` on ICE failure, signalling/playback error,
 *   or post-answer / post-active fallback JPEG frames from the engine.
 */
export class LiveViewWebRtcSession {
  readonly #video: LiveViewVideoSurface;
  readonly #canvas: LiveViewCanvasSurface;
  readonly #sendSignal: (signal: LiveViewSignal) => void;
  readonly #onVideoDimensions: ((width: number, height: number) => void) | undefined;
  readonly #createPeer: () => LiveViewRtcPeer | null;
  readonly #answerTimeoutMs: number;

  #peer: LiveViewRtcPeer | null = null;
  #active = false;
  #hasTrack = false;
  #offerSent = false;
  #answerReceived = false;
  #remoteDescriptionSet = false;
  #hasViewportDimensions = false;
  #postOfferJpegFrames = 0;
  #lastJpegFrame: number | null = null;
  #answerTimer: ReturnType<typeof setTimeout> | null = null;
  #pendingLocalCandidates: string[] = [];
  #pendingRemoteCandidates: string[] = [];
  #videoListenersAttached = false;

  readonly #onVideoMetadataOrResize = (): void => {
    this.#syncVideoDimensions();
  };

  readonly #onVideoPlaying = (): void => {
    this.#syncVideoDimensions();
    if (this.#peer !== null) {
      this.#maybeActivate(this.#peer, true);
    }
  };

  constructor(options: LiveViewWebRtcSessionOptions) {
    this.#video = options.video;
    this.#canvas = options.canvas;
    this.#sendSignal = options.sendSignal;
    this.#onVideoDimensions = options.onVideoDimensions;
    this.#createPeer = options.createPeer ?? defaultCreatePeer;
    this.#answerTimeoutMs = options.answerTimeoutMs ?? DEFAULT_ANSWER_TIMEOUT_MS;
  }

  /** Whether `<video>` is currently active and replacing `<canvas>`. */
  get isActive(): boolean {
    return this.#active;
  }

  /** Whether a peer connection is open (negotiating or active). */
  get isOpen(): boolean {
    return this.#peer !== null;
  }

  /** Opens a new recvonly VP8 video peer and begins offer/ICE negotiation. */
  start(): void {
    this.close();
    let peer: LiveViewRtcPeer | null;
    try {
      peer = this.#createPeer();
    } catch {
      return;
    }
    if (peer === null) {
      return;
    }
    this.#peer = peer;
    this.#attachVideoListeners();
    peer.addTransceiver("video", { direction: "recvonly" });

    peer.addEventListener("icecandidate", (event) => {
      if (this.#peer !== peer) {
        return;
      }
      const candidate = event.candidate?.candidate;
      if (candidate === undefined || candidate === "") {
        return;
      }
      if (this.#offerSent) {
        this.#sendSignal({ step: "candidate", candidate });
      } else {
        this.#pendingLocalCandidates.push(candidate);
      }
    });

    peer.addEventListener("track", (event) => {
      if (this.#peer !== peer) {
        return;
      }
      const stream =
        event.streams[0] ??
        (typeof MediaStream !== "undefined" ? new MediaStream([event.track]) : null);
      if (stream === null) {
        return;
      }
      this.#video.srcObject = stream;
      this.#hasTrack = true;
      this.#maybeActivate(peer, false);
      void this.#video.play().catch(() => {
        if (this.#peer === peer) {
          this.close();
        }
      });
    });

    peer.addEventListener("iceconnectionstatechange", () => {
      if (this.#peer !== peer) {
        return;
      }
      const state = peer.iceConnectionState;
      if (state === "connected" || state === "completed") {
        this.#maybeActivate(peer, false);
      } else if (state === "failed" || state === "disconnected" || state === "closed") {
        this.close();
      }
    });

    void (async () => {
      try {
        const offer = await peer.createOffer();
        if (this.#peer !== peer || offer.sdp === undefined) {
          return;
        }
        await peer.setLocalDescription(offer);
        if (this.#peer !== peer) {
          return;
        }
        const localSdp = peer.localDescription?.sdp ?? offer.sdp;
        this.#sendSignal({ step: "offer", sdp: localSdp });
        this.#offerSent = true;
        this.#postOfferJpegFrames = 0;
        this.#armAnswerTimeout(peer);
        const queued = this.#pendingLocalCandidates.splice(0);
        for (const candidate of queued) {
          if (this.#peer !== peer) {
            return;
          }
          this.#sendSignal({ step: "candidate", candidate });
        }
      } catch {
        if (this.#peer === peer) {
          this.close();
        }
      }
    })();
  }

  /** Handles an incoming WebRTC signal (`answer` or `candidate`) from the engine. */
  handleSignal(signal: LiveViewSignal): void {
    const peer = this.#peer;
    if (peer === null) {
      return;
    }
    if (signal.step === "answer") {
      this.#answerReceived = true;
      this.#clearAnswerTimeout();
      void (async () => {
        try {
          await peer.setRemoteDescription({ type: "answer", sdp: signal.sdp });
          if (this.#peer !== peer) {
            return;
          }
          this.#remoteDescriptionSet = true;
          const queued = this.#pendingRemoteCandidates.splice(0);
          for (const candidate of queued) {
            if (this.#peer !== peer) {
              return;
            }
            await this.#addRemoteCandidate(peer, candidate);
          }
        } catch {
          if (this.#peer === peer) {
            this.close();
          }
        }
      })();
    } else if (signal.step === "candidate") {
      if (!this.#remoteDescriptionSet) {
        this.#pendingRemoteCandidates.push(signal.candidate);
        return;
      }
      void this.#addRemoteCandidate(peer, signal.candidate).catch(() => {
        if (this.#peer === peer) {
          this.close();
        }
      });
    }
  }

  /** Notifies the session that `<video>` started playing decoded frames. */
  handleVideoPlaying(): void {
    this.#onVideoPlaying();
  }

  /**
   * Notifies the session that a JPEG `frame` arrived on the channel.
   *
   * Pre-offer frames arrive while `createOffer`/`setLocalDescription` is still
   * pending, and at most one already-in-flight JPEG frame may arrive right
   * after `offer` is sent before the engine enters `WebRtcState::Connecting`.
   * Leave the negotiating peer open for those frames. Once WebRTC became
   * active, an `answer` was received, or the engine keeps streaming JPEG frames
   * (a re-sent frame number after `resume_jpeg_fallback()` or a second
   * post-offer JPEG frame) without answering, close the peer and stay on
   * `<canvas>`.
   */
  handleJpegFrame(info?: LiveViewJpegFrameInfo): void {
    if (
      info?.width !== undefined &&
      info.width > 0 &&
      info.height !== undefined &&
      info.height > 0
    ) {
      this.#hasViewportDimensions = true;
    }
    const previousFrame = this.#lastJpegFrame;
    if (info?.frame !== undefined) {
      this.#lastJpegFrame = info.frame;
    }
    if (this.#peer === null) {
      return;
    }
    if (this.#active || this.#answerReceived) {
      this.close();
      return;
    }
    if (!this.#offerSent) {
      return;
    }
    this.#postOfferJpegFrames += 1;
    const resentFrame =
      info?.frame !== undefined && previousFrame !== null && info.frame <= previousFrame;
    if (resentFrame || this.#postOfferJpegFrames >= 2) {
      this.close();
    }
  }

  /** Closes any active/negotiating peer and restores `<canvas>` visibility. */
  close(): void {
    const peer = this.#peer;
    this.#peer = null;
    this.#active = false;
    this.#hasTrack = false;
    this.#offerSent = false;
    this.#answerReceived = false;
    this.#remoteDescriptionSet = false;
    this.#hasViewportDimensions = false;
    this.#postOfferJpegFrames = 0;
    this.#lastJpegFrame = null;
    this.#clearAnswerTimeout();
    this.#pendingLocalCandidates = [];
    this.#pendingRemoteCandidates = [];
    this.#detachVideoListeners();
    if (peer !== null) {
      peer.close();
    }
    this.#video.srcObject = null;
    this.#video.hidden = true;
    this.#canvas.hidden = false;
  }

  #armAnswerTimeout(peer: LiveViewRtcPeer): void {
    this.#clearAnswerTimeout();
    if (!Number.isFinite(this.#answerTimeoutMs) || this.#answerTimeoutMs <= 0) {
      return;
    }
    this.#answerTimer = setTimeout(() => {
      this.#answerTimer = null;
      if (this.#peer === peer && !this.#answerReceived) {
        this.close();
      }
    }, this.#answerTimeoutMs);
  }

  #clearAnswerTimeout(): void {
    if (this.#answerTimer !== null) {
      clearTimeout(this.#answerTimer);
      this.#answerTimer = null;
    }
  }

  #attachVideoListeners(): void {
    if (this.#videoListenersAttached) {
      return;
    }
    this.#video.addEventListener("loadedmetadata", this.#onVideoMetadataOrResize);
    this.#video.addEventListener("resize", this.#onVideoMetadataOrResize);
    this.#video.addEventListener("playing", this.#onVideoPlaying);
    this.#videoListenersAttached = true;
  }

  #detachVideoListeners(): void {
    if (!this.#videoListenersAttached) {
      return;
    }
    this.#video.removeEventListener("loadedmetadata", this.#onVideoMetadataOrResize);
    this.#video.removeEventListener("resize", this.#onVideoMetadataOrResize);
    this.#video.removeEventListener("playing", this.#onVideoPlaying);
    this.#videoListenersAttached = false;
  }

  #syncVideoDimensions(): void {
    if (
      this.#peer !== null &&
      !this.#hasViewportDimensions &&
      this.#video.videoWidth > 0 &&
      this.#video.videoHeight > 0
    ) {
      this.#onVideoDimensions?.(this.#video.videoWidth, this.#video.videoHeight);
    }
  }

  #maybeActivate(peer: LiveViewRtcPeer, videoPlaying: boolean): void {
    if (this.#peer !== peer || !this.#hasTrack) {
      return;
    }
    const iceConnected =
      peer.iceConnectionState === "connected" || peer.iceConnectionState === "completed";
    if (!iceConnected && !videoPlaying) {
      return;
    }
    this.#active = true;
    this.#video.hidden = false;
    this.#canvas.hidden = true;
    if (this.#video.paused) {
      void this.#video.play().catch(() => {
        if (this.#peer === peer) {
          this.close();
        }
      });
    }
  }

  async #addRemoteCandidate(peer: LiveViewRtcPeer, candidate: string): Promise<void> {
    const mid = peer.getTransceivers()[0]?.mid ?? "0";
    await peer.addIceCandidate({ candidate, sdpMid: mid });
  }
}
