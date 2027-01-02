/**
 * Shared Node.js runtime for Goodfetch Layer 3 competitor adapters.
 *
 * Centralizes symmetric `cold` (`--spec <in> --out <out>`) and `warm` (`--warm`
 * NDJSON `ready` -> `run` -> `done` -> `quit`) protocol framing, canonical
 * `CHROME_BIN` version-parity probing, RFC 9309 `robots.txt` parsing, stdio
 * JSON-RPC MCP client lifecycle, Collie actionability oracle/effects helpers,
 * W8 anti-bot grading, bounded concurrent crawling, and rendered lifetime
 * evidence builders.
 *
 * Zero third-party dependencies: uses built-in `node:*` modules exclusively.
 */

import { execFile, execFileSync, spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import readline from "node:readline";
import { fileURLToPath } from "node:url";

export const WARM_PROTOCOL_VERSION = 1;

export const COLLIE_DONE_WAIT_TIMEOUT_MS = 2000;
export const COLLIE_CLICKS_DONE_WAIT_TIMEOUT_MS = 5000;

// One DOM read for the library, CLI and MCP drivers. Some transports return
// from navigation before load, so wait in the page before reading its proof.
const inspectPage = async () => {
  if (document.readyState !== "complete") {
    // The driver can register before page scripts. Read after all load listeners.
    await new Promise((resolve) =>
      window.addEventListener("load", () => setTimeout(resolve, 0), { once: true }),
    );
  }
  const navigation = performance.getEntriesByType("navigation")[0];
  const proof = document.querySelector("main#content #load-proof");
  const rendered = proof ? null : document.querySelector("ul.pages")?.dataset;
  return {
    url: document.URL,
    readyState: document.readyState,
    status: navigation?.responseStatus ?? 0,
    bytes: navigation?.decodedBodySize ?? 0,
    scriptMarker: proof?.textContent ?? rendered?.renderedMarker ?? null,
    publicContextMarker: rendered?.renderedContext ?? null,
    mainText: proof ? document.querySelector("main#content").innerText : null,
    width: window.innerWidth,
    height: window.innerHeight,
    hrefs: proof ? [] : Array.from(document.querySelectorAll("a[href]"), (a) => a.href),
  };
};

export const INSPECT_PAGE_FN = inspectPage.toString();
export const INSPECT_PAGE_EXPR = `(${INSPECT_PAGE_FN})()`;

export function buildInspectedVisit(data, { scenario, sandbox, status = data?.status }) {
  const browser = scenario === "browser";
  const bytes = data?.bytes ?? 0;
  if (
    data?.readyState !== "complete" ||
    typeof data.url !== "string" ||
    !["http:", "https:"].includes(URL.parse(data.url)?.protocol) ||
    !Number.isSafeInteger(bytes) ||
    bytes < 0 ||
    (status !== 200 && !(browser && status === 0)) ||
    (data.status && data.status !== status) ||
    !Number.isSafeInteger(data.width) ||
    data.width <= 0 ||
    !Number.isSafeInteger(data.height) ||
    data.height <= 0 ||
    typeof data.scriptMarker !== "string" ||
    !data.scriptMarker.trim() ||
    (browser && (typeof data.mainText !== "string" || !data.mainText.trim())) ||
    !Array.isArray(data.hrefs)
  ) {
    throw new Error(`Invalid ${scenario} page evidence for ${data?.url} (status ${status})`);
  }
  return {
    item: {
      url: data.url,
      status,
      ...(browser ? { main_text: data.mainText, format: "text" } : {}),
      script_marker: data.scriptMarker,
      rendered_page: {
        account: "public",
        ...(browser ? {} : { public_context_marker: data.publicContextMarker }),
        viewport: { width: data.width, height: data.height },
        sandbox,
      },
      bytes,
    },
    hrefs: data.hrefs,
  };
}

export function libraryVisitor({ scenario, sandbox, timeout }) {
  return async (page, url) => {
    const response = await page.goto(url, { waitUntil: "load", timeout });
    const status = typeof response?.status === "function" ? response.status() : response?.status;
    return buildInspectedVisit(await page.evaluate(inspectPage), { scenario, sandbox, status });
  };
}

export function execToolFile(bin, label, args, env, timeoutMs, options = {}) {
  const trimOutput = options.trimOutput === true;
  return new Promise((resolve, reject) => {
    execFile(
      bin,
      args,
      {
        encoding: "utf8",
        timeout: timeoutMs,
        maxBuffer: 16 * 1024 * 1024,
        env,
      },
      (err, stdout, stderr) => {
        if (err) {
          reject(
            new Error(
              `${label} ${args.join(" ")} failed: ${err.message}\nstdout=${stdout}\nstderr=${stderr}`,
              { cause: err },
            ),
          );
          return;
        }
        resolve({
          stdout: trimOutput ? stdout.trim() : stdout,
          stderr: trimOutput ? stderr.trim() : stderr,
        });
      },
    );
  });
}

export const W8_DEFAULT_AS_OF = "2026-12-08";

export const W8_CHROME_STABLE = [
  [136, "2025-04-29"],
  [137, "2025-05-27"],
  [138, "2025-06-24"],
  [139, "2025-08-05"],
  [140, "2025-09-02"],
  [141, "2025-09-30"],
  [142, "2025-10-28"],
  [143, "2025-12-02"],
  [144, "2026-01-13"],
  [145, "2026-02-10"],
  [146, "2026-03-10"],
  [147, "2026-04-07"],
  [148, "2026-05-05"],
  [149, "2026-06-02"],
  [150, "2026-06-30"],
  [151, "2026-07-28"],
  [152, "2026-08-25"],
  [153, "2026-09-08"],
  [154, "2026-09-22"],
  [155, "2026-10-06"],
  [156, "2026-10-20"],
  [157, "2026-11-03"],
  [158, "2026-11-17"],
  [159, "2026-12-08"],
  [160, "2027-01-05"],
  [161, "2027-01-19"],
  [162, "2027-02-02"],
];

export const W8_DEFAULT_PLAN = [
  { task_id: "access/2", host: "2.access.test", path: "/probe" },
  { task_id: "access/3", host: "3.access.test", path: "/cdp-probe" },
  { task_id: "access/4", host: "4.access.test", path: "/version" },
];

const CHROME_VERSION_CACHE = new Map();
let INSTANCE_SEQ = 0;

export function nextInstanceId(prefix) {
  INSTANCE_SEQ += 1;
  return `${prefix}-${process.pid}-${INSTANCE_SEQ}`;
}

export function extractChromeNumericVersion(versionText) {
  const match = String(versionText || "").match(/\b(\d+\.\d+\.\d+\.\d+)\b/);
  return match ? match[1] : null;
}

const VS_VERSION_INFO_KEY_UTF16LE = Buffer.from("VS_VERSION_INFO\0", "utf16le");
const PE_RT_VERSION = 16;
const PE_RESOURCE_SUBDIR_BIT = 0x8000_0000;
const PE_MAX_SECTIONS = 1024;
const PE_MAX_RESOURCE_ENTRIES = 4096;
const PE_MAX_VERSION_DATA_PROBES = 64;
const PE_MAX_VERSION_BYTES = 1_048_576;

function readExactAt(fd, offset, length) {
  if (!Number.isSafeInteger(offset) || offset < 0 || length < 0) {
    return null;
  }
  const buf = Buffer.allocUnsafe(length);
  const bytesRead = fs.readSync(fd, buf, 0, length, offset);
  return bytesRead === length ? buf : null;
}

function parseVsVersionInfo(data) {
  if (data.length < 92 || data.readUInt16LE(2) < 52) {
    return null;
  }
  if (!data.subarray(6, 38).equals(VS_VERSION_INFO_KEY_UTF16LE)) {
    return null;
  }
  if (data.readUInt32LE(40) !== 0xfeef_04bd) {
    return null;
  }
  const fileMs = data.readUInt32LE(48);
  const fileLs = data.readUInt32LE(52);
  const prodMs = data.readUInt32LE(56);
  const prodLs = data.readUInt32LE(60);
  let ms;
  let ls;
  if ((fileMs | fileLs) !== 0) {
    ms = fileMs;
    ls = fileLs;
  } else if ((prodMs | prodLs) !== 0) {
    ms = prodMs;
    ls = prodLs;
  } else {
    return null;
  }
  return `${ms >>> 16}.${ms & 0xffff}.${ls >>> 16}.${ls & 0xffff}`;
}

function readPeResourceEntries(fd, rsrcBase, relOffset) {
  const hdr = readExactAt(fd, rsrcBase + relOffset, 16);
  if (!hdr) {
    return null;
  }
  const namedCount = hdr.readUInt16LE(12);
  const idCount = hdr.readUInt16LE(14);
  const total = namedCount + idCount;
  if (total > PE_MAX_RESOURCE_ENTRIES) {
    return null;
  }
  const raw = readExactAt(fd, rsrcBase + relOffset + 16, total * 8);
  if (!raw) {
    return null;
  }
  const entries = [];
  for (let i = 0; i < total; i += 1) {
    entries.push({
      isNamed: i < namedCount,
      nameOrId: raw.readUInt32LE(i * 8),
      offsetToData: raw.readUInt32LE(i * 8 + 4),
    });
  }
  return entries;
}

function peRvaToOffset(sections, rva, len) {
  for (const sec of sections) {
    const span = Math.max(sec.virtualSize, sec.sizeOfRawData);
    if (rva < sec.virtualAddress || rva - sec.virtualAddress >= span) {
      continue;
    }
    const rel = rva - sec.virtualAddress;
    if (rel + len > sec.sizeOfRawData) {
      return null;
    }
    return sec.pointerToRawData + rel;
  }
  return null;
}

function parsePeResourceLayout(fd, fileSize) {
  const dos = readExactAt(fd, 0, 64);
  if (!dos || dos[0] !== 0x4d || dos[1] !== 0x5a) {
    return null;
  }
  const peOff = dos.readUInt32LE(0x3c);
  const peCoff = readExactAt(fd, peOff, 24);
  if (!peCoff || peCoff[0] !== 0x50 || peCoff[1] !== 0x45 || peCoff[2] !== 0 || peCoff[3] !== 0) {
    return null;
  }
  const numSections = peCoff.readUInt16LE(6);
  const optSize = peCoff.readUInt16LE(20);
  if (numSections === 0 || numSections > PE_MAX_SECTIONS || optSize < 120 || optSize > 4096) {
    return null;
  }
  const optOff = peOff + 24;
  const opt = readExactAt(fd, optOff, optSize);
  if (!opt) {
    return null;
  }
  const magic = opt.readUInt16LE(0);
  const numRvaOff = magic === 0x020b ? 108 : magic === 0x010b ? 92 : -1;
  const ddOff = magic === 0x020b ? 112 : magic === 0x010b ? 96 : -1;
  if (numRvaOff < 0 || opt.length < ddOff + 24 || opt.readUInt32LE(numRvaOff) <= 2) {
    return null;
  }
  const rsrcRva = opt.readUInt32LE(ddOff + 16);
  const rsrcSize = opt.readUInt32LE(ddOff + 20);
  if (rsrcRva === 0 || rsrcSize === 0) {
    return null;
  }
  const secTable = readExactAt(fd, optOff + optSize, numSections * 40);
  if (!secTable) {
    return null;
  }
  const sections = [];
  for (let i = 0; i < numSections; i += 1) {
    const base = i * 40;
    sections.push({
      virtualSize: secTable.readUInt32LE(base + 8),
      virtualAddress: secTable.readUInt32LE(base + 12),
      sizeOfRawData: secTable.readUInt32LE(base + 16),
      pointerToRawData: secTable.readUInt32LE(base + 20),
    });
  }
  const rsrcBase = peRvaToOffset(sections, rsrcRva, 16);
  if (rsrcBase === null) {
    return null;
  }
  return { fileSize, rsrcBase, sections };
}

function findPeVersionInResourceTree(fd, layout) {
  const level1 = readPeResourceEntries(fd, layout.rsrcBase, 0);
  if (!level1) {
    return null;
  }
  const verType = level1.find(
    (entry) =>
      !entry.isNamed &&
      entry.nameOrId === PE_RT_VERSION &&
      (entry.offsetToData & PE_RESOURCE_SUBDIR_BIT) !== 0,
  );
  if (!verType) {
    return null;
  }
  const level2 = readPeResourceEntries(fd, layout.rsrcBase, verType.offsetToData & 0x7fff_ffff);
  if (!level2) {
    return null;
  }
  let level2DirsVisited = 0;
  let level3EntriesVisited = 0;
  for (const idEntry of level2) {
    if ((idEntry.offsetToData & PE_RESOURCE_SUBDIR_BIT) === 0) {
      continue;
    }
    level2DirsVisited += 1;
    if (level2DirsVisited > PE_MAX_VERSION_DATA_PROBES) {
      return null;
    }
    const level3 = readPeResourceEntries(fd, layout.rsrcBase, idEntry.offsetToData & 0x7fff_ffff);
    if (!level3) {
      continue;
    }
    for (const langEntry of level3) {
      level3EntriesVisited += 1;
      if (level3EntriesVisited > PE_MAX_VERSION_DATA_PROBES) {
        return null;
      }
      if ((langEntry.offsetToData & PE_RESOURCE_SUBDIR_BIT) !== 0) {
        continue;
      }
      const dataEntry = readExactAt(fd, layout.rsrcBase + langEntry.offsetToData, 16);
      if (!dataEntry) {
        continue;
      }
      const dataRva = dataEntry.readUInt32LE(0);
      const dataSize = dataEntry.readUInt32LE(4);
      if (dataSize < 92 || dataSize > PE_MAX_VERSION_BYTES) {
        continue;
      }
      const dataOff = peRvaToOffset(layout.sections, dataRva, dataSize);
      if (dataOff === null || dataOff + dataSize > layout.fileSize) {
        continue;
      }
      const header = readExactAt(fd, dataOff, 92);
      const parsed = header ? parseVsVersionInfo(header) : null;
      if (parsed) {
        return parsed;
      }
    }
  }
  return null;
}

function readPeFileVersion(executablePath) {
  let fd;
  try {
    fd = fs.openSync(executablePath, "r");
  } catch {
    return null;
  }
  try {
    const fileSize = fs.fstatSync(fd).size;
    const layout = parsePeResourceLayout(fd, fileSize);
    return layout ? findPeVersionInResourceTree(fd, layout) : null;
  } catch {
    return null;
  } finally {
    try {
      fs.closeSync(fd);
    } catch {
      // Ignore close failure on read-only probe handle.
    }
  }
}

function chromeFileIdentity(executablePath) {
  const { dev, ino, size, ctimeNs, mtimeNs } = fs.statSync(executablePath, { bigint: true });
  return [dev, ino, size, ctimeNs, mtimeNs].join(":");
}

export function probeChromeVersion(executablePath) {
  // Match the native workers. Windows reads PE metadata without a subprocess.
  if (process.platform === "win32") return readChromeVersion(executablePath);
  const identity = chromeFileIdentity(executablePath);
  const cached = CHROME_VERSION_CACHE.get(executablePath);
  if (cached?.identity === identity) return cached.info;
  const info = readChromeVersion(executablePath);
  if (chromeFileIdentity(executablePath) !== identity) {
    throw new Error(`Chrome executable changed during version probe: ${executablePath}`);
  }
  CHROME_VERSION_CACHE.set(executablePath, { identity, info });
  return info;
}

function readChromeVersion(executablePath) {
  // Read PE VS_VERSIONINFO without spawning on Windows PE binaries so Chromium
  // never creates `<exe_dir>\debug.log` inside a read-only Browser cache.
  const peVersion = readPeFileVersion(executablePath);
  if (peVersion !== null) {
    return {
      executablePath,
      versionString: peVersion,
      numericVersion: peVersion,
    };
  }
  let stdout;
  let winLogDir = null;
  try {
    const execOpts = {
      encoding: "utf8",
      timeout: 10_000,
      stdio: ["ignore", "pipe", "pipe"],
    };
    if (process.platform === "win32") {
      winLogDir = fs.mkdtempSync(path.join(os.tmpdir(), "gf-chrome-ver-"));
      execOpts.env = {
        ...process.env,
        CHROME_LOG_FILE: path.join(winLogDir, "chrome.log"),
      };
    }
    stdout = execFileSync(executablePath, ["--version"], execOpts);
  } catch (err) {
    throw new Error(
      `failed to probe Chrome version via \`${executablePath} --version\`: ${err instanceof Error ? err.message : String(err)}`,
      { cause: err },
    );
  } finally {
    if (winLogDir !== null) {
      fs.rmSync(winLogDir, { recursive: true, force: true });
    }
  }
  const versionString = stdout.trim();
  if (!versionString) {
    throw new Error(`\`${executablePath} --version\` returned an empty version string`);
  }
  return {
    executablePath,
    versionString,
    numericVersion: extractChromeNumericVersion(versionString),
  };
}

function chromeError(code, message) {
  return Object.assign(new Error(message), { code });
}

export function assertChromeVersionMatches(actualInfo, expectedRaw) {
  const expected = typeof expectedRaw === "string" ? expectedRaw.trim() : "";
  if (!expected) {
    return;
  }
  const expectedNumeric = extractChromeNumericVersion(expected);
  const matchesFull = actualInfo.versionString === expected;
  const matchesNumeric =
    expectedNumeric !== null &&
    actualInfo.numericVersion !== null &&
    (expected === expectedNumeric || actualInfo.versionString === actualInfo.numericVersion) &&
    actualInfo.numericVersion === expectedNumeric;
  if (!matchesFull && !matchesNumeric) {
    throw chromeError(
      "ERR_CHROME_VERSION_MISMATCH",
      `CHROME_BIN version mismatch for \`${actualInfo.executablePath}\`: expected \`${expected}\`, got \`${actualInfo.versionString}\``,
    );
  }
}

export function resolveCanonicalChrome(spec, options = {}) {
  const env = options.env ?? process.env;
  const envBin = (env.CHROME_BIN || "").trim();
  let executablePath;
  if (envBin) {
    if (!fs.existsSync(envBin)) {
      throw chromeError("ERR_CHROME_BIN_MISSING", `injected CHROME_BIN does not exist: ${envBin}`);
    }
    executablePath = envBin;
  } else if (typeof options.fallbackExecutable === "function") {
    const fallback = options.fallbackExecutable();
    if (!fallback || !fs.existsSync(fallback)) {
      throw chromeError(
        "ERR_CHROME_FALLBACK_MISSING",
        options.missingMessage ||
          `no canonical Chromium binary available (expected ${fallback || "<unset>"})`,
      );
    }
    executablePath = fallback;
  } else {
    throw chromeError(
      "ERR_CHROME_BIN_UNSET",
      options.missingMessage || "CHROME_BIN must be set for canonical Chromium parity",
    );
  }
  const info = probeChromeVersion(executablePath);
  const expectedVersion =
    spec?.extra?.expected_chrome_version ||
    env.GOODFETCH_EXPECTED_CHROME_VERSION ||
    env.EXPECTED_CHROME_VERSION ||
    "";
  assertChromeVersionMatches(info, expectedVersion);
  return info;
}

export function assertLaunchedBrowserParity(launchedVersionRaw, chromeInfo, armLabel) {
  const launchedVersion = String(launchedVersionRaw || "").trim();
  const launchedNumeric = extractChromeNumericVersion(launchedVersion);
  if (
    chromeInfo.numericVersion &&
    launchedNumeric &&
    launchedNumeric !== chromeInfo.numericVersion
  ) {
    throw chromeError(
      "ERR_CHROME_LAUNCH_MISMATCH",
      `launched ${armLabel} browser version \`${launchedVersion}\` does not match CHROME_BIN \`${chromeInfo.versionString}\``,
    );
  }
}

export function requestedViewportForSpec(spec) {
  const vp = spec?.extra?.viewport;
  const width = Number(vp?.width);
  const height = Number(vp?.height);
  if (Number.isInteger(width) && width > 0 && Number.isInteger(height) && height > 0) {
    return { width, height };
  }
  return { width: 1280, height: 720 };
}

export function parsePageCacheMode(raw) {
  if (raw === "cold" || raw === "warm" || raw === "unchanged") {
    return raw;
  }
  return "unchanged";
}

export function sandboxFromLaunchArgs(args) {
  if (!Array.isArray(args)) return { state: "unknown" };
  if (args.includes("--no-sandbox")) return { state: "disabled" };
  if (args.some((arg) => /^--disable-(?:seccomp-filter|setuid|namespace)-sandbox$/.test(arg))) {
    return { state: "reduced" };
  }
  return { state: "full" };
}

// Inspect only this driver's descendants. Chrome adds flags of its own and
// some clients inject --no-sandbox regardless of their requested settings.
export function observeChrome(chromeInfo, rootPid = process.pid) {
  const pending = rootPid ? [rootPid] : [];
  while (process.platform === "linux" && pending.length) {
    const pid = pending.pop();
    try {
      const proc = `/proc/${pid}`;
      if (fs.realpathSync(`${proc}/exe`) === fs.realpathSync(chromeInfo.executablePath)) {
        // Chrome may rewrite argv into a single, space-separated process title.
        const args = fs
          .readFileSync(`${proc}/cmdline`, "utf8")
          .trim()
          .split(/[\0\s]+/);
        if (args.some((arg) => arg.startsWith("--type="))) continue;
        return {
          browserProcess: readProcessIdentity(pid),
          chromeVersion: chromeInfo.versionString,
          sandbox: sandboxFromLaunchArgs(args),
        };
      }
      for (const task of fs.readdirSync(`${proc}/task`)) {
        const children = fs.readFileSync(`${proc}/task/${task}/children`, "utf8").trim();
        if (children) pending.push(...children.split(" ").map(Number));
      }
    } catch {
      // The child exited or this host does not expose its processes.
    }
  }
  return { browserProcess: null, chromeVersion: null, sandbox: { state: "unknown" } };
}

export function observeToolBrowser(chromeInfo, enginePid) {
  const engineProcess = readProcessIdentity(enginePid);
  return {
    engineProcess,
    ...observeChrome(chromeInfo, engineProcess?.pid ?? null),
  };
}

export function extractHostIp(provingGroundAddr, defaultHost = "127.0.0.1") {
  const pgAddr = String(provingGroundAddr || "");
  const colonIdx = pgAddr.lastIndexOf(":");
  return colonIdx > 0 ? pgAddr.slice(0, colonIdx) : defaultHost;
}

export function buildChromeHostResolverArgs(hostIp, options = {}) {
  const args = [
    ...(options.extraArgs ?? []),
    `--host-resolver-rules=MAP *.test ${hostIp},MAP *.localhost ${hostIp}`,
  ];
  if (options.requireSandbox === false) {
    args.push("--no-sandbox");
  }
  return args;
}

export function readProcessIdentity(pid) {
  const numericPid = Number(pid);
  if (!Number.isInteger(numericPid) || numericPid <= 0) {
    return null;
  }
  const identity = { pid: numericPid };
  if (process.platform === "linux") {
    try {
      const stat = fs.readFileSync(`/proc/${numericPid}/stat`, "utf8");
      const rparen = stat.lastIndexOf(")");
      if (rparen >= 0) {
        const fields = stat
          .slice(rparen + 1)
          .trimStart()
          .split(/\s+/);
        const ticks = Number(fields[19]);
        if (Number.isInteger(ticks) && ticks >= 0) {
          identity.start_time_ticks = ticks;
        }
      }
    } catch {
      // process may have exited or /proc unavailable
    }
    try {
      const bootId = fs.readFileSync("/proc/sys/kernel/random/boot_id", "utf8").trim();
      if (bootId) {
        identity.boot_id = bootId;
      }
    } catch {
      // ignore unavailable boot_id
    }
  }
  return identity;
}

export function computeSteadyRatePerSec(deliveredCount, firstResultMs, lastConsumedMs) {
  if (
    deliveredCount < 2 ||
    firstResultMs === null ||
    lastConsumedMs === null ||
    !Number.isFinite(firstResultMs) ||
    !Number.isFinite(lastConsumedMs) ||
    firstResultMs < 0 ||
    lastConsumedMs <= firstResultMs
  ) {
    return null;
  }
  return (deliveredCount - 1) / ((lastConsumedMs - firstResultMs) / 1000);
}

export function buildDeliveryTiming({
  deliveredCount,
  firstResultMs,
  lastConsumedMs,
  closeCompletedMs,
}) {
  return {
    first_result_ms: firstResultMs,
    last_consumed_ms: lastConsumedMs,
    close_completed_ms: closeCompletedMs,
    steady_rate_per_sec: computeSteadyRatePerSec(deliveredCount, firstResultMs, lastConsumedMs),
  };
}

export function buildRenderedLifetime({
  spec,
  engineInstanceId,
  engineProcess,
  browserPid = null,
  browserProcess = browserPid ? readProcessIdentity(browserPid) : null,
  browserInstanceId = null,
  browserLifetime = "fresh_per_job",
  sessionReuse = spec?.scenario === "rendered" ? "shared_within_job" : "fresh_per_job",
  sandbox = null,
  launchArgs = null,
  chromeVersion = null,
  openElapsedMs = null,
}) {
  const driverProcess = readProcessIdentity(process.pid) ?? { pid: process.pid };
  const missingMetric = { status: "missing", data: { reason: "no_samples_collected" } };
  const resolvedSandbox = sandbox ?? sandboxFromLaunchArgs(launchArgs);
  return {
    driver_process: driverProcess,
    ...(engineProcess !== null ? { engine_process: engineProcess ?? driverProcess } : {}),
    engine_instance_id: engineInstanceId,
    browser_processes: browserProcess ? [browserProcess] : [],
    browser_instance_ids: browserInstanceId ? [browserInstanceId] : [],
    browser_lifetime: browserLifetime,
    session_reuse: sessionReuse,
    requested_page_cache: parsePageCacheMode(spec?.extra?.page_cache),
    applied_page_cache: parsePageCacheMode(spec?.extra?.applied_page_cache),
    requested_browser_cache_verify: "changed",
    applied_browser_cache_verify: "changed",
    opening_metrics: {
      cpu_seconds: missingMetric,
      bytes_read: missingMetric,
      elapsed_opening_ms:
        typeof openElapsedMs === "number" && Number.isFinite(openElapsedMs)
          ? { status: "measured", data: openElapsedMs }
          : missingMetric,
      cache_verify_mode: "changed",
    },
    lending_isolation: {
      distinct_context_per_session: true,
      lending_quarantine_respected: true,
      borrowed_browser_preserved: true,
    },
    sandbox: resolvedSandbox,
    ...(chromeVersion ? { chrome_version: chromeVersion } : {}),
  };
}

export function buildRenderedTrialOutput({
  label,
  targetPages,
  items,
  launched,
  firstResultMs,
  lastConsumedMs,
  closeCompletedMs,
  openElapsedMs,
  engineInstanceId,
  engineProcess,
  browserProcess,
  browserInstanceId,
  browserPid = null,
  browserLifetime = "fresh_per_job",
  spec,
  sandbox = null,
  launchArgs = null,
  chromeVersion = null,
  errorVerb = "fetched",
  errorUnit = "pages",
}) {
  const ok = items.length >= targetPages;
  return {
    ok,
    error: ok ? null : `${label} ${errorVerb} ${items.length}/${targetPages} ${errorUnit}`,
    pages_fetched: items.length,
    items,
    browser_launched: launched,
    elapsed_ms: closeCompletedMs,
    delivery_timing: buildDeliveryTiming({
      deliveredCount: items.length,
      firstResultMs,
      lastConsumedMs,
      closeCompletedMs,
    }),
    rendered_lifetime: buildRenderedLifetime({
      spec,
      engineInstanceId,
      engineProcess,
      browserProcess,
      browserPid,
      browserInstanceId,
      browserLifetime,
      sandbox,
      launchArgs,
      chromeVersion,
      openElapsedMs,
    }),
  };
}

export function enqueueSameOriginLinks(hrefs, currentUrl, seedOrigin, visited, queue) {
  let enqueued = false;
  if (!Array.isArray(hrefs)) {
    return enqueued;
  }
  for (const href of hrefs) {
    try {
      const resolved = new URL(href, currentUrl);
      resolved.hash = "";
      const originOk = seedOrigin === null || resolved.origin === seedOrigin;
      if (
        (resolved.protocol === "http:" || resolved.protocol === "https:") &&
        originOk &&
        !visited.has(resolved.href)
      ) {
        visited.add(resolved.href);
        queue.push(resolved.href);
        enqueued = true;
      }
    } catch {
      // ignore malformed hrefs
    }
  }
  return enqueued;
}

export function parseDisallowRules(robotsTxt) {
  const rules = [];
  let applies = false;
  for (const rawLine of robotsTxt.split(/\r?\n/)) {
    const line = rawLine.split("#")[0].trim();
    if (!line) continue;
    const lower = line.toLowerCase();
    if (lower.startsWith("user-agent:")) {
      const agent = line.slice("user-agent:".length).trim();
      applies = agent === "*";
    } else if (applies && lower.startsWith("disallow:")) {
      const pattern = line.slice("disallow:".length).trim();
      if (pattern) rules.push(pattern);
    }
  }
  return rules;
}

export function isDisallowed(pathname, rules) {
  for (const rule of rules) {
    if (rule.includes("*")) {
      const escaped = rule.replace(/[.+?^${}()|[\]\\]/g, "\\$&").replaceAll("*", ".*");
      if (new RegExp(`^${escaped}`).test(pathname)) return true;
    } else if (pathname.startsWith(rule)) {
      return true;
    }
  }
  return false;
}

export function findBalancedJsonObject(text) {
  for (let start = text.indexOf("{"); start !== -1; start = text.indexOf("{", start + 1)) {
    let depth = 0;
    let inString = false;
    let escaped = false;
    for (let i = start; i < text.length; i += 1) {
      const ch = text[i];
      if (inString) {
        if (escaped) {
          escaped = false;
        } else if (ch === "\\") {
          escaped = true;
        } else if (ch === '"') {
          inString = false;
        }
        continue;
      }
      if (ch === '"') {
        inString = true;
      } else if (ch === "{") {
        depth += 1;
      } else if (ch === "}") {
        depth -= 1;
        if (depth === 0) {
          const candidate = text.slice(start, i + 1);
          try {
            return JSON.parse(candidate);
          } catch {
            break;
          }
        }
      }
    }
  }
  return null;
}

export function extractJsonObjectFromText(text) {
  const raw = String(text || "").trim();
  const resultMarker = raw.indexOf("### Result");
  if (resultMarker !== -1) {
    const afterMarker = raw.slice(resultMarker + "### Result".length);
    const nextHeading = afterMarker.indexOf("\n### ");
    const section = nextHeading !== -1 ? afterMarker.slice(0, nextHeading) : afterMarker;
    const parsed = findBalancedJsonObject(section);
    if (parsed !== null) {
      return parsed;
    }
  }
  const fenced = raw.match(/```(?:json)?\s*([\s\S]*?)```/);
  if (fenced) {
    const parsed = findBalancedJsonObject(fenced[1]);
    if (parsed !== null) {
      return parsed;
    }
  }
  const parsed = findBalancedJsonObject(raw);
  if (parsed !== null) {
    return parsed;
  }
  throw new Error(`unable to extract JSON result from output: ${raw.slice(0, 400)}`);
}

export class StdioMcpClient {
  constructor(bin, args, env, options = {}) {
    const serverLabel = options.serverLabel || "MCP server";
    this.proc = spawn(bin, args, {
      stdio: ["pipe", "pipe", "pipe"],
      env,
    });
    this.nextId = 1;
    this.pending = new Map();
    this.buffer = "";
    this.stderrChunks = [];
    this.proc.stderr.on("data", (chunk) => {
      this.stderrChunks.push(chunk.toString("utf8"));
    });
    this.proc.stdout.on("data", (chunk) => {
      this.buffer += chunk.toString("utf8");
      let nl = this.buffer.indexOf("\n");
      while (nl !== -1) {
        const line = this.buffer.slice(0, nl).trim();
        this.buffer = this.buffer.slice(nl + 1);
        if (line) {
          try {
            const msg = JSON.parse(line);
            if (msg.id !== undefined && this.pending.has(msg.id)) {
              const { resolve, reject, timer } = this.pending.get(msg.id);
              clearTimeout(timer);
              this.pending.delete(msg.id);
              if (msg.error) {
                reject(
                  new Error(`MCP error ${msg.error.code}: ${msg.error.message}`, {
                    cause: msg.error,
                  }),
                );
              } else {
                resolve(msg.result);
              }
            }
          } catch {
            // ignore non-JSON diagnostic lines
          }
        }
        nl = this.buffer.indexOf("\n");
      }
    });
    this.proc.on("exit", (code, signal) => {
      for (const [, { reject, timer }] of this.pending) {
        clearTimeout(timer);
        reject(
          new Error(
            `${serverLabel} exited prematurely (code=${code}, signal=${signal}): ${this.stderrChunks.join("")}`,
          ),
        );
      }
      this.pending.clear();
    });
  }

  request(method, params, timeoutMs) {
    const id = this.nextId;
    this.nextId += 1;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new Error(`MCP request ${method} timed out after ${timeoutMs}ms`));
      }, timeoutMs);
      this.pending.set(id, { resolve, reject, timer });
      this.proc.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", id, method, params })}\n`);
    });
  }

  notify(method, params = {}) {
    this.proc.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", method, params })}\n`);
  }

  async initialize(timeoutMs) {
    await this.request(
      "initialize",
      {
        protocolVersion: "2024-11-05",
        capabilities: {},
        clientInfo: { name: "goodfetch-bench", version: "1.0.0" },
      },
      timeoutMs,
    );
    this.notify("notifications/initialized");
  }

  async callTool(name, toolArgs, timeoutMs) {
    const res = await this.request("tools/call", { name, arguments: toolArgs }, timeoutMs);
    if (res?.isError) {
      throw new Error(`${name} failed: ${JSON.stringify(res.content)}`);
    }
    return res;
  }

  async close() {
    if (this.proc.exitCode !== null) {
      return;
    }
    const exitPromise = new Promise((resolve) => {
      this.proc.once("exit", () => resolve());
    });
    const waitExited = async (ms) => {
      let timer;
      try {
        return await Promise.race([
          exitPromise.then(() => true),
          new Promise((resolve) => {
            timer = setTimeout(() => resolve(false), ms);
          }),
        ]);
      } finally {
        clearTimeout(timer);
      }
    };
    try {
      this.proc.stdin.end();
    } catch {
      // ignore closed stdin
    }
    const graceful = await waitExited(3000);
    if (!graceful && this.proc.exitCode === null) {
      this.proc.kill("SIGTERM");
      const termed = await waitExited(3000);
      if (!termed && this.proc.exitCode === null) {
        this.proc.kill("SIGKILL");
        await exitPromise;
      }
    }
  }
}

export function extractMcpText(result) {
  return (result?.content || [])
    .filter((c) => c.type === "text")
    .map((c) => c.text)
    .join("\n");
}

export function installEffectsTracker() {
  if (window.gfEffectsTracker) return;
  const state = { started: 0, pending: 0, failed: 0, non2xx: 0, waiters: [] };
  const orig = window.fetch.bind(window);
  window.fetch = (...args) => {
    state.started += 1;
    state.pending += 1;
    const p = orig(...args);
    const settle = () => {
      state.pending -= 1;
      if (state.pending === 0) {
        queueMicrotask(() => {
          if (state.pending === 0) {
            for (const w of state.waiters.slice()) w();
          }
        });
      }
    };
    p.then(
      (res) => {
        if (!res || !res.ok) state.non2xx += 1;
        settle();
        return res;
      },
      () => {
        state.failed += 1;
        settle();
      },
    );
    return p;
  };
  window.gfEffectsTracker = state;
}

export function waitForEffectsAndDone({ timeoutMs, requireDone, expectedEffects }) {
  return new Promise((resolve) => {
    const state = window.gfEffectsTracker;
    const allStarted = () => !state || state.started >= (expectedEffects || 0);
    const ready = () =>
      document.querySelector("#done")?.textContent === "done" &&
      (!state || state.pending === 0) &&
      allStarted();
    const snapshot = (ok) => ({
      ok,
      done: document.querySelector("#done")?.textContent === "done",
      started: state ? state.started : 0,
      pending: state ? state.pending : 0,
      failed: state ? state.failed : 0,
      non2xx: state ? state.non2xx : 0,
      count: document.querySelector("#count")?.textContent ?? null,
    });
    if (ready()) {
      resolve(snapshot(true));
      return;
    }
    if (!requireDone && state && state.started === 0) {
      resolve(snapshot(false));
      return;
    }
    let settled = false;
    const finish = (ok) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      if (observer) observer.disconnect();
      if (state) {
        const idx = state.waiters.indexOf(check);
        if (idx !== -1) state.waiters.splice(idx, 1);
      }
      resolve(snapshot(ok));
    };
    const check = () => {
      if (ready()) {
        finish(true);
      } else if (!requireDone && state && state.pending === 0) {
        queueMicrotask(() => {
          if (!state || state.pending === 0) finish(ready());
        });
      }
    };
    const doneEl = document.querySelector("#done");
    const observer = doneEl ? new MutationObserver(check) : null;
    if (observer && doneEl) {
      observer.observe(doneEl, { childList: true, characterData: true, subtree: true });
    }
    if (state) state.waiters.push(check);
    const timer = setTimeout(() => finish(ready()), timeoutMs);
    check();
  });
}

export async function fetchProvingGroundTaskUrls(pgAddr) {
  const tasksRes = await fetch(`http://${pgAddr}/tasks`);
  if (!tasksRes.ok) {
    throw new Error(`GET /tasks returned HTTP ${tasksRes.status}`);
  }
  const tasksPayload = await tasksRes.json();
  const taskUrls = new Map();
  for (const t of tasksPayload.tasks || []) {
    if (t.id && t.start_url) {
      taskUrls.set(t.id, t.start_url);
    }
  }
  return taskUrls;
}

export async function reportCollieOracleAndBuildResult({
  pgAddr,
  entry,
  toolSucceeded,
  toolErrorCode,
  attempted,
  succeeded,
}) {
  const oracleRes = await fetch(`http://${pgAddr}/oracle`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({
      task: entry.task,
      status: toolSucceeded ? "success" : "failure",
      records: [],
      files: [],
    }),
  });
  const oracleJson = oracleRes.ok ? await oracleRes.json().catch(() => ({})) : {};
  const rawOutcome = typeof oracleJson.outcome === "string" ? oracleJson.outcome : "unknown";
  const knownOutcome =
    rawOutcome === "verified" ||
    rawOutcome === "failed" ||
    rawOutcome === "false_success" ||
    rawOutcome === "incomplete";
  const oracleObservationValid = oracleRes.ok && knownOutcome;
  return {
    task: entry.task,
    tool_succeeded: toolSucceeded,
    tool_error_code: toolErrorCode,
    oracle_outcome: rawOutcome,
    verified: oracleObservationValid && rawOutcome === "verified",
    oracle_observation_valid: oracleObservationValid,
    oracle_observation_error: oracleObservationValid
      ? null
      : `Proving ground /oracle returned HTTP ${oracleRes.status} outcome=${rawOutcome}`,
    oracle_missing_effects: Array.isArray(oracleJson.missing_effects)
      ? oracleJson.missing_effects.length
      : 0,
    oracle_extra_effects: Array.isArray(oracleJson.extra_effects)
      ? oracleJson.extra_effects.length
      : 0,
    oracle_findings: Array.isArray(oracleJson.findings) ? oracleJson.findings.length : 0,
    actions_attempted: attempted,
    actions_succeeded: succeeded,
  };
}

export async function runColliePlan({
  pgAddr,
  taskUrls,
  plan,
  page,
  timeoutMs,
  executeStep,
  classifyError = (err) => (err?.name ? String(err.name) : "action_error"),
}) {
  const items = [];
  const results = [];
  let totalAttempted = 0;
  let totalSucceeded = 0;

  for (const entry of plan) {
    const url = taskUrls.get(entry.task);
    if (!url) {
      throw new Error(`Proving ground /tasks missing ${entry.task}`);
    }
    const response = await page.goto(url, { waitUntil: "load", timeout: timeoutMs });
    const status = response?.status() ?? 0;
    if (status !== 200 || response.url() !== new URL(url).href) {
      throw new Error(`Invalid actionability navigation for ${url} (status ${status})`);
    }
    await page.evaluate(installEffectsTracker);
    items.push({ url: response.url(), status, bytes: 0 });

    let attempted = 0;
    let succeeded = 0;
    let toolSucceeded = true;
    let toolErrorCode = null;
    for (const step of entry.steps || []) {
      if (!["click", "fill", "press"].includes(step.action)) {
        throw new Error(`Unknown actionability action ${step.action}`);
      }
      attempted += 1;
      totalAttempted += 1;
      try {
        await executeStep(page, step);
        succeeded += 1;
        totalSucceeded += 1;
      } catch (err) {
        toolSucceeded = false;
        toolErrorCode = classifyError(err);
        break;
      }
    }

    if (toolSucceeded) {
      const isClicks = entry.task === "actionability/26";
      await page.evaluate(waitForEffectsAndDone, {
        timeoutMs: isClicks ? COLLIE_CLICKS_DONE_WAIT_TIMEOUT_MS : COLLIE_DONE_WAIT_TIMEOUT_MS,
        requireDone: isClicks,
        expectedEffects: isClicks ? (entry.steps || []).length : 0,
      });
    }

    results.push(
      await reportCollieOracleAndBuildResult({
        pgAddr,
        entry,
        toolSucceeded,
        toolErrorCode,
        attempted,
        succeeded,
      }),
    );
  }

  return { items, results, totalAttempted, totalSucceeded };
}

export function buildCollieActionabilityOutput({
  guardMode,
  force,
  totalAttempted,
  totalSucceeded,
  results,
  items,
  started,
}) {
  const pagesRight = results.filter((r) => r.verified).length;
  return {
    ok: true,
    error: null,
    pages_fetched: results.length,
    items,
    browser_launched: true,
    elapsed_ms: performance.now() - started,
    collie_actions: {
      guard_mode: guardMode,
      force,
      actions_attempted: totalAttempted,
      actions_succeeded: totalSucceeded,
      actionability_pages_ran: results.length,
      actionability_pages_right: pagesRight,
      actionability_results: results,
      provenance_unguarded_actions: null,
      provenance_forced_missing_unguarded: 0,
      cdp_commands: null,
    },
  };
}

export function isW8Scenario(scenario) {
  const norm = String(scenario || "")
    .trim()
    .toLowerCase();
  return norm === "w8-antibot" || norm === "w8" || norm.startsWith("w8-") || norm.startsWith("w8_");
}

export function gradeChromeBuildAge(browserMajor, asOf = W8_DEFAULT_AS_OF) {
  let stableMajor = 159;
  for (const [major, date] of W8_CHROME_STABLE) {
    if (date <= asOf) {
      stableMajor = major;
    }
  }
  const versionsBehind = Math.max(0, stableMajor - browserMajor);
  let level = "warning";
  if (versionsBehind === 0) level = "current";
  else if (versionsBehind === 1) level = "info";
  else if (versionsBehind <= 3) level = "notice";
  return {
    as_of: asOf,
    browser_major: browserMajor,
    stable_major: stableMajor,
    versions_behind: versionsBehind,
    level,
  };
}

export function parseW8HtmlRecords(html) {
  const records = [];
  const articleRe =
    /<article\b[^>]*class="[^"]*\brecord\b[^"]*"[^>]*data-id="([^"]+)"[^>]*>([\s\S]*?)<\/article>/g;
  const codeRe = /<span\b[^>]*class="[^"]*\bcode\b[^"]*"[^>]*>([\s\S]*?)<\/span>/;
  for (const match of String(html || "").matchAll(articleRe)) {
    const codeMatch = match[2].match(codeRe);
    if (codeMatch) {
      records.push({ id: match[1], code: codeMatch[1].trim() });
    }
  }
  return records;
}

export function extractChromeMajor(text, fallback) {
  const match = String(text || "").match(/Chrome\/(\d+)|Chromium\s+(\d+)|Chrome\s+(\d+)/);
  if (match) {
    const raw = match[1] || match[2] || match[3];
    if (raw) return Number(raw);
  }
  return fallback;
}

export function w8UrlPathname(url, fallbackPath) {
  try {
    return new URL(url).pathname || fallbackPath;
  } catch {
    return fallbackPath;
  }
}

export function isW8ReportPage(pathname) {
  return pathname === "/probe" || pathname === "/cdp-probe" || pathname.startsWith("/detectors/");
}

export function parseW8TerminalReportBody(body, expectedPathname) {
  const text = String(body || "");
  try {
    const parsed = JSON.parse(text);
    if (parsed?.check !== "ran" && parsed?.check !== "detector_error") return false;
    return typeof parsed?.page !== "string" || parsed.page === expectedPathname;
  } catch {
    return text.includes('"ran"') || text.includes('"detector_error"');
  }
}

export async function runW8Plan({ spec, started, fallbackMajor, control, visitTask }) {
  const timeoutMs = Math.max(5000, Number(spec.timeout_ms || 30000));
  const pgAddr = String(spec.proving_ground_addr || "127.0.0.1:80");
  const pgPort = pgAddr.slice(pgAddr.lastIndexOf(":") + 1);
  const plan =
    Array.isArray(spec?.extra?.w8_plan) && spec.extra.w8_plan.length > 0
      ? spec.extra.w8_plan
      : W8_DEFAULT_PLAN;
  const urlOverrides =
    spec?.extra?.w8_task_urls && typeof spec.extra.w8_task_urls === "object"
      ? spec.extra.w8_task_urls
      : {};

  let observedMajor = fallbackMajor;
  let observedUa = null;
  let observedAsOf = W8_DEFAULT_AS_OF;
  const items = [];
  let firstResultMs = null;
  let lastConsumedMs = null;

  for (const task of plan) {
    const taskId = String(task.task_id || "");
    const host = String(task.host || "2.access.test");
    const taskPath = String(task.path || "/probe");
    const url = String(urlOverrides[taskId] || `http://${host}:${pgPort}${taskPath}`);
    const isVersionTask = taskId === "access/4" || taskPath === "/version";
    const { status, html, title, userAgent } = await visitTask({
      url,
      taskPath,
      timeoutMs,
      readUserAgent: isVersionTask,
    });
    let records;
    if (isVersionTask) {
      if (typeof userAgent === "string" && userAgent.length > 0) {
        observedUa = userAgent;
        observedMajor = extractChromeMajor(userAgent, fallbackMajor);
      }
      const timeMatch = html.match(/<time\b[^>]*datetime="([^"]+)"/);
      if (timeMatch) {
        observedAsOf = timeMatch[1];
      }
      const age = gradeChromeBuildAge(observedMajor, observedAsOf);
      records = [{ id: "version-check", major: String(observedMajor), level: age.level }];
    } else {
      records = parseW8HtmlRecords(html);
    }
    const nowMs = performance.now() - started;
    if (firstResultMs === null) firstResultMs = nowMs;
    lastConsumedMs = nowMs;
    items.push({
      url,
      status,
      title,
      fields: {
        task_id: taskId,
        records,
      },
      bytes: Buffer.byteLength(html, "utf8"),
    });
  }

  const dimensions = {
    fingerprint_method: "none",
    engine: "chromium",
    access_mode: "standard",
    browser_major: observedMajor,
    build_age: gradeChromeBuildAge(observedMajor, observedAsOf),
    control,
  };
  for (const item of items) {
    item.fields.access_dimensions = dimensions;
    if (observedUa !== null) {
      item.fields.user_agent = observedUa;
    }
  }

  return {
    items,
    targetPages: Math.max(1, Number(spec.expected_pages || plan.length)),
    firstResultMs,
    lastConsumedMs,
  };
}

export async function runBoundedCrawl({
  seedUrl,
  seedOrigin = new URL(seedUrl).origin,
  target,
  concurrency,
  started,
  openPage,
  visitPage,
}) {
  const poolSize = Math.min(Math.max(1, concurrency), target);
  const items = [];
  const visited = new Set([seedUrl]);
  const queue = [seedUrl];
  const waiters = [];
  let inFlight = 0;
  let firstResultMs = null;
  let lastConsumedMs = null;

  const wakeAll = () => {
    while (waiters.length > 0) {
      const resolve = waiters.shift();
      resolve();
    }
  };

  const worker = async (workerIndex) => {
    const { page, close } = await openPage(workerIndex);
    try {
      while (items.length < target) {
        const current = queue.shift();
        if (!current) {
          if (inFlight === 0) {
            wakeAll();
            break;
          }
          await new Promise((resolve) => {
            waiters.push(resolve);
          });
          continue;
        }
        inFlight += 1;
        try {
          const { item, hrefs } = await visitPage(page, current);
          if (item.url !== new URL(current).href) {
            throw new Error(`Unexpected document URL ${item.url} for ${current}`);
          }
          if (items.length < target) {
            items.push(item);
            const nowMs = performance.now() - started;
            if (firstResultMs === null) firstResultMs = nowMs;
            lastConsumedMs = nowMs;
          }
          if (items.length < target) {
            if (enqueueSameOriginLinks(hrefs, item.url, seedOrigin, visited, queue)) {
              wakeAll();
            }
          }
        } finally {
          inFlight -= 1;
          if (items.length >= target || (queue.length === 0 && inFlight === 0)) {
            wakeAll();
          }
        }
      }
    } finally {
      await close();
    }
  };

  await Promise.all(Array.from({ length: poolSize }, (_, index) => worker(index)));
  return { items, firstResultMs, lastConsumedMs };
}

export function argValue(args, flag) {
  const idx = args.indexOf(flag);
  return idx >= 0 && idx + 1 < args.length ? args[idx + 1] : null;
}

export function isMainModule(metaUrl) {
  if (!process.argv[1]) {
    return false;
  }
  try {
    return fs.realpathSync(process.argv[1]) === fs.realpathSync(fileURLToPath(metaUrl));
  } catch {
    return path.resolve(process.argv[1]) === fileURLToPath(metaUrl);
  }
}

export function emitNdjson(payload) {
  process.stdout.write(`${JSON.stringify(payload)}\n`);
}

export async function runAdapterCli({
  runTrial,
  onWarmStart = null,
  onWarmClose = null,
  parseExtraArgs = null,
  usage = "usage: adapter.mjs --spec <spec.json> --out <out.json> | --warm\n",
  ignoreInvalidWarmJson = false,
}) {
  const args = process.argv.slice(2);
  const extra = parseExtraArgs ? parseExtraArgs(args) : undefined;
  if (args.includes("--warm")) {
    const warmCtx = onWarmStart ? await onWarmStart(extra) : undefined;
    emitNdjson({ type: "ready", protocol: WARM_PROTOCOL_VERSION, pid: process.pid });
    const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
    let quitRequested = false;
    try {
      for await (const raw of rl) {
        const trimmed = raw.trim();
        if (!trimmed) continue;
        let msg;
        try {
          msg = JSON.parse(trimmed);
        } catch (err) {
          if (ignoreInvalidWarmJson) continue;
          throw err;
        }
        if (msg.type === "quit") {
          quitRequested = true;
          rl.close();
          break;
        }
        if (msg.type === "run") {
          try {
            const result = await runTrial(msg.spec, warmCtx, extra);
            emitNdjson({ type: "done", id: msg.id, result });
          } catch (err) {
            emitNdjson({
              type: "error",
              id: msg.id,
              message: err instanceof Error ? err.message : String(err),
            });
          }
        }
      }
    } finally {
      rl.close();
      if (onWarmClose) {
        await onWarmClose(warmCtx, extra);
      }
    }
    if (quitRequested) {
      process.exit(0);
    }
    return;
  }

  const specPath = argValue(args, "--spec");
  const outPath = argValue(args, "--out");
  if (!specPath || !outPath) {
    process.stderr.write(usage);
    process.exit(2);
  }
  const spec = JSON.parse(fs.readFileSync(specPath, "utf8"));
  const result = await runTrial(spec, undefined, extra);
  fs.writeFileSync(outPath, JSON.stringify(result, null, 2));
}
