// Headless Chromium CDP launcher for CDP-attaching browser competitor adapters
// (Stagehand v4 and Vercel agent-browser, spec #152, #182).
import { spawn, type ChildProcess } from "node:child_process";
import { existsSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { splitAddress } from "./adapter-runtime.ts";

/** A running headless Chromium process exposing CDP on loopback. */
export interface CdpBrowser {
  readonly wsUrl: string;
  close(): Promise<void>;
}

/** Chromium `--host-resolver-rules` mapping Proving ground test hosts to loopback. */
export function provingGroundHostResolverArg(provingGroundAddress: string): string {
  const { host } = splitAddress(provingGroundAddress);
  const ip = host.replace(/^\[(.*)\]$/, "$1");
  return [
    `--host-resolver-rules=MAP *.portal.test ${ip}`,
    `MAP *.catalog.test ${ip}`,
    `MAP *.rendered.test ${ip}`,
    `MAP *.extraction.test ${ip}`,
    `MAP *.agent.test ${ip}`,
    `MAP model.test ${ip}`,
  ].join(",");
}

/** Finds a Chromium binary (CHROME_BIN or Playwright's installed Chromium). */
export async function findChromiumBinary(): Promise<string> {
  const envBin = process.env["CHROME_BIN"];
  if (envBin !== undefined && envBin.length > 0 && existsSync(envBin)) {
    return envBin;
  }
  const { chromium } = await import("playwright");
  const path = chromium.executablePath();
  if (!existsSync(path)) {
    throw new Error(
      `Chromium executable not found at ${path}; set CHROME_BIN or install Playwright browsers`,
    );
  }
  return path;
}

/** Launches headless Chromium with CDP enabled and Proving ground host resolver rules. */
export async function launchCdpBrowser(
  provingGroundAddress: string,
  extraArgs: readonly string[] = [],
): Promise<CdpBrowser> {
  const binary = await findChromiumBinary();
  const profileDir = mkdtempSync(join(tmpdir(), "goodfetch-bench-chrome-"));
  const args = [
    "--headless=new",
    "--no-sandbox",
    "--disable-gpu",
    "--no-first-run",
    "--no-default-browser-check",
    "--use-mock-keychain",
    "--password-store=basic",
    "--remote-debugging-port=0",
    `--user-data-dir=${profileDir}`,
    provingGroundHostResolverArg(provingGroundAddress),
    ...extraArgs,
    "about:blank",
  ];
  const child: ChildProcess = spawn(binary, args, { stdio: ["ignore", "ignore", "pipe"] });
  const wsUrl = await new Promise<string>((resolve, reject) => {
    let stderr = "";
    const timer = setTimeout(() => {
      child.kill("SIGKILL");
      reject(new Error(`Chromium did not emit DevTools URL within 15s: ${stderr.slice(-400)}`));
    }, 15_000);
    child.stderr?.setEncoding("utf8");
    child.stderr?.on("data", (chunk: string) => {
      stderr += chunk;
      const match = /DevTools listening on (ws:\/\/[^\s]+)/.exec(stderr);
      if (match?.[1] !== undefined) {
        clearTimeout(timer);
        resolve(match[1]);
      }
    });
    child.once("error", (error) => {
      clearTimeout(timer);
      reject(error);
    });
    child.once("exit", (code) => {
      clearTimeout(timer);
      reject(
        new Error(`Chromium exited (${String(code)}) before listening: ${stderr.slice(-400)}`),
      );
    });
  });

  let closed = false;
  const cleanup = (): void => {
    if (closed) {
      return;
    }
    closed = true;
    if (child.exitCode === null && child.signalCode === null) {
      child.kill("SIGKILL");
    }
    rmSync(profileDir, { recursive: true, force: true });
  };
  process.once("exit", cleanup);

  return {
    wsUrl,
    async close() {
      process.removeListener("exit", cleanup);
      if (closed) {
        return;
      }
      closed = true;
      if (child.exitCode === null && child.signalCode === null) {
        await new Promise<void>((resolve) => {
          const timer = setTimeout(() => {
            child.kill("SIGKILL");
            resolve();
          }, 2_000);
          child.once("exit", () => {
            clearTimeout(timer);
            resolve();
          });
          child.kill("SIGTERM");
        });
      }
      rmSync(profileDir, { recursive: true, force: true });
    },
  };
}
