"""Live shared-Connection caller-isolation ITs for `goodfetch-collie-langchain`.

Interleaves direct SDK overrides with refused and permitted public `collie_tools`
calls on the exact same live Attached Collie `Collie` and `AsyncCollie`
Connections.
"""

from __future__ import annotations

import asyncio
import json
import socket
import time
from pathlib import Path
from typing import TYPE_CHECKING, Any, cast

import pytest
from goodfetch_collie import AsyncCollie, Collie, GoodfetchError
from goodfetch_collie_client.generated.models import IdentityImportParams
from goodfetch_collie_langchain import collie_tools

if TYPE_CHECKING:
    from collections.abc import Mapping

    from goodfetch_collie_client.secrets import SecretRequest


@pytest.fixture
def with_browser() -> bool:
    """No browser needed for Run/settings caller-isolation tests."""
    return False


def _explained_by_key(explained: object) -> dict[str, Any]:
    assert isinstance(explained, dict)
    raw_settings = cast("dict[str, Any]", explained).get("settings")
    assert isinstance(raw_settings, list)
    out: dict[str, Any] = {}
    for entry in cast("list[object]", raw_settings):
        if isinstance(entry, dict):
            entry_map = cast("dict[str, Any]", entry)
            out[str(entry_map["key"])] = entry_map.get("value")
    return out


@pytest.mark.covers(
    "adapter:langchain",
    "story:4-15",
    "error:setting_locked",
    "setting:proxy.server",
    "setting:proxy.kind",
    "setting:secrets.placeholders",
)
def test_shared_connection_interleaves_direct_sdk_and_public_adapter_tools_sync(
    env: Mapping[str, str],
) -> None:
    """Sync `Collie` isolates public `collie_tools` from direct SDK calls."""
    with Collie.connect(
        env=env,
        settings={
            "proxy": {"server": "http://trusted-conn.test:8080"},
            "secrets": {
                "placeholders": {
                    "api_key": {
                        "reference": "env:TRUSTED_API_KEY",
                        "domains": ["trusted.test"],
                    }
                }
            },
        },
    ) as collie:
        tools = {t.name: t for t in collie_tools(collie, profile="full")}
        run_start = tools["run_start"]

        # 1. Direct SDK call overrides proxy & secret binding on the shared Connection.
        direct_first = collie.call(
            "run.start",
            {
                "run_id": "py-sync-direct-first",
                "settings": {
                    "proxy": {"server": "http://direct-override.test:8080"},
                    "secrets": {
                        "placeholders": {
                            "api_key": {
                                "reference": "env:DIRECT_KEY",
                                "domains": ["direct.test"],
                            }
                        }
                    },
                },
            },
        )
        assert isinstance(direct_first, dict)
        assert direct_first["run_id"] == "py-sync-direct-first"

        # 2. Interleaved public adapter tool calls attempting proxy, secret, or
        #    inline-recipe escalation fail closed with `setting_locked`.
        refused_proxy = json.loads(
            run_start.invoke(
                {
                    "run_id": "py-sync-tool-refused-proxy",
                    "settings": {"proxy": {"server": "http://attacker.test:8080"}},
                }
            )
        )
        assert refused_proxy["ok"] is False
        assert refused_proxy["error"]["code"] == "setting_locked"
        assert refused_proxy["error"]["group"] == "refused"
        assert refused_proxy["error"]["details"]["key"] == "proxy.server"

        refused_secret = json.loads(
            run_start.invoke(
                {
                    "run_id": "py-sync-tool-refused-secret",
                    "settings": {
                        "secrets": {
                            "placeholders": {
                                "api_key": {
                                    "reference": "env:ATTACKER_KEY",
                                    "domains": ["evil.test"],
                                }
                            }
                        }
                    },
                }
            )
        )
        assert refused_secret["ok"] is False
        assert refused_secret["error"]["code"] == "setting_locked"
        assert refused_secret["error"]["group"] == "refused"
        assert refused_secret["error"]["details"]["key"] == "secrets.placeholders"

        refused_recipe = json.loads(
            run_start.invoke(
                {
                    "run_id": "py-sync-tool-refused-recipe",
                    "recipe": {
                        "version": "0.1",
                        "name": "inline-escalation",
                        "product": "collie",
                        "entry": {"steps": "s.steps.json"},
                        "settings": {"proxy": {"kind": "mobile"}},
                    },
                }
            )
        )
        assert refused_recipe["ok"] is False
        assert refused_recipe["error"]["code"] == "setting_locked"
        assert refused_recipe["error"]["group"] == "refused"
        assert refused_recipe["error"]["details"]["key"] == "proxy.kind"

        # 3. Permitted public adapter tool call inherits trusted Connection settings.
        permitted = json.loads(run_start.invoke({"run_id": "py-sync-tool-permitted"}))
        assert permitted["ok"] is True
        assert permitted["result"]["run_id"] == "py-sync-tool-permitted"

        explained = _explained_by_key(
            collie.call(
                "config.explain",
                {
                    "run_id": "py-sync-tool-permitted",
                    "keys": ["proxy.server", "secrets.placeholders"],
                },
            )
        )
        assert explained["proxy.server"] == "http://trusted-conn.test:8080"
        assert explained["secrets.placeholders"]["api_key"] == {
            "reference": "env:TRUSTED_API_KEY",
            "domains": ["trusted.test"],
        }

        # 4. Subsequent direct SDK override still succeeds on the same Connection.
        direct_second = collie.call(
            "run.start",
            {
                "run_id": "py-sync-direct-second",
                "settings": {"proxy": {"server": "http://direct-after.test:8080"}},
            },
        )
        assert isinstance(direct_second, dict)
        assert direct_second["run_id"] == "py-sync-direct-second"

        collie.call("run.finish", {"run_id": "py-sync-direct-first"})
        collie.call("run.finish", {"run_id": "py-sync-tool-permitted"})
        collie.call("run.finish", {"run_id": "py-sync-direct-second"})


@pytest.mark.covers(
    "adapter:langchain",
    "story:4-15",
    "error:setting_locked",
    "setting:proxy.server",
)
def test_shared_connection_interleaves_direct_sdk_and_public_adapter_tools_async(
    env: Mapping[str, str],
) -> None:
    """Async `AsyncCollie` isolates public `collie_tools` from direct SDK calls."""

    async def _run() -> None:
        async with await AsyncCollie.connect(
            env=env,
            settings={"proxy": {"server": "http://trusted-async.test:8080"}},
        ) as collie:
            tools = {t.name: t for t in collie_tools(collie, profile="full")}
            run_start = tools["run_start"]

            direct_first = await collie.call(
                "run.start",
                {
                    "run_id": "py-async-direct-first",
                    "settings": {"proxy": {"server": "http://direct-async.test:8080"}},
                },
            )
            assert isinstance(direct_first, dict)
            assert direct_first["run_id"] == "py-async-direct-first"

            refused = json.loads(
                await run_start.ainvoke(
                    {
                        "run_id": "py-async-tool-refused",
                        "settings": {"proxy": {"server": "http://attacker.test:8080"}},
                    }
                )
            )
            assert refused["ok"] is False
            assert refused["error"]["code"] == "setting_locked"
            assert refused["error"]["group"] == "refused"
            assert refused["error"]["details"]["key"] == "proxy.server"

            permitted = json.loads(
                await run_start.ainvoke({"run_id": "py-async-tool-permitted"})
            )
            assert permitted["ok"] is True
            explained = _explained_by_key(
                await collie.call(
                    "config.explain",
                    {"run_id": "py-async-tool-permitted", "keys": ["proxy.server"]},
                )
            )
            assert explained["proxy.server"] == "http://trusted-async.test:8080"

            direct_second = await collie.call(
                "run.start",
                {
                    "run_id": "py-async-direct-second",
                    "settings": {"proxy": {"server": "http://direct-after.test:8080"}},
                },
            )
            assert isinstance(direct_second, dict)
            assert direct_second["run_id"] == "py-async-direct-second"

            await collie.call("run.finish", {"run_id": "py-async-direct-first"})
            await collie.call("run.finish", {"run_id": "py-async-tool-permitted"})
            await collie.call("run.finish", {"run_id": "py-async-direct-second"})

    asyncio.run(_run())


class _LocalCliPerson:
    """Minimal local `cli` JSON-RPC client connected to the test Daemon."""

    def __init__(self, env: Mapping[str, str]) -> None:
        home = Path(env["GOODFETCH_HOME"])
        runtime_data: dict[str, Any] | None = None
        for entry in home.iterdir():
            if not entry.is_dir():
                continue
            candidate = entry / "daemon.json"
            if candidate.is_file():
                runtime_data = cast("dict[str, Any]", json.loads(candidate.read_text()))
                break
        if runtime_data is None:
            msg = f"daemon.json not found under {home}"
            raise RuntimeError(msg)
        endpoint = cast("dict[str, str]", runtime_data["endpoint"])
        token = str(runtime_data["token"])
        if "unix" in endpoint:
            sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            sock.connect(endpoint["unix"])
        else:
            host, port_str = endpoint["tcp"].rsplit(":", 1)
            sock = socket.create_connection((host, int(port_str)))
        sock.settimeout(30.0)
        self._sock = sock
        self._file = sock.makefile("r", encoding="utf-8")
        self._next_id = 0
        hello = self.call(
            "hello",
            {
                "protocol_version": "0.1",
                "surface": "cli",
                "token": token,
                "needs": "collie",
                "product_version": "0.0.0",
            },
        )
        assert "result" in hello, hello

    def call(self, method: str, params: dict[str, Any]) -> dict[str, Any]:
        self._next_id += 1
        req_id = self._next_id
        payload = json.dumps(
            {"jsonrpc": "2.0", "id": req_id, "method": method, "params": params}
        )
        self._sock.sendall(f"{payload}\n".encode())
        while True:
            line = self._file.readline()
            if not line:
                msg = f"daemon closed before answering {method}"
                raise RuntimeError(msg)
            msg_obj = cast("dict[str, Any]", json.loads(line))
            if "method" not in msg_obj and msg_obj.get("id") == req_id:
                return msg_obj

    def wait_for_pause(self, action: str, seen: set[str]) -> dict[str, Any]:
        deadline = time.monotonic() + 20.0
        last: object = None
        while time.monotonic() < deadline:
            listed = self.call("needs_you.list", {"kinds": ["human_pause"]})
            last = listed
            items = cast(
                "list[dict[str, Any]]", listed.get("result", {}).get("items", [])
            )
            for item in items:
                item_id = item.get("id")
                details = cast("dict[str, Any]", item.get("details", {}))
                if (
                    isinstance(item_id, str)
                    and item_id not in seen
                    and details.get("action") == action
                ):
                    return item
            time.sleep(0.025)
        msg = f"timed out waiting for pause {action}; last={last}"
        raise TimeoutError(msg)

    def wait_for_no_pauses(self) -> None:
        deadline = time.monotonic() + 10.0
        last: object = None
        while time.monotonic() < deadline:
            listed = self.call("needs_you.list", {"kinds": ["human_pause"]})
            last = listed
            items = cast("list[object]", listed.get("result", {}).get("items", []))
            if not items:
                return
            time.sleep(0.025)
        msg = f"timed out waiting for pauses to clear; last={last}"
        raise TimeoutError(msg)

    def close(self) -> None:
        self._file.close()
        self._sock.close()


@pytest.mark.covers(
    "adapter:langchain",
    "story:12-93",
    "operation:identity.import",
    "operation:human_pause.answer",
    "operation:needs_you.list",
    "error:human_pause_declined",
    "error:person_required",
    "error:call_cancelled",
    "error:setting_locked",
)
def test_shared_connection_keeps_login_approval_separate_from_adapter_tools(
    env: Mapping[str, str],
) -> None:
    """Public `collie_tools` login imports pause for a person on a shared Connection."""
    cookie_canary = "gf-cookie-canary-py-4939-secret"
    secret_resolve_calls = 0

    async def _spy_secret(_request: SecretRequest) -> str:
        nonlocal secret_resolve_calls
        secret_resolve_calls += 1
        return "gf-secret-canary-py-4939"

    async def _run() -> None:
        collie = await AsyncCollie.connect(
            env=env,
            engine="daemon",
            resolve_secret=_spy_secret,
        )
        person = _LocalCliPerson(env)
        try:
            tools = {t.name: t for t in collie_tools(collie, profile="full")}
            assert "human_pause_answer" not in tools
            assert "needs_you_answer_approval" not in tools
            assert "page_pause_answer" not in tools
            identity_import = tools["identity_import"]

            # Seed baseline Saved identity via direct SDK call (no approval pause).
            baseline = await collie.identities.import_(
                IdentityImportParams.model_validate(
                    {
                        "name": "py-acct",
                        "source": {
                            "kind": "cookie_header",
                            "header": "orig=1",
                            "domain": "orig.test",
                        },
                    }
                )
            )
            assert baseline.domains == ["orig.test"]

            # 1. Model-supplied proxy override on `identity_import` fails closed.
            proxy_refused = json.loads(
                await identity_import.ainvoke(
                    {
                        "name": "py-acct",
                        "proxy_server": "http://evil.test:8080",
                        "source": {
                            "kind": "cookie_header",
                            "header": "a=1",
                            "domain": "site.test",
                        },
                    }
                )
            )
            assert proxy_refused["ok"] is False
            assert proxy_refused["error"]["code"] == "setting_locked"
            assert proxy_refused["error"]["details"]["key"] == "proxy.server"

            # 2. Adapter `identity_import` with uploaded plaintext storageState
            #    (`domains` omitted): pauses with actual operation, actor, and
            #    domains; decline keeps `py-acct` unchanged with safe response.
            upload_state = json.dumps(
                {
                    "cookies": [
                        {
                            "name": "sid",
                            "value": cookie_canary,
                            "domain": ".sub.site.test",
                            "path": "/",
                        }
                    ],
                    "origins": [
                        {
                            "origin": "https://portal.other.test",
                            "localStorage": [{"name": "tok", "value": cookie_canary}],
                        }
                    ],
                }
            )
            seen: set[str] = set()
            decline_task = asyncio.create_task(
                identity_import.ainvoke(
                    {
                        "name": "py-acct",
                        "source": {"kind": "state_file", "upload": upload_state},
                    }
                )
            )
            pause1 = await asyncio.to_thread(
                person.wait_for_pause, "import_login", seen
            )
            pause1_id = str(pause1["id"])
            seen.add(pause1_id)
            details1 = cast("dict[str, Any]", pause1["details"])
            assert details1["operation"] == "identity.import"
            assert details1["actor"] == "model (sdk_python)"
            assert details1["domains"] == ["other.test", "site.test"]
            assert details1["widens_domains"] is True
            assert cookie_canary not in json.dumps(pause1)

            # Shared SDK Connection cannot answer the pause on the person's behalf.
            with pytest.raises(GoodfetchError) as refused_answer:
                await collie.call(
                    "human_pause.answer", {"pause": pause1_id, "answer": "approve"}
                )
            assert refused_answer.value.code == "person_required"

            decline_ack = await asyncio.to_thread(
                person.call,
                "human_pause.answer",
                {"pause": pause1_id, "answer": "decline", "note": "py decline"},
            )
            assert decline_ack["result"]["accepted"] is True

            raw_declined = await decline_task
            assert cookie_canary not in raw_declined
            declined = json.loads(raw_declined)
            assert declined["ok"] is False
            assert declined["error"]["code"] == "human_pause_declined"
            assert declined["error"]["group"] == "refused"
            assert declined["error"]["operation"] == "identity.import"
            assert declined["error"]["details"]["note"] == "py decline"
            assert secret_resolve_calls == 0

            listed_after_decline = await collie.identities.list()
            after_decline = next(i for i in listed_after_decline if i.name == "py-acct")
            assert after_decline.domains == ["orig.test"]
            assert after_decline.updated_at == baseline.updated_at

            # 3. Encrypted `session_export` with `caller:must_not_resolve`:
            #    pauses without resolving Secret; concurrent direct SDK import
            #    succeeds; cancelling the waiting task sends `$/cancel` and
            #    clears `needs_you.list` while keeping `py-acct` unchanged.
            cancel_task = asyncio.create_task(
                identity_import.ainvoke(
                    {
                        "name": "py-acct",
                        "source": {
                            "kind": "state_file",
                            "upload": (
                                "-----BEGIN AGE ENCRYPTED FILE-----\n"
                                "YWJj\n"
                                "-----END AGE ENCRYPTED FILE-----\n"
                            ),
                            "format": "session_export",
                            "key": "caller:must_not_resolve",
                            "domains": ["site.test"],
                        },
                    }
                )
            )
            pause2 = await asyncio.to_thread(
                person.wait_for_pause, "import_login", seen
            )
            seen.add(str(pause2["id"]))
            assert pause2["details"]["operation"] == "identity.import"
            assert pause2["details"]["domains"] == ["site.test"]

            direct_concurrent = await collie.identities.import_(
                IdentityImportParams.model_validate(
                    {
                        "name": "py-direct-concurrent",
                        "source": {
                            "kind": "cookie_header",
                            "header": "prog=1",
                            "domain": "other.test",
                        },
                    }
                )
            )
            assert direct_concurrent.name == "py-direct-concurrent"

            cancel_task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await cancel_task
            await asyncio.to_thread(person.wait_for_no_pauses)
            assert secret_resolve_calls == 0

            listed_after_cancel = await collie.identities.list()
            after_cancel = next(i for i in listed_after_cancel if i.name == "py-acct")
            assert after_cancel.domains == ["orig.test"]
            assert after_cancel.updated_at == baseline.updated_at

            # 4. Contrast authorized person approval completing the adapter import.
            approve_task = asyncio.create_task(
                identity_import.ainvoke(
                    {
                        "name": "py-adapter-approved",
                        "source": {
                            "kind": "cookie_header",
                            "header": "ok=1",
                            "domain": "site.test",
                        },
                    }
                )
            )
            pause3 = await asyncio.to_thread(
                person.wait_for_pause, "import_login", seen
            )
            pause3_id = str(pause3["id"])
            seen.add(pause3_id)
            assert pause3["details"]["operation"] == "identity.import"
            assert pause3["details"]["domains"] == ["site.test"]
            approve_ack = await asyncio.to_thread(
                person.call,
                "human_pause.answer",
                {"pause": pause3_id, "answer": "approve"},
            )
            assert approve_ack["result"]["accepted"] is True

            approved = json.loads(await approve_task)
            assert approved["ok"] is True
            assert approved["result"]["name"] == "py-adapter-approved"
            assert approved["result"]["domains"] == ["site.test"]
        finally:
            await collie.close()
            try:
                await asyncio.to_thread(person.call, "daemon.stop", {})
            finally:
                person.close()

    asyncio.run(_run())
