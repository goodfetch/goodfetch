// The codec page's script (ADR 0074): for each sample `/samples.json`
// lists, it asks `canPlayType` and Media Capabilities about the sample's
// type, decodes the sample, and compares what it decoded with the expected
// result. A video plays muted to its first presented frame, which is drawn
// to a canvas and read at its center; an audio sample is decoded with Web
// Audio (falling back to muted media-element playback with `captureStream`
// for platform-only Mojo codecs such as xHE-AAC that `decodeAudioData`
// rejects) and its frequency read from its upward zero crossings. It shows
// each sample's answers, observed result and whether it `decoded` to the
// expected one as JSON in `#results`, by name, and sets
// `data-codecs="done"` on the root element.
"use strict";

/** How long a video may take to present its first frame. */
const LOAD_MS = 5000;

/** The sample rate audio is decoded at. */
const SAMPLE_RATE = 48_000;

/** Media Capabilities' answer for a sample, or the error it threw. */
const capabilities = async (sample) => {
  const configuration =
    sample.kind === "video"
      ? {
          type: "file",
          video: {
            contentType: sample.type,
            width: sample.expected.width,
            height: sample.expected.height,
            bitrate: 100_000,
            framerate: 10,
          },
        }
      : {
          type: "file",
          audio: {
            contentType: sample.type,
            channels: String(sample.expected.channels),
            bitrate: 64_000,
            samplerate: SAMPLE_RATE,
          },
        };
  try {
    const { supported, smooth, powerEfficient } =
      await navigator.mediaCapabilities.decodingInfo(configuration);
    return { supported, smooth, powerEfficient };
  } catch (error) {
    return { error: String(error) };
  }
};

/**
 * Resolves once `video` has presented its first frame, which it plays to
 * and pauses on; rejects on an error or after `LOAD_MS`. Drawn as soon as
 * `loadeddata` fires, a paused video's first frame is not always ready and
 * sometimes draws nothing, a transparent black; once presented it draws.
 * The `play()` that `pause()` interrupts rejects after the promise has
 * settled, which changes nothing.
 */
const firstFrame = (video) =>
  new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error("no frame in time")), LOAD_MS);
    video.requestVideoFrameCallback(() => {
      clearTimeout(timer);
      video.pause();
      resolve();
    });
    video.addEventListener("loadeddata", () => {
      video.play().catch((error) => {
        clearTimeout(timer);
        reject(error);
      });
    });
    video.addEventListener("error", () => {
      clearTimeout(timer);
      reject(new Error(`media error ${video.error?.code}`));
    });
  });

/** A video sample's size, duration and first frame's color at its center. */
const decodeVideo = async (url) => {
  const video = document.createElement("video");
  video.muted = true;
  video.preload = "auto";
  const loaded = firstFrame(video);
  video.src = url;
  await loaded;
  const canvas = document.createElement("canvas");
  canvas.width = video.videoWidth;
  canvas.height = video.videoHeight;
  const context = canvas.getContext("2d", { willReadFrequently: true });
  context.drawImage(video, 0, 0);
  const [red, green, blue] = context.getImageData(
    Math.floor(canvas.width / 2),
    Math.floor(canvas.height / 2),
    1,
    1,
  ).data;
  return {
    width: video.videoWidth,
    height: video.videoHeight,
    duration: video.duration,
    color: [red, green, blue],
  };
};

/** The frequency of a mono waveform, from the median upward zero-crossing period. */
const frequencyOf = (data, sampleRate) => {
  const crossings = [];
  for (let index = 1; index < data.length; index += 1) {
    if (data[index - 1] < 0 && data[index] >= 0) {
      crossings.push(index);
    }
  }
  // The median period, so the ringing a lossy encoder leaves in its padding
  // does not count.
  const periods = crossings.slice(1).map((crossing, index) => crossing - crossings[index]);
  periods.sort((left, right) => left - right);
  const period = periods[Math.floor(periods.length / 2)];
  return period === undefined ? 0 : sampleRate / period;
};

/**
 * Decodes an audio sample by playing it muted through a `<video>` element and
 * reading PCM frames from `captureStream()`, so platform-only Mojo decoders
 * (such as xHE-AAC via AudioToolbox on macOS or Media Foundation on Windows)
 * that Web Audio's `decodeAudioData` rejects are exercised. A `<video>`
 * element is used because Chromium's autoplay policy permits muted `<video>`
 * without user activation while rejecting muted `<audio>`, and
 * `captureStream()` taps decoded PCM before output muting.
 */
const decodeAudioElement = async (url) => {
  const element = document.createElement("video");
  element.muted = true;
  element.preload = "auto";
  if (
    typeof element.captureStream !== "function" ||
    typeof MediaStreamTrackProcessor !== "function"
  ) {
    throw new Error("media-element audio capture unavailable");
  }
  let reader = null;
  let stream = null;
  let reading = null;
  try {
    await new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error("audio metadata timeout")), LOAD_MS);
      const finish = (callback) => {
        clearTimeout(timer);
        callback();
      };
      element.addEventListener("loadedmetadata", () => finish(resolve), { once: true });
      element.addEventListener(
        "error",
        () => finish(() => reject(new Error(`media error ${element.error?.code}`))),
        { once: true },
      );
      element.src = url;
    });

    stream = element.captureStream();
    const track = await new Promise((resolve, reject) => {
      const existing = stream.getAudioTracks()[0];
      if (existing !== undefined) {
        resolve(existing);
        return;
      }
      const timer = setTimeout(() => reject(new Error("no captured audio track")), LOAD_MS);
      const cleanup = () => {
        clearTimeout(timer);
        stream.removeEventListener("addtrack", onAddTrack);
        element.removeEventListener("error", onError);
      };
      const onAddTrack = (event) => {
        if (event.track.kind === "audio") {
          cleanup();
          resolve(event.track);
        }
      };
      const onError = () => {
        cleanup();
        reject(new Error(`media error ${element.error?.code}`));
      };
      stream.addEventListener("addtrack", onAddTrack);
      element.addEventListener("error", onError, { once: true });
    });

    const processor = new MediaStreamTrackProcessor({ track });
    reader = processor.readable.getReader();
    const chunks = [];
    let channels = 0;
    let sampleRate = 0;
    let readError = null;
    reading = (async () => {
      try {
        for (;;) {
          const { value: frame, done } = await reader.read();
          if (done) {
            break;
          }
          try {
            channels = frame.numberOfChannels;
            sampleRate = frame.sampleRate;
            const samples = new Float32Array(frame.numberOfFrames);
            frame.copyTo(samples, { planeIndex: 0, format: "f32-planar" });
            chunks.push(samples);
          } finally {
            frame.close();
          }
        }
      } catch (error) {
        readError = error;
      }
    })();

    await new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error("audio playback timeout")), LOAD_MS);
      const finish = (callback) => {
        clearTimeout(timer);
        callback();
      };
      element.addEventListener("ended", () => finish(resolve), { once: true });
      element.addEventListener(
        "error",
        () => finish(() => reject(new Error(`media error ${element.error?.code}`))),
        { once: true },
      );
      element.play().catch((error) => finish(() => reject(error)));
    });

    track.stop();
    await reading;
    reader.releaseLock();
    reader = null;
    if (readError !== null) {
      throw readError;
    }
    if (channels === 0 || sampleRate === 0 || chunks.length === 0) {
      throw new Error("no decoded audio frames");
    }
    const total = chunks.reduce((sum, chunk) => sum + chunk.length, 0);
    const data = new Float32Array(total);
    let offset = 0;
    for (const chunk of chunks) {
      data.set(chunk, offset);
      offset += chunk.length;
    }
    return {
      channels,
      duration: element.duration,
      frequency: frequencyOf(data, sampleRate),
    };
  } finally {
    if (stream !== null) {
      for (const track of stream.getTracks()) {
        track.stop();
      }
    }
    if (reading !== null) {
      await reading;
    }
    if (reader !== null) {
      reader.releaseLock();
    }
    element.pause();
    element.removeAttribute("src");
    element.load();
  }
};

/** An audio sample's channels, duration and frequency from its upward zero crossings. */
const decodeAudio = async (url) => {
  const bytes = await (await fetch(url)).arrayBuffer();
  const context = new OfflineAudioContext(1, SAMPLE_RATE, SAMPLE_RATE);
  try {
    const buffer = await context.decodeAudioData(bytes);
    return {
      channels: buffer.numberOfChannels,
      duration: buffer.duration,
      frequency: frequencyOf(buffer.getChannelData(0), buffer.sampleRate),
    };
  } catch {
    return decodeAudioElement(url);
  }
};

/** Whether `observed` is the `expected` result, within `tolerance`. */
const matches = (expected, observed, tolerance) =>
  Object.entries(expected).every(([field, value]) => {
    const seen = observed[field];
    if (field === "color") {
      return value.every((channel, index) => Math.abs(channel - seen[index]) <= tolerance.color);
    }
    if (field in tolerance) {
      return Math.abs(value - seen) <= tolerance[field];
    }
    return value === seen;
  });

const run = async () => {
  const { tolerance, samples } = await (await fetch("/samples.json")).json();
  const results = {};
  for (const sample of samples) {
    const element = document.createElement(sample.kind);
    const url = `/samples/${sample.file}`;
    let observed = {};
    try {
      observed = await (sample.kind === "video" ? decodeVideo(url) : decodeAudio(url));
    } catch (error) {
      observed = { error: String(error) };
    }
    results[sample.name] = {
      can_play_type: element.canPlayType(sample.type),
      media_capabilities: await capabilities(sample),
      expected: sample.expected,
      observed,
      decoded: !("error" in observed) && matches(sample.expected, observed, tolerance),
    };
  }
  document.getElementById("results").textContent = JSON.stringify(results);
  document.documentElement.dataset.codecs = "done";
};

void run();
