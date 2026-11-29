"""Runs Foxhound Python docs samples and static-checks Foxhound renderings."""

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
    typecheck_foxhound_samples,
    write_runner_count,
)
from goodfetch_test_support.tools import Tool

if TYPE_CHECKING:
    from goodfetch_test_support.environment import TestEnv
    from goodfetch_test_support.proving_ground import ProvingGround

REPO_ROOT = Path(__file__).resolve().parents[4]
MANIFEST_DIR = REPO_ROOT / "target" / "docs-samples"
MANIFEST_PATH = MANIFEST_DIR / "manifest.json"
ALL_SAMPLES: list[DocsSample] = (
    read_manifest(MANIFEST_PATH) if MANIFEST_PATH.exists() else []
)
RUN_SAMPLES: list[DocsSample] = select_samples(
    ALL_SAMPLES, runner="pytest", product="foxhound", check="run"
)
STATIC_SAMPLES: list[DocsSample] = select_samples(
    ALL_SAMPLES, runner="pytest", product="foxhound", check="static"
)


@pytest.mark.proving_ground(seed=1)
@pytest.mark.parametrize(
    "sample",
    RUN_SAMPLES,
    ids=[f"{entry.page}:{entry.line}" for entry in RUN_SAMPLES],
)
def test_foxhound_python_docs_sample(
    sample: DocsSample,
    test_env: TestEnv,
    proving_ground: ProvingGround,
) -> None:
    """Runs one extracted Foxhound Python docs sample against the Proving ground."""
    assert sample.file is not None
    source_path = MANIFEST_DIR / sample.file
    lint_python_samples([source_path], cwd=REPO_ROOT)
    origin = f"http://{proving_ground.address}"
    env = dict(test_env.env)
    foxhound_bin = test_env.tools.paths.get(Tool.FOXHOUND)
    if foxhound_bin is not None:
        env["GOODFETCH_FOXHOUND_ENGINE"] = str(foxhound_bin)
    run_python_sample(
        source_path,
        origin=origin,
        work_dir=Path(test_env.folder) / f"sample-{sample.line}",
        cwd=REPO_ROOT,
        env=env,
    )


def test_foxhound_static_python_docs_samples() -> None:
    """Lints and type-checks Foxhound static renderings and writes runner count."""
    static_paths = [
        MANIFEST_DIR / entry.file for entry in STATIC_SAMPLES if entry.file is not None
    ]
    lint_python_samples(static_paths, cwd=REPO_ROOT)
    typecheck_foxhound_samples(static_paths, cwd=REPO_ROOT)
    if MANIFEST_PATH.exists():
        write_runner_count(
            MANIFEST_DIR / "counts" / "pytest-foxhound.json",
            runner="pytest",
            product="foxhound",
            count=len(RUN_SAMPLES),
        )
