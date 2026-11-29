"""Saving and managing Saved identities (ADRs 0056, 0078 and 0092; issue 1311).

On an Attached engine and a Daemon playing the Scripted engine's script
(ADR 0069), three ways: async on asyncio, async on Trio and through the sync
`Collie`. `collie.identities` is reached without I/O, exposes `list`,
`import_`, `delete` and `export` (age-encrypted bundle only; no clear-text
`storageState`), `session.save_identity` saves a Session and raises
`session_not_savable` naming `state_file` on a Profile directory Session, and
a model Client's save, import, delete and export wait in a Human pause
(`human_pause_declined`). TypeScript's `identities.test.ts` is its twin.
"""

from __future__ import annotations

from datetime import UTC, datetime
from typing import TYPE_CHECKING

import pytest
from collie_calls import engine_warnings, exit_code, failure, open_collie
from goodfetch_collie import (
    HumanPauseDeclinedError,
    ProgramError,
    RefusedError,
    SessionNotSavableError,
)
from goodfetch_collie_client.generated.models import (
    IdentityExportParams,
    IdentityImportParams,
    SessionSource,
    SessionSource2,
    StateFileFormat,
)
from goodfetch_test_support import (
    ClientCaseRecord,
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

EXPORT_PASSPHRASE_REF = "env:PORTAL_EXPORT_PASS"
CANARY_SENTINEL = "gf-secret-canary-not-on-wire-1311"


def _export_source() -> SessionSource:
    return SessionSource(
        SessionSource2(
            kind="state_file",
            path="/tmp/portal.age",
            format=StateFileFormat.session_export,
            key=EXPORT_PASSPHRASE_REF,
        )
    )


async def _play_identities(
    way: Way,
    env: Mapping[str, str],
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
    *,
    engine: EngineChoice = "auto",
) -> None:
    collie = await open_collie(way, env, engine=engine)

    # Reached without I/O before any call.
    identities_raw = collie.identities
    identities = way.api(identities_raw, identities_raw)

    run = await collie.start()
    fresh = await run.new_session(source=None)
    saved_name = await fresh.save_identity("portal")
    listed = await identities.list()
    exported = await identities.export(
        IdentityExportParams(name="portal", passphrase=EXPORT_PASSPHRASE_REF)
    )
    imported = await identities.import_(
        IdentityImportParams(name="portal-copy", source=_export_source())
    )
    deleted = await identities.delete("portal-copy")

    profile = await run.new_session(
        source={
            "kind": "profile_directory",
            "path": "/tmp/chrome-profile",
            "browser": "chromium",
            "domains": ["scope.test"],
        }
    )
    not_savable = await failure(profile.save_identity("unsavable"))

    model_declines = [
        await failure(fresh.save_identity("model-save")),
        await failure(
            identities.import_(
                IdentityImportParams(name="model-import", source=_export_source())
            )
        ),
        await failure(identities.delete("portal")),
        await failure(
            identities.export(
                IdentityExportParams(name="portal", passphrase=EXPORT_PASSPHRASE_REF)
            )
        ),
    ]

    await run.finish()
    await collie.close()

    with client_case.check(
        "save_identity, identities.list/export/import_/delete succeed, export is"
        " age-encrypted, and no clear-text storageState member exists"
    ):
        assert saved_name == "portal"
        assert len(listed) == 1
        info = listed[0]
        assert info.name == "portal"
        assert info.access_mode == "standard"
        assert info.browser_family == "chromium"
        assert info.domains == ["scope.test"]
        assert info.machine_bound is True
        assert info.proxy_bound is False
        assert info.domain_expiries is not None
        assert len(info.domain_expiries) == 1
        assert info.domain_expiries[0].domain == "scope.test"
        assert info.domain_expiries[0].earliest_expiry == datetime(
            2027, 1, 1, 0, 0, tzinfo=UTC
        )
        assert exported.bundle.startswith("-----BEGIN AGE ENCRYPTED FILE-----")
        assert imported.name == "portal-copy"
        assert imported.source_kind == "state_file"
        assert deleted.name == "portal-copy"
        assert deleted.deleted is True
        assert not hasattr(identities_raw, "export_storage_state")
        assert not hasattr(fresh, "export_storage_state")

    with client_case.check(
        "a Profile directory Session raises SessionNotSavableError naming the"
        " state_file import"
    ):
        assert isinstance(not_savable, SessionNotSavableError)
        assert isinstance(not_savable, ProgramError)
        assert (not_savable.code, not_savable.group, not_savable.retryable) == (
            "session_not_savable",
            "program",
            False,
        )
        assert not_savable.details == {
            "source": "profile_directory",
            "alternative": "state_file",
        }
        assert "state_file" in str(not_savable)

    with client_case.check(
        "a model Client's save, import, delete and export surface"
        " HumanPauseDeclinedError when declined in a Human pause"
    ):
        expected_notes = [
            "save requires approval",
            "import requires approval",
            "delete requires approval",
            "export requires approval",
        ]
        for declined, note in zip(model_declines, expected_notes, strict=True):
            assert isinstance(declined, HumanPauseDeclinedError)
            assert isinstance(declined, RefusedError)
            assert (declined.code, declined.group, declined.retryable) == (
                "human_pause_declined",
                "refused",
                False,
            )
            assert declined.details == {"person": "alice", "note": note}

    with client_case.check(
        "no Secret canary appears in returned metadata, repr, errors or warnings"
    ):
        rendered = f"{listed!r} {exported!r} {not_savable!r} {model_declines!r}"
        assert CANARY_SENTINEL not in rendered
        assert engine_warnings(caplog) == []


@pytest.mark.covers(
    "story:11-93",
    "operation:session.save_identity",
    "operation:identity.list",
    "operation:identity.import",
    "operation:identity.delete",
    "operation:identity.export",
    "error:session_not_savable",
    "error:human_pause_declined",
)
@pytest.mark.client_case(id="identities-save-manage-and-pause", mode="attached")
@three_ways
async def test_identities_save_manage_and_pause_attached(
    way: Way,
    test_env: TestEnv,
    product: ToolProduct,
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """Identities save, manage, session_not_savable and Human pause (attached)."""
    env = scripted_engine_env(
        test_env, product, "sdk-python/run/identities-save-manage-and-pause.json"
    )
    await _play_identities(way, env, client_case, caplog)


@pytest.mark.covers(
    "story:11-93",
    "operation:session.save_identity",
    "operation:identity.list",
    "operation:identity.import",
    "operation:identity.delete",
    "operation:identity.export",
    "error:session_not_savable",
    "error:human_pause_declined",
)
@pytest.mark.client_case(id="identities-save-manage-and-pause", mode="daemon")
@three_ways
async def test_identities_save_manage_and_pause_daemon(
    way: Way,
    test_env: TestEnv,
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """Identities save, manage, session_not_savable and Human pause (daemon)."""
    daemon = start_scripted_daemon(
        test_env,
        "sdk-python/run/identities-save-manage-and-pause-from-a-daemon.json",
        "socket",
    )
    await _play_identities(way, test_env.env, client_case, caplog, engine="daemon")
    code = await exit_code(daemon.wait)
    with client_case.check("the Daemon played its script through"):
        assert code == 0
