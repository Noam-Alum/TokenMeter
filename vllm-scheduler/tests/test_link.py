import json
import logging
import queue
import socket
import tempfile
import threading
import unittest
from pathlib import Path
from unittest import mock

from tokenmeter_scheduler import link as link_module
from tokenmeter_scheduler.link import Link
from tokenmeter_scheduler.rules import Rules
from test_rules import A, B, EXAMPLES, rule, snapshot, update

TIMEOUT_SECS = 5


class TokenMeter:
    """The other end of the socket."""

    def __init__(self, path: Path) -> None:
        path.unlink(missing_ok=True)
        self._listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self._listener.settimeout(TIMEOUT_SECS)
        self._listener.bind(str(path))
        self._listener.listen()
        self._connection = None

    def accept(self) -> "TokenMeter":
        self.hang_up()
        self._connection, _ = self._listener.accept()
        self._connection.settimeout(TIMEOUT_SECS)
        self._lines = self._connection.makefile("r")
        return self

    def receive(self) -> dict:
        return json.loads(self._lines.readline())

    def send(self, message: dict) -> None:
        self._connection.sendall(json.dumps(message).encode() + b"\n")

    def hang_up(self) -> None:
        if self._connection is not None:
            self._lines.close()
            self._connection.close()
            self._connection = None

    def close(self) -> None:
        self.hang_up()
        self._listener.close()


class Connection(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.path = Path(folder.name) / "scheduler.sock"
        logging.disable(logging.WARNING)
        self.addCleanup(logging.disable, logging.NOTSET)
        self.tokenmeter = TokenMeter(self.path)
        self.addCleanup(self.tokenmeter.close)
        self.rules = Rules(epoch="e")
        self.applied: queue.Queue = queue.Queue()
        self.link = Link(str(self.path), {"epoch": "e"}, self.apply)
        for name in ("RETRY_SECS", "MAX_RETRY_SECS"):
            patch = mock.patch.object(link_module, name, 0.01)
            patch.start()
            self.addCleanup(patch.stop)

    def apply(self, message: dict) -> int:
        version = self.rules.apply(message)
        self.applied.put(version)
        return version

    def connect(self) -> dict:
        self.link.start()
        return self.tokenmeter.accept().receive()

    def test_starts_with_what_the_engine_has(self):
        self.link.added(A, 10)
        self.link.first_token(A)
        self.link.moved_out(A)
        self.link.added(B, 20)
        self.link.finished(B)
        hello = self.connect()
        self.assertEqual((hello["type"], hello["epoch"]), ("hello", "e"))
        self.assertEqual(
            hello["requests"],
            [{"id": A, "tokens": 10, "first_token": True, "in_memory": False}],
        )

    def test_writes_what_tokenmeter_reads(self):
        expected = EXAMPLES["from_plugin"]
        hello = {k: v for k, v in expected[0].items() if k not in ("type", "requests")}
        figures = {k: v for k, v in expected[6].items() if k != "type"}
        self.rules = Rules(epoch="e1")
        self.link = Link(str(self.path), hello, self.apply)
        self.link.added("a", 100)
        self.link.first_token("a")
        self.link.moved_out("a")
        received = [self.connect()]

        self.link.added("b", 200)
        self.link.first_token("b")
        self.link.moved_out("b")
        self.link.brought_back("b")
        self.link.finished("b")
        # Nothing is known about it any more.
        self.link.moved_out("b")
        self.link.stats(**figures)
        received += [self.tokenmeter.receive() for _ in range(6)]
        first, second = EXAMPLES["to_plugin"]
        self.tokenmeter.send(first)
        self.tokenmeter.send(second | {"version": 3})
        received += [self.tokenmeter.receive() for _ in range(2)]
        self.assertEqual(received, expected)

    def test_confirms_rules_after_they_are_in_force(self):
        self.connect()
        self.tokenmeter.send(snapshot(4, rule(A)))
        self.tokenmeter.send(update(5, remove=[A]))
        self.assertEqual(self.tokenmeter.receive(), {"type": "ack", "version": 4})
        self.assertEqual(self.tokenmeter.receive(), {"type": "ack", "version": 5})
        self.assertEqual(self.rules.by_id, {})

    def test_asks_once_for_everything_after_a_gap(self):
        self.connect()
        self.tokenmeter.send(snapshot(1, rule(A)))
        self.assertEqual(self.tokenmeter.receive()["version"], 1)
        self.tokenmeter.send(update(3))
        self.tokenmeter.send(update(4))
        self.assertEqual(self.tokenmeter.receive(), {"type": "resync"})
        self.tokenmeter.send(snapshot(5, rule(A)))
        self.assertEqual(self.tokenmeter.receive(), {"type": "ack", "version": 5})

    def test_keeps_the_rules_and_connects_again(self):
        self.connect()
        self.tokenmeter.send(snapshot(1, rule(A)))
        self.tokenmeter.receive()
        self.tokenmeter.hang_up()
        self.link.added(B, 20)
        hello = self.tokenmeter.accept().receive()
        self.assertEqual([request["id"] for request in hello["requests"]], [B])
        self.assertIn(A, self.rules.by_id)

    def test_drops_a_connection_it_cannot_understand(self):
        self.connect()
        for broken in (snapshot(1, epoch="other"), {"type": "surprise"}):
            self.tokenmeter.send(broken)
            self.assertEqual(self.tokenmeter._lines.readline(), "")
            self.tokenmeter.accept().receive()
        self.assertIsNone(self.rules.version)

    def test_waits_for_tokenmeter_to_start(self):
        self.tokenmeter.close()
        self.link.start()
        threading.Event().wait(0.05)
        self.tokenmeter = TokenMeter(self.path)
        self.addCleanup(self.tokenmeter.close)
        self.assertEqual(self.tokenmeter.accept().receive()["type"], "hello")


if __name__ == "__main__":
    unittest.main()
