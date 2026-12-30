"""Live view grants on an Attached engine and surface refusal checks (issue 1314).

Verifies ADRs 0031, 0072, 0092, 0099 and 0149 in Python:
- `session.grant_live_view(mode, ttl, origins=[...])` on an Attached engine
  auto-starts the Daemon its link needs, takes `timedelta` for `ttl`, returns
  a UTC-aware `datetime` for `expires_at` and a secret-free WebSocket `url`.
- `session.revoke_live_view(grant.id)` accepts both `LiveViewGrantId` directly
  and raw `str`, ending the grant idempotently.
- Top-level `goodfetch_collie` exports all `LiveViewGrant*` models and errors.
- Generated MCP and adapter tool registries exclude `session.grant_live_view`
  and `session.revoke_live_view`.
"""

from __future__ import annotations

import json
import subprocess
from datetime import UTC, datetime, timedelta
from typing import TYPE_CHECKING, cast

import goodfetch_collie
import pytest
from goodfetch_collie import (
    AsyncCollie,
    Collie,
    LiveViewGrant,
    LiveViewGrantId,
    LiveViewGrantInvalidDetails,
    LiveViewGrantInvalidError,
    LiveViewGrantMode,
    LiveViewGrantRefusalReason,
    LiveViewGrantRevoked,
)
from goodfetch_collie_client.generated.mcp_tools import (
    COLLIE_MCP_PROFILES,
    COLLIE_MCP_TOOLS,
    KEPT_OFF_OPERATIONS,
)

if TYPE_CHECKING:
    from collections.abc import Mapping
    from pathlib import Path

    from goodfetch_test_support import TestEnv

LIVE_VIEW_GRANT_OPS = (
    "session.grant_live_view",
    "session.revoke_live_view",
)

COVERS_ALL = pytest.mark.covers(
    "story:11-95",
    "operation:session.grant_live_view",
    "operation:session.revoke_live_view",
)

EXPORTED_GRANT_MODELS: tuple[tuple[str, object], ...] = (
    ("LiveViewGrant", LiveViewGrant),
    ("LiveViewGrantId", LiveViewGrantId),
    ("LiveViewGrantInvalidDetails", LiveViewGrantInvalidDetails),
    ("LiveViewGrantInvalidError", LiveViewGrantInvalidError),
    ("LiveViewGrantMode", LiveViewGrantMode),
    ("LiveViewGrantRefusalReason", LiveViewGrantRefusalReason),
    ("LiveViewGrantRevoked", LiveViewGrantRevoked),
)


def _read_daemon_token(runtime_file: Path) -> str:
    data = cast("dict[str, object]", json.loads(runtime_file.read_text("utf-8")))
    token = data.get("token")
    assert isinstance(token, str) and token
    return token


def _stop_auto_started_daemon(env: Mapping[str, str]) -> None:
    executable = env.get("GOODFETCH_COLLIE_ENGINE_PATH")
    if not executable:
        return
    subprocess.run(
        [executable, "daemon", "stop"],
        env=dict(env),
        check=False,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        timeout=15.0,
    )


def _assert_secret_free_grant(
    grant: LiveViewGrant,
    *,
    before: datetime,
    daemon_token: str,
) -> None:
    assert isinstance(grant, LiveViewGrant)
    assert isinstance(grant.id, LiveViewGrantId)
    assert grant.id.root
    assert grant.token
    assert isinstance(grant.expires_at, datetime)
    assert grant.expires_at.tzinfo is not None
    assert grant.expires_at.utcoffset() == timedelta(0)
    assert grant.expires_at > before
    assert grant.url.startswith("ws://")
    assert grant.url.endswith("/live-view")
    assert grant.token not in grant.url
    assert daemon_token not in grant.url
    assert "?" not in grant.url
    assert "#" not in grant.url


@COVERS_ALL
def test_generated_mcp_and_adapter_registries_exclude_live_view_grants() -> None:
    """Generated MCP/adapter registries exclude both Live view grant operations."""
    for name, value in EXPORTED_GRANT_MODELS:
        assert getattr(goodfetch_collie, name) is value
    for op in LIVE_VIEW_GRANT_OPS:
        assert op in KEPT_OFF_OPERATIONS
    projected_ops = {spec.operation for spec in COLLIE_MCP_TOOLS.values()}
    for op in LIVE_VIEW_GRANT_OPS:
        assert op not in projected_ops
    for tool_names in COLLIE_MCP_PROFILES.values():
        for tool_name in tool_names:
            assert COLLIE_MCP_TOOLS[tool_name].operation not in LIVE_VIEW_GRANT_OPS


class TestLiveViewGrantsOnAttachedEngine:
    """Live view grant auto-start and revocation on a real Attached engine."""

    @pytest.fixture
    def with_browser(self) -> bool:
        """Use the pre-installed browser cache in this test's home."""
        return True

    @COVERS_ALL
    @pytest.mark.anyio
    async def test_async_attached_grant_auto_starts_daemon_and_revokes(
        self,
        env: Mapping[str, str],
        test_env: TestEnv,
    ) -> None:
        """Async `grant_live_view` auto-starts the Daemon and revokes via `grant.id`."""
        major_dir = test_env.home / "0.0"
        runtime_file = major_dir / "daemon.json"
        with (major_dir / "configuration.toml").open("a", encoding="utf-8") as cfg:
            cfg.write("\ndaemon.idle_timeout = 60000\n")
        before = datetime.now(tz=UTC)

        try:
            assert not runtime_file.exists()
            collie = await AsyncCollie.connect(engine="attached", env=env)
            try:
                run = await collie.start()
                page = await run.new_page()
                session = page.session

                grant = await session.grant_live_view(
                    "control",
                    timedelta(seconds=60),
                    origins=["http://127.0.0.1:4321"],
                )
                assert runtime_file.exists()
                daemon_token = _read_daemon_token(runtime_file)
                _assert_secret_free_grant(
                    grant, before=before, daemon_token=daemon_token
                )

                first_revoke = await session.revoke_live_view(grant.id)
                assert isinstance(first_revoke, LiveViewGrantRevoked)
                assert first_revoke.id == grant.id
                assert first_revoke.revoked is True

                second_revoke = await session.revoke_live_view(grant.id.root)
                assert second_revoke.id == grant.id
                assert second_revoke.revoked is False

                await run.finish()
            finally:
                await collie.close()
        finally:
            _stop_auto_started_daemon(env)

    @COVERS_ALL
    def test_sync_attached_grant_auto_starts_daemon_and_revokes(
        self,
        env: Mapping[str, str],
        test_env: TestEnv,
    ) -> None:
        """Sync `grant_live_view` auto-starts the Daemon and revokes via `grant.id`."""
        major_dir = test_env.home / "0.0"
        runtime_file = major_dir / "daemon.json"
        with (major_dir / "configuration.toml").open("a", encoding="utf-8") as cfg:
            cfg.write("\ndaemon.idle_timeout = 60000\n")
        before = datetime.now(tz=UTC)

        try:
            assert not runtime_file.exists()
            with Collie.connect(engine="attached", env=env) as collie:
                run = collie.start()
                page = run.new_page()
                session = page.session

                grant = session.grant_live_view(
                    "view",
                    timedelta(seconds=30),
                    origins=["http://127.0.0.1:4321"],
                )
                assert runtime_file.exists()
                daemon_token = _read_daemon_token(runtime_file)
                _assert_secret_free_grant(
                    grant, before=before, daemon_token=daemon_token
                )

                first_revoke = session.revoke_live_view(grant.id)
                assert isinstance(first_revoke, LiveViewGrantRevoked)
                assert first_revoke.id == grant.id
                assert first_revoke.revoked is True

                second_revoke = session.revoke_live_view(grant.id.root)
                assert second_revoke.revoked is False

                run.finish()
        finally:
            _stop_auto_started_daemon(env)
