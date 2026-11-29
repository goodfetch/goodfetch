"""J-125, expose a Daemon over TLS with a program token declared in configuration.

"Expose a Daemon over TLS with a program token declared in configuration", on
the `sdk-python` surface (ADRs 0049 and 0063; ticket #674): an operator starts
an Exposed Daemon over TLS with `daemon.program_tokens` naming an `env:` Secret
reference, completes one-time setup, and runs a program against it through the
declared program token; a request without the token and one over plain HTTP are
each refused. Rust's `tests/it/journeys/j125.rs` and TypeScript's
`tests/journeys/J-125.test.ts` are its twins.

Covers: story:4-25, story:4-28
"""

from __future__ import annotations

import datetime
import ipaddress
import json
import signal
import socket
import ssl
from typing import TYPE_CHECKING, cast

import anyio.to_thread
from cryptography import x509
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec
from cryptography.x509.oid import NameOID
from goodfetch_collie import AsyncCollie, RemoteDaemon
from goodfetch_test_support import JourneyRun, Tool, journey

if TYPE_CHECKING:
    import subprocess
    from pathlib import Path

PROGRAM_TOKEN = "goodfetch-j125-program-token-not-a-secret"
SETUP_CODE = "goodfetch-j125-setup-code-not-a-secret"

STEP_START = (
    "Configure TLS certificate files and a program token declared with an "
    "`env:` Secret reference, and start the Exposed Daemon"
)
STEP_SETUP = "Complete the Exposed Daemon's one-time setup with its setup code"
STEP_PROGRAM = (
    "Run a program against the Exposed Daemon over TLS using the declared program token"
)
STEP_REFUSALS = (
    "Attempt a request over TLS without the token and a request over plain HTTP"
)

CHECK_PROGRAM = (
    "The program succeeds against the Exposed Daemon over TLS using the "
    "declared program token"
)
CHECK_NO_TOKEN = "The request without the token is refused"
CHECK_PLAIN_HTTP = "The request over plain HTTP is refused"


def _create_self_signed_cert(folder: Path) -> tuple[Path, Path]:
    """Generates an ephemeral EC P-256 self-signed cert for localhost / 127.0.0.1."""
    key = ec.generate_private_key(ec.SECP256R1())
    subject = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "localhost")])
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
                    x509.DNSName("localhost"),
                    x509.IPAddress(ipaddress.IPv4Address("127.0.0.1")),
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


def _start_tls_daemon(
    run: JourneyRun,
) -> tuple[subprocess.Popen[bytes], str, int, Path]:
    cert_file, key_file = _create_self_signed_cert(run.test_env.folder)
    daemon_home = run.test_env.folder / "daemon-home"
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
                'daemon.program_tokens = ["env:GF_J125_PROGRAM_TOKEN"]',
                'daemon.setup_token = "env:GF_J125_SETUP_TOKEN"',
                "",
            ]
        ),
        encoding="utf-8",
    )
    collie_exe = run.test_env.tools.path(Tool.COLLIE)
    process = run.test_env.start(
        [collie_exe, "daemon", "run"],
        env={
            **run.test_env.env,
            "GOODFETCH_HOME": str(daemon_home),
            "GF_J125_PROGRAM_TOKEN": PROGRAM_TOKEN,
            "GF_J125_SETUP_TOKEN": SETUP_CODE,
        },
    )
    assert process.stdout is not None
    logged: list[str] = []
    for raw in process.stdout:
        line = raw.decode("utf-8", errors="replace").strip()
        logged.append(line)
        endpoint = _serving_address_from_line(line)
        if endpoint is not None:
            host, port_text = endpoint.rsplit(":", 1)
            return process, host, int(port_text), cert_file
    process.wait(timeout=10)
    raise AssertionError(f"TLS Daemon exited before serving:\n{chr(10).join(logged)}")


def _stop_daemon(process: subprocess.Popen[bytes]) -> None:
    if process.poll() is None:
        process.send_signal(signal.SIGTERM)
    process.wait(timeout=30)


def _complete_setup(host: str, port: int, cert_file: Path) -> bool:
    ctx = ssl.create_default_context(cafile=str(cert_file))
    with (
        socket.create_connection((host, port), timeout=10) as raw,
        ctx.wrap_socket(raw, server_hostname="localhost") as tls_sock,
    ):
        reader = tls_sock.makefile("r", encoding="utf-8")
        hello = json.dumps(
            {
                "jsonrpc": "2.0",
                "id": 0,
                "method": "hello",
                "params": {
                    "protocol_version": "0.1",
                    "surface": "sdk_python",
                    "needs": "collie",
                    "product_version": "0.0.0",
                    "token": SETUP_CODE,
                },
            }
        )
        tls_sock.sendall((hello + "\n").encode("utf-8"))
        hello_reply = json.loads(reader.readline())
        assert "result" in hello_reply, f"hello failed: {hello_reply}"
        setup = json.dumps(
            {
                "jsonrpc": "2.0",
                "id": 1,
                "method": "daemon.setup",
                "params": {"code": SETUP_CODE},
            }
        )
        tls_sock.sendall((setup + "\n").encode("utf-8"))
        while True:
            line = reader.readline()
            if not line:
                return False
            msg_raw: object = json.loads(line)
            if not isinstance(msg_raw, dict):
                continue
            msg = cast("dict[str, object]", msg_raw)
            if msg.get("id") == 1:
                result = msg.get("result")
                if not isinstance(result, dict):
                    return False
                result_map = cast("dict[str, object]", result)
                return isinstance(result_map.get("completed_at"), str)


def _tls_without_token_is_refused(host: str, port: int, cert_file: Path) -> bool:
    ctx = ssl.create_default_context(cafile=str(cert_file))
    with (
        socket.create_connection((host, port), timeout=10) as raw,
        ctx.wrap_socket(raw, server_hostname="localhost") as tls_sock,
    ):
        hello = json.dumps(
            {
                "jsonrpc": "2.0",
                "id": 1,
                "method": "hello",
                "params": {
                    "protocol_version": "0.1",
                    "surface": "sdk_python",
                    "needs": "collie",
                    "product_version": "0.0.0",
                },
            }
        )
        tls_sock.sendall((hello + "\n").encode("utf-8"))
        try:
            data = tls_sock.recv(4096)
        except TimeoutError:
            return False
        except OSError:
            return True
        return data == b""


def _plain_http_is_refused(host: str, port: int) -> bool:
    with socket.create_connection((host, port), timeout=10) as sock:
        sock.sendall(
            f"GET / HTTP/1.1\r\nHost: localhost:{port}\r\n\r\n".encode("ascii")
        )
        try:
            data = sock.recv(4096)
        except TimeoutError:
            return False
        except OSError:
            return True
        return data == b""


@journey("J-125", "sdk-python")
async def test_j125(run: JourneyRun) -> None:
    """Expose a Daemon over TLS with a declared program token."""
    daemon: subprocess.Popen[bytes] | None = None
    host = ""
    port = 0
    cert_file: Path | None = None
    setup_ok = False
    program_ok = False
    no_token_refused = False
    plain_http_refused = False

    try:

        async def start_daemon() -> None:
            nonlocal daemon, host, port, cert_file
            daemon, host, port, cert_file = await anyio.to_thread.run_sync(
                _start_tls_daemon, run
            )

        async def complete_setup() -> None:
            nonlocal setup_ok
            assert cert_file is not None
            setup_ok = await anyio.to_thread.run_sync(
                _complete_setup, host, port, cert_file
            )

        async def run_program() -> None:
            nonlocal program_ok
            assert cert_file is not None
            url = f"wss://localhost:{port}"
            collie = await AsyncCollie.connect(
                engine=RemoteDaemon(url, PROGRAM_TOKEN),
                env={"SSL_CERT_FILE": str(cert_file)},
            )
            try:
                started = await collie.start()
                report = await started.finish()
                program_ok = collie.engine.url == url and report.lifecycle == "finished"
            finally:
                await collie.close()

        async def attempt_refusals() -> None:
            nonlocal no_token_refused, plain_http_refused
            assert cert_file is not None
            url = f"wss://localhost:{port}"
            sdk_refused = False
            try:
                bad = await AsyncCollie.connect(
                    engine=RemoteDaemon(url, ""),
                    env={"SSL_CERT_FILE": str(cert_file)},
                )
                await bad.close()
            except Exception:
                sdk_refused = True
            raw_no_token = await anyio.to_thread.run_sync(
                _tls_without_token_is_refused, host, port, cert_file
            )
            no_token_refused = sdk_refused and raw_no_token
            plain_http_refused = await anyio.to_thread.run_sync(
                _plain_http_is_refused, host, port
            )

        await run.step(STEP_START, start_daemon)
        await run.step(STEP_SETUP, complete_setup)
        await run.step(STEP_PROGRAM, run_program)
        await run.step(STEP_REFUSALS, attempt_refusals)

        async def check_program() -> None:
            assert setup_ok
            assert program_ok

        async def check_no_token() -> None:
            assert no_token_refused

        async def check_plain_http() -> None:
            assert plain_http_refused

        await run.check(CHECK_PROGRAM, check_program)
        await run.check(CHECK_NO_TOKEN, check_no_token)
        await run.check(CHECK_PLAIN_HTTP, check_plain_http)
    finally:
        if daemon is not None:
            await anyio.to_thread.run_sync(_stop_daemon, daemon)
