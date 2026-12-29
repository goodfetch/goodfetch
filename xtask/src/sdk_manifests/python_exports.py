"""Prints the members the Python packages of an SDK's folder export.

`xtask sdk-exports` runs it on the repository's interpreter with the SDK's
folder, `sdks/python`, and reads the JSON array it prints: one object per
member an entry exports, as `exports.rs`'s `Exported` reads it. It parses
each package's source with `ast` and imports none of it, so reading the SDK
runs none of its code.

A package is each `<folder>/src/<name>/__init__.py` of the SDK's folder; test
code, outside `src`, is never read. An entry is a module of a package whose
dotted path has no `generated` segment and no segment starting with `_`, and
that declares a literal `__all__`: the names a program imports, as PEP 8 and
Griffe take `__all__` to be when a module declares it. Each name of an
entry's `__all__` is a member of `(module)`, and each public member of a
class it names is a member of that name:

- a member is a function, a class, or a name a class body or its
  `__init__`'s `self.<name>` assigns, whose name has no leading `_`;
- a class's members are its own and those of each base the SDK declares, a
  base outside it passed over, so an inherited member is one declaration
  however many classes inherit it;
- a class with no public method is a shape of data, and its fields are not
  members;
- a dunder is the language's own protocol, as `__enter__` is: a line may
  name it and none has to.

A member is generated when the module declaring it has a `generated`
segment, and the language library's when it comes from outside the SDK.
Each carries its docstring, `doc`, and its decorators' names, `markers`,
such as PEP 702's `deprecated`.
An `__all__` declared other than as one list of strings, or naming what
its module neither defines nor imports, fails the read: its message goes
to stderr and the exit code is 1.
"""

from __future__ import annotations

import ast
import json
import re
import sys
from dataclasses import dataclass
from pathlib import Path

GENERATED = "generated"
MODULE = "(module)"
# The longest chain of re-exports a name is followed through.
HOPS = 32
PASCAL_WITH_DIGITS = re.compile(r"^[A-Z][A-Za-z0-9]*[0-9]+$")


class ReadError(Exception):
    """A package's source the reader cannot read its exports from."""


@dataclass(frozen=True)
class Module:
    """One module of a package, parsed."""

    name: str
    generated: bool
    is_package: bool
    tree: ast.Module


@dataclass(frozen=True)
class Declared:
    """A name the module `module` declares, `node` its statement."""

    module: Module
    name: str
    node: ast.stmt | None


@dataclass(frozen=True)
class Library:
    """A name declared outside the SDK, as `module.name`."""

    module: str
    name: str


def read_modules(sdk: Path) -> dict[str, Module]:
    """Each module of each package of the SDK's folder, by dotted name."""
    modules: dict[str, Module] = {}
    for init in sorted(sdk.glob("*/src/*/__init__.py")):
        source = init.parent.parent
        for path in sorted(init.parent.rglob("*.py")):
            parts = path.relative_to(source).with_suffix("").parts
            is_package = parts[-1] == "__init__"
            if is_package:
                parts = parts[:-1]
            modules[".".join(parts)] = Module(
                name=".".join(parts),
                generated=GENERATED in parts,
                is_package=is_package,
                tree=ast.parse(path.read_text(encoding="utf-8"), filename=str(path)),
            )
    return modules


def statements(body: list[ast.stmt]) -> list[ast.stmt]:
    """The statements of a module's top level, through `if` and `try`."""
    found: list[ast.stmt] = []
    for node in body:
        if isinstance(node, ast.If):
            found += statements(node.body) + statements(node.orelse)
        elif isinstance(node, ast.Try):
            found += statements(node.body) + statements(node.orelse)
            for handler in node.handlers:
                found += statements(handler.body)
            found += statements(node.finalbody)
        else:
            found.append(node)
    return found


def assigned(node: ast.stmt) -> list[str]:
    """The plain names an assignment binds."""
    if isinstance(node, ast.Assign):
        return [target.id for target in node.targets if isinstance(target, ast.Name)]
    if isinstance(node, ast.AnnAssign) and isinstance(node.target, ast.Name):
        return [node.target.id]
    if sys.version_info >= (3, 12) and isinstance(node, ast.TypeAlias):
        return [node.name.id]
    return []


def all_definitions(module: Module) -> dict[str, list[ast.stmt]]:
    """Every top-level statement binding each name in `module`, in order."""
    defined: dict[str, list[ast.stmt]] = {}
    for node in statements(module.tree.body):
        if isinstance(node, ast.ClassDef | ast.FunctionDef | ast.AsyncFunctionDef):
            defined.setdefault(node.name, []).append(node)
        for name in assigned(node):
            defined.setdefault(name, []).append(node)
    return defined


def is_placeholder_binding(node: ast.stmt) -> bool:
    """Whether `node` is a bare annotation or literal `None` assignment."""
    if isinstance(node, ast.ClassDef | ast.FunctionDef | ast.AsyncFunctionDef):
        return False
    rhs = alias_rhs(node)
    if rhs is None:
        return True
    return (isinstance(rhs, ast.Constant) and rhs.value is None) or (
        isinstance(rhs, ast.Name) and rhs.id == "None"
    )


def primary_definition(nodes: list[ast.stmt]) -> ast.stmt:
    """Preferred primary statement for a multi-bound name."""
    for node in nodes:
        if not is_placeholder_binding(node):
            return node
    return nodes[0]


def definitions(module: Module) -> dict[str, ast.stmt]:
    """The primary statement a module's top level defines for each name."""
    return {
        name: primary_definition(nodes)
        for name, nodes in all_definitions(module).items()
    }


def imported(module: Module) -> dict[str, tuple[str, str | None]]:
    """Each name a module imports: the module it names, and the name."""
    names: dict[str, tuple[str, str | None]] = {}
    for node in statements(module.tree.body):
        if isinstance(node, ast.ImportFrom):
            source = absolute(module, node.module, node.level)
            for alias in node.names:
                names[alias.asname or alias.name] = (source, alias.name)
        elif isinstance(node, ast.Import):
            for alias in node.names:
                if alias.asname is not None:
                    names[alias.asname] = (alias.name, None)
    return names


def plain_imported(module: Module) -> set[str]:
    """Dotted module names imported without an `as` alias."""
    return {
        alias.name
        for node in statements(module.tree.body)
        if isinstance(node, ast.Import)
        for alias in node.names
        if alias.asname is None
    }


def absolute(module: Module, name: str | None, level: int) -> str:
    """The dotted name a relative import names."""
    if level == 0:
        return name or ""
    parts = module.name.split(".")
    if not module.is_package:
        parts = parts[:-1]
    parts = parts[: len(parts) - (level - 1)]
    return ".".join([*parts, name] if name else parts)


def exported_names(module: Module) -> list[str] | None:
    """A module's literal `__all__`, or `None` when it declares none.

    An `__all__` built any other way, extended, or holding anything but
    strings is refused: the reader would miss the names it adds.
    """
    names: list[str] | None = None
    for node in statements(module.tree.body):
        extended = (
            isinstance(node, ast.AugAssign)
            and isinstance(node.target, ast.Name)
            and node.target.id == "__all__"
        )
        if not extended and "__all__" not in assigned(node):
            continue
        value = node.value if isinstance(node, ast.Assign | ast.AnnAssign) else None
        if extended or names is not None or not isinstance(value, ast.List | ast.Tuple):
            raise ReadError(unreadable(module))
        names = []
        for element in value.elts:
            if not isinstance(element, ast.Constant) or not isinstance(
                element.value, str
            ):
                raise ReadError(unreadable(module))
            names.append(element.value)
    return names


def unreadable(module: Module) -> str:
    """Why the reader refuses the `__all__` of `module`."""
    return f"`{module.name}` declares `__all__` other than as one list of strings"


class Reader:
    """Resolves the names the SDK's modules re-export."""

    def __init__(self, modules: dict[str, Module]) -> None:
        """Holds the SDK's modules and what each defines and imports."""
        self.modules = modules
        self.all_defined = {
            name: all_definitions(module) for name, module in modules.items()
        }
        self.defined = {
            name: {
                symbol: primary_definition(nodes)
                for symbol, nodes in module_defs.items()
            }
            for name, module_defs in self.all_defined.items()
        }
        self.imports = {name: imported(module) for name, module in modules.items()}
        self.plain_imports = {
            name: plain_imported(module) for name, module in modules.items()
        }
        self.positional_variants = self._collect_positional_variants()

    def _step_import(
        self, module: Module, name: str
    ) -> Declared | Library | tuple[Module, str] | None:
        """Follows one import binding of `name` in `module`, if any."""
        source = self.imports[module.name].get(name)
        if source is None:
            return None
        target, original = source
        if original is None:
            # `import x.y as z` names the module itself.
            if target in self.modules:
                return Declared(self.modules[target], target, None)
            return Library(target, "")
        if target not in self.modules:
            return Library(target, original)
        submodule = f"{target}.{original}"
        if original not in self.defined[target] and submodule in self.modules:
            target_import = self.imports[target].get(original)
            if target_import is None or target_import == (target, original):
                return Declared(self.modules[submodule], submodule, None)
        return self.modules[target], original

    def resolve_import(self, module: Module, name: str) -> Declared | Library | None:
        """Resolves `name` through `module`'s imports, ignoring a local rebind."""
        step = self._step_import(module, name)
        if step is None or isinstance(step, Declared | Library):
            return step
        next_module, next_name = step
        return self.resolve(next_module, next_name)

    def resolve(self, module: Module, name: str) -> Declared | Library:
        """Where the name `name` of `module` is declared."""
        for _ in range(HOPS):
            node = self.defined[module.name].get(name)
            if node is not None:
                return Declared(module, name, node)
            step = self._step_import(module, name)
            if step is None:
                return Declared(module, name, None)
            if isinstance(step, Declared | Library):
                return step
            module, name = step
        message = f"`{module.name}.{name}` is re-exported more than {HOPS} times"
        raise ReadError(message)

    def _resolve_module_attrs(
        self, module_name: str, attrs: list[str]
    ) -> Declared | Library | None:
        """Resolves attribute steps starting from an SDK module."""
        current = module_name
        for index, attr in enumerate(attrs):
            if index < len(attrs) - 1:
                child = f"{current}.{attr}"
                if child in self.modules:
                    current = child
                    continue
                return None
            resolved = self.resolve(self.modules[current], attr)
            child = f"{current}.{attr}"
            if (
                isinstance(resolved, Declared)
                and resolved.node is None
                and resolved.name not in self.modules
                and child in self.modules
            ):
                return Declared(self.modules[child], child, None)
            return resolved
        return None

    def _has_plain_import_prefix(self, module: Module, prefix: str) -> bool:
        """Whether `module` plain-imports `prefix` or a submodule beneath it."""
        dotted = f"{prefix}."
        return any(
            imported_name == prefix or imported_name.startswith(dotted)
            for imported_name in self.plain_imports[module.name]
        )

    def _resolve_module_root(
        self,
        module: Module,
        name: str,
        *,
        skip_local: str | None = None,
        _seen: frozenset[tuple[str, str]] = frozenset(),
    ) -> str | None:
        """Resolves the leading identifier of an attribute chain to an SDK module."""
        candidates: list[Declared | Library | None] = (
            [self.resolve_import(module, name)]
            if skip_local is not None and name == skip_local
            else [self.resolve(module, name), self.resolve_import(module, name)]
        )
        for candidate in candidates:
            if candidate is None:
                continue
            for target in self.resolve_aliases(candidate, _seen=_seen):
                if (
                    isinstance(target, Declared)
                    and target.node is None
                    and target.module.name == target.name
                    and target.name in self.modules
                ):
                    return target.name
        return None

    def resolve_expr(
        self,
        module: Module,
        expr: ast.expr,
        *,
        skip_local: str | None = None,
        _seen: frozenset[tuple[str, str]] = frozenset(),
    ) -> Declared | Library | None:
        """Resolves a `Name` or module-attribute expression inside `module`."""
        target = unwrap_annotated(expr)
        if isinstance(target, ast.Name):
            if skip_local is not None and target.id == skip_local:
                return self.resolve_import(module, target.id)
            return self.resolve(module, target.id)
        parts = attribute_chain(target)
        if parts is None:
            return None
        root_module = self._resolve_module_root(
            module, parts[0], skip_local=skip_local, _seen=_seen
        )
        if root_module is not None:
            return self._resolve_module_attrs(root_module, parts[1:])
        full = ".".join(parts)
        if full in self.modules and self._has_plain_import_prefix(module, full):
            return Declared(self.modules[full], full, None)
        for split in range(len(parts) - 1, 0, -1):
            prefix = ".".join(parts[:split])
            if prefix in self.modules and self._has_plain_import_prefix(module, prefix):
                return self._resolve_module_attrs(prefix, parts[split:])
        return None

    def _resolve_single_target_union(
        self,
        module: Module,
        arms: list[ast.expr],
        *,
        skip_local: str | None,
        seen: frozenset[tuple[str, str]],
    ) -> list[Declared | Library] | None:
        """Resolves `Union[X]` or `X | X` when every arm collapses to one target."""
        collapsed: dict[tuple[str, str], Declared | Library] = {}
        for arm in arms:
            found = self.resolve_expr(module, arm, skip_local=skip_local, _seen=seen)
            if found is None:
                return None
            targets = self.resolve_aliases(found, _seen=seen)
            if len(targets) != 1:
                return None
            target = targets[0]
            key = (
                (target.module.name, target.name)
                if isinstance(target, Declared)
                else (target.module, target.name)
            )
            collapsed[key] = target
        if len(collapsed) == 1:
            return list(collapsed.values())
        return None

    def _step_alias_stmt(
        self,
        module: Module,
        name: str,
        stmt: ast.stmt,
        *,
        parse_strings: bool,
        seen: frozenset[tuple[str, str]],
    ) -> list[Declared | Library]:
        """Follows one assignment or `TypeAlias` binding of `name`."""
        if is_placeholder_binding(stmt):
            imported_target = self.resolve_import(module, name)
            return [imported_target] if imported_target is not None else []
        rhs = alias_rhs(stmt)
        if rhs is None:
            return []
        unwrapped = unwrap_annotated(rhs, parse_strings=parse_strings)
        if isinstance(unwrapped, ast.Name | ast.Attribute):
            resolved = self.resolve_expr(module, unwrapped, skip_local=name, _seen=seen)
            return [resolved] if resolved is not None else []
        arms = union_arms(unwrapped, parse_strings=parse_strings)
        if arms is not None:
            collapsed = self._resolve_single_target_union(
                module, arms, skip_local=name, seen=seen
            )
            if collapsed is not None:
                return collapsed
        return []

    def resolve_aliases(
        self,
        declared: Declared | Library,
        *,
        _seen: frozenset[tuple[str, str]] = frozenset(),
    ) -> list[Declared | Library]:
        """Terminal targets reachable from `declared` through aliases and rebinds."""
        if not isinstance(declared, Declared) or declared.node is None:
            return [declared]
        key = (declared.module.name, declared.name)
        if key in _seen or len(_seen) >= HOPS:
            return [declared]
        next_seen = _seen | {key}
        stmts = self.all_defined[declared.module.name].get(
            declared.name, [declared.node]
        )
        is_type_alias_name = any(is_explicit_type_alias(stmt) for stmt in stmts)
        results: list[Declared | Library] = []
        placeholders: list[Declared | Library] = []
        seen_results: set[tuple[str, str, int | None]] = set()

        def add(bucket: list[Declared | Library], item: Declared | Library) -> None:
            item_key = (
                (
                    item.module.name,
                    item.name,
                    id(item.node) if item.node is not None else None,
                )
                if isinstance(item, Declared)
                else (item.module, item.name, -1)
            )
            if item_key not in seen_results:
                seen_results.add(item_key)
                bucket.append(item)

        for stmt in stmts:
            if isinstance(stmt, ast.ClassDef | ast.FunctionDef | ast.AsyncFunctionDef):
                add(results, Declared(declared.module, declared.name, stmt))
                continue
            stepped = self._step_alias_stmt(
                declared.module,
                declared.name,
                stmt,
                parse_strings=is_type_alias_name or is_explicit_type_alias(stmt),
                seen=next_seen,
            )
            if not stepped:
                target_bucket = (
                    placeholders if is_placeholder_binding(stmt) else results
                )
                add(target_bucket, Declared(declared.module, declared.name, stmt))
                continue
            for nxt in stepped:
                for terminal in self.resolve_aliases(nxt, _seen=next_seen):
                    add(results, terminal)
        return results or placeholders or [declared]

    def _walk_class_hierarchy(self, declared: Declared) -> list[Declared]:
        """Reachable SDK `Declared` ancestors of `declared`, following aliases."""
        order: list[Declared] = []
        pending: list[Declared] = [declared]
        seen: set[tuple[str, str]] = set()
        while pending:
            current = pending.pop(0)
            key = (current.module.name, current.name)
            if key in seen:
                continue
            seen.add(key)
            order.append(current)
            if not isinstance(current.node, ast.ClassDef):
                continue
            for base in current.node.bases:
                expression = base.value if isinstance(base, ast.Subscript) else base
                found = self.resolve_expr(
                    current.module, expression, skip_local=current.name
                )
                if found is None:
                    continue
                pending.extend(
                    target
                    for target in self.resolve_aliases(found)
                    if isinstance(target, Declared)
                )
        return order

    def is_typed_dict_definition(self, declared: Declared) -> bool:
        """Whether `declared` is a `TypedDict` class or functional `TypedDict`."""
        for current in self._walk_class_hierarchy(declared):
            if is_functional_typed_dict(current.node):
                return True
            if isinstance(current.node, ast.ClassDef) and any(
                expr_last_name(base.value if isinstance(base, ast.Subscript) else base)
                == "TypedDict"
                for base in current.node.bases
            ):
                return True
        return False

    def is_tagged_typed_dict(self, declared: Declared) -> bool:
        """Whether `declared` is a `TypedDict` with a required string `Literal` tag."""
        if not self.is_typed_dict_definition(declared):
            return False
        for current in self._walk_class_hierarchy(declared):
            if isinstance(current.node, ast.ClassDef):
                total_false = _is_total_false(current.node.keywords)
                for stmt in current.node.body:
                    if (
                        isinstance(stmt, ast.AnnAssign)
                        and isinstance(stmt.target, ast.Name)
                        and _is_required_string_discriminator(
                            stmt.annotation, total_false=total_false
                        )
                    ):
                        return True
            else:
                call = functional_typed_dict_call(current.node)
                if call is None:
                    continue
                total_false = _is_total_false(call.keywords)
                if any(
                    _is_required_string_discriminator(
                        field_ann, total_false=total_false
                    )
                    for field_ann in functional_typed_dict_field_annotations(call)
                ):
                    return True
        return False

    def inherits_positional_variant(self, declared: Declared) -> bool:
        """Whether `declared`'s base-class chain includes a positional variant."""
        return any(
            (ancestor.module.name, ancestor.name) in self.positional_variants
            for ancestor in self._walk_class_hierarchy(declared)[1:]
        )

    def _resolve_generated_type_targets(
        self, module: Module, expr: ast.expr
    ) -> list[Declared]:
        """Resolves `expr` to generated class or functional `TypedDict` targets."""
        target_expr = _unwrap_candidate_expr(expr)
        if target_expr is None:
            return []
        found = self.resolve_expr(module, target_expr)
        if found is None:
            return []
        return [
            target
            for target in self.resolve_aliases(found)
            if isinstance(target, Declared)
            and target.module.generated
            and is_type_definition(target.node)
        ]

    def _candidate_variants(self, module: Module, expr: ast.expr) -> list[Declared]:
        """Resolves `expr` to generated digit-suffixed variant candidates."""
        return [
            target
            for target in self._resolve_generated_type_targets(module, expr)
            if variant_stems(target.name)
        ]

    def _collect_stem_variants(
        self, module: Module, stmt: ast.stmt, found: set[tuple[str, str]]
    ) -> None:
        """Collects variants named by a matching-stem `RootModel` or union alias."""
        if isinstance(stmt, ast.ClassDef):
            for base in stmt.bases:
                if (
                    isinstance(base, ast.Subscript)
                    and expr_last_name(base.value) == "RootModel"
                ):
                    inner = unwrap_annotated(base.slice, parse_strings=True)
                    arms = union_arms(inner, parse_strings=True) or [inner]
                    for arm in arms:
                        for target in self._candidate_variants(module, arm):
                            if stmt.name in variant_stems(target.name):
                                found.add((target.module.name, target.name))
            return
        rhs = alias_rhs(stmt)
        if rhs is None:
            return
        alias_arms = union_arms(rhs, parse_strings=is_explicit_type_alias(stmt))
        if alias_arms is None:
            return
        names = set(assigned(stmt))
        for arm in alias_arms:
            for target in self._candidate_variants(module, arm):
                if names.intersection(variant_stems(target.name)):
                    found.add((target.module.name, target.name))

    def _collect_inline_union_variants(
        self, module: Module, arms: list[ast.expr], found: set[tuple[str, str]]
    ) -> None:
        """Collects sibling and untagged `TypedDict` variants from an inline union."""
        non_none_count = sum(1 for arm in arms if not is_none_expr(arm))
        by_stem: dict[str, set[tuple[str, str]]] = {}
        untagged_typed_dicts: dict[
            tuple[str, str], tuple[Declared, list[tuple[int, int]]]
        ] = {}
        before_non_none = 0
        before_max_alts = 0
        for arm in arms:
            if is_none_expr(arm):
                before_max_alts += 1
                continue
            min_pos = before_non_none + 1
            max_pos = before_max_alts + 1
            before_non_none += 1
            before_max_alts += _literal_arm_weight(arm)
            for target in self._resolve_generated_type_targets(module, arm):
                is_td = self.is_typed_dict_definition(target)
                if is_td and self.is_tagged_typed_dict(target):
                    continue
                key = (target.module.name, target.name)
                if is_td:
                    entry = untagged_typed_dicts.setdefault(key, (target, []))
                    entry[1].append((min_pos, max_pos))
                for stem in variant_stems(target.name):
                    by_stem.setdefault(stem, set()).add(key)
        for keys in by_stem.values():
            if len(keys) >= 2:
                found.update(keys)
        if non_none_count >= 2 and len(untagged_typed_dicts) == 1:
            key, (target, ranges) = next(iter(untagged_typed_dicts.items()))
            if any(
                _matches_arm_position(target.name, min_pos, max_pos)
                for min_pos, max_pos in ranges
            ):
                found.add(key)

    def _collect_positional_variants(self) -> set[tuple[str, str]]:
        """All generated positional variant `(module, name)` keys across the SDK."""
        found: set[tuple[str, str]] = set()
        for module in self.modules.values():
            if not module.generated:
                continue
            for stmt in statements(module.tree.body):
                self._collect_stem_variants(module, stmt, found)
            for arms in iter_union_arms(module.tree):
                self._collect_inline_union_variants(module, arms, found)
        return found

    def bases(self, declared: Declared) -> list[Declared]:
        """The class `declared` and each base the SDK declares, nearest first.

        A base outside the SDK, such as `Generic[T]` or `Exception`, or one
        the reader cannot name, is passed over: its members are its
        library's.
        """
        order: list[Declared] = []
        pending = [declared]
        while pending:
            current = pending.pop(0)
            if not isinstance(current.node, ast.ClassDef) or any(
                seen.module is current.module and seen.name == current.name
                for seen in order
            ):
                continue
            order.append(current)
            for base in current.node.bases:
                expression = base.value if isinstance(base, ast.Subscript) else base
                if isinstance(expression, ast.Name):
                    found = self.resolve(current.module, expression.id)
                    if isinstance(found, Declared):
                        pending.append(found)
        return order


def is_dunder(name: str) -> bool:
    """Whether `name` is one of the language's protocol names."""
    return len(name) > 4 and name.startswith("__") and name.endswith("__")


def is_method(node: ast.stmt) -> bool:
    """Whether a class body's statement is a public method."""
    if not isinstance(node, ast.FunctionDef | ast.AsyncFunctionDef):
        return False
    return not node.name.startswith("_")


def body_members(node: ast.ClassDef) -> list[tuple[str, bool]]:
    """A class's own members, each with whether it is a method."""
    members: list[tuple[str, bool]] = []
    for statement in node.body:
        if isinstance(statement, ast.FunctionDef | ast.AsyncFunctionDef | ast.ClassDef):
            members.append((statement.name, not isinstance(statement, ast.ClassDef)))
            if isinstance(statement, ast.FunctionDef) and statement.name == "__init__":
                members += [(name, False) for name in instance_fields(statement)]
        else:
            members += [(name, False) for name in assigned(statement)]
    return members


def instance_fields(init: ast.FunctionDef) -> list[str]:
    """The names `__init__` assigns on `self`."""
    if not init.args.args:
        return []
    this = init.args.args[0].arg
    fields: list[str] = []
    for node in ast.walk(init):
        targets: list[ast.expr] = []
        if isinstance(node, ast.Assign):
            targets = node.targets
        elif isinstance(node, ast.AnnAssign):
            targets = [node.target]
        fields += [
            target.attr
            for target in targets
            if isinstance(target, ast.Attribute)
            and isinstance(target.value, ast.Name)
            and target.value.id == this
        ]
    return fields


def decorator_name(decorator: ast.expr) -> str | None:
    """The last name of a decorator, `deprecated` for `@warnings.deprecated(…)`."""
    expression = decorator.func if isinstance(decorator, ast.Call) else decorator
    return expr_last_name(expression)


def documentation(nodes: list[ast.stmt]) -> tuple[str, list[str]]:
    """The docstring and decorators' names of a member's statements.

    An overloaded function's statements are its `@overload` stubs and its
    implementation: the first docstring among them is its doc, and every
    decorator of any of them is its marker, as PEP 702's `@deprecated` is.
    """
    doc = ""
    markers: list[str] = []
    for node in nodes:
        if not isinstance(node, ast.FunctionDef | ast.AsyncFunctionDef | ast.ClassDef):
            continue
        doc = doc or (ast.get_docstring(node) or "")
        for decorator in node.decorator_list:
            name = decorator_name(decorator)
            if name is not None and name not in markers:
                markers.append(name)
    return doc, markers


def named(body: list[ast.stmt], name: str) -> list[ast.stmt]:
    """The functions and classes of `body` named `name`."""
    return [
        node
        for node in body
        if isinstance(node, ast.FunctionDef | ast.AsyncFunctionDef | ast.ClassDef)
        and node.name == name
    ]


def variant_stems(name: str) -> list[str]:
    """Valid stems of a PascalCase digit-suffixed name, skipping leading zeros."""
    if PASCAL_WITH_DIGITS.match(name) is None:
        return []
    first_digit = len(name)
    while first_digit > 0 and name[first_digit - 1].isdigit():
        first_digit -= 1
    return [
        name[:split] for split in range(first_digit, len(name)) if name[split] != "0"
    ]


def expr_last_name(expr: ast.expr) -> str | None:
    """The final identifier of a `Name` or `Attribute` expression."""
    if isinstance(expr, ast.Name):
        return expr.id
    if isinstance(expr, ast.Attribute):
        return expr.attr
    return None


def attribute_chain(expr: ast.expr) -> list[str] | None:
    """Dotted identifier parts of a `Name.attr...` attribute chain, or `None`."""
    if not isinstance(expr, ast.Attribute):
        return None
    parts: list[str] = []
    current: ast.expr = expr
    while isinstance(current, ast.Attribute):
        parts.append(current.attr)
        current = current.value
    if not isinstance(current, ast.Name):
        return None
    parts.append(current.id)
    parts.reverse()
    return parts


def alias_rhs(node: ast.stmt) -> ast.expr | None:
    """The RHS expression of an assignment or `TypeAlias`, or `None`."""
    if isinstance(node, ast.Assign):
        return node.value
    if isinstance(node, ast.AnnAssign):
        return node.value
    if sys.version_info >= (3, 12) and isinstance(node, ast.TypeAlias):
        return node.value
    return None


def is_explicit_type_alias(node: ast.stmt) -> bool:
    """Whether `node` is a PEP 695 `type` or `TypeAlias`-annotated binding."""
    if sys.version_info >= (3, 12) and isinstance(node, ast.TypeAlias):
        return True
    if isinstance(node, ast.AnnAssign):
        ann = unwrap_annotated(node.annotation, parse_strings=True)
        return expr_last_name(ann) == "TypeAlias"
    return False


def functional_typed_dict_call(node: ast.stmt | None) -> ast.Call | None:
    """The `TypedDict(...)` call of a functional `TypedDict` binding, or `None`."""
    if node is None:
        return None
    value = alias_rhs(node)
    if isinstance(value, ast.Call) and expr_last_name(value.func) == "TypedDict":
        return value
    return None


def functional_typed_dict_field_annotations(call: ast.Call) -> list[ast.expr]:
    """Field type annotations declared in a functional `TypedDict(...)` call."""
    if len(call.args) >= 2 and isinstance(call.args[1], ast.Dict):
        return list(call.args[1].values)
    for kw in call.keywords:
        if kw.arg == "fields" and isinstance(kw.value, ast.Dict):
            return list(kw.value.values)
    return []


def is_functional_typed_dict(node: ast.stmt | None) -> bool:
    """Whether `node` defines a functional `TypedDict(...)` assignment."""
    return functional_typed_dict_call(node) is not None


def is_type_definition(node: ast.stmt | None) -> bool:
    """Whether `node` defines a class or functional `TypedDict`."""
    return isinstance(node, ast.ClassDef) or is_functional_typed_dict(node)


def _is_total_false(keywords: list[ast.keyword]) -> bool:
    """Whether a `TypedDict` class or call passes `total=False`."""
    return any(
        kw.arg == "total"
        and isinstance(kw.value, ast.Constant)
        and kw.value.value is False
        for kw in keywords
    )


def _is_single_string_literal(expr: ast.expr) -> bool:
    """Whether `expr` is `Literal['...']` with exactly one string value."""
    if not isinstance(expr, ast.Subscript) or expr_last_name(expr.value) != "Literal":
        return False
    if isinstance(expr.slice, ast.Constant):
        return isinstance(expr.slice.value, str)
    if isinstance(expr.slice, ast.Tuple) and len(expr.slice.elts) == 1:
        only = expr.slice.elts[0]
        return isinstance(only, ast.Constant) and isinstance(only.value, str)
    return False


def _is_required_string_discriminator(expr: ast.expr, *, total_false: bool) -> bool:
    """Whether a `TypedDict` field is a required single-string `Literal` tag."""
    current = unwrap_annotated(expr, parse_strings=True)
    if isinstance(current, ast.Subscript):
        head = expr_last_name(current.value)
        if head == "NotRequired":
            return False
        if head == "Required":
            current = unwrap_annotated(current.slice, parse_strings=True)
            total_false = False
    if total_false:
        return False
    return _is_single_string_literal(current)


def _unwrap_candidate_expr(expr: ast.expr) -> ast.expr | None:
    """Strips `Annotated` and generic subscript arguments from a union arm."""
    current = unwrap_annotated(expr, parse_strings=True)
    while isinstance(current, ast.Subscript):
        if expr_last_name(current.value) in {"Literal", "Union", "Optional"}:
            return None
        current = unwrap_annotated(current.value, parse_strings=True)
    return current


def _literal_arm_weight(expr: ast.expr) -> int:
    """How many `anyOf`/`oneOf` alternatives a single union arm may collapse."""
    current = unwrap_annotated(expr, parse_strings=True)
    if (
        isinstance(current, ast.Subscript)
        and expr_last_name(current.value) == "Literal"
        and isinstance(current.slice, ast.Tuple)
    ):
        return max(len(current.slice.elts), 1)
    return 1


def _matches_arm_position(name: str, min_pos: int, max_pos: int) -> bool:
    """Whether `name` has a positional numeric suffix within `[min_pos, max_pos]`."""
    return any(
        min_pos <= int(name[len(stem) :]) <= max_pos for stem in variant_stems(name)
    )


def parse_type_expr(expr: ast.expr) -> ast.expr:
    """Parses a string forward reference in type position, or returns `expr`."""
    if isinstance(expr, ast.Constant) and isinstance(expr.value, str):
        try:
            return ast.parse(expr.value, mode="eval").body
        except SyntaxError:
            return expr
    return expr


def unwrap_annotated(expr: ast.expr, *, parse_strings: bool = False) -> ast.expr:
    """Strips outer `Annotated[T, ...]` wrappers and optional string forward refs."""
    current = parse_type_expr(expr) if parse_strings else expr
    while (
        isinstance(current, ast.Subscript)
        and expr_last_name(current.value) == "Annotated"
    ):
        inner = (
            current.slice.elts[0]
            if isinstance(current.slice, ast.Tuple) and current.slice.elts
            else current.slice
        )
        current = parse_type_expr(inner)
    return current


def is_none_expr(expr: ast.expr) -> bool:
    """Whether `expr` represents `None` in a type annotation."""
    current = unwrap_annotated(expr, parse_strings=True)
    return (isinstance(current, ast.Constant) and current.value is None) or (
        isinstance(current, ast.Name) and current.id == "None"
    )


def flatten_union_arm(expr: ast.expr) -> list[ast.expr]:
    """Recursively flattens nested unions inside a single union operand."""
    nested = union_arms(expr, parse_strings=True)
    if nested is not None:
        return nested
    return [unwrap_annotated(expr, parse_strings=True)]


def union_arms(expr: ast.expr, *, parse_strings: bool = False) -> list[ast.expr] | None:
    """Flattened direct arms of a `|`/`Union`/`Optional` expression, or `None`."""
    current = unwrap_annotated(expr, parse_strings=parse_strings)
    if isinstance(current, ast.BinOp) and isinstance(current.op, ast.BitOr):
        return flatten_union_arm(current.left) + flatten_union_arm(current.right)
    if isinstance(current, ast.Subscript):
        head = expr_last_name(current.value)
        if head == "Union":
            raw = (
                list(current.slice.elts)
                if isinstance(current.slice, ast.Tuple)
                else [current.slice]
            )
            arms: list[ast.expr] = []
            for item in raw:
                arms += flatten_union_arm(item)
            return arms
        if head == "Optional":
            return [*flatten_union_arm(current.slice), ast.Constant(value=None)]
    return None


def _iter_type_params_exprs(node: ast.stmt) -> list[ast.expr]:
    """Type expressions in PEP 695 `type_params` on Python 3.12+."""
    if sys.version_info < (3, 12):
        return []
    if not isinstance(
        node,
        ast.ClassDef | ast.FunctionDef | ast.AsyncFunctionDef | ast.TypeAlias,
    ):
        return []
    exprs: list[ast.expr] = []
    for param in node.type_params:
        if isinstance(param, ast.TypeVar) and param.bound is not None:
            exprs.append(param.bound)
        if (
            isinstance(param, ast.TypeVar | ast.ParamSpec | ast.TypeVarTuple)
            and sys.version_info >= (3, 13)
            and param.default_value is not None
        ):
            exprs.append(param.default_value)
    return exprs


def iter_union_arms(root: ast.Module) -> list[list[ast.expr]]:
    """Every flattened union expression in type positions of `root`."""
    found: list[list[ast.expr]] = []

    def visit_expr(node: ast.expr, *, parse_strings: bool) -> None:
        current = parse_type_expr(node) if parse_strings else node
        if isinstance(current, ast.Subscript):
            head = expr_last_name(current.value)
            if head == "Literal":
                return
            if head == "Annotated":
                inner = (
                    current.slice.elts[0]
                    if isinstance(current.slice, ast.Tuple) and current.slice.elts
                    else current.slice
                )
                visit_expr(inner, parse_strings=True)
                return
        arms = union_arms(current)
        if arms is not None:
            found.append(arms)
            for arm in arms:
                if isinstance(arm, ast.Subscript):
                    visit_subscript_args(arm)
            return
        if isinstance(current, ast.Subscript):
            visit_subscript_args(current)
        elif isinstance(current, ast.Tuple | ast.List):
            for elt in current.elts:
                visit_expr(elt, parse_strings=True)

    def visit_subscript_args(sub: ast.Subscript) -> None:
        head = expr_last_name(sub.value)
        if head == "Literal":
            return
        if head == "Annotated":
            inner = (
                sub.slice.elts[0]
                if isinstance(sub.slice, ast.Tuple) and sub.slice.elts
                else sub.slice
            )
            visit_expr(inner, parse_strings=True)
            return
        if isinstance(sub.slice, ast.Tuple | ast.List):
            for elt in sub.slice.elts:
                visit_expr(elt, parse_strings=True)
        else:
            visit_expr(sub.slice, parse_strings=True)

    def visit_signature(func: ast.FunctionDef | ast.AsyncFunctionDef) -> None:
        for expr in _iter_type_params_exprs(func):
            visit_expr(expr, parse_strings=True)
        args = [
            *func.args.posonlyargs,
            *func.args.args,
            *func.args.kwonlyargs,
        ]
        if func.args.vararg is not None:
            args.append(func.args.vararg)
        if func.args.kwarg is not None:
            args.append(func.args.kwarg)
        for arg in args:
            if arg.annotation is not None:
                visit_expr(arg.annotation, parse_strings=True)
        if func.returns is not None:
            visit_expr(func.returns, parse_strings=True)

    def visit_body(body: list[ast.stmt]) -> None:
        for stmt in statements(body):
            if isinstance(stmt, ast.ClassDef):
                for expr in _iter_type_params_exprs(stmt):
                    visit_expr(expr, parse_strings=True)
                for base in stmt.bases:
                    visit_expr(base, parse_strings=False)
                visit_body(stmt.body)
            elif isinstance(stmt, ast.FunctionDef | ast.AsyncFunctionDef):
                visit_signature(stmt)
            elif isinstance(stmt, ast.AnnAssign):
                visit_expr(stmt.annotation, parse_strings=True)
                td_call = functional_typed_dict_call(stmt)
                if td_call is not None:
                    for ann in functional_typed_dict_field_annotations(td_call):
                        visit_expr(ann, parse_strings=True)
                elif stmt.value is not None:
                    visit_expr(stmt.value, parse_strings=is_explicit_type_alias(stmt))
            elif isinstance(stmt, ast.Assign):
                td_call = functional_typed_dict_call(stmt)
                if td_call is not None:
                    for ann in functional_typed_dict_field_annotations(td_call):
                        visit_expr(ann, parse_strings=True)
                else:
                    visit_expr(stmt.value, parse_strings=False)
            elif sys.version_info >= (3, 12) and isinstance(stmt, ast.TypeAlias):
                for expr in _iter_type_params_exprs(stmt):
                    visit_expr(expr, parse_strings=True)
                visit_expr(stmt.value, parse_strings=True)

    visit_body(root.body)
    return found


def is_generated_positional_variant(
    reader: Reader, declared: Declared | Library
) -> bool:
    """Whether `declared` is or leaks a generator-internal positional variant."""
    for target in reader.resolve_aliases(declared):
        if not isinstance(target, Declared):
            continue
        if (target.module.name, target.name) in reader.positional_variants:
            return True
        if isinstance(target.node, ast.ClassDef) and reader.inherits_positional_variant(
            target
        ):
            return True
    return False


def row(
    entry: Module,
    receiver: str,
    member: str,
    declared: Declared | Library,
    identity: str,
    nodes: list[ast.stmt],
    bases: list[str] | None = None,
    *,
    positional_variant: bool = False,
) -> dict[str, object]:
    """One exported member, as `exports.rs` reads it, `nodes` its statements."""
    library = isinstance(declared, Library) or is_dunder(member)
    doc, markers = documentation(nodes)
    return {
        "entry": entry.name,
        "receiver": receiver,
        "member": member,
        "id": identity,
        "generated": isinstance(declared, Declared) and declared.module.generated,
        "library": library,
        "doc": doc,
        "markers": markers,
        "bases": bases or [],
        "positional_variant": positional_variant,
    }


def class_rows(
    reader: Reader, entry: Module, receiver: str, declared: Declared
) -> list[dict[str, object]]:
    """The public members of the class `declared`, exported as `receiver`."""
    classes = [
        (owner, owner.node)
        for owner in reader.bases(declared)
        if isinstance(owner.node, ast.ClassDef)
    ]
    owned = [
        (owner, name, method)
        for owner, node in classes
        for name, method in body_members(node)
    ]
    data = not any(
        is_method(statement) for _, node in classes for statement in node.body
    )
    rows: list[dict[str, object]] = []
    seen: set[str] = set()
    for owner, name, method in owned:
        private = name.startswith("_") and not is_dunder(name)
        if name in seen or private or (data and not method):
            continue
        seen.add(name)
        identity = f"{owner.module.name}:{owner.name}.{name}"
        nodes = (
            named(owner.node.body, name) if isinstance(owner.node, ast.ClassDef) else []
        )
        rows.append(row(entry, receiver, name, owner, identity, nodes))
    return rows


def exports(sdk: Path) -> list[dict[str, object]]:
    """Every member each entry of the SDK's packages exports."""
    modules = read_modules(sdk)
    reader = Reader(modules)
    rows: list[dict[str, object]] = []
    for module in modules.values():
        private = any(part.startswith("_") for part in module.name.split("."))
        names = exported_names(module)
        if module.generated or private or names is None:
            continue
        for name in names:
            declared = reader.resolve(module, name)
            if (
                isinstance(declared, Declared)
                and declared.node is None
                and declared.name not in modules
            ):
                message = (
                    f"`{module.name}`'s `__all__` names `{name}`, "
                    "which it neither defines nor imports"
                )
                raise ReadError(message)
            identity = (
                f"{declared.module.name}:{declared.name}"
                if isinstance(declared, Declared)
                else f"{declared.module}:{declared.name}"
            )
            nodes = (
                named(statements(declared.module.tree.body), declared.name)
                if isinstance(declared, Declared)
                else []
            )
            positional_variant = is_generated_positional_variant(reader, declared)
            if isinstance(declared, Declared) and isinstance(
                declared.node, ast.ClassDef
            ):
                bases = list(
                    dict.fromkeys(
                        base.name
                        for base in reader.bases(declared)[1:]
                        if not base.module.generated and base.name != name
                    )
                )
                rows.append(
                    row(
                        module,
                        MODULE,
                        name,
                        declared,
                        identity,
                        nodes,
                        bases,
                        positional_variant=positional_variant,
                    )
                )
                rows += class_rows(reader, module, name, declared)
            else:
                rows.append(
                    row(
                        module,
                        MODULE,
                        name,
                        declared,
                        identity,
                        nodes,
                        positional_variant=positional_variant,
                    )
                )
    return rows


if __name__ == "__main__":
    try:
        sys.stdout.write(json.dumps(exports(Path(sys.argv[1]))))
    except ReadError as error:
        sys.stderr.write(f"{error}\n")
        sys.exit(1)
