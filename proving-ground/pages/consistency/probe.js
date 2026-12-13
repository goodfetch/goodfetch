// The consistency probes' reader (ADR 0074), the same classic script in a
// window and in a worker: `consistencyProbe(page)` reads each surface of the
// context it runs in, posts one report per surface to its own origin's
// `/reports?page=<page>`, and resolves to the values it read. A value is
// reported as JSON text: `null` when the context does not have the
// surface, `{"error": …}` when reading it threw.
"use strict";

/** The high-entropy user-agent client hints a site may ask for. */
const HINTS = [
  "architecture",
  "bitness",
  "formFactors",
  "fullVersionList",
  "model",
  "platformVersion",
  "wow64",
];

/**
 * Minimal self-contained WebAssembly Relaxed SIMD probe module (148 bytes):
 * exports memory `m` (1 page) and function `p` writing 16 bytes of
 * `i8x16.relaxed_swizzle` output at offset 0 (indices spanning `[0..15]`,
 * `[16..127]`, and `[128..255]` to separate x86 PSHUFB from ARM64 TBL) and
 * 16 bytes of `f32x4.relaxed_madd` output at offset 16 (fused vs unfused
 * rounding lanes).
 */
const RELAXED_SIMD_WASM = new Uint8Array([
  0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, 0x01, 0x04, 0x01, 0x60, 0x00, 0x00, 0x03, 0x02,
  0x01, 0x00, 0x05, 0x03, 0x01, 0x00, 0x01, 0x07, 0x09, 0x02, 0x01, 0x6d, 0x02, 0x00, 0x01, 0x70,
  0x00, 0x00, 0x0a, 0x70, 0x01, 0x6e, 0x00, 0x41, 0x00, 0xfd, 0x0c, 0x10, 0x11, 0x12, 0x13, 0x14,
  0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e, 0x1f, 0xfd, 0x0c, 0x00, 0x01, 0x0f,
  0x10, 0x11, 0x1f, 0x20, 0x40, 0x7f, 0x80, 0x81, 0xff, 0x05, 0x14, 0x64, 0xc8, 0xfd, 0x80, 0x02,
  0xfd, 0x0b, 0x00, 0x00, 0x41, 0x10, 0xfd, 0x0c, 0x01, 0x00, 0x80, 0x3f, 0x00, 0x08, 0x80, 0x3f,
  0x00, 0x00, 0xc0, 0x3f, 0xdb, 0x0f, 0x49, 0x40, 0xfd, 0x0c, 0x01, 0x00, 0x80, 0x3f, 0x00, 0xf8,
  0x7f, 0x3f, 0x00, 0x00, 0x00, 0x40, 0x54, 0xf8, 0x2d, 0x40, 0xfd, 0x0c, 0x02, 0x00, 0x80, 0xbf,
  0x00, 0x00, 0x80, 0xbf, 0x00, 0x00, 0x00, 0x3f, 0xbf, 0xa2, 0x08, 0xc1, 0xfd, 0x85, 0x02, 0xfd,
  0x0b, 0x00, 0x00, 0x0b,
]);

/** Deterministic 64-bit FNV-1a lowercase hex digest (synchronous, zero WebCrypto dependency). */
const digestHex = (text) => {
  let hash = 0xcbf29ce484222325n;
  const prime = 0x100000001b3n;
  const mask = 0xffffffffffffffffn;
  for (let i = 0; i < text.length; i += 1) {
    hash ^= BigInt(text.charCodeAt(i));
    hash = (hash * prime) & mask;
  }
  return hash.toString(16).padStart(16, "0");
};

/** Reads `length` bytes from `view` starting at `offset` as lowercase hex. */
const bytesHex = (view, offset, length) => {
  let hex = "";
  for (let i = 0; i < length; i += 1) {
    hex += view
      .getUint8(offset + i)
      .toString(16)
      .padStart(2, "0");
  }
  return hex;
};

/** A brand list as `brand/version` strings. */
const brands = (list) => list.map(({ brand, version }) => `${brand}/${version}`);

/** The date options this context resolves. */
const dates = () => Intl.DateTimeFormat().resolvedOptions();

/** The high-entropy hints, once asked for. */
let hints;
const hint = async (name) => {
  const data = navigator.userAgentData;
  if (data === undefined) return undefined;
  hints ??= data.getHighEntropyValues(HINTS);
  return (await hints)[name];
};

/** The WebGL parameter `name` of the debug renderer info, if any. */
const webgl = (name) => {
  if (typeof OffscreenCanvas === "undefined") return undefined;
  const context = new OffscreenCanvas(1, 1).getContext("webgl");
  if (context === null) return undefined;
  const info = context.getExtension("WEBGL_debug_renderer_info");
  return info === null ? undefined : context.getParameter(info[name]);
};

/** Sorted primitive entries from a `GPUSupportedLimits` object and its prototype chain. */
const collectLimits = (limits) => {
  if (!limits || typeof limits !== "object") return [];
  const seen = new Set();
  const entries = [];
  for (
    let cursor = limits;
    cursor !== null && cursor !== Object.prototype;
    cursor = Object.getPrototypeOf(cursor)
  ) {
    for (const key of Object.getOwnPropertyNames(cursor)) {
      if (key === "constructor" || seen.has(key)) continue;
      seen.add(key);
      try {
        const value = limits[key];
        if (typeof value === "number" || typeof value === "string" || typeof value === "boolean") {
          entries.push([key, value]);
        }
      } catch {
        // Ignore non-readable prototype accessors.
      }
    }
  }
  return entries.toSorted(([left], [right]) => (left < right ? -1 : left > right ? 1 : 0));
};

/** WebGPU adapter metadata and normalized limits/features digest; `null` when unavailable. */
const webgpuAdapter = async () => {
  const gpu = navigator.gpu;
  if (!gpu || typeof gpu.requestAdapter !== "function") return null;
  const adapter = await gpu.requestAdapter();
  if (!adapter) return null;
  const info =
    adapter.info ??
    (typeof adapter.requestAdapterInfo === "function" ? await adapter.requestAdapterInfo() : {});
  const features = adapter.features ? [...adapter.features].map(String).toSorted() : [];
  const limits = collectLimits(adapter.limits);
  const isFallbackAdapter = info?.isFallbackAdapter ?? adapter.isFallbackAdapter ?? false;
  return {
    vendor: info?.vendor ?? "",
    architecture: info?.architecture ?? "",
    device: info?.device ?? "",
    description: info?.description ?? "",
    isFallbackAdapter,
    limits_features_digest: digestHex(JSON.stringify({ features, limits })),
  };
};

/** Canonical `Float32Array` quiet-NaN payload bytes read via `DataView`. */
const cpuNanBytes = () => {
  const buffer = new ArrayBuffer(4);
  const floatView = new Float32Array(buffer);
  floatView[0] = 0 / 0;
  return bytesHex(new DataView(buffer), 0, 4);
};

/** Digest of self-contained WebAssembly Relaxed SIMD (`i8x16.relaxed_swizzle` + `f32x4.relaxed_madd`). */
const cpuWasmRelaxedSimd = async () => {
  if (typeof WebAssembly !== "object" || typeof WebAssembly.validate !== "function") {
    return null;
  }
  if (!WebAssembly.validate(RELAXED_SIMD_WASM)) {
    return null;
  }
  const { instance } = await WebAssembly.instantiate(RELAXED_SIMD_WASM);
  instance.exports.p();
  return digestHex(bytesHex(new DataView(instance.exports.m.buffer), 0, 32));
};

/** Whether `window.chrome.runtime` is present (window contexts only). */
const chromeRuntimePresent = () => {
  if (typeof window === "undefined") return undefined;
  return Boolean(self.chrome && typeof self.chrome === "object" && "runtime" in self.chrome);
};

/** Outer-minus-inner frame delta in top-level windows (`undefined` in subframes and workers). */
const outerInnerDelta = () => {
  if (typeof window === "undefined") return undefined;
  try {
    if (self !== self.top) return undefined;
  } catch {
    return undefined;
  }
  if (
    typeof self.outerWidth !== "number" ||
    typeof self.innerWidth !== "number" ||
    typeof self.outerHeight !== "number" ||
    typeof self.innerHeight !== "number"
  ) {
    return undefined;
  }
  return {
    width: self.outerWidth - self.innerWidth,
    height: self.outerHeight - self.innerHeight,
  };
};

/** Safely reads property `key` on `object` via `Reflect.get`. */
const prop = (object, key) => (object ? Reflect.get(object, key) : undefined);

/** Primary language subtag of a BCP 47 locale tag, lowercased. */
const primaryLanguage = (tag) => (tag ?? "").split("-")[0].toLowerCase();

/** Structural coherence between `navigator.plugins`, `navigator.mimeTypes`, and `pdfViewerEnabled`. */
const pluginsMimeCoherent = () => {
  if (
    typeof window === "undefined" ||
    navigator.plugins === undefined ||
    navigator.mimeTypes === undefined
  ) {
    return undefined;
  }
  const plugins = Array.from(navigator.plugins);
  const mimeTypes = Array.from(navigator.mimeTypes);
  if ((plugins.length === 0) !== (mimeTypes.length === 0)) return false;
  const pluginNames = new Set(
    plugins.map((plugin) => prop(plugin, "name")).filter((name) => typeof name === "string"),
  );
  const mimeSet = new Set(
    mimeTypes.map((mime) => prop(mime, "type")).filter((type) => typeof type === "string"),
  );
  for (const mime of mimeTypes) {
    if (typeof prop(mime, "type") !== "string") return false;
    const owner = prop(mime, "enabledPlugin");
    if (!owner || !pluginNames.has(prop(owner, "name"))) return false;
  }
  for (const plugin of plugins) {
    if (typeof prop(plugin, "name") !== "string") return false;
    const count = Number(prop(plugin, "length") ?? 0);
    for (let i = 0; i < count; i += 1) {
      const item = prop(plugin, i);
      if (!item || !mimeSet.has(prop(item, "type"))) return false;
    }
  }
  if (navigator.pdfViewerEnabled && !mimeSet.has("application/pdf")) {
    return false;
  }
  return true;
};

/** Verifies key `navigator` getters are unshadowed and report native code across windows and workers. */
const nativeGetterIntegrity = () => {
  const proto = Object.getPrototypeOf(navigator);
  if (!proto) return false;
  const names = [
    "webdriver",
    "userAgent",
    "language",
    "languages",
    "platform",
    "hardwareConcurrency",
    "plugins",
    "mimeTypes",
    "pdfViewerEnabled",
  ];
  for (const name of names) {
    if (Object.getOwnPropertyDescriptor(navigator, name) !== undefined) {
      return false;
    }
    const getter = Object.getOwnPropertyDescriptor(proto, name)?.["get"];
    if (
      typeof getter === "function" &&
      !/\{\s*\[native code\]\s*\}\s*$/.test(Function.prototype.toString.call(getter))
    ) {
      return false;
    }
  }
  return true;
};

/** Reported `prefers-color-scheme` media feature, catching contradictory dark+light spoofs. */
const matchMediaPrefersColorScheme = () => {
  if (typeof self.matchMedia !== "function") return undefined;
  const dark = self.matchMedia("(prefers-color-scheme: dark)").matches;
  const light = self.matchMedia("(prefers-color-scheme: light)").matches;
  if (dark && light) return "inconsistent";
  if (dark) return "dark";
  if (light) return "light";
  return "no-preference";
};

/** Resolved Intl locales and coherence with `navigator.language`. */
const intlResolvedLocale = () => {
  const dateTime = dates().locale;
  const number = Intl.NumberFormat().resolvedOptions().locale;
  const navBase = primaryLanguage(navigator.language);
  const dtBase = primaryLanguage(dateTime);
  const numBase = primaryLanguage(number);
  return {
    date_time: dateTime,
    number,
    coherent: Boolean(dateTime) && dateTime === number && navBase === dtBase && navBase === numBase,
  };
};

/** Each surface's reader; a window's screen is read in windows only. */
const SURFACES = {
  user_agent: () => navigator.userAgent,
  app_version: () => navigator.appVersion,
  platform: () => navigator.platform,
  language: () => navigator.language,
  languages: () => navigator.languages,
  hardware_concurrency: () => navigator.hardwareConcurrency,
  device_memory: () => navigator.deviceMemory,
  webdriver: () => navigator.webdriver,
  time_zone: () => dates().timeZone,
  locale: () => dates().locale,
  timezone_offset: () => new Date(Date.UTC(2026, 0, 1)).getTimezoneOffset(),
  ua_brands: () => navigator.userAgentData && brands(navigator.userAgentData.brands),
  ua_mobile: () => navigator.userAgentData?.mobile,
  ua_platform: () => navigator.userAgentData?.platform,
  ua_platform_version: () => hint("platformVersion"),
  ua_architecture: () => hint("architecture"),
  ua_bitness: () => hint("bitness"),
  ua_model: () => hint("model"),
  ua_wow64: () => hint("wow64"),
  ua_form_factors: () => hint("formFactors"),
  ua_full_version_list: async () => {
    const list = await hint("fullVersionList");
    return list && brands(list);
  },
  webgl_vendor: () => webgl("UNMASKED_VENDOR_WEBGL"),
  webgl_renderer: () => webgl("UNMASKED_RENDERER_WEBGL"),
  webgpu_adapter: webgpuAdapter,
  cpu_nan_bytes: cpuNanBytes,
  cpu_wasm_relaxed_simd: cpuWasmRelaxedSimd,
  chrome_runtime_present: chromeRuntimePresent,
  outer_inner_delta: outerInnerDelta,
  pdf_viewer_enabled: () =>
    typeof navigator.pdfViewerEnabled === "boolean" ? navigator.pdfViewerEnabled : undefined,
  plugins_mime_coherent: pluginsMimeCoherent,
  native_getter_integrity: nativeGetterIntegrity,
  match_media_prefers_color_scheme: matchMediaPrefersColorScheme,
  intl_resolved_locale: intlResolvedLocale,
  screen_width: () => self.screen?.width,
  screen_height: () => self.screen?.height,
  screen_avail_width: () => self.screen?.availWidth,
  screen_avail_height: () => self.screen?.availHeight,
  screen_color_depth: () => self.screen?.colorDepth,
  device_pixel_ratio: () => self.devicePixelRatio,
};

/** Posts one surface's value to the site; rejects when the site does not record it. */
const report = async (page, check, observed) => {
  const response = await fetch(`/reports?page=${page}`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ page, check, observed }),
  });
  if (!response.ok) {
    throw new Error(`${check}: the report got ${response.status}`);
  }
};

self.consistencyProbe = async (page) => {
  const values = {};
  for (const [surface, read] of Object.entries(SURFACES)) {
    let value;
    try {
      value = await read();
    } catch (error) {
      value = { error: String(error) };
    }
    values[surface] = JSON.parse(JSON.stringify(value ?? null));
  }
  const sent = await Promise.allSettled(
    Object.entries(values).map(([check, value]) => report(page, check, JSON.stringify(value))),
  );
  const unreported = sent
    .filter((outcome) => outcome.status === "rejected")
    .map((outcome) => String(outcome.reason));
  if (unreported.length > 0) {
    // Shown beside the values, so a report the site missed is never silent.
    values.unreported = unreported;
  }
  return values;
};
