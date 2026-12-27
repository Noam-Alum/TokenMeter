"""The plugin on vLLM's own scheduler. Set VLLM_SOURCE to a checkout of vLLM
0.35.0; only its Python files are read."""

import os
import unittest
from collections import Counter
from pathlib import Path

import upstream

SOURCE = os.environ.get("VLLM_SOURCE")
if not SOURCE:
    raise unittest.SkipTest("VLLM_SOURCE is not set")
upstream.install(Path(SOURCE))

from engine import BLOCK, Engine, rule, settings  # noqa: E402
from test_rules import EXAMPLES  # noqa: E402

A, B, C, D = ("a" * 32, "b" * 32, "c" * 32, "d" * 32)


def name(wire: str) -> str:
    return f"chatcmpl-{wire}-1a2b3c4d"


def events(engine: Engine, *kinds: str) -> list[tuple]:
    return [event for event in engine.link.events if event[0] in kinds]


class Selection(unittest.TestCase):
    def test_shares_the_steps(self):
        engine = Engine()
        shares = {A: 1.0, B: 0.5, C: 0.3, D: 0.2}
        for wire in shares:
            engine.add(name(wire))
        engine.snapshot(2, *(rule(w, s, arrival=i) for i, (w, s) in enumerate(shares.items())))
        engine.run(10)
        steps = engine.run(1000)
        self.assertEqual({len(step) for step in steps}, {2})
        counts = Counter(request for step in steps for request in step)
        for wire, share in shares.items():
            self.assertAlmostEqual(counts[name(wire)] / 1000, share, delta=0.01)

    def test_a_pause_loses_and_repeats_no_token(self):
        engine = Engine()
        for wire in (A, B):
            engine.add(name(wire), max_tokens=50)
        engine.snapshot(1, rule(A, 0.7), rule(B, 0.3, arrival=1))
        engine.run(150)
        self.assertEqual(set(engine.ended), {name(A), name(B)})
        self.assertEqual([len(t) for t in engine.outputs.values()], [50, 50])
        self.assertEqual(engine.scheduler.running, [])

    def test_a_pause_keeps_the_memory(self):
        engine = Engine()
        for wire in (A, B):
            engine.add(name(wire), prompt=10 * BLOCK)
        engine.snapshot(1, rule(A, 1.0), rule(B, 0.0, arrival=1))
        engine.run(5)
        pool = engine.scheduler.kv_cache_manager.block_pool
        free = pool.get_num_free_blocks()
        engine.run(BLOCK)
        # Only the running request grows, by one block.
        self.assertEqual(pool.get_num_free_blocks(), free - 1)
        self.assertEqual(events(engine, "moved_out"), [])

    def test_new_rules_take_effect_in_the_next_step(self):
        engine = Engine()
        for wire in (A, B):
            engine.add(name(wire))
        engine.snapshot(1, rule(A, 1.0), rule(B, 0.0, arrival=1))
        engine.run(5)
        self.assertEqual(engine.step(), [name(A)])
        engine.snapshot(1, rule(A, 0.0), rule(B, 1.0, arrival=1))
        self.assertEqual(engine.step(), [name(B)])

    def test_the_output_limit_is_applied(self):
        engine = Engine()
        engine.add(name(A), max_tokens=100)
        engine.snapshot(1, rule(A, max_output_tokens=7))
        engine.run(20)
        self.assertEqual(len(engine.outputs[name(A)]), 7)
        self.assertEqual(list(engine.ended), [name(A)])


class Memory(unittest.TestCase):
    def fill(self, first: dict, second: dict) -> Engine:
        """Two requests that do not fit together for long."""
        engine = Engine(blocks=20)
        for wire in (A, B):
            engine.add(name(wire), prompt=8 * BLOCK, max_tokens=8 * BLOCK)
        engine.snapshot(2, rule(A, **first), rule(B, **second))
        return engine

    def test_is_taken_from_the_lowest_class(self):
        engine = self.fill({"class": "borrowed"}, {"arrival": 1})
        engine.run(60)
        self.assertEqual(events(engine, "moved_out"), [("moved_out", A)])

    def test_is_taken_from_the_youngest_within_a_class(self):
        engine = self.fill({"arrival": 2}, {"arrival": 1})
        engine.run(60)
        self.assertEqual(events(engine, "moved_out"), [("moved_out", A)])

    def test_is_given_back_and_nothing_is_lost(self):
        engine = self.fill({"arrival": 1}, {"arrival": 2})
        engine.run(400)
        self.assertEqual(
            events(engine, "moved_out", "brought_back", "finished"),
            [("moved_out", B), ("finished", A), ("brought_back", B), ("finished", B)],
        )
        self.assertEqual([len(t) for t in engine.outputs.values()], [8 * BLOCK] * 2)

    def test_goes_to_the_highest_class_first(self):
        engine = Engine(blocks=10)
        for wire in (A, B, C):
            engine.add(name(wire), prompt=8 * BLOCK, max_tokens=10)
        engine.snapshot(
            4,
            rule(A, arrival=0, **{"class": "borrowed"}),
            rule(B, arrival=1, **{"class": "extra"}),
            rule(C, arrival=2),
        )
        engine.run(60)
        self.assertEqual(
            events(engine, "finished"),
            [("finished", C), ("finished", B), ("finished", A)],
        )


    def test_waiting_for_it_is_reported(self):
        for blocks, waits in ((10, True), (100, False)):
            engine = Engine(blocks=blocks, step_secs=0.1)
            for wire in (A, B):
                engine.add(name(wire), prompt=8 * BLOCK)
            engine.snapshot(4, rule(A), rule(B, arrival=1))
            engine.run(20)
            reported = sum(figures["memory_waits"] for figures in engine.link.figures)
            self.assertEqual(reported > 0, waits)


class WithoutTokenMeter(unittest.TestCase):
    def test_nothing_runs_before_the_first_rules(self):
        engine = Engine()
        engine.add(name(A))
        self.assertEqual(engine.run(5), [[]] * 5)

    def test_the_last_rules_stay_in_force_and_others_are_held(self):
        engine = Engine()
        engine.add(name(A))
        engine.snapshot(4, rule(A))
        engine.run(3)
        engine.add(name(B))
        engine.add("chatcmpl-direct-1a2b3c4d")
        for step in engine.run(50):
            self.assertEqual(step, [name(A)])

    def test_a_running_request_without_a_rule_is_paused(self):
        engine = Engine()
        engine.add(name(A))
        engine.snapshot(4, rule(A))
        engine.run(3)
        engine.snapshot(4)
        self.assertEqual(engine.run(5), [[]] * 5)
        engine.snapshot(4, rule(A))
        self.assertEqual(engine.step(), [name(A)])

    def test_held_requests_end_with_an_error_after_the_limit(self):
        engine = Engine(step_secs=1)
        engine.add(name(A))
        engine.snapshot(4, rule(A), reconnect_limit_secs=60)
        engine.run(3)
        engine.add("chatcmpl-direct-1a2b3c4d")
        engine.snapshot(4, reconnect_limit_secs=60)
        engine.run(58)
        self.assertEqual(engine.ended, {})
        engine.run(5)
        self.assertEqual(set(engine.ended), {name(A), "chatcmpl-direct-1a2b3c4d"})
        self.assertEqual(engine.scheduler.requests, {})


class Reports(unittest.TestCase):
    def test_follow_a_request_through_its_life(self):
        engine = Engine()
        engine.add(name(A), prompt=30, max_tokens=5)
        engine.snapshot(4, rule(A))
        engine.run(10)
        self.assertEqual(
            engine.link.events, [("added", A, 30), ("first_token", A), ("finished", A)]
        )

    def test_the_first_token_waits_for_a_long_prompt(self):
        config = settings(1000)
        config.scheduler_config.max_num_batched_tokens = 32
        engine = Engine(config=config)
        engine.add(name(A), prompt=100)
        engine.snapshot(4, rule(A))
        engine.run(4)
        self.assertEqual(events(engine, "first_token"), [])
        engine.run(1)
        self.assertEqual(events(engine, "first_token"), [("first_token", A)])

    def test_several_answers_are_one_request(self):
        engine = Engine()
        for i, tokens in enumerate((5, 9)):
            engine.add(f"{i}_{name(A)}", max_tokens=tokens)
        engine.snapshot(4, rule(A))
        engine.run(7)
        self.assertEqual(events(engine, "added", "finished"), [("added", A, 16)])
        engine.run(10)
        self.assertEqual(events(engine, "finished"), [("finished", A)])

    def test_a_cancelled_request_ends_once(self):
        engine = Engine()
        for wire in (A, B):
            engine.add(name(wire))
        engine.snapshot(1, rule(A), rule(B, 0.0, arrival=1))
        engine.run(5)
        for wire in (A, B, B):
            engine.abort(name(wire))
        engine.run(2)
        self.assertEqual(events(engine, "finished"), [("finished", A), ("finished", B)])

    def test_speed_leaves_out_idle_time(self):
        engine = Engine(step_secs=0.01)
        engine.snapshot(4, rule(A), rule(B))
        engine.add(name(A), max_tokens=100)
        engine.run(110)
        engine.now += 3600
        engine.add(name(B), max_tokens=100)
        engine.run(110)
        self.assertGreater(len(engine.link.figures), 1)
        example = EXAMPLES["from_plugin"][6]
        self.assertEqual({"type", *engine.link.figures[0]}, set(example))
        for figures in engine.link.figures:
            self.assertAlmostEqual(figures["seconds"] / figures["steps"], 0.01)
            self.assertEqual(figures["active"], 1)


class Startup(unittest.TestCase):
    def test_introduces_the_engine(self):
        hello = Engine(blocks=99).link.hello
        self.assertEqual(hello["setup"]["vllm"], "0.35.0")
        self.assertEqual(hello["setup"]["model"], "a-model")
        self.assertEqual(hello["setup"]["gpu"], "a-gpu")
        self.assertEqual(hello["setup"]["quantization"], "None")
        self.assertEqual((hello["max_sequences"], hello["block_size"]), (64, BLOCK))
        self.assertEqual(hello["blocks_total"], 100)
        self.assertEqual(len(hello["epoch"]), 32)
        example = EXAMPLES["from_plugin"][0]
        self.assertEqual({"type", "requests", *hello}, set(example))

    def test_refuses_settings_it_cannot_work_with(self):
        for part, change, message in (
            ("scheduler_config", {"policy": "priority"}, "fcfs"),
            ("scheduler_config", {"async_scheduling": False}, "asynchronous"),
            ("parallel_config", {"pipeline_parallel_size": 2}, "pipeline"),
        ):
            config = settings(100)
            for key, value in change.items():
                setattr(getattr(config, part), key, value)
            with self.assertRaisesRegex(ValueError, message):
                Engine(config=config)


if __name__ == "__main__":
    unittest.main()
