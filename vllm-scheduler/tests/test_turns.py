import unittest
from collections import Counter

from tokenmeter_scheduler.rules import CLASSES, Rule, Timing
from tokenmeter_scheduler.turns import Turns

# A power of two, so that adding up times is exact.
STEP = 1 / 64
TIMING = Timing(start_protect_secs=0, max_pause_secs=1000)


def rule(share: float, arrival: int = 0, user: str = "", kind="extra", turn=0.0) -> Rule:
    return Rule(user or str(arrival), arrival, share, CLASSES.index(kind), turn, None)


class Engine:
    """Runs what is selected. A step takes `slow` times as long for every
    named request in it."""

    def __init__(
        self,
        rules: dict[str, Rule],
        limit: int,
        timing: Timing = TIMING,
        slow: dict[str, int] | None = None,
    ):
        self.turns, self.rules = Turns(), rules
        self.limit, self.timing, self.now = limit, timing, 0.0
        self.steps: Counter[str] = Counter()
        self.last: set[str] = set()
        self.slow = slow or {}
        for name in rules:
            self.turns.start(name, rules[name], self.now, timing)

    def run(self, seconds: float) -> Counter[str]:
        before = self.steps.copy()
        for _ in range(round(seconds / STEP)):
            self.last = self.turns.select(self.now, self.rules, self.limit, self.timing)
            self.turns.ran(self.now, self.last)
            self.steps.update(self.last)
            self.now += STEP * max(self.slow.get(name, 1) for name in self.last or [""])
        return self.steps - before


class Shares(unittest.TestCase):
    def assert_shares(self, steps: Counter, seconds: float, expected: dict):
        for name, share in expected.items():
            self.assertAlmostEqual(steps[name] * STEP / seconds, share, delta=0.01, msg=name)

    def test_everyone_runs_while_there_is_room(self):
        engine = Engine({"a": rule(0.1), "b": rule(0.1)}, limit=2)
        self.assertEqual(engine.run(1), {"a": 64, "b": 64})

    def test_each_is_selected_in_its_share_of_the_steps(self):
        shares = {"a": 1.0, "b": 0.8, "c": 0.7, "d": 0.3, "e": 0.2}
        rules = {name: rule(share, i) for i, (name, share) in enumerate(shares.items())}
        engine = Engine(rules, limit=3)
        self.assert_shares(engine.run(20), 20, shares)

    def test_a_slow_step_counts_as_one_token(self):
        # Steps with "a" take five times as long and still give one token.
        shares = {"a": 0.5, "b": 0.3, "c": 0.2}
        rules = {name: rule(share, i) for i, (name, share) in enumerate(shares.items())}
        engine = Engine(rules, limit=1, slow={"a": 5})
        self.assert_shares(engine.run(20), 20, shares)

    def test_pauses_stay_short(self):
        # A quarter share means about every fourth step, not long blocks.
        rules = {name: rule(0.25, i) for i, name in enumerate("abcd")}
        engine = Engine(rules, limit=1)
        engine.run(1)
        recent = []
        for _ in range(40):
            engine.run(STEP)
            recent += engine.last
        for start in range(37):
            self.assertEqual(set(recent[start : start + 4]), set("abcd"))

    def test_new_shares_take_effect_without_old_debts(self):
        engine = Engine({"a": rule(1.0, 0), "b": rule(0.5, 1), "c": rule(0.5, 2)}, limit=2)
        engine.run(100)
        engine.rules = {"a": rule(0.5, 0), "b": rule(1.0, 1), "c": rule(0.5, 2)}
        self.assert_shares(engine.run(4), 4, {"a": 0.5, "b": 1.0, "c": 0.5})

    def test_nothing_is_saved_up_while_there_is_room(self):
        engine = Engine({"a": rule(0.5, 0), "b": rule(0.5, 1)}, limit=2)
        engine.run(10)
        engine.limit = 1
        self.assert_shares(engine.run(4), 4, {"a": 0.5, "b": 0.5})

    def test_without_a_share_it_only_gets_spare_steps(self):
        engine = Engine({"a": rule(0.0, 0), "b": rule(0.5, 1), "c": rule(0.5, 2)}, limit=1)
        self.assertEqual(engine.run(2)["a"], 0)

    def test_a_limit_of_zero_selects_nobody(self):
        self.assertEqual(Engine({"a": rule(1.0)}, limit=0).run(1), Counter())


class Precedence(unittest.TestCase):
    def test_a_started_request_runs_at_first_and_pays_later(self):
        timing = Timing(start_protect_secs=2, max_pause_secs=1000)
        engine = Engine({"a": rule(0.9, 0), "b": rule(0.1, 1)}, 1, TIMING)
        engine.run(1)
        del engine.rules["b"]
        engine.turns.end("b")
        engine.rules["c"] = rule(0.1, 2)
        engine.timing = timing
        engine.turns.start("c", engine.rules["c"], engine.now, timing)
        self.assertEqual(engine.run(2)["c"], 128)
        later = engine.run(18)
        self.assertEqual(later["c"], 0)
        self.assertGreater(engine.run(10)["c"], 40)

    def test_a_request_brought_back_keeps_its_turn(self):
        rules = {"a": rule(0.9, 0), "b": rule(0.1, 1, turn=5)}
        engine = Engine(rules, limit=1)
        engine.turns.bring_back("b", rules["b"], engine.now, TIMING)
        self.assertEqual(engine.run(5)["b"], 320)
        self.assertEqual(engine.run(5)["b"], 0)

    def test_an_assured_request_goes_before_a_turn(self):
        rules = {"a": rule(1.0, 1, kind="assured"), "b": rule(0.1, 0, turn=5)}
        engine = Engine(rules, limit=1)
        engine.turns.bring_back("b", rules["b"], engine.now, TIMING)
        self.assertEqual(engine.run(1), {"a": 64})

    def test_the_longest_pause_ends_with_a_run(self):
        timing = Timing(start_protect_secs=1, max_pause_secs=10)
        engine = Engine({"a": rule(1.0, 0), "b": rule(0.0, 1)}, 1, TIMING)
        engine.timing = timing
        self.assertEqual(engine.run(10)["b"], 0)
        self.assertEqual(engine.run(1)["b"], 64)
        self.assertEqual(engine.run(9.5)["b"], 0)

    def test_the_longest_pause_ends_even_without_a_position(self):
        timing = Timing(start_protect_secs=1, max_pause_secs=10)
        engine = Engine({"a": rule(0.0, 0), "b": rule(0.0, 1)}, 0, TIMING)
        engine.timing = timing
        self.assertEqual(engine.run(10), Counter())
        self.assertEqual(engine.run(2), {"a": 64, "b": 64})
        self.assertEqual(engine.run(7), Counter())


class Endings(unittest.TestCase):
    def test_what_is_owed_passes_to_the_users_other_requests(self):
        turns = Turns()
        for name, user in (("a", "alon"), ("b", "alon"), ("c", "talya")):
            turns.start(name, rule(0.5, user=user), 0.0, TIMING)
        turns._turns["a"].credit = -3.0
        turns.end("a")
        self.assertEqual(turns._turns["b"].credit, -3.0)
        self.assertEqual(turns._turns["c"].credit, 0.0)
        turns.end("b")
        self.assertEqual(turns._turns["c"].credit, 0.0)

    def test_replacing_requests_gains_nothing(self):
        # Alon starts a new request every second, Talya keeps one.
        engine = Engine({"alon0": rule(0.5, 0, "alon"), "talya": rule(0.5, 1, "talya")}, 1)
        totals: Counter[str] = Counter()
        for i in range(1, 30):
            steps = engine.run(1)
            totals["alon"] += sum(n for name, n in steps.items() if name != "talya")
            totals["talya"] += steps["talya"]
            new = f"alon{i}"
            engine.rules[new] = rule(0.5, i + 1, "alon")
            engine.turns.start(new, engine.rules[new], engine.now, TIMING)
            del engine.rules[f"alon{i - 1}"]
            engine.turns.end(f"alon{i - 1}")
        self.assertAlmostEqual(totals["alon"] / totals["talya"], 1, delta=0.05)


class Memory(unittest.TestCase):
    def test_is_kept_in_the_order_of_the_classes(self):
        turns = Turns()
        timing = Timing(start_protect_secs=2)
        rules = {
            "zero": rule(1, 0, kind="priority_zero"),
            "borrowed": rule(1, 1, kind="borrowed"),
            "young": rule(1, 9, kind="extra"),
            "old": rule(1, 2, kind="extra"),
            "turn": rule(1, 8, kind="borrowed", turn=10),
            "assured": rule(1, 7, kind="assured"),
            "new": rule(1, 10, kind="borrowed"),
        }
        for name in rules:
            turns.start(name, rules[name], 10.0 if name == "new" else 0.0, timing)
        turns.bring_back("turn", rules["turn"], 5.0, timing)
        names = [*rules, "unknown"]
        names.sort(key=lambda name: turns.keep_order(name, rules.get(name), 11.0))
        self.assertEqual(
            names,
            ["new", "assured", "turn", "old", "young", "borrowed", "zero", "unknown"],
        )


if __name__ == "__main__":
    unittest.main()
