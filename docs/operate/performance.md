# Performance

This page gives measured latency, throughput, cold-start and memory figures for restactd, the command that produced them, and what to size from them. The numbers describe one machine on one day. Treat them as an order of magnitude and run the benchmark on your own hardware before you plan capacity.

## What was measured

- **Hardware:** AMD Ryzen 7 5800X (8 cores, 16 threads), 31 GB RAM, NVMe SSD, Linux 7.2.
- **Build:** `restactd` release build, no optional features, Rust 1.99.1. Filesystem store. The data directory and the compile cache were on tmpfs (RAM), under `/tmp`, so disk speed is not part of these figures.
- **Load generator:** `oha` 1.16 on the same machine, so the figures include loopback HTTP and exclude any network.
- **The verb:** every tier runs the same small job, counting the words of a 43-byte body. It is deployed as an action and called with `POST`, so no response is served from a cache. The compiled verb is the Rust SDK `word-count-sdk` example; the JavaScript and Python verbs are one-line `invoke` functions.
- **Shape of a run:** 20,000 requests at concurrency 8 after a 500-request warm-up. Each figure is the median of 3 runs.

Other sessions were using the machine while these runs went on. The one-minute load average, sampled with every measurement, ranged over these bands: 7.6 to 8.5 for the in-process latency runs, 13.3 to 23.4 for the process-isolation latency runs, 4.6 to 8.4 for the cold-start runs (repeated on a quieter machine than the other sections), and 9.6 to 34.2 in process and 20.8 to 44.5 under process isolation for the memory runs. A quiet machine should do better, and the process-isolation rows and the memory peaks are the most affected.

## Results

### Per-call latency and throughput

Concurrency 8, one verb at a time. Latency is measured by the client, from request sent to response read.

| Tier | Execution | p50 | p99 | Requests per second |
|---|---|---|---|---|
| Compiled (Rust) | in process | 0.20 ms | 0.28 ms | 39,500 |
| JavaScript | in process | 0.90 ms | 1.4 ms | 9,000 |
| Python | in process | 0.45 ms | 0.72 ms | 17,300 |
| Compiled (Rust) | `RESTACT_ISOLATION=process` | 16 ms | 28 ms | 490 |
| JavaScript | `RESTACT_ISOLATION=process` | 26 ms | 58 ms | 310 |
| Python | `RESTACT_ISOLATION=process` | 92 ms | 184 ms | 82 |

In process, a call costs well under a millisecond for every tier. The JavaScript verb is slower than the Python one in this test; both run inside a shared runner component, and the measurement does not say why. A verb that does real work, calls objects or composes other verbs costs more than this trivial one.

Process isolation starts a worker process for every request, and the worker loads its components before it runs. That start-up dominates the figures above. Python is likely the slowest because its runner component is the largest, 5.9 MB against 1 MB for JavaScript. This is the price of the isolation boundary; see [Storage and scaling](storage.md) for when to pay it.

### Cold start

A fresh upload is a new content hash, so the host has not seen it before. The compile cache is the on-disk cache described under `RESTACT_COMPILE_CACHE_DIR` in the [configuration reference](../configuration.md).

| Measure | Compile cache on | Compile cache off |
|---|---|---|
| Upload of a new Rust component (`POST /v1/modules`) | 23 ms | 22 ms |
| Upload of new JavaScript or Python source | 6 ms | 6 ms |
| First call after upload, in process (Rust / JavaScript / Python) | 0.6 / 1.0 / 0.7 ms | 0.7 / 1.1 / 0.7 ms |
| First call after upload, process isolation (Rust / JavaScript / Python) | 21 / 26 / 56 ms | 31–92 / 188–374 / 720–1,572 ms |
| Host start to `/healthz` answering, in process | 56 ms | 880 ms |
| Host start to `/healthz` answering, process isolation | 55 ms | 1.0–2.2 s |
| First call of a stored verb after a restart, in process (Rust / JavaScript / Python) | 1.7 / 1.3 / 1.6 ms | 16 / 1.3 / 1.4 ms |
| First call of a stored verb after a restart, process isolation (Rust / JavaScript / Python) | 21 / 26 / 56 ms | 36–89 / 203–464 / 732–1,796 ms |

In process, the first call after an upload is within 0.3 ms of the second. The cache matters in two places. It cuts host start-up in process from about 0.9 s to about 0.06 s, and under process isolation it saves the host from compiling the runner for each worker: with the cache off, a JavaScript call took 190 to 370 ms and a Python call 0.7 to 1.6 s in our runs, on every request. With process isolation, leave the cache on.

### Memory

Resident memory of the host process, in process, with a fresh host for every sample. Peak is the highest value seen sampling every 20 ms while the load generator held the stated number of connections open for 6 seconds.

| Tier | Idle | Peak at 1 connection | Peak at 8 | Peak at 64 | Added per extra concurrent call, at 64 |
|---|---|---|---|---|---|
| Bare host, nothing deployed | 38 MB | | | | |
| Compiled (Rust) | 40 MB | 42 MB | 59 MB | 67 MB | 0.4 MB |
| JavaScript | 41 MB | 42 MB | 54 MB | 78 MB | 0.6 MB |
| Python | 39 MB | 40 MB | 49 MB | 93 MB | 0.8 MB |

The last column is the peak at 64 minus the peak at 1, divided by 63. Memory does not grow evenly: a few concurrent calls cost more each than many, because the first calls set up buffers the later ones reuse. These verbs allocate almost nothing of their own. A verb that holds a large input, builds a large result or raises its `mem_mb` costs that much more.

## Reproduce

Install `oha`, build the JavaScript and Python runners if you want those tiers, then run the benchmark from a checkout:

```sh
cargo install oha --locked
./scripts/build-js-runner.sh
./scripts/build-py-runner.sh
RESTACT_TEST_PORT=9420 BENCH_OUT=bench.tsv ./scripts/bench-invoke.sh 20000 8 3
```

The arguments are the request count, the concurrency and the number of runs. The script builds the release host and the Rust verb, starts its own host on `RESTACT_TEST_PORT`, runs the three sections (latency, cold start, memory) in process and under process isolation, writes every sample with the one-minute load average to `BENCH_OUT`, and prints the medians. A tier whose runner component is missing is skipped. Run it on an idle machine; the load column in the raw file tells you when it was not.

### Isolation start-up against deployment and object counts

`./scripts/bench-isolation.sh RESULTS_DIR` (or `make bench-isolation`) measures an isolating host as the number of deployed routes, distinct component digests and stored objects grows, on the filesystem store and, with a PostgreSQL-enabled build, on PostgreSQL. Each point reports boot time, isolated p50 and p99 latency, throughput at a fixed concurrency, the parent's RSS, the peak RSS of a worker and the p50 and p99 of every phase of a worker's start (`RESTACT_WORKER_PHASE_TIMING`). The script header lists its knobs; its results are one JSON line per point plus a summary table. The table adds a `startup` column, the time from the parent's `spawn` returning to the worker's first stamp (loader, `main`, telemetry set-up), derived from the two sides' lines, and a `lines_dropped` count of phase lines that reached the log damaged. Every point runs warm, because seeding leaves the store in the page cache, so the filesystem figures are not a cold start after a reboot. It reads `/proc` and `/sys`, so it is Linux only. Run it on an idle machine and from a release build.

## Sizing

- **Memory, in process.** Start from the idle host, about 40 MB. The measured peaks at 8 concurrent calls were 59 MB (Rust), 54 MB (JavaScript) and 49 MB (Python), which is 10 to 17 MB above idle, or about 1.2 to 2 MB a call. At 64 calls the peaks were 67, 78 and 93 MB, about 0.4 to 0.8 MB for each call beyond the first. Per tier, a rule that covers the 8-call peaks is 40 MB plus 2 MB for each call you expect to run at once for compiled verbs (59 MB at 8), and 1.5 MB for JavaScript (54 MB) and Python (49 MB); add whatever your own verbs allocate. The per-verb `mem_mb` limit is a ceiling for a single call, not a reservation: `RESTACT_MAX_VERB_MEMORY_MB` sizes address space, not resident memory. Set a container memory limit well above the figure you compute, since the peaks are sampled and short-lived.
- **Memory, process isolation.** Every concurrent call is a worker process of its own, on top of the host. A Python worker was seen at up to about 50 MB while it ran. That is an upper bound, because the pages a worker shares with the host are counted twice. Multiply by your concurrency and add the host before you set a memory limit; this page has no clean measurement of it.
- **Loaded components.** The host keeps compiled components loaded in memory, up to `RESTACT_LOADED_COMPONENTS_MAX_BYTES` (default 512 MiB) in each process. A component is charged twice its compiled image, plus tens of bytes to a few kilobytes for each function, export, type and instantiation it contains (a type about 1 KiB, a module 16 KiB), rounded up to 64 KiB, so a verb of a few hundred kilobytes is charged about as many again and 512 MiB holds a few hundred of them, or four of the largest accepted (128 MiB each). The charge is an upper estimate of the memory, not a measurement of it. The JavaScript and Python runners are pinned and not counted: they were charged about 8.7 MB and 35.3 MB in the build measured, and every process that runs a script verb holds its runner, so in process isolation each worker adds that on top of the bound. A process's loaded-component memory is therefore the bound, plus the pinned runners, plus any component an in-flight call still holds after it was dropped for space. When the bound is full the least recently used components are dropped, a caller that holds more than its share loses them first, and a dropped component is loaded again from the compile cache at its next call: milliseconds with the disk cache on, a compile with it off. In process isolation a worker takes the compiled entry from the host, which reads it from the cache or compiles it, so a worker never touches the cache itself. Size the bound at least to the verbs you call in rotation.
- **Concurrency.** `RESTACT_MAX_INFLIGHT` (default 256) caps requests in flight across the host. Raise it only after you have confirmed that memory and the request timeout hold at the new value. Under authentication, unauthenticated requests may hold only `RESTACT_MAX_INFLIGHT_ANONYMOUS` of them (half by default), so that a flood of them leaves the other half to signed-in callers.
- **Request bodies.** `RESTACT_MAX_INFLIGHT_BODY_BYTES` (default 256 MiB) caps the bytes of request bodies buffered at once on a node, and it is the largest single term in worst-case memory: a host with a smaller memory limit should set it lower, but not below 12582912. Ordinary JSON traffic stays far under it; 21 concurrent uploads of the largest body (12 MiB) fill it, and the next gets a `503` to retry. Under authentication, unauthenticated requests may hold only `RESTACT_MAX_INFLIGHT_BODY_BYTES_ANONYMOUS` of it (half by default), so 10 concurrent 12 MiB anonymous uploads fill their share and the next gets a `429`.
- **Response bodies.** `RESTACT_MAX_INFLIGHT_RESPONSE_BYTES` (default 256 MiB) caps the bytes of responses over 64 KiB that the node holds for clients that have not read them yet, whatever their read rate. A `GET` that does not fit gets a `503` to retry; a write waits for room within the request deadline. Responses of 64 KiB or less are never charged, so health checks and error documents keep flowing at a full budget. The node's total for held bytes is this value plus `RESTACT_MAX_INFLIGHT_BODY_BYTES`, so size both against the memory limit.
- **Blocking reads.** `RESTACT_MAX_BLOCKING_READS` (default 64) caps the store reads that listings, `?meta`, `:verb` property reads, discovery, `/openapi.json`, event-subscribe gates (object and host topics, and each event of an open stream, which waits for its permit instead of being refused), a webhook delivery's reads before its signature check, the schedule and subscription list and item reads, a schedule or subscription create's reads, a subscription delivery's gate (which waits instead of being refused) and the `/mcp` list tools may run at once on a node, so a flood of them cannot fill the blocking thread pool that verbs and the store share. A read waits up to 1 s for a permit, then gets a `503` to retry; under authentication anonymous callers (a webhook sender included) hold at most half (`RESTACT_MAX_BLOCKING_READS_ANONYMOUS`) and get a `429` past it. It holds no body bytes, so it adds nothing to the memory total.
- **Connections.** `RESTACT_MAX_CONNECTIONS` (default 1024) bounds open connections, so it also bounds the memory held by connections that do nothing. Measured against a local host in its own cgroup, with the cap's worth of 1000 connections: idle connections added 13 MiB to `memory.current`; connections each holding a 127 KiB unfinished request head added 134 MiB; and 300 connections whose heads were complete and waiting on the in-flight queue added 72 MiB. Budget about 135 MiB for a full cap of slow heads, on top of the figures above, or lower the cap. These are one-time numbers from a loopback test, so the socket buffers the kernel charges to a remote peer's cgroup are not in them.
- **Memory total.** A node's worst case is the in-process figures above, plus up to 256 MiB of buffered request bodies, plus about 135 MiB for a full connection cap of slow heads, plus what a node holds for clients that read slowly, about 687 MiB at the defaults: 256 MiB of response bodies, about 72 MiB of small responses and heads, about 144 MiB of live event frames, about 65 MiB of live events not yet read, about 21 MiB of event channel slots, and about 129 MiB of kernel send queue (`RESTACT_SEND_BUFFER_BYTES` doubled, per connection). A response larger than the response budget runs alone, so a verb allowed 512 MiB of memory adds up to that much more. A container's memory limit also counts the kernel's send queues and unread request bytes. The connection figures above come from a loopback test, and a real network can queue more bytes. Lower `RESTACT_MAX_CONNECTIONS` or `RESTACT_MAX_INFLIGHT_BODY_BYTES` if the sum does not fit your limit.
- **Process isolation, throughput.** In this test a call cost 16 ms (Rust), 26 ms (JavaScript) or 92 ms (Python) at the median, and the host served 490, 310 and 82 calls a second at concurrency 8. Size for the tier you use, not for a single figure. If you need more, run more hosts against a shared database rather than raising the in-flight cap; see [Storage and scaling](storage.md). `RESTACT_WORKER_TIMEOUT_MS` should stay well above the cold figures in the cold-start table.
- **Disk.** The compile cache is bounded by `RESTACT_COMPILE_CACHE_MAX_BYTES` (2 GiB by default), and the host deletes the least recently used entries to stay under it. A cap below the set of verbs in use means recompiles: set it to at least 4/3 of those verbs' entries plus the runners (about 20 MB for the two current runners; the boot line gives the exact figure). Every entry counts at least 1/16,384 of the cap and a pass leaves three quarters, so past about 12,000 distinct compiled components on one host no cap keeps them all. Put the directory on a persistent volume (these runs used tmpfs) so a restart does not recompile the runners.
- **Fuel and wall time.** Per-verb `fuel` and `wall_ms` limits bound the work a single call may do. The figures above are for calls that finish in microseconds, so they say nothing about where those limits should sit for your verbs.

## Caveats

- One machine, one workload, one small body. Verbs that read or write objects, compose other verbs, call out over the network or return large bodies behave differently, and the store matters: these runs used the filesystem store and no authentication.
- The load generator shared the machine with the host. Latency under a separate client and a real network will be higher.
- Host start-up is timed from just before the process is launched to the first healthy answer to a `curl` poll every 10 ms, so it includes up to one poll. The cache-on figures held within about 25% across three repeats of the cold-start set. The cache-off figures under process isolation varied two to three times with machine load, so they are given as the range of the three repeat medians. The advice does not change: keep the compile cache on.
- Other work was running on the machine, as stated above. The process-isolation latency rows were taken at a load average of 13 to 23.
- Memory under process isolation is not tabulated. Workers live for a single request, and the 20 ms sampling misses most of them, so the peaks it produced were not stable enough to publish. Measure it on your own deployment with your own verbs.
- The PostgreSQL store, OpenTelemetry and authentication add cost that this page does not measure.
