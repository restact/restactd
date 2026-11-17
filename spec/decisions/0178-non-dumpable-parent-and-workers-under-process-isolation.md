---
status: accepted
summary: >-
  Under RESTACT_ISOLATION=process on Linux the parent and every worker mark themselves non-dumpable, so an escaped
  same-user worker reads neither the parent's environment and memory nor a sibling's request and reply.
  RESTACT_PARENT_DUMPABLE=1 opts out for debugging. A failed prctl or a junk value refuses to start. Suites find
  a hidden host by a registered pid, a verified lock pid or a process group.
---
# ADR-0178 — A non-dumpable parent and workers under process isolation

**Status.** Accepted 2026-11-17 by Christopher Byrd. **Relates to:** ADR-0019 (process isolation), ADR-0119 (the
worker threat bound), ADR-0161 (its isolation residual), ADR-0125 D1 (the data-directory lock), ADR-0164 (the compile child, which is already
non-dumpable). **Feature token:** none; a host build setting with no discovery change.

**No draft, `wit/`, x-restact schema or registry change.** No request or response changes shape or status.

## Context

A worker runs as the server's user (ADR-0119). On Linux, a same-user process may read `/proc/<pid>/environ` and
`/proc/<pid>/mem` of any dumpable process, and may open `/proc/<pid>/fd/N` of one. Yama's `ptrace_scope` restricts only
attaching, not these reads. So a worker that escapes its sandbox could read the parent's environment (the HS256 key,
the database URL), and could open a sibling worker's descriptors 0 and 1 to read another caller's request or forge its
reply. `PR_SET_DUMPABLE` 0 makes the kernel refuse all of these to a same-user process: `environ`, `mem` and the
`fd` directory become root's.

The flag does not close everything. A worker still reads every file the server's user can read, and on PostgreSQL it
inherits the database URL; only a separate uid or a filesystem and syscall filter closes those.

## Decisions

**D1. The parent is non-dumpable under process isolation.** With `RESTACT_ISOLATION=process` on Linux, `serve()` sets
`PR_SET_DUMPABLE` 0 as its first act, before any worker or compile child exists. The in-process executor has no
outside worker and is unchanged. Other platforms ignore it.

**D2. Every worker is non-dumpable.** `exec` resets the flag to 1, so the parent's setting does not carry. A worker
sets it again as the first thing it does, before it reads stdin or starts telemetry. A worker that cannot exits
non-zero with one line on stderr; stdout carries only the response. A short window remains between `exec` and that
call in which a sibling could open the new worker's descriptors before it has read its request. A filesystem
confinement of workers that denies other processes' `/proc` would close it.

**D3. The opt-out is `RESTACT_PARENT_DUMPABLE=1`.** It keeps the parent and its workers dumpable, so gdb, perf and
core dumps work, and the boot log carries a warning naming the variable. The parent hands it to each worker as
`RESTACT_WORKER_DUMPABLE=1`, set explicitly on the worker and removed from anything inherited, so a worker's own
environment never decides it. The name says "parent" and it covers the tree: a debugger needs the same switch for a worker, and one switch
keeps the posture single. Leave it off in production.

**D4. Fail closed.** A failed `prctl` in the parent refuses to start (exit 1, naming the variable that opts out), and a
failed `prctl` in a worker ends that worker without a response. A value that is not a boolean refuses boot in both
executors, naming the variable; a worker that meets one (the parent would have refused it) stays non-dumpable.

**D5. Finding a hidden host.** A non-dumpable process's `/proc/<pid>/fd` is root's, so `lsof`, `ss -p` and `fuser`
cannot map its port to a pid. The suites, `make kill` and the local-host helper stop one only by a pid tied to its port:

- the pid the starting script recorded (`HOST=$!`, or `test_host_adopt PID PORT`);
- the pid in `<data-dir>/locks/data-dir.lock`, accepted only when `/proc/locks` shows that pid holding a write flock on
  that file's inode, so a stale file never names a stranger (a PostgreSQL host has no such file, so only the first
  applies);
- for a suite run by `scripts/ci/lanes.sh`, any `restactd` in the suite's own process group after the suite ends,
  matched by process group and command name, both readable for a non-dumpable process.

A port holder that none of these names is reported and left alone. Nothing infers which process holds a port from a
process's parentage or name.

## Consequences

- An escaped worker cannot read the parent's environment or memory, and cannot read or write a sibling's request and
  reply, apart from the D2 window.
- It still reads the server user's 0600 files and, on PostgreSQL, the database URL.
- An isolating host cannot be core-dumped or attached by a same-user debugger without the opt-out.
- Operators stop an isolating host by the pid their supervisor recorded.
