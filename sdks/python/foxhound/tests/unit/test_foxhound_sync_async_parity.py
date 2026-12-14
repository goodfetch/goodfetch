"""AST parity checks across hand-written async and sync twin classes (CH-23).

Verifies that every `Async<Name>` / `<Name>` class pair in
`goodfetch_foxhound` maintains:
1. Identical public method and property surfaces.
2. Identical parameter signatures (names, positional/keyword layout, varargs,
   and default positions).
3. Zero duplicated multiline non-async method bodies (pure transformations
   belong in shared `_*_core.py` helpers).
4. Complete docstrings without abbreviated `"as Async<Name>... does/says"`
   stubs on disjoint modules.
"""

from __future__ import annotations

import ast
import re
from pathlib import Path

PACKAGE_SRC = Path(__file__).resolve().parents[2] / "src" / "goodfetch_foxhound"

# Sync docstrings in P6a/C1b-owned files (`crawl_run.py`, `foxhound.py`,
# `testing.py`) that still delegate to `"as Async<Name>..."` stubs; tracked as
# an upper bound so no new stub can be introduced anywhere.
DEFERRED_P6A_DOCSTRING_STUBS: frozenset[tuple[str, str, str]] = frozenset(
    {
        ("crawl_run.py", "CrawlRun", "add_seed"),
        ("crawl_run.py", "CrawlRun", "add_seeds"),
        ("crawl_run.py", "CrawlRun", "export"),
        ("crawl_run.py", "CrawlRun", "failed_requests"),
        ("crawl_run.py", "CrawlRun", "outcomes"),
        ("crawl_run.py", "CrawlRun", "progress"),
        ("crawl_run.py", "CrawlRun", "records"),
        ("crawl_run.py", "CrawlRun", "rejected_records"),
        ("crawl_run.py", "CrawlRun", "report"),
        ("crawl_run.py", "CrawlRun", "retry_failed"),
        ("crawl_run.py", "CrawlRun", "stop"),
        ("foxhound.py", "Foxhound", "call"),
        ("foxhound.py", "Foxhound", "explain_settings"),
        ("foxhound.py", "Foxhound", "identities"),
        ("foxhound.py", "Foxhound", "open_crawl_run"),
        ("foxhound.py", "Foxhound", "open_run"),
        ("foxhound.py", "Foxhound", "schedules"),
        ("foxhound.py", "Foxhound", "start"),
        ("foxhound.py", "Foxhound", "start_catalog_run"),
        ("foxhound.py", "Foxhound", "start_code_free"),
        ("foxhound.py", "Foxhound", "start_crawl"),
        ("foxhound.py", "Foxhound", "start_recipe"),
        ("testing.py", "TestEngine", "start"),
    }
)

_STUB_PATTERN = re.compile(r"\bas `Async[A-Za-z0-9_.]+`")


def _twin_pairs() -> list[tuple[Path, ast.ClassDef, ast.ClassDef]]:
    """Returns every hand-written `(path, AsyncClass, SyncClass)` pair."""
    pairs: list[tuple[Path, ast.ClassDef, ast.ClassDef]] = []
    for path in sorted(PACKAGE_SRC.rglob("*.py")):
        if "generated" in path.parts:
            continue
        tree = ast.parse(path.read_text(encoding="utf-8"), filename=str(path))
        classes = {
            node.name: node for node in tree.body if isinstance(node, ast.ClassDef)
        }
        for name, async_cls in classes.items():
            if name.startswith("Async") and name[5:] in classes:
                pairs.append((path, async_cls, classes[name[5:]]))
    return pairs


def _public_methods(
    cls: ast.ClassDef,
) -> dict[str, ast.FunctionDef | ast.AsyncFunctionDef]:
    """Returns the last definition of each public method/property on `cls`."""
    methods: dict[str, ast.FunctionDef | ast.AsyncFunctionDef] = {}
    for node in cls.body:
        if isinstance(node, ast.FunctionDef | ast.AsyncFunctionDef) and (
            not node.name.startswith("_")
        ):
            methods[node.name] = node
    return methods


def _signature_shape(
    fn: ast.FunctionDef | ast.AsyncFunctionDef,
) -> tuple[
    list[str],
    list[str],
    str | None,
    list[str],
    str | None,
    int,
    list[bool],
]:
    args = fn.args
    return (
        [arg.arg for arg in args.posonlyargs],
        [arg.arg for arg in args.args],
        args.vararg.arg if args.vararg else None,
        [arg.arg for arg in args.kwonlyargs],
        args.kwarg.arg if args.kwarg else None,
        len(args.defaults),
        [default is not None for default in args.kw_defaults],
    )


def _body_without_docstring(
    fn: ast.FunctionDef | ast.AsyncFunctionDef,
) -> list[ast.stmt]:
    body = list(fn.body)
    if (
        body
        and isinstance(body[0], ast.Expr)
        and isinstance(body[0].value, ast.Constant)
        and isinstance(body[0].value.value, str)
    ):
        body = body[1:]
    if (
        len(body) == 1
        and isinstance(body[0], ast.Expr)
        and isinstance(body[0].value, ast.Constant)
        and body[0].value.value is Ellipsis
    ):
        return []
    return body


def test_sync_async_public_surface_parity() -> None:
    """Every async/sync twin pair exposes the same public methods and properties."""
    pairs = _twin_pairs()
    assert len(pairs) >= 10

    drifts: list[str] = []
    for path, async_cls, sync_cls in pairs:
        async_methods = _public_methods(async_cls)
        sync_methods = _public_methods(sync_cls)
        rel = path.relative_to(PACKAGE_SRC)

        drifts.extend(
            f"{rel}: {async_cls.name}.{name} missing on {sync_cls.name}"
            for name in sorted(set(async_methods) - set(sync_methods))
        )
        drifts.extend(
            f"{rel}: {sync_cls.name}.{name} missing on {async_cls.name}"
            for name in sorted(set(sync_methods) - set(async_methods))
        )

    assert not drifts, "Sync/async surface drift:\n" + "\n".join(drifts)


def test_sync_async_signature_parity() -> None:
    """Paired public methods on async and sync twins share identical signatures."""
    mismatches: list[str] = []
    for path, async_cls, sync_cls in _twin_pairs():
        async_methods = _public_methods(async_cls)
        sync_methods = _public_methods(sync_cls)
        rel = path.relative_to(PACKAGE_SRC)

        for name in sorted(set(async_methods) & set(sync_methods)):
            async_sig = _signature_shape(async_methods[name])
            sync_sig = _signature_shape(sync_methods[name])
            if async_sig != sync_sig:
                mismatches.append(
                    f"{rel}: {async_cls.name}.{name} {async_sig} != "
                    f"{sync_cls.name}.{name} {sync_sig}"
                )

    assert not mismatches, "Sync/async signature drift:\n" + "\n".join(mismatches)


def test_sync_async_no_multiline_identical_non_async_bodies() -> None:
    """Non-async methods on twins delegate multiline pure logic to core helpers."""
    duplicates: list[str] = []
    for path, async_cls, sync_cls in _twin_pairs():
        async_methods = _public_methods(async_cls)
        sync_methods = _public_methods(sync_cls)
        rel = path.relative_to(PACKAGE_SRC)

        for name in sorted(set(async_methods) & set(sync_methods)):
            async_fn = async_methods[name]
            sync_fn = sync_methods[name]
            if isinstance(async_fn, ast.AsyncFunctionDef) or isinstance(
                sync_fn, ast.AsyncFunctionDef
            ):
                continue
            async_body = _body_without_docstring(async_fn)
            sync_body = _body_without_docstring(sync_fn)
            if len(async_body) >= 2 and [ast.dump(s) for s in async_body] == [
                ast.dump(s) for s in sync_body
            ]:
                duplicates.append(
                    f"{rel}: {async_cls.name}.{name} / {sync_cls.name}.{name} "
                    f"duplicate {len(async_body)} statements"
                )

    assert not duplicates, (
        "Extract duplicated multiline pure logic into a shared `_*_core.py` helper:\n"
        + "\n".join(duplicates)
    )


def test_sync_async_docstring_parity() -> None:
    """Paired public methods carry complete docstrings without abbreviated stubs."""
    missing: list[str] = []
    unexpected_stubs: list[str] = []

    for path, async_cls, sync_cls in _twin_pairs():
        async_methods = _public_methods(async_cls)
        sync_methods = _public_methods(sync_cls)
        rel = path.relative_to(PACKAGE_SRC).as_posix()

        for name in sorted(set(async_methods) & set(sync_methods)):
            async_doc = ast.get_docstring(async_methods[name]) or ""
            sync_doc = ast.get_docstring(sync_methods[name]) or ""
            if not async_doc.strip():
                missing.append(f"{rel}: {async_cls.name}.{name}")
            if not sync_doc.strip():
                missing.append(f"{rel}: {sync_cls.name}.{name}")
            if (
                _STUB_PATTERN.search(sync_doc)
                and (rel, sync_cls.name, name) not in DEFERRED_P6A_DOCSTRING_STUBS
            ):
                unexpected_stubs.append(f"{rel}: {sync_cls.name}.{name}")

    assert not missing, "Missing docstrings:\n" + "\n".join(missing)
    assert not unexpected_stubs, (
        "Abbreviated sync docstring stubs (align with async twin):\n"
        + "\n".join(unexpected_stubs)
    )
