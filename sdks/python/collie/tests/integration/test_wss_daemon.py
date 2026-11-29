"""Reaching a TLS Exposed Daemon over `wss://` (ADR 0049; issue 3178)."""

from __future__ import annotations

import datetime
import ipaddress
import json
import signal
from typing import TYPE_CHECKING, cast

import anyio
import pytest
from collie_calls import failure, open_collie
from cryptography import x509
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec
from cryptography.x509.oid import NameOID
from goodfetch_collie import (
    DaemonUnreachableError,
    RemoteDaemon,
    SettingInvalidError,
)
from goodfetch_test_support import TestEnv, Tool, Way, three_ways

if TYPE_CHECKING:
    import subprocess
    from pathlib import Path

TEST_TOKEN = "goodfetch-test-token-wss-py-3178"


def _create_self_signed_cert(folder: Path) -> tuple[Path, Path]:
    """Generates an ephemeral EC P-256 self-signed cert for 127.0.0.1 / localhost."""
    key = ec.generate_private_key(ec.SECP256R1())
    subject = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "127.0.0.1")])
    now = datetime.datetime.now(datetime.UTC)
    cert = (
        x509.CertificateBuilder()
        .subject_name(subject)
        .issuer_name(subject)
        .public_key(key.public_key())
        .serial_number(x509.random_serial_number())
        .not_valid_before(now - datetime.timedelta(hours=1))
        .not_valid_after(now + datetime.timedelta(days=1))
        .add_extension(x509.BasicConstraints(ca=True, path_length=None), critical=True)
        .add_extension(
            x509.SubjectAlternativeName(
                [
                    x509.IPAddress(ipaddress.IPv4Address("127.0.0.1")),
                    x509.DNSName("localhost"),
                ]
            ),
            critical=False,
        )
        .sign(key, hashes.SHA256())
    )
    cert_file = folder / "daemon.crt"
    key_file = folder / "daemon.key"
    cert_file.write_bytes(cert.public_bytes(serialization.Encoding.PEM))
    key_file.write_bytes(
        key.private_bytes(
            serialization.Encoding.PEM,
            serialization.PrivateFormat.PKCS8,
            serialization.NoEncryption(),
        )
    )
    return cert_file, key_file


def _serving_address_from_line(line: str) -> str | None:
    try:
        parsed: object = json.loads(line)
    except ValueError:
        return None
    if not isinstance(parsed, dict):
        return None
    record = cast("dict[str, object]", parsed)
    fields = record.get("fields")
    if not isinstance(fields, dict):
        return None
    field_map = cast("dict[str, object]", fields)
    if field_map.get("message") != "the foreground Daemon serves":
        return None
    endpoint = field_map.get("endpoint")
    if isinstance(endpoint, str) and ":" in endpoint:
        return endpoint
    return None


def _start_tls_daemon(test_env: TestEnv) -> tuple[subprocess.Popen[bytes], str, Path]:
    cert_file, key_file = _create_self_signed_cert(test_env.folder)
    daemon_home = test_env.folder / "daemon-home"
    major_dir = daemon_home / "0.0"
    major_dir.mkdir(parents=True)
    (major_dir / "configuration.toml").write_text(
        "\n".join(
            [
                'version = "0.1"',
                "",
                "[settings]",
                'daemon.address = "127.0.0.1:0"',
                f"daemon.tls.cert_file = {json.dumps(str(cert_file))}",
                f"daemon.tls.key_file = {json.dumps(str(key_file))}",
                "",
            ]
        ),
        encoding="utf-8",
    )
    token_file = major_dir / "daemon.token"
    token_file.write_text(TEST_TOKEN, encoding="utf-8")
    token_file.chmod(0o600)
    setup_file = major_dir / "daemon-setup.json"
    setup_file.write_text(
        json.dumps({"completed_at": "2026-01-01T00:00:00.000Z"}),
        encoding="utf-8",
    )
    setup_file.chmod(0o600)

    collie_exe = test_env.tools.path(Tool.COLLIE)
    process = test_env.start(
        [collie_exe, "daemon", "run"],
        env={**test_env.env, "GOODFETCH_HOME": str(daemon_home)},
    )
    assert process.stdout is not None
    logged: list[str] = []
    for raw in process.stdout:
        line = raw.decode("utf-8", errors="replace").strip()
        logged.append(line)
        address = _serving_address_from_line(line)
        if address is not None:
            return process, address, cert_file
    process.wait(timeout=10)
    raise AssertionError(f"TLS Daemon exited before serving:\n{chr(10).join(logged)}")


def _stop_daemon(process: subprocess.Popen[bytes]) -> None:
    if process.poll() is None:
        process.send_signal(signal.SIGTERM)
    process.wait(timeout=30)


@three_ways
async def test_wss_reaches_a_real_tls_daemon(way: Way, test_env: TestEnv) -> None:
    """`RemoteDaemon(wss://…, token)` and `GOODFETCH_URL` reach a TLS Daemon."""
    daemon, address, cert_file = await anyio.to_thread.run_sync(
        _start_tls_daemon, test_env
    )
    url = f"wss://{address}"
    try:
        client_env = {"SSL_CERT_FILE": str(cert_file)}
        collie = await open_collie(
            way, client_env, engine=RemoteDaemon(url, TEST_TOKEN)
        )
        info = collie.engine
        run = await collie.start()
        report = await run.finish()
        await collie.close()

        assert info.kind == "remote"
        assert info.product == "collie"
        assert info.url == url
        assert report.lifecycle == "finished"

        via_env = await open_collie(
            way,
            {
                "SSL_CERT_FILE": str(cert_file),
                "GOODFETCH_URL": url,
                "GOODFETCH_TOKEN": TEST_TOKEN,
            },
            engine="auto",
        )
        assert via_env.engine.url == url
        await via_env.close()
    finally:
        await anyio.to_thread.run_sync(_stop_daemon, daemon)


@pytest.mark.anyio
async def test_wss_without_port_defaults_to_443(test_env: TestEnv) -> None:
    """`wss://<host>` without a port passes URL validation and dials port 443."""
    error = await failure(
        open_collie(
            Way.ASYNCIO,
            test_env.env,
            engine=RemoteDaemon("wss://127.0.0.1", TEST_TOKEN),
        )
    )
    assert isinstance(error, DaemonUnreachableError)


@pytest.mark.anyio
@pytest.mark.parametrize(
    "bad_url",
    [
        "ws://example.com:7878",
        "https://127.0.0.1:7878",
        "wss://127.0.0.1:7878/ws",
        "wss://user:pass@127.0.0.1:7878",
        "wss://127.0.0.1:7878?token=abc",
    ],
)
async def test_refuses_invalid_remote_urls(bad_url: str, test_env: TestEnv) -> None:
    """Plain `ws://` beyond loopback, non-WS schemes, paths, and credentials fail."""
    error = await failure(
        open_collie(Way.ASYNCIO, test_env.env, engine=RemoteDaemon(bad_url, TEST_TOKEN))
    )
    assert isinstance(error, SettingInvalidError)
