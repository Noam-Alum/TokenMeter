"""The rules TokenMeter sends, and how updates to them are applied."""

from __future__ import annotations

import re
from dataclasses import dataclass, field
from functools import lru_cache

# Version of the messages; TokenMeter must speak the same one.
PROTOCOL = 1

# Classes from the first to be kept running to the last.
CLASSES = ("assured", "extra", "borrowed", "priority_zero")

# TokenMeter names each request with 32 hex digits. vLLM adds a prefix, a
# suffix, and whatever id the client sent, which may look the same: the last
# match is TokenMeter's.
_WIRE_ID = re.compile(r"(?<![0-9a-f])[0-9a-f]{32}(?![0-9a-f])")


# Remembered, because every step asks for every request in memory.
@lru_cache(maxsize=1 << 14)
def wire_id(request_id: str) -> str | None:
    """TokenMeter's name for an engine request, if it came from there."""
    matches = _WIRE_ID.findall(request_id)
    return matches[-1] if matches else None


@dataclass(frozen=True)
class Rule:
    """How one request is treated."""

    user: str
    # Arrival order: lower is older.
    arrival: int
    # Part of the steps each sequence of the request is selected in, 0 to 1.
    share: float
    # Index into CLASSES.
    rank: int
    # How long it runs after it is brought back into memory.
    turn_secs: float
    max_output_tokens: int | None

    @classmethod
    def parse(cls, message: dict) -> Rule:
        return cls(
            user=message["user"],
            arrival=message["arrival"],
            share=message["share"],
            rank=CLASSES.index(message["class"]),
            turn_secs=message["turn_secs"],
            max_output_tokens=message.get("max_output_tokens"),
        )


@dataclass(frozen=True)
class Timing:
    """Times in seconds. The defaults hold until TokenMeter connects."""

    start_protect_secs: float = 2
    max_pause_secs: float = 4 * 60 * 60
    reconnect_limit_secs: float = 2 * 60 * 60


class OutOfOrder(Exception):
    """An update does not follow the rules in force."""


@dataclass
class Rules:
    """The last complete rules. They stay in force without a connection."""

    epoch: str
    version: int | None = None
    # Requests selected per step.
    limit: int = 0
    timing: Timing = field(default_factory=Timing)
    by_id: dict[str, Rule] = field(default_factory=dict)

    def apply(self, message: dict) -> int:
        """Applies a snapshot or an update completely, or raises and changes
        nothing. Returns the new version."""
        if message["epoch"] != self.epoch:
            raise ValueError("rules are for another engine process")
        version = message["version"]
        if message["type"] == "snapshot":
            by_id = {rule["id"]: Rule.parse(rule) for rule in message["requests"]}
            timing = Timing(**message["timing"])
        elif message["type"] == "update":
            if self.version is None or version != self.version + 1:
                raise OutOfOrder(f"version {version} does not follow {self.version}")
            by_id = dict(self.by_id)
            for name in message["remove"]:
                by_id.pop(name, None)
            by_id.update((rule["id"], Rule.parse(rule)) for rule in message["set"])
            timing = self.timing
        else:
            raise ValueError(f"unknown message type {message['type']!r}")
        self.limit = int(message["limit"])
        self.version, self.timing, self.by_id = version, timing, by_id
        return version

    def of(self, request_id: str) -> Rule | None:
        """The rule of an engine request; None means it must be paused."""
        return self.by_id.get(wire_id(request_id) or "")
