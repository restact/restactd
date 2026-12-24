---
status: accepted
amends: [164]
summary: >-
  Under RESTACT_ISOLATION=process each worker confines itself before it reads its request: a Landlock domain limited to the
  store, the compile cache and the system libraries, plus a seccomp filter (sockets, exec, new processes). RESTACT_WORKER_CONFINEMENT defaults to
  required, so a host without Landlock refuses to start. Workers get an allowlisted environment; the compile child gets its own domain.
---
# ADR-0177 — Workers confine themselves under process isolation

**Amended by [ADR-0180](0180-workers-hold-no-compile-cache-key.md) (2026-11-18):** D4's grants drop the cache root, every execute right and the global `/proc` read; D5 adds the cache root to the withheld paths and drops the default key from stdin; D6's exec, fork and ptrace denial becomes possible (added 2026-12-24, restactd#1720); D7 reads one request frame at step 4 and sends queries only after step 8; D8's workers spawn no child; D9's `WireRequest` drops the compile limits and cache root and carries K_b and the artifact answer cap; and the #1511 residual is replaced.

**Status.** Accepted 2026-11-17: a maintainer ruled on the design (Option B, defaults D1 to D9, and the socket filter of B2c). **Date:**
2026-11-17 · **Amends:** ADR-0164 (the compile child gets a Landlock domain) · **Feature token:** none · **Driven by:** restactd#1512 ·
**Relates to:** ADR-0019, ADR-0100 D9, ADR-0119, ADR-0125 D1, ADR-0161, ADR-0178, restactd#1511, restactd#1517.

**No draft, `wit/`, x-restact schema, registry or discovery change.** No request or response changes shape or status; a verb has
no file or socket access either way, so no client, verb or plugin sees a difference.

## Context

Under `RESTACT_ISOLATION=process` each request runs in a worker, a re-execution of the server binary that runs the verb tree
(ADR-0019). The threat model is an untrusted upload: a verb, a script or a crafted input to a runner that finds a Wasmtime,
Cranelift or runner escape and runs native code as the worker. ADR-0119 bounded what such a worker can plant in the compile cache,
and ADR-0161 conceded that it opens the store and commits its own writes. Until this ADR a worker had everything else the
server's user had:

- the parent's `/proc/<ppid>/environ` and its secrets (the HS256 key, a database URL, OTEL headers, any cloud credential),
  and its siblings' environment and descriptors;
- every 0600 file of the user, which on a development host includes ssh keys and a kubeconfig, and the secrets-backend files
  the parent names;
- any pathname or abstract unix socket (an ssh agent, `docker.sock`, a desktop bus) and any TCP, UDP, MPTCP or SCTP connection,
  so cloud metadata and internal services;
- a signal to the parent;
- the whole environment, minus a denylist that missed whatever an operator added later.

ADR-0178 makes the parent and the workers non-dumpable, which closes the `/proc` routes to the server's environment and memory.
It does not touch the files, the sockets or the environment the worker was started with. The compile child (ADR-0164) runs in
both executor modes and could read its dumpable parent's `environ` in in-process mode, where no worker exists.

## Decisions

**D1. The mode.** `RESTACT_WORKER_CONFINEMENT` takes `required`, `best-effort` or `off`; anything else refuses to start, naming
the variable. Under `RESTACT_ISOLATION=process` the default is `required`: the operator chose isolation for its boundary, so a
host that cannot confine its workers refuses to start (exit 1). That covers a kernel without Landlock or with it disabled, a
container whose seccomp profile blocks the `landlock_*` syscalls, an architecture the socket filter does not cover, and every
non-Linux host. `best-effort` confines as far as it can and warns about the rest; `off` skips it and warns. Without isolation there
is no worker, and the variable sets only the compile child's mode (D8), where the default is best-effort.

**D2. The boot probe.** Boot builds the plan from the real configuration, then re-executes the binary as a probe child that applies
that plan and reports what the kernel enforced. The parent never restricts itself. The probe catches a kernel or profile that
reports Landlock but refuses the ruleset. `required` needs the plan fully enforced with `no_new_privs`. `best-effort` drops the
socket filter first, and runs the workers unconfined if the filesystem plan still fails. The boot line `worker confinement:`
names the Landlock ABI, the rights that are on, what stays open and the socket filter.

**D3. The plan travels in `WireRequest`.** Every request carries `confinement` as `Undecided`, `Skip` or `Apply(plan)`, and the
parent's pid. A worker refuses `Undecided`, and `ProcessExecutor::new` starts there, so an embedder that never decides has no
unconfined worker. A worker that cannot apply an `Apply` plan refuses to serve and never falls back: `best-effort` is decided
at boot, not per worker.

**D4. What a worker keeps.** The plan grants:

- the store directory `<data-dir>/store` read-write, and the compile-cache root read-write;
- the server binary (read, execute) and the `/usr/lib*` and `/lib*` trees, with `/etc/ld.so.cache` and `/etc/ld.so.preload`
  when present, for the compile child's exec and lazy `dlopen`;
- `/proc` read-only, for the compile child's own memory-map check;
- `/dev/null` and `/dev/urandom`;
- on PostgreSQL, the resolver files (`/etc/resolv.conf`, `hosts`, `nsswitch.conf` and the rest of the lookup files, each by name, never
  all of `/etc`), the TLS files the URL or the `PG*` variables name, a unix-socket path the URL names, and `~/.pgpass` only when
  neither the URL, `PGPASSWORD` nor `PGPASSFILE` gives a password source (a non-empty `PGPASSFILE` is the only password file read;
  an empty one counts as unset, as it does for sqlx).

Landlock rules attach to inodes and a grant on a directory covers everything beneath it, so no subdirectory can be withheld from
a worker. The Fs store therefore keeps its files under `<data-dir>/store`, and the host's own files stay at the data-directory
root outside every grant.

*Amended by [ADR-0180](0180-workers-hold-no-compile-cache-key.md):* the plan grants the store, `/usr/lib*` and `/lib*` read only (no execute), `ld.so.cache`, `/proc/self` read, `/dev/urandom` and the PostgreSQL files. The server binary, every execute right, the cache root, `ld.so.preload`, `/dev/null` and the global `/proc` grant are gone.

**D5. Secret files stay outside every grant.** `identity.key` and `identity.key-id` sit at the data-directory root and are
always in the secret list for a filesystem store, with the `RESTACT_SECRETS_*` files and an explicit
`RESTACT_COMPILE_CACHE_KEY_FILE`. Boot refuses, in `required` and `best-effort`, when any of them resolves at or beneath a granted
path (compared on resolved paths, by component). The claim is that a worker cannot read `identity.key` from disk; the parent still
sends the key to each worker on stdin (ADR-0173), so a worker holds it in memory.

*Amended by [ADR-0180](0180-workers-hold-no-compile-cache-key.md):* the compile-cache root joins the withheld paths, so a root at or beneath a grant refuses boot, and the parent hands a worker no cache key.

**D6. The seccomp `socket()` filter.** Landlock's TCP rules do not cover MPTCP (`IPPROTO_MPTCP`), SCTP or UDP, and a review
measured MPTCP connecting from a worker with "no TCP" on Linux 7.2. Each worker therefore installs a seccomp filter
(`seccompiler` 0.5.0, x86_64 and aarch64 only) after the domain, on every thread (`TSYNC`):

- a filesystem or in-memory worker gets no sockets at all, `AF_UNIX` included;
- a PostgreSQL worker keeps `AF_UNIX`, `AF_INET`/`AF_INET6` stream sockets with protocol 0 or TCP, and datagram sockets with protocol
  0 or UDP (name resolution); every other family, type and protocol is refused, MPTCP, SCTP, raw and packet sockets among them;
- `socketpair` is limited to `AF_UNIX` for both kinds;
- `io_uring_setup`, `io_uring_enter` and `io_uring_register` are refused, since `IORING_OP_SOCKET` creates a socket without a
  `socket()` call;
- the type argument is compared with `SOCK_NONBLOCK|SOCK_CLOEXEC` masked out, and the x32 variants of each number are named on
  x86_64;
- a refusal returns `EACCES`, so std errors stay ordinary and nothing is killed; every syscall the table does not name passes.

One refusal is a kill. A syscall from a foreign architecture (a 32-bit `int 0x80` entry, for example) gets `KILL_PROCESS` from
seccompiler's architecture-validation prologue. That is stricter than the `EACCES` rule above and is not configurable; std, tokio
and the runners never make such a call. On any other architecture, or where the filter cannot install, `required` refuses to
start, `best-effort` warns and runs with Landlock only, and `off` skips it. Landlock still limits a PostgreSQL worker's TCP to the database port on ABI 4 and newer.

*Amended by [ADR-0180](0180-workers-hold-no-compile-cache-key.md):* no rule carries execute, so no program file can be run by path. Landlock does not path-check a memfd, so the filter refuses exec itself.

*Amended 2026-12-24 (restactd#1720):* the filter also refuses `execve`, `execveat`, `ptrace`, `fork`, `vfork` and any `clone` without `CLONE_THREAD`, with `EACCES`, for both kinds. A worker therefore starts no process and runs no second program, a memfd included; an escape can still run native code inside the worker. `clone3` passes its flags in memory, which a filter cannot read, so it answers `ENOSYS` and glibc starts the thread with `clone`. The x32 numbers of `execve`, `ptrace` and `execveat` differ from the plain ones and are named separately. Where `best-effort` drops the filter, a worker can still do all of this.

**D7. The worker's sequence.** A worker runs these steps while it is single-threaded, in this order:

1. `PR_SET_PDEATHSIG` with `SIGKILL`, as the first act of the process, so no worker outlives the server and writes the store after a
   new server took the data directory (ADR-0125 D1). The lock's descriptor stays close-on-exec, so a worker holds no handle on
   it. Ruling (Christopher Byrd, 2026-11-18): approved, with the moment between the lock dropping and the signal landing on Linux,
   and a worker living to its wall-clock budget off Linux, as accepted residuals;
2. `oom_score_adj` 1000, so a worker is the OOM killer's first choice as the compile child is. It is written before the
   worker turns non-dumpable, because a non-dumpable process cannot write its own `oom_score_adj`, and before the domain, which makes
   `/proc` read-only;
3. non-dumpable (ADR-0178);
4. reading the request from stdin, which names the plan and the parent's pid;
5. a strict `getppid() == parent_pid` check. After the server dies the worker is reparented, so only an exact match proves the
   server is alive; a liveness probe of the recorded pid would accept a reused one;
6. a refusal if `/proc/self/task` lists more than one thread, since a sibling thread would keep no domain;
7. the Landlock domain: filesystem rights, TCP `connect` limited to the database port on ABI 4 and newer, and the signal and
   abstract-unix-socket scopes on ABI 6 and newer;
8. the seccomp filter.

The data-directory lock descriptor, like every descriptor the server opens, is close-on-exec, so a worker cannot release or
reuse the lock. Startup also marks every descriptor from 3 up close-on-exec, including ones the server inherited, so a
worker holds only descriptors 0 to 2 (see Residual risk).

*Amended by [ADR-0180](0180-workers-hold-no-compile-cache-key.md):* step 4 reads one `Request` frame instead of stdin to the end, and a worker sends no query until step 8 is done.

**D8. The compile child has its own domain.** The child (ADR-0164) applies a Landlock domain in both executor modes, after it has
read the request header and opened its memory map, before it reads the module:

- the domain reaches no path; the maps descriptor is opened before it, because Landlock mediates `open` and not `read`;
- no TCP at ABI 4 and newer, and the signal and abstract-socket scopes at ABI 6 and newer;
- its mode travels in the request header, never the environment. It is `required` under process isolation unless the variable says
  otherwise, and best-effort without isolation, where only an explicit `off` removes it, since no worker exists to refuse for it;
- exit status 8 means a `required` apply failed and 9 means the memory map was unreadable;
- a worker maps its own decision onto the child it spawns: `Apply` is `required`, `Skip` is off and `Undecided` is `required`.

This closes the child's read of `/proc/<ppid>/environ` in in-process mode, which ADR-0178 does not reach. The boot line `compile ceiling:`
names the child's domain.

*Amended by [ADR-0180](0180-workers-hold-no-compile-cache-key.md):* a worker spawns no compile child. The child belongs to the server alone, and its domain is unchanged.

**D9. The worker's environment is an allowlist.** A worker starts from `env_clear()` plus `WORKER_INHERITED` (and
`WORKER_INHERITED_PG` for a PostgreSQL parent), named one by one so a future `RESTACT_PG_*` or `*_TOKEN` name cannot pass by
prefix. Everything else a worker needs travels resolved in `WireRequest`: the compile limits and cache root, the connector prefix, the
secrets mount pattern and the caps, never the operator's raw settings. A guard test classifies every environment name that
worker-path code reads as allowlisted, handed over, or parent-only with a reason, and fails on an unclassified one, so a new read
cannot quietly split the two backends. A worker holds no `HOME`, so when the grant above names `~/.pgpass` the parent hands the worker that
path as `PGPASSFILE`, resolved by the same function as the grant; a `PGPASSFILE` the parent already holds passes unchanged.
ADR-0100 D9 covers only the OTEL variables; this is the general rule.

*Amended by [ADR-0180](0180-workers-hold-no-compile-cache-key.md):* `WireRequest` no longer carries the compile limits or the cache root, and carries the per-boot key K_b and the artifact answer cap.

**D10. The relation to ADR-0178.** The parent and every worker stay non-dumpable under isolation; ADR-0178 holds whether or not
confinement is on, and `RESTACT_PARENT_DUMPABLE=1` still opts out of it. The two layers overlap on purpose: with confinement
`off` or on a non-Linux host non-dumpability is what stands between a worker and the parent's `environ`. Landlock's ptrace rule
refuses a confined worker the `/proc` entries of every process outside its domain, siblings included (measured for `environ`),
which also closes the start-up window ADR-0178 D2 leaves open.

**D11. No discovery token, no new variable.** Confinement is a host build setting. Anything further goes back to the maintainers.

## Alternatives considered

- **A separate worker uid.** It needs root or `CAP_SETUID`, which the nonroot image and Kubernetes restricted pods forbid, and a
  compromised server with `CAP_SETUID` could become root. It would also need group modes on the data directory and a redesign of
  the owner checks in the store and the cache. It adds only kernels without Landlock and macOS over this decision. Not planned.
- **seccomp alone.** A syscall denylist cuts the kernel surface but cannot say which files or ports a worker may use, and it does
  not stop the `/proc` routes. It is the socket filter here, beside Landlock, which also refuses exec, new processes and ptrace now that workers spawn no
  compile child. A wider denylist (the mount family) is not part of this decision.
- **Only the non-dumpable parent (ADR-0178).** It breaks operator tooling and covers about two of the routes above. It stays as the
  second layer.
- **A default of `best-effort`.** An operator who set isolation for its boundary would run unconfined on a kernel without
  Landlock and see only a warning. `required` fails closed and the boot line names the opt-out.
- **A store broker**, a worker with no store and no credentials that asks the parent for every object operation, is the only route
  to a tenant boundary that holds against an escaped worker. It is a direction after the first release and is not costed.

## Consequences

- An escaped worker cannot read the parent's or a sibling's environment, the secrets files, `identity.key`, an ssh key or other
  files of the server's user, cannot reach a unix socket outside its grants (below the ABI limits in the residuals), signal the
  parent, or open a socket other than the ones its store needs.
- A host on macOS, or on a kernel or container without Landlock, refuses to start under `RESTACT_ISOLATION=process` until the
  operator sets `best-effort` or `off`. Docker's default seccomp profile and containerd's `RuntimeDefault` admit the Landlock
  syscalls; gVisor does not.
- A new path or socket a worker must use is added to the plan in `confine.rs`, with a test; a new environment variable a worker
  reads is classified in `process_exec.rs`.
- A cache entry cannot be published across directories on Landlock ABI 1 (no `REFER`), which ends as a cache miss and not a failed
  request.
- The suites and the release smoke run on Linux with the default and set `off` on macOS; `make check-confinement-default` fails a script that boots under process isolation without that rule.

## Channel reach

Host-side and neutral to every channel. Verbs reach no file or socket in either mode, so nothing in the HTTP API, the `restact`
client, the `restact mcp` bridge, the SDK or the plugins changes behaviour. The operator-facing pieces are the new variable
(`docs/configuration.md`, the host-config cheat-sheet, `docs/operate/docker.md`) and the boot lines. The conformance suite runs on
both executors with the default confinement and is unchanged. In-process hosts change only through the compile child's domain.

## Residual risk

- **Descriptors the server inherited.** Landlock does not revoke an open descriptor, so a descriptor the server's launcher left
  open (one passed by systemd, a supervisor's lock file) would reach every child. Startup closes that gap: it marks every
  descriptor from 3 up close-on-exec before anything else runs (ADR-0119 D7, amended 2026-11-18), so a worker, the compile
  child and the boot probe child hold only descriptors 0 to 2. The server refuses to start if it cannot do so. An embedder
  that calls `run` has any descriptor it deliberately left inheritable re-marked.
- **A PostgreSQL URL that names no user or host.** The worker inherits `PGUSER`, `PGHOST` and the other libpq variables when the
  parent has them; where neither the URL nor those variables name a user or host, it falls back to the passwd user name and the
  default socket directories, which a confined worker may not reach. Name the host and the user in the URL or in `PGUSER` and `PGHOST`.
- **The store and the database credentials.** A worker still opens the store, as ADR-0161 conceded; only a store broker closes it.
  A planted blob's size is bounded on every read (restactd#1690): a read allocates at most the ceiling of its kind, the largest value a write could have stored, and refuses a larger file as damaged without reading it. Its content stays the store-rewrite residual: a planted blob within its ceiling whose hash matches is still served.
- **Other processes' `/proc`.** `cmdline`, `status` and `/proc/net` stay readable under the `/proc` grant, so a secret on another
  process's command line is visible. Their `environ`, `maps`, `mem` and `fd` are refused.
  *Amended by [ADR-0180](0180-workers-hold-no-compile-cache-key.md):* the grant is `/proc/self`, so another process's `cmdline` and `status` are refused; `/proc/self/net` stays readable.
- **A PostgreSQL worker's network:** UDP to any address, the database port on any address, and all TCP below ABI 4 (Linux 6.7), where
  the kernel cannot restrict it.
- **Kernel ABI gaps:** pathname unix sockets below ABI 9 (7.1) stay open to a PostgreSQL worker (a filesystem worker can create no socket);
  signals and abstract unix sockets below ABI 6 (6.12) are unscoped.
- **The server's own compile child** has Landlock but no seccomp filter, since the filter is the worker's, so MPTCP, UDP and SCTP stay
  open in it.
- **Kernel bugs, and a process that outlives its request.** The syscall surface is not otherwise reduced.
- **Non-Linux.** `required` refuses to start; with `off` nothing is confined and a worker does not die with the server.
- **Stderr.** A worker writes to the parent's stderr, so it can forge a log line. Framing worker output is a separate issue.
- **Workers and the compile-cache key.** [ADR-0180](0180-workers-hold-no-compile-cache-key.md) removes the key from workers. Under `RESTACT_WORKER_CONFINEMENT=off`, or `best-effort` on a kernel without Landlock, a worker can still read `<root>/key` and plant entries.

## References

- restactd#1512 (this decision), #1517 (the non-dumpable parent, ADR-0178), #1511 (workers hold the compile key).
- ADR-0019 (process isolation), ADR-0100 D9 (the OTEL variables a worker never reads), ADR-0119 (the compile cache and the worker
  threat bound), ADR-0125 D1 (the data-directory lock and the worker's death with the server), ADR-0161 (the store residual),
  ADR-0164 (the compile child), ADR-0173 (the identity key), ADR-0178 (non-dumpable parent and workers).
- `host/src/confine.rs`, `host/src/confine/socket_filter.rs`, `host/src/worker.rs`, `host/src/compile_child.rs`, `host/src/boot.rs`,
  `host/src/process_exec.rs`.
- Landlock ABI table and `seccompiler` 0.5.0 (2025-03-07, `Apache-2.0 OR BSD-3-Clause`).
