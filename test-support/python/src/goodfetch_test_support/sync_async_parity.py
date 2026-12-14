"""Shared AST parity checks for hand-written async/sync SDK twin classes (CH-23).

Every `Async<Name>` / `<Name>` class pair in a Python SDK package is checked
for:
1. Surface and decorator parity (`@property`, `@classmethod`, `@staticmethod`),
   with exact-match allowlists so stale exceptions fail immediately.
2. Parameter signature parity: positional/keyword layout, varargs, default
   values, and normalized parameter/return type annotations.
3. Zero duplicated multiline (`>= 2` statements) non-async method bodies (pure
   transformations belong in shared `_*_core.py` helpers), with exact-match
   allowlists for stacklevel-sensitive entries (ADR 0030).
4. Exact-match tracking of deferred abbreviated sync docstrings referencing
   `Async<Name>` (case-insensitive, allowing optional `()`).
"""

from __future__ import annotations

import ast
import copy
import re
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from pathlib import Path

_TRACKED_DECORATORS: frozenset[str] = frozenset(
    {"property", "classmethod", "staticmethod"}
)
_STUB_PATTERN = re.compile(
    r"\b(?:as|what)\s+`Async[A-Za-z0-9_.]+(?:\(\))?`",
    re.IGNORECASE,
)


def twin_pairs(package_src: Path) -> list[tuple[Path, ast.ClassDef, ast.ClassDef]]:
    """Returns every hand-written `(path, AsyncClass, SyncClass)` pair."""
    pairs: list[tuple[Path, ast.ClassDef, ast.ClassDef]] = []
    for path in sorted(package_src.rglob("*.py")):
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


def _decorator_kind(fn: ast.FunctionDef | ast.AsyncFunctionDef) -> tuple[str, ...]:
    """Returns tracked decorators (`property`, `classmethod`, `staticmethod`)."""
    found: list[str] = []
    for dec in fn.decorator_list:
        rendered = ast.unparse(dec)
        if rendered in _TRACKED_DECORATORS:
            found.append(rendered)
    return tuple(found)


def _flatten_bitor(node: ast.expr) -> list[ast.expr]:
    if isinstance(node, ast.BinOp) and isinstance(node.op, ast.BitOr):
        return [*_flatten_bitor(node.left), *_flatten_bitor(node.right)]
    return [node]


class _AnnotationNormalizer(ast.NodeTransformer):
    """Normalizes sync-vs-async type idioms without erasing real type differences."""

    def visit_Subscript(self, node: ast.Subscript) -> ast.AST:
        self.generic_visit(node)
        if isinstance(node.value, ast.Name) and node.value.id == "Awaitable":
            return node.slice
        return node

    def visit_Name(self, node: ast.Name) -> ast.AST:
        if node.id == "ReadSequence":
            return ast.copy_location(ast.Name(id="Sequence", ctx=node.ctx), node)
        if len(node.id) > 5 and node.id.startswith("Async") and node.id[5].isupper():
            return ast.copy_location(ast.Name(id=node.id[5:], ctx=node.ctx), node)
        return node

    def visit_BinOp(self, node: ast.BinOp) -> ast.AST:
        self.generic_visit(node)
        if not isinstance(node.op, ast.BitOr):
            return node
        arms = _flatten_bitor(node)
        seen: set[str] = set()
        unique: list[ast.expr] = []
        for arm in arms:
            key = ast.unparse(arm)
            if key not in seen:
                seen.add(key)
                unique.append(arm)
        result = unique[0]
        for arm in unique[1:]:
            result = ast.BinOp(left=result, op=ast.BitOr(), right=arm)
        return ast.copy_location(result, node)


def _normalize_annotation(node: ast.expr | None) -> str | None:
    if node is None:
        return None
    cloned = copy.deepcopy(node)
    normalized = _AnnotationNormalizer().visit(cloned)
    ast.fix_missing_locations(normalized)
    return ast.unparse(normalized)


def _signature_shape(
    fn: ast.FunctionDef | ast.AsyncFunctionDef,
) -> tuple[
    list[str],
    list[str],
    str | None,
    list[str],
    str | None,
    list[str],
    list[str | None],
    list[str | None],
    str | None,
    str | None,
]:
    args = fn.args
    all_params = (*args.posonlyargs, *args.args, *args.kwonlyargs)
    return (
        [arg.arg for arg in args.posonlyargs],
        [arg.arg for arg in args.args],
        args.vararg.arg if args.vararg else None,
        [arg.arg for arg in args.kwonlyargs],
        args.kwarg.arg if args.kwarg else None,
        [ast.unparse(default) for default in args.defaults],
        [
            ast.unparse(default) if default is not None else None
            for default in args.kw_defaults
        ],
        [_normalize_annotation(arg.annotation) for arg in all_params],
        _normalize_annotation(args.vararg.annotation) if args.vararg else None,
        _normalize_annotation(args.kwarg.annotation) if args.kwarg else None,
    )


def _body_without_docstring(
    fn: ast.FunctionDef | ast.AsyncFunctionDef,
) -> list[ast.stmt]:
    body = fn.body
    if (
        body
        and isinstance(body[0], ast.Expr)
        and isinstance(body[0].value, ast.Constant)
        and isinstance(body[0].value.value, str)
    ):
        return body[1:]
    return body


def assert_twin_surface_parity(
    package_src: Path,
    *,
    allowed_async_only: frozenset[tuple[str, str]] = frozenset(),
    allowed_sync_only: frozenset[tuple[str, str]] = frozenset(),
) -> None:
    """Asserts every twin pair shares identical public names and decorator kinds."""
    pairs = twin_pairs(package_src)
    assert pairs, f"no Async*/sync twin pairs found under {package_src}"

    actual_async_only: set[tuple[str, str]] = set()
    actual_sync_only: set[tuple[str, str]] = set()
    decorator_mismatches: list[str] = []

    for path, async_cls, sync_cls in pairs:
        rel = path.relative_to(package_src)
        async_methods = _public_methods(async_cls)
        sync_methods = _public_methods(sync_cls)

        for name in set(async_methods) - set(sync_methods):
            actual_async_only.add((async_cls.name, name))
        for name in set(sync_methods) - set(async_methods):
            actual_sync_only.add((sync_cls.name, name))

        for name in sorted(set(async_methods) & set(sync_methods)):
            async_kind = _decorator_kind(async_methods[name])
            sync_kind = _decorator_kind(sync_methods[name])
            if async_kind != sync_kind:
                decorator_mismatches.append(
                    f"{rel} {sync_cls.name}.{name}: async={async_kind} sync={sync_kind}"
                )

    assert actual_async_only == allowed_async_only, (
        "Async-only surface drift (update twins or remove stale allowlist entries):\n"
        f"  unexpected: {sorted(actual_async_only - allowed_async_only)}\n"
        f"  stale:      {sorted(allowed_async_only - actual_async_only)}"
    )
    assert actual_sync_only == allowed_sync_only, (
        "Sync-only surface drift (update twins or remove stale allowlist entries):\n"
        f"  unexpected: {sorted(actual_sync_only - allowed_sync_only)}\n"
        f"  stale:      {sorted(allowed_sync_only - actual_sync_only)}"
    )
    assert not decorator_mismatches, (
        "Sync/async decorator drift (`@property`/`@classmethod`/`@staticmethod`):\n"
        + "\n".join(decorator_mismatches)
    )


def assert_twin_signature_parity(
    package_src: Path,
    *,
    allowed_return_annotation_pairs: frozenset[tuple[str, str]] = frozenset(),
) -> None:
    """Asserts every shared twin method matches layout, defaults, and annotations."""
    mismatches: list[str] = []
    actual_return_exceptions: set[tuple[str, str]] = set()

    for path, async_cls, sync_cls in twin_pairs(package_src):
        rel = path.relative_to(package_src)
        async_methods = _public_methods(async_cls)
        sync_methods = _public_methods(sync_cls)
        for name in sorted(set(async_methods) & set(sync_methods)):
            async_fn = async_methods[name]
            sync_fn = sync_methods[name]
            async_sig = _signature_shape(async_fn)
            sync_sig = _signature_shape(sync_fn)
            if async_sig != sync_sig:
                mismatches.append(
                    f"{rel} {sync_cls.name}.{name} signature/annotation drift:\n"
                    f"  async: {async_sig}\n"
                    f"  sync:  {sync_sig}"
                )
            async_ret = _normalize_annotation(async_fn.returns)
            sync_ret = _normalize_annotation(sync_fn.returns)
            if async_ret != sync_ret:
                key = (sync_cls.name, name)
                if key in allowed_return_annotation_pairs:
                    actual_return_exceptions.add(key)
                else:
                    mismatches.append(
                        f"{rel} {sync_cls.name}.{name} return annotation drift:\n"
                        f"  async: {async_ret}\n"
                        f"  sync:  {sync_ret}"
                    )

    stale_return = allowed_return_annotation_pairs - actual_return_exceptions
    assert not stale_return, (
        f"Stale allowed_return_annotation_pairs entries: {sorted(stale_return)}"
    )
    assert not mismatches, "Sync/async signature parity failures:\n" + "\n".join(
        mismatches
    )


def assert_no_duplicated_non_async_bodies(
    package_src: Path,
    *,
    allowed_shared_non_async_bodies: frozenset[tuple[str, str]] = frozenset(),
) -> None:
    """Asserts pure multiline non-async twin bodies are extracted into `_*_core.py`."""
    actual_duplicates: set[tuple[str, str]] = set()
    details: dict[tuple[str, str], str] = {}

    for path, async_cls, sync_cls in twin_pairs(package_src):
        rel = path.relative_to(package_src)
        async_methods = _public_methods(async_cls)
        sync_methods = _public_methods(sync_cls)
        for name in sorted(set(async_methods) & set(sync_methods)):
            async_fn = async_methods[name]
            sync_fn = sync_methods[name]
            if not (
                isinstance(async_fn, ast.FunctionDef)
                and isinstance(sync_fn, ast.FunctionDef)
            ):
                continue
            async_body = _body_without_docstring(async_fn)
            sync_body = _body_without_docstring(sync_fn)
            if len(async_body) < 2:
                continue
            if [ast.dump(stmt) for stmt in async_body] == [
                ast.dump(stmt) for stmt in sync_body
            ]:
                key = (async_cls.name, name)
                actual_duplicates.add(key)
                details[key] = (
                    f"{rel} {async_cls.name}.{name} / {sync_cls.name}.{name} "
                    f"({len(async_body)} statements)"
                )

    unexpected = actual_duplicates - allowed_shared_non_async_bodies
    stale = allowed_shared_non_async_bodies - actual_duplicates
    assert not unexpected, (
        "Identical multiline non-async twin bodies belong in `_*_core.py`:\n"
        + "\n".join(details[key] for key in sorted(unexpected))
    )
    assert not stale, f"Stale allowed_shared_non_async_bodies entries: {sorted(stale)}"


def assert_docstring_stubs_exact(
    package_src: Path,
    *,
    deferred_docstring_stubs: frozenset[tuple[str, str, str]] = frozenset(),
) -> None:
    """Asserts sync twin docstrings match the exact deferred stub allowlist."""
    missing_docstrings: list[str] = []
    actual_stubs: set[tuple[str, str, str]] = set()

    for path, async_cls, sync_cls in twin_pairs(package_src):
        rel = path.relative_to(package_src).as_posix()
        async_methods = _public_methods(async_cls)
        sync_methods = _public_methods(sync_cls)
        for name in sorted(set(async_methods) & set(sync_methods)):
            async_doc = ast.get_docstring(async_methods[name])
            sync_doc = ast.get_docstring(sync_methods[name])
            if async_doc and not sync_doc:
                missing_docstrings.append(f"{rel} {sync_cls.name}.{name}")
                continue
            if sync_doc and _STUB_PATTERN.search(sync_doc):
                actual_stubs.add((rel, sync_cls.name, name))

    assert not missing_docstrings, (
        "Sync twins missing docstrings present on async twins:\n"
        + "\n".join(missing_docstrings)
    )
    assert actual_stubs == deferred_docstring_stubs, (
        "Sync docstring stub mismatch (fix new stubs or prune stale entries):\n"
        f"  unexpected: {sorted(actual_stubs - deferred_docstring_stubs)}\n"
        f"  stale:      {sorted(deferred_docstring_stubs - actual_stubs)}"
    )
