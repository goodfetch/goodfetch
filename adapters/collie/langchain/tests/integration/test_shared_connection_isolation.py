"""Live shared-Connection caller-isolation ITs for `goodfetch-collie-langchain`.

Interleaves direct SDK overrides with refused and permitted public `collie_tools`
calls on the exact same live Attached Collie `Collie` and `AsyncCollie`
Connections.
"""

from __future__ import annotations

import asyncio
import json
from typing import TYPE_CHECKING, Any, cast

import pytest
from goodfetch_collie import AsyncCollie, Collie
from goodfetch_collie_langchain import collie_tools

if TYPE_CHECKING:
    from collections.abc import Mapping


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
