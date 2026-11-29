"""Unit tests for the Python docs-samples runner (ADR 0068, ADR 0097)."""

from __future__ import annotations

import json
import threading
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

import pytest
from goodfetch_test_support.docs_samples import (
    DOCS_ORIGIN_PLACEHOLDER,
    lint_python_samples,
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
            count_path, runner="pytest", product="collie", count=len(selected)
        )
        assert json.loads(count_path.read_text(encoding="utf-8")) == {
            "runner": "pytest",
            "product": "collie",
            "count": 1,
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
