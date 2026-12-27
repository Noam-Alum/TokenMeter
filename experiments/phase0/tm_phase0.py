"""vLLM 0.35.0 only. Use --scheduler-cls tm_phase0.RotationScheduler."""

import os
from pathlib import Path

from vllm.v1.core.sched.async_scheduler import AsyncScheduler

from rotation import RotateDecode


class RotationScheduler(RotateDecode, AsyncScheduler):
    """Experimental fixed-width rotation. No network or policy handling."""


class AuditScheduler(RotationScheduler):
    """Check allocator ownership during pauses. Run separately from timing."""

    def schedule(self, throttle_prefills=False):
        ids = {r.request_id for r in self.running if not r.is_prefill_chunk}
        held = {i: self.kv_cache_manager.get_block_ids(i) for i in ids}
        result = super().schedule(throttle_prefills)
        if result.preempted_req_ids:
            raise RuntimeError("KV preemption during resident-only test")
        selected = ids.intersection(result.num_scheduled_tokens)
        if len(selected) > self.width:
            raise RuntimeError("Decode width exceeded")
        parked = ids - selected
        for i in parked:
            if not any(held[i]) or held[i] != self.kv_cache_manager.get_block_ids(i):
                raise RuntimeError("Lost parked KV allocation")
        if len(ids) == 100 and len(selected) == self.width:
            with Path(os.environ["TM_PHASE0_TRACE"]).open("a") as trace:
                print(
                    self.current_step, len(ids), len(selected), len(parked), file=trace
                )
        return result
