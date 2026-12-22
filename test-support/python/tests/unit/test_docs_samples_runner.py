"""Unit tests for the Python docs-samples runner (ADR 0068, ADR 0097)."""

from __future__ import annotations

import json
import os
import threading
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

import pytest
from goodfetch_test_support.docs_samples import (
    DOCS_ONLINE_ORIGIN,
    DOCS_ORIGIN_PLACEHOLDER,
    lint_python_samples,
    materialize_sample,
    read_manifest,
    run_python_sample,
    select_samples,
    typecheck_foxhound_samples,
    write_runner_count,
)

REPO_ROOT = Path(__file__).resolve().parents[4]


def _start_local_origin(body: bytes) -> tuple[HTTPServer, str, list[str]]:
    hits: list[str] = []

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            hits.append(self.path)
            self.send_response(200)
            self.send_header("Content-Type", "text/plain")
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, format: str, *args: object) -> None:
            del format, args

    server = HTTPServer(("127.0.0.1", 0), Handler)
    port = server.server_address[1]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, f"http://127.0.0.1:{port}", hits


def test_python_docs_sample_runs_against_local_origin_and_fails_on_changed_output(
    tmp_path: Path,
) -> None:
    """Fixture Python sample passes against local origin and fails when mutated."""
    server, origin, hits = _start_local_origin(b"hello-proving-ground")
    try:
        manifest_dir = tmp_path / "docs-samples"
        sample_rel = "python/collie/docs/fixture/line_1.py"
        sample_path = manifest_dir / sample_rel
        sample_path.parent.mkdir(parents=True, exist_ok=True)
        url_expr = f'"{DOCS_ORIGIN_PLACEHOLDER}/catalog"'
        sample_path.write_text(
            "\n".join(
                [
                    "import urllib.request",
                    "",
                    'if __name__ == "__main__":',
                    f"    with urllib.request.urlopen({url_expr}) as resp:",
                    '        body = resp.read().decode("utf-8")',
                    '    assert body == "hello-proving-ground", f"unexpected {body!r}"',
                    "    print(body)",
                    "",
                ]
            ),
            encoding="utf-8",
        )
        manifest_path = manifest_dir / "manifest.json"
        manifest_path.write_text(
            json.dumps(
                {
                    "samples": [
                        {
                            "page": "docs/fixture.md",
                            "rendering": "collie",
                            "line": 1,
                            "language": "python",
                            "markers": [],
                            "runner": "pytest",
                            "product": "collie",
                            "check": "run",
                            "file": sample_rel,
                            "origin": [4],
                        }
                    ]
                }
            ),
            encoding="utf-8",
        )

        samples = read_manifest(manifest_path)
        selected = select_samples(
            samples, runner="pytest", product="collie", check="run"
        )
        assert len(selected) == 1

        lint_python_samples([sample_path], cwd=REPO_ROOT)
        result = run_python_sample(
            sample_path,
            origin=origin,
            work_dir=tmp_path / "work",
            cwd=REPO_ROOT,
        )
        assert result.stdout.strip() == "hello-proving-ground"
        assert hits == ["/catalog"]

        count_path = tmp_path / "counts" / "pytest-collie.json"
        write_runner_count(
            count_path,
            runner="pytest",
            product="collie",
            count=len(selected),
            run_id="gate-test-run",
        )
        assert json.loads(count_path.read_text(encoding="utf-8")) == {
            "runner": "pytest",
            "product": "collie",
            "count": 1,
            "run_id": "gate-test-run",
        }

        sample_path.write_text(
            "\n".join(
                [
                    "import urllib.request",
                    "",
                    'if __name__ == "__main__":',
                    f"    with urllib.request.urlopen({url_expr}) as resp:",
                    '        body = resp.read().decode("utf-8")',
                    '    assert body == "wrong-expected-output"',
                    "",
                ]
            ),
            encoding="utf-8",
        )
        with pytest.raises(RuntimeError, match=r"AssertionError|failed"):
            run_python_sample(
                sample_path,
                origin=origin,
                work_dir=tmp_path / "work-fail",
                cwd=REPO_ROOT,
            )
    finally:
        server.shutdown()
        server.server_close()


def test_python_runner_strips_ambient_goodfetch_env_and_omits_docs_origin(
    tmp_path: Path,
) -> None:
    """Ambient GOODFETCH_* vars are stripped and GOODFETCH_DOCS_ORIGIN is never set."""
    sample_path = tmp_path / "check_env.py"
    sample_path.write_text(
        "\n".join(
            [
                "import json",
                "import os",
                "",
                'if __name__ == "__main__":',
                "    gf = {",
                "        k: v",
                "        for k, v in os.environ.items()",
                '        if k.startswith("GOODFETCH_")',
                "    }",
                "    print(json.dumps(gf, sort_keys=True))",
                "",
            ]
        ),
        encoding="utf-8",
    )
    previous = os.environ.get("GOODFETCH_AMBIENT_LEAK")
    os.environ["GOODFETCH_AMBIENT_LEAK"] = "should-not-leak"
    try:
        result = run_python_sample(
            sample_path,
            origin="http://127.0.0.1:43210",
            work_dir=tmp_path / "work",
            cwd=REPO_ROOT,
            env={"GOODFETCH_HOME": str(tmp_path / "home")},
        )
    finally:
        if previous is None:
            os.environ.pop("GOODFETCH_AMBIENT_LEAK", None)
        else:
            os.environ["GOODFETCH_AMBIENT_LEAK"] = previous

    seen = json.loads(result.stdout)
    assert seen == {"GOODFETCH_HOME": str(tmp_path / "home")}


def test_python_runner_preserves_host_path_when_override_is_empty(
    tmp_path: Path,
) -> None:
    """An empty `PATH` in `env` keeps the host's `PATH`; a non-empty one overrides."""
    host_path = os.environ.get("PATH", "")
    assert host_path

    sample_path = tmp_path / "check_path.py"
    sample_path.write_text(
        "\n".join(
            [
                "import json",
                "import os",
                "",
                'if __name__ == "__main__":',
                '    print(json.dumps(os.environ.get("PATH", "")))',
                "",
            ]
        ),
        encoding="utf-8",
    )

    preserved = run_python_sample(
        sample_path,
        origin="http://127.0.0.1:43210",
        work_dir=tmp_path / "work-empty-path",
        cwd=REPO_ROOT,
        env={"PATH": ""},
    )
    assert json.loads(preserved.stdout) == host_path

    custom_path = str(tmp_path / "custom-bin")
    overridden = run_python_sample(
        sample_path,
        origin="http://127.0.0.1:43210",
        work_dir=tmp_path / "work-custom-path",
        cwd=REPO_ROOT,
        env={"PATH": custom_path},
    )
    assert json.loads(overridden.stdout) == custom_path


def test_python_pytest_snippet_runs_without_clobbering_reports(
    tmp_path: Path,
) -> None:
    """Pytest snippets execute real assertions and never overwrite JUnit/case logs."""
    sentinel_dir = tmp_path / "repo"
    junit_path = sentinel_dir / "target" / "junit" / "pytest.xml"
    case_log_path = sentinel_dir / "target" / "case-logs" / "pytest.jsonl"
    junit_path.parent.mkdir(parents=True, exist_ok=True)
    case_log_path.parent.mkdir(parents=True, exist_ok=True)
    junit_path.write_text("outer-junit-sentinel", encoding="utf-8")
    case_log_path.write_text("outer-case-log-sentinel", encoding="utf-8")

    sample_path = tmp_path / "test_snippet.py"
    sample_path.write_text(
        "\n".join(
            [
                "def test_ok() -> None:",
                f'    assert "{DOCS_ORIGIN_PLACEHOLDER}".startswith("http://127.0.0.1:")',
                "",
            ]
        ),
        encoding="utf-8",
    )
    run_python_sample(
        sample_path,
        origin="http://127.0.0.1:43210",
        work_dir=tmp_path / "work-pass",
        cwd=sentinel_dir,
    )
    assert junit_path.read_text(encoding="utf-8") == "outer-junit-sentinel"
    assert case_log_path.read_text(encoding="utf-8") == "outer-case-log-sentinel"

    sample_path.write_text(
        "def test_fail() -> None:\n    assert False, 'mutated'\n",
        encoding="utf-8",
    )
    with pytest.raises(RuntimeError, match="failed"):
        run_python_sample(
            sample_path,
            origin="http://127.0.0.1:43210",
            work_dir=tmp_path / "work-fail",
            cwd=sentinel_dir,
        )


def test_python_pytest_snippet_with_line_filename_runs_via_symlinked_work_dir(
    tmp_path: Path,
) -> None:
    """Non-`test_*` snippets (`line_36.py`) collect via non-canonical work_dir."""
    sentinel_dir = tmp_path / "repo"
    sentinel_dir.mkdir()
    sample_path = tmp_path / "line_36.py"
    sample_path.write_text(
        "\n".join(
            [
                "def test_extracted_snippet() -> None:",
                f'    assert "{DOCS_ORIGIN_PLACEHOLDER}".startswith("http://127.0.0.1:")',
                "",
            ]
        ),
        encoding="utf-8",
    )
    real_work = tmp_path / "real-work"
    real_work.mkdir()
    work_dir = tmp_path / "alias-work"
    try:
        work_dir.symlink_to(real_work, target_is_directory=True)
    except OSError:
        work_dir = real_work

    result = run_python_sample(
        sample_path,
        origin="http://127.0.0.1:43210",
        work_dir=work_dir,
        cwd=sentinel_dir,
    )
    assert "1 passed" in result.stdout


def test_materialize_sample_refuses_online_origin(tmp_path: Path) -> None:
    """Materializing a sample that still references the online origin raises."""
    bad = tmp_path / "online.py"
    bad.write_text(f'URL = "{DOCS_ONLINE_ORIGIN}/catalog"\n', encoding="utf-8")
    with pytest.raises(ValueError, match="online origin"):
        materialize_sample(bad, tmp_path / "out.py", "http://127.0.0.1:1")


def test_foxhound_static_check_passes_valid_import_and_fails_wrong_import(
    tmp_path: Path,
) -> None:
    """Foxhound static check passes valid imports and fails wrong imports."""
    good = tmp_path / "good_foxhound.py"
    good.write_text(
        "from goodfetch_foxhound import Foxhound\n\n_ = Foxhound\n",
        encoding="utf-8",
    )
    lint_python_samples([good], cwd=REPO_ROOT)
    typecheck_foxhound_samples([good], cwd=REPO_ROOT)

    bad = tmp_path / "bad_foxhound.py"
    bad.write_text(
        "from goodfetch_foxhound import NotOnFoxhound\n\n_ = NotOnFoxhound\n",
        encoding="utf-8",
    )
    with pytest.raises(RuntimeError, match="pyright failed"):
        typecheck_foxhound_samples([bad], cwd=REPO_ROOT)
