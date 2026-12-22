"""Runs Foxhound Python docs samples and static-checks Foxhound renderings."""

from __future__ import annotations

from pathlib import Path
from typing import TYPE_CHECKING

import pytest
from goodfetch_test_support import WORKSPACE
from goodfetch_test_support.docs_samples import (
    DocsSample,
    active_docs_samples_run_id,
    docs_samples_counts_dir,
    filter_samples,
    lint_python_samples,
    proving_ground_docs_origin,
    read_manifest,
    read_samples_filter_from_env,
    run_python_sample,
    select_samples,
    typecheck_foxhound_samples,
    write_runner_count,
)
from goodfetch_test_support.environment import Product

if TYPE_CHECKING:
    from collections.abc import Iterator, Mapping

    from goodfetch_test_support.environment import TestEnv
    from goodfetch_test_support.proving_ground import ProvingGround

pytestmark = pytest.mark.xdist_group("docs-samples-foxhound")

REPO_ROOT = WORKSPACE
MANIFEST_DIR = REPO_ROOT / "target" / "docs-samples"
MANIFEST_PATH = MANIFEST_DIR / "manifest.json"
SAMPLES_FILTER = read_samples_filter_from_env()
ALL_SAMPLES: list[DocsSample] = (
    read_manifest(MANIFEST_PATH) if MANIFEST_PATH.exists() else []
)
RUN_SAMPLES: list[DocsSample] = filter_samples(
    select_samples(ALL_SAMPLES, runner="pytest", product="foxhound", check="run"),
    SAMPLES_FILTER,
)
STATIC_SAMPLES: list[DocsSample] = filter_samples(
    select_samples(ALL_SAMPLES, runner="pytest", product="foxhound", check="static"),
    SAMPLES_FILTER,
)
if SAMPLES_FILTER is not None and not RUN_SAMPLES and not STATIC_SAMPLES:
    msg = (
        "GOODFETCH_DOCS_SAMPLES_FILTER matched 0 Foxhound Python docs samples "
        f"(manifest={MANIFEST_PATH})"
    )
    raise RuntimeError(msg)


@pytest.fixture
def product() -> Product:
    """Runs Foxhound's executable for Foxhound docs samples."""
    return Product.FOXHOUND


@pytest.fixture
def proving_ground_seed() -> int | None:
    """Starts the local Proving ground for Foxhound docs samples."""
    return 1


@pytest.fixture
def with_browser() -> bool:
    """Provides the browser cache and Proving ground resolve configuration."""
    return True


@pytest.fixture(scope="module", autouse=True)
def executed_samples() -> Iterator[set[str]]:
    """Counts executed Foxhound Python docs samples and writes the runner report."""
    executed: set[str] = set()
    yield executed
    if SAMPLES_FILTER is None and MANIFEST_PATH.exists():
        write_runner_count(
            docs_samples_counts_dir(REPO_ROOT) / "pytest-foxhound.json",
            runner="pytest",
            product="foxhound",
            count=len(executed),
            run_id=active_docs_samples_run_id(),
        )


@pytest.mark.parametrize(
    "sample",
    RUN_SAMPLES,
    ids=[f"{entry.page}:{entry.line}" for entry in RUN_SAMPLES],
)
def test_foxhound_python_docs_sample(
    sample: DocsSample,
    test_env: TestEnv,
    proving_ground: ProvingGround,
    env: Mapping[str, str],
    executed_samples: set[str],
) -> None:
    """Runs one extracted Foxhound Python docs sample against the Proving ground."""
    assert sample.file is not None
    source_path = MANIFEST_DIR / sample.file
    lint_python_samples([source_path], cwd=REPO_ROOT)
    origin = proving_ground_docs_origin(proving_ground.address)
    run_python_sample(
        source_path,
        origin=origin,
        work_dir=Path(test_env.folder).resolve() / f"sample-{sample.line}",
        cwd=REPO_ROOT,
        env=dict(env),
    )
    executed_samples.add(f"{sample.page}:{sample.line}")


def test_foxhound_static_python_docs_samples(
    executed_samples: set[str],
) -> None:
    """Syntax-checks, lints, and type-checks Foxhound static renderings."""
    static_paths = [
        MANIFEST_DIR / entry.file for entry in STATIC_SAMPLES if entry.file is not None
    ]
    for path in static_paths:
        compile(path.read_text(encoding="utf-8"), str(path), "exec")
    lint_python_samples(static_paths, cwd=REPO_ROOT)
    typecheck_foxhound_samples(static_paths, cwd=REPO_ROOT)
    for entry in STATIC_SAMPLES:
        executed_samples.add(f"{entry.page}:{entry.line}")


@pytest.mark.parametrize(
    "sample",
    STATIC_SAMPLES,
    ids=[f"{entry.page}:{entry.line}" for entry in STATIC_SAMPLES],
)
def test_foxhound_python_docs_sample_static(
    sample: DocsSample,
    executed_samples: set[str],
) -> None:
    """Syntax-checks and lints one Foxhound Python `no_run` / static docs sample."""
    assert sample.file is not None
    source_path = MANIFEST_DIR / sample.file
    compile(source_path.read_text(encoding="utf-8"), str(source_path), "exec")
    lint_python_samples([source_path], cwd=REPO_ROOT)
    executed_samples.add(f"{sample.page}:{sample.line}")
