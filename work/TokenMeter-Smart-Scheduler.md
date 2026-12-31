# TokenMeter smart scheduling engine

**Architecture draft · One client stream across multiple vLLM generations**

When two requests compete for a single slot, TokenMeter lets A generate for a bounded turn, saves its exact token prefix, runs B, then continues A. The client keeps its original HTTP connection. A scheduling boundary stays internal to the gateway.

## 1. When to switch

This draft uses **vSlot** for a TokenMeter execution permit backed by one unit of vLLM sequence capacity. Each **request** owns its context and may resume on any free vSlot on the same compatible backend. A shared queue lets the scheduler move a waiting request to any available vSlot.

| Symbol | Meaning |
| --- | --- |
| `S` | Fixed number of vSlots, equal to `max_num_seqs` for one serving engine |
| `R` | Running requests plus new and paused requests ready to generate, each counted once |
| `BAND` | `S − bound_slots`, including a cancelling slot among the bound slots until termination is confirmed |
| `contention` | `R / S`, using total capacity even when BAND is zero |

**Enable smart scheduling when `R > S`.** With the earlier terminology where each active request was called a vSlot, the same test reads `active_vSlots > max_num_seqs`.

| Situation | Dispatch rule |
| --- | --- |
| `R = 0` | Leave slots free. |
| `0 < R ≤ S` | Give each runnable request a slot. Renew its turn immediately if no one is waiting. |
| `R > S` | Reevaluate the group, user and request at every release. A paused request stays eligible. |

**A second request can arrive mid-generation.** The gateway cannot lower the output cap on an HTTP POST already in progress. For replayable requests, collect IDs from the first chunk and set a full-window cap even when A starts alone. B can then compete at A’s next boundary. This costs an extra POST for each full window while A runs alone. With an uncapped first POST, B could wait for A’s entire answer.

## 2. Components and ownership

| Component | Responsibility |
| --- | --- |
| Gateway | Record arrival before authentication, look up the authenticated principal in `ActivePolicy.current()`, open one client response and handle disconnects. Keep authentication outside the scheduling logic. |
| Endpoint scheduler | One Tokio task per engine owns the slot count, queues, fairness counters and turn numbers. Dispatch only when a permit is free. Use a single owner across replicas serving the same engine. |
| vLLM adapter | Discover capacity, measure output T/s, check replay support and run each streamed POST. Send deltas and terminal events tagged with request ID and turn number. |
| Request context | Keep the original prompt IDs, appended output IDs, generation settings, remaining limits and parser state in bounded RAM. Keep context while queued and release it at termination. |
| Stream adapter | Decode new tokens, reconstruct tool calls, preserve one response ID and emit only new client events. Use bounded buffering per client so one slow connection cannot block scheduling. |

Connect the scheduler to the authenticated Axum router in `crates/tokenmeter/src/gateway.rs`. Keep allocation math independent of HTTP so tests can use a simulated clock. Each request follows `queued → running → paused → running → finished`. Only running or cancelling work holds a permit.

## 3. How long a turn lasts

At startup, read `vllm_config.scheduler_config.max_num_seqs` using `GET /server_info?config_format=json` on builds that expose it. Verify a positive value before opening admissions. Run the configured probe directly against vLLM, keeping all slots occupied for `probe.measure_secs`. Divide total generated tokens by elapsed seconds. Log the aggregate and average per-slot output rates. Recount runnable requests at dispatch and refresh rate estimates from full-load measurements.

```toml
[scheduler]
window-sec = 1.0  # Illustrative starting point for experiments
```

```text
slot_tps       = measured_endpoint_tps / S
slot_capacity  = slot_tps × window_sec
contention     = R / S
turn_budget    = max(1, floor(slot_capacity / max(1, contention)))
upstream_limit = min(turn_budget, remaining_output, remaining_context)
```

Resolve the overall output limit once from the client request or the model’s normal default. Subtract generated tokens across all turns. End the logical request when either remaining limit reaches zero. Recompute the budget only for the next POST.

For one slot delivering an illustrative 36 T/s and a one-second window, one runnable request gets up to 36 tokens per turn, two get 18 each, and four get 9 each. The window estimates decode time. Prompt processing, network latency and cache misses can extend the gap between turns.

## 4. Who runs next

At each release, the allocator chooses a group, then a user, then one queued request.

1. **Group.** Satisfy demand up to each group’s `promised_tps` percentage of endpoint capacity. Restore missed promises on released slots by group priority. Redistribute surplus by priority among groups with positive promises and unmet demand, then split any remainder equally among active out-of-BAND groups.
2. **User.** Treat the group’s entire current share, including borrowed capacity, as 100%. Split it among active members by priority, redistributing unusable shares. Count each identity once.
3. **Request.** Rotate through that user’s ready requests. Resume each from its own checkpoint. A borrower keeps its current turn until it ends.

Track how much output each backlogged group and user is owed. For each new output token, credit all active groups by their current shares and debit the group that generated it by one. Within that group, do the same for its members. Favor the largest eligible shortfall and break ties by longest wait. Reserve outstanding turn budgets during concurrent dispatch and reduce each reservation as actual tokens arrive. Release unused reservations at turn end. Idle users cannot bank credit. Replayed input never counts as generated output.

For CP at 30% of a 100 T/s endpoint, priorities 2 and 5 yield 8.57 and 21.43 T/s. If CP borrows the entire endpoint, they yield 28.57 and 71.43 T/s. Opening more requests changes rotation within that user’s allocation.

## 5. Save and resume a request

Key each checkpoint by the gateway request ID. Two requests from the same user have independent checkpoints. The slot can serve B as soon as A’s upstream turn ends.

```text
RequestContext
  identity     request_id, user_id, group_id, model_revision, turn_number
  prefix       token_ids: Vec<u32>, original_prompt_len
  limits       original_output_limit, context_limit, first_token_deadline
  generation   sampling_settings, stop_rules, tool_definitions
  stream       response_id, emitted_cursor, decoder_state, parser_state
```

Store the prompt once at the start of the vector and append output in place. The saved prefix is the full vector. Its length minus `original_prompt_len` is the generated count. A process restart ends these in-memory sessions.

```mermaid
sequenceDiagram
    participant A as Client A
    participant T as TokenMeter
    participant V as vLLM
    participant B as Client B
    A->>T: Stream a stock lookup
    B->>T: Stream a short answer
    T->>V: A · Chat Completions with a turn cap
    V-->>T: Prompt IDs and output IDs through LAB-1
    V-->>T: Internal length and DONE
    Note over A,T: A stays connected with its prefix saved
    T->>V: B · Chat Completions
    V-->>T: Text deltas and stop
    T-->>B: Stream text and finish B
    T->>V: A · Completions with all saved IDs
    V-->>T: Remaining digits and closing tags, then stop
    T-->>A: One complete lookup_stock call for LAB-101
```

### First turn

Forward the original messages, tools and compatible sampling settings to `/v1/chat/completions`. Set `stream: true`, `return_token_ids: true` and `stream_options.include_usage: true` internally. Map the calculated budget to `max_completion_tokens` or the supported `max_tokens` alias. The client supplies no new fields.

Save the original `prompt_token_ids` once. Append every `choices[0].token_ids` delta in order, including chunks whose visible `delta` is empty. Track a separate cursor for client output. A single SSE event can carry zero, one or several tokens.

### Every continuation

```text
POST /v1/completions
prompt                       = original_prompt_ids ++ all_generated_ids
add_special_tokens           = false
return_token_ids             = true
stream                       = true
stream_options.include_usage = true
max_tokens                   = recomputed_upstream_limit
```

Here `++` concatenates integer arrays. Reuse the same model, tokenizer, adapter and compatible decoding settings. Do not apply the chat template again. Verify the echoed prompt against the checkpoint and append only the new output IDs. Commit each turn once and discard late events from superseded turns.

**What the Qwen capture established.** The first POST returned 225 prompt IDs and 18 generated IDs ending in `LAB-1`, with no visible tool arguments. B streamed `red green blue`. A’s next POST supplied all 243 IDs and generated 13 more, starting with `01` and completing the call. A’s logical usage was 225 input and 31 output tokens. The lab reconstructed the tool call in the client. This design moves that work into the gateway.

### Deciding whether to requeue

| Upstream event | Gateway action |
| --- | --- |
| Scheduler cap reached, verified IDs, progress made and both limits still positive | Consume the upstream terminal events, commit the prefix, release the slot and requeue. Keep A’s stream open. |
| Natural stop or complete tool call with a valid terminal signal | Flush any remaining client events, finish once and discard the context. |
| Original output limit or model context exhausted | End with the endpoint’s normal length indication, even if a call is incomplete. |
| Missing IDs, ambiguous truncation, zero progress or lost upstream stream | Stop replay. Report the failure through the client protocol and reconcile upstream termination before reusing the slot. Never silently restart from the beginning. |
| Client disconnect or expiration | Remove queued work immediately. Cancel running work and release its permit only after confirmed termination. |

A `length` event alone is insufficient evidence of an internal slice. Check the sent cap, actual generated count and remaining limits. Finish reading usage and terminal events before reassigning the slot. If a client requests 25 tokens and the first turn uses 18, the next turn may generate at most 7.

## 6. What the client sees

- **Ordinary text.** Forward safe text as it becomes available. Keep one incremental decoder across turns so UTF-8 characters and stop strings can span boundaries. Suppress internal role restarts, IDs, usage and `[DONE]` events. Send one final finish reason, one usage summary if requested and one `[DONE]` for Chat Completions.
- **Tool calls.** Keep a model-specific parser across turns. Buffer unfinished tool syntax. After a valid terminal event, validate the name and arguments and emit one standard tool call with a stable call ID and `finish_reason: "tool_calls"`. The client executes the tool. Waiting for the result consumes no slot. Its follow-up with the tool result is a new request.
- **Deadline.** Start one 15-minute timer at arrival. Only the first generated token ends it. Authentication, queueing, SSE headers and scheduling boundaries never reset it. Record time to first visible content separately because tool syntax may be buffered.
- **Cleanup.** Bound queue depth, checkpoint memory and output buffers. Remove state on completion, cancellation or failure. Exclude prompt text, token arrays and tool arguments from routine logs.

## 7. Compatibility and validation

Start with single-sequence streaming completions, plain text, unconstrained JSON text and the tested Qwen tool format. Check each model and endpoint before enabling replay. For requests that cannot be replayed safely, schedule the original stream as one uninterrupted turn. This can delay other users. For multi-sequence work, count each sequence toward demand and reserve all required permits together. Keep `/v1/responses` and its `max_output_tokens` semantics intact until a compatible event adapter is tested. Also verify constrained decoding, reasoning and multimodal state separately before enabling replay.

The earlier Qwen attempt to submit an incomplete assistant message through Responses returned HTTP 400. The successful replay used raw Completions. Each continuation is a new inference request. Token IDs preserve the sequence prefix. The model’s sampling state, parser state and GPU cache are separate. Sampled continuations may diverge from an uninterrupted run. Prefix caching can reduce replay cost, but correctness must survive a cache miss.

### Acceptance tests

- [ ] With one slot and equal weights, queue B after A starts. B runs before long-running A completes. A resumes without duplicated or missing text. Repeat with B already queued.
- [ ] Reproduce the captured `LAB-101` call across a mid-argument cut. Assert one valid call, one call ID and no premature execution. Repeat with JSON, multibyte text and a split stop string.
- [ ] The client’s output limit holds across several turns. A natural early stop releases unused capacity. Missing IDs and zero progress cannot create a retry loop.
- [ ] Pass the BAND walkthrough in section 4.4 and all three allocation examples in section 5. Extra requests from one user earn no extra weight. Under load, bound sequence permits never exceed `S`.
- [ ] Test disconnects while queued, running and paused. Check deadline expiry before generation, cancellation acknowledgement and exactly-once slot release.
- [ ] Compare uninterrupted streaming against 0.25, 0.5, 1 and 2-second windows at 1, 2, 4 and 8 runnable requests per slot. Measure first visible output, p95 gap between deltas, logical output T/s, allocation error, replayed prompt tokens and memory. Select the window from the tradeoff between responsiveness and throughput.

## Design references

- TokenMeter developer specification, sections 3–5
- Local HTTP/SSE captures 08–17 and 19
- vLLM documentation for [server information](https://docs.vllm.ai/en/v0.16.0/api/vllm/entrypoints/serve/instrumentator/server_info/), [sequence capacity](https://docs.vllm.ai/en/stable/api/vllm/config/scheduler/), [streamed token IDs](https://docs.vllm.ai/en/v0.15.0/api/vllm/entrypoints/openai/completion/protocol/) and [prefix caching](https://docs.vllm.ai/en/stable/features/automatic_prefix_caching/).
