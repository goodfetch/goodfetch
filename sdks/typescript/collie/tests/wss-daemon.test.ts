// Reaching a TLS Exposed Daemon over `wss://` and reporting a Daemon of
// another protocol major at the WebSocket handshake (ADR 0049; issue 3178).
import { generateKeyPairSync, randomBytes, sign } from "node:crypto";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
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

function derLength(length: number): Buffer {
  if (length < 0x80) {
    return Buffer.from([length]);
  }
  const bytes: number[] = [];
  let remaining = length;
  while (remaining > 0) {
    bytes.unshift(remaining & 0xff);
    remaining >>= 8;
  }
  return Buffer.from([0x80 | bytes.length, ...bytes]);
}

function derTag(tag: number, content: Buffer): Buffer {
  return Buffer.concat([Buffer.from([tag]), derLength(content.length), content]);
}

function derSequence(items: readonly Buffer[]): Buffer {
  return derTag(0x30, Buffer.concat(items));
}

function pad2(n: number): string {
  return String(n).padStart(2, "0");
}

function derUtcTime(date: Date): Buffer {
  const formatted =
    pad2(date.getUTCFullYear() % 100) +
    pad2(date.getUTCMonth() + 1) +
    pad2(date.getUTCDate()) +
    pad2(date.getUTCHours()) +
    pad2(date.getUTCMinutes()) +
    pad2(date.getUTCSeconds()) +
    "Z";
  return derTag(0x17, Buffer.from(formatted, "ascii"));
}

function toPem(label: string, der: Buffer): string {
  const b64 = der.toString("base64");
  const lines: string[] = [];
  for (let i = 0; i < b64.length; i += 64) {
    lines.push(b64.slice(i, i + 64));
  }
  return `-----BEGIN ${label}-----\n${lines.join("\n")}\n-----END ${label}-----\n`;
}

/** Generates a self-signed EC P-256 X.509v3 cert for 127.0.0.1 / localhost in pure Node. */
function createSelfSignedCert(folder: string): {
  readonly certFile: string;
  readonly keyFile: string;
} {
  const { publicKey, privateKey } = generateKeyPairSync("ec", { namedCurve: "prime256v1" });
  const spki = publicKey.export({ format: "der", type: "spki" });
  const keyPem = privateKey.export({ format: "pem", type: "pkcs8" });

  // ecdsa-with-SHA256: 1.2.840.10045.4.3.2
  const sigAlg = derSequence([
    derTag(0x06, Buffer.from([0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02])),
  ]);
  // CN=127.0.0.1 (OID 2.5.4.3)
  const name = derSequence([
    derTag(
      0x31,
      derSequence([
        derTag(0x06, Buffer.from([0x55, 0x04, 0x03])),
        derTag(0x0c, Buffer.from("127.0.0.1", "utf8")),
      ]),
    ),
  ]);
  const serial = randomBytes(8);
  serial[0] = (serial[0] ?? 0) & 0x7f;
  if (serial[0] === 0) {
    serial[0] = 1;
  }
  const now = Date.now();
  const validity = derSequence([
    derUtcTime(new Date(now - 3_600_000)),
    derUtcTime(new Date(now + 86_400_000)),
  ]);
  // BasicConstraints (2.5.29.19), critical, CA=TRUE
  const basicConstraints = derSequence([
    derTag(0x06, Buffer.from([0x55, 0x1d, 0x13])),
    derTag(0x01, Buffer.from([0xff])),
    derTag(0x04, derSequence([derTag(0x01, Buffer.from([0xff]))])),
  ]);
  // SubjectAltName (2.5.29.17): IP:127.0.0.1, DNS:localhost
  const san = derSequence([
    derTag(0x06, Buffer.from([0x55, 0x1d, 0x11])),
    derTag(
      0x04,
      derSequence([
        derTag(0x87, Buffer.from([127, 0, 0, 1])),
        derTag(0x82, Buffer.from("localhost", "ascii")),
      ]),
    ),
  ]);
  const tbs = derSequence([
    derTag(0xa0, derTag(0x02, Buffer.from([0x02]))), // v3
    derTag(0x02, serial),
    sigAlg,
    name,
    validity,
    name,
    spki,
    derTag(0xa3, derSequence([basicConstraints, san])),
  ]);
  const signature = sign("sha256", tbs, privateKey);
  const certDer = derSequence([
    tbs,
    sigAlg,
    derTag(0x03, Buffer.concat([Buffer.from([0x00]), signature])),
  ]);

  const certFile = join(folder, "daemon.crt");
  const keyFile = join(folder, "daemon.key");
  writeFileSync(certFile, toPem("CERTIFICATE", certDer));
  writeFileSync(keyFile, keyPem);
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
    writeFileSync(
      join(majorDir, "daemon-setup.json"),
      JSON.stringify({ completed_at: "2026-01-01T00:00:00.000Z" }),
      { mode: 0o600 },
    );

    const collieExe = toolPath(testEnv.tools, "collie");
    const daemon = processes.spawn(collieExe, ["daemon", "run"], {
      env: { ...testEnv.env, GOODFETCH_HOME: daemonHome },
      cwd: testEnv.folder,
    });
    daemon.child.stdin.end();
    const logged: string[] = [];
    const reader = createInterface({ input: daemon.child.stdout });
    let probeExit: { readonly code: number | null; readonly signal: NodeJS.Signals | null };
    let stdout = "";
    let stderr = "";
    let url = "";
    try {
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
            new Error(
              `TLS Daemon exited with ${String(code)} before serving:\n${logged.join("\n")}`,
            ),
          );
        });
      });

      url = `wss://${address}`;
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
      probe.child.stdout.setEncoding("utf8").on("data", (chunk: string) => {
        stdout += chunk;
      });
      probe.child.stderr.setEncoding("utf8").on("data", (chunk: string) => {
        stderr += chunk;
      });
      probeExit = await probe.exit;
    } finally {
      reader.close();
      if (daemon.child.exitCode === null) {
        daemon.child.kill("SIGTERM");
      }
      await daemon.exit;
    }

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

  test("reports daemon_unreachable when the server declines the offered subprotocol", async ({
    testEnv,
    processes,
  }) => {
    const { certFile, keyFile } = createSelfSignedCert(testEnv.folder);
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
        "  process.stdout.write(JSON.stringify({ code: error.code, group: error.group }));",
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
      expect(JSON.parse(stdout)).toEqual({
        code: "daemon_unreachable",
        group: "unavailable",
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
