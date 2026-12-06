import { generateKeyPair, randomBytes, sign } from "node:crypto";
import { writeFileSync } from "node:fs";
import { join } from "node:path";
import { promisify } from "node:util";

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
export async function createSelfSignedCert(folder: string): Promise<{
  readonly certFile: string;
  readonly keyFile: string;
  readonly certPem: string;
}> {
  const { publicKey, privateKey } = await promisify(generateKeyPair)("ec", {
    namedCurve: "prime256v1",
  });
  const spki = publicKey.export({ format: "der", type: "spki" });
  const keyPem = privateKey.export({ format: "pem", type: "pkcs8" });

  // ecdsa-with-SHA256: 1.2.840.10045.4.3.2
  const sigAlg = derSequence([
    derTag(0x06, Buffer.from([0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02])),
  ]);
  // CN=localhost (OID 2.5.4.3)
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
  // BasicConstraints (2.5.29.19), critical, CA=TRUE
  const basicConstraints = derSequence([
    derTag(0x06, Buffer.from([0x55, 0x1d, 0x13])),
    derTag(0x01, Buffer.from([0xff])),
    derTag(0x04, derSequence([derTag(0x01, Buffer.from([0xff]))])),
  ]);
  // SubjectAltName (2.5.29.17): DNS:localhost, IP:127.0.0.1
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

  const certPem = toPem("CERTIFICATE", certDer);
  const certFile = join(folder, "daemon.crt");
  const keyFile = join(folder, "daemon.key");
  writeFileSync(certFile, certPem);
  writeFileSync(keyFile, keyPem);
  return { certFile, keyFile, certPem };
}
