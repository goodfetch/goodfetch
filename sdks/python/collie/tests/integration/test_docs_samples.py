"""Runs every extracted Python docs sample for Collie against a local Proving ground."""

from __future__ import annotations

from pathlib import Path
from typing import TYPE_CHECKING

import pytest
from goodfetch_test_support.docs_samples import (
    DocsSample,
    lint_python_samples,
    read_manifest,
    run_python_sample,
    select_samples,
    write_runner_count,
)
from goodfetch_test_support.tools import Tool

if TYPE_CHECKING:
    from goodfetch_test_support.environment import TestEnv
    from goodfetch_test_support.proving_ground import ProvingGround

REPO_ROOT = Path(__file__).resolve().parents[4]
MANIFEST_DIR = REPO_ROOT / "target" / "docs-samples"
MANIFEST_PATH = MANIFEST_DIR / "manifest.json"
SAMPLES: list[DocsSample] = (
    select_samples(
        read_manifest(MANIFEST_PATH), runner="pytest", product="collie", check="run"
    )
    if MANIFEST_PATH.exists()
    else []
)


@pytest.mark.proving_ground(seed=1)
@pytest.mark.parametrize(
    "sample",
    SAMPLES,
    ids=[f"{entry.page}:{entry.line}" for entry in SAMPLES],
)
def test_collie_python_docs_sample(
    sample: DocsSample,
    test_env: TestEnv,
    proving_ground: ProvingGround,
) -> None:
    """Runs one extracted Collie Python docs sample against the local Proving ground."""
    assert sample.file is not None
    source_path = MANIFEST_DIR / sample.file
    lint_python_samples([source_path], cwd=REPO_ROOT)
    origin = f"http://{proving_ground.address}"
    env = dict(test_env.env)
    collie_bin = test_env.tools.paths.get(Tool.COLLIE)
    if collie_bin is not None:
        env["GOODFETCH_COLLIE_ENGINE"] = str(collie_bin)
    run_python_sample(
        source_path,
        origin=origin,
        work_dir=Path(test_env.folder) / f"sample-{sample.line}",
        cwd=REPO_ROOT,
        env=env,
    )


def test_collie_python_docs_samples_count() -> None:
    """Records Collie Python docs-sample count for ``xtask docs-samples check``."""
    if not MANIFEST_PATH.exists():
        return
    write_runner_count(
        MANIFEST_DIR / "counts" / "pytest-collie.json",
        runner="pytest",
        product="collie",
        count=len(SAMPLES),
    )
