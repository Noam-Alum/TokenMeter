# TokenMeter issue 3 — scheduler integration and verification

16 December 2026, updated 27 December · Design decisions recorded · Live engine validation pending

This draft supersedes the scheduling and probe design of the 14 December plan. The original issue's gateway, identity boundary, configuration, packaging and regression checks still apply. Since 22 December the plan keeps §3 of the November specification as written, adds a speed level for each group and a number of assured requests for each user, and changes the binding lifetime in §4. Revise those parts before claiming conformance. The November PDF is unchanged.

## Policy and execution

- Use the stock vLLM 0.35.0 distribution and a separately installed Python scheduler selected by `--scheduler-cls`. No fork, engine patch, resubmission of partial text or repeated generation calls. Pin releases and retest the extension on every upgrade.
- Rust validates the complete policy, looks up users by IP, maintains the external queue and owns a single global BAND. Rust sends versioned rules over a Unix domain socket on initial connection and changes. Update demand and placement on every request, release, cancellation, policy reload or change in available capacity. No shared memory and no synchronous socket round trip per decode step.
- Python applies the most recent complete rules locally and rotates eligible requests while there is contention. Check eligibility on each scheduling step. Measure actual execution time, including variable step durations, and charge selected users for each occupied execution slot. Exclude time spent parked. A runnable user gets one weight across all their agents. Divide that user's budget among their requests. Carry fractional service differences between turns. Do not accumulate credit while idle. No priority aging in this version. Starvation is limited only by the 4-hour pause limit and the memory starvation rule below.
- Re-evaluate active and queued users on a valid policy reload. Keep the previous complete snapshot if validation fails. Preserve live streams. Reconcile existing allocations and membership before granting new capacity.

## One global BAND

Keep separate counts for resident sequences, active decode positions, and KV blocks. Only active positions enter the share denominator. A parked sequence still occupies a resident position and consumes cache. BAND is the unassigned part of the current global execution budget. Distribute that budget among replicas. A tensor-parallel model spanning several GPUs contributes one logical sequence per request. Count independent replicas' positions once each. Local memory limits remain physical constraints.

### Speed levels and the running limit

This section replaces the earlier ceiling of floor(runnable ÷ promise). That
rule tied the number of running requests to a share of positions, so one
request from a 20% group limited the whole deployment to five. The rule below
ties it to a measured speed instead.

**What the engine allows.** In one decode step every selected request receives
one token. All requests selected in a step therefore run at the same speed, the
step rate, and the step rate falls as more requests are selected per step. A
request selected in only some steps runs at that fraction of the step rate. So
a request is made faster only by selecting fewer requests per step, and slower
by selecting it less often. No request can run faster than the step rate.

**The parameters.**

| Field | Meaning | Status |
|---|---|---|
| `promised_tps` | Share of the endpoint's output, as in spec sections 2 and 3. Every selected position yields the same tokens per step, so a share of positions is the same share of tokens, and the section 5 examples hold as written. | Unchanged |
| `speed_level` | A whole number from 0 to 100: the percentage of the model's top speed promised to each assured request. The promise is per request. Optional. Absent or 0 means no speed promise. It can be set in the group's `config.yaml` and in a user's own file. A user's level is the higher of the two; when only one is set, that one applies. How many of a user's requests it covers is set in the user's file. Rejected on a group with `promised_tps: 0`, and in the file of a user of such a group. | New parameter for groups and users. Decided 23 December: the higher of group and user applies. Name confirmed. |
| `assured_requests` | Set in the user's own YAML file, next to `name` and `priority`: how many concurrent requests of that user carry the speed promise. The user's requests beyond this number stay in the group, with lower priority than every other request of the group and no speed promise. Users of one group may have different values. A whole number of 1 or more, 1 when absent. It applies when the user's speed level, from the group or the user's file, is above 0. When neither sets a level, the value has no effect and the policy check warns. | New member parameter. Decided 23 December that it belongs to the user and not to the group. Name and default confirmed. |

```yaml
# groups/cp/config.yaml
priority: 5
promised_tps: 30
speed_level: 50

# groups/cp/alon.yaml        level 50, from the group
name: ns1234354
priority: 2
assured_requests: 2

# groups/cp/talya.yaml       level 75, the higher of 50 and 75
name: ns12312452
priority: 5
speed_level: 75
```

**What a level means.** Decided 23 December: the level points to speed, not to
a number of slots. The level is a percentage of the model's top speed.
The top speed is what one request gets when it runs alone on the server, which
the benchmark measures.

`target speed = top speed × level / 100`

- The scale is linear and starts at zero: level 50 is half of level 100, and a
  group at 60 is promised twice the speed of a group at 30.
- The meaning is the same on every model: "this share of the best the model can
  do". The policy file is not edited when the model or hardware changes;
  a new benchmark measures the new top speed and the targets follow.
- It has one reference point, a property of the model and hardware. It does not
  depend on `min_active`, `max_active` or any other setting.
- It reuses the whole-number percentage type that `promised_tps` already uses.

Two ends of the scale need no special handling. Low levels are already met when
the server is full, so they limit nothing. Very high levels would leave almost
nothing running, so the limit stops at `min_active` and the policy check
reports that the level is held to the speed at `min_active`. No level is
rejected, because a rejection would make the policy file depend on the model.
The target is for each assured request.

**A user's level.** A user's level is the higher of the group's `speed_level`
and the one in the user's file. A group can so give all its members a base
level and single users a higher one, and a group without a level can still have
single users with one. A user's file cannot lower the group's level. The speed
level is separate from the member `priority`, which still only divides the
group's positions.

**Assured and extra requests.** Decided 23 December: the speed is promised per
request, and a second parameter says for how many concurrent requests of one
user.

- A user's first `assured_requests` concurrent requests are assured requests.
  The number comes from that user's file.
  Each one is promised the speed of the user's level.
- Requests of the same user beyond that number are extra requests. They belong
  to the same group but come after every assured request of the group, of any
  member. They carry no speed promise.
- A user with `assured_requests: 2` in a group with `speed_level: 50` is
  promised half the
  top speed on each of two requests at once, so twice that in total.
- The assured requests are the user's oldest running ones. When one
  ends, the user's oldest extra request becomes assured.
- Extra requests keep the group's normal priority and count as its demand
  against other groups.
- There is no separate limit for the whole group. A `max_concurrent` parameter
  was considered and dropped on 23 December: the group's promise already bounds
  what it is guaranteed, beyond the promise it only competes for spare capacity
  by group priority (spec 3.1), and `assured_requests` bounds the speed promise
  of each user.

**Keeping the assurance under pressure.** Decided 23 December: the users'
assurance comes first of all. To keep it, TokenMeter may pause running slots
and, when GPU memory is needed, move their context into the TokenMeter cache,
in RAM or on disk. The context is moved back when the request gets a turn
again.

- Order of who is paused or moved out (confirmed 23 December): priority-zero
  work first (zero-priority users, zero-promise groups), then work a group
  borrowed above its promise, then extra requests. Assured requests are last.
  Inside each category the newest request goes first.
- Moving a context out and back exactly is not proven yet. It is a gate in the
  live test, and these rules depend on it whenever memory, not only the running
  limit, is short.

Five rules keep this from wasting work.

1. **Start protection.** A request is started only when it has a position.
   Once started, it runs for at least 2 seconds before it can be paused or
   moved out. That is a reasonable time to produce a first token. The 2 seconds
   hold even when an assured request has to wait for them in full, which is
   unlikely because of rule 2.
2. **Room for the next request.** No positions are held idle as a reserve. The
   KV cache memory belongs to the model in any case. Room for one request is
   kept free in it (confirmed 23 December), so an arriving assured request
   starts at once. While the
   model reads that request's prompt, TokenMeter pauses other work and moves
   contexts out in the background, to have room again for the next arrival.
3. **Memory starvation.** Memory is starved when a regular time-slicing round
   cannot be completed without moving the same request out of memory and back.
   Turns then get longer, so that less time goes to moving contexts and
   requests finish sooner:
   - a request that is brought back runs for at least 5 seconds;
   - each further time the same request is brought back, its run time is
     multiplied by 1.5: 5, 7.5, 11.25, 16.9 seconds and so on;
   - the run time keeps growing with no time limit, and returns to normal when
     the starvation ends;
   - an assured request still comes first and may cut a turn short, except in
     a request's first 2 seconds (rule 1).
4. **Order of resuming.** The priorities decide which user gets the next
   position, as before. Among that user's requests, and between users of equal
   standing, the oldest arrival goes first. The state of a request only breaks
   ties: paused in memory, then in the cache, then not started. Requests are
   started in order of arrival, so started requests are nearly always the older
   ones and the two orders agree.
5. **Context limit under memory starvation.** Decided 23 December. A setting
   in `config.toml`, `starved_context_tokens`, gives a context size in tokens,
   for example 200,000. The value 0 switches the rule off. While memory is
   starved, a request whose context is larger than this value is not served.
   From that conversation only a compact request, which makes the conversation
   shorter, is accepted until memory is available again.
   - **No waiting before the start** (decided 23 December). A request is
     forwarded as soon as it has a position, with no size check first, so vLLM
     starts on it with no added delay. The plugin reports the request's size as
     soon as vLLM has counted its tokens, and TokenMeter can then stop it.
   - **The notice.** A request over the limit that is not a compact request is
     stopped and answered with the endpoint's normal "context too long" error,
     in the form vLLM itself uses, giving the limit as the maximum. This is
     possible because nothing has been sent to the agent yet. The error is how
     the agent is told. The body names neither TokenMeter nor vLLM.
   - **Recognizing a compact request** (decided 23 December: by what the agents
     have in common, not by a list per product). A request is treated as a
     compact request when its last message is a user message that contains both
     word stems "summar" and "continu". Every compact prompt that could be read
     has both (see the research below). The stems are a setting,
     `compact_stems`, so they can be changed.
   - **Reduce only** (decided 23 December). A request treated as a compact
     request is accepted above the limit, but it may only reduce: its output is
     limited to `compact_max_output_tokens` (20,000 by default, confirmed
     27 December), or to its own
     limit when that is lower. A summary fits in that; an ordinary request that
     happens to match gets a short answer and cannot grow its memory.
   - The rule needs no memory of earlier requests. Each request is judged on
     its own: under the limit it is served normally; above it, it is a capped
     compact request or it gets the notice.
   - A compact request is served ahead of other waiting work of its class,
     because it frees memory afterwards. It still has to fit in memory once,
     since it carries the conversation.
   - Stopping a request for the context limit is a refusal and not a pause, so
     the 2-second start protection does not apply to it (confirmed
     27 December).

**Research on compact requests, 23 December.** Read from the vendors' documents
where they exist, and from third-party articles about the source code where
they do not. The Codex prompt file could not be loaded, so the Codex row rests
on a third-party article only.

| Agent | How it compacts against a server like vLLM | Mark other than the prompt text | Prompt can be changed by the user | On a "too long" error from the server |
|---|---|---|---|---|
| Claude Code | An ordinary request with the whole conversation and a summary instruction (third-party article) | None stated | In part | Compacts and continues, when that mode is on; shrinks the compact request and retries up to 3 times |
| Codex CLI | An ordinary request with a summary instruction appended. A separate endpoint exists only for OpenAI's own models | None stated | Yes | Not stated |
| opencode | An ordinary request with the conversation and summary instructions last. A separate endpoint exists only for OpenAI's own models | None stated | Not stated | One recovery compaction, then one retry |
| Roo Code | An ordinary request on the active model | None stated | Yes | Cuts the context by 25% and retries |
| Cline | Not stated | Not stated | Not stated | Not stated |

What the compact prompts have in common. Seven prompt versions of four agents
could be read, all as copies published by third parties and not checked against
the agents' source.

| Feature | Claude Code | Codex CLI | opencode | Roo Code |
|---|---|---|---|---|
| Instruction is the last user message, after the conversation | Yes | Yes | Yes | Yes |
| Word stem "summar" | Yes | Yes | Yes | Yes |
| Word stem "continu" | Yes | Yes | Yes | Yes |
| Word "conversation" | Yes | No | Yes | Yes |
| Words "compact", "condense", "handoff" or "checkpoint" | No | Three of them | No | "condense" only |
| Asks for a list of named parts, with next steps among them | Yes | Yes | Yes, in the current version | Yes |
| Tells the model not to call tools | Yes | Not stated | By configuration | Yes |
| Output limit set on the request | 20,000, per one copy | Not stated | Not stated | Not stated |

What follows for this plan:

- No agent documents a header or field that marks a compact request. Only the
  prompt text differs.
- Two things hold for every version read: the instruction is the last user
  message, and it contains both "summar" and "continu". These are the generic
  test. The product names of the feature ("compact", "condense") are not
  common and are not used.
- The test is weak on its own: an ordinary request can ask for a summary and
  say "continue". The output limit makes a wrong match harmless.
- The test can miss a compact request whose prompt the user has replaced. That
  request gets the notice like any other, and the agent shortens the
  conversation in its own way.
- A compact request is about as large as the conversation it summarizes. It
  does not save memory until it has finished.
- The agents already compact on their own before the model's limit, and
  several react to a "too long" error by compacting or cutting. That is why
  the notice is enough to make them shrink.
- To test: that the error, after passing the LiteLLM proxy in front, still
  reaches each agent in a form it treats as "too long".
- Not covered: Cline's prompt could not be read, and Roo Code's copy is from
  an old version.

Sources: [opencode compaction](https://opencode.ai/docs/compaction/),
[Cline auto compact](https://docs.cline.bot/features/auto-compact),
[Roo Code context condensing](https://roocodeinc.github.io/Roo-Code/features/intelligent-context-condensing),
[How Claude Code works](https://code.claude.com/docs/en/how-claude-code-works),
[article on Claude Code compaction](https://dev.to/oldeucryptoboi/how-claude-code-manages-infinite-conversations-in-a-finite-context-window-4ld0),
[article on opencode compaction](https://dev.to/antonio_zhu_e726fd856cd86/opencode-v2-compaction-internals-2a5d),
[article on Codex CLI compaction](https://codex.danielvaughan.com/2026/03/31/codex-cli-context-compaction-architecture/),
copies of the prompts for [Claude Code](https://gist.github.com/sam-saffron-jarvis/9d8e291c4e696ac7948702d6c4884448),
[Codex CLI](https://gist.github.com/sam-saffron-jarvis/30403c1bc5682bf9f69fa00933aad815),
[opencode](https://gist.github.com/sam-saffron-jarvis/2c8a6c26297f5748dac55b597381d268)
and [Roo Code](https://gist.github.com/sam-saffron-jarvis/d705f30f0cd72647e978aae9f014c2fb),
and [a comparison of several agents](https://gist.github.com/badlogic/cd2ef65b0697c4dbe2d13fbecb0a0a5f).

**The benchmark behind the levels.** A level is an assurance: the lowest speed
an assured request of the group gets while it runs. The speeds come from a benchmark of the
server at different numbers of running slots, not from a formula or a
datasheet.

- The benchmark runs the model with 1 running slot, then 2, then 3, and so on
  for every slot count until GPU memory is full (decided 23 December). At each
  count it records the speed of each request and the total output. The table is
  complete, so nothing is estimated between measured points.
- The count at which memory fills is the most slots this server can run for
  that request size. `max_active` may not be set above it.
- With one measurement per slot count the benchmark is long: about an hour for
  100 counts at 30 seconds each, plus loading, and three times that with the
  three-run option. It runs at the beginning and
  after a hardware change, so this is acceptable.
- It uses real request sizes and runs each point long enough for the speed to
  settle.
- The benchmark has two options (decided 23 December): a single run, or three
  runs. With three runs, the figure stored for each slot count is the median of
  the three. Inside one run, the figure for a slot count is the average speed
  over the measuring time (confirmed 23 December).
- The first row, 1 running slot, is the top speed. The other rows say how many
  slots may run while a given speed is still assured.
- The result is one table per model and server. It is produced by the operator
  action already decided (GUI, optional at installation, repeated after a
  hardware change) and loaded at startup.
- While serving, the plugin measures the real speed. If a level is not being
  met, the running limit is lowered further, and the BAND data reports for each
  group whether its assurance held.

**The running limit.** The running limit W is the number of requests selected
per step. It is recomputed on every arrival, release, cancellation and reload.

1. Each assured request of a user whose level is above 0 needs the target
   speed of that level. Extra requests need nothing.
2. The needed step rate R is the highest target among the users that have at
   least one assured request running. With none, there is no R.
3. W is the largest number of running requests at which the benchmark table
   shows a step rate of at least R. With no R, W is the operator's maximum.
4. W stays between `min_active` and `max_active` from `config.toml`, and inside
   what GPU memory holds.

**Who runs inside the limit.** The speed level does not change the division.
The W positions are divided by spec sections 3.1 to 3.3 as written: promises
first, then priorities, then leftovers to zero-promise groups, and member
priorities inside each group. Inside a group where any user has a speed level
the division has two rounds: the group's positions go first to assured requests, divided by
member priority when there are not enough, and what is left goes to extra
requests, again by member priority. Requests that do not get a position in a
step stay resident and take turns. Nothing is ended.

**When the assurance is oversold.** An assurance has to hold, as its name says.
It is backed by the group's promise: a group's assured requests reach the level
while they fit in its promised share of W. A group promised 30% with W at 60
holds 18 assured requests at the level when everything is busy, and more when
other groups leave spare capacity. When users of one group have different
levels, the check uses the highest of them, because the running limit is lowest
while that user is active.

- Decided 23 December: the policy check warns when the worst case, the
  members' `assured_requests` values added together, is larger than what the
  promise backs. The warning gives both numbers, so the operator can raise the promise, lower
  the level or lower the users' `assured_requests`.
- It is a warning and not a rejection, because the numbers come from the
  benchmark of one server.
- A policy without this warning keeps its assurance whenever positions are the
  limit. Very long contexts can still exhaust memory; the BAND data reports it.
- If an oversold policy does reach its worst case, the assured requests share
  the group's positions by member priority, some run below the level, and the
  BAND data reports the assurance as broken.

**Keeping the limit steady.**

- Lowering is immediate. Raising waits for a hold time after the last assured
  request ends, because agents send requests in bursts with short gaps.
  The hold time is 5 seconds by default, set by `limit_hold_secs`.
- The plugin reports the measured step rate. If it stays below R, TokenMeter
  lowers W one step further; if it stays well above R, W returns toward the
  table value. The table depends on context length and on new requests being
  read in, so the live measurement corrects it.

**What the operator sees before choosing a level.** The policy check prints,
for each level in use, the tokens per second it means on this server, the
running limit it causes, the total output at that limit and at the maximum, and
how many assured requests the group can hold at the level. The cost of a level is known
before it is active. The same figures are exposed in the BAND data, because
they change after each benchmark.

**Worked examples.** The benchmark numbers are invented for illustration. No
real table exists until the benchmark runs on the server.

| Running per step | 1 | 20 | 40 | 60 | 80 | 100 |
|---|---|---|---|---|---|---|
| Step rate, T/s per request | 60 | 50 | 40 | 30 | 24 | 20 |
| Total output, T/s | 60 | 1,000 | 1,600 | 1,800 | 1,920 | 2,000 |

The top speed is 60 T/s. `min_active` is 20 and `max_active` is 100. The real
table has a row for every slot count; this illustration shows six of them and
fills the rest along a straight line. On this table the levels mean:

| `speed_level` | 30 or less | 40 | 50 | 60 | 75 | 100 |
|---|---|---|---|---|---|---|
| Target speed, T/s | 18 or less | 24 | 30 | 36 | 45 | 60 |
| Running limit | 100 | 80 | 60 | 48 | 30 | 20, held at `min_active` |
| Speed delivered, T/s | 20 | 24 | 30 | 36 | 45 | 50 |
| Total output at the limit, T/s | 2,000 | 1,920 | 1,800 | About 1,730 | 1,350 | 1,000 |

Levels up to 33 are met at full load on this table and limit nothing. Levels
above 83 are held to 50 T/s by `min_active`.

Policy: CP `promised_tps: 30`, `priority: 5`, `speed_level: 50`,
members Alon (priority 2, `assured_requests: 2`) and Talya (priority 5,
`assured_requests: 2`).
E-PLAN `promised_tps: 0`. E-PLAN has 100 requests in progress. Level 50 is
30 T/s for each assured request, so the running limit is 60 whenever CP has a
request running.

| Case | Running limit | CP | E-PLAN | Total |
|---|---|---|---|---|
| A. Alon and Talya send one request each | 60 | 2 assured requests, 30 T/s each | 58 positions shared by 100 requests, 17.4 T/s each | 1,800 T/s |
| B. Alon and Talya send 10 requests each | 60 | 4 assured and 16 extra requests. All 20 get a position, because E-PLAN is only owed leftovers. 30 T/s each | 40 positions shared by 100 requests, 12 T/s each | 1,800 T/s |
| C. As B, and a second group promised 70% is fully busy | 60 | CP has 18 positions. 4 go to the assured requests, 30 T/s each. The other 14 go to the 16 extra requests by member priority 2:5: Talya's 8 extras get 8 positions and run at 30 T/s, Alon's 8 extras share 6 positions and run at 22.5 T/s | Leftovers only | 1,800 T/s |
| D. Neither CP nor its users have a `speed_level`, and CP sends 20 requests | 100 | 20 positions, 20 T/s each | 80 positions shared by 100 requests, 16 T/s each | 2,000 T/s |
| E. As A, under the earlier ceiling | floor(2 ÷ 0.30) = 6 | 2 positions | 4 positions shared by 100 requests | About 340 T/s |

Case A is the speed promise at work: it costs 10% of total output in this
table, and E-PLAN's requests slow from 20 to 17.4 T/s. Case C shows the lower
priority of extra requests: Alon's extras are the ones that slow down. Case D
ends in the state of spec 4.4: E-PLAN 80 and CP 20, with 100 running.

A user's own level, on the same table. Talya has `speed_level: 75` in her file
and the group has 50, so her level is 75, which is 45 T/s. While one of her
assured requests runs, the running limit is 30 and not 60, and everything that
runs gets 45 T/s. When only Alon is active, the limit is back at 60.

On a slower model with a top speed of 30 T/s, the same `speed_level: 50` means
15 T/s for each assured request, with no change to the policy file. It is still half of that model's
best.

**Limits of the rule.**

- A single user's file can now lower the running limit for the whole server,
  by setting a high level. The policy check prints every level in use, with the
  user or group that sets it and the running limit it causes.
- One running assured request lowers the limit for everyone. The cost is bounded by
  `min_active` and visible in advance, but it is real.
- A level is a share of the model's top speed, not a fixed number. After a
  change of model the same level gives a different number of tokens per second.
- How many requests a level leaves running differs between models, because it
  depends on how quickly each model slows down as more requests run. The policy
  check shows it for the current server.
- The level is a minimum. A request may run faster than the level when the
  server has room.
- No single request can run faster than the step rate, so a user gains total
  speed from more assured requests, not from a higher speed on one of them.
- The level covers generation speed after the first token. Waiting time is
  covered by the 15-minute deadline, not by the level.
- A request being read in slows the steps it shares. The prefill limit and the
  live correction handle this; the size of the effect is measured in the live
  test.

**Changes to the November specification that need approval.**

- The new `speed_level` field for groups and users, the new member field
  `assured_requests` and the running limit they cause.
- Section 3.2 says there is no per-request commitment. The speed level is one,
  for assured requests. A user's weight in dividing the group's positions still
  counts once.
- Section 4.3: a borrower's request is no longer left running until release.
  It keeps its place in memory and takes turns.
- Section 4.4: the end state is kept; the middle step, waiting for 20 requests
  to finish, becomes an immediate change.

**Work items.**

- `tokenmeter-config`: the optional `speed_level` field (whole number, 0 to
  100) in the group file and in the user file, the optional member field
  `assured_requests` (whole number, 1 or more), the rule that the higher level
  applies, and their validation, and `[scheduler] max_active, min_active, limit_hold_secs,
  start_protect_secs, starved_turn_secs, starved_turn_growth,
  starved_context_tokens, compact_stems, compact_max_output_tokens` in
  `config.toml`. Both files reject unknown keys today, so this is a code change.
- Benchmark routine and table: the speed at every slot count from one request
  alone (the top speed) until memory is full, as one run or as three runs with
  the median, written on the final server and loaded at startup.
- Allocator: a pure function from the table, the running requests and the
  limits to W, the two-round division inside a group (assured requests, then
  extra requests), the oversold check, and the turn length under memory
  starvation. No clock inside; the hold time and the turn timers use the
  injected clock in the caller.
- Protocol: the rules carry W, the class of each request (assured, extra or
  priority zero) and the turn lengths; the plugin reports the measured step
  rate and every move of a context out of memory and back.
- Context cache: moving a request's context out of GPU memory into RAM or onto
  disk and back, with room for one request kept free. It is built only after
  the live test proves exact restoration.
- Tests: cases A to D above; a user level above, below and without a group
  level; a user crossing `assured_requests` and an extra
  request becoming assured when an older one ends; the 2-second start
  protection; turn lengths of 5, 7.5 and 11.25 seconds under memory starvation
  and the return to normal; the newest request of a category moved out first;
  the context limit and its 0 value; a compact request recognized by the two
  stems and passing with a limited output; an ordinary request over the limit
  stopped with the notice; the order of
  resuming; the oversold warning; the spec 4.4 end state; the section 5 examples;
  a level held at `min_active`; a level already met at full load; a group over
  its share; hold time and live
  correction with an injected clock.

### Overload and memory headroom

On overload preserve promises and queue excess work in TokenMeter. Limit prefill interference and reserve KV blocks dynamically for growth, new promised arrivals and in-flight transfers. Maintain per-engine headroom and a global budget. Calibrate across concurrency and context sizes. Use measured speed and cache pressure to reduce or recover concurrency within policy bounds. Use output measurements to evaluate performance. Do not silently reinterpret the existing `promised_tps` field without a documented migration.

## Protocol and failure behavior

Proposed protocol details to test before production:

1. Register each replica with a stable ID, engine epoch, supported version and available resources. Map gateway request IDs to engine sequences before eligibility. Deliver a complete snapshot on reconnect, then ordered updates with acknowledgements. Reject stale epochs. Allocate disjoint sets of budgeted positions to replicas. Confirm relinquishment before reassignment, including on a network partition.
2. Apply updates between steps, respecting work already launched. A host-local Unix socket requires co-location or a local agent on each host. Multi-host coordination is a separate deployment concern.
3. Lost connection between TokenMeter and the plugin (decided 16 and 23 December). The plugin keeps applying the last complete rules to the requests it has rules for, and they continue. A request the plugin cannot identify is paused. TokenMeter forwards no new request while the connection is down: it holds new requests in its own queue with their connections open, where the 15-minute deadline still applies. Priority-zero users are queued like everyone else and are not rejected. On reconnect TokenMeter sends a complete snapshot, the paused requests receive their rules and continue, and in-flight requests are reconciled before new work is granted. If the connection is not back after 2 hours, the paused requests are ended. No request is routed to another endpoint, and no request is ever resubmitted; the earlier fallback route to a plain vLLM endpoint is dropped. Test policy reload during the outage, lost acknowledgements, duplicate IDs, stale updates, and reconnecting before and after the 2 hours.
4. Keep one 15-minute deadline through lookup, queue and first generated token. Ignore headers, role-only chunks and keep-alives. Use a plugin event for non-streaming first-token timing. Delay downstream success headers until the gateway can honor the timeout response. Cancel on disconnect and release each binding once upstream completion or cancellation is confirmed.

## Two distinct ways to stop work

**Short pause.** Keep the request running in the engine's resident set. Exclude it from individual decode batches without sending completion or preemption. The experiment temporarily advances `next_decode_eligible_step` and restores it after the scheduler call. It uses an internal field which is sensitive to version and pipeline scheduling. Do not lower the resident limit to the desired decode width. Admission to the running set and selection for a decode step are separate controls.

**Memory pressure.** Use a separate eviction path for low-priority work. The desired behavior is for TokenMeter to control suspension and manage request metadata while recoverable state is held in RAM and optionally on disk. Evaluate vLLM's native CPU and filesystem tiers for bulk KV storage. Set `offload_prompt_only=false` to include completed decode blocks. These tiers cache blocks and may evict them. They do not guarantee a complete request checkpoint. Validate restoration of partial blocks, generated token history, sampling, stop conditions, structured output and in-flight state. Do not call ordinary preemption a lossless pause. No exact restoration claim until tested. Multi-tier secondary storage in this release is unsupported for a single engine spanning nodes.

## Phase 0 evidence

The experiment used a local source snapshot at [vLLM 0.35.0](https://github.com/vllm-project/vllm/releases/tag/v0.35.0), commit `4cc0dd4cb95e7cbe783e2532778520cfda95b914`. Checked Git blob identities for the scheduler, async scheduler, GPU runner, scheduler configuration, request and KV manager against its tree. No upstream source changes.

| Test | Measured outcome | Limit |
|---|---|---|
| Isolated scheduling with 100 residents and 20 selected | 2,000 steps, exactly 400 turns per request. A 37-resident case gave 1,080 turns each over 1,998 steps. No release or worker removal on skipped turns. | Original scheduling methods, simulated allocations and immediate output. Fixed-width equal turns only. |
| Positive control | Explicit preemption invoked the release and worker removal callbacks and reset computed progress. | Simulated underlying KV manager. |
| Host scheduling cost | One run had median 42.8 µs for stock 20 residents and 71.3 µs for rotating 20 of 100. | Different resident counts. This comparison includes scanning extra residents and Python test doubles. |
| GPU buffer rotation | RTX 5070 Ti Laptop, 100 × 4 MiB, 20 touched per iteration. Three repeat runs yielded 426.6–426.7 µs fixed and 426.4–426.6 µs rotating. Initial run was 425.4 and 285.0 µs. Every buffer matched its expected counter. | Synthetic memory kernel, no attention, model execution or sampling. |
| GPU to RAM to temporary file and back | All 64 MiB verified after freeing and reallocating device memory. Four runs took 78.23–87.40 ms including allocation, synchronization and host operations. | OS file cache allowed. No durable SSD latency or real KV restoration claim. |

The installed Windows Python environment has no vLLM. Access to the Docker engine and WSL was denied in this session. The separate Linux engine check has not run. No measured production throughput, end-to-end state restoration, distributed scheduling or failover result is implied.

## Review decisions, 16 to 27 December 2026

Decisions taken after the review of this plan. All of them are confirmed.

| Topic | Decision |
|---|---|
| Concurrency ceiling | Replaced on 22 December by speed levels: each group may have a promised speed for its users' assured requests, and that speed limits how many requests run while such a request is running. See "Speed levels and the running limit". Time slicing shares the positions inside the limit. |
| Capacity benchmark | Measures the speed at every slot count from 1 until memory is full. Runs on the final server. It is an operator action that can be repeated after a hardware change, started from the GUI, and an optional step of the installation. It uses real request sizes. Results are stored and loaded at startup. Confirmed 23 December: the routine and a command to start it are part of this issue; the GUI button calls that command once the GUI exists; it runs in a maintenance window, because it fills the GPU. It has two options: one run, or three runs with the median for each slot count. |
| Speed level | A parameter from 0 to 100, for a group and for a single user, with the higher of the two applying: the percentage of the model's top speed assured to each assured request. It points to speed, not to a slot count, and its figures come from the benchmark. |
| Assured requests | A user parameter, set in the user's file: how many of that user's concurrent requests carry the speed promise. The user's further requests stay in the group at lower priority. |
| Group limit | A `max_concurrent` group parameter was considered and dropped. The promise and the speed assurance bound the group. |
| Under pressure | The assurance comes first. A started request runs at least 2 seconds. Room is freed while the model already works. Under memory starvation a returning request runs at least 5 seconds, 1.5 times longer each further time with no time limit, and requests above a configured context size are refused with the normal "context too long" error. A request recognized as a compact request, by two word stems common to the agents' compact prompts, is served with a limited output. Resuming follows order of arrival. An oversold assurance produces a warning. |
| Spec section 4.4 | For a group without a speed level the walkthrough's end state holds again (E-PLAN 80, CP 20). Only its middle step changes. The spec owner approves that change before the test is added. |
| Memory shortage | A request's state is moved out of GPU memory into a TokenMeter-managed cache in RAM, with disk as an option, and moved back later. The plugin chooses who is moved: priority-zero work first, then borrowed work, then extra requests, and assured requests last. This is done whenever it is needed to keep the users' speed assurance (23 December). The plugin acts before vLLM's own shortage handling picks a request. Exact restoration is proven in the live test before this is relied on. |
| Paused answers | Keep-alive messages are on (`--sse-keep-alive-interval`). One pause lasts at most 4 hours. Confirmed 23 December: at the limit the request is given a turn; it is ended only if that is impossible. Non-streaming requests cannot receive keep-alives. |
| Ownership of decisions | TokenMeter decides who owns a request, whether it fits in memory, and which replica runs it. The owner travels with the request. The replica is chosen with vLLM's data-parallel rank header. Decided 23 December: a request is forwarded without a size check, vLLM starts on it with no added delay, the plugin reports its size once the tokens are counted, and TokenMeter can then stop it. |
| Lost connection to TokenMeter | Requests are paused until TokenMeter reconnects, for at most 2 hours. Confirmed 23 December: requests the plugin already has rules for continue under the last rules, requests it cannot identify are the ones paused, and after 2 hours those are ended. |
| Scope | Unchanged: all the work in this plan stays in this issue. |
| Identity | The identity system already exists and is taken as given, behind a narrow interface (23 December). TokenMeter applies the policy of the user it returns. |

### Still to confirm

Nothing is waiting for a decision as of 27 December. What remains open needs a
GPU, not a decision:

- The live test has not run. Pausing a request is proven only in the isolated
  test.
- Moving a context out of GPU memory and back exactly is unproven. The rules
  for memory shortage depend on it.
- The benchmark has not run, so every speed and slot number in the examples is
  invented.
- Whether the "context too long" error still reaches each agent in that form
  after passing the LiteLLM proxy is untested.
- The changes to the November specification listed above still need the spec
  owner's approval.

### The 4.4 walkthrough under this plan

The earlier ceiling could not reach the spec's end state: CP's 20 requests had
to be 30% of everything running, so at most 66 could run. With speed levels the
end state is reached when CP has no speed level, as in case D above. With
`speed_level: 50` on CP the running limit is 60, and the state is E-PLAN 40 and
CP 20.

| Step | E-PLAN | CP | Running |
|---|---|---|---|
| CP arrives with 20 requests | 80 positions shared by its 100 requests | 20 | 100 |
| 20 E-PLAN requests finish | 80 positions for 80 requests | 20 | 100 |

The spec's middle step, where CP waits for 20 requests to finish, is replaced
by the first row.

Configuration for the walkthrough. The spec gives only CP's values (section 2)
and no values for E-PLAN, so E-PLAN's are chosen here.

| Item | Value | Source |
|---|---|---|
| Endpoint | 100 slots | Spec 4.4 |
| CP `promised_tps` | 30 | Spec section 2 |
| CP `priority` | 5 | Spec section 2 |
| CP members | `ns1234354` priority 2, `ns12312452` priority 5 | Spec section 2 |
| E-PLAN `promised_tps` | 0 | Chosen: "has borrowed all available capacity" |
| E-PLAN `priority` | 1 | Chosen; has no effect for a zero promise (spec 3.3) |
| E-PLAN members | One or more, any positive priority | Chosen |
| Demand | E-PLAN 100 requests in progress; CP arrives with 20 | Spec 4.4, and 20 chosen to match "binds all 20" |

The numbers are the same for any E-PLAN promise from 0 to 70: CP's 20 requests
are below its 30 promised positions, so CP is served in full either way.

### Additions to the work

- **Plugin installation:** define how the Python plugin is installed into
  vLLM's environment on an offline machine, including when vLLM runs in a
  container, and how its version is pinned to the vLLM version. It belongs to
  the packaging work in item 4 of the delivery list.
- **Live test:** add tool calls and strict output formats, real request sizes,
  and the speed and total output at every slot count to the live test (item 1
  of the delivery list). That last measurement is the first benchmark table.
- **Evidence:** the GPU buffer rotation test and the 64 MiB RAM and file test
  are not counted as evidence for inference speed or state restoration.
- **vLLM details confirmed in the v0.35.0 source on 16 December:** a caller can
  choose the data-parallel rank by request header; a tokenize endpoint exists;
  the keep-alive setting exists and is off by default.

## Remaining acceptance tests and delivery

1. Run [the live experiment](../experiments/phase0/live.py) in an isolated Linux GPU environment with the pinned engine. Require evidence of 100 resident decoders, 20 chosen, unchanged parked block IDs and completed outputs. Investigate greedy output differences before proceeding. Measure real throughput, inter-token gaps and tail latency against stock 20-active runs. Set the acceptable regression budget from those results.
2. Force cache pressure at both complete and partial block boundaries. Confirm actual offload and reload hits separately for CPU and filesystem, track recomputed tokens and validate stream continuity. Exercise cancellation during a transfer and failure when temporary storage fills. Validate the deployment topology against connector restrictions.
3. Add the pure Rust allocator and global time-accounting simulations, then socket control, dynamic rotation and recovery. Test priority ratios, speed levels and the running limit, variable-duration steps, and live policy changes. Add a tagged configuration migration and update the specification examples.
4. Integrate the gateway and probe with mock identity and real TCP tests, including non-content streaming events, timeout at each stage, disconnects and confirmed cleanup. Validate RPM startup, packaged configuration, binary tests, MSRV and locked workspace checks. Keep real LDAP under issue 2.

### Reproducing the experiments

From the repository root with a trusted v0.35.0 checkout and Python 3.12, run `python -B experiments/phase0/check_scheduler.py /path/to/vllm`. The harness checks pinned blob IDs and executes selected unmodified methods with test doubles. For the CUDA probe compile `experiments/phase0/gpu_probe.cu` with nvcc, C++17, optimization and the local GPU architecture. Run the resulting executable in a writable temporary directory. The test needs about 400 MiB of device data plus CUDA runtime overhead.

For the live check use Linux with vLLM 0.35.0, one GPU, an installed local text model and no speculative decoding. Run `python experiments/phase0/live.py /absolute/local/model`. The script launches clean processes for stock, audited and timed runs. Each processes the same 100 prompts. Stock uses five batches of 20. Rotation uses one batch of 100. End-to-end timings therefore include different prefill patterns. The experiment does not enforce a prefill cap or simulate the full policy. It does not test disk offload.

### Upstream references

- [Scheduler class configuration and warning](https://github.com/vllm-project/vllm/blob/v0.35.0/vllm/config/scheduler.py#L304-L329)
- [Decode eligibility before allocation](https://github.com/vllm-project/vllm/blob/v0.35.0/vllm/v1/core/sched/scheduler.py#L815-L832)
- [Preemption behavior](https://github.com/vllm-project/vllm/blob/v0.35.0/vllm/v1/core/sched/scheduler.py#L1877-L1922)
- [GPU worker cleanup](https://github.com/vllm-project/vllm/blob/v0.35.0/vllm/v1/worker/gpu/model_runner.py#L1286-L1300)
- [Offloading configuration and limitations](https://docs.vllm.ai/en/v0.35.0/features/kv_offloading_usage/)
