# Plan for issue 3: allocator, throughput probe and gateway

> Historical draft. The [scheduler plan and Phase 0 results](issue-3-scheduler-plan.md) supersede the original allocation, probe and pause design.

Status: draft of 14 December 2026. Not approved yet; no code has been changed.

Issue: [Noam-Alum/TokenMeter#3](https://github.com/Noam-Alum/TokenMeter/issues/3).
Base branch: `mvp/policy-configuration-load-and-validate-groups`.

The plan follows the developer specification as written. Where the spec is
silent, the simplest reading is taken and listed under "Points to raise in the
pull request". Statements about vLLM come from reading the v0.35.0 source; none
of them was run on a live server.

## 1. Decisions this plan rests on

| Topic | Decision |
|---|---|
| Slot count | vLLM is started with the most slots its memory holds. The operator sets the number TokenMeter uses in `config.toml`. |
| Promise | A promise is on a user's total output across all their requests (spec 3.2). One request always runs at one slot's speed. |
| Identity | A working black box behind a trait. The real lookup comes from issue 2. |
| Scope | One vLLM address, which may itself be a data-parallel deployment. Several addresses come after the MVP. |
| Priority 0 | Served only when resources remain; otherwise queued. |
| Users without a group | Not rejected. They are the last tier. |
| Packaged `measure_secs` | Dummy data; left as it is. |
| `tests/binary.rs` | Fixed in the last slice. |

## 2. How shares are given

Each user has a time budget in proportion to priority: priority 5 earns 5 units
of slot time for every 2 units of priority 2. The budget is enforced when a slot
is handed out. A running request is never stopped (spec 4.3, 1.3).

| Idea | In the plan |
|---|---|
| Give the available slots to the demand | Unused capacity is lent (spec 4.3). |
| A queue per few slots | One waiting line per group. Slot time is shared by priority, with no fixed tie between a queue and particular slots, so no slot stays empty while someone waits. |
| A time limit by priority | A time budget by priority. |
| At the limit, wait until the queue ends | A user over budget gets no new slot until the others catch up. |
| Idle users | A user returning from idle starts level with the others and cannot save up credit. |

One rule serves users with one request at a time and users with many. In the
small models run during planning, this was the only rule that gave the right
shares in all three cases: requests of different sizes, equal requests, and one
request per user.

The account measures the time a user held a slot. TokenMeter does not read
token counts out of the answers, so the relay stays byte for byte transparent.

## 3. Design

### New crate `tokenmeter-allocator`

Pure: no network, no clock, no global state. Time is passed in as a value.

- `capacity`: endpoint throughput, slot count, per-slot rate, and slots for a
  target (target ÷ per-slot rate, rounded up).
- `shares`: group and user targets in tokens per second (spec 3.1 to 3.3). The
  single authority on the ratios.
- `pool`: the slot pool. Operations: enqueue, cancel, admit, release, BAND, and
  a state snapshot for later reporting.

### Order for each free slot

1. Groups below their promise, sharing successive slots by group priority
   (spec 4.3). No new loans while any such group waits.
2. Promised groups that want more, by group priority (spec 3.1).
3. Groups without a promise, equally (spec 3.3).
4. Identified users without a group, equally.

Inside the chosen group, the slot goes to the waiting member furthest behind
their share of slot time. Priority 0 members are served only when no other
member is waiting.

### In the `tokenmeter` crate

- `vllm`: a narrow trait and an HTTP client built on `hyper-util`, which is
  already in `Cargo.lock`.
- `probe`: at startup, fills every slot with streaming requests and measures
  the combined output tokens per second from vLLM's usage counts. Logs
  throughput, slot count and per-slot rate.
- `identity`: a trait from source address to user name. Tests use a fake.
- `admission`: async wrapper around the pool. A bound slot is a guard that
  releases exactly once when dropped.
- `gateway`: one deadline of 15 minutes covering identity, waiting and the
  first response bytes. On timeout it answers 504 in OpenAI error shape, naming
  neither TokenMeter nor vLLM. The response is relayed unchanged. The
  connection to vLLM is owned separately from the connection to the agent, so
  pausing can be added later without redesign.
- `config.toml`: one new required field, `slots`, under `[vllm]`.

### Rules that follow from how vLLM works

- **Fill every free slot at once.** vLLM rebuilds its batch on every step from
  whatever is running, so a request sent alone joins the same batch as one sent
  in a group. Holding requests back to send them together would only leave
  slots empty.
- **Decide all free slots in one pass.** When several slots free at the same
  moment, the pool decides them together; the requests still go to vLLM
  immediately.
- **Never run more requests than the slot count**, so nothing waits or is
  paused inside vLLM.

## 4. Slices

| Slice | Content | Checks |
|---|---|---|
| 1. Allocator crate | `capacity`, `shares`, `pool` | Spec tests: section 5 table, 3.3 example, 4.4 walkthrough. Restoration by priority. Shares over time with one request per user. Priority 0. |
| 2. vLLM client and probe | Trait, client, probe, `slots` setting | A mock vLLM with a known rate is measured within a stated tolerance. |
| 3. Admission and gateway | Guard, deadline, relay | Stream passes through unchanged. First bytes stop the timer. Timeout while waiting and after admission. Slot released on completion, on client disconnect and on timeout. |
| 4. Wiring | Probe before the listener opens, `tests/binary.rs` with a mock vLLM, packaged config, CLAUDE.md status | Full check list. |

One commit per slice on a new branch from the base branch.

The development machine is Windows and the `tokenmeter` crate builds on Linux
only. The allocator crate is checked locally; everything else, including the
Rust 1.85 build, runs in a Rust Docker container. Only checks that actually ran
are reported.

## 5. Coverage of the issue's "done when"

| Requirement | Slice |
|---|---|
| A mock vLLM with a known rate is measured correctly | 2 |
| Unit tests for the three section 5 examples and the BAND walkthrough | 1 |
| A streaming request passes through the gateway and back | 3 |
| A request waiting past the deadline times out and frees its slot | 3 |

## 6. Points to raise in the pull request

Each gets a code comment naming the spec section.

- **Slot count (4.1, issue text):** vLLM has no default REST endpoint for it,
  so it comes from `config.toml` and may be below vLLM's own limit.
- **First token (1.2):** taken as the first response bytes. A non-streaming
  response therefore counts the whole generation.
- **Rounded promises:** promises rounded up to whole slots can exceed the pool.
  The plan logs a warning and lets restoration by priority resolve it.
- **Priority 0 and users without a group:** the spec is silent; the decisions
  in section 1 are applied.
- **Unknown source address:** rejected.
- **"Immediately" for a promised group:** implemented as the spec says.
  Requests over the limit wait with their connection open, and freed slots go
  to the promised group first. Nothing running is stopped.
- **https to vLLM:** the planned client speaks plain http. https needs a TLS
  dependency in the offline RPM build.

## 7. Later stage: pausing and resuming running requests

Not part of this issue. It changes spec 4.2 and 4.3, so it needs a spec change
and the live test below before any code.

### What it is for

| Use | Effect |
|---|---|
| A promised group arrives while its slots are lent | Borrowed requests are paused, so the group gets its slots at once. |
| Time limits inside an answer | A lower priority gets a shorter time limit, so its answer advances in bursts. |
| Speed for high-priority users | Some slots are emptied so the remaining requests run faster. |

### How it would work

vLLM cannot pause a chosen request. TokenMeter closes its connection to vLLM,
which frees the slot, keeps the agent's connection open, and later sends the
request again with the text written so far (`continue_final_message`). The two
streams are joined so the agent sees one answer.

### Rules from the vLLM source

| Rule | Reason |
|---|---|
| Pause one request or a group, whichever the need calls for | Stopping costs the same either way: vLLM frees each request separately and the other running requests are not touched. |
| When several requests are due to resume at about the same time, resume them together | A step that contains a resuming request leaves vLLM's fastest path. Together this happens for a few steps; one by one it happens once per request. |
| Keep spare memory in vLLM | A stopped request's prompt and written text stay reusable until the space is needed. With spare memory a resume re-reads almost nothing. |
| Pause only when someone is waiting, and use long time limits | Every resume can cost a full re-read of the prompt. |
| Prefer pausing requests that are cheap to redo | Short prompts and little text written so far cost least if their memory was reused. |
| Plain text answers only | Tool calls, strict output formats and reasoning blocks cannot be continued reliably from the middle. |

### Live test required first

On a real vLLM, with a 10k-token request:

1. How long one pause and resume takes, with and without spare memory.
2. Whether the continued text joins cleanly.
3. How much a step that contains a resuming request slows the others.

## 8. Outside this issue

- CI, the Docker image and the real Domain Controller lookup.
- LiteLLM between TokenMeter and vLLM. The plan assumes TokenMeter talks to
  vLLM directly.
- A minimum request speed per group.
- Several vLLM addresses and very large policies.

## 9. vLLM v0.35.0 source read for this plan

| Fact | File |
|---|---|
| Each step serves all running requests first, then admits waiting ones within the step's token budget | `vllm/v1/core/sched/scheduler.py`, `schedule` |
| A request's `priority` only orders the waiting queue and picks which request is paused on memory shortage | `vllm/v1/core/sched/scheduler.py` |
| One request or many are stopped by the same per-request routine | `vllm/v1/core/sched/scheduler.py`, `finish_requests`; `vllm/v1/worker/gpu/model_runner.py`, `finish_requests` |
| A stopped request's blocks stay reusable and are the last to be taken | `vllm/v1/core/block_pool.py`, `free_blocks`, `get_new_blocks` |
| Written text is cached like the prompt | `vllm/v1/request.py`, `append_output_token_ids` |
| Reuse is looked up per request, by content | `vllm/v1/core/kv_cache_manager.py`, `get_computed_blocks` |
| Steps where every request writes one token use dedicated decode graphs | `vllm/v1/worker/utils.py`, `get_uniform_decode_token_count`; `vllm/v1/worker/gpu/cudagraph_utils.py` |
| Prefix caching is on by default; `continue_final_message` and `--sse-keep-alive-interval` exist | `vllm/config/cache.py`, `vllm/entrypoints/openai/chat_completion/protocol.py`, `vllm/entrypoints/common/cli_args.py` |
