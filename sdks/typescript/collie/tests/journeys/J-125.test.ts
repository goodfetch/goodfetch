// J-125, "Expose a Daemon over TLS with a program token declared in
// configuration", on the `sdk-typescript` surface (ADRs 0049 and 0063;
// ticket #674): an operator starts an Exposed Daemon over TLS with
// `daemon.program_tokens` naming an `env:` Secret reference, completes
// one-time setup, and runs a program against it through the declared program
// token; a request without the token and one over plain HTTP are each
// refused. Rust's `tests/it/journeys/j125.rs` and Python's
// `tests/journeys/test_j125.py` are its twins.
//
// Covers: story:4-25, story:4-28
import { generateKeyPairSync, randomBytes, sign } from "node:crypto";
import { mkdirSync, writeFileSync } from "node:fs";
import { createConnection } from "node:net";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { connect as tlsConnect, getCACertificates, setDefaultCACertificates } from "node:tls";
import { Collie } from "@goodfetch/collie";
import { journey, test, toolPath, type RecordedProcess } from "@goodfetch/test-support";
import { expect } from "vitest";

const PROGRAM_TOKEN = "goodfetch-j125-program-token-not-a-secret";
const SETUP_CODE = "goodfetch-j125-setup-code-not-a-secret";

const STEP_START =
  "Configure TLS certificate files and a program token declared with an `env:` Secret reference, and start the Exposed Daemon";
const STEP_SETUP = "Complete the Exposed Daemon's one-time setup with its setup code";
const STEP_PROGRAM =
  "Run a program against the Exposed Daemon over TLS using the declared program token";
const STEP_REFUSALS = "Attempt a request over TLS without the token and a request over plain HTTP";

const CHECK_PROGRAM =
  "The program succeeds against the Exposed Daemon over TLS using the declared program token";
const CHECK_NO_TOKEN = "The request without the token is refused";
const CHECK_PLAIN_HTTP = "The request over plain HTTP is refused";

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

/** Generates a self-signed EC P-256 X.509v3 cert for localhost / 127.0.0.1 in pure Node. */
function createSelfSignedCert(folder: string): {
  readonly certFile: string;
  readonly keyFile: string;
  readonly certPem: string;
} {
  const { publicKey, privateKey } = generateKeyPairSync("ec", { namedCurve: "prime256v1" });
  const spki = publicKey.export({ format: "der", type: "spki" });
  const keyPem = privateKey.export({ format: "pem", type: "pkcs8" });

  const sigAlg = derSequence([
    derTag(0x06, Buffer.from([0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02])),
  ]);
  const name = derSequence([
    derTag(
      0x31,
      derSequence([
        derTag(0x06, Buffer.from([0x55, 0x04, 0x03])),
        derTag(0x0c, Buffer.from("localhost", "utf8")),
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
  const basicConstraints = derSequence([
    derTag(0x06, Buffer.from([0x55, 0x1d, 0x13])),
    derTag(0x01, Buffer.from([0xff])),
    derTag(0x04, derSequence([derTag(0x01, Buffer.from([0xff]))])),
  ]);
  const san = derSequence([
    derTag(0x06, Buffer.from([0x55, 0x1d, 0x11])),
    derTag(
      0x04,
      derSequence([
        derTag(0x82, Buffer.from("localhost", "ascii")),
        derTag(0x87, Buffer.from([127, 0, 0, 1])),
      ]),
    ),
  ]);
  const tbs = derSequence([
    derTag(0xa0, derTag(0x02, Buffer.from([0x02]))),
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

  const certPem = toPem("CERTIFICATE", certDer);
  const certFile = join(folder, "daemon.crt");
  const keyFile = join(folder, "daemon.key");
  writeFileSync(certFile, certPem);
  writeFileSync(keyFile, keyPem);
  return { certFile, keyFile, certPem };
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

async function completeSetupOverTls(host: string, port: number, certPem: string): Promise<boolean> {
  return new Promise<boolean>((resolve, reject) => {
    const socket = tlsConnect({
      host,
      port,
      servername: "localhost",
      ca: [certPem],
    });
    const rl = createInterface({ input: socket });
    let helloDone = false;
    let settled = false;
    socket.on("error", (err) => {
      if (!settled) {
        settled = true;
        rl.close();
        reject(err);
      }
    });
    socket.on("close", () => {
      if (!settled) {
        settled = true;
        rl.close();
        reject(new Error("TLS connection closed before daemon.setup completed"));
      }
    });
    rl.on("line", (line) => {
      const parsed: unknown = JSON.parse(line);
      if (!isRecord(parsed)) {
        return;
      }
      if (!helloDone && parsed["id"] === 0) {
        helloDone = true;
        socket.write(
          `${JSON.stringify({
            jsonrpc: "2.0",
            id: 1,
            method: "daemon.setup",
            params: { code: SETUP_CODE },
          })}\n`,
        );
        return;
      }
      if (parsed["id"] === 1) {
        const result = isRecord(parsed["result"]) ? parsed["result"] : undefined;
        const ok = result !== undefined && typeof result["completed_at"] === "string";
        settled = true;
        rl.close();
        socket.end();
        resolve(ok);
      }
    });
    socket.once("secureConnect", () => {
      socket.write(
        `${JSON.stringify({
          jsonrpc: "2.0",
          id: 0,
          method: "hello",
          params: {
            protocol_version: "0.1",
            surface: "sdk_typescript",
            needs: "collie",
            product_version: "0.0.0",
            token: SETUP_CODE,
          },
        })}\n`,
      );
    });
  });
}

async function tlsWithoutTokenIsRefused(
  host: string,
  port: number,
  certPem: string,
): Promise<boolean> {
  return new Promise<boolean>((resolve) => {
    const socket = tlsConnect({
      host,
      port,
      servername: "localhost",
      ca: [certPem],
    });
    let receivedBytes = 0;
    socket.on("data", (chunk: Buffer) => {
      receivedBytes += chunk.length;
    });
    socket.on("error", () => {
      resolve(receivedBytes === 0);
    });
    socket.on("end", () => {
      resolve(receivedBytes === 0);
    });
    socket.on("close", () => {
      resolve(receivedBytes === 0);
    });
    socket.once("secureConnect", () => {
      socket.write(
        `${JSON.stringify({
          jsonrpc: "2.0",
          id: 1,
          method: "hello",
          params: {
            protocol_version: "0.1",
            surface: "sdk_typescript",
            needs: "collie",
            product_version: "0.0.0",
          },
        })}\n`,
      );
    });
  });
}

async function plainHttpIsRefused(host: string, port: number): Promise<boolean> {
  return new Promise<boolean>((resolve) => {
    const socket = createConnection({ host, port });
    let receivedBytes = 0;
    socket.on("data", (chunk: Buffer) => {
      receivedBytes += chunk.length;
    });
    socket.on("error", () => {
      resolve(receivedBytes === 0);
    });
    socket.on("end", () => {
      resolve(receivedBytes === 0);
    });
    socket.on("close", () => {
      resolve(receivedBytes === 0);
    });
    socket.once("connect", () => {
      socket.write(`GET / HTTP/1.1\r\nHost: localhost:${String(port)}\r\n\r\n`);
    });
  });
}

test(
  "J-125@sdk-typescript",
  { tags: ["J-125", "sdk-typescript"] },
  journey(async (run) => {
    let daemon: RecordedProcess | undefined;
    let host = "";
    let port = 0;
    let certPem = "";
    let setupOk = false;
    let programOk = false;
    let noTokenRefused = false;
    let plainHttpRefused = false;
    const defaultCAs = getCACertificates("default");

    try {
      await run.step(STEP_START, async () => {
        const cert = createSelfSignedCert(run.testEnv.folder);
        certPem = cert.certPem;
        setDefaultCACertificates([...defaultCAs, certPem]);

        const daemonHome = join(run.testEnv.folder, "daemon-home");
        const majorDir = join(daemonHome, "0.0");
        mkdirSync(majorDir, { recursive: true });
        writeFileSync(
          join(majorDir, "configuration.toml"),
          [
            'version = "0.1"',
            "",
            "[settings]",
            'daemon.address = "127.0.0.1:0"',
            `daemon.tls.cert_file = ${JSON.stringify(cert.certFile)}`,
            `daemon.tls.key_file = ${JSON.stringify(cert.keyFile)}`,
            'daemon.program_tokens = ["env:GF_J125_PROGRAM_TOKEN"]',
            'daemon.setup_token = "env:GF_J125_SETUP_TOKEN"',
            "",
          ].join("\n"),
          { mode: 0o600 },
        );

        const collieExe = toolPath(run.testEnv.tools, "collie");
        const started = run.spawn(collieExe, ["daemon", "run"], {
          env: {
            ...run.testEnv.env,
            GOODFETCH_HOME: daemonHome,
            GF_J125_PROGRAM_TOKEN: PROGRAM_TOKEN,
            GF_J125_SETUP_TOKEN: SETUP_CODE,
          },
          cwd: run.testEnv.folder,
        });
        daemon = started;
        started.child.stdin.end();

        const logged: string[] = [];
        const reader = createInterface({ input: started.child.stdout });
        try {
          const endpoint = await new Promise<string>((resolve, reject) => {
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
            started.child.once("exit", (code) => {
              clearTimeout(timer);
              reject(
                new Error(
                  `TLS Daemon exited with ${String(code)} before serving:\n${logged.join("\n")}`,
                ),
              );
            });
          });
          const splitAt = endpoint.lastIndexOf(":");
          host = endpoint.slice(0, splitAt);
          port = Number(endpoint.slice(splitAt + 1));
        } finally {
          reader.close();
        }
      });

      await run.step(STEP_SETUP, async () => {
        setupOk = await completeSetupOverTls(host, port, certPem);
      });

      await run.step(STEP_PROGRAM, async () => {
        const url = `wss://localhost:${String(port)}`;
        // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078), not a browser's.
        const collie = await Collie.connect({
          engine: { url, token: PROGRAM_TOKEN },
          env: {},
        });
        try {
          const info = collie.engine();
          const started = await collie.start();
          const report = await started.finish();
          programOk = info.url === url && report.lifecycle === "finished";
        } finally {
          await collie.close();
        }
      });

      await run.step(STEP_REFUSALS, async () => {
        const url = `wss://localhost:${String(port)}`;
        let sdkRefused = false;
        try {
          // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078), not a browser's.
          const bad = await Collie.connect({ engine: { url, token: "" }, env: {} });
          await bad.close();
        } catch {
          sdkRefused = true;
        }
        const rawNoToken = await tlsWithoutTokenIsRefused(host, port, certPem);
        noTokenRefused = sdkRefused && rawNoToken;
        plainHttpRefused = await plainHttpIsRefused(host, port);
      });

      await run.check(CHECK_PROGRAM, () => {
        expect(setupOk).toBe(true);
        expect(programOk).toBe(true);
      });
      await run.check(CHECK_NO_TOKEN, () => {
        expect(noTokenRefused).toBe(true);
      });
      await run.check(CHECK_PLAIN_HTTP, () => {
        expect(plainHttpRefused).toBe(true);
      });
    } finally {
      setDefaultCACertificates(defaultCAs);
      if (daemon !== undefined) {
        if (daemon.child.exitCode === null) {
          daemon.child.kill("SIGTERM");
        }
        await daemon.exit;
      }
    }
  }),
);
