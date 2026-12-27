"""The connection to TokenMeter: a Unix socket with one JSON object per line.

It runs in threads of its own, so a decode step never waits for it.
"""

from __future__ import annotations

import contextlib
import json
import logging
import queue
import socket
import threading
import time
from collections.abc import Callable

from .rules import OutOfOrder

logger = logging.getLogger("vllm.tokenmeter")

RETRY_SECS = 1.0
MAX_RETRY_SECS = 30.0


class Link:
    """Reports to TokenMeter and hands its rules to `apply`, which returns
    the version that is in force afterwards.

    Keeps its own record of the engine's requests, because a new connection
    starts with the complete list, and the engine may be idle at that time.
    """

    def __init__(self, path: str, hello: dict, apply: Callable[[dict], int]) -> None:
        self._path = path
        self._hello = hello
        self._apply = apply
        self._lock = threading.Lock()
        self._requests: dict[str, dict] = {}
        self._outbox: queue.SimpleQueue | None = None
        self._problem = ""
        self._got_rules = False

    def start(self) -> None:
        threading.Thread(target=self._run, name="tokenmeter", daemon=True).start()

    # Called by the engine.

    def added(self, name: str, tokens: int) -> None:
        with self._lock:
            self._requests[name] = {
                "id": name,
                "tokens": tokens,
                "first_token": False,
                "in_memory": True,
            }
            self._send({"type": "added", "id": name, "tokens": tokens})

    def first_token(self, name: str) -> None:
        self._change("first_token", name, first_token=True)

    def moved_out(self, name: str) -> None:
        self._change("moved_out", name, in_memory=False)

    def brought_back(self, name: str) -> None:
        self._change("brought_back", name, in_memory=True)

    def finished(self, name: str) -> None:
        with self._lock:
            if self._requests.pop(name, None) is not None:
                self._send({"type": "finished", "id": name})

    def stats(self, **figures: float) -> None:
        with self._lock:
            self._send({"type": "stats", **figures})

    def _change(self, event: str, name: str, **state: bool) -> None:
        with self._lock:
            request = self._requests.get(name)
            if request is not None:
                request.update(state)
                self._send({"type": event, "id": name})

    def _send(self, message: dict) -> None:
        # Without a connection the record is enough.
        if self._outbox is not None:
            self._outbox.put(message)

    # The connection's threads.

    def _run(self) -> None:
        delay = RETRY_SECS
        while True:
            self._got_rules = False
            try:
                with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
                    sock.connect(self._path)
                    self._session(sock)
                self._report_problem("TokenMeter closed the connection")
            except (OSError, ValueError, KeyError, TypeError) as error:
                self._report_problem(f"no connection to TokenMeter: {error!r}")
            # Refused for good, by another version for example: ask less often.
            delay = RETRY_SECS if self._got_rules else min(delay * 2, MAX_RETRY_SECS)
            time.sleep(delay)

    def _report_problem(self, problem: str) -> None:
        if problem != self._problem:
            self._problem = problem
            logger.warning("%s; the last rules stay in force", problem)

    def _session(self, sock: socket.socket) -> None:
        """Talks until TokenMeter closes the connection."""
        outbox: queue.SimpleQueue = queue.SimpleQueue()
        with self._lock:
            requests = [dict(request) for request in self._requests.values()]
            outbox.put({"type": "hello", **self._hello, "requests": requests})
            self._outbox = outbox
        writer = threading.Thread(
            target=self._write, args=(sock, outbox), name="tokenmeter-out", daemon=True
        )
        writer.start()
        resyncing = False
        try:
            with sock.makefile("r", encoding="utf-8") as lines:
                for line in lines:
                    message = json.loads(line)
                    try:
                        version = self._apply(message)
                    except OutOfOrder as error:
                        # Updates sent before the snapshot arrives fail, too.
                        if not resyncing:
                            logger.warning("asking for all rules again: %s", error)
                            outbox.put({"type": "resync"})
                        resyncing = True
                        continue
                    if not self._got_rules:
                        logger.info("connected to TokenMeter at %s", self._path)
                        self._problem = ""
                    self._got_rules, resyncing = True, False
                    outbox.put({"type": "ack", "version": version})
        finally:
            with self._lock:
                self._outbox = None
            outbox.put(None)
            hang_up(sock)
            writer.join()

    @staticmethod
    def _write(sock: socket.socket, outbox: queue.SimpleQueue) -> None:
        try:
            while (message := outbox.get()) is not None:
                sock.sendall(json.dumps(message).encode() + b"\n")
        except OSError:
            hang_up(sock)


def hang_up(sock: socket.socket) -> None:
    """Wakes both threads, whatever they are waiting for."""
    with contextlib.suppress(OSError):
        sock.shutdown(socket.SHUT_RDWR)
