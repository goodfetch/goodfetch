"""J-131, save, list, export, import and delete a Saved identity.

"Save, list, export, import and delete a Saved identity without leaking a
Secret canary", on the `sdk-python` surface (ADRs 0056, 0063, 0078 and 0092;
issue 1311). Rust's `tests/it/journeys/j131.rs` and TypeScript's
`tests/journeys/J-131.test.ts` are its twins.
"""

from __future__ import annotations

import logging
import tempfile
from pathlib import Path
from typing import TYPE_CHECKING, cast

import anyio.to_thread
import pytest
from goodfetch_collie import AsyncCollie, SavedIdentityNotFoundError
from goodfetch_collie_client.generated.models import (
    IdentityExportParams,
    IdentityImportParams,
    SessionSource,
    SessionSource2,
    StateFileFormat,
)
from goodfetch_test_support import JourneyRun, journey

if TYPE_CHECKING:
    from collections.abc import Mapping, Sequence

    from goodfetch_collie_client.generated.settings import RunSettings

IDENTITY_NAME = "j131-portal"
REIMPORTED_NAME = "j131-portal-reimported"
PASSPHRASE_ENV = "J131_EXPORT_PASSPHRASE"
PASSPHRASE_REF = "env:J131_EXPORT_PASSPHRASE"
LOGIN_CANARY = "gf-j131-py-cookie-canary-9a8b7c"
PASSPHRASE_CANARY = "gf-j131-py-passphrase-canary-4d5e6f"
SET_COOKIE_FN = (
    "({ tok }) => { "
    "document.cookie = 'j131_sid=' + tok + '; Path=/; Max-Age=86400; SameSite=Lax'; "
    "localStorage.setItem('j131_ls', tok); "
    "return true; "
    "}"
)


class _LogCollector(logging.Handler):
    """Collects formatted log messages emitted during the Journey."""

    def __init__(self) -> None:
        super().__init__()
        self.lines: list[str] = []

    def emit(self, record: logging.LogRecord) -> None:
        self.lines.append(self.format(record))


def _cookie_header(observations: Mapping[str, object], target: str) -> str | None:
    requests = cast("Sequence[Mapping[str, object]]", observations["requests"])
    for request in requests:
        if request.get("host") == "scope.test" and request.get("target") == target:
            headers = cast("Sequence[Sequence[str]]", request.get("headers", ()))
            for name, value in headers:
                if name.lower() == "cookie":
                    return value
    return None


def _leaked_paths(home_str: str, canaries: tuple[str, ...]) -> list[str]:
    # Skip `<home>/browsers` (Playwright's Chrome for Testing cached by
    # `@journey(..., browser=True)`) so the canary scan checks every data
    # file Goodfetch wrote without reading 500+ MB of browser binaries.
    home = Path(home_str)
    browsers_dir = home / "browsers"
    leaked: list[str] = []
    encoded = tuple(canary.encode("utf-8") for canary in canaries)
    stack = [home]
    while stack:
        current = stack.pop()
        if current == browsers_dir:
            continue
        for entry in current.iterdir():
            if entry.is_symlink():
                continue
            if entry.is_dir():
                stack.append(entry)
            elif entry.is_file():
                data = entry.read_bytes()
                if any(token in data for token in encoded):
                    leaked.append(str(entry))
    return leaked


@pytest.mark.covers("story:11-93")
@journey("J-131", "sdk-python", browser=True)
async def test_j131(run: JourneyRun) -> None:
    """Save, list, export, delete, and re-import a Saved identity cleanly."""
    proving_ground = run.proving_ground
    assert proving_ground is not None, "J-131 has a Proving ground"
    login_url = proving_ground.url("scope.test", "/storage?mark=j131-login")
    reimported_check_url = proving_ground.url("scope.test", "/?pass=reimported")
    resolve = {host: [address] for host, address in proving_ground.resolve.items()}
    live_site: RunSettings = {
        "network": {"resolve": resolve},
        "egress": {"private_ranges": list(proving_ground.resolve)},
    }

    listed_ok = False
    exported_age_bundle = False
    deleted_and_empty = False
    reimported_cookie_header: str | None = None
    bundle_text = ""
    rendered_surfaces: list[str] = []
    collector = _LogCollector()
    gf_logger = logging.getLogger("goodfetch")
    gf_logger.addHandler(collector)

    collie_env = {**run.env, PASSPHRASE_ENV: PASSPHRASE_CANARY}
    with tempfile.TemporaryDirectory(prefix="gf-j131-py-") as tmp_dir:
        bundle_path = Path(tmp_dir) / "j131-portal.age"
        collie = await AsyncCollie.connect(env=collie_env)
        try:

            async def step_login_save_and_list() -> None:
                nonlocal listed_ok
                first_run = await collie.start(settings=live_site)
                session = await first_run.new_session(source=None)
                page = await session.new_page()
                await page.goto(login_url)
                await page.evaluate(SET_COOKIE_FN, arg={"tok": LOGIN_CANARY})
                saved_name = await session.save_identity(IDENTITY_NAME)
                assert saved_name == IDENTITY_NAME

                listed = await collie.identities.list()
                rendered_surfaces.append(repr(listed))
                listed_ok = (
                    len(listed) == 1
                    and listed[0].name == IDENTITY_NAME
                    and "scope.test" in listed[0].domains
                    and listed[0].cookie_count >= 1
                    and not hasattr(collie.identities, "export_storage_state")
                )
                await first_run.finish()

            async def step_export_and_delete() -> None:
                nonlocal exported_age_bundle, deleted_and_empty, bundle_text
                exported = await collie.identities.export(
                    IdentityExportParams(name=IDENTITY_NAME, passphrase=PASSPHRASE_REF)
                )
                bundle_text = exported.bundle
                rendered_surfaces.append(repr(exported))
                exported_age_bundle = exported.bundle.startswith(
                    "-----BEGIN AGE ENCRYPTED FILE-----"
                )
                bundle_path.write_text(exported.bundle, encoding="utf-8", newline="\n")

                deleted = await collie.identities.delete(IDENTITY_NAME)
                after_delete = await collie.identities.list()
                with pytest.raises(SavedIdentityNotFoundError) as exc_info:
                    await collie.identities.export(
                        IdentityExportParams(
                            name=IDENTITY_NAME, passphrase=PASSPHRASE_REF
                        )
                    )
                rendered_surfaces.append(repr(exc_info.value))
                deleted_and_empty = deleted.deleted and len(after_delete) == 0

            async def step_import_and_verify() -> None:
                nonlocal reimported_cookie_header
                imported = await collie.identities.import_(
                    IdentityImportParams(
                        name=REIMPORTED_NAME,
                        source=SessionSource(
                            SessionSource2(
                                kind="state_file",
                                path=str(bundle_path),
                                format=StateFileFormat.session_export,
                                key=PASSPHRASE_REF,
                            )
                        ),
                    )
                )
                assert imported.name == REIMPORTED_NAME
                rendered_surfaces.append(repr(imported))

                second_run = await collie.start(settings=live_site)
                saved_session = await second_run.new_session(
                    source={"kind": "saved_identity", "name": REIMPORTED_NAME}
                )
                page = await saved_session.new_page()
                await page.goto(reimported_check_url)
                observations = await anyio.to_thread.run_sync(
                    proving_ground.observations
                )
                reimported_cookie_header = _cookie_header(
                    observations, "/?pass=reimported"
                )
                await second_run.finish()

            await run.step(
                "Log in on the Proving ground with a Secret canary cookie, save "
                "the Saved identity, and list it via `identities`",
                step_login_save_and_list,
            )
            await run.step(
                "Export the Saved identity to an `age`-encrypted bundle with a "
                "passphrase Secret reference, delete it, and confirm "
                "`identities.list()` is empty",
                step_export_and_delete,
            )
            await run.step(
                "Import the `age`-encrypted bundle back into `identities`, open a "
                "Session from it on the Proving ground, and check that no Secret "
                "canary leaked",
                step_import_and_verify,
            )

            async def check_lifecycle() -> None:
                assert listed_ok
                assert exported_age_bundle
                assert deleted_and_empty
                assert reimported_cookie_header is not None
                assert LOGIN_CANARY in reimported_cookie_header

            async def check_no_canary_leaks() -> None:
                combined = "\n".join(
                    [bundle_text, *rendered_surfaces, *collector.lines]
                )
                for canary in (LOGIN_CANARY, PASSPHRASE_CANARY):
                    assert canary not in combined
                home_str = run.env.get("GOODFETCH_HOME")
                if home_str is not None:
                    leaked = await anyio.to_thread.run_sync(
                        _leaked_paths, home_str, (LOGIN_CANARY, PASSPHRASE_CANARY)
                    )
                    assert leaked == [], f"canary leaked into {leaked}"

            await run.check(
                "The Saved identity is listed with its metadata, exported as an "
                "`age`-encrypted bundle (never clear-text `storageState`), deleted "
                "cleanly, and re-imported with its login cookie intact",
                check_lifecycle,
            )
            await run.check(
                "No Secret canary appears in the saved identity store, exported "
                "bundle, representations, errors or logs",
                check_no_canary_leaks,
            )
        finally:
            gf_logger.removeHandler(collector)
            await collie.close()
