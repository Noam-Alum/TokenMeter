"""Isolated decode-rotation experiment for vLLM 0.35.0. No admission policy."""


class RotateDecode:
    """Round-robin over already resident decoders. Leave prefill to vLLM.

    For a one-stage, non-speculative smoke test only. Do not commit a
    scheduling decision after the engine has already allocated its blocks.
    """

    width = 20
    cursor = 0

    def schedule(self, throttle_prefills=False):
        ready = [
            r
            for r in self.running
            if not r.is_prefill_chunk
            and r.next_decode_eligible_step <= self.current_step + 1
        ]
        if len(ready) <= self.width:
            return super().schedule(throttle_prefills)
        start = self.cursor % len(ready)
        self.cursor = (start + self.width) % len(ready)
        stop = start + self.width
        parked = (
            ready[:start] + ready[stop:]
            if stop <= len(ready)
            else ready[stop - len(ready) : start]
        )
        saved = [(r, r.next_decode_eligible_step) for r in parked]
        try:
            for r, _ in saved:
                r.next_decode_eligible_step = self.current_step + 2
            return super().schedule(throttle_prefills)
        finally:
            for r, step in saved:
                r.next_decode_eligible_step = step
