---
status: accepted
amends: [47, 82, 119]
summary: >-
  restactd compiles component bytes in a child process: the host binary run again with an empty
  environment, which caps its own memory (RLIMIT_DATA on Linux) and CPU time before it reads the bytes.
  A breach is 400 invalid-component and nothing is stored. Compiles share a small pool, each caller's
  compiles wait their turn, and none outlives its request.
---
# ADR-0164 — Compiles run in a child process under a memory and CPU ceiling

**Status.** Accepted 2026-11-11 by Christopher Byrd, together with the design questions as recommended. On the
unenforced ceiling he ruled that a host which cannot enforce it refuses to boot, unless the operator sets
`RESTACT_COMPILE_ALLOW_UNENFORCED`. The override covers only "not enforced" and "could not commit", never a
fingerprint mismatch or a probe with no answer (D2). **Feature token:** none. **Driven by:** restactd#1386.
**Depends on:** ADR-0119 (its one compile function and verified deserialize).

**Amended (2026-12-08, restactd#1405):** a reset whose quiesce times out, or is skipped because the wasm in-flight cap is `0` or above 4294967295, no longer goes on. It answers `503 unavailable` having changed nothing (ADR-0047's amendment of that date), which closes Residual risk 11.

**Amended (2026-12-09, restactd#2130):** the probe proves each allocation by the growth of the child's `VmData` while it is held, and reads a success that grew less than three quarters of what was asked, a second thread that never started, or a `VmData` that could not be read as a *broken probe*: its evidence cannot be trusted, whether the build's probe allocation was optimized away or the platform refused a thread (for example `EAGAIN`), so neither verdict on the ceiling stands. The refusal names the cause. The host refuses to boot on a broken probe, and `RESTACT_COMPILE_ALLOW_UNENFORCED` never covers it (D2): that override waives a ceiling the probe proved unenforced or could not commit under, and a broken probe proves nothing, so booting on it would waive a check that never ran.

**Amended 2026-12-23, accepted by Christopher Byrd (restactd#1716).** D4's wait rule differs for a first use and a reload: each waits for at least half of the time it has left, at most 64 first uses wait, a waiting first use holds no component bytes, and an isolation worker states its time left.

**Amends** three earlier decisions:

- ADR-0082's 2026-11-11 amendment, whose compiled-unit cap was taken to bound compile memory and does not;
- ADR-0119, in four places: D4's per-entry cap, the cache fingerprint's inputs, D5 (a failed cache check recompiles
  in the host process), and the warning it gives for process isolation with the cache off;
- ADR-0047, the operator reset: it takes a compile slot after its quiesce and before its wipe, answers `503` having
  changed nothing when no slot comes in time, and is exempt from the request timeout, as ADR-0125 D5 makes the
  checkpoint.

**Amended 2026-11-15, approved by Nathan Byrd (D4).** Under `RESTACT_ISOLATION=process` an unusable cache root (not
writable, or without a working `flock`) refuses boot with a message naming the directory and the fix, because the
host's slot directory lives there (*amended by [ADR-0180](0180-workers-hold-no-compile-cache-key.md): the marker directory is deleted*). This supersedes ADR-0172's "cache read-only ... compiles on each
request" for isolation hosts; a host without isolation keeps that behavior.

**Amended by [ADR-0177](0177-worker-confinement-under-process-isolation.md) (2026-11-17):** after it reads the request header and opens its own memory map, and before it reads the module, the compile child applies a Landlock domain that grants no path, in both executor modes (D8 there). It exits 8 when a required domain fails to apply and 9 when its memory map is unreadable.

**Amended by [ADR-0180](0180-workers-hold-no-compile-cache-key.md) (2026-11-18):** under process isolation only the server compiles, so D4's per-instance `slots/<id>` serves no worker and D5's `WireCompile` hand-off to a worker is removed. The per-instance `refused/<id>` directory and the file markers are deleted; the lazy negative cache is in memory only.

**No draft, `wit/`, x-restact schema, registry or discovery change.** Every response uses an
existing code, and the ceiling is the host's resource policy, not something a client or a verb can ask for.

**Amended by [ADR-0168](0168-loaded-component-cache-byte-bound.md) (2026-11-17):** a reload that must compile, of a component the loaded-component cache let go, takes a deploy-class turn as one shared ring item, not the lazy priority class or single-flight leadership; a compile charged above twice the artifact cap is refused with the reason `charge`; and a worker takes its loaded-component bound from the request.

## Context

An uploaded component is compiled by Cranelift inside the host process. ADR-0082's amendment put a count in front of
the compile (functions, types and trampolines, weighted) on the theory that compile memory follows that count.
Measuring hostile shapes against it showed that it does not. Uploads the count accepts at its default compile at up to
4.85 GiB (a 2.46 MB upload). A 2 KB upload of 100 memories, each with a byte near each end, reaches 3.2 GiB, because
Wasmtime builds a 16 MiB image for each memory. The other drivers found were:

- funcref tables precomputed to a million entries;
- long instantiation import lists;
- types hidden behind opaque aliases;
- string transcoding adapters;
- register allocation that grows faster than linearly with one function's live values;
- per-function peaks added together across the compile threads.

Four of the six do not depend on anything the count reads, and each new Wasmtime release can add another. A deploy
request cut by the 60 s request deadline also left its compile running for 82 s, so the deadline bounded neither memory
nor CPU. One principal may have 64 uploads in flight, enough to take the host down.

Memory stays used after a compile, too. Every accepted deploy keeps its compiled form in memory, and a compiled form can
carry those memory images: a small upload could pin over 100 MiB.

The threat model is untrusted, possibly malicious uploads. A count cannot bound the compile, but the operating system
can, if the compile runs in a process of its own.

## Decisions

**D1 — Every compile runs in a child process.** In a serving host, every compile of component bytes runs in a
short-lived child: the restactd binary run again with an empty environment except a marker variable,
`RESTACT_COMPILE_CHILD`, and no arguments. On Linux the parent runs `/proc/self/exe`, so the child is the same
build even after an upgrade replaces the file on disk; elsewhere it runs `current_exe()`. `run()` checks the marker
before anything else and enters the child, as it does for `RESTACT_WORKER`, so an embedder's binary works the same way.

`HostBuilder::compile_child_exe(path)` names the binary the host re-executes for its compile child, by default the
running binary. An embedder whose binary cannot enter `run()` before anything else, such as a test harness, names one
that can. The boot probe checks it exactly as it checks the default. The path is canonicalized once at boot, the probe
and every spawn use that canonical path, and a path that does not resolve refuses boot. Replacing the file while the
host runs fails closed, because the seal is bound to the fingerprint.

The parent writes a fixed header on stdin, then the module bytes:

- the limits;
- the function-count limit, or none;
- whether to compile in parallel;
- the artifact size cap;
- a 32-byte key made for this one compile;
- the parent's pid.

The child sets its limits (D2) before it reads the bytes. It then works on a thread with a fixed stack:

1. It runs ADR-0082's count and construct checks, when the header asks for them.
2. It compiles through ADR-0119's one compile function.
3. It refuses a compiled image larger than the artifact cap.
4. It seals the result with the per-compile key.
5. It writes one frame to stdout: the sealed artifact, or a refusal with its reason.

The parent reads the frame's length first and refuses a length over the cap before it allocates. With the cache on, it
re-tags the entry in place under the cache key, opens it, and writes the cache entry only if it opens. The re-tag accepts only bytes
whose per-compile tag verifies. With the cache off, it opens the entry under the per-compile key. Either way it holds
two copies of the artifact at most, and the compile keeps its slot until the open is done.

The child's engine comes from the same configuration as the host's, with two settings that change nothing in the
artifact: on-demand allocation, and serial compilation unless the header asks for parallel. The two engines have the
same fingerprint. A test pins that, and the boot probe (D2) checks it on every start.

The parent no longer parses uploaded component bytes, the count included. It only deserializes sealed artifacts, through
the same verified path as a cache hit.

**D2 — How the ceiling is enforced.**

On Linux the child sets these on itself, in this order:

1. A parent-death signal, then a check that its parent is still the one named in the header.
2. An OOM score of 1000, so the kernel kills the child before the host. This step is best effort, because some
   sandboxes mount `/proc` read-only. The host warns at boot if it did not apply.
3. `RLIMIT_CORE` at 1, a backstop against core dumps. An inherited hard limit of 0 (a container or unit that forbids cores) is kept: the limit is set to the smaller of 1 and the inherited hard limit.
4. `RLIMIT_DATA` at the memory ceiling, with the hard limit equal to the soft one. Since Linux 4.7 it counts brk,
   private writable mappings and memory made writable with `mprotect`. Those are where everything the compiler
   allocates lives. It does not count address space that is only reserved.
5. `RLIMIT_CPU` at the CPU limit, with the hard limit 5 s higher. That gap is wide enough that a multi-threaded compile
   cannot skip from below the soft limit past the hard one between two of the kernel's checks.
6. `RLIMIT_STACK` at most 8 MiB, a backstop for the main thread, whose stack is not counted. The compile runs on another
   thread, whose stack is.
7. Not dumpable. This prevents core dumps and same-user ptrace. It comes last, because once a process is not dumpable
   its `/proc/self` files belong to root, and the OOM score can no longer be written.

If the memory, CPU or core limit cannot be set, or the child cannot make itself not dumpable, it exits without reading
the bytes. A watchdog thread exits the child at the wall backstop. A panic hook exits it with its own code, so a panic is
never mistaken for an allocation failure.

`RLIMIT_DATA` does not count shared or memfd mappings. Wasmtime makes neither while compiling: it builds memfd images
only when it instantiates. On Linux the child checks its own mappings before it answers. A shared writable or memfd
mapping makes it exit with a crash code, so a Wasmtime release that starts making them at compile time fails loudly.

The parent kills the child at the earliest of three times: the deadline of the request or invocation, twice the CPU
limit plus one second after the spawn, or the moment the request ends early, for example because the client closed its
connection. It always reaps the child.

On macOS neither `RLIMIT_DATA` nor `RLIMIT_AS` limits `mmap`. The child, the CPU limit and the wall clock still apply
there, but the memory ceiling is not enforced, and the host and its documentation say so. macOS is a development
platform; production runs the Linux image.

At boot, before anything compiles, the host runs the child twice as a probe. Each probe sets its data limit a margin
above its own measured baseline, and then tries three allocation paths: one large reservation, small allocations on the
main thread, and small allocations on a second thread. With a margin of 512 MiB all three must succeed. With 64 MiB all
three must fail. The host refuses to start in any of these cases:

- the tight probe allocated, so the ceiling is not enforced (Linux);
- the loose probe could not, so the ceiling cannot be met (Linux);
- the fingerprints differ;
- a probe gave no answer within 10 s;
- a probe is broken: a success whose allocation did not grow `VmData` by at least three quarters of what was asked, a second thread that never started, or a `VmData` the child could not read (the check runs after the fingerprint check, on both probes, on Linux).

An operator whose platform does not enforce the ceiling can set `RESTACT_COMPILE_ALLOW_UNENFORCED`. The host then starts
despite the first two cases, logs an error-level warning that names the failed check, and says in its boot line that
the ceiling is not enforced. Every other limit still applies. The override does not cover the last three cases. With
a fingerprint mismatch or no answer no compile can succeed, and with a broken probe the ceiling check never ran, so there is nothing for the override to waive; a failed fingerprint or answer points at the build or its packaging, and a broken probe at either the build or the platform (the refusal says which it saw). Refusing by
default means nobody runs without the bound by accident; the override means a platform such as a kernel before 4.7 can
still run restactd, by the operator's explicit choice.

The parent classifies each outcome from the exit status and from whether it sent the kill itself:

| Outcome | At deploy | At first use of a stored module |
|---|---|---|
| A refusal frame: count, construct, engine validation, image over the cap | `400 invalid-component`, with the reason | `500 internal` |
| Out of memory: `SIGABRT`, or Wasmtime's out-of-memory error | `400 invalid-component`, naming the memory limit | `500 internal` |
| `SIGXCPU` | `400 invalid-component`, naming the CPU limit | `503 unavailable`, `Retry-After` |
| Killed at the request or invocation deadline | the deadline's `504` | `504` |
| Killed at the wall backstop, killed by the kernel, or no process or memory to start one | `503 unavailable`, `Retry-After` | the same |
| A panic, a mapping found by the check, a malformed frame, a tag that fails, any other end | `500 internal`, fixed detail | the same |

**D3 — Where it applies.** It applies to every compile of component bytes:

- deploy (`POST /v1/modules`);
- the three verb-property writes that validate code: a code replace (`PUT :verb/code`), a rollback, and a policy
  write on a Wasm verb, which re-validates the stored code;
- runner registration at boot, and the built-in example and docs verbs, at boot and when an operator reset runs the
  bootstrap again;
- the first use of a stored module whose compiled form is not cached, in the host process or in an isolation worker.

A rollback's bytes come from the verb's history, and a policy write's from its stored code. Both are treated as
untrusted, because they may predate the current limits. Their refusals map like a deploy's. Each names its stored code
by hash until it holds a slot and reads the code only then, so a cached compile reads nothing and a write that waits
holds no module in memory. The hash is the one the verb's record or the matched history entry holds, never one the
request names, so a request cannot learn whether another verb's code is cached or make the host compile it.

A rollback is planned against the verb's history, and the plan is checked again once the slot is held:

- A plan whose target has left history is the write race: `503 unavailable` with `Retry-After`.
- A blob that is missing outright stays ADR-0089 D7's definitive `409`.
- Bytes gone after the slot was held lead to a recheck. If the recheck finds the record unchanged (its SHA-256 equals
  the planned digest), it answers D7's `409`, so store damage never loops a client.

- **Nothing compiles under a lock.** No compile and no wait for a slot happens while a request holds an object lock, a
  verb key, a cluster lock or a pooled connection. A verb-property write compiles before it takes the wasm permit and
  its locks, and the locked half only reuses that result. If the registration changed in between and the bytes did
  not, only the option checks run again. Any other change answers `503 unavailable` with `Retry-After`, and the client
  retries.

- **Runners are not exempt.** Runner registration and the built-in verbs compile in parallel at a fixed 4 threads,
  because their bytes come from the installation. The ceiling counts every thread's memory together, so the thread
  count is fixed: the calibration then holds on any machine.
- **A runner over the ceiling** is withdrawn at boot with a warning that names the limit, as any runner that fails to
  register is.
- **Stored modules compile the way they deployed.** An upload compiles serially at deploy and serially at first use,
  under the same limits. A module the host accepted therefore compiles again, unless the limits were lowered, a
  Wasmtime upgrade raised its cost, or load pushed it past the CPU limit.
- **Boot does not compile stored modules**, so a stored module cannot take down a restart.
- **A stored module refused at first use** answers `500 internal` (`503` for the CPU limit), because the caller did not
  send its bytes.
- **The first-use compile no longer holds the global compiled-component lock.** Concurrent first uses of one module
  wait for a single compile. A waiter whose leader timed out compiles for itself, within its own deadline.
- **Native verbs** compile nothing.

**D4 — Concurrency.** Compiles take a slot from a host-wide pool.

- **Turns.** Each principal's deploy compiles, verb-property writes included, wait in a queue of their own, and the
  pool serves the queues in turn, so no principal holds more than its turn. First-use compiles, and an operator
  reset's reseed, go ahead of deploys.
- **The open host.** On a host with no authentication, every caller is anonymous and shares one queue. Under
  authentication, anonymous callers cannot deploy at all.
- **Why one queue on the open host.** The host-wide limit below caps the queue either way. A shared queue holds at most
  nine request bodies, not 64, and an open host has no identity to share turns by. The cost is that one caller can
  fill the queue and make the others' deploys answer `429`. An operator who needs fairness configures authentication.
- **Limits on waiting.** A principal may have eight compiles waiting, beyond any running. The ninth waiter is refused
  at once with `429 quota` and `Retry-After`. Past 64 waiting host-wide, `503 unavailable`.
- **The wait.** A compile starts at once if a slot is free and nobody is ahead of it. Otherwise a deploy waits only until its deadline less the CPU limit, so a compile that starts has time to finish. A first use or a reload waits until its deadline less the CPU limit or for half of the time it has left, whichever is longer. A first use has an isolation worker's deadline or its call tree's, which are often no longer than the CPU limit, so the deploy rule left it no wait at all. It gives up the deploy's guarantee: a compile that starts late can be cut at the deadline. The CPU limit is a ceiling, and measured compiles need a small part of it. At most 64 first uses wait at once. A compile that cannot get a slot in time answers `503 unavailable` with `Retry-After`. A request whose compiled form is cached never waits, and its cached form is read and opened off the threads that serve requests.
- **An isolation worker states its time left.** Its question to the parent carries the time its call tree has left, and the parent waits by the smaller of that and its own deadline. The value can only shorten a wait.
- **No bytes while waiting.** A first use does not hold the component's bytes while it waits for a slot.

  *Amended 2026-12-23, accepted by Christopher Byrd (restactd#1716).* A first use or a reload waits at most one wall backstop, and with no deadline for the CPU limit. A worker's stated time left also bounds the compile that follows the wait. A first use that shares another caller's compile waits by its own rule, fixed when it arrives, while that compile is queued, and until its deadline once it runs. It does not count toward the 64.

  A first use that shares a compile holds none of the component's bytes while it waits, because only the caller that leads the compile reads them. What bounds the callers that wait this way is the wasm execution permit each one's call holds: at most `RESTACT_MAX_WASM_INFLIGHT` on the host (256 by default), and, within that, one authenticated principal's requests at most `RESTACT_MAX_WASM_INFLIGHT_PER_PRINCIPAL` (64) and all anonymous requests together, under authentication, at most `RESTACT_MAX_WASM_INFLIGHT_ANONYMOUS` (128). Schedule and subscription firings are exempt from the per-principal cap; at most four run at once. With the host-wide cap at `0` there is no host-wide bound.
- **No permit while waiting.** Deploys and verb-property writes resolve their compile before they take a wasm execution
  permit, so they hold neither a permit nor a thread while they wait.
- **The order of the checks does not change**, for a deploy or a verb-property write.
  - The quota check and the per-principal slot come first.
  - Refusals that cost nothing today still compile nothing: a malformed precondition, an anonymous caller the verb's
    write policy refuses, and the cheap name and call-graph checks. A verb-property write still runs its write check
    before it compiles.
  - A request is charged against its quota when compile work happens for it: its child starts, a cached compile is
    opened, or a remembered refusal answers it. Whatever the outcome after that, it is charged once, including when
    its deadline cuts the compile. The charge is shared by the request and the code that runs its compile, and is
    taken when the last of them finishes, so work that outlives the request is still charged. The charge is never
    written from a thread that serves requests, because on PostgreSQL it is a database write. A request that
    completes is charged before its response.
  - A request refused while it waits for a slot (`429` or `503`), or one that ends while it waits, ran no compile and
    is not charged. Charging it would let one principal that holds the slot drain the quota of every tenant that
    retries.
  - Every compile outcome except the deadline is carried to the authorization gate, so `401` and `403` still answer
    first.
- **A slot belongs to the compile, not to the request.** The code that runs the child holds the slot from the spawn
  until the child is reaped and the hand-off is done. A request that ends early, at its deadline or because its client
  went away, has its child killed within a few milliseconds, but the slot is not free until that child is reaped. So a
  slot is never free while a compile runs, and abandoned requests cannot run more children than the pool has slots.
  If the code that runs the child panics, it kills and reaps the child before the slot frees.
- **Deadlines.** The request deadline is passed to the compile, and the child is killed at it. That deadline is
  `RESTACT_REQUEST_TIMEOUT_MS`, the same one ADR-0165 and ADR-0166 build on. A compile waiting for its slot is still
  an open request: it holds its `RESTACT_MAX_INFLIGHT` permit and the body bytes ADR-0165 charged for it until its
  response head. ADR-0166's header and send-stall deadlines are about the connection and are not changed here.
- **Which `503` and `429` is which.** The `503 unavailable` and `429 quota` answers here are told apart from
  ADR-0165's body-budget `503` and ADR-0170's anonymous-share `429 quota` by their detail text, not by their code.
  ADR-0170's anonymous shares apply only under authentication, and there an anonymous caller cannot deploy, so they
  do not meet this queue.
- **The operator reset.** A reset's reseed runs in a task built to outlive the request, so its compiles take no request
  deadline, only the wall backstop. After its quiesce and before its wipe, the reset takes one slot for all its
  built-ins, ahead of every deploy, and waits at most one backstop for it. If none comes, the reset answers
  `503 unavailable` having changed nothing, and the operator runs it again. Every compile in the reseed, runner
  registration included, uses that one slot. The reset keeps every wasm execution permit
  through the wipe and the reseed, so no deploy can take a built-in's name in between; a reset whose quiesce cannot
  drain them refuses before the wipe (ADR-0047, amendment 2026-12-08). Like the checkpoint (ADR-0125 D5), the reset
  is exempt from the request timeout, so its answer reaches the operator. The off switch, authentication and the admin
  lock answer before any wait, and the reset is bounded by its quiesce, one backstop and its reseed. The cost: when
  another compile holds the slot as the reset starts, invocations wait up to one backstop longer than before.
- **Process isolation.** Under `RESTACT_ISOLATION=process`, the pool is a set of lock files in the compile-cache
  directory, under a directory for this run of the host. The host and its workers already share that directory on
  every store. Two hosts on one cache root keep separate pools, and a host's start removes only the directories of
  hosts that have exited. A killed holder frees its slot. A worker that misses the cache takes a slot, checks the cache
  again, and only then compiles.
- **The cache is required under isolation.** With process isolation and the compile cache off, the host refuses to
  start. That setup recompiles every component on every request, and the pool would make those compiles wait on each
  other across the host.
  An unusable cache root (unwritable, or without working `flock`) also refuses boot under isolation, since the host's
  pool files live in it (amendment, approved by Nathan Byrd, 2026-11-15).

Refusals are remembered by the component's SHA-256, the engine fingerprint and the limits, in separate stores for
deploys and for first uses, so one kind cannot push out the other:

- A refusal fixed by the bytes and the limits is kept.
- An out-of-memory refusal is kept for ten minutes, because a system-wide commit limit can cause it.
- A CPU refusal at deploy is never kept, because load can cause it.
- At first use, a CPU refusal is kept for 60 seconds, and only after two in a row.

*Amended by [ADR-0180](0180-workers-hold-no-compile-cache-key.md):* a worker never compiles, so it takes no slot and writes no `slots/<id>` entry; the `refused/<id>` directory and its markers are deleted and the lazy negative cache is in memory only; the server's own scheduler serves a worker's `artifact` query as one of the request's loads.

**D5 — Configuration.** Four variables. Each is read once at boot, and a malformed or out-of-range value refuses the
start. Isolation workers receive the three limits resolved in the hand-off; only the host reads the override, because
only the host runs the probe.

| Variable | Default | Range |
|---|---|---|
| `RESTACT_COMPILE_MAX_MEMORY_MB` | 1024 | 128 to 65536 |
| `RESTACT_COMPILE_CPU_SECONDS` | 30 | 1 to 600 |
| `RESTACT_COMPILE_CONCURRENCY` | 1 | 1 to 64 |
| `RESTACT_COMPILE_ALLOW_UNENFORCED` | unset | boolean (D2) |

There is no off value. The override is not one either: it lets a host start where the ceiling cannot be enforced, and
everything else still applies.

Three engine and cache settings change with this ADR:

- **The artifact cap** (ADR-0119 D4) drops from 160 MiB to 64 MiB, on read and on write. That is about four times the
  largest real entry.
- **Wasmtime's dense memory-image guarantee** drops from 16 MiB to 1 MiB. A sparse memory then costs at most 1 MiB of
  image, in the compile and in the artifact, and dense data still gets its copy-on-write image. This is not what bounds
  memory; the ceiling and the cap do. It makes sparse images a sixteenth of the cost to compile and to refuse.
- **The cache fingerprint** includes the dense-image setting, because Wasmtime's compatibility hash does not cover it
  and it changes the artifact.

Parallel compiles use 4 threads, a constant.

The defaults come from measurement. For each runner and the largest example, the smallest ceiling and CPU limit at which
it compiles through the child were found by bisection, serially and at 4 threads, in the release profile. The memory
default is at least twice the largest of those ceilings, and the CPU default at least four times the slowest compile.
The figures are recorded under Consequences.

Worst-case compile memory per slot is the ceiling, plus the artifact cap of compiled code that is read-only and so not
counted, plus two artifact copies in the parent during the hand-off. At the defaults that is 1,216 MiB with one slot,
plus the host's baseline.

*Amended by [ADR-0180](0180-workers-hold-no-compile-cache-key.md):* workers receive no compile limits and no `WireCompile`; the limits stay with the server and the child it spawns.

**D6 — Errors and the log.** The new details are fixed text that names the variable and its value. A validation error
keeps the engine's reason, as before. No other Wasmtime text, signal number or stderr reaches a response.

The host logs one warning line for each compile that is not accepted, carrying:

- the class and whether it was a deploy or a first use;
- the first 12 hex digits of the component's SHA-256;
- its size;
- the limits;
- the elapsed time;
- the raw exit status.

It never logs the caller's subject. The boot line names the limits, the child's measured baseline, and whether the OOM
score applied. When the host starts on the override, the boot line says the memory ceiling is not enforced and names
the failed check, and an error-level line says what that costs.

**D7 — Amendments.**

- **ADR-0082's compiled-unit cap stays as an early refusal** that names its numbers, but it is not a memory bound. Its
  figures cover only the shapes measured. The ceiling here is the bound. The count now runs in the child, so it applies
  only to bytes that compile. A component already in the compile cache is not counted again, even after the limit is
  lowered. The count guards compiles, and a cache hit compiles nothing.
- **ADR-0119 changes in four places.**
  - D4's per-entry cap is 64 MiB.
  - The fingerprint includes the dense-image setting.
  - D5: a failed cache check recompiles through the child, never in the host process.
  - Process isolation with the cache off refuses to start instead of warning.
- **ADR-0119's other rules hold, extended to two processes.** There is one compile function and one verified
  deserialize. The new re-tag only moves a valid tag from the per-compile key to the cache key, so the only bytes that
  can be opened are still Wasmtime's own output for a component this host compiled.

## Alternatives considered

- **Keep counting, with a cap per function body, a cap on total code and serial compilation.** Each fix closes one
  measured driver; the next Wasmtime release can add one the count does not read. Lost because it can never be shown
  complete.
- **`RLIMIT_AS` instead of `RLIMIT_DATA`.** It counts address space that holds no memory: the binary, allocator arena
  reservations, thread stacks, and whatever Wasmtime reserves when it creates an engine. The ceiling would need a margin
  that changes with every dependency. Lost.
- **A cgroup v2 `memory.max` as the mechanism.** It needs a delegated, writable cgroup, which containers do not get by
  default, and it exists only on Linux. Lost as the main mechanism. It could be added where a delegated cgroup exists
  (restactd#1397).
- **A separate compiler binary.** A second artifact to ship, pin and keep fingerprint-identical with the host. Lost on
  packaging.
- **The child writes the cache entry with the cache key.** It hands the long-lived key to the process that parses
  attacker bytes, and does nothing when the cache is off. Lost.
- **`Engine::precompile_component` in the child, with a function that seals raw bytes in the parent.** It saves a copy,
  but it adds a compile entry point beside ADR-0119's one and an API that would seal any bytes. Lost.
- **Open the child's entry and seal it again.** It holds up to five copies of the artifact at once. Lost to the
  in-place re-tag.
- **Default every executor to the child.** A test binary run as the child would run its own test harness, which spawns
  more children. Instead, only a serving host uses the child, and the black-box suite shows that it does.
- **No dense-image guarantee at all (0).** An image would then need data for at least half its span. It would take
  copy-on-write images from any component whose data is less than half dense, possibly the runners, which would slow
  every JavaScript and Python instantiation. Not taken unless the calibration shows both runners keep their images at
  0.
- **Parallel compiles on every core.** The counted memory would then grow with the machine. A ceiling measured on one
  machine would not hold on a bigger one. Lost to a fixed thread count.
- **One deploy compile per principal, the rest refused.** It refuses exactly the parallel deploys a CI job sends. Lost
  to queues served in turn.
- **Refuse at once when the pool is busy.** It breaks clients that do not retry, and refuses whoever arrives second
  rather than whoever is heavy. Lost to a wait bounded by the deadline.
- **A verb-property write waits for its slot where it compiles today.** It would hold a wasm permit while it waits, and
  under the locks it would hold the object's lock and the verb's. Lost to compiling before the permit and the locks.
- **One pool per cache root.** Hosts that share a cache root would share slots, so one host's uploads could make
  another's deploys wait or fail, and one host's start would clear another's remembered refusals. Lost to a pool per
  run of the host.
- **Workers never compile; the host warms the cache before it dispatches.** A worker that met an uncached callee
  mid-composition would have to fail the call, and isolation would behave differently from the in-process backend.
  Lost.
- **An off value for the ceiling.** An unbounded compile is the defect being fixed. An operator who needs more raises
  the number.
- **A failed probe is always fatal, with no override.** No host would ever run without the bound, but a platform that
  does not enforce `RLIMIT_DATA` for `mmap` could not run restactd at all. Lost to a refusal by default with an
  explicit override.
- **The override covers every probe failure.** A fingerprint mismatch or a probe with no answer means no compile can
  succeed, so booting would only give a host whose every deploy fails, and a broken probe proves nothing about the ceiling, so booting on it would waive a check that never ran. Lost.
- **The request holds the slot.** A client that closed its connection would free the slot while its child ran on, so
  a loop of abandoned requests could run children outside the pool. Lost to the slot belonging to the compile.
- **Charge every request that reaches the queue.** Simpler, but a principal holding the slot would then drain the
  quota of every tenant that retried. Lost to charging only when compile work happens.
- **The reset waits for its slot after the wipe.** A reset that got no slot would leave a wiped store with nothing
  reseeded, and while it waited a deploy could take a built-in's name. Lost to the slot before the wipe.
- **The reset's wait bounded below the request timeout**, instead of exempting the reset. The wait would have to fit
  in the timeout less the quiesce, which leaves nothing under a short timeout, and a reset whose reseed compiles cold
  could still meet `504`. Lost to the exemption the checkpoint already has.

- *Amended 2026-12-23, accepted by Christopher Byrd (restactd#1716).* The options considered for the first-use and reload wait, besides the rule taken:
  - **A constant floor of 5 s.** It does not follow the timeouts an operator sets, and a deadline of 5 s or less is spent waiting and ends `504`.
  - **A smaller reserve**, a fixed expected compile time in place of the CPU limit. The number is as arbitrary as the floor, and with that much time or less left the wait is nothing again, so composed calls, hooks and lowered timeouts stay as they were.
  - **Measured compile times.** A restarted host has no history. An uploader decides how long its components take, so one principal could move an average for everyone, and a time stored per component needs a new stored field and is wrong after an engine upgrade or on another machine.
  - **More slots, or slots by core count.** Each slot adds up to 1,216 MiB at the defaults, so counted memory would grow with the machine, and one principal can fill any fixed number of slots. The operator has `RESTACT_COMPILE_CONCURRENCY`.
  - **A background pass that compiles after start.** It breaks D3's rule that boot compiles no stored module, so it needs a ruling of its own, with turns per owner, a budget and way given to live calls.
  - **A setting for the wait.** An operator has no figure to base it on, four settings already move the wait, and a long value brings back `504` unless the wait stays capped. A setting can be added later; a shipped one is hard to remove.

## Consequences

- On Linux, a compile of uploaded bytes cannot commit more than the ceiling of private writable memory, whatever the
  bytes are. Its resident size can exceed the ceiling by at most the artifact cap. It cannot use more than the CPU
  limit. A request's deadline ends its compile.
- Host-wide, compile memory is bounded by a constant set by the three limits and the artifact cap, not by the number
  of callers or uploads.
- Uploads compile serially, one core per slot, at deploy and at first use. A component with many functions takes longer
  to deploy than before. Runners and built-in verbs compile at 4 threads.
- Every compile costs a process spawn. Calibration (dist profile, glibc, odyssey 8c/16t; the child's baseline is
  240 KiB of data segment, a probe round trip including the spawn is 0.28 s):

  | Artifact | Threads | Counted units | Artifact | Wall | CPU | Least memory | Least CPU limit |
  |---|---|---|---|---|---|---|---|
  | py-runner (5.9 MB) | 4 | 8,616 | 16.9 MB | 1.57 s | 5.2 s | 301 MiB | 6 s |
  | js-runner (1.0 MB) | 4 | 3,544 | 3.7 MB | 0.37 s | 1.3 s | 95 MiB | 2 s |
  | netizen, the largest example (167 KB) | 1 | 3,296 | 0.6 MB | 0.19 s | 0.17 s | 23 MiB | 1 s |
  | netizen | 4 | 3,296 | 0.6 MB | 0.06 s | 0.19 s | 39 MiB | 1 s |

  Memory is bisected to 8 MiB and the CPU limit to 1 s. At 1024 MiB, 30 s and a 64 MiB cap the three rules hold: the
  memory default is above twice the largest minimum (602 MiB, rounded up to 640), the CPU default is above four times
  the slowest CPU time (20.8 s), and the largest artifact is 16.9 MB, under 32 MiB. A wasm-runner compiler component (#1262) was not built here and has no row. Whether each runner's image stays at dense-image 0 was not measured
  separately; both artifacts above are made at the 1 MiB guarantee.
- Deploys from different callers take turns for the one slot by default. A caller with more than eight compiles waiting
  is refused with `429`. On a host with no authentication, all callers share one queue. A request refused or abandoned
  while it waits is not charged against its quota.
- A client that closes its connection mid-compile ends that compile; a retry compiles again.
- An operator reset that cannot get a slot for its reseed answers `503` and changes nothing; the operator runs it
  again. The reset is no longer cut by the request timeout: it answers when it finishes, after at most its quiesce,
  one backstop and its reseed.
- A verb-property write that races a change to the verb's registration answers `503` and is retried, where it used to
  compile under the locks.
- A deploy refused at the wasm permit after its compile ran is charged against its quota. Before, the permit came first.
- Lowering the function-count limit does not refuse a component that is already in the compile cache.
- A component whose data is spread sparsely over more than 1 MiB of a memory initializes by copying at each
  instantiation, instead of from a shared image.
- Cache entries made before this change no longer match the fingerprint, and are recompiled.
- A host on macOS has no compile memory bound and says so at boot. A Linux host whose probe finds the ceiling not
  enforced, or not attainable, refuses to start unless its operator sets `RESTACT_COMPILE_ALLOW_UNENFORCED`; it then
  has no compile memory bound, and every boot log says so.
- The wall backstop is twice the CPU limit plus one second. A compile held to 10 s of CPU measured about 11.6 s of wall
  time, under the backstop of 21 s, and the `400` CPU status tells a CPU kill from a backstop kill.
- Process isolation needs the compile cache. An operator with no writable `HOME` sets `RESTACT_COMPILE_CACHE_DIR`.
- An embedder's binary must reach `restactd::run` without side effects when `RESTACT_COMPILE_CHILD` is set, as it
  already must for `RESTACT_WORKER`.
- Tests that construct an executor directly still compile in their own process. Only a serving host uses the child.

## Channel reach

- **HTTP API.** New `400 invalid-component` details on deploy, code replace, rollback and a policy write on a Wasm
  verb. New causes of `429 quota` on the same four, and of `503 unavailable` and `500 internal` on them and on a
  verb's first invocation. An operator reset can answer `503`, having changed nothing, and is not cut by the request
  timeout. The boot line names the limits. The probe, and isolation with the cache off, add boot refusals; the
  override is visible only in the boot log.
- **`restact mcp` bridge and `restact` CLI.** They pass the problem details through, `Retry-After` included, and need no
  change.
- **`plugins/` skills.** The configuration and SDK cheat-sheets list the four variables, what the override costs, and
  the new refusal causes.

## Residual risk

1. **The child is a resource boundary, not a privilege boundary.** It runs as the host's user and can read what the
   host can read. A memory-safety bug in Wasmtime's parser or Cranelift, driven by the bytes, owns the child, and the
   host loads the child's artifact as native code. This is the trust the host already placed in Cranelift. Confining
   the child with seccomp or Landlock would narrow it to the artifact path (restactd#1396).
2. **Memory kept after a deploy is not bounded in total.** Each accepted module keeps its compiled form in memory, up
   to the artifact cap plus its memory images, and nothing evicts it (restactd#1393). This ADR bounds the size per
   module, not the number of modules.
3. **macOS has no compile memory bound, and nor does a Linux host started on the override.** The override is the
   operator's choice and is logged at every start, but nothing on the wire shows it.
4. **Mappings the limit does not count.** The check before the child answers sees only the mappings still present then.
   A shared or memfd mapping made and removed during a compile would escape the ceiling unseen. No Wasmtime release
   does this today.
5. **Allocation failure and stack overflow look alike.** Both end the child with `SIGABRT`, and both get the memory
   wording. The log keeps the raw status.
6. **CPU time depends a little on load.** Contention for shared cores and caches can push an honest compile near the
   limit over it. At deploy that refusal is not remembered, so a retry can pass. At first use it answers `503` and is
   remembered for at most 60 seconds.
7. **A caller can keep the pool busy in turn.** A caller can keep a slot busy for the CPU limit with each upload. Other
   callers wait their turn or get `503`, which costs them no quota. This is bounded and attributable; a quota of
   compile seconds per caller would narrow it (restactd#1398).
8. **Across processes the pool has no order.** Under process isolation, the host and its workers poll the lock files,
   so first-use compiles go first only within one process.
9. **A container memory limit below the host's compile budget** lets the kernel kill a compile (answered `503`), or the
   host itself if the child's OOM score could not be set.
10. **A Wasmtime upgrade that raises a runner's cost past the ceiling** withdraws that runner at boot. The black-box
    suite registers both runners at the defaults, so this shows on the upgrade's pull request.
11. **Closed (2026-12-08).** A reset whose quiesce timed out used to leave the wasm permits free during its reseed, so
    a deploy of an already cached component, which needs no slot, could take a built-in's name before the reseed
    registered it. Such a reset now refuses with `503` and changes nothing (ADR-0047, amendment 2026-12-08), at the
    cost of letting a long invocation delay a reset.

12. *Amended 2026-12-23, accepted by Christopher Byrd (restactd#1716).* A first use that ends in `503` can hold a wasm execution permit, and under isolation a worker, for
    half of the time it had left, or longer where that time is more than twice the CPU limit.
    One that shares a compile can hold them longer still: it waits to its deadline while the compile runs, and answers `503` if that
    compile ends with nothing to share, no slot is free and its own limit has passed.
13. *Amended 2026-12-23, accepted by Christopher Byrd (restactd#1716).* First uses are served in arrival order, so one principal's burst goes ahead of other principals'
    first uses.

## References

- restactd#1386 (this decision), restactd#1354 (the compiled-unit cap), restactd#1393 (retained compiled components),
  restactd#1262 (the wasm runner).
- Follow-ups: restactd#1396 (confine the child), #1397 (a cgroup where one is delegated), #1398 (a compile-seconds
  quota), #1399 (the count's weights), #1400 (isolation workers exec the running binary).
- ADR-0047 (operator clean reset); ADR-0125 D5 (the checkpoint's exemption from the request timeout).
- ADR-0082 and its 2026-11-11 amendment; ADR-0119 (verified compile cache); ADR-0147 (attested codes).
- ADR-0165 (request-body budget), ADR-0166 (connection cap and client deadlines), ADR-0170 (anonymous shares).
- `host/src/compile_cache.rs`, `host/cwasm/src/lib.rs`, `host/src/wasm_exec/lifecycle.rs`, `host/src/process_exec.rs`,
  `host/src/lib.rs`.
- `scripts/compile-ceiling-test.sh`, `scripts/component-limits-test.sh`.
- `docs/configuration.md`, `docs/reference/errors.md`, `docs/operate/troubleshooting.md`.
- Linux `setrlimit(2)` (`RLIMIT_DATA` since 4.7, `RLIMIT_CPU`, `RLIMIT_CORE`, `RLIMIT_STACK`), `prctl(2)`
  (`PR_SET_PDEATHSIG`, `PR_SET_DUMPABLE`), `proc(5)` (`oom_score_adj`), `core(5)`. Wasmtime's
  `Config::memory_guaranteed_dense_image_size`.
