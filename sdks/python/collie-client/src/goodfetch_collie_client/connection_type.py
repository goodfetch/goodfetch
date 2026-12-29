"""The Connection both Products' Connection types extend (ADRs 0095 and 0099).

A helper a library serving both Products writes takes `AsyncConnection` or
`Connection`, so it accepts either Product's Connection: `AsyncCollie`,
`Collie`, `AsyncFoxhound`, and `Foxhound` extend them. Each implements the
members both Products share, plus the scoped form, which closes the Connection.
TypeScript's `connection.ts` is its twin.
"""

from __future__ import annotations

import functools
import threading
from typing import TYPE_CHECKING

from goodfetch_collie_client._internal import (
    register_async_model_caller,
    register_sync_model_caller,
)
from goodfetch_collie_client.connection import ClientConnection, closed_error
from goodfetch_collie_client.generated.operations import (
    DEPRECATED_OPERATIONS,
    EXPERIMENTAL_OPERATIONS,
)
from goodfetch_collie_client.generated.settings import DEPRECATED_SETTINGS
from goodfetch_collie_client.handle import NotGiven, not_given
from goodfetch_collie_client.identities import AsyncIdentities, Identities
from goodfetch_collie_client.markers import warn_deprecated_settings, warn_entry
from goodfetch_collie_client.portal import LoopStopped, PrivateLoop
from goodfetch_collie_client.raw_call import raw_params
from goodfetch_collie_client.run import AsyncRun, Run
from goodfetch_collie_client.run_view import AsyncRunView, RunView
from goodfetch_collie_client.schedules import AsyncSchedules, Schedules

if TYPE_CHECKING:
    from collections.abc import Callable, Iterable, Mapping
    from datetime import timedelta
    from typing import Self

    from pydantic import JsonValue

    from goodfetch_collie_client.connection import EngineInfo
    from goodfetch_collie_client.generated.models import (
        ConvertParams,
        ConvertResult,
        Form,
        Recording,
        SettingsExplanation,
    )
    from goodfetch_collie_client.generated.settings import RunSettings
    from goodfetch_collie_client.handlerless import CatalogTarget
    from goodfetch_collie_client.limits import Limits

__all__ = ["AsyncConnection", "Connection"]


class AsyncConnection:
    """A Client's open link to one engine, through which a program reaches its Runs.

    The async API's: `AsyncCollie` and `AsyncFoxhound` extend it.
    """

    def __init__(self, connection: ClientConnection) -> None:
        """Wraps an open `ClientConnection`."""
        self._connection = connection
        self._schedules = AsyncSchedules(connection)
        self._identities = AsyncIdentities(connection)

        async def _call_as_model(
            operation: str,
            params: Mapping[str, JsonValue] | None,
            form: Form | str | None,
        ) -> JsonValue:
            sent = raw_params(
                operation, params, not_given, form=form, acting_for_model=True
            )
            return await connection.raw(operation, sent)

        register_async_model_caller(self, _call_as_model)

    @property
    def engine(self) -> EngineInfo:
        """The engine reached, fixed when the Connection opened.

        Read without a round trip.
        """
        return self._connection.engine

    async def start(
        self,
        *,
        run_id: str | None = None,
        tags: Iterable[str] | None = None,
        limits: Limits | None = None,
        settings: RunSettings | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        plan: str | None = None,
        recording: Recording | None = None,
        accept_plugin_change: Iterable[str] | None = None,
        group_member: str | None = None,
        resend: bool = True,
        dispatch_timeout: timedelta | None = None,
        on_dispatch: Callable[[], None] | None = None,
    ) -> AsyncRun:
        """Leaving the scope or `close()` stops the Run with a Checkpoint.

        `finish()` ends it.

        In a service, close the Run on `SIGINT` and `SIGTERM`: the SDK installs
        no signal handler, and a signal the program does not handle ends it as
        a crash would (ADRs 0078, 0093). Python's `KeyboardInterrupt` unwinds
        into `close()`; `SIGTERM` does not.

        Starts a Run its program drives, and answers once it is started. A Run ID
        names the Run for good, and a start under one acts on what the Run index
        holds (ADR 0102): no such Run begins it, `new`; an interrupted Run, stopped,
        failed, or running with no live writer, resumes from its committed state at
        the next run epoch, `resumed`, as `run.resume` does; a finished Run is
        answered as it ended with no handler called, `ended`. A Run live with a
        writer, in this engine or another, fails with `run_in_use`; a Run started
        with other inputs or by another caller with `run_conflict` listing each
        difference; a Run the Run index lists whose state is missing or unreadable
        with `run_state_unavailable`, never starting afresh.

        Experimental: outside semver until it is promoted (ADR 0030).

        `settings` are the Run's own, over the Connection's (ADR 0083);
        `timeout` its own `timeout.run`, the setting's value when left out
        and none for `None`; `plan` its Plan file, `recording` its Response
        recording (ADR 0105), and `accept_plugin_change` each Plugin whose
        change a resume accepts (ADR 0033). Raises `closed` once the
        Connection is closed.
        """
        warn_entry("run.start", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        warn_deprecated_settings(settings, DEPRECATED_SETTINGS)
        return await self._connection.start(
            run_id=run_id,
            tags=tags,
            limits=limits,
            settings=settings,
            timeout=timeout,
            plan=plan,
            recording=recording,
            accept_plugin_change=accept_plugin_change,
            group_member=group_member,
            resend=resend,
            dispatch_timeout=dispatch_timeout,
            on_dispatch=on_dispatch,
        )

    async def start_recipe(
        self,
        recipe: str,
        *,
        run_id: str | None = None,
        tags: Iterable[str] | None = None,
        limits: Limits | None = None,
        settings: RunSettings | None = None,
        recording: Recording | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        detached: bool = False,
        group_member: str | None = None,
        resend: bool = True,
        dispatch_timeout: timedelta | None = None,
        on_dispatch: Callable[[], None] | None = None,
    ) -> AsyncRun:
        """Starts a Recipe's run and returns once it is started (ADR 0102).

        Starts a Recipe's run, a Run with no handler in the program, and answers once
        it is started. Its Run ID works as `run.start`'s. With `detached`, the Run
        outlives the program that started it: closing its value frees only the
        value, `run.finish` waits for its end and `run.stop` stops it.

        Experimental: outside semver until it is promoted (ADR 0030).

        It takes `start`'s options, a Response `recording` (ADR 0105), the
        Run's own `timeout`, `timeout.run`'s value when left out and none
        for `None`, and `detached`. Raises `closed` once the Connection is
        closed.
        """
        warn_entry("recipe.start", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        warn_deprecated_settings(settings, DEPRECATED_SETTINGS)
        return await self._connection.start_recipe(
            recipe,
            run_id=run_id,
            tags=tags,
            limits=limits,
            settings=settings,
            recording=recording,
            timeout=timeout,
            detached=detached,
            group_member=group_member,
            resend=resend,
            dispatch_timeout=dispatch_timeout,
            on_dispatch=on_dispatch,
        )

    async def start_catalog_run(
        self,
        target: CatalogTarget,
        *,
        run_id: str | None = None,
        tags: Iterable[str] | None = None,
        limits: Limits | None = None,
        settings: RunSettings | None = None,
        recording: Recording | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        detached: bool = False,
        group_member: str | None = None,
        resend: bool = True,
        dispatch_timeout: timedelta | None = None,
        on_dispatch: Callable[[], None] | None = None,
    ) -> AsyncRun:
        """Starts a code-free catalog run and returns once it is started (ADR 0036).

        Starts a code-free catalog run, a Run with no handler in the program whose
        verbs come from the catalog (ADR 0036): an Extraction of a page by a schema,
        `extract`, an Agent task, `agent`, or a Plan replayed with no model call,
        `plan_replay`; and answers once it is started. Its Run ID works as
        `run.start`'s. With `detached`, the Run outlives the program that started
        it: closing its value frees only the value, `run.finish` waits for its end
        and `run.stop` stops it.

        Experimental: outside semver until it is promoted (ADR 0030).

        `target` is an `ExtractTarget`, an `AgentTarget` or a
        `PlanReplayTarget`; its options are `start_recipe`'s.
        """
        warn_entry("catalog_run.start", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        warn_deprecated_settings(settings, DEPRECATED_SETTINGS)
        return await self._connection.start_catalog_run(
            target,
            run_id=run_id,
            tags=tags,
            limits=limits,
            settings=settings,
            recording=recording,
            timeout=timeout,
            detached=detached,
            group_member=group_member,
            resend=resend,
            dispatch_timeout=dispatch_timeout,
            on_dispatch=on_dispatch,
        )

    async def open_run(self, run_id: str) -> AsyncRunView:
        """Opens a view of the Run `run_id` names, with no round trip (ADR 0102).

        The Run is one another program started, such as a detached Run. The
        view takes no writer role, and closing it frees only the view.
        Raises `closed` once the Connection is closed.
        """
        return await self._connection.open_run(run_id)

    async def call(
        self,
        operation: str,
        params: Mapping[str, JsonValue] | None = None,
        *,
        timeout: timedelta | NotGiven | None = not_given,
        form: Form | str | None = None,
    ) -> JsonValue:
        """Sends `operation`, one acting on no value, as the wire's JSON (ADR 0099).

        The way down to an operation the SDK does not generate. `params`
        are sent and the result answered as on the wire, in snake_case.
        `timeout` is sent as the operation's own; cancelling the task
        cancels the call. `form` optionally overrides the naming form the
        engine renders error messages and `fix` hints in (e.g. `"tool"` for
        Framework adapters). It is never retried, and raises `closed` once
        the Connection is closed.
        """
        sent = raw_params(operation, params, timeout, form=form)
        return await self._connection.raw(operation, sent)

    async def explain_settings(
        self, keys: Iterable[str] | None = None
    ) -> SettingsExplanation:
        """What the Connection runs with (ADR 0083), as `config explain` shows it.

        Shows each setting's effective value, the layer that set it and the
        layer that locked it, from the built-in defaults, the Operator policy,
        user configuration, the project configuration given and the run layer:
        the Connection's own settings with the run values given over them, a
        live Run's as it opened when `run_id` names one, or an open Session's
        over its Run's and Connection's when `session_id` names one; and lists
        the keys only the other Product honours as that Product's.

        It explains each setting under `keys`, each a key or a prefix of keys
        such as `timeout`, every one when left out, with the origin that set
        it too. The Connection's own `settings` are what each Run it starts
        inherits. Raises `closed` once the Connection is closed.
        """
        return await self._connection.explain_settings(keys)

    async def convert(self, params: ConvertParams) -> ConvertResult:
        """Converts caller-supplied Base64 bytes (HTML or PDF) offline.

        Converts caller-supplied Base64 bytes (HTML or PDF) offline into text,
        Markdown, fields, or per-page/layout views with zero network, browser,
        Run, or persistence.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        return await self._connection.convert(params)

    @property
    def schedules(self) -> AsyncSchedules:
        """The Schedules of the engine's major: create, list and get each one.

        Spec 589. Reached without a round trip.
        """
        return self._schedules

    @property
    def identities(self) -> AsyncIdentities:
        """The Saved identities of the engine's major: list, import, delete and export.

        ADRs 0035 and 0056. Reached without a round trip.
        """
        return self._identities

    async def close(self) -> None:
        """Closes the Connection; idempotent.

        Closes every Run it opened first, stopping one still running, cancels
        the calls in flight, and stops an Attached engine, waiting for it.
        Any later call fails with `closed`.
        """
        await self._connection.close()

    async def __aenter__(self) -> Self:
        """Holds the Connection for an `async with` block, which closes it."""
        return self

    async def __aexit__(self, *_: object) -> None:
        """Closes the Connection."""
        await self.close()


class Connection:
    """A Client's open link to one engine, through which a program reaches its Runs.

    The sync API's: `Collie` and `Foxhound` extend it.
    """

    def __init__(self, loop: PrivateLoop, connection: ClientConnection) -> None:
        """Takes the private loop and the open `ClientConnection` it drives there."""
        self._loop = loop
        self._connection = connection
        self._schedules = Schedules(loop, connection)
        self._identities = Identities(loop, connection)
        self._close_lock = threading.Lock()
        self._closed = False
        self._close_failure: Exception | None = None

        def _call_as_model(
            operation: str,
            params: Mapping[str, JsonValue] | None,
            form: Form | str | None,
        ) -> JsonValue:
            sent = raw_params(
                operation, params, not_given, form=form, acting_for_model=True
            )
            try:
                return loop.call(functools.partial(connection.raw, operation, sent))
            except LoopStopped:
                raise closed_error(operation) from None

        register_sync_model_caller(self, _call_as_model)

    @property
    def engine(self) -> EngineInfo:
        """The engine reached, fixed when the Connection opened.

        Read without a round trip.
        """
        return self._connection.engine

    def start(
        self,
        *,
        run_id: str | None = None,
        tags: Iterable[str] | None = None,
        limits: Limits | None = None,
        settings: RunSettings | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        plan: str | None = None,
        recording: Recording | None = None,
        accept_plugin_change: Iterable[str] | None = None,
        group_member: str | None = None,
        resend: bool = True,
        dispatch_timeout: timedelta | None = None,
        on_dispatch: Callable[[], None] | None = None,
    ) -> Run:
        """Leaving the scope or `close()` stops the Run with a Checkpoint.

        `finish()` ends it.

        In a service, close the Run on `SIGINT` and `SIGTERM`: the SDK installs
        no signal handler, and a signal the program does not handle ends it as
        a crash would (ADRs 0078, 0093). Python's `KeyboardInterrupt` unwinds
        into `close()`; `SIGTERM` does not.

        Starts a Run its program drives, and answers once it is started. A Run ID
        names the Run for good, and a start under one acts on what the Run index
        holds (ADR 0102): no such Run begins it, `new`; an interrupted Run, stopped,
        failed, or running with no live writer, resumes from its committed state at
        the next run epoch, `resumed`, as `run.resume` does; a finished Run is
        answered as it ended with no handler called, `ended`. A Run live with a
        writer, in this engine or another, fails with `run_in_use`; a Run started
        with other inputs or by another caller with `run_conflict` listing each
        difference; a Run the Run index lists whose state is missing or unreadable
        with `run_state_unavailable`, never starting afresh.

        Experimental: outside semver until it is promoted (ADR 0030).

        `settings` are the Run's own, over the Connection's (ADR 0083);
        `timeout` its own `timeout.run`, the setting's value when left out
        and none for `None`; `plan` its Plan file, `recording` its Response
        recording (ADR 0105), and `accept_plugin_change` each Plugin whose
        change a resume accepts (ADR 0033). Raises `closed` once the
        Connection is closed.
        """
        warn_entry("run.start", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        warn_deprecated_settings(settings, DEPRECATED_SETTINGS)
        starting = functools.partial(
            self._connection.start,
            run_id=run_id,
            tags=None if tags is None else list(tags),
            limits=limits,
            settings=settings,
            timeout=timeout,
            plan=plan,
            recording=recording,
            accept_plugin_change=(
                None if accept_plugin_change is None else list(accept_plugin_change)
            ),
            group_member=group_member,
            resend=resend,
            dispatch_timeout=dispatch_timeout,
            on_dispatch=on_dispatch,
        )
        try:
            run = self._loop.call(starting)
        except LoopStopped:
            raise closed_error("run.start") from None
        return Run(self._loop, run)

    def start_recipe(
        self,
        recipe: str,
        *,
        run_id: str | None = None,
        tags: Iterable[str] | None = None,
        limits: Limits | None = None,
        settings: RunSettings | None = None,
        recording: Recording | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        detached: bool = False,
        group_member: str | None = None,
        resend: bool = True,
        dispatch_timeout: timedelta | None = None,
        on_dispatch: Callable[[], None] | None = None,
    ) -> Run:
        """Starts a Recipe's run and returns once it is started (ADR 0102).

        Starts a Recipe's run, a Run with no handler in the program, and answers once
        it is started. Its Run ID works as `run.start`'s. With `detached`, the Run
        outlives the program that started it: closing its value frees only the
        value, `run.finish` waits for its end and `run.stop` stops it.

        Experimental: outside semver until it is promoted (ADR 0030).

        It takes `start`'s options, a Response `recording` (ADR 0105), the
        Run's own `timeout`, `timeout.run`'s value when left out and none
        for `None`, and `detached`. Raises `closed` once the Connection is
        closed.
        """
        warn_entry("recipe.start", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        warn_deprecated_settings(settings, DEPRECATED_SETTINGS)
        starting = functools.partial(
            self._connection.start_recipe,
            recipe,
            run_id=run_id,
            tags=None if tags is None else list(tags),
            limits=limits,
            settings=settings,
            recording=recording,
            timeout=timeout,
            detached=detached,
            group_member=group_member,
            resend=resend,
            dispatch_timeout=dispatch_timeout,
            on_dispatch=on_dispatch,
        )
        try:
            run = self._loop.call(starting)
        except LoopStopped:
            raise closed_error("recipe.start") from None
        return Run(self._loop, run)

    def start_catalog_run(
        self,
        target: CatalogTarget,
        *,
        run_id: str | None = None,
        tags: Iterable[str] | None = None,
        limits: Limits | None = None,
        settings: RunSettings | None = None,
        recording: Recording | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        detached: bool = False,
        group_member: str | None = None,
        resend: bool = True,
        dispatch_timeout: timedelta | None = None,
        on_dispatch: Callable[[], None] | None = None,
    ) -> Run:
        """Starts a code-free catalog run and returns once it is started (ADR 0036).

        Starts a code-free catalog run, a Run with no handler in the program whose
        verbs come from the catalog (ADR 0036): an Extraction of a page by a schema,
        `extract`, an Agent task, `agent`, or a Plan replayed with no model call,
        `plan_replay`; and answers once it is started. Its Run ID works as
        `run.start`'s. With `detached`, the Run outlives the program that started
        it: closing its value frees only the value, `run.finish` waits for its end
        and `run.stop` stops it.

        Experimental: outside semver until it is promoted (ADR 0030).

        `target` is an `ExtractTarget`, an `AgentTarget` or a
        `PlanReplayTarget`; its options are `start_recipe`'s.
        """
        warn_entry("catalog_run.start", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        warn_deprecated_settings(settings, DEPRECATED_SETTINGS)
        starting = functools.partial(
            self._connection.start_catalog_run,
            target,
            run_id=run_id,
            tags=None if tags is None else list(tags),
            limits=limits,
            settings=settings,
            recording=recording,
            timeout=timeout,
            detached=detached,
            group_member=group_member,
            resend=resend,
            dispatch_timeout=dispatch_timeout,
            on_dispatch=on_dispatch,
        )
        try:
            run = self._loop.call(starting)
        except LoopStopped:
            raise closed_error("catalog_run.start") from None
        return Run(self._loop, run)

    def open_run(self, run_id: str) -> RunView:
        """Opens a view of the Run `run_id` names, with no round trip (ADR 0102).

        The Run is one another program started, such as a detached Run. The
        view takes no writer role, and closing it frees only the view.
        Raises `closed` once the Connection is closed.
        """
        opening = functools.partial(self._connection.open_run, run_id)
        try:
            view = self._loop.call(opening)
        except LoopStopped:
            raise closed_error("open_run") from None
        return RunView(self._loop, view)

    def call(
        self,
        operation: str,
        params: Mapping[str, JsonValue] | None = None,
        *,
        timeout: timedelta | NotGiven | None = not_given,
        form: Form | str | None = None,
    ) -> JsonValue:
        """Sends `operation`, one acting on no value, as the wire's JSON (ADR 0099).

        The way down to an operation the SDK does not generate. `params`
        are sent and the result answered as on the wire, in snake_case.
        `timeout` is sent as the operation's own; interrupting the call
        cancels it. `form` optionally overrides the naming form the engine
        renders error messages and `fix` hints in (e.g. `"tool"` for
        Framework adapters). It is never retried, and raises `closed` once
        the Connection is closed.
        """
        sent = raw_params(operation, params, timeout, form=form)
        try:
            return self._loop.call(
                functools.partial(self._connection.raw, operation, sent)
            )
        except LoopStopped:
            raise closed_error(operation) from None

    def explain_settings(
        self, keys: Iterable[str] | None = None
    ) -> SettingsExplanation:
        """What the Connection runs with (ADR 0083), as `config explain` shows it.

        Shows each setting's effective value, the layer that set it and the
        layer that locked it, from the built-in defaults, the Operator policy,
        user configuration, the project configuration given and the run layer:
        the Connection's own settings with the run values given over them, a
        live Run's as it opened when `run_id` names one, or an open Session's
        over its Run's and Connection's when `session_id` names one; and lists
        the keys only the other Product honours as that Product's.

        It explains each setting under `keys`, each a key or a prefix of keys
        such as `timeout`, every one when left out, with the origin that set
        it too. The Connection's own `settings` are what each Run it starts
        inherits. Raises `closed` once the Connection is closed.
        """
        explaining = functools.partial(
            self._connection.explain_settings, None if keys is None else list(keys)
        )
        try:
            return self._loop.call(explaining)
        except LoopStopped:
            raise closed_error("config.explain") from None

    def convert(self, params: ConvertParams) -> ConvertResult:
        """Converts caller-supplied Base64 bytes (HTML or PDF) offline.

        Converts caller-supplied Base64 bytes (HTML or PDF) offline into text,
        Markdown, fields, or per-page/layout views with zero network, browser,
        Run, or persistence.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        try:
            return self._loop.call(functools.partial(self._connection.convert, params))
        except LoopStopped:
            raise closed_error("document.convert") from None

    @property
    def schedules(self) -> Schedules:
        """The Schedules of the engine's major: create, list and get each one.

        Spec 589. Reached without a round trip.
        """
        return self._schedules

    @property
    def identities(self) -> Identities:
        """The Saved identities of the engine's major: list, import, delete and export.

        ADRs 0035 and 0056. Reached without a round trip.
        """
        return self._identities

    def close(self) -> None:
        """Closes the Connection; idempotent, from any thread.

        Closes every Run it opened first, stopping one still running, cancels
        the calls in flight, and stops an Attached engine, waiting for it.
        Any later call fails with `closed`; a later close raises the first
        one's failure.
        """
        with self._close_lock:
            if not self._closed:
                try:
                    self._loop.call(self._connection.close)
                except LoopStopped:
                    # An interrupted close stopped the loop after the close ended.
                    pass
                except Exception as failure:
                    self._close_failure = failure
                finally:
                    self._closed = True
                    self._loop.stop()
        if self._close_failure is not None:
            raise self._close_failure

    def __enter__(self) -> Self:
        """Holds the Connection for a `with` block, which closes it."""
        return self

    def __exit__(self, *_: object) -> None:
        """Closes the Connection."""
        self.close()


def sync_connection_parts(
    connection: Connection,
) -> tuple[PrivateLoop, ClientConnection]:
    """Returns a sync `Connection`'s internal `(PrivateLoop, ClientConnection)`."""
    return (
        connection._loop,  # pyright: ignore[reportPrivateUsage]
        connection._connection,  # pyright: ignore[reportPrivateUsage]
    )
