"""Runs every extracted Python docs sample for Collie against a local Proving ground."""

from __future__ import annotations

from pathlib import Path
from typing import TYPE_CHECKING

import pytest
from goodfetch_test_support.docs_samples import (
    DOCS_ORIGIN_PLACEHOLDER,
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
    write_runner_count,
)

if TYPE_CHECKING:
    from collections.abc import Iterator, Mapping

    from goodfetch_test_support.environment import TestEnv
    from goodfetch_test_support.proving_ground import ProvingGround

pytestmark = pytest.mark.xdist_group("docs-samples-collie")

REPO_ROOT = Path(__file__).resolve().parents[5]
MANIFEST_DIR = REPO_ROOT / "target" / "docs-samples"
MANIFEST_PATH = MANIFEST_DIR / "manifest.json"
SAMPLES_FILTER = read_samples_filter_from_env()
ALL_SAMPLES: list[DocsSample] = (
    read_manifest(MANIFEST_PATH) if MANIFEST_PATH.exists() else []
)
SAMPLES: list[DocsSample] = filter_samples(
    select_samples(ALL_SAMPLES, runner="pytest", product="collie", check="run"),
    SAMPLES_FILTER,
)
STATIC_SAMPLES: list[DocsSample] = filter_samples(
    select_samples(ALL_SAMPLES, runner="pytest", product="collie", check="static"),
    SAMPLES_FILTER,
)
if SAMPLES_FILTER is not None and not SAMPLES and not STATIC_SAMPLES:
    msg = (
        "GOODFETCH_DOCS_SAMPLES_FILTER matched 0 Collie Python docs samples "
        f"(manifest={MANIFEST_PATH})"
    )
    raise RuntimeError(msg)


@pytest.fixture
def proving_ground_seed() -> int | None:
    """Starts the local Proving ground for Collie docs samples."""
    return 1


@pytest.fixture
def with_browser() -> bool:
    """Provides the browser cache and Proving ground resolve configuration."""
    return True


@pytest.fixture(scope="module", autouse=True)
def executed_samples() -> Iterator[set[str]]:
    """Counts executed Collie Python docs samples and writes the runner report."""
    executed: set[str] = set()
    yield executed
    if SAMPLES_FILTER is None and MANIFEST_PATH.exists():
        write_runner_count(
            docs_samples_counts_dir(REPO_ROOT) / "pytest-collie.json",
            runner="pytest",
            product="collie",
            count=len(executed),
            run_id=active_docs_samples_run_id(),
        )


def test_collie_python_docs_sample_fixture_against_proving_ground(
    test_env: TestEnv,
    proving_ground: ProvingGround,
    env: Mapping[str, str],
) -> None:
    """Fixture sample passes against real Proving ground and fails when mutated."""
    origin = proving_ground_docs_origin(proving_ground.address)
    fixture_dir = Path(test_env.folder).resolve() / "fixture"
    fixture_dir.mkdir(parents=True, exist_ok=True)
    sample_path = fixture_dir / "collie_fixture.py"
    sample_path.write_text(
        "\n".join(
            [
                "from goodfetch_collie import Collie",
                "",
                'if __name__ == "__main__":',
                "    with Collie.connect() as collie:",
                "        run = collie.start()",
                "        page = run.new_page()",
                f'        page.goto("{DOCS_ORIGIN_PLACEHOLDER}/")',
                '        title = str(page.evaluate("() => document.title"))',
                "        run.finish()",
                '    assert title != "", "expected non-empty Proving ground title"',
                "    print(title)",
                "",
            ]
        ),
        encoding="utf-8",
    )
    result = run_python_sample(
        sample_path,
        origin=origin,
        work_dir=fixture_dir / "work-pass",
        cwd=REPO_ROOT,
        env=dict(env),
    )
    assert result.stdout.strip() != ""

    sample_path.write_text(
        "\n".join(
            [
                "from goodfetch_collie import Collie",
                "",
                'if __name__ == "__main__":',
                "    with Collie.connect() as collie:",
                "        run = collie.start()",
                "        page = run.new_page()",
                f'        page.goto("{DOCS_ORIGIN_PLACEHOLDER}/")',
                '        title = str(page.evaluate("() => document.title"))',
                "        run.finish()",
                '    assert title == "impossible-mutated-title"',
                "",
            ]
        ),
        encoding="utf-8",
    )
    with pytest.raises(RuntimeError, match="failed"):
        run_python_sample(
            sample_path,
            origin=origin,
            work_dir=fixture_dir / "work-fail",
            cwd=REPO_ROOT,
            env=dict(env),
        )


@pytest.mark.parametrize(
    "sample",
    SAMPLES,
    ids=[f"{entry.page}:{entry.line}" for entry in SAMPLES],
)
def test_collie_python_docs_sample(
    sample: DocsSample,
    test_env: TestEnv,
    proving_ground: ProvingGround,
    env: Mapping[str, str],
    executed_samples: set[str],
) -> None:
    """Runs one extracted Collie Python docs sample against the local Proving ground."""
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


@pytest.mark.parametrize(
    "sample",
    STATIC_SAMPLES,
    ids=[f"{entry.page}:{entry.line}" for entry in STATIC_SAMPLES],
)
def test_collie_python_docs_sample_static(
    sample: DocsSample,
    executed_samples: set[str],
) -> None:
    """Syntax-checks and lints one Collie Python `no_run` / static docs sample."""
    assert sample.file is not None
    source_path = MANIFEST_DIR / sample.file
    compile(source_path.read_text(encoding="utf-8"), str(source_path), "exec")
    lint_python_samples([source_path], cwd=REPO_ROOT)
    executed_samples.add(f"{sample.page}:{sample.line}")
