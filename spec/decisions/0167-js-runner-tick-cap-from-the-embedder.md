---
status: accepted
amends: [24]
summary: >-
  The JS runner reads one WASI environment value, RESTACT_JS_MAX_TICKS, that lowers its interrupt-tick
  cap for hosts without wasm fuel. It can only lower: a larger value is clamped, and a malformed one
  fails every frame with internal. restactd gives guests an empty environment, so the value never
  applies there. No wit/, frame or discovery change.
---
# ADR-0167 — The JS runner's interrupt-tick cap, lowered by the embedder

**Status.** Accepted 2026-11-12 by Chris Byrd, with the design's recommendations: the name, the fail-closed rule
for a bad value or `0`, Python as a separate follow-up, and this ADR as a new record rather than an
in-place amendment. **Amends:** ADR-0024 (sub-decision 4). **Feature token:** none (D4). **Driven by:**
embedders that run the runner without wasm fuel, such as a jco host on Node, Cloudflare Workers, Deno or a
browser, where the cap is the runner's only CPU bound. D2, the facts list, the per-run environment-read alternative and the
stale-value residual were revised on 2026-12-08 to rest on ADR-0171 D11, by Chris Byrd's ruling on restactd#1998.

## Context

The runner counts calls of the QuickJS interrupt handler (a tick, about 10,000 poll points) and past
`MAX_INTERRUPT_TICKS` (4,000,000) aborts the script as `cpu-budget` (ADR-0024). The constant sits above
what restactd's per-verb fuel ceiling can run, and a host unit test pins that product, so under restactd
the cap never preempts fuel or the wall limit.

On a host with no fuel the cap is the only bound, and it is coarse: about 4e10 poll points, minutes of CPU,
far looser than a Workers-class CPU limit. A measured `while(true){}` took 210 seconds to trip under jco on
Node. Such an embedder needs a lower cap, set by the host, that no script, caller or stored value can
influence.

Facts the decision rests on:

- restactd builds every guest `WasiCtx` through one helper (`verb_wasi_ctx`, used by the invoke path and
  the deploy probe) that sets no environment and no arguments. The process-isolation worker uses the same
  helper, so both backends give guests an empty environment. The worker's own OS environment never
  reaches a guest.
- Both shipped runners already import `wasi:cli/environment` through wasi-libc, and the host's import
  allowlist accepts it. Reading the environment adds no linker requirement for any embedder.
- Both real hosts make a fresh instance per invocation, and the runner refuses a second call on an instance
  (ADR-0171 D11).
- A script has no environment API: there is no `process`, `std` or `os`, and QuickJS is built without its
  libc module.

## Decisions

- **D1 — One environment value, `RESTACT_JS_MAX_TICKS`, in ticks, which can only lower the cap.**
  - *Unit.* A tick is what the runner counts. It is deterministic for a script, an input and a runner
    build, and identical natively and in wasm. Fuel does not convert honestly, since a tick costs about
    0.5M to 7.8M fuel by workload. Milliseconds fail on workerd, which freezes clocks during compute.
  - *Parse rules.* The runner reads the name on each frame.
    1. Unset, or empty after trimming ASCII whitespace, is the default, `MAX_INTERRUPT_TICKS`. Empty counts
       as unset because templating often renders an unset value as `NAME=`. It falls back to restactd's
       own bound, never to no bound.
    2. Otherwise the value must match `[0-9]+` after trimming: no sign, `_`, `.`, exponent, hex prefix or
       non-ASCII digit. Leading zeros are fine.
    3. `0` is invalid. Many configurations use 0 for "unlimited", which this contract cannot honour, and
       reading it as "trip at once" would surprise the other camp.
    4. A value of 1 or more becomes `min(value, MAX_INTERRUPT_TICKS)`. A digit string too large for a
       `u64` counts as above the default and clamps. Raising is impossible. Clamping rather than refusing
       keeps one embedder setting valid across runner versions whose default moves.
    5. An invalid value, including non-UTF-8 (reachable natively only), makes the runner refuse every
       frame, run and validate alike, with `internal`. The message names the variable and does not echo the
       value. The script is never evaluated.
    6. Set the value at most once. With duplicates the libc picks the first and the runner looks no further.
  - *Where it is read.* In `Guest::invoke`, after the frame is parsed and before the mode dispatch, so a
    misconfiguration fails at the embedder's first validate. The effective cap applies to the run mode and
    to any later mode that executes. Validate keeps the default because it never executes. The tick error is
    unchanged, `cpu-budget` with `script CPU budget exhausted`, so ADR-0147's attestation and every code
    table stay as they were.
- **D2 — The value is per instance, not per call.** wasi-libc caches the environment at an instance's first
  read, so an embedder MUST present the same environment for an instance's whole life. An instance serves one
  call and refuses a second (ADR-0171 D11), so per instance is per call. A host that pools never-used spare
  instances cannot give a spare a cap chosen per call; a driver-level cap fits it, and a lower per-call cap
  needs a fresh instance.
- **D3 — A verb author, a caller or an object value cannot influence the cap.**
  - Under restactd the guest environment is empty by construction, and nothing a request carries reaches
    the helper that builds it. A host test pins both the empty environment and the empty arguments.
  - The cap is out of band. The frame carries the script and the input, which are the attacker's bytes, and
    never the cap.
  - A script has no way to read the environment.
  - Even an embedder, the only party that can set it, cannot raise the cap above the built-in default.
  - This is a CPU bound, not a capability. No authority changes.
- **D4 — No `wit/`, x-restact schema, draft, registry or discovery change, and no feature token.** The
  value travels through `wasi:cli/environment`, which is outside `wit/` and already imported. No REST:ACT
  client can observe it: restactd never sets it, and `cpu-budget` already exists. Leaving it unset is the
  off switch, and restactd's permanent state. Conformance does not change.
- **D5 — The in-process and process backends behave identically**, because both build the guest context
  through the same helper. No store is touched.
- **D6 — The Python runner gets no parity here.** Its monty interpreter offers no instruction or tick
  budget, only wall-clock durations that the runner leaves off, so a host without fuel has nothing to lower
  and the tier has no consumer. Parity first needs a CPU bound in that runner, which is its own change. When
  one exists it reuses D1's rules (lower-only, clamp, empty means unset, fail closed) under its own name.
- **D7 — Contract documentation lives with the runner.** `examples/js-runner/README.md` states the
  environment contract, the calibration and the restactd behaviour, and the operator reference notes that
  the variable is not a host setting.

## Alternatives considered

- **A field in the frame (a new mode or header byte).** Rejected: it changes the frame that restactd and
  every other embedder encode, it sits in band beside untrusted bytes, and ADR-0024 intends to replace the
  frame with a `script` import. Its one advantage, that an old runner fails closed, is covered by an
  embedder's load-time check (cap 1 plus an empty loop must answer `cpu-budget` quickly).
- **A new WIT import.** Rejected: it changes `wit/`, which needs approval and a coordinated change set, and
  every host, restactd included, would implement a knob restactd never uses.
- **WASI command-line arguments.** Rejected: the runner is a reactor with no main, and the environment is
  the conventional key-value channel.
- **A cap in milliseconds.** Rejected: workerd freezes clocks during compute, so a pure loop would never
  trip; it is non-deterministic; and under restactd it would duplicate the wall limit.
- **Lowering the fixed default for everyone.** Rejected: it would preempt restactd verbs given high fuel and
  break the product the host test pins.
- **Letting the value also raise the cap.** Rejected: a misconfigured embedder could remove its only CPU
  bound. Lower-only keeps the built-in cap a ceiling everywhere.
- **Ignoring a bad value and using the default.** Rejected: quieter, but it hides a misconfigured safety
  bound. A typo becomes a JS-tier outage on that host, surfaced at its first validate.
- **restactd deriving a cap from per-verb fuel and setting it.** Rejected: fuel is exact already, a second
  coarser bound could trip first and change error paths, and restactd would become a setter.
- **Reading `wasi:cli/environment` directly on every run, so the value is true per call under instance
  reuse.** Not needed: it needs a new dependency in the untrusted-script trusted base or a runner-local
  world, and the runner serves one call per instance (ADR-0171 D11), so no call can see another's value.
- **A lint banning the name in the host source.** Rejected: the empty-environment test is stronger, because
  it also catches an inherited environment.
- **Amending ADR-0024 in place.** Rejected: it would bury a contract with outside embedders inside an older
  record. ADR-0024 carries a pointer here instead.

## Consequences

- An embedder without fuel can match the runner's CPU bound to its own platform limit with one environment
  value. restactd, its fuel ceiling and its error paths are unchanged.
- The runner build changes, so the host's pinned runner hash moves at the next release, and an embedder that
  pins the runner by hash picks the cap up only from a released runner.
- A fuel-less embedder that forwards its own process environment would hand the runner whatever that holds.
  The README says never to do so, and a malformed value fails closed.
- Under restactd one extra, empty `get-environment` call runs per invocation.

## Channel reach

None of the channels sees it. The HTTP API, discovery, the error codes and the OpenAPI document are
unchanged, since restactd never sets the value. The `restact mcp` bridge and the `plugins/` skills do not
change, and the verb-author cheat-sheets need no edit because a verb cannot observe the cap. Embedders that
build on the host library have fuel and an empty guest environment, so they get no knob and need none. The
only consumer is a third-party host that runs the runner without fuel.

## Residual risk

- **Ticks are not time.** The cost of a tick varies about 15 times by workload, and builtins that loop
  natively without polling still escape (ADR-0182 closes all but its listed residuals). A fuel-less host keeps its own deadline, such as a worker
  terminate or a platform CPU limit.
- **An old runner ignores the value without saying so.** The hash pin and the embedder's load-time check
  catch this; a frame field would have failed closed.
- **A stale value cannot reach a second call.** An instance serves one call (ADR-0171 D11), so a changed
  environment never meets a call that cached the old one.
- The Python tier still has no CPU bound of its own where fuel is absent (D6).

## References

ADR-0024 (sub-decision 4), ADR-0147, ADR-0161 (the runner frame's later modes); `examples/js-runner/README.md`;
`examples/js-runner/src/lib.rs` (`tick_cap`); `host/src/wasm_exec/clocks.rs` (`verb_wasi_ctx`);
`host/src/wasm_exec/frame.rs` and `host/src/wasm_exec/js_tick_env_tests.rs` (the pins).
