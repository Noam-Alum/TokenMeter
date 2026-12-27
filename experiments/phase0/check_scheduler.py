"""Exercise pinned upstream methods in isolation with simulated model output.

Run with Python 3.12+ and the root of a trusted vLLM 0.35.0 checkout.
No engine, CUDA, inference, or real block allocator is used by this test.
"""

import ast
from collections import deque
from contextlib import nullcontext
import __future__
import hashlib
import os
from pathlib import Path
from statistics import median
import sys
import tempfile
import time
from types import SimpleNamespace as NS
from unittest.mock import patch


def methods(path, blob, name, names, base=object):
    data = path.read_bytes().replace(b"\r\n", b"\n")
    if hashlib.sha1(b"blob %d\0" % len(data) + data).hexdigest() != blob:
        raise ValueError(f"Expected vLLM 0.35.0 Git blob {blob} for {path}")
    cls = next(
        n
        for n in ast.parse(data).body
        if isinstance(n, ast.ClassDef) and n.name == name
    )
    cls.bases = [ast.Name(id="Base", ctx=ast.Load())]
    cls.body = [
        n for n in cls.body if isinstance(n, ast.FunctionDef) and n.name in names
    ]
    assert {n.name for n in cls.body} == set(names)
    module = ast.fix_missing_locations(ast.Module(body=[cls], type_ignores=[]))
    scope = dict(
        Base=base,
        time=time,
        deque=deque,
        RequestQueue=list,
        PauseState=NS(PAUSED_ALL=1, UNPAUSED=0),
        RequestStatus=NS(RUNNING=1, PREEMPTED=2),
        record_function_or_nullcontext=nullcontext,
        CachedRequestData=NS,
        SchedulerOutput=output,
    )
    exec(
        compile(module, str(path), "exec", flags=__future__.annotations.compiler_flag),
        scope,
    )
    return scope[name]


def output(**kwargs):
    return NS(
        **kwargs,
        has_structured_output_requests=False,
        pending_structured_output_tokens=False,
        has_structured_output_spec_decode=False,
    )


def load(root):
    path = root / "vllm/v1"
    sched = methods(
        path / "core/sched/scheduler.py",
        "e27b0ab855abf1151c8001f0a75ffd00b735bb65",
        "Scheduler",
        {
            "schedule",
            "_make_cached_request_data",
            "_needs_no_more_steps",
            "_ec_transfer_pending",
            "_reserve_prefill_lookahead",
            "get_request_counts",
            "_get_new_block_ids_to_zero",
            "_get_encoder_input_updates",
            "_update_after_schedule",
            "_preempt_request",
            "_request_blocks_can_be_freed",
            "_free_request_blocks",
        },
    )
    async_sched = methods(
        path / "core/sched/async_scheduler.py",
        "142c82e84c918ac521f6f9b3a535632ed8c25034",
        "AsyncScheduler",
        {"_update_after_schedule"},
        sched,
    )
    worker = methods(
        path / "worker/gpu/model_runner.py",
        "8b3678ccf27327dea2dd33fc8b2d4a4ea672515d",
        "GPUModelRunner",
        {"finish_requests"},
    )
    return async_sched, worker


class Request:
    num_computed_tokens = 128
    num_in_flight_tokens = num_output_tokens = num_output_placeholders = 0
    num_output_placeholder_steps = next_decode_eligible_step = num_preemptions = 0
    num_stale_output_tokens = 0
    is_prefill_chunk = has_encoder_inputs = use_structured_output = False
    drop_stale_output = False
    spec_token_ids = ()
    status = 1

    def __init__(self, i):
        self.request_id = str(i)

    @property
    def num_tokens(self):
        return 129 + self.num_output_tokens

    num_tokens_with_spec = num_tokens


def run(scheduler, worker, count, steps, rotate):
    s = scheduler()
    s.running = [Request(i) for i in range(count)]
    s.requests = {r.request_id: r for r in s.running}
    freed, removed = [], []
    w = worker()
    w.pooling_runner = w.speculator = None
    w._remove_request = removed.append
    blocks = NS(get_block_ids=lambda **kw: None)
    s.kv_cache_manager = NS(
        new_step_starts=lambda: None,
        free=freed.append,
        get_block_ids=lambda i: ([int(i)],),
        allocate_slots=lambda *a, **kw: blocks,
        take_boundary_state_offloads=dict,
        take_new_block_ids=list,
        take_kv_cache_block_copies=lambda: ([], []),
    )
    s.encoder_cache_manager = NS(
        get_freed_mm_hashes=list, take_events=list, free=lambda r: None
    )
    s.scheduler_config = NS(
        max_num_batched_tokens=1024,
        enable_chunked_prefill=False,
        max_async_kv_loads_per_step=0,
        max_num_inflight_kv_loads=0,
    )
    s.vllm_config = NS(profiler_config=NS(profiler=None), speculative_config=None)
    s.current_step = s._pause_state = s.num_lookahead_tokens = s.num_spec_tokens = 0
    s.max_num_encoder_input_tokens = s.num_waiting_for_streaming_input = 0
    s.num_prefill_lookahead = s._encoder_cache_epoch = 0
    s.max_num_scheduled_tokens = 1024
    s.max_model_len = 32768
    s.num_sampled_tokens_per_step = s.decode_stagger = 1
    s.max_num_active_reqs = s.max_num_running_reqs = count
    s.defer_block_free = s.needs_kv_cache_zeroing = s.skip_idle_steps = s.use_pp = False
    s.collect_stats = s.can_skip_drafts = s.cache_aware_window = False
    s.need_mamba_block_aligned_split = False
    s.ec_connector = s.connector = s.lora_config = s.aux_output_connector = None
    s.pp_microbatch_cap = s.dynamic_sd_lookup = None
    s.waiting = deque()
    s.kv_holding_waiting = deque()
    s.async_kv_waiting = deque()
    s._pending_encoder_input_ids = {}
    s.deferred_waiting, s._inflight_prefills, s._kv_transfer_req_ids = (
        set(),
        set(),
        set(),
    )
    s.finished_req_ids, s.reset_preempted_req_ids = set(), set()
    timings = []
    for i in range(steps):
        start = time.perf_counter_ns()
        out = s.schedule()
        timings.append(time.perf_counter_ns() - start)
        w.finish_requests(out)
        expected = (
            {(i * 20 + j) % count for j in range(20)} if rotate else set(range(20))
        )
        assert {int(x) for x in out.num_scheduled_tokens} == expected
        assert out.total_num_scheduled_tokens == 20 and not (freed or removed)
        for r in s.running:
            assert r.num_in_flight_tokens == int(int(r.request_id) in expected)
            # Simulate immediate delivery of one decode token per selected sequence.
            r.num_output_tokens += r.num_in_flight_tokens
            r.num_in_flight_tokens = r.num_output_placeholders = (
                r.num_output_placeholder_steps
            ) = 0
            assert r.num_computed_tokens == 128 + r.num_output_tokens
    assert all(r.num_output_tokens == steps * 20 // count for r in s.running)
    # Positive control: vLLM preemption must take the release/removal path.
    s.waiting = NS(prepend_request=lambda r: None)
    victim = s.running.pop()
    s._preempt_request(victim, time.monotonic())
    w.finish_requests(
        NS(finished_req_ids=set(), preempted_req_ids=s.reset_preempted_req_ids)
    )
    assert (
        freed == [victim]
        and removed == [victim.request_id]
        and victim.num_computed_tokens == 0
    )
    return median(timings[100:]) / 1000


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Run with assertions enabled")
    base, worker = load(Path(sys.argv[1]))

    with patch.dict(
        sys.modules, {"vllm.v1.core.sched.async_scheduler": NS(AsyncScheduler=base)}
    ):
        from tm_phase0 import AuditScheduler, RotationScheduler

    with tempfile.TemporaryDirectory() as tmp:
        trace = Path(tmp) / "trace"
        with patch.dict(os.environ, TM_PHASE0_TRACE=str(trace)):
            run(AuditScheduler, worker, 100, 200, True)
        assert len(trace.read_text().splitlines()) == 200
        print("PASS audit trace with simulated block IDs")

    for count, rotate in [(20, False), (100, True), (37, True)]:
        steps = count * (2000 // count)
        t = run(RotationScheduler if rotate else base, worker, count, steps, rotate)
        print(
            f"PASS {count} resident, 20 selected for {steps} steps, "
            f"{steps * 20 // count} steps per request, median schedule {t:.1f} us"
        )
