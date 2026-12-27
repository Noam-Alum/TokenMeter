"""Whose turn it is: which requests are selected in the next step.

One step gives every selected request one token. When more requests are
resident than may be selected, they take turns so that each is selected in
its share of the time. Without contention everyone is selected and nothing is
accounted for, so nobody saves up a claim while there is room.
"""

from __future__ import annotations

from collections.abc import Iterable, Mapping
from dataclasses import dataclass

from .rules import Rule, Timing

# A share this close to one means: selected in every step.
WHOLE = 1.0 - 1e-6


@dataclass
class Turn:
    """What is remembered about one resident request."""

    user: str
    # Steps it is owed; negative after getting more.
    credit: float = 0.0
    # It runs until then, whatever others are owed.
    protected_until: float = float("-inf")
    # It runs until then unless an assured request needs the position.
    turn_until: float = float("-inf")
    # When it was last selected.
    last_ran: float = 0.0


class Turns:
    """Chooses the requests of each step. Times are monotonic seconds."""

    def __init__(self) -> None:
        self._turns: dict[str, Turn] = {}
        self._ran: frozenset[str] = frozenset()
        self._contended = False

    def start(self, name: str, rule: Rule, now: float, timing: Timing) -> None:
        """A request got its place in memory for the first time."""
        self._turns[name] = Turn(
            user=rule.user,
            protected_until=now + timing.start_protect_secs,
            last_ran=now,
        )

    def bring_back(self, name: str, rule: Rule, now: float, timing: Timing) -> None:
        """A request is in memory again after it lost its place."""
        if name not in self._turns:
            self.start(name, rule, now, timing)
        turn = self._turns[name]
        turn.turn_until = now + rule.turn_secs
        turn.last_ran = now

    def end(self, name: str) -> None:
        """A request is over. What it was owed, or got too much, passes to
        the same user's other requests; without any it is forgotten."""
        ended = self._turns.pop(name, None)
        if ended is None or not ended.credit:
            return
        others = [turn for turn in self._turns.values() if turn.user == ended.user]
        for turn in others:
            turn.credit += ended.credit / len(others)

    def select(
        self, now: float, runnable: Mapping[str, Rule], limit: int, timing: Timing
    ) -> set[str]:
        """The requests that may run in the next step: at most `limit`, or
        one that is protected if the limit is zero."""
        self._account(runnable)
        for name, rule in runnable.items():
            if name not in self._turns:
                # Resident before its rule arrived.
                self.start(name, rule, now, timing)
            if self.is_overdue(name, now, timing):
                self._turns[name].protected_until = now + timing.start_protect_secs
        self._contended = len(runnable) > limit
        if not self._contended:
            return set(runnable)

        def urgency(name: str) -> tuple:
            rule, turn = runnable[name], self._turns[name]
            if now < turn.protected_until:
                return (0, 0.0, rule.arrival)
            if rule.share >= WHOLE:
                return (1, 0.0, rule.arrival)
            if now < turn.turn_until:
                return (2, 0.0, rule.arrival)
            # Without a share it only gets what nobody else can use.
            return (3 if rule.share > 0 else 4, -turn.credit, rule.arrival)

        order = sorted(runnable, key=urgency)
        if limit == 0 and now < self._turns[order[0]].protected_until:
            # Other engines have all the positions. The first seconds of a
            # request and the end of the longest pause are due all the same.
            limit = 1
        return set(order[:limit])

    def ran(self, now: float, names: Iterable[str]) -> None:
        """Records which requests the step launched at `now` contains."""
        self._ran = frozenset(names)
        for name in self._ran:
            if name in self._turns:
                self._turns[name].last_ran = now

    def keep_order(self, name: str, rule: Rule | None, now: float) -> tuple:
        """Sorts requests by how long they keep their place in memory; the
        last one loses it first."""
        if rule is None:
            return (5, 0, 0)
        turn = self._turns.get(name)
        if turn is not None and now < turn.protected_until:
            return (0, 0, rule.arrival)
        if rule.rank == 0:
            return (1, 0, rule.arrival)
        if turn is not None and now < turn.turn_until:
            return (2, 0, rule.arrival)
        return (3, rule.rank, rule.arrival)

    def is_overdue(self, name: str, now: float, timing: Timing) -> bool:
        """Whether a request has been waiting for the longest allowed pause."""
        turn = self._turns.get(name)
        return turn is not None and now - turn.last_ran >= timing.max_pause_secs

    def _account(self, runnable: Mapping[str, Rule]) -> None:
        """Settles the last step: everyone is owed their share of it, and
        those who ran have had all of it. Requests that are selected in every
        step take no turns and are left out.

        Steps count, not their time: a step gives one token however long it
        takes, and a share is a share of the tokens."""
        if not self._contended:
            for turn in self._turns.values():
                turn.credit = 0.0
            return
        owed = {
            name: rule.share
            for name, rule in runnable.items()
            if name in self._turns and rule.share < WHOLE
        }
        ran = [name for name in self._ran if name in owed]
        shares = sum(owed.values())
        if not ran or shares <= 0:
            return
        # Scaled to the service there was, so that credits stay around zero
        # and a new request, which starts there, is neither ahead nor behind.
        scale = len(ran) / shares
        for name, share in owed.items():
            self._turns[name].credit += share * scale
        for name in ran:
            self._turns[name].credit -= 1.0
