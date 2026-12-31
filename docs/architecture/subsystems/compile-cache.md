---
slug: compile-cache
name: 'Compile cache and the compile child'
sources:
  - path: host/src/compile_cache.rs
  - path: host/src/compile_child.rs
  - path: host/src/compile_cache/sched.rs
  - path: host/src/compile_cache/lazy.rs
  - path: host/src/compile_cache/charge.rs
  - path: host/src/compile_cache/bound.rs
  - path: host/src/compile_cache/slots.rs
  - path: host/src/compile_cache/instance.rs
  - path: host/src/compile_cache/artifact.rs
  - path: host/src/frames.rs
  - path: host/src/worker.rs
  - path: host/src/process_exec.rs
  - path: host/cwasm/src/lib.rs
  - path: host/cwasm/src/inherited_fds.rs
  - path: host/src/wasm_exec/lifecycle.rs
  - path: host/src/wasm_exec/component_count.rs
  - path: host/src/boot.rs
  - path: spec/decisions/0119-verified-compile-cache.md
  - path: spec/decisions/0177-worker-confinement-under-process-isolation.md
  - path: spec/decisions/0172-runtime-bound-on-the-disk-compile-cache.md
  - path: spec/decisions/0180-workers-hold-no-compile-cache-key.md
---

# Compile cache and the compile child

`compile_cache::compile` is the only place the host turns component bytes into a `Component`
(`Component::from_binary`, ADR-0119). The sealed cache protects compiled artifacts. The compile
child limits the resources a compilation can consume.

**The sealed cache.** `restact-cwasm` (`host/cwasm`) seals a serialized artifact under an HMAC key and opens it
only after the tag verifies; it holds the workspace's two reviewed `unsafe` sites: that open, and the startup step that marks inherited descriptors close-on-exec (`inherited_fds.rs`). An entry is `RACWCC2\n`, the tag, a
two-byte census length, the census (at most 1,024 bytes) and the artifact. The tag covers the header, a versioned label, an engine
fingerprint, the SHA-256 of the component bytes, the length, the census and the artifact. `seal` hands its own
serialization to a census closure and refuses the entry when the closure refuses; `open` runs an admit closure on the
verified census before it deserializes anything. An entry in the old format has another header and is rejected, so it
recompiles. The fingerprint is Wasmtime's compatibility
hash plus the dense-image guarantee, which changes the artifact but sits outside that hash. `reseal` re-tags an
entry under a second key in place, and only after the first tag verified.

**The compile child.** A compile in a serving host runs in a re-executed copy of the binary (the running binary, or the one an embedder
names with `HostBuilder::compile_child_exe`; `compile_child.rs`, entered first in `run()` when `RESTACT_COMPILE_CHILD` is set). The child sets its own limits
before it reads the module: parent-death signal, first place for the OOM killer, `RLIMIT_DATA` as the memory
ceiling, `RLIMIT_CPU`, no core dump, not dumpable. Once it has read the request header and opened its own memory map, and before it reads the module, it
applies a Landlock domain that grants no path: it can open nothing further, takes no TCP at ABI 4 and newer and gets the
signal and abstract-socket scopes at ABI 6 and newer (`ChildDomain` in the request header, `restrict_to_open_files`).
The domain mode is `required` under process isolation unless the operator sets `RESTACT_WORKER_CONFINEMENT` otherwise;
in-process it is best-effort, and only an explicit `off` removes it. A failed `required` apply exits the child with 8,
and a memory map that cannot be read exits it with 9. Not covered: MPTCP, UDP and SCTP, since the seccomp filter is the
worker's and the server's own compile child has none. Only the server spawns the child; a worker has none. It runs the function count, compiles, refuses an artifact over
the 64 MiB artifact cap, takes the census of its artifact and refuses a component charged above the ceiling (reason
byte 6, `charge`; ADR-0168), seals under a key made for that one compile and writes one frame. A sealed entry may be
1,066 bytes longer than the artifact cap, and every length check of one adds that. The parent reads the
frame length-first, reseals it under the cache key, opens it and writes the entry only if it opens, so the parent parses none of
the upload. The driver holds the child in a guard that kills and reaps it on any unwind, before the slot lease
is released. A breach ends the child and the deploy answers `400 invalid-component` naming the limit.

An executor built directly compiles in process. The server selects `CompileMode::Child`.
At startup the parent probes the child twice (`boot::decide_compile_probe`). The loose probe
must be able to commit memory, the tight probe must fail to commit it, and the fingerprints
must match. A probe is broken if it reports success without proving the child's `VmData` grew,
its second thread never starts or it cannot read `VmData`. The override never bypasses a
broken probe.

**A stored component's first use.** After a restart a stored component compiles on its first call, in the same child, serially and with no function count (`compile_cache/lazy.rs`). The caller holds no cache lock: `Flights` elects one leader per sha. While the leader is queued for a slot, each other caller waits up to its own limit under the wait rule below, fixed when it arrived, and then answers busy; once the leader compiles, it waits up to its own deadline. Only a built, refused, memory or cpu outcome is passed on; a leader that ended busy, on its deadline or in a crash hands over nothing and one follower takes the lead. The leader takes a slot in the scheduler's priority class, ahead of queued deploys, and the request's deadline (the root's for a composed call) bounds both the wait and the child. The wait is the longer of the time left less the CPU limit and half of the time left, at most one wall backstop, and the CPU limit with no deadline (ADR-0164 D4). At most 64 first uses wait; the next is busy at once. A leader that has to wait drops the component's bytes, reads them again after the grant and checks them against the digest it probed. A refusal is remembered in a lazy negative cache apart from the deploy one (`lazy::Negative`, in memory only): refused and memory for ten minutes, cpu for a minute after two in a row, and a cpu refusal never replaces a live refused or memory one. The entry is written after the executor's cache is updated, before the leader's slot frees and before the followers are released, so a follower, or a worker's artifact ask served by the parent, whose lookup misses finds it. A compile that waited for a slot looks at the disk entry again before it compiles.

**A reload.** A component the loaded-component cache once held and let go is a reload, not a first use. One that must compile takes no priority: it is one shared item in the scheduler, queued in the FIFO of every key waiting on that sha and exempt from the queue bounds. In the first of those keys' turns, that key's waiter with the most time left runs the compile and the entry is charged to the key. Pick, leave and removal are one critical section, so a picked waiter runs to its end. A built, refused, memory or cpu outcome goes to every waiter. A crash or a deadline end shares nothing: the item goes to the back of the failing key's FIFO only and keeps its place in the others. A waiter gives up by the same wait rule as a first use, except that one waiting on a compile already running waits up to its deadline. The disk open that precedes a compile is single-flighted too and needs only the digest, so a verified entry answers without a read of the stored component. The waiters hold no bytes: the one picked to run reads the component once it has the slot, and checks it against the digest. A read that fails goes to every waiter on that run and is then forgotten, so the next call reads again. A reload's run holds its slot until its entry is stored. A waiter past its wait rule is never picked to run the item, so when a run fails unshared and nobody left can run it, the item leaves the queues and those waiters answer busy at once.

**Isolation workers.** Under `RESTACT_ISOLATION=process` a worker holds no compile-cache key, never touches the cache directory and never compiles: it asks the parent for each component over the framed channel (`frames.rs`) and the parent answers from `compile_cache/artifact.rs`. The question carries the time the worker's call tree has left, and the parent takes the earlier of that and its own deadline. On a disk hit the parent `reseal`s a copy from the cache key to a per-boot key K_b, which verifies the tag first and deserializes nothing. Before the first such copy of a component after a start, it opens the entry on its own engine (`ArtifactServer::vet`), and an entry the engine refuses is no hit; later hits are not opened again. On a miss it compiles in its own compile child, stores under the cache key and sends a K_b copy. The worker opens the answer under K_b with the same `open` and census admit as any entry, so the one `unsafe` deserialize is unchanged, and an entry forged under K_b feeds only the worker that forged it. Concurrent workers asking for one sha share one flight, and the parent derives a repeat ask's reload class itself. The parent keeps the K_b bytes of the two pinned script runners in memory so the server does no per-request hashing or reading of a runner entry (the worker's `open` still checks the tag under K_b). It also keeps the K_b bytes of other components it read from the cache, at most 64 MiB in total and 32 MiB for one, the least recently used let go first. Such an entry is kept only after its file verified under the cache key and the parent's own engine opened it, and each later ask opens the file and compares its identity, length and times with those taken before that read. A file that is gone, replaced or changed takes the ordinary disk path, so an evicted entry is compiled again and a damaged one is recompiled and overwritten. A use recorded in the file's time (at most every 10 seconds) changes those times too, so an entry in steady use is read and verified again about that often; a read-only cache records no use, so there an entry stays until its file changes or it is let go for space. The per-request exchange and the worker's confinement are in [executor-backends](executor-backends.md).

The isolation parent keeps its own instance (`compile_cache/instance.rs`): a `slots/<id>/` directory under the cache root, kept alive by an exclusive `flock` on `slots/<id>/alive` and swept at the next boot once the owner has exited (an `alive` file that cannot be opened is skipped, never swept). An unusable root refuses boot (ADR-0164). `Scheduler::with_slot_files` gives each `Lease` a lock on one of `slots/<id>/compile-<i>.lock` (`compile_cache/slots.rs`), so hosts that share a root never share a pool. A cache root that overlaps a path a worker may read (one lies beneath the other) refuses boot unless `RESTACT_WORKER_CONFINEMENT=off`, and the cache cannot be off under process isolation.

**Admission and charge.** A component upload resolves in `DeployCompiler::resolve` before it takes a wasm permit:
free refusals first, then the cache hit, the negative cache and a slot from the scheduler. A slot is a lease
the compile's blocking thread holds until the child is reaped and the hand-off done, so an abandoned request
frees it only when nothing of its compile is left. Waiting is bounded by the request deadline minus the CPU
limit. One holder-counted charge per deploy arms when work starts and debits once, on a blocking thread, when
its last holder lets go. A component refused for its charge logs one `compile refused: class=refused reason=charge origin=<deploy|load> sha256=<12 hex> charge=<bytes> ceiling=<bytes>` line: `origin=deploy` from an upload, from the in-process compile and the child path alike, and `origin=load` from the first-use load of a stored component, whether it compiles in process or in a child. In process the charge is the host's measurement; on the child path it is the child's report, since the parent never holds the artifact it refused (`charge=unmeasured` when none could be read). A repeat upload of the same bytes, or a repeat call of the same stored component, is answered from the negative cache and logs nothing. The boot also refuses `RESTACT_ISOLATION=process` with the cache off.

**The bound.** Every writer, whether the server or another host on the root (an isolation worker never writes), keeps the
fingerprint directory under `RESTACT_COMPILE_CACHE_MAX_BYTES` through `compile_cache/bound.rs` (ADR-0172). The directory
holds a `bound` file, which is the lock and a 16-byte running total, and an `inflight/` directory for files being
written. A write reserves its length under the lock, writes the bytes with no lock held and settles under the lock
again; `CompileCache::store` is the only path to it. A file counts at its length rounded up to 4 KiB and at least
1/16,384 of the cap, so a full directory holds at most 16,384 entries and a pass has a fixed bound. When a reservation
would pass the cap, its writer runs a pass: it rescans, deletes dead in-flight files, and deletes the least recently used
entries (by modification time, refreshed on use) down to three quarters of the cap. The runners, which the executor
pins at registration and for every record that names one, are never deleted. Unpinned writes in flight are held to a
quarter of the cap. The
server takes a hold before the bootstrap so nothing is evicted while the runners register, and the boot pass then
rescans the directory. A write that cannot be made is skipped and the call uses the component it compiled.
