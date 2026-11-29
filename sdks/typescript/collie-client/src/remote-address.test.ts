import { describe, expect, test } from "vitest";
import { SettingInvalidError } from "./generated/index.ts";
import { normalizeRedirectUrl, remoteAddress } from "./remote-address.ts";

describe("remoteAddress and normalizeRedirectUrl", () => {
  test("accepts https/wss and loopback http/ws including explicit :80, IPv6, and uppercase schemes", () => {
    expect(normalizeRedirectUrl("https://Group.Example:8443/")).toEqual({
      wsUrl: "wss://group.example:8443",
      origin: "https://group.example:8443",
    });
    expect(normalizeRedirectUrl("HTTPS://[2001:db8::1]")).toEqual({
      wsUrl: "wss://[2001:db8::1]",
      origin: "https://[2001:db8::1]",
    });
    expect(normalizeRedirectUrl("WSS://daemon.example:443")).toEqual({
      wsUrl: "wss://daemon.example",
      origin: "https://daemon.example",
    });
    expect(normalizeRedirectUrl("http://127.0.0.1:80")).toEqual({
      wsUrl: "ws://127.0.0.1:80",
      origin: "http://127.0.0.1:80",
    });
    expect(normalizeRedirectUrl("ws://127.0.0.1:80/")).toEqual({
      wsUrl: "ws://127.0.0.1:80",
      origin: "http://127.0.0.1:80",
    });
    expect(normalizeRedirectUrl("HTTP://[::1]:7878")).toEqual({
      wsUrl: "ws://[::1]:7878",
      origin: "http://[::1]:7878",
    });
    expect(normalizeRedirectUrl("ws://[0:0:0:0:0:0:0:1]:80")).toEqual({
      wsUrl: "ws://[::1]:80",
      origin: "http://[::1]:80",
    });
    expect(normalizeRedirectUrl("WS://LOCALHOST:80")).toEqual({
      wsUrl: "ws://localhost:80",
      origin: "http://localhost:80",
    });
  });

  test.each([
    "wss://[not-an-ip]",
    "https://[not-an-ip]:8443",
    "wss://[::1",
    "wss://",
    "ws://127.0.0.1",
    "http://127.0.0.1",
    "ws://[::1]",
    "ws://[::80]",
    "ws://192.168.1.10:7878",
    "http://example.com:80",
    "ws://user:pass@127.0.0.1:7878",
    "wss://user@daemon.example",
    "wss://daemon.example/path",
    "wss://daemon.example?token=secret",
    "wss://daemon.example#frag",
    "ftp://127.0.0.1:7878",
    "not-a-url",
  ])("refuses %s in normalizeRedirectUrl", (badUrl) => {
    expect(normalizeRedirectUrl(badUrl)).toBeUndefined();
  });

  test("remoteAddress rejects http/https while accepting explicit :80 on loopback ws://", () => {
    expect(() => remoteAddress("https://daemon.example", "engine")).toThrow(SettingInvalidError);
    expect(() => remoteAddress("http://127.0.0.1:7878", "engine")).toThrow(SettingInvalidError);
    expect(() => remoteAddress("wss://[not-an-ip]", "engine")).toThrow(SettingInvalidError);
    expect(remoteAddress("ws://127.0.0.1:80", "engine")).toEqual({
      wsUrl: "ws://127.0.0.1:80",
      origin: "http://127.0.0.1:80",
    });
  });
});
