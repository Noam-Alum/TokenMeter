# TokenMeter: project notes for Claude sessions

TokenMeter is a transparent inference gateway in Rust. It sits between agents and
a vLLM endpoint, identifies each user by source IP through the Domain Controller
(LDAP), and allocates the endpoint's shared throughput to groups and users
according to YAML policy.

Two documents are authoritative. Read them before changing behavior:

- Product behavior: `docs/TokenMeter-Developer-Specification.pdf` (working draft,
  29 November 2026, 6 pages). A digest is below because the PDF is awkward to read
  from a terminal.
- How code is written, tested and shipped: the `rust-development` skill in
  `.claude/skills/rust-development/SKILL.md`. Apply it to every code, test,
  packaging or review task.

The status sections describe the work for issue 3 of 27 December 2026, on top of
commit `fca86e8`. Check the code before relying on them; update this file when
they go stale.

Issue 3 (allocation and slot binding) follows `docs/issue-3-scheduler-plan.md`.
Operators read `docs/scheduler-operations.md`.

## Spec digest

### 1. Architecture and request lifecycle

Agent → TokenMeter ("Request"); TokenMeter → Domain Controller ("Identify via
LDAP"); TokenMeter → vLLM ("Bind slots").

- **Identity (1.1):** the request's source IP is looked up at the Domain
  Controller, which maintains the IP-to-user mapping. The returned identity is
  matched to a member's YAML `name`; that member's group policy applies.
- **Time to first token (1.2):** one 15-minute deadline starts when the request
  reaches TokenMeter. It covers the LDAP lookup, waiting for capacity, and waiting
  for the first generated token. A queued request keeps its client connection
  open. If the deadline expires first, the request times out. The first output
  token ends the timer.
- **Transparent response (1.3):** vLLM generates the response; TokenMeter relays
  it on the original connection in the endpoint's normal format and streaming
  behavior. The agent sends no TokenMeter-specific user, group or priority fields.

### 2. Policy configuration

Each directory under `groups/` is one group; the directory name is the group
name. `config.yaml` holds the group policy; every other YAML file is one member.
Configuration is validated before it becomes the active policy in RAM.

```yaml
# groups/cp/config.yaml
priority: 5
promised_tps: 30
# groups/cp/alon.yaml
name: ns1234354
priority: 2
# groups/cp/talya.yaml
name: ns12312452
priority: 5
```

| Scope | Field | Meaning |
|---|---|---|
| Group | `promised_tps` | Promised **percentage** of total endpoint throughput. Zero makes the group out-of-BAND. |
| Group | `priority` | Relative weight among eligible groups with positive promises. |
| Member | `name` | User identity returned by LDAP. The filename only labels the member. |
| Member | `priority` | Relative weight within the group's entire allocation, including borrowed capacity. |

Group promises together allocate 100% of endpoint capacity. A total above 100%
must be rejected before activation.

### 3. Throughput allocation

The **BAND** is the number of slots currently free for binding. A full endpoint
can have zero free slots while groups keep their claims on future releases.

- **Group promises and surplus (3.1):**
  `group target (T/s) = endpoint throughput (T/s) × promised_tps / 100`.
  Satisfy each active group up to the smaller of its promise and its demand.
  Share spare capacity among groups with positive promises and unmet demand in
  proportion to group priority:
  `extra share = free capacity × group weight / sum of weights of eligible groups that still need capacity`.
  When a group cannot use its full share, redistribute the remainder among the
  eligible groups.
- **Users (3.2):** divide the group's current allocation among its active users
  by member priority; redistribute unused shares to users with unmet demand. A
  user's weight counts once across all their agents and requests. The SLA is on
  the user's aggregate output T/s; vLLM splits it among that user's concurrent
  requests, and there is no per-request commitment.
- **Out-of-BAND groups (3.3):** groups with `promised_tps: 0` may borrow what is
  left after promised and prioritized demand is satisfied. Active out-of-BAND
  groups share the leftovers **equally** (group priority does not apply). Member
  priorities divide only their own group's allocation. Example: four such groups
  get 25% of the remainder each; a user entitled to 20% of one group gets 5% of
  the remainder.

### 4. Slot binding and borrowing

- **Fixed pool (4.1):** vLLM starts with a fixed sequence-slot count and
  TokenMeter uses the same constant as its logical pool (100 slots ↔ 100 logical
  slots). BAND = fixed count − slots bound. TokenMeter estimates how many slots
  can deliver a target T/s; a slot count alone does not fix an output rate.
- **Binding lifetime (4.2):** a waiting request consumes a slot only when
  admitted. One single-sequence request is one binding. Concurrent requests have
  separate bindings, all counted toward their owner's allocation. A binding is
  reusable when its upstream work ends, including confirmed cancellation.
- **Lend and reclaim (4.3):** unused capacity is lent. A borrower keeps its
  binding until release, even when the owning group returns (no preemption). As
  slots free up, restore unmet promises before making new loans. When several
  groups are below their promises, share successive releases by group priority;
  a group back at its promise leaves that restoration round.
- **Walkthrough (4.4), 100-slot endpoint:** E-PLAN has borrowed everything and CP
  is the only group below its promise. (1) CP arrives: E-PLAN 100 bound, BAND 0.
  (2) Twenty E-PLAN sequences finish: E-PLAN 80 bound, 20 free, BAND 20. (3) CP
  binds all 20: E-PLAN 80, CP 20, BAND 0.

### 5. Worked examples (100 T/s endpoint, CP promised 30%, Alon:Talya = 2:5)

| Demand | CP | Alon | Talya |
|---|---|---|---|
| CP receives its promise; both users busy | 30 T/s | 8.57 T/s | 21.43 T/s |
| Only CP is active; both users can use the surplus | 100 T/s | 28.57 T/s | 71.43 T/s |
| Only Talya is active and can use the full endpoint | 100 T/s | 0 T/s | 100 T/s |

These are aggregate user targets. Free-slot counts depend on actual bindings and
cannot be derived from these rates.

## Code map

Cargo workspace: edition 2024, MSRV 1.85, resolver 3, `unsafe_code = "forbid"`,
shared dependency versions in the root `Cargo.toml`.

**`crates/tokenmeter-config`** loads and fully validates both inputs; it never
returns a partial value.

- `settings.rs`: `Settings::load(path)` for `config.toml`. Sections: `[server]
  listen, status_listen?, first_token_secs`, `[ldap] host, password`, `[vllm]
  host, token`, `[probe] prompt, max_tokens, measure_secs, context_tokens`,
  `[scheduler]` (required; `max_active` and `min_active` have no default, the
  rest do), `[groups] path`. Unknown keys are rejected. Secrets are
  `SecretString` and never appear in `Debug` or logs. Relative paths resolve
  against the config file's directory. Errors are one line with line and column.
- `policy.rs`, `policy/loader.rs`, `policy/validation.rs`, `policy/error.rs`:
  `Policy::load(root)`, `Policy::groups()`, `Policy::lookup(name)` (exact match on
  member `name`). Groups are sorted by directory name, members by file name. A
  group is a subdirectory containing `config.yaml`; other entries are ignored.
- Value types: `Percent` (whole number 0 to 100), `NonEmptyString`, `HttpUrl`.
- Validation rules: unknown keys, wrong types and out-of-range values fail at
  parse time; a group with no members, a member name in more than one file
  (anywhere in the tree), and promises totalling more than 100% are rejected.

**`crates/tokenmeter-allocator`** is pure: no I/O, no clocks, no global state.
Times are passed in as durations.

- `division.rs`: `Demand` groups the requests once; its `divide()` splits the
  running limit over groups, users and requests (sections 3.1 to 3.3, speed
  levels, classes).
- `limit.rs`: `running_limit()` from a `SpeedTable`; `LimitControl` holds and
  corrects it over time; `split_limit()` divides it over the replicas, at least
  one position for each that is owed anything.
- `admission.rs`: `admit()` picks waiting requests, with a `Ledger` for fairness
  over time. `starvation.rs`: longer turns while memory is short. `check.rs`:
  what a policy costs and what cannot work.

**`crates/tokenmeter`** is the service binary plus a library.

- `main.rs`: parse CLI, init logging, load settings, policy and benchmark table,
  then serve, or run `check` or `benchmark`. Invalid configuration exits with
  status 2 (the systemd unit sets `RestartPreventExitStatus=2`).
- `cli.rs`: `--config/-c` (default `/etc/tokenmeter/config.toml`), `--log-level`
  (`error|warn|info|debug`, env `TOKENMETER_LOG_LEVEL`, flag wins), subcommands
  `check` and `benchmark --runs 1|3`; none serves.
- `logging.rs`: journald when stderr is the systemd journal stream, plain stdout
  otherwise. Key values are repeated in the message text because rsyslog only
  sees the message. Unix-only as written.
- `active_policy.rs`: `ActivePolicy` holds an `Arc<Policy>` snapshot in a watch
  channel (`current()`, `subscribe()`). `watch()` reloads after a 500 ms quiet
  period; an invalid change is logged and the previous policy stays active.
- `clients.rs`: `ClientRegistry`, the set of source IPs seen (IPv4-mapped IPv6
  stored as IPv4).
- `identity.rs`: the `Identity` trait. `NoDirectory` stands in for LDAP and
  fails every lookup, so the binary answers 503 to every identified path.
- `vllm.rs`: the `Vllm` trait, `HttpVllm` (HTTP only), and `address()`, which
  gives a request the id and rank the engine knows it by.
- `gateway.rs`, `gateway/`: identity, queue, forwarding and relay under one
  first-token deadline. Nothing is sent to the agent before the first token.
  Error bodies must not name TokenMeter or vLLM, because users see them and the
  gateway is meant to be invisible.
- `scheduler.rs`, `scheduler/`: `Broker` decides who runs. Events only record
  what happened; `Broker::run` then decides once for all of them, so a new
  event must not decide itself. `broker/ticket.rs` has the `Ticket`s (RAII
  bindings), `broker/status.rs` the BAND data. `link.rs` is the Unix socket;
  `replica.rs` one engine's state; `protocol.rs` the messages. Both sides test
  their messages against `crates/tokenmeter/tests/fixtures/messages.json`:
  change it with `protocol.rs`, `rules.py` and `link.py`.
- `benchmark.rs`, `benchmark/`: the measurement and its table file, which names
  the server it was made on (`Setup`). The broker compares it with every engine
  that connects and warns when they differ.
- `status.rs`: `GET /band`. `report.rs`: the text of `tokenmeter check`, and the
  same warnings in the log whenever a policy becomes active.

**`vllm-scheduler/tokenmeter_scheduler`** is the Python plugin that runs inside
stock vLLM 0.35.0 (`--scheduler-cls`), standard library only. `rules.py` applies
snapshots and updates, `turns.py` chooses the requests of each step (pure),
`link.py` is the socket, `scheduler.py` the subclass of vLLM's `AsyncScheduler`.

**`packaging/rpm`**: `build.sh` builds a source RPM and binary RPM from an offline
vendored build; version comes from `crates/tokenmeter/Cargo.toml`. Ships the
binary, hardened systemd unit, sysusers entry, default `/etc/tokenmeter/config.toml`
(mode 0640), an empty `/etc/tokenmeter/groups`, sysconfig, rsyslog rule writing
`/var/log/tokenmeter/tokenmeter.log`, logrotate config, and the plugin in
`/usr/share/tokenmeter/vllm-scheduler`.

**Tests:** `tokenmeter-config/tests/{policy,settings}.rs` with fixtures under
`tests/fixtures/`; `tokenmeter-allocator/tests/` (`spec.rs` for the spec's
numbers); `tokenmeter/tests/`: `gateway.rs` (mock vLLM and fake directory over
TCP), `scheduler.rs` (broker with a fake plugin), `benchmark.rs` (simulated
engine), `status.rs`, `active_policy.rs`, `binary.rs`, and `plugin.rs` (real
plugin and real broker, ignored by default). `vllm-scheduler/tests` runs the
plugin on vLLM's own scheduler files with a pretended model.

## Status: what is not built yet

- Identity: the LDAP lookup from source IP to user name (issue 2). Until then
  the service answers no one.
- The live GPU test of the plugin (`experiments/phase0/live.py`, and a first
  benchmark). Nothing here has run on a real vLLM.
- The context cache: moving a request's context to RAM or disk and back. The
  plan allows it only after the live test proves exact restoration. Until then
  vLLM recomputes a context that was moved out.
- User recognition by Kerberos is in an open pull request (branch
  `mvp/implement-user-recognition-via-kerberos`), which changes many of the same
  files and replaces the LDAP lookup described here.
- CI and the Docker image (the skill requires the image to install the RPM).
- LiteLLM integration.

## Known deviations and open questions

Raise these rather than deciding silently (the skill requires a code comment
naming the spec section and a note in the pull request).

- **Promises below 100%** are accepted (deliberate, commented in
  `policy/validation.rs`), although the spec says promises "together allocate
  100%". Only totals above 100% are rejected.
- **Priority 0** is accepted for groups and members (tested), although the skill
  lists "non-positive priorities" as an invariant to validate.
- **`promised_tps` is a whole number** (`u8`); the spec does not say whether
  fractional percentages are allowed.
- **Slots** (section 4.1): the budget is `scheduler.max_active` requests per
  decode step, not vLLM's `--max-num-seqs`; more requests than that may be in
  memory and take turns. Speeds come from the benchmark table, not an estimate.
- **Section 4.4** is tested for its end state only: CP gets its 20 positions at
  once by pausing borrowers. The spec's walkthrough waits for releases.
- **Priority 0 in the allocator:** such members are never assured. In a group
  with a promise they share leftovers like zero-promise groups. Users without a
  group come last.
- **Unknown source IP** is answered 403, an expired deadline 504, a body above
  64 MiB 413; `/metrics` and vLLM's management paths 404. The spec names none.
- **Shares count steps, not time** (`turns.py`): one step gives one token.
- **Members with assured requests** do not divide their group's share exactly by
  priority (section 3.2): assured requests come first, as the plan decides.
- **Oversold check:** it uses the highest level of the group itself, as the plan
  says. A higher level in another group lowers the limit further, and then the
  assurance can break without a warning.
- **A full engine:** when every place or all memory is taken by borrowers, an
  assured request waits until one ends. Moving them out needs the context cache.
  Keep `--max-num-seqs` well above `max_active`.
- **An engine that never comes back** keeps its positions and bindings, because
  nobody can confirm that its work has ended. Restarting TokenMeter frees them.
- **Memory of waiting requests:** a body stays in memory while its request
  waits, up to 64 MiB each. Nothing limits their total; what to answer when it is
  full is not decided.
- **Request ids:** the gateway appends its own id to `X-Request-Id` (and to
  `request_id` in `/v1/responses`), so agents see it in the answer's id.
- **`https` to vLLM** is a startup error.
- **LDAP settings** hold only `host` and `password`: no bind identity, search
  base, or definition of the IP-to-user query.
- **Out-of-BAND group priority** has no effect per section 3.3, but the field is
  still required in `config.yaml`.

## Commands

```sh
cargo fmt --all -- --check
cargo check --workspace --all-targets --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --all-targets --locked
cargo doc --workspace --no-deps --locked
cargo +1.85 check --workspace --all-targets --locked
# The plugin, with Python 3.12 and a source checkout of vLLM 0.35.0:
cd vllm-scheduler && VLLM_SOURCE=<checkout> PYTHONPATH=.:tests python -m unittest discover -s tests
VLLM_SOURCE=<checkout> cargo test -p tokenmeter --test plugin -- --ignored
packaging/rpm/build.sh            # needs rpm-build, systemd-rpm-macros, rust-toolset
```

The `tokenmeter` crate builds and tests on Linux only (`std::os::unix` in
`logging.rs`, Unix sockets, `kill -HUP` in `tests/binary.rs`). The other two crates
are portable, except one path test of `tokenmeter-config` that fails on Windows.
Report which checks actually ran; never claim one that was not run.

## Repository

Upstream is `github.com/Noam-Alum/TokenMeter`. Pull requests go to
`mvp/implementation`; `main` holds only the initial commit.
