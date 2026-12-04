"""One proxy per Session and basic-auth credentials as settings (ADRs 0088, 0092).

- Scripted engine (attached and daemon, three ways): `proxy.server`,
  `proxy.bypass`, `proxy.username`, `proxy.password` and
  `session.http_credentials` serialize in their wire shapes; empty `domains`
  fails `SettingInvalidError`; model-client attempts to set `proxy.server` or
  `session.http_credentials` fail `SettingLockedError`; no password canary leaks.
- Proving ground (attached): `proxy.server` routes through the authenticated
  forward proxy while `proxy.bypass` skips it; `session.http_credentials`
  answers HTTP 401 Basic auth for its `domains` only; empty `domains` fails
  engine validation; zero password canaries appear in errors, logs or files.

TypeScript's `proxy-and-credentials.test.ts` is its twin (issue 1322).
"""

from __future__ import annotations

import contextlib
import json
from pathlib import Path
from typing import TYPE_CHECKING, cast

import anyio.to_thread
import pytest
from collie_calls import engine_warnings, exit_code, failure, open_collie
from goodfetch_collie import (
    AsyncCollie,
    GoodfetchError,
    ProgramError,
    RefusedError,
    SettingInvalidError,
    SettingLockedError,
)
from goodfetch_test_support import (
    ClientCaseRecord,
    ProvingGround,
    TestEnv,
    Way,
    scripted_engine_env,
    start_scripted_daemon,
    three_ways,
)
from goodfetch_test_support import Product as ToolProduct

if TYPE_CHECKING:
    from collections.abc import Mapping, Sequence

    from goodfetch_collie import EngineChoice

CANARY_SENTINEL = "gf-secret-canary-not-on-wire-1322"
PROXY_PASS_ENV = "GF_PY_1322_PROXY_PASS"
BASIC_PASS_ENV = "GF_PY_1322_BASIC_PASS"
BASIC_PASS_CANARY = "gf-py-1322-basic-pass-canary-7e8f9a"

COVERS_ALL = pytest.mark.covers(
    "story:11-103",
    "setting:proxy.server",
    "setting:proxy.bypass",
    "setting:proxy.username",
    "setting:proxy.password",
    "setting:session.http_credentials",
    "error:setting_locked",
    "error:setting_invalid",
)


def _leaked_files(home: str, secrets: tuple[str, ...]) -> list[str]:
    home_path = Path(home)
    browsers_dir = home_path / "browsers"
    encoded = tuple(s.encode("utf-8") for s in secrets)
    leaked: list[str] = []
    for path in home_path.rglob("*"):
        if browsers_dir in path.parents or path == browsers_dir:
            continue
        if path.is_file():
            data = path.read_bytes()
            if any(token in data for token in encoded):
                leaked.append(str(path))
    return leaked


async def _play_proxy_and_credentials(
    way: Way,
    env: Mapping[str, str],
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
    *,
    engine: EngineChoice = "auto",
) -> None:
    collie = await open_collie(way, env, engine=engine)
    run = await collie.start()

    await run.new_session(
        settings={
            "proxy": {
                "server": "http://proxy.example.test:3128",
                "bypass": "scope.test, .internal.test",
                "username": "proxy-user",
                "password": "env:PROXY_PASS_REF",
            },
            "session": {
                "http_credentials": [
                    {
                        "username": "alice",
                        "password": "env:BASIC_PASS_REF",
                        "domains": ["statuses.test"],
                    }
                ]
            },
        }
    )

    empty_domains = await failure(
        run.new_session(
            settings={
                "session": {
                    "http_credentials": [
                        {
                            "username": "alice",
                            "password": "env:BASIC_PASS_REF",
                            "domains": [],
                        }
                    ]
                }
            }
        )
    )

    locked_proxy = await failure(
        run.new_session(
            settings={"proxy": {"server": "http://proxy.example.test:3128"}}
        )
    )

    locked_credentials = await failure(
        run.new_session(
            settings={
                "session": {
                    "http_credentials": [
                        {
                            "username": "alice",
                            "password": "env:BASIC_PASS_REF",
                            "domains": ["statuses.test"],
                        }
                    ]
                }
            }
        )
    )

    await run.finish()
    await collie.close()

    with client_case.check(
        "empty domains in session.http_credentials raises SettingInvalidError"
    ):
        assert isinstance(empty_domains, SettingInvalidError)
        assert isinstance(empty_domains, ProgramError)
        assert (
            empty_domains.code,
            empty_domains.group,
            empty_domains.retryable,
        ) == ("setting_invalid", "program", False)
        assert empty_domains.details["key"] == "session.http_credentials"
        assert empty_domains.details["layer"] == "run"

    with client_case.check(
        "a Client acting for a model cannot set proxy.server or"
        " session.http_credentials (SettingLockedError)"
    ):
        for error, expected_key in (
            (locked_proxy, "proxy.server"),
            (locked_credentials, "session.http_credentials"),
        ):
            assert isinstance(error, SettingLockedError)
            assert isinstance(error, RefusedError)
            assert (error.code, error.group, error.retryable) == (
                "setting_locked",
                "refused",
                False,
            )
            assert error.details["key"] == expected_key
            assert error.details["layer"] == "run"

    with client_case.check("no password canary appears in errors or warnings"):
        rendered = f"{empty_domains!r} {locked_proxy!r} {locked_credentials!r}"
        assert CANARY_SENTINEL not in rendered
        assert engine_warnings(caplog) == []


@COVERS_ALL
@pytest.mark.client_case(id="session-proxy-and-http-credentials", mode="attached")
@three_ways
async def test_session_proxy_and_http_credentials_attached(
    way: Way,
    test_env: TestEnv,
    product: ToolProduct,
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """Session proxy and http_credentials conformance (attached, three ways)."""
    env = scripted_engine_env(
        test_env, product, "sdk-python/run/session-proxy-and-http-credentials.json"
    )
    await _play_proxy_and_credentials(way, env, client_case, caplog)


@COVERS_ALL
@pytest.mark.client_case(id="session-proxy-and-http-credentials", mode="daemon")
@three_ways
async def test_session_proxy_and_http_credentials_daemon(
    way: Way,
    test_env: TestEnv,
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """Session proxy and http_credentials conformance (daemon, three ways)."""
    daemon = start_scripted_daemon(
        test_env,
        "sdk-python/run/session-proxy-and-http-credentials-from-a-daemon.json",
        "socket",
    )
    await _play_proxy_and_credentials(
        way, test_env.env, client_case, caplog, engine="daemon"
    )
    code = await exit_code(daemon.wait)
    with client_case.check("the Daemon played its script through"):
        assert code == 0


class TestProxyAndCredentialsOnProvingGround:
    """Proxy routing, bypass, Basic auth domains, and canary checks."""

    @pytest.fixture
    def proving_ground_seed(self) -> int:
        """Seed for this Proving ground suite."""
        return 1322

    @pytest.fixture
    def with_browser(self) -> bool:
        """Use the pre-installed browser cache in this test's home."""
        return True

    @COVERS_ALL
    @pytest.mark.asyncio
    async def test_proxy_bypass_and_basic_auth_on_proving_ground(
        self,
        env: Mapping[str, str],
        proving_ground: ProvingGround,
        caplog: pytest.LogCaptureFixture,
    ) -> None:
        """Verify proxy+bypass, Basic auth domains, empty domains, and zero leaks."""
        home = env.get("GOODFETCH_HOME")
        assert home is not None, "GOODFETCH_HOME must be set"
        # ADR 0092: `session.http_credentials` answers only HTTPS challenges; trust
        # the Proving ground's CA for `statuses.test`.
        config_path = Path(home) / "0.0" / "configuration.toml"
        ca = json.dumps(str(proving_ground.ca))
        with config_path.open("a", encoding="utf-8") as handle:
            handle.write(f'\ntls.trusted_cas."statuses.test" = [{ca}]\n')

        proxy_addr = proving_ground.fixtures.proxies["residential"]
        proxy_user = proving_ground.fixtures.proxy_credentials.username
        proxy_pass = proving_ground.fixtures.proxy_credentials.password

        port = proving_ground.address.rpartition(":")[2]
        proxied_url = proving_ground.url("catalog.test", "/")
        bypassed_url = proving_ground.url("scope.test", "/storage?mark=py1322")
        auth_listed_url = f"https://statuses.test:{port}/errors/401?case=listed"
        auth_unlisted_url = f"https://statuses.test:{port}/errors/401?case=unlisted"

        collie_env = {
            **env,
            PROXY_PASS_ENV: proxy_pass,
            BASIC_PASS_ENV: BASIC_PASS_CANARY,
        }
        collie = await AsyncCollie.connect(env=collie_env)
        try:
            run = await collie.start()

            proxied = await run.new_session(
                settings={
                    "proxy": {
                        "server": f"http://{proxy_addr}",
                        "bypass": "scope.test",
                        "username": proxy_user,
                        "password": f"env:{PROXY_PASS_ENV}",
                    }
                }
            )
            proxied_page = await proxied.new_page()
            await proxied_page.goto(proxied_url)
            await proxied_page.goto(bypassed_url)
            await proxied.close()

            listed = await run.new_session(
                settings={
                    "session": {
                        "http_credentials": [
                            {
                                "username": "alice",
                                "password": f"env:{BASIC_PASS_ENV}",
                                "domains": ["statuses.test"],
                            }
                        ]
                    }
                }
            )
            listed_page = await listed.new_page()
            with contextlib.suppress(GoodfetchError):
                await listed_page.goto(auth_listed_url)
            await listed.close()

            unlisted = await run.new_session(
                settings={
                    "session": {
                        "http_credentials": [
                            {
                                "username": "alice",
                                "password": f"env:{BASIC_PASS_ENV}",
                                "domains": ["other.test"],
                            }
                        ]
                    }
                }
            )
            unlisted_page = await unlisted.new_page()
            with contextlib.suppress(GoodfetchError):
                await unlisted_page.goto(auth_unlisted_url)
            await unlisted.close()

            with pytest.raises(SettingInvalidError) as exc_info:
                await run.new_session(
                    settings={
                        "session": {
                            "http_credentials": [
                                {
                                    "username": "alice",
                                    "password": f"env:{BASIC_PASS_ENV}",
                                    "domains": [],
                                }
                            ]
                        }
                    }
                )
            assert exc_info.value.code == "setting_invalid"

            await run.finish()
        finally:
            await collie.close()

        observations = await anyio.to_thread.run_sync(proving_ground.observations)
        relays = cast("Sequence[Mapping[str, object]]", observations["relays"])
        assert any(
            r.get("proxy") == "residential"
            and "catalog.test" in str(r.get("target", ""))
            for r in relays
        )
        assert not any("scope.test" in str(r.get("target", "")) for r in relays)

        requests = cast("Sequence[Mapping[str, object]]", observations["requests"])

        def _has_basic_auth(target: str) -> bool:
            for req in requests:
                host = str(req.get("host", "")).split(":", 1)[0]
                if host == "statuses.test" and req.get("target") == target:
                    headers = cast("Sequence[Sequence[str]]", req.get("headers", ()))
                    if any(
                        name.lower() == "authorization" and value.startswith("Basic ")
                        for name, value in headers
                    ):
                        return True
            return False

        assert _has_basic_auth("/errors/401?case=listed")
        assert not _has_basic_auth("/errors/401?case=unlisted")

        rendered = f"{exc_info.value!r}\n{caplog.text}"
        for secret in (proxy_pass, BASIC_PASS_CANARY):
            assert secret not in rendered

        home = env.get("GOODFETCH_HOME")
        if home is not None:
            leaked = await anyio.to_thread.run_sync(
                _leaked_files, home, (proxy_pass, BASIC_PASS_CANARY)
            )
            assert leaked == [], f"password leaked into {leaked}"
