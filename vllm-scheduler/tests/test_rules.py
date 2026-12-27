import json
import unittest
from pathlib import Path

from tokenmeter_scheduler.rules import CLASSES, OutOfOrder, Rules, wire_id

A, B = "a" * 32, "b" * 32

# One example of every message. TokenMeter's tests read the same file, so both
# sides keep to one format.
EXAMPLES = json.loads(
    (
        Path(__file__).parents[2] / "crates/tokenmeter/tests/fixtures/messages.json"
    ).read_text()
)


def rule(name: str, **changes) -> dict:
    return {
        "id": name,
        "user": "alon",
        "arrival": 1,
        "share": 0.5,
        "class": "extra",
        "turn_secs": 5.0,
    } | changes


def snapshot(version: int, *requests: dict, **changes) -> dict:
    return {
        "type": "snapshot",
        "epoch": "e",
        "version": version,
        "limit": 4,
        "timing": {
            "start_protect_secs": 1,
            "max_pause_secs": 2,
            "reconnect_limit_secs": 3,
        },
        "requests": list(requests),
    } | changes


def update(version: int, *changed: dict, remove=(), **changes) -> dict:
    return {
        "type": "update",
        "epoch": "e",
        "version": version,
        "limit": 5,
        "set": list(changed),
        "remove": list(remove),
    } | changes


class WireId(unittest.TestCase):
    def test_is_found_in_every_form_vllm_gives_a_request(self):
        for name in (
            f"chatcmpl-{A}-1a2b3c4d",
            f"cmpl-{A}-0-1a2b3c4d",
            f"1_chatcmpl-{A}-1a2b3c4d",
            f"my-id-{A}-1a2b3c4d",
            f"{A}_0-1a2b3c4d",
        ):
            self.assertEqual(wire_id(name), A, name)

    def test_is_the_last_one_when_the_client_sent_a_similar_id(self):
        self.assertEqual(wire_id(f"chatcmpl-{B}-{A}-1a2b3c4d"), A)

    def test_is_missing_from_a_request_that_came_another_way(self):
        self.assertIsNone(wire_id("chatcmpl-hello-1a2b3c4d"))
        self.assertIsNone(wire_id(f"chatcmpl-{A}f-1a2b3c4d"))


class Updates(unittest.TestCase):
    def setUp(self):
        self.rules = Rules(epoch="e")

    def test_change_only_what_they_name(self):
        self.rules.apply(snapshot(7, rule(A), rule(B)))
        self.assertEqual(self.rules.apply(update(8, rule(A, share=1.0))), 8)
        self.assertEqual(self.rules.of(f"x-{A}").share, 1.0)
        self.assertEqual(self.rules.of(f"x-{B}").share, 0.5)
        self.assertEqual(self.rules.limit, 5)
        self.rules.apply(update(9, remove=[A]))
        self.assertIsNone(self.rules.of(f"x-{A}"))
        self.assertEqual(self.rules.timing.max_pause_secs, 2)

    def test_snapshot_replaces_everything(self):
        self.rules.apply(snapshot(1, rule(A)))
        self.rules.apply(snapshot(5, rule(B)))
        self.assertEqual(list(self.rules.by_id), [B])

    def test_with_a_gap_or_without_a_snapshot_are_refused(self):
        with self.assertRaises(OutOfOrder):
            self.rules.apply(update(1, rule(A)))
        self.rules.apply(snapshot(1, rule(A)))
        for version in (1, 3):
            with self.assertRaises(OutOfOrder):
                self.rules.apply(update(version, remove=[A]))
        self.assertEqual((self.rules.version, self.rules.limit), (1, 4))
        self.assertIn(A, self.rules.by_id)

    def test_are_read_as_tokenmeter_writes_them(self):
        rules = Rules(epoch="e1")
        first, second = EXAMPLES["to_plugin"]
        self.assertEqual(rules.apply(first), 1)
        self.assertEqual((rules.limit, rules.timing.max_pause_secs), (60, 14400))
        self.assertEqual(CLASSES[rules.by_id["a"].rank], "assured")
        self.assertEqual(rules.apply(second), 2)
        self.assertEqual((rules.limit, set(rules.by_id)), (59, {"b", "c"}))
        self.assertEqual(rules.by_id["b"].share, 0.5)
        self.assertIsNone(rules.by_id["b"].max_output_tokens)
        self.assertEqual(rules.by_id["c"].max_output_tokens, 20000)

    def test_that_are_broken_change_nothing(self):
        self.rules.apply(snapshot(1, rule(A)))
        broken = rule(B)
        del broken["share"]
        for message, error in (
            (update(2, broken), KeyError),
            (update(2, rule(B, **{"class": "unknown"})), ValueError),
            (update(2, rule(B), epoch="other"), ValueError),
            (snapshot(2, timing={"unknown": 1}), TypeError),
        ):
            with self.assertRaises(error):
                self.rules.apply(message)
            self.assertEqual((self.rules.version, list(self.rules.by_id)), (1, [A]))


if __name__ == "__main__":
    unittest.main()
