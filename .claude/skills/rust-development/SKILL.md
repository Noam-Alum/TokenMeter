---
name: tokenmeter-rust-development
description: Apply the TokenMeter Rust engineering standard when designing, implementing, testing, packaging, or reviewing any crate in this workspace (policy config, identity/LDAP, throughput measurement, allocator, gateway) or its CI, RPM and Docker release. Use together with the TokenMeter developer specification.
---

# TokenMeter Rust Development

Write maintainable, idiomatic Rust with one authoritative implementation of each
rule. TokenMeter is a transparent inference gateway: it identifies users by
source IP through the Domain Controller, loads YAML policy from `groups/`,
measures vLLM throughput, allocates slots, and proxies requests to vLLM. The
developer specification defines product behavior; this skill defines how the
code is written, tested and shipped.

## Establish the design before coding

- Inspect the existing workspace layout under `crates/`, the root `Cargo.toml`,
  dependency APIs, and tests before choosing an implementation. Prefer a
  dependency's documented safe API to a custom workaround; consult the pinned
  dependency's source or official documentation if necessary.
- Identify which part of TokenMeter owns the behavior (policy, identity,
  measurement, allocator, gateway) and which rules the type system, `serde`,
  or an existing library already guarantees. Do not duplicate those rules
  elsewhere.
- When the spec is silent or ambiguous, do not invent behavior silently.
  Pick the simplest reading, mark it in code with a short comment naming the
  spec section, and raise it in the pull request.
- Introduce a crate, module, wrapper, constructor, dependency, or trait only
  when it provides a concrete ownership, safety, reuse, or testing boundary.
  MVP code need not preserve an inferior unpublished API.

## Organize the workspace by responsibility

- Keep `lib.rs` and `main.rs` focused on module declarations, public exports,
  initialization, and the entry point. Put domain behavior, errors, and unit
  tests in the modules that own them.
- Mirror real domain boundaries in named files and directories, using modern
  module paths such as `policy/group.rs` and `policy/validation.rs`. Do not
  create empty placeholder modules or catch-all `utils` helpers.
- Keep the allocator pure: no networking, no clocks, no global state. It takes
  the policy, measured throughput and current demand or bindings, and returns
  allocations and slot decisions. The gateway owns I/O and calls it.
- Put external systems behind narrow traits owned by the consumer: the
  Domain Controller lookup (source IP to LDAP name) and the vLLM client used
  by the gateway and throughput measurement. Production implementations and
  test fakes implement the same trait; there is one code path above it.
- Load configuration into typed `serde` structs, then validate only the
  invariants types cannot express (quotas totalling more than 100%,
  non-positive priorities, a member name in more than one group). Validate a
  whole policy before it becomes active; never activate a partially valid one.
  Do not revalidate bounds already guaranteed by a Rust integer type.
- Keep units explicit in names and types: percentages vs. tokens per second
  vs. slot counts. `slot_quota` is a promised percentage of all vLLM
  slots, not a cap; `"0%"` means out-of-band.
- Keep public APIs intentional. Document error conditions, units, ownership,
  thread safety, and cancellation behavior where applicable.

## Prefer safe and explicit implementations

- No `unsafe` anywhere in this workspace, including build scripts.
  `unsafe_code = "forbid"` is set at the workspace level; do not relax it.
  Never mutate the process environment to configure a library.
- Prefer ordinary Rust types and explicit errors over sentinel values, global
  state, or panics. Unknown IPs, users not in any group, an unreachable DC,
  invalid YAML, and vLLM failures are expected conditions with typed errors.
- Async code (gateway, LDAP, measurement) must be cancellation-safe. A client
  disconnect or the 15-minute time-to-first-token deadline must release any
  bound slot exactly once. Prefer RAII guards for slot bindings over manual
  release calls.
- Make time injectable (configurable deadline, test clock or paused Tokio
  time) so deadline behavior is testable without waiting 15 minutes.
- Never log LDAP bind credentials. Keep secrets out of config files that are
  committed or shipped in the RPM.

## Keep builds and artifacts clean

- Use `build.rs` only for real build-time work. Keep it deterministic and
  limited to Cargo's declared inputs and output directories.
- Use Cargo's environment variables for crate-local paths. Do not infer the
  repository root by climbing parent directories.
- Keep test fixtures (sample `groups/` trees, fake DC mappings, mock vLLM
  responses) in one test corpus under `tests/` or the owning crate. Do not
  copy them during compilation or ship them in the binary, RPM or image.
- The RPM ships the binary, the systemd unit and a default config directory;
  nothing test-only. The Docker image installs that RPM rather than copying
  a separately built binary, so both artifacts contain the same build.

## Write tests that prove behavior

- Test observable outcomes of real implementations: accepted and rejected
  configs, boundary conditions, state transitions, and error mapping. Avoid
  tests that compare a hardcoded value with another constant or only check
  that a dependency exists.
- Spec conformance tests drive the real allocator, policy loader and gateway
  with independently specified expected outcomes from the spec, and name the
  spec section they check. At minimum: the section 5 table (8.57 / 21.43,
  28.57 / 71.43, 100), the section 3.3 out-of-BAND example (25% per group,
  5% for a 20% user), and the section 4.4 BAND walkthrough (0, 20 free, CP
  binds 20).
- Test the gateway end to end against a mock vLLM and a fake Domain
  Controller: streamed response passed through unchanged, deadline timeout,
  first token stopping the timer, and slot release on completion and on
  client cancellation.
- Compare floating-point throughput with an explicit tolerance.
- Verify packaged artifacts, not just the source tree: install the RPM in a
  clean container, check its file list (runtime files present, fixtures
  absent), and start TokenMeter from the released Docker image.

## Enforce and review the standard

- The root `Cargo.toml` declares edition 2024, `rust-version = "1.85"`,
  resolver 3, shared package metadata, shared dependency versions under
  `[workspace.dependencies]`, and workspace lints. Every member crate uses
  `edition.workspace = true`, `rust-version.workspace = true`, and
  `[lints] workspace = true`.
- Commit `Cargo.lock`: TokenMeter ships an executable, RPM and image, and CI
  runs with `--locked`.
- CI runs formatting, locked builds, strict Clippy, tests, rustdoc, and a
  build on the declared MSRV. Do not claim a check passed when it was not
  run; report which targets were actually exercised.
- Before handing off, review the change against these rules: correct module
  ownership, existing safe APIs, necessary abstractions only, one
  authoritative implementation, meaningful tests, and clean artifacts.
  Report verified checks and any gaps; do not bypass gates to get a green run.

Typical Cargo checks:

```sh
cargo fmt --all -- --check
cargo check --workspace --all-targets --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --all-targets --locked
cargo doc --workspace --no-deps --locked
cargo +1.85 check --workspace --all-targets --locked
```

Authoritative references: the TokenMeter developer specification,
[Rust Book: modules](https://doc.rust-lang.org/book/ch07-05-separating-modules-into-different-files.html),
[Rust API Guidelines](https://rust-lang.github.io/api-guidelines/),
[Cargo workspaces](https://doc.rust-lang.org/cargo/reference/workspaces.html),
[Cargo build scripts](https://doc.rust-lang.org/cargo/reference/build-scripts.html),
[Tokio cancellation and time](https://docs.rs/tokio/latest/tokio/time/index.html),
and the pinned dependency's own documentation.
