# Operating TokenMeter with the vLLM scheduler plugin

TokenMeter decides who runs. A small plugin inside vLLM carries it out in every
decode step. Both sides talk over a Unix socket, so they run on the same host.

The plugin has not run on a GPU yet. Its tests use vLLM's own scheduler code
with a pretended model. Do the first start on a test server.

## 1. Install

The RPM holds everything; nothing is downloaded.

| Path | Purpose |
|---|---|
| `/usr/bin/tokenmeter` | The service, and the `check` and `benchmark` commands |
| `/usr/share/tokenmeter/vllm-scheduler` | The plugin, plain Python files |
| `/run/tokenmeter/scheduler.sock` | The socket, created by TokenMeter |
| `/var/lib/tokenmeter/benchmark.toml` | The benchmark table |

The plugin works with **vLLM 0.35.0 only** and refuses to start with any other
version. Update vLLM and TokenMeter together.

## 2. Start vLLM with the plugin

vLLM on the host:

```sh
PYTHONPATH=/usr/share/tokenmeter/vllm-scheduler \
vllm serve MODEL \
    --scheduler-cls tokenmeter_scheduler.scheduler.TokenMeterScheduler
```

The user that runs vLLM must be able to open the socket: add it to the
`tokenmeter` group.

vLLM in a container: add these options, and the same `--scheduler-cls`.

```sh
-v /usr/share/tokenmeter/vllm-scheduler:/opt/tokenmeter:ro \
-v /run/tokenmeter:/run/tokenmeter \
-e PYTHONPATH=/opt/tokenmeter
```

- Mount the directory `/run/tokenmeter`, not the socket. The socket is a new
  file after every restart of TokenMeter.
- With SELinux in enforcing mode, check that the container may connect to the
  socket.
- `TOKENMETER_SOCKET` changes the path the plugin uses.

vLLM must run with the `fcfs` scheduling policy and asynchronous scheduling
(both are defaults), without speculative decoding and without pipeline
parallelism. The plugin stops vLLM at startup if one of these does not hold.

**Agents must reach vLLM only through TokenMeter.** The plugin pauses requests
it has no rule for and ends them after `reconnect_limit_secs`. This includes
requests sent to vLLM directly.

## 3. Configure

`[scheduler]` in `config.toml` is required. An existing installation needs it
before the update, otherwise the service stops with exit status 2:

```toml
[scheduler]
max_active = 100   # most requests that generate at the same time
min_active = 20    # the lowest number a speed level may reduce it to
```

Optional settings and their defaults:

| Setting | Default | Meaning |
|---|---|---|
| `server.status_listen` | not served | Address of the BAND data |
| `server.first_token_secs` | 900 | Deadline for the first token |
| `probe.context_tokens` | 0 | Prompt size of a benchmark request |
| `scheduler.socket` | `/run/tokenmeter/scheduler.sock` | The plugin's socket |
| `scheduler.benchmark` | `/var/lib/tokenmeter/benchmark.toml` | The benchmark table |
| `scheduler.limit_hold_secs` | 5 | How long a lowered limit stays low |
| `scheduler.start_protect_secs` | 2 | How long a new request runs before a pause |
| `scheduler.max_pause_secs` | 14400 | Longest single pause |
| `scheduler.reconnect_limit_secs` | 7200 | When paused requests without rules end |
| `scheduler.starved_turn_secs` | 5 | First turn after a return to memory |
| `scheduler.starved_turn_growth` | 1.5 | Growth of that turn each time |
| `scheduler.starved_context_tokens` | 200000 | Largest context while memory is short; 0 is no limit |
| `scheduler.compact_stems` | `["summar", "continu"]` | Words that mark a compact request |
| `scheduler.compact_max_output_tokens` | 20000 | Output limit of a large compact request |

New optional fields in the policy files:

- `speed_level` (0 to 100) in a group's `config.yaml` or a member's file: the
  part of the model's top speed that each assured request gets. The higher of
  the two applies. It has no effect before the first benchmark.
- `assured_requests` (1 or more) in a member's file: how many of the member's
  requests carry that assurance.

`tokenmeter check` validates everything and shows what each speed level costs.
The service logs the same warnings when it starts and after every policy change.

## 4. Benchmark

Run it once before speed levels are used, and again after a change of model,
hardware or vLLM settings. No agent is served in the meantime.

1. In `[probe]`, set `context_tokens` and `max_tokens` to the size of real
   requests, and `measure_secs` to about 30. The installed values are examples;
   1000 seconds per step would take more than a day.
2. Leave vLLM running with the plugin and run:

   ```sh
   systemctl stop tokenmeter
   runuser -u tokenmeter -- tokenmeter benchmark --runs 3
   systemctl start tokenmeter
   ```

It measures 1 running request, then 2, and so on until GPU memory is full. 100
steps of 30 seconds take about an hour, and three runs take three hours. With
`--runs 3` the table holds the medians.

`max_active` may not be higher than the last measured number. If memory was not
full at vLLM's `--max-num-seqs`, the benchmark says so.

## 5. Watch

`GET /band` on `status_listen` shows the limit, the free positions (BAND), each
group's share, whether its assurance holds, and the state of each engine. It has
no access control, so bind it to an address agents cannot reach.

An assurance's `held` is `true` or `false` when it is known, and `null` when it
is not: there is no benchmark, or the engine has not reported its speed in the
last two seconds.

| What happens | Effect |
|---|---|
| TokenMeter stops | The agents' connections close, and vLLM ends their requests |
| The plugin's connection breaks | Running requests go on by the last rules; new ones wait in TokenMeter |
| vLLM restarts | Its requests fail; waiting ones start when the plugin is back |
| `benchmark_outdated` is true | The model, the GPU or a vLLM setting is not the one that was measured, so speed levels are inaccurate. The log names the difference. Run the benchmark again |
| `memory_starved` is true | Requests are moved out of GPU memory and computed again later. Lower `max_active` if it stays |
