// Reaching a TLS Exposed Daemon over `wss://` and reporting a Daemon of
// another protocol major at the WebSocket handshake (ADR 0049; issue 3178).
import { execFileSync } from "node:child_process";
import { mkdirSync, writeFileSync } from "node:fs";
import { createServer } from "node:https";
import { createInterface } from "node:readline";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { Collie, SettingInvalidError } from "@goodfetch/collie";
import { goodfetchFailure, test, toolPath } from "@goodfetch/test-support";
import { describe, expect } from "vitest";

const REPO_ROOT = fileURLToPath(new URL("../../../..", import.meta.url));
const TEST_TOKEN = "goodfetch-test-token-wss-3178";

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function createSelfSignedCert(folder: string): {
  readonly certFile: string;
  readonly keyFile: string;
} {
  const certFile = join(folder, "daemon.crt");
  const keyFile = join(folder, "daemon.key");
  execFileSync(
    "openssl",
    [
      "req",
      "-x509",
      "-newkey",
      "ec",
      "-pkeyopt",
      "ec_paramgen_curve:prime256v1",
      "-keyout",
      keyFile,
      "-out",
      certFile,
      "-days",
      "1",
      "-nodes",
      "-subj",
      "/CN=127.0.0.1",
      "-addext",
      "subjectAltName=IP:127.0.0.1,DNS:localhost",
      "-addext",
      "basicConstraints=critical,CA:TRUE",
    ],
    { stdio: "pipe" },
  );
  return { certFile, keyFile };
}

function servingAddressFromLine(line: string): string | undefined {
  try {
    const parsed: unknown = JSON.parse(line);
    if (!isRecord(parsed)) {
      return undefined;
    }
    const fields = isRecord(parsed["fields"]) ? parsed["fields"] : undefined;
    if (fields === undefined || fields["message"] !== "the foreground Daemon serves") {
      return undefined;
    }
    const endpoint = fields["endpoint"];
    if (typeof endpoint === "string" && endpoint.includes(":")) {
      return endpoint;
    }
  } catch {
    // Non-JSON log line.
  }
  return undefined;
}

describe("wss:// to a TLS Exposed Daemon (ADR 0049)", () => {
  test("engine: { url: wss://…, token } reaches a real TLS Daemon", async ({
    testEnv,
    processes,
  }) => {
    const { certFile, keyFile } = createSelfSignedCert(testEnv.folder);
    const daemonHome = join(testEnv.folder, "daemon-home");
    const majorDir = join(daemonHome, "0.0");
    mkdirSync(majorDir, { recursive: true });
    writeFileSync(
      join(majorDir, "configuration.toml"),
      [
        'version = "0.1"',
        "",
        "[settings]",
        'daemon.address = "127.0.0.1:0"',
        `daemon.tls.cert_file = ${JSON.stringify(certFile)}`,
        `daemon.tls.key_file = ${JSON.stringify(keyFile)}`,
        "",
      ].join("\n"),
      { mode: 0o600 },
    );
    writeFileSync(join(majorDir, "daemon.token"), TEST_TOKEN, { mode: 0o600 });

    const collieExe = toolPath(testEnv.tools, "collie");
    const daemon = processes.spawn(collieExe, ["daemon", "run"], {
      env: { ...testEnv.env, GOODFETCH_HOME: daemonHome },
      cwd: testEnv.folder,
    });
    daemon.child.stdin.end();
    const logged: string[] = [];
    const reader = createInterface({ input: daemon.child.stdout });
    const address = await new Promise<string>((resolve, reject) => {
      const timer = setTimeout(() => {
        reject(new Error(`TLS Daemon never served; logged:\n${logged.join("\n")}`));
      }, 30_000);
      reader.on("line", (line) => {
        logged.push(line);
        const found = servingAddressFromLine(line);
        if (found !== undefined) {
          clearTimeout(timer);
          resolve(found);
        }
      });
      daemon.child.once("exit", (code) => {
        clearTimeout(timer);
        reject(
          new Error(`TLS Daemon exited with ${String(code)} before serving:\n${logged.join("\n")}`),
        );
      });
    });

    const url = `wss://${address}`;
    const probeScript = join(testEnv.folder, "wss-probe.ts");
    const collieEntry = join(REPO_ROOT, "sdks", "typescript", "collie", "src", "index.ts");
    writeFileSync(
      probeScript,
      [
        `import { Collie } from ${JSON.stringify(collieEntry)};`,
        `const collie = await Collie.connect({ engine: { url: ${JSON.stringify(url)}, token: ${JSON.stringify(TEST_TOKEN)} }, env: {} });`,
        "const info = collie.engine();",
        "const run = await collie.start();",
        "const report = await run.finish();",
        "await collie.close();",
        "process.stdout.write(JSON.stringify({ kind: info.kind, product: info.product, url: info.url, lifecycle: report.lifecycle }));",
        "",
      ].join("\n"),
    );

    const probe = processes.spawn(process.execPath, ["--no-warnings", probeScript], {
      env: {
        ...process.env,
        NODE_EXTRA_CA_CERTS: certFile,
      },
      cwd: testEnv.folder,
    });
    probe.child.stdin.end();
    let stdout = "";
    let stderr = "";
    probe.child.stdout.setEncoding("utf8").on("data", (chunk: string) => {
      stdout += chunk;
    });
    probe.child.stderr.setEncoding("utf8").on("data", (chunk: string) => {
      stderr += chunk;
    });
    const probeExit = await probe.exit;

    daemon.child.kill("SIGTERM");
    await daemon.exit;

    expect({ exit: probeExit, stderr }).toEqual({
      exit: { code: 0, signal: null },
      stderr: "",
    });
    expect(JSON.parse(stdout)).toEqual({
      kind: "remote",
      product: "collie",
      url,
      lifecycle: "finished",
    });
  });

  test("reports daemon_unreachable naming another protocol major when the server declines the offered subprotocol", async ({
    testEnv,
    processes,
  }) => {
    const { certFile, keyFile } = createSelfSignedCert(testEnv.folder);
    const { readFileSync } = await import("node:fs");
    const server = createServer({
      cert: readFileSync(certFile),
      key: readFileSync(keyFile),
    });
    server.on("upgrade", (_req, socket) => {
      // Simulate a Daemon speaking another protocol major that declines
      // `Sec-WebSocket-Protocol: goodfetch.v0`.
      socket.write("HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n");
      socket.destroy();
    });
    await new Promise<void>((resolve) => {
      server.listen(0, "127.0.0.1", resolve);
    });
    const addr = server.address();
    if (addr === null || typeof addr === "string") {
      server.close();
      throw new Error("HTTPS test server did not bind a port");
    }

    const url = `wss://127.0.0.1:${String(addr.port)}`;
    const probeScript = join(testEnv.folder, "wss-major-mismatch.ts");
    const collieEntry = join(REPO_ROOT, "sdks", "typescript", "collie", "src", "index.ts");
    writeFileSync(
      probeScript,
      [
        `import { Collie, DaemonUnreachableError } from ${JSON.stringify(collieEntry)};`,
        "try {",
        `  await Collie.connect({ engine: { url: ${JSON.stringify(url)}, token: ${JSON.stringify(TEST_TOKEN)} }, env: {} });`,
        "  process.exit(1);",
        "} catch (error) {",
        "  if (!(error instanceof DaemonUnreachableError)) {",
        "    console.error(error);",
        "    process.exit(2);",
        "  }",
        "  process.stdout.write(JSON.stringify({ code: error.code, message: error.message }));",
        "}",
        "",
      ].join("\n"),
    );

    try {
      const probe = processes.spawn(process.execPath, ["--no-warnings", probeScript], {
        env: { ...process.env, NODE_EXTRA_CA_CERTS: certFile },
        cwd: testEnv.folder,
      });
      probe.child.stdin.end();
      let stdout = "";
      let stderr = "";
      probe.child.stdout.setEncoding("utf8").on("data", (chunk: string) => {
        stdout += chunk;
      });
      probe.child.stderr.setEncoding("utf8").on("data", (chunk: string) => {
        stderr += chunk;
      });
      const exit = await probe.exit;
      expect({ exit, stderr }).toEqual({ exit: { code: 0, signal: null }, stderr: "" });
      expect(JSON.parse(stdout)).toMatchObject({
        code: "daemon_unreachable",
        message: expect.stringContaining("another protocol major"),
      });
    } finally {
      server.close();
    }
  });

  test("refuses plain ws:// beyond loopback and non-WebSocket schemes", async () => {
    const clearRemote = await goodfetchFailure(
      // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078).
      Collie.connect({ engine: { url: "ws://example.com:7878", token: TEST_TOKEN }, env: {} }),
    );
    expect(clearRemote).toBeInstanceOf(SettingInvalidError);

    const httpsUrl = await goodfetchFailure(
      // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078).
      Collie.connect({ engine: { url: "https://127.0.0.1:7878", token: TEST_TOKEN }, env: {} }),
    );
    expect(httpsUrl).toBeInstanceOf(SettingInvalidError);

    const withPath = await goodfetchFailure(
      // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078).
      Collie.connect({ engine: { url: "wss://127.0.0.1:7878/ws", token: TEST_TOKEN }, env: {} }),
    );
    expect(withPath).toBeInstanceOf(SettingInvalidError);
  });
});
