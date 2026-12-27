const BASE64_CANONICAL = /^[A-Za-z0-9+/]*={0,2}$/;
const UNSIGNED_INTEGER = /^[0-9]+$/;

function decodeCanonicalBase64Bytes(input: string): Uint8Array<ArrayBuffer> | undefined {
  if (input.length % 4 !== 0 || !BASE64_CANONICAL.test(input)) {
    return undefined;
  }
  let binary: string;
  try {
    binary = atob(input);
  } catch {
    return undefined;
  }
  if (btoa(binary) !== input) {
    return undefined;
  }
  const buffer = new ArrayBuffer(binary.length);
  const bytes = new Uint8Array(buffer);
  for (let i = 0; i < binary.length; i += 1) {
    bytes[i] = binary.charCodeAt(i);
  }
  return bytes;
}

function concatBytes(head: Uint8Array, tail: Uint8Array): Uint8Array<ArrayBuffer> {
  const joined = new Uint8Array(new ArrayBuffer(head.length + tail.length));
  joined.set(head);
  joined.set(tail, head.length);
  return joined;
}

function readHeader(
  headers: Record<string, string | string[] | undefined>,
  name: string,
): string | undefined {
  const target = name.toLowerCase();
  for (const [key, value] of Object.entries(headers)) {
    if (key.toLowerCase() !== target) {
      continue;
    }
    if (typeof value === "string") {
      return value;
    }
    if (Array.isArray(value) && value.length > 0) {
      return value[0];
    }
  }
  return undefined;
}

export async function verifyStandardWebhookSignature(options: {
  readonly rawBody: string;
  readonly headers: Record<string, string | string[] | undefined>;
  readonly secret: string;
  readonly endpoint?: string | undefined;
  readonly nowSeconds?: number | undefined;
  readonly toleranceSeconds?: number | undefined;
}): Promise<boolean> {
  const endpoint = options.endpoint;
  if (endpoint !== undefined && (endpoint.length === 0 || endpoint.includes("."))) {
    return false;
  }
  const webhookId = readHeader(options.headers, "webhook-id");
  const webhookTimestamp = readHeader(options.headers, "webhook-timestamp");
  const webhookSignature = readHeader(options.headers, "webhook-signature");
  if (
    webhookId === undefined ||
    webhookId.length === 0 ||
    webhookId.includes(".") ||
    webhookTimestamp === undefined ||
    webhookSignature === undefined
  ) {
    return false;
  }

  if (!UNSIGNED_INTEGER.test(webhookTimestamp)) {
    return false;
  }
  const parsedTimestamp = Number(webhookTimestamp);
  if (!Number.isSafeInteger(parsedTimestamp)) {
    return false;
  }
  const nowSeconds = options.nowSeconds ?? Math.floor(Date.now() / 1000);
  const tolerance = options.toleranceSeconds ?? 300;
  if (
    !Number.isFinite(nowSeconds) ||
    !Number.isFinite(tolerance) ||
    tolerance < 0 ||
    Math.abs(nowSeconds - parsedTimestamp) > tolerance
  ) {
    return false;
  }

  const encoder = new TextEncoder();
  const signedPayload = encoder.encode(`${webhookId}.${webhookTimestamp}.${options.rawBody}`);

  let version: "v1" | "v2a";
  let cryptoKey: CryptoKey;
  let v2aDigest: Uint8Array<ArrayBuffer> | undefined;

  if (options.secret.startsWith("whsec_")) {
    const keyBytes = decodeCanonicalBase64Bytes(options.secret.slice("whsec_".length));
    if (keyBytes === undefined || keyBytes.length === 0) {
      return false;
    }
    try {
      cryptoKey = await crypto.subtle.importKey(
        "raw",
        keyBytes,
        { name: "HMAC", hash: "SHA-256" },
        false,
        ["verify"],
      );
    } catch {
      return false;
    }
    version = "v1";
  } else if (options.secret.startsWith("whpk_")) {
    if (endpoint === undefined) {
      return false;
    }
    const keyBytes = decodeCanonicalBase64Bytes(options.secret.slice("whpk_".length));
    if (keyBytes === undefined || keyBytes.length !== 32) {
      return false;
    }
    try {
      cryptoKey = await crypto.subtle.importKey("raw", keyBytes, { name: "Ed25519" }, false, [
        "verify",
      ]);
      v2aDigest = new Uint8Array(
        await crypto.subtle.digest(
          "SHA-256",
          concatBytes(encoder.encode(`${endpoint}.`), signedPayload),
        ),
      );
    } catch {
      return false;
    }
    version = "v2a";
  } else {
    return false;
  }

  const candidates = webhookSignature.trim().split(/\s+/);
  for (const candidate of candidates) {
    const comma = candidate.indexOf(",");
    if (comma === -1 || candidate.slice(0, comma) !== version) {
      continue;
    }
    const sigBytes = decodeCanonicalBase64Bytes(candidate.slice(comma + 1));
    if (sigBytes === undefined) {
      continue;
    }
    try {
      const matched =
        version === "v1"
          ? await crypto.subtle.verify("HMAC", cryptoKey, sigBytes, signedPayload)
          : v2aDigest !== undefined &&
            sigBytes.length === 64 &&
            (await crypto.subtle.verify("Ed25519", cryptoKey, sigBytes, v2aDigest));
      if (matched) {
        return true;
      }
    } catch {
      continue;
    }
  }
  return false;
}
