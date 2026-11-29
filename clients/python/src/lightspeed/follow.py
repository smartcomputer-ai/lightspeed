"""Reduce a session follow connection to its durable cursor and live drafts."""

from __future__ import annotations

from dataclasses import dataclass, replace
from typing import Any

from .errors import LightspeedTransportError
from .types import SessionDraftChange, SessionDraftItemView, SessionEventView, SessionFollowUpdate


@dataclass(frozen=True)
class SessionFollowState:
    """What a follower holds: the last durable sequence applied and the live drafts in
    display order. Committed events are the caller's to keep."""

    cursor: int = 0
    drafts: tuple[SessionDraftItemView, ...] = ()


@dataclass(frozen=True)
class SessionFollowFrame:
    """One update applied by `follow_session`: the events it committed and the state after it."""

    events: list[SessionEventView]
    state: SessionFollowState


def same_session_draft(a: Any, b: Any) -> bool:
    """Whether two drafts or draft changes name the same live item."""
    return all(a.get(field) == b.get(field) for field in ("runId", "turnId", "generation", "itemId"))


def apply_session_follow_update(state: SessionFollowState, update: SessionFollowUpdate) -> SessionFollowState:
    """Apply one update to the state of the connection it arrived on.

    Render the update's events and the returned drafts together: a frame that commits
    an item also removes its draft. Raises `LightspeedTransportError` when the update
    does not continue the state; reconnect after `state.cursor` with no drafts.
    """
    events, through, changes = update["events"], update["through"]["seq"], update["drafts"]
    if (through - state.cursor != len(events) or
            any(event["cursor"]["seq"] != state.cursor + index for index, event in enumerate(events, 1))):
        raise LightspeedTransportError("Session follow history is not contiguous")
    drafts = list(state.drafts)
    for change in changes:
        _apply_draft_change(drafts, change)
    return replace(state, cursor=through, drafts=tuple(drafts))


def _apply_draft_change(drafts: list[SessionDraftItemView], change: SessionDraftChange) -> None:
    identity: Any = change["item"] if change["type"] == "put" else change
    index = next((i for i, item in enumerate(drafts) if same_session_draft(item, identity)), None)
    if change["type"] == "put":
        if index is None:
            drafts.append(change["item"])
        else:
            drafts[index] = change["item"]
    elif change["type"] == "append":
        if index is None:
            raise LightspeedTransportError("Session follow appended to an unknown draft")
        drafts[index] = {**drafts[index], "text": drafts[index]["text"] + change["text"]}
    elif change["type"] == "remove":
        if index is None:
            raise LightspeedTransportError("Session follow removed an unknown draft")
        del drafts[index]
    else:
        raise LightspeedTransportError("Unknown session draft change")
