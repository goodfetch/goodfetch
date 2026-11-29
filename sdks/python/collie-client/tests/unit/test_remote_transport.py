"""Unit tests for remote Daemon and `advertise_url` URL parsing (ADRs 0049, 0055)."""

from __future__ import annotations

import pytest
from goodfetch_collie_client._remote_transport import (
    parse_redirect_address,
    parse_remote_address,
)
from goodfetch_collie_client.generated.errors import SettingInvalidError


def test_parse_redirect_address_accepts_https_wss_and_loopback_http_ws() -> None:
    """Accepts https/wss and loopback http/ws including :80, IPv6, uppercase."""
    tls = parse_redirect_address("https://Group.Example:8443/")
    assert tls is not None
    assert tls.tls is True
    assert tls.host == "group.example"
    assert tls.port == 8443
    assert tls.ws_url == "wss://group.example:8443"
    assert tls.origin == "https://group.example:8443"

    upper_https = parse_redirect_address("HTTPS://[2001:db8::1]")
    assert upper_https is not None
    assert upper_https.tls is True
    assert upper_https.port == 443
    assert upper_https.ws_url == "wss://[2001:db8::1]"
    assert upper_https.origin == "https://[2001:db8::1]"

    upper_wss = parse_redirect_address("WSS://daemon.example:443")
    assert upper_wss is not None
    assert upper_wss.ws_url == "wss://daemon.example"
    assert upper_wss.origin == "https://daemon.example"

    http_80 = parse_redirect_address("http://127.0.0.1:80")
    assert http_80 is not None
    assert http_80.tls is False
    assert http_80.host == "127.0.0.1"
    assert http_80.port == 80
    assert http_80.ws_url == "ws://127.0.0.1:80"
    assert http_80.origin == "http://127.0.0.1:80"

    ipv6_loopback = parse_redirect_address("HTTP://[::1]:7878")
    assert ipv6_loopback is not None
    assert ipv6_loopback.tls is False
    assert ipv6_loopback.host == "::1"
    assert ipv6_loopback.port == 7878
    assert ipv6_loopback.ws_url == "ws://[::1]:7878"
    assert ipv6_loopback.origin == "http://[::1]:7878"

    localhost_80 = parse_redirect_address("WS://LOCALHOST:80")
    assert localhost_80 is not None
    assert localhost_80.host == "127.0.0.1"
    assert localhost_80.port == 80
    assert localhost_80.ws_url == "ws://localhost:80"
    assert localhost_80.origin == "http://localhost:80"


@pytest.mark.parametrize(
    "bad_url",
    [
        "wss://[not-an-ip]",
        "https://[not-an-ip]:8443",
        "wss://[::1",
        "wss://",
        "ws://127.0.0.1",
        "http://127.0.0.1",
        "ws://[::1]",
        "ws://192.168.1.10:7878",
        "http://example.com:80",
        "ws://user:pass@127.0.0.1:7878",
        "wss://user@daemon.example",
        "wss://daemon.example/path",
        "wss://daemon.example?token=secret",
        "wss://daemon.example#frag",
        "ftp://127.0.0.1:7878",
        "not-a-url",
    ],
)
def test_parse_redirect_address_returns_none_for_refused_urls(bad_url: str) -> None:
    """Returns None (for RunMovedError fallback) instead of raising on bad URLs."""
    assert parse_redirect_address(bad_url) is None


def test_parse_remote_address_rejects_http_and_https_schemes() -> None:
    """Rejects http/https and invalid IPv6 on GOODFETCH_URL while allowing :80."""
    with pytest.raises(SettingInvalidError):
        parse_remote_address("https://daemon.example", "engine")
    with pytest.raises(SettingInvalidError):
        parse_remote_address("http://127.0.0.1:7878", "engine")
    with pytest.raises(SettingInvalidError):
        parse_remote_address("wss://[not-an-ip]", "engine")
    ok = parse_remote_address("ws://127.0.0.1:80", "engine")
    assert ok.port == 80
    assert ok.origin == "http://127.0.0.1:80"
