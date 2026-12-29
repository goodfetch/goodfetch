"""Reaching a Daemon again after its link dropped (spec 606).

The backoff between attempts, 250 ms, doubling, capped at 10 s, all within
`timeout.connect`, and what `events.subscribe` is sent again with: after
the last event it read, with the credits it still had. TypeScript's
`reconnect.test.ts` and `resumed-stream.test.ts` are its twins.
"""

import pytest
from goodfetch_collie_client._framing import object_members
from goodfetch_collie_client._relink import ReadItems, ResumedStream, reconnect_delay
from goodfetch_collie_client.listeners import EVENTS, ResumedEvents


def _batch(*positions: int) -> dict[str, object]:
    return {
        "events": [
            {"event": "session.page", "data": {}, "position": position}
            for position in positions
        ]
    }


@pytest.mark.covers("story:11-6")
def test_waits_250_ms_before_the_first_attempt_and_doubles_each_time_up_to_10_s() -> (
    None
):
    """Each attempt waits twice the last, never more than 10 s."""
    delays = [reconnect_delay(attempt, 0, None) for attempt in range(9)]

    assert delays == [0.25, 0.5, 1.0, 2.0, 4.0, 8.0, 10.0, 10.0, 10.0]


@pytest.mark.covers("story:11-6")
def test_gives_up_once_the_next_attempt_would_start_past_timeout_connect() -> None:
    """Counted from the drop: an attempt starting at the bound is not made."""
    assert {
        "inside": reconnect_delay(3, 27.999, 30.0),
        "at_the_end": reconnect_delay(3, 28.0, 30.0),
        "past": reconnect_delay(6, 25.75, 30.0),
    } == {"inside": 2.0, "at_the_end": None, "past": None}


@pytest.mark.covers("story:11-6")
def test_resubscribes_from_the_start_before_any_event_was_read() -> None:
    """No position yet: `{}`, with every credit it granted."""
    resumed = ResumedEvents(None, lambda: "0123456789abcdef")
    resumed.granted(16)

    assert resumed.resumed() == ({}, 16)


@pytest.mark.covers("story:11-6")
def test_resubscribes_after_the_last_event_read_with_the_credits_it_still_had() -> None:
    """Granted less received, after the last position of the engine instance."""
    heard: list[object] = []
    resumed = ResumedEvents(lambda _, params: heard.append(params), lambda: "e1")
    resumed.granted(16)
    resumed.notified(EVENTS, _batch(1, 2))
    resumed.granted(2)
    resumed.notified(EVENTS, _batch(3))

    assert resumed.resumed() == (
        {"after": {"engine_instance": "e1", "position": 3}},
        15,
    )
    assert heard == [_batch(1, 2), _batch(3)]


@pytest.mark.covers("story:11-6")
def test_resumed_events_preserves_run_id_and_initial_after_across_relink() -> None:
    """Preserves `run_id` and other params alongside `after` before and after events."""
    initial: dict[str, object] = {"engine_instance": "eng-0", "position": 1}
    resumed = ResumedEvents(
        None,
        lambda: "eng-1",
        base_params={
            "run_id": "run-42",
            "after": {"engine_instance": "stale", "position": 0},
        },
        initial_after=initial,
    )
    resumed.granted(16)

    # Before any new event, falls back to `initial_after` and keeps `run_id`.
    assert resumed.resumed() == (
        {"run_id": "run-42", "after": {"engine_instance": "eng-0", "position": 1}},
        16,
    )

    # Once an event arrives, advances `after` to the active instance and keeps `run_id`.
    resumed.notified(EVENTS, _batch(5, 6))
    assert resumed.resumed() == (
        {"run_id": "run-42", "after": {"engine_instance": "eng-1", "position": 6}},
        14,
    )


@pytest.mark.covers("story:11-6")
def test_resumed_stream_tracks_records_across_pre_and_post_item_drops() -> None:
    """Keeps `fresh` before any Record; drops `fresh` and sets `after` afterwards."""
    initial: dict[str, object] = {
        "run_id": "nightly",
        "dataset": "products",
        "through": 10,
        "wall": True,
        "fresh": True,
    }

    def read(method: str, params: object) -> ReadItems[int] | None:
        if method != "$/record":
            return None
        members = object_members(params)
        record = None if members is None else object_members(members.get("record"))
        number = None if record is None else record.get("number")
        if isinstance(number, int) and not isinstance(number, bool):
            return ReadItems(count=1, last=number)
        return None

    def resend_params(last: int | None) -> dict[str, object]:
        if last is None:
            return dict(initial)
        continuing = {k: v for k, v in initial.items() if k != "fresh"}
        continuing["after"] = last
        return continuing

    heard: list[tuple[str, object]] = []
    resumed = ResumedStream[int](
        read=read,
        params=resend_params,
        notified=lambda method, params: heard.append((method, params)),
    )
    resumed.granted(16)

    # Non-matching notification does not decrement credits or advance position.
    resumed.notified("$/progress", {"id": 2})
    assert resumed.resumed() == (
        {
            "run_id": "nightly",
            "dataset": "products",
            "through": 10,
            "wall": True,
            "fresh": True,
        },
        16,
    )

    # First Record arrives; link drops -> `fresh` removed, `after` set to 4, credits 15.
    resumed.notified("$/record", {"id": 2, "record": {"number": 4, "value": {}}})
    assert resumed.resumed() == (
        {
            "run_id": "nightly",
            "dataset": "products",
            "through": 10,
            "wall": True,
            "after": 4,
        },
        15,
    )

    # Second link grants 8 more credits and delivers Records 5 and 6 -> second drop
    # advances `after` to 6 with net credits `16 + 8 - 3 = 21`.
    resumed.granted(8)
    resumed.notified("$/record", {"id": 2, "record": {"number": 5, "value": {}}})
    resumed.notified("$/record", {"id": 2, "record": {"number": 6, "value": {}}})
    assert resumed.resumed() == (
        {
            "run_id": "nightly",
            "dataset": "products",
            "through": 10,
            "wall": True,
            "after": 6,
        },
        21,
    )
    assert len(heard) == 4
