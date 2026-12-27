"""An engine around vLLM's real scheduler, with a pretended model and clock."""

from __future__ import annotations

from collections import deque
from unittest import mock

from tokenmeter_scheduler import scheduler as plugin
from vllm.v1.core.single_type_kv_cache_manager import FullAttentionManager
from vllm.v1.kv_cache_interface import KVCacheConfig, KVCacheGroup, ManagerConfig
from upstream import SamplingParams, Settings
from vllm.v1.request import Request, RequestStatus

BLOCK = 16


def settings(blocks: int, max_num_seqs: int = 64) -> Settings:
    return Settings(
        scheduler_config=Settings(
            policy="fcfs",
            async_scheduling=True,
            max_num_seqs=max_num_seqs,
            max_num_batched_tokens=4096,
            long_prefill_token_threshold=0,
            enable_chunked_prefill=True,
            scheduler_reserve_full_isl=True,
            watermark=0.0,
            cache_aware_admission_window=0,
        ),
        cache_config=Settings(num_gpu_blocks=blocks, enable_prefix_caching=False),
        model_config=Settings(
            model="a-model", max_model_len=4096, runner_type="generate"
        ),
        parallel_config=Settings(
            data_parallel_index=0,
            data_parallel_size=1,
            decode_context_parallel_size=1,
            pipeline_parallel_size=1,
        ),
        observability_config=Settings(),
        profiler_config=Settings(),
        aux_output_config=Settings(enabled=False),
        ec_manager_config=Settings(get_encoder_cache_manager_obj=lambda: None),
        max_concurrent_batches=2,
        max_in_flight_tokens=4096,
        num_scheduled_spec_tokens=0,
        num_lookahead_tokens=0,
        num_prefill_lookahead_tokens=0,
        num_hash_lookahead_tokens=0,
    )


class RecordingLink:
    """Takes the place of the socket and keeps the plugin's reports."""

    def __init__(self, path: str, hello: dict, apply) -> None:
        self.path, self.hello, self.apply = path, hello, apply
        self.events: list[tuple] = []
        self.figures: list[dict] = []

    def start(self) -> None:
        pass

    def added(self, name: str, tokens: int) -> None:
        self.events.append(("added", name, tokens))

    def stats(self, **figures) -> None:
        self.figures.append(figures)

    def __getattr__(self, event: str):
        if event not in ("first_token", "moved_out", "brought_back", "finished"):
            raise AttributeError(event)
        return lambda name: self.events.append((event, name))


class Engine:
    """Steps like vLLM's engine loop: one step ahead of the model's output."""

    def __init__(
        self,
        blocks: int = 1000,
        step_secs: float = 0.01,
        config=None,
        link: type = RecordingLink,
    ) -> None:
        self.now = 1000.0
        self.step_secs = step_secs
        self.version = 0
        self.outputs: dict[str, list[int]] = {}
        self.ended: dict[str, str] = {}
        self._queue: deque = deque()
        grammars = Settings(accept_tokens=lambda request, tokens: True)
        # One null block is reserved by the pool.
        group = KVCacheGroup(
            {}, ManagerConfig(FullAttentionManager, FullAttentionManager.Params()), BLOCK
        )
        with (
            mock.patch.object(plugin, "Link", link),
            mock.patch.object(KVCacheConfig, "__post_init__", lambda self: None),
        ):
            cache = KVCacheConfig(blocks + 1, [], [group])
            cache.needs_kv_cache_zeroing = False
            with mock.patch.multiple(KVCacheConfig, has_mamba_layers=False):
                self.scheduler = plugin.TokenMeterScheduler(
                    config or settings(blocks), cache, grammars, BLOCK
                )
        self.link = self.scheduler._link

    @property
    def epoch(self) -> str:
        return self.link.hello["epoch"]

    def snapshot(self, limit: int, *rules: dict, **timing: float) -> None:
        self.version += 1
        times = {
            "start_protect_secs": 0.0,
            "max_pause_secs": 14400.0,
            "reconnect_limit_secs": 7200.0,
        }
        self.link.apply(
            {
                "type": "snapshot",
                "epoch": self.epoch,
                "version": self.version,
                "limit": limit,
                "timing": times | timing,
                "requests": list(rules),
            }
        )

    def add(self, request_id: str, prompt: int = 16, max_tokens: int = 4000) -> Request:
        request = Request(
            request_id, [1] * prompt, SamplingParams(max_tokens), None
        )
        self.outputs[request_id] = []
        self.scheduler.add_request(request)
        return request

    def abort(self, request_id: str) -> None:
        self.scheduler.finish_requests(request_id, RequestStatus.FINISHED_ABORTED)

    def step(self) -> list[str]:
        """Schedules one step and handles the output of the one before.
        Returns the requests in the new step."""
        with mock.patch.object(plugin.time, "monotonic", lambda: self.now):
            output = self.scheduler.schedule()
            # A prompt that is not complete yet produces no token.
            tokens = {
                name: [] if self.scheduler.requests[name].is_prefill_chunk else [7]
                for name in output.num_scheduled_tokens
            }
            self._queue.append((output, tokens))
            self.now += self.step_secs
            if len(self._queue) == 2 or not output.num_scheduled_tokens:
                self._finish_step(*self._queue.popleft())
        return list(output.num_scheduled_tokens)

    def _finish_step(self, output, tokens: dict[str, list[int]]) -> None:
        model_output = Settings(
            req_ids=list(tokens),
            req_id_to_index={name: i for i, name in enumerate(tokens)},
            sampled_token_ids=list(tokens.values()),
            pooler_output=None,
            prompt_logprobs_dict={},
            prompt_token_id_logprobs_dict={},
        )
        for group in self.scheduler.update_from_output(output, model_output).values():
            for item in group.outputs or []:
                self.outputs[item.request_id].extend(item.new_token_ids)
                if item.finish_reason is not None:
                    self.ended[item.request_id] = str(item.finish_reason)

    def run(self, steps: int) -> list[list[str]]:
        return [self.step() for _ in range(steps)]


def rule(name: str, share: float = 1.0, **changes) -> dict:
    return {
        "id": name,
        "user": "alon",
        "arrival": 0,
        "share": share,
        "class": "assured",
        "turn_secs": 0.0,
    } | changes
