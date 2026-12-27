"""vLLM's scheduler, selecting requests by TokenMeter's rules.

vLLM keeps doing everything else: batching, prefill, memory and output. Three
of its internals are used, all checked against version 0.35.0:

- A running request is left out of a step, but keeps its memory, while its
  ``next_decode_eligible_step`` lies in the future.
- When memory runs out, vLLM moves out the last request in ``running``, so
  that list is sorted.
- ``_handle_blocked_waiting_request`` decides whether a waiting request may
  start.
"""

from __future__ import annotations

import os
import threading
import time
import uuid
from importlib.metadata import version

from vllm.outputs import RequestError
from vllm.platforms import current_platform
from vllm.v1.core.sched.async_scheduler import AsyncScheduler
from vllm.v1.request import RequestStatus

from .link import Link
from .rules import PROTOCOL, Rule, Rules, wire_id
from .turns import Turns

VLLM_VERSION = "0.35.0"
SOCKET_VARIABLE = "TOKENMETER_SOCKET"
DEFAULT_SOCKET = "/run/tokenmeter/scheduler.sock"

STATS_INTERVAL_SECS = 0.5
NEVER = 1 << 62


class TokenMeterScheduler(AsyncScheduler):
    """Selects the requests of each step by the last complete rules.

    Until TokenMeter has sent rules, and for requests it did not send, nothing
    runs: such requests are paused, and ended after the reconnect limit.
    """

    def __init__(self, *args, **kwargs) -> None:
        super().__init__(*args, **kwargs)
        self._refuse_unsupported()
        self._rules = Rules(epoch=uuid.uuid4().hex)
        # Held while a step is put together. The link applies rules between.
        self._rules_lock = threading.Lock()
        self._turns = Turns()
        # Engine requests by TokenMeter's id; several when a client asks for
        # more than one answer.
        self._parts: dict[str, set[str]] = {}
        self._awaiting_first_token: set[str] = set()
        self._moved_out: set[str] = set()
        self._unknown_since: dict[str, float] = {}
        self._stats_since = 0.0
        self._stats_steps = 0
        self._stats_seconds = 0.0
        self._stats_active = 0
        self._stats_memory_waits = 0
        self._last_step: tuple[float, int] | None = None
        pool = self.kv_cache_manager.block_pool
        self._link = Link(
            os.environ.get(SOCKET_VARIABLE, DEFAULT_SOCKET),
            {
                "protocol": PROTOCOL,
                "replica": self.parallel_config.data_parallel_index,
                "epoch": self._rules.epoch,
                "setup": self._setup(),
                "max_sequences": self.max_num_active_reqs,
                "block_size": self.block_size,
                "blocks_total": pool.num_gpu_blocks,
            },
            self._apply,
        )
        self._link.start()

    def _setup(self) -> dict[str, str]:
        """What the speed depends on. TokenMeter compares it with the server
        its benchmark was made on."""
        model, parallel = self.vllm_config.model_config, self.parallel_config
        setup = {
            "vllm": VLLM_VERSION,
            "model": model.model,
            "dtype": model.dtype,
            "quantization": model.quantization,
            "gpu": current_platform.get_device_name(),
            "tensor_parallel_size": parallel.tensor_parallel_size,
            "data_parallel_size": parallel.data_parallel_size,
        }
        return {name: str(value) for name, value in setup.items()}

    def _refuse_unsupported(self) -> None:
        """Stops vLLM at startup instead of scheduling wrongly later."""
        installed = version("vllm")
        config = self.scheduler_config
        problems = {
            f"vLLM {VLLM_VERSION}, not {installed}": (
                installed.split("+")[0] != VLLM_VERSION
            ),
            "--scheduling-policy fcfs": config.policy != "fcfs",
            "asynchronous scheduling": not config.async_scheduling,
            "no speculative decoding": (
                self.vllm_config.speculative_config is not None
            ),
            "no pipeline parallelism": self.parallel_config.pipeline_parallel_size > 1,
            "no cache-aware reordering": bool(self.cache_aware_window),
        }
        needed = [need for need, violated in problems.items() if violated]
        if needed:
            raise ValueError(f"the TokenMeter scheduler needs {'; '.join(needed)}")

    def _apply(self, message: dict) -> int:
        with self._rules_lock:
            return self._rules.apply(message)

    # One step.

    def schedule(self, throttle_prefills: bool = False):
        with self._rules_lock:
            now = time.monotonic()
            self._measure(now)
            rules = {name: self._rules.of(name) for name in self.requests}
            paused = self._pause(now, rules)
            self._sort_queues(now, rules)
            eligible = [(r, r.next_decode_eligible_step) for r in paused]
            for request in paused:
                request.next_decode_eligible_step = NEVER
            try:
                output = super().schedule(throttle_prefills)
            finally:
                for request, step in eligible:
                    request.next_decode_eligible_step = step
            self._record(now, output)
        return output

    def _pause(self, now: float, rules: dict[str, Rule | None]) -> list:
        """The running requests that are left out of the next step.

        A request that starts in this step is not counted yet: whether vLLM
        has the memory for it is only known afterwards. The step can so be
        larger than the limit by the requests that just start.
        """
        for name, request in self.requests.items():
            if not request.is_finished():
                self._apply_rule(request, rules[name], now)
        runnable: dict[str, Rule] = {}
        for request in self.running:
            rule = rules[request.request_id]
            if rule is not None and not self._needs_no_more_steps(request):
                runnable[request.request_id] = rule
        chosen = self._turns.select(
            now, runnable, self._rules.limit, self._rules.timing
        )
        return [r for r in self.running if r.request_id not in chosen]

    def _apply_rule(self, request, rule: Rule | None, now: float) -> None:
        """Limits the request's output, or ends it when it has been without
        a rule for too long."""
        name = request.request_id
        if rule is None:
            since = self._unknown_since.setdefault(name, now)
            if now - since >= self._rules.timing.reconnect_limit_secs:
                # vLLM ends these with an error when it handles the output.
                self.grammar_compile_error_reqs[name] = RequestError(
                    code="service_unavailable",
                    message="The request was interrupted. Please try again.",
                    retryable=True,
                )
            return
        self._unknown_since.pop(name, None)
        if rule.max_output_tokens is not None:
            request.max_tokens = min(request.max_tokens, rule.max_output_tokens)

    def _sort_queues(self, now: float, rules: dict[str, Rule | None]) -> None:
        """Running requests by how long they keep their memory, waiting ones
        by who gets memory first."""
        turns, timing = self._turns, self._rules.timing

        def keep(request) -> tuple:
            name = request.request_id
            return turns.keep_order(name, rules[name], now)

        def first(request) -> tuple:
            overdue = turns.is_overdue(request.request_id, now, timing)
            return (not overdue, keep(request))

        self.running.sort(key=keep)
        waiting = list(self.waiting)
        ordered = sorted(waiting, key=first)
        if any(a is not b for a, b in zip(waiting, ordered)):
            self.waiting.remove_requests(waiting)
            for request in reversed(ordered):
                self.waiting.prepend_request(request)

    def _handle_blocked_waiting_request(self, request) -> bool:
        if self._rules.of(request.request_id) is None:
            return False
        return super()._handle_blocked_waiting_request(request)

    def _record(self, now: float, output) -> None:
        """Notes what vLLM made of the step, and reports moves."""
        for name in output.preempted_req_ids:
            if (known := wire_id(name)) is not None:
                self._moved_out.add(name)
                self._link.moved_out(known)
        for new in output.scheduled_new_reqs:
            name = new.req_id
            rule = self._rules.of(name)
            if rule is None:
                continue
            if name in self._moved_out:
                self._moved_out.discard(name)
                self._turns.bring_back(name, rule, now, self._rules.timing)
                self._link.brought_back(wire_id(name))
            else:
                self._turns.start(name, rule, now, self._rules.timing)
        self._stats_memory_waits += self._is_short_of_memory(output)
        self._turns.ran(now, output.num_scheduled_tokens)
        self._last_step = (now, len(output.num_scheduled_tokens))

    def _is_short_of_memory(self, output) -> bool:
        """Whether a request that may run was left waiting by a step that had
        room for it. Only memory (or a place for its LoRA) can be missing."""
        tokens = min(
            self.max_num_scheduled_tokens, self.scheduler_config.max_num_batched_tokens
        )
        return (
            output.total_num_scheduled_tokens < tokens
            and len(self.running) < self.max_num_active_reqs
            and any(
                request.status in (RequestStatus.WAITING, RequestStatus.PREEMPTED)
                and self._rules.of(request.request_id) is not None
                for request in self.waiting
            )
        )

    def _measure(self, now: float) -> None:
        """Adds up step times and reports them twice a second."""
        if self._last_step is None:
            return
        began, active = self._last_step
        if active:
            self._stats_steps += 1
            self._stats_seconds += now - began
            self._stats_active += active
        if self._stats_steps and now - self._stats_since >= STATS_INTERVAL_SECS:
            self._link.stats(
                steps=self._stats_steps,
                seconds=self._stats_seconds,
                active=self._stats_active / self._stats_steps,
                memory_waits=self._stats_memory_waits,
                blocks_free=self.kv_cache_manager.block_pool.get_num_free_blocks(),
            )
            self._stats_since = now
            self._stats_steps = self._stats_active = self._stats_memory_waits = 0
            self._stats_seconds = 0.0

    # The life of a request.

    def add_request(self, request) -> None:
        name = request.request_id
        is_new = name not in self.requests
        super().add_request(request)
        known = wire_id(name)
        if not is_new or known is None:
            return
        parts = self._parts.setdefault(known, set())
        parts.add(name)
        self._awaiting_first_token.add(name)
        if len(parts) == 1:
            self._link.added(known, request.num_prompt_tokens)

    def update_from_output(self, scheduler_output, model_runner_output):
        result = super().update_from_output(scheduler_output, model_runner_output)
        if self._awaiting_first_token:
            ran = scheduler_output.num_scheduled_tokens.keys()
            for name in ran & self._awaiting_first_token:
                request = self.requests.get(name)
                if request is not None and request.num_output_tokens:
                    self._awaiting_first_token.discard(name)
                    self._link.first_token(wire_id(name))
        return result

    def _free_request(self, request, *args, **kwargs):
        result = super()._free_request(request, *args, **kwargs)
        name = request.request_id
        self._turns.end(name)
        if not self.requests:
            # The engine now sleeps; that time belongs to no step.
            self._last_step = None
        self._awaiting_first_token.discard(name)
        self._moved_out.discard(name)
        self._unknown_since.pop(name, None)
        known = wire_id(name)
        parts = self._parts.get(known)
        if parts is not None:
            parts.discard(name)
            if not parts:
                del self._parts[known]
                self._link.finished(known)
        return result
