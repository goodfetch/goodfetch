// Canonical remote Daemon URL and Group member `advertise_url` parsing
// (ADRs 0049 and 0055): `wss://` on any host (default port 443) or plain
// `ws://` on loopback with an explicit port, and no credentials, path, query
// or fragment. `advertise_url` redirects additionally normalize `https://`
// and loopback `http://` to `wss://` and `ws://`.
import { SettingInvalidError } from "./generated/index.ts";
import { markLocalValidation } from "./goodfetch-error.ts";

/** Validated WebSocket target URL and handshake `Origin` header value. */
export interface ParsedRemoteAddress {
  readonly wsUrl: string;
  readonly origin: string;
}

/** Discriminated outcome of parsing a remote Daemon or redirect URL. */
export type RemoteAddressResult =
  | ({ readonly ok: true } & ParsedRemoteAddress)
  | { readonly ok: false; readonly why: string; readonly shown: boolean };

/**
 * Parses a remote Daemon URL (`allowHttp: false`) or Group member
 * `advertise_url` (`allowHttp: true`).
 */
export function parseRemoteAddress(
  url: string,
  options: { readonly allowHttp: boolean },
): RemoteAddressResult {
  let parsed: URL;
  try {
    parsed = new URL(url);
  } catch {
    return { ok: false, why: "is no URL", shown: false };
  }
  if (
    parsed.username !== "" ||
    parsed.password !== "" ||
    parsed.search !== "" ||
    parsed.hash !== ""
  ) {
    return {
      ok: false,
      why: "holds more than an address: a Daemon's address has no user, password, query or fragment, and its token goes in its own setting",
      shown: false,
    };
  }
  const isTls = parsed.protocol === "wss:" || (options.allowHttp && parsed.protocol === "https:");
  const isPlain = parsed.protocol === "ws:" || (options.allowHttp && parsed.protocol === "http:");
  if (!isTls && !isPlain) {
    return {
      ok: false,
      why: "names no Daemon: give wss://<host>[:<port>] or ws://<address>:<port>",
      shown: true,
    };
  }
  if (parsed.pathname !== "/" && parsed.pathname !== "") {
    return { ok: false, why: "has a path, where a Daemon's address has none", shown: true };
  }
  if (isTls) {
    if (parsed.hostname === "") {
      return { ok: false, why: "has no host", shown: true };
    }
    return {
      ok: true,
      wsUrl: `wss://${parsed.host}`,
      origin: `https://${parsed.host}`,
    };
  }
  const rawAuthority = rawAuthorityOf(url);
  if (parsed.port === "" && !hasExplicitPort(rawAuthority)) {
    return {
      ok: false,
      why: "has no port, where a ws:// Daemon's address has a port",
      shown: true,
    };
  }
  const host =
    parsed.hostname === "localhost" ? "127.0.0.1" : parsed.hostname.replace(/^\[|\]$/g, "");
  if (!isLoopback(host)) {
    return {
      ok: false,
      why: "names an address beyond loopback over plain ws://, where its token would cross the network in the clear: use wss:// or a loopback forwarder",
      shown: true,
    };
  }
  // WHATWG `new URL` strips default port `:80` from `parsed.port` and `parsed.host`
  // on `ws:` and `http:`; restore explicit `:80` so Origin matches Rust and Python.
  const hostWithPort = parsed.port === "" ? `${parsed.hostname}:80` : parsed.host;
  return {
    ok: true,
    wsUrl: `ws://${hostWithPort}`,
    origin: `http://${hostWithPort}`,
  };
}

/**
 * The origin and WebSocket URL of a remote Daemon's URL, which `source` gave
 * (ADR 0049): `wss://` on any host or loopback `ws://` with an explicit port.
 *
 * @throws {SettingInvalidError} naming `source` otherwise, without the URL
 * when it is no URL or holds more than an address, which may be a secret.
 */
export function remoteAddress(url: string, source: string): ParsedRemoteAddress {
  const result = parseRemoteAddress(url, { allowHttp: false });
  if (result.ok) {
    return { wsUrl: result.wsUrl, origin: result.origin };
  }
  const what = result.shown ? `${url} ${result.why}` : result.why;
  throw markLocalValidation(
    new SettingInvalidError(`${source} ${what}`, {
      fix: `Give ${source} a TLS Daemon's address, wss://<host>[:<port>], or a loopback Daemon's address, ws://<address>:<port> (such as ws://127.0.0.1:7878).`,
      details: { key: source, reason: what },
    }),
  );
}

/**
 * Normalizes a Group member's `advertise_url` into a WebSocket URL and
 * handshake `Origin`, returning `undefined` when refused (ADR 0049, ADR 0055).
 */
export function normalizeRedirectUrl(url: string): ParsedRemoteAddress | undefined {
  const result = parseRemoteAddress(url, { allowHttp: true });
  return result.ok ? { wsUrl: result.wsUrl, origin: result.origin } : undefined;
}

/** Extracts the raw authority substring between `://` and an optional trailing `/`. */
function rawAuthorityOf(url: string): string {
  const schemeEnd = url.indexOf("://");
  if (schemeEnd === -1) {
    return "";
  }
  const rest = url.slice(schemeEnd + 3);
  return rest.endsWith("/") ? rest.slice(0, -1) : rest;
}

/** Whether `rawAuthority` carries an explicit `:digits` port (including `:80`). */
function hasExplicitPort(rawAuthority: string): boolean {
  if (rawAuthority.startsWith("[")) {
    const close = rawAuthority.indexOf("]");
    if (close === -1) {
      return false;
    }
    return /^:\d+$/.test(rawAuthority.slice(close + 1));
  }
  const colon = rawAuthority.lastIndexOf(":");
  if (colon === -1) {
    return false;
  }
  return /^\d+$/.test(rawAuthority.slice(colon + 1));
}

/** Whether `host`, an IP address already normalized by `URL`, is loopback. */
function isLoopback(host: string): boolean {
  return /^127\.\d{1,3}\.\d{1,3}\.\d{1,3}$/.test(host) || host === "::1";
}
