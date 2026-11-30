"""Cookies and page storage in the SDKs only (ADRs 0011, 0092 and 0099).

- Scripted engine (attached and daemon, three ways): `session.cookies(urls=...)`,
  `add_cookies`, `clear_cookies(...)`, `page.local_storage` and
  `page.session_storage`, session cookie `expires is None` vs persistent UTC
  `datetime`, and `DomainNotAllowedError` outside a bound source's `domains`.
- Proving ground (attached): read, add and clear cookies and storage on a real
  Proving ground page, plus out-of-domain cookie refusal.
- Generated surface exclusion: none of the five SDK-only operations appears in
  the generated MCP/adapter tool registries.

TypeScript's `cookies-and-storage.test.ts` is its twin (issue 1317).
"""

from __future__ import annotations

import json
import tempfile
from datetime import UTC, datetime
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
from collie_calls import engine_warnings, exit_code, failure, open_collie
from goodfetch_collie import AsyncCollie, DomainNotAllowedError, RefusedError
from goodfetch_collie_client.generated.mcp_tools import (
    COLLIE_MCP_PROFILES,
    COLLIE_MCP_TOOLS,
    KEPT_OFF_OPERATIONS,
)
from goodfetch_collie_client.generated.models import (
    CookieSameSite,
    NewCookie,
    PageStorageResult1,
    PageStorageResult2,
    WebStorageAction,
    WebStorageAction1,
    WebStorageAction2,
    WebStorageAction3,
    WebStorageAction4,
    WebStorageAction5,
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
    from collections.abc import Mapping

    from goodfetch_collie import EngineChoice

PERSISTENT_EXPIRY = datetime(2027, 6, 15, 12, 30, tzinfo=UTC)

SDK_ONLY_STORAGE_OPS = (
    "session.cookies",
    "session.add_cookies",
    "session.clear_cookies",
    "page.local_storage",
    "page.session_storage",
)

COVERS_ALL = pytest.mark.covers(
    "story:11-100",
    "operation:session.cookies",
    "operation:session.add_cookies",
    "operation:session.clear_cookies",
    "operation:page.local_storage",
    "operation:page.session_storage",
    "error:domain_not_allowed",
)


def _act_items() -> WebStorageAction:
    return WebStorageAction(WebStorageAction1(kind="items"))


def _act_get(key: str) -> WebStorageAction:
    return WebStorageAction(WebStorageAction2(kind="get_item", key=key))


def _act_set(key: str, value: str) -> WebStorageAction:
    return WebStorageAction(WebStorageAction3(kind="set_item", key=key, value=value))


def _act_remove(key: str) -> WebStorageAction:
    return WebStorageAction(WebStorageAction4(kind="remove_item", key=key))


def _act_clear() -> WebStorageAction:
    return WebStorageAction(WebStorageAction5(kind="clear"))


async def _play_cookies_and_storage(
    way: Way,
    env: Mapping[str, str],
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
    *,
    engine: EngineChoice = "auto",
) -> None:
    collie = await open_collie(way, env, engine=engine)
    run = await collie.start()
    session = await run.new_session(source=None)
    await session.add_cookies(
        [
            NewCookie(
                name="session_tok",
                value="ephemeral",
                domain="scope.test",
                path="/",
                http_only=False,
                secure=False,
                same_site=CookieSameSite.lax,
            ),
            NewCookie(
                name="persistent_tok",
                value="kept",
                domain="scope.test",
                path="/",
                expires=PERSISTENT_EXPIRY,
                http_only=True,
                secure=False,
                same_site=CookieSameSite.strict,
            ),
        ]
    )

    cookies = await session.cookies(urls=["https://scope.test/"])
    await session.clear_cookies(name="session_tok", domain="scope.test", path="/")

    page = await session.new_page()
    await page.local_storage(_act_set("theme", "dark"))
    local_get = await page.local_storage(_act_get("theme"))
    local_items = await page.local_storage(_act_items())
    await page.local_storage(_act_remove("theme"))
    await page.local_storage(_act_clear())

    await page.session_storage(_act_set("tab_step", "2"))
    session_items = await page.session_storage(_act_items())
    await page.session_storage(_act_clear())

    bound = await run.new_session(
        source={
            "kind": "profile_directory",
            "path": "/tmp/chrome-profile",
            "browser": "chromium",
            "domains": ["scope.test"],
        }
    )
    domain_refused = await failure(
        bound.add_cookies(
            [
                NewCookie(
                    name="foreign",
                    value="blocked",
                    domain="other.test",
                    path="/",
                )
            ]
        )
    )

    await run.finish()
    await collie.close()

    with client_case.check(
        "session cookies decode expires as None and persistent cookies as UTC datetime"
    ):
        assert len(cookies) == 2
        assert cookies[0].name == "session_tok"
        assert cookies[0].expires is None
        assert cookies[1].name == "persistent_tok"
        assert cookies[1].expires == PERSISTENT_EXPIRY
        assert cookies[1].expires is not None
        assert cookies[1].expires.tzinfo is not None

    with client_case.check(
        "local_storage and session_storage round-trip items, get_item, set_item,"
        " remove_item and clear"
    ):
        assert isinstance(local_get.root, PageStorageResult2)
        assert local_get.root.value == "dark"
        assert isinstance(local_items.root, PageStorageResult1)
        assert local_items.root.items == {"theme": "dark"}
        assert isinstance(session_items.root, PageStorageResult1)
        assert session_items.root.items == {"tab_step": "2"}

    with client_case.check(
        "adding a cookie outside a bound source's domains raises DomainNotAllowedError"
    ):
        assert isinstance(domain_refused, DomainNotAllowedError)
        assert isinstance(domain_refused, RefusedError)
        assert (
            domain_refused.code,
            domain_refused.group,
            domain_refused.retryable,
        ) == ("domain_not_allowed", "refused", False)
        assert domain_refused.details == {
            "domain": "other.test",
            "source": "profile_directory",
            "allowed": ["scope.test"],
        }

    with client_case.check("the Scripted engine saw the exact wire sequence"):
        assert engine_warnings(caplog) == []


@COVERS_ALL
@pytest.mark.client_case(id="cookies-and-page-storage-sdk-only", mode="attached")
@three_ways
async def test_cookies_and_storage_attached(
    way: Way,
    test_env: TestEnv,
    product: ToolProduct,
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """Cookies and Web Storage conformance (attached, three ways)."""
    env = scripted_engine_env(
        test_env, product, "sdk-python/run/cookies-and-page-storage-sdk-only.json"
    )
    await _play_cookies_and_storage(way, env, client_case, caplog)


@COVERS_ALL
@pytest.mark.client_case(id="cookies-and-page-storage-sdk-only", mode="daemon")
@three_ways
async def test_cookies_and_storage_daemon(
    way: Way,
    test_env: TestEnv,
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """Cookies and Web Storage conformance (daemon, three ways)."""
    daemon = start_scripted_daemon(
        test_env,
        "sdk-python/run/cookies-and-page-storage-sdk-only-from-a-daemon.json",
        "socket",
    )
    await _play_cookies_and_storage(
        way, test_env.env, client_case, caplog, engine="daemon"
    )
    code = await exit_code(daemon.wait)
    with client_case.check("the Daemon played its script through"):
        assert code == 0


@pytest.mark.covers("story:11-100")
def test_generated_mcp_and_adapter_registries_exclude_cookies_and_storage() -> None:
    """Generated MCP/adapter registries exclude all five SDK-only storage operations."""
    for op in SDK_ONLY_STORAGE_OPS:
        assert op in KEPT_OFF_OPERATIONS
    projected_ops = {spec.operation for spec in COLLIE_MCP_TOOLS.values()}
    for op in SDK_ONLY_STORAGE_OPS:
        assert op not in projected_ops
    for tool_names in COLLIE_MCP_PROFILES.values():
        for tool_name in tool_names:
            assert COLLIE_MCP_TOOLS[tool_name].operation not in SDK_ONLY_STORAGE_OPS


def _prepare_profile_dir(root: Path) -> Path:
    default_dir = root / "Default"
    default_dir.mkdir(parents=True, exist_ok=True)
    (default_dir / "Preferences").write_text(
        json.dumps({"intl": {"accept_languages": "en-US"}}), encoding="utf-8"
    )
    (root / "Last Version").write_text("135.0.0.0", encoding="utf-8")
    return root


class TestCookiesAndStorageOnProvingGround:
    """Read, add, clear cookies/storage and enforce bound domains on Proving ground."""

    @pytest.fixture
    def proving_ground_seed(self) -> int:
        """Seed for this Proving ground suite."""
        return 1317

    @pytest.fixture
    def with_browser(self) -> bool:
        """Use the pre-installed browser cache in this test's home."""
        return True

    @COVERS_ALL
    @pytest.mark.asyncio
    async def test_cookies_and_storage_on_proving_ground(
        self,
        env: Mapping[str, str],
        proving_ground: ProvingGround,
    ) -> None:
        """Round-trip cookies and Web Storage; refuse unlisted domains."""
        storage_url = proving_ground.url("scope.test", "/storage?mark=py1317")
        with tempfile.TemporaryDirectory(prefix="gf-py-1317-profile-") as tmp_dir:
            profile_dir = _prepare_profile_dir(Path(tmp_dir))
            collie = await AsyncCollie.connect(env=env)
            try:
                run = await collie.start()
                session = await run.new_session(source=None)
                page = await session.new_page()
                await page.goto(storage_url)

                await session.add_cookies(
                    [
                        NewCookie(
                            name="py_session_tok",
                            value="ephemeral",
                            domain="scope.test",
                            path="/",
                            http_only=False,
                            secure=False,
                            same_site=CookieSameSite.lax,
                        ),
                        NewCookie(
                            name="py_persistent_tok",
                            value="kept",
                            domain="scope.test",
                            path="/",
                            expires=PERSISTENT_EXPIRY,
                            http_only=True,
                            secure=False,
                            same_site=CookieSameSite.strict,
                        ),
                    ]
                )

                listed = await session.cookies(urls=[storage_url])
                sess_cookie = next(
                    (c for c in listed if c.name == "py_session_tok"), None
                )
                pers_cookie = next(
                    (c for c in listed if c.name == "py_persistent_tok"), None
                )
                assert sess_cookie is not None
                assert sess_cookie.value == "ephemeral"
                assert sess_cookie.expires is None
                assert pers_cookie is not None
                assert pers_cookie.value == "kept"
                assert pers_cookie.expires is not None
                assert pers_cookie.expires.tzinfo is not None
                assert pers_cookie.expires.year == 2027

                await session.clear_cookies(
                    name="py_session_tok", domain="scope.test", path="/"
                )
                after_clear = await session.cookies(urls=[storage_url])
                assert all(c.name != "py_session_tok" for c in after_clear)
                assert any(c.name == "py_persistent_tok" for c in after_clear)

                await page.local_storage(_act_set("py_ls", "v1"))
                got = await page.local_storage(_act_get("py_ls"))
                assert isinstance(got.root, PageStorageResult2)
                assert got.root.value == "v1"
                await page.local_storage(_act_remove("py_ls"))
                gone = await page.local_storage(_act_get("py_ls"))
                assert isinstance(gone.root, PageStorageResult2)
                assert gone.root.value is None

                await page.session_storage(_act_set("py_ss", "s1"))
                ss_items = await page.session_storage(_act_items())
                assert isinstance(ss_items.root, PageStorageResult1)
                assert ss_items.root.items == {"py_ss": "s1"}
                await page.session_storage(_act_clear())
                ss_empty = await page.session_storage(_act_items())
                assert isinstance(ss_empty.root, PageStorageResult1)
                assert ss_empty.root.items == {}

                bound = await run.new_session(
                    source={
                        "kind": "profile_directory",
                        "path": str(profile_dir),
                        "browser": "chromium",
                        "domains": ["scope.test"],
                    }
                )
                with pytest.raises(DomainNotAllowedError) as exc_info:
                    await bound.add_cookies(
                        [
                            NewCookie(
                                name="bad",
                                value="1",
                                domain="other.test",
                                path="/",
                            )
                        ]
                    )
                assert exc_info.value.code == "domain_not_allowed"

                await run.finish()
            finally:
                await collie.close()
