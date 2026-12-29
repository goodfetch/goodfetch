"""Shared remote Daemon URL parsing and WebSocket transport opening.

Leaf helper imported by both `engine_choice` and `connection` so redirect
following reuses the canonical URL validator, preserves `SSL_CERT_FILE`, and
avoids circular imports (ADRs 0049 and 0055).
"""

from __future__ import annotations

import ipaddress
from dataclasses import dataclass
from typing import TYPE_CHECKING
from urllib.parse import urlsplit

import anyio

from goodfetch_collie_client._websocket_transport import open_websocket
from goodfetch_collie_client.generated.connection import WEBSOCKET_SUBPROTOCOL
from goodfetch_collie_client.generated.errors import (
    DaemonUnreachableError,
    SettingInvalidError,
)
from goodfetch_collie_client.goodfetch_error import mark_local_validation

if TYPE_CHECKING:
    from anyio.abc import ByteStream


@dataclass(frozen=True)
class RemoteAddress:
    """Validated remote Daemon coordinates, WebSocket URL, and handshake origin."""

    host: str
    port: int
    origin: str
    tls: bool
    server_hostname: str | None
    ws_url: str


def is_loopback(host: str) -> bool:
    """Whether `host`, an IP address, is a loopback one."""
    try:
        return ipaddress.ip_address(host).is_loopback
    except ValueError:
        return False


def parse_remote_address(
    url: str,
    source: str,
    *,
    allow_http: bool = False,
) -> RemoteAddress:
    """Parses a remote Daemon URL or `advertise_url` into a `RemoteAddress`.

    `wss://<host>[:<port>]` (default port 443) on any host, or `ws://` with a
    loopback IP address or `localhost` and an explicit port, and nothing else,
    so no credential in it reaches a log, an error or `EngineInfo`. When
    `allow_http` is true (for Group member `advertise_url` redirects, ADR
    0055), `https://` and loopback `http://` are normalized to `wss://` and
    `ws://` case-insensitively.

    Raises:
        SettingInvalidError: Naming `source` otherwise, without the URL when
            it is no URL or holds more than an address, which may be a secret.
    """

    def refused(why: str, *, shown: bool = True) -> SettingInvalidError:
        what = f"{url} {why}" if shown else why
        return mark_local_validation(
            SettingInvalidError(
                f"{source} {what}",
                fix=(
                    f"Give {source} a TLS Daemon's address, wss://<host>[:<port>], "
                    "or a loopback Daemon's address, ws://<address>:<port> "
                    "(such as ws://127.0.0.1:7878)."
                ),
                details={"key": source, "reason": what},
            )
        )

    try:
        parsed = urlsplit(url)
        port = parsed.port
    except ValueError:
        raise refused("is no URL", shown=False) from None
    if not parsed.scheme or not parsed.netloc:
        raise refused("is no URL", shown=False)
    if (
        parsed.username is not None
        or parsed.password is not None
        or parsed.query
        or parsed.fragment
    ):
        raise refused(
            "holds more than an address: a Daemon's address has no user, "
            "password, query or fragment, and its token goes in its own setting",
            shown=False,
        )
    tls_schemes = ("wss", "https") if allow_http else ("wss",)
    plain_schemes = ("ws", "http") if allow_http else ("ws",)
    if parsed.scheme not in (*tls_schemes, *plain_schemes):
        raise refused(
            "names no Daemon: give wss://<host>[:<port>] or ws://<address>:<port>"
        )
    if parsed.path not in ("", "/"):
        raise refused("has a path, where a Daemon's address has none")
    hostname = parsed.hostname or ""
    if parsed.netloc.startswith("[") or "]" in parsed.netloc:
        try:
            ipaddress.ip_address(hostname)
        except ValueError:
            raise refused("has an invalid IPv6 host") from None
    if parsed.scheme in tls_schemes:
        if not hostname:
            raise refused("has no host")
        resolved_port = 443 if port is None else port
        bracketed = f"[{hostname}]" if ":" in hostname else hostname
        authority = (
            bracketed if resolved_port == 443 else f"{bracketed}:{resolved_port}"
        )
        lowered = authority.lower()
        return RemoteAddress(
            host=hostname,
            port=resolved_port,
            origin=f"https://{lowered}",
            tls=True,
            server_hostname=hostname,
            ws_url=f"wss://{lowered}",
        )
    if port is None:
        raise refused("has no port, where a ws:// Daemon's address has a port")
    host = "127.0.0.1" if hostname == "localhost" else hostname
    if not is_loopback(host):
        raise refused(
            "names an address beyond loopback over plain ws://, where its "
            "token would cross the network in the clear: use wss:// or a "
            "loopback forwarder"
        )
    lowered_netloc = parsed.netloc.lower()
    return RemoteAddress(
        host=host,
        port=port,
        origin=f"http://{lowered_netloc}",
        tls=False,
        server_hostname=None,
        ws_url=f"ws://{lowered_netloc}",
    )


def parse_redirect_address(url: str) -> RemoteAddress | None:
    """Parses a Group member `advertise_url` for redirect, or `None` if refused."""
    try:
        return parse_remote_address(url, "advertise_url", allow_http=True)
    except SettingInvalidError:
        return None


async def open_tcp(
    host: str,
    port: int,
    *,
    tls: bool = False,
    server_hostname: str | None = None,
    cafile: str | None = None,
) -> ByteStream | None:
    """A connected stream to `host:port`; `None` when nothing listens there.

    Raises:
        DaemonUnreachableError: For any other error than nothing listening.
    """
    if tls:
        import ssl

        context = ssl.create_default_context(cafile=cafile)
        try:
            return await anyio.connect_tcp(
                host,
                port,
                tls=True,
                ssl_context=context,
                tls_hostname=server_hostname,
            )
        except (OSError, ssl.SSLError) as error:
            if isinstance(error, (ConnectionRefusedError, ssl.SSLError)) or isinstance(
                error.__cause__, ConnectionRefusedError
            ):
                return None
            raise _unopened() from error
    try:
        return await anyio.connect_tcp(host, port)
    except OSError as error:
        if isinstance(error, ConnectionRefusedError) or isinstance(
            error.__cause__, ConnectionRefusedError
        ):
            return None
        raise _unopened() from error


async def open_remote_transport(
    url: str,
    *,
    cafile: str | None = None,
    address: RemoteAddress | None = None,
) -> ByteStream:
    """Opens a WebSocket stream to a remote Daemon, preserving `cafile`."""
    resolved = parse_remote_address(url, "engine") if address is None else address
    socket = await open_tcp(
        resolved.host,
        resolved.port,
        tls=resolved.tls,
        server_hostname=resolved.server_hostname,
        cafile=cafile,
    )
    stream = (
        None
        if socket is None
        else await open_websocket(socket, resolved.ws_url, origin=resolved.origin)
    )
    if stream is None:
        raise DaemonUnreachableError(
            f"No Daemon at {url} opened a WebSocket of subprotocol "
            f"{WEBSOCKET_SUBPROTOCOL}",
            fix="Check that the remote Daemon is still running and reachable.",
        )
    return stream


def _unopened() -> DaemonUnreachableError:
    return DaemonUnreachableError(
        "The Daemon's endpoint could not be opened",
        fix=(
            "Check that the Daemon's socket is yours and reachable, or connect "
            "with engine attached."
        ),
    )
