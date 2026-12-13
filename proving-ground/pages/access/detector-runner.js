// Hermetic runner for the Proving ground's Rung 1 vendored MIT detectors
// (spec #4628, ticket #4635). Loads only the local embedded asset, enforces
// zero external network requests, and posts structured JSON findings to
// `/reports` for differential ADR 0074 oracle grading.
"use strict";

const sortedUnique = (items) =>
  Array.from(new Set(items.filter(Boolean).map(String))).toSorted((a, b) => a.localeCompare(b));

const extractCreepHash = () => {
  const nodes = document.querySelectorAll(
    "#creep-fingerprint, #fingerprint-data .fingerprint-header .ellipsis-all",
  );
  for (const node of nodes) {
    const raw = (node.textContent || "").trim();
    if (!/^FP ID:/i.test(raw)) {
      continue;
    }
    const cleaned = raw.replace(/^FP ID:\s*/i, "").replace(/\s+/g, "");
    if (cleaned && !/^computing\.{0,3}$/i.test(cleaned) && cleaned !== "undefined") {
      return cleaned;
    }
  }
  return "";
};

const extractFuzzyHash = () => {
  const node = document.querySelector("#fuzzy-fingerprint .unblurred");
  const cleaned = ((node && node.textContent) || "").replace(/\s+/g, "");
  if (cleaned && !/^0+$/.test(cleaned) && cleaned !== "undefined") {
    return cleaned;
  }
  return "";
};

const waitForCreep = (timeoutMs) =>
  new Promise((resolve, reject) => {
    const deadline = Date.now() + timeoutMs;
    const poll = () => {
      if (window.Fingerprint && window.Creep) {
        const creepHash = extractCreepHash();
        const fuzzyHash = extractFuzzyHash();
        const digest =
          creepHash || (!document.getElementById("creep-fingerprint") ? fuzzyHash : "");
        if (digest) {
          resolve({ fingerprint: window.Fingerprint, creep: window.Creep, digest });
          return;
        }
      }
      if (Date.now() >= deadline) {
        reject(new Error("creepjs_timeout"));
        return;
      }
      window.setTimeout(poll, 25);
    };
    poll();
  });

const loadClassicScript = (src) =>
  new Promise((resolve, reject) => {
    const el = document.createElement("script");
    el.src = src;
    el.addEventListener("load", () => resolve(), { once: true });
    el.addEventListener("error", () => reject(new Error(`failed_to_load_${src}`)), { once: true });
    document.head.appendChild(el);
  });

(() => {
  const script = document.currentScript;
  const reports = script.getAttribute("data-reports");
  const detector = script.getAttribute("data-detector");
  const asset = script.getAttribute("data-asset");
  const page = window.location.pathname;
  const params = new URLSearchParams(window.location.search);
  const role = params.get("role") === "control" ? "control" : "candidate";
  const session = params.get("session") || "default";
  const rawLoad = params.get("load");
  const load = rawLoad && /^\d+$/.test(rawLoad) ? Number(rawLoad) : undefined;

  const send = (check, observed) =>
    fetch(reports, {
      method: "POST",
      body: JSON.stringify({ page, check, observed }),
      keepalive: true,
    }).catch((error) => {
      document.documentElement.dataset.reportError = String(error);
    });

  const runFpscanner = async () => {
    const mod = await import(asset);
    const Scanner = mod.default || mod.FingerprintScanner;
    const scanner = new Scanner();
    const fp = await scanner.collectFingerprint({ encrypt: false });
    const triggered = [];
    if (fp && typeof fp === "object") {
      const details = fp.fastBotDetectionDetails || {};
      for (const [key, value] of Object.entries(details)) {
        if (value && value.detected === true) {
          triggered.push(key);
        }
      }
    }
    const fingerprintId =
      fp && typeof fp === "object" && typeof fp.fsid === "string" ? fp.fsid : undefined;
    return {
      detector,
      role,
      triggered: sortedUnique(triggered),
      bot: Boolean(fp && typeof fp === "object" && fp.fastBotDetection) || triggered.length > 0,
      ...(fingerprintId ? { fingerprint_id: fingerprintId } : {}),
    };
  };

  const runBotd = async () => {
    const mod = await import(asset);
    const loader = mod.load || (mod.default && mod.default.load);
    const agent = await loader({ monitoring: false });
    const result = agent.detect();
    const triggered = [];
    if (result && result.bot) {
      triggered.push(result.botKind ? String(result.botKind) : "bot");
    }
    return {
      detector,
      role,
      triggered: sortedUnique(triggered),
      bot: Boolean(result && result.bot),
    };
  };

  const runCreepjs = async () => {
    await loadClassicScript(asset);
    const { fingerprint, digest } = await waitForCreep(15000);
    const liesData = (fingerprint && fingerprint.lies && fingerprint.lies.data) || {};
    const lies = Object.entries(liesData)
      .filter(([, count]) => Boolean(count))
      .map(([key]) => key);
    const tampering = [];
    const headless = (fingerprint && fingerprint.headless) || {};
    if (headless.headlessRating && headless.headlessRating > 0) {
      tampering.push("headless_rating");
    }
    if (headless.stealthRating && headless.stealthRating > 0) {
      tampering.push("stealth_rating");
    }
    if (fingerprint && fingerprint.resistance && fingerprint.resistance.privacy) {
      tampering.push(`resistance:${fingerprint.resistance.privacy}`);
    }
    return {
      detector,
      role,
      session,
      ...(load !== undefined ? { load } : {}),
      visitor_id: String(digest),
      lies: sortedUnique(lies),
      tampering: sortedUnique(tampering),
    };
  };

  const runFingerprintjs = async () => {
    await loadClassicScript(asset);
    const agent = await window.FingerprintJS.load({ monitoring: false });
    const result = await agent.get();
    const confidence =
      result && result.confidence && typeof result.confidence.score === "number"
        ? result.confidence.score
        : undefined;
    return {
      detector,
      role,
      session,
      ...(load !== undefined ? { load } : {}),
      visitor_id: String((result && result.visitorId) || ""),
      lies: [],
      tampering: [],
      ...(confidence !== undefined ? { confidence } : {}),
    };
  };

  const runThumbmarkjs = async () => {
    const mod = await import(asset);
    const Thumbmark = mod.Thumbmark || (mod.default && mod.default.Thumbmark);
    const tm = new Thumbmark({ logging: false });
    const result = await tm.get();
    const visitorId = (result && (result.thumbmark || result.hash)) || "";
    return {
      detector,
      role,
      session,
      ...(load !== undefined ? { load } : {}),
      visitor_id: String(visitorId),
      lies: [],
      tampering: [],
    };
  };

  const run = async () => {
    try {
      let payload;
      if (detector === "fpscanner") {
        payload = await runFpscanner();
      } else if (detector === "botd") {
        payload = await runBotd();
      } else if (detector === "creepjs") {
        payload = await runCreepjs();
      } else if (detector === "fingerprintjs") {
        payload = await runFingerprintjs();
      } else if (detector === "thumbmarkjs") {
        payload = await runThumbmarkjs();
      } else {
        throw new Error(`unknown_detector_${detector}`);
      }
      await send("detector_report", JSON.stringify(payload));
      await send("ran", "content");
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      await send("detector_error", `${detector}:${message}`.slice(0, 240));
    }
  };
  void run();
})();
