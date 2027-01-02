# Performance

Use these latency, throughput, cold-start and memory measurements to estimate the order of magnitude for your deployment. They describe one machine. Run the benchmark on your own hardware before you plan capacity.

## What was measured

- **Hardware:** AMD Ryzen 7 5800X (8 cores, 16 threads), 32 GB RAM, NVMe SSD, Linux 7.2.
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

Process isolation starts a worker process for every request, and the worker loads its components before it runs. For this one-verb deployment, the start-up and the wait for the worker to exit make up most of the figures above. Python is likely the slowest because its runner component is the largest, 5.9 MB against 1 MB for JavaScript. This is the price of the isolation boundary; see [Storage and scaling](storage.md) for when to pay it. How the cost grows with the deployment is in the [envelope](#process-isolation-envelope) below.

### Process-isolation envelope

The figures above are for one deployed verb and an empty store. An isolated call also does work that grows with what is deployed and stored, so the cost of a call depends on the size of the deployment. These numbers come from `make bench-isolation` (see [Reproduce](#isolation-start-up-against-deployment-and-object-counts)). They are medians of three runs from one machine: a 16-thread desktop with 32 GB of RAM and an NVMe SSD (btrfs), a release build, 4 concurrent clients (the tables above use 8), and 200 requests per point after 8 warm-up requests. The data lived on the SSD, not on tmpfs as above, and the page cache was warm, since seeding leaves the store in it. PostgreSQL ran in a local container. Each point's store was seeded before its window opened. The digests points were seeded again for each run, and the other points were seeded once and measured three times on the same store (`BENCH_STORE`). The one-minute load was under 2 when each window began and rose to between 3.5 and 7 while the benchmark ran, from its own process churn, which is quieter than the load of 13 to 23 behind the process-isolation rows above. Treat these as a guide to how cost grows, not as figures for your hardware.

Every route runs the same small Rust verb (`word-count-sdk`, a component of about 72 KB). "Routes" is the number of deployed verbs, "components" is the number of distinct deployed component digests, and "objects" is the number of stored objects.

#### Filesystem store

| Routes | Components | Objects | p50 | p99 | Calls/s | Parent RSS | Worker peak RSS |
|---|---|---|---|---|---|---|---|
| 1 | 1 | 0 | 12.5 ms | 13.3 ms | 320 | 47 MB | 23 MB |
| 100 | 1 | 0 | 13.5 ms | 14.3 ms | 296 | 48 MB | 23 MB |
| 1,000 | 1 | 0 | 29.6 ms | 32.6 ms | 139 | 57 MB | 31 MB |
| 10,000 | 1 | 0 | 179 ms | 194 ms | 22 | 143 MB | 102 MB |
| 100 | 100 | 0 | 13.5 ms | 14.2 ms | 296 | 49 MB | 22 MB |
| 1,000 | 1,000 | 0 | 30.0 ms | 32.6 ms | 138 | 59 MB | 29 MB |
| 10,000 | 10,000 | 0 | 193 ms | 224 ms | 20.6 | 147 MB | 101 MB |
| 1 | 1 | 10,000 | 15.1 ms | 16.4 ms | 264 | 49 MB | 23 MB |
| 1 | 1 | 100,000 | 40.9 ms | 42.7 ms | 98 | 66 MB | 31 MB |
| 1 | 1 | 1,000,000 | 299 ms | 310 ms | 13.3 | 242 MB | 106 MB |
| 10,000 | 10,000 | 1,000,000 | 475 ms | 514 ms | 8.4 | 319 MB | 181 MB |

#### PostgreSQL

| Routes | Components | Objects | p50 | p99 | Calls/s | Parent RSS | Worker peak RSS |
|---|---|---|---|---|---|---|---|
| 1 | 1 | 0 | 19.2 ms | 20.5 ms | 207 | 72 MB | 27 MB |
| 100 | 1 | 0 | 21.1 ms | 22.2 ms | 189 | 71 MB | 26 MB |
| 1,000 | 1 | 0 | 38.8 ms | 45.9 ms | 101 | 85 MB | 35 MB |
| 10,000 | 1 | 0 | 210 ms | 223 ms | 19 | 230 MB | 110 MB |
| 100 | 100 | 0 | 21.3 ms | 22.8 ms | 187 | 72 MB | 26 MB |
| 1,000 | 1,000 | 0 | 38.9 ms | 46.9 ms | 101 | 81 MB | 33 MB |
| 10,000 | 10,000 | 0 | 219 ms | 234 ms | 18.1 | 273 MB | 111 MB |
| 1 | 1 | 10,000 | 19.4 ms | 21.1 ms | 206 | 71 MB | 26 MB |
| 1 | 1 | 100,000 | 19.4 ms | 20.5 ms | 205 | 71 MB | 25 MB |
| 1 | 1 | 1,000,000 | 19.4 ms | 20.8 ms | 206 | 71 MB | 25 MB |
| 10,000 | 10,000 | 1,000,000 | 237 ms | 262 ms | 16.8 | 226 MB | 111 MB |

#### Where one call spends its time

This is the smallest point on the filesystem store (one route, no objects): 12.5 ms at p50, 320 calls a second. The phases nest, so the rows do not add up to the total. Indented rows sit inside the row above them.

| Phase | p50 | Depends on |
|---|---|---|
| Spawn the worker (parent side) | 0.12 ms | Nothing |
| Worker start-up (loader, `main`), to its first timed step | 1.33 ms | Nothing |
| Read the request | 0.07 ms | The request |
| Confinement | 0.12 ms | Nothing; the plan is fixed for the server's life |
| Build the executor | 3.29 ms | Partly, as below |
| &nbsp;&nbsp;Open the store (deployment manifest, page-token key; measured when it also read an empty object index) | 0.28 ms | The store's contents |
| &nbsp;&nbsp;Wasmtime engine and instance pool set-up (a worker no longer builds a pool, see below), the rest of the executor build | 2.97 ms | Nothing |
| &nbsp;&nbsp;Registry restore (list deployments) | 0.03 ms | The deployment set |
| Invoke | 1.45 ms | The request |
| &nbsp;&nbsp;Check that the verb's stored code is a component (one blob read, kept for the call) | 0.08 ms | The verb called |
| &nbsp;&nbsp;Ask the server for the compiled component | 0.66 ms | The verb called |
| &nbsp;&nbsp;Open it | 0.36 ms | The verb called |
| Worker total, from its first step until it exits, including clean-up after the reply | 6.87 ms | About 1.9 ms falls outside the marked phases, nearly all of it the clean-up after the reply, during the exit wait |
| Parent waits for the worker to exit, after the reply | 5.07 ms | How long the worker takes to exit, which the measured version checked every 5 ms; [shorter now](#the-exit-wait) |

The work that depends on neither the request nor the deployment is spawn, start-up, confinement and the Wasmtime engine and pool set-up: about 4.5 ms, a third of the 12.5 ms call. The store open, the registry restore and the component read depend on what is stored and deployed, and the exit wait is the other large piece at this size.

These figures were measured when a worker still built the server's instance pool. A worker now has none. Measured before and after that change on another, slower machine (Intel i7-6700T, 4 cores, 8 threads, 16 GB RAM, ext4, medians of three alternating runs of each build while another build used about two cores), so compare these figures only with each other:

| | Routes | Before | After |
|---|---|---|---|
| Engine set-up (`worker.engine_init`), p50 | 1 | 6.0 ms | 0.8 ms |
| Worker total, p50 | 1 | 21.3 ms | 13.8 ms |
| Call, p50 | 1 | 28.3 ms | 22.2 ms |
| Call, p50 | 100 | 31.9 ms | 24.6 ms |
| Calls a second | 1 | 140 | 178 |
| Calls a second | 100 | 123 | 161 |

#### What grows with what

##### Deployed routes

The worker reads every deployment record and rebuilds the verb registry on every call, so the cost follows the number of deployed routes even when they share one component. With 10,000 routes a call takes about 180 ms on the filesystem store and about 210 ms on PostgreSQL, against 12.5 and 19 ms with one route.

##### Distinct deployed components

The worker does not read the deployed components when it rebuilds the registry. It reads only the code of the verb it runs, when it runs it, so distinct components cost about what the same number of routes on one component costs. With 10,000 distinct components a call takes about 190 ms on the filesystem store and about 220 ms on PostgreSQL, and with 1,000 about 30 and 39 ms.

##### Stored objects

A create or a delete appends one line to the filesystem store's object index, so that write does not grow with the number of stored objects. After many deletes, or once creates have outgrown the part last rewritten, one request [rewrites the index](storage.md#the-object-index).

On the filesystem store, an isolated call loads that index before the verb starts if the verb might need it, and that load grows with the number of stored objects. A call skips it, and stays flat as objects are added, only when its verb is uploaded and can use neither objects, nor other verbs, nor a model:

- A component skips it if it imports no `object` interface, declares no calls and has no `llm` grant.
- A JavaScript or Python verb is granted `object` unless you deploy it with `object=deny`. It skips the load only with that flag, no declared calls and no `llm` grant.

Every other verb pays for the load, even when a call only reads one object by its path. The load isn't counted toward `wall_ms`, but it does count toward `RESTACT_WORKER_TIMEOUT_MS` and the request's own deadline.

The load was measured on a different, slower machine from the rest of this page (Intel i7-8665U, 4 cores, 8 threads, 23 GiB RAM, btrfs), so compare these figures only with each other. Just before a rewrite that creates alone would trigger, the load took about 31 ms at 100,000 objects and 280 ms at 1,000,000. Just after a rewrite it took about 21 and 222 ms. After many deletes the file can grow larger before a rewrite, which was not measured. The filesystem rows with stored objects in the table above were measured with every call loading the index, in an earlier format, so read them as the cost of a call that needs it.

PostgreSQL loads no index. Its figures stay flat from 0 to 1,000,000 objects, at about 19 ms.

##### The exit wait

After the worker replies, the parent waits for it to exit. The version measured above checked every 5 ms, and its worker freed all of its memory piece by piece before it ended. So a small call usually paid one full interval, about 5 ms, and the points with 10,000 routes or components, or with 1,000,000 objects on the filesystem store and the index loaded, measured between 25 and 81 ms.

The server no longer does either. On Linux the kernel tells the parent when the worker is gone, and the worker leaves most of its memory to the kernel. Measured before and after that change on another, slower machine (Intel i7-6700T, 4 cores, 8 threads, 16 GB of RAM, ext4; 4 clients, 80 requests per point, two runs of each version), the wait went from 5.1 to about 2.1 ms with one route and from about 74 to about 10 ms with 10,000 routes. The whole call went from about 23 to 20 ms and from about 355 to 284 ms. The other tables on this page were not measured again. Where the kernel cannot give that notice (another system, a kernel before 5.3, or a container that refuses `pidfd_open`), the parent checks after 0.1 ms and then at growing intervals up to 5 ms.

Memory grows the same way. At 10,000 routes the parent held 143 MB (filesystem) or 230 MB (PostgreSQL) and a worker peaked near 100 to 110 MB, against about 47 and 72 MB and 23 to 27 MB for one route. Size memory for the concurrency you allow times the worker peak, plus the parent.

#### Sizing with process isolation

- Count the deployed routes. The call cost follows them whether they share one component or each has its own.
- On the filesystem store, a large object count adds to every isolated call whose verb [can need the index](#stored-objects). If you have many such calls and store more than about 100,000 objects, consider PostgreSQL, whose call time did not change with the object count in these runs.
- With 100 routes or 100 components, a call stayed under about 22 ms at p50 (23 ms at p99) on either store. If you plan to deploy thousands of routes or components, benchmark your own verbs first.

### Cold start

A fresh upload is a new content hash, so the host has not seen it before. The compile cache is the on-disk cache described under `RESTACT_COMPILE_CACHE_DIR` in the [configuration reference](../configuration.md).

| Measure | Compile cache on | Compile cache off |
|---|---|---|
| Upload of a new Rust component (`POST /act/modules`) | 23 ms | 22 ms |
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

### Mixed workload with sign-in: results

Four signed-in users, each with 1,000 private objects of about 1 KB, read, replace and list their own objects at the same time over 80 connections, 32 of them writing: 80% `GET`, 15% `PUT` and 5% listings of 50 objects. The [command](#mixed-workload-with-sign-in) sends a fixed total rate for 30 seconds. Each figure is the median of 3 runs, and latency counts from the moment a request was due to be sent.

| Requests per second offered | Read p50 / p99 | Write p50 / p99 | Listing p50 / p99 |
|---|---|---|---|
| 400 | 0.23 / 0.55 ms | 17 / 79 ms | 1.4 / 2.4 ms |
| 1,600 | 0.20 / 0.37 ms | 17 / 240 ms | 1.4 / 2.3 ms |
| 6,400 | 0.20 / 0.59 ms | writes stopped at about 595/s | 1.5 / 2.8 ms |

Every request succeeded at every rate. The write p99 varied between runs: 73 to 99 ms at 400 a second and 155 ms to 1.2 s at 1,600. At 6,400 a second, 960 of them were writes. The host completed about 595 writes a second (509 to 599 across the three runs), and sending them took 48 to 57 seconds instead of 30. Reads and listings kept their rates of 5,120 and 320 a second and finished first, so the mix did not hold to the end of those runs. The write latencies at that rate measure the queue, not a write, so the table leaves them out.

These figures hold under these conditions:

- One host, in process, on the filesystem store, with HS256 tokens. Release build of 0.1.0-rc.2, no optional features, Rust 1.100.1.
- The desktop described under [What was measured](#what-was-measured), on Linux 7.3. The data directory was on its NVMe SSD (btrfs on an encrypted volume), not on tmpfs, so disk speed is part of these figures.
- The load generator ran on the same machine. No build was running when the runs began or ended, and about 17 GB of swap was in use. The one-minute load average was 2.3 at the start and reached 3, 11 and 32 at the three rates.

Not measured: the same workload on PostgreSQL, under process isolation, without sign-in or with OIDC tokens; other connection counts and object sizes; creating and deleting objects, `PATCH` and policy inheritance; verbs that read or write objects; event streams, schedules and subscriptions; OpenTelemetry; more than one host; and a load generator on a separate machine. With these 32 writing connections the host kept up with 240 writes a second and not with 960; no rate in between was tried.

## Reproduce

Install `oha`, build the JavaScript and Python runners if you want those tiers, then run the benchmark from a checkout:

```sh
cargo install oha --locked
./scripts/build-js-runner.sh
./scripts/build-py-runner.sh
RESTACT_TEST_PORT=9420 BENCH_OUT=bench.tsv ./scripts/bench-invoke.sh 20000 8 3
```

The arguments set the request count, concurrency and number of runs. The script builds the release host and Rust verb, then starts its own host on `RESTACT_TEST_PORT`. It measures latency, cold start and memory both in process and under process isolation. The [mixed workload](#mixed-workload-with-sign-in) runs in process only. The script skips any tier whose runner component is missing.

Run the benchmark on an idle machine. The script prints medians and writes every sample to `BENCH_OUT`. Check the one-minute load average in the raw file for signs of other activity.

### Mixed workload with sign-in

`BENCH_ONLY=work` runs this section alone. It starts a filesystem host with HS256 authentication and stores 1,000 private objects of about 1 KB for each of four users. All four users then read, write and list their own objects at the same time: 80% `GET`, 15% `PUT` and 5% listings of 50 objects, over 80 connections.

```sh
RESTACT_TEST_PORT=9420 BENCH_ONLY=work BENCH_WORKDIR=target/bench-work ./scripts/bench-invoke.sh
```

By default the script sends 400, 1,600 and 6,400 requests a second (`BENCH_WORK_RATES`) for 30 seconds each (`BENCH_WORK_SECS`). It reports p50 and p99 latency, achieved rate and successful request count separately for reads, writes and listings.

Latency starts when the request was due to go out. If the host falls behind, latency rises and the achieved rate drops below the offered rate. Each kind of request has a fixed count, so the faster kinds finish first and the workload mix changes. Check `sending_s` for the time each kind took to send. The script prints a note if it exceeds the planned duration.

Set `BENCH_WORKDIR` to a directory on disk. Otherwise the data may be on tmpfs, which hides the cost of writes. **The script deletes the `data` directory inside `BENCH_WORKDIR` each time it starts a fresh host.**

### Isolation start-up against deployment and object counts

`./scripts/bench-isolation.sh RESULTS_DIR` (or `make bench-isolation`) measures an isolating host as the number of deployed routes, distinct component digests and stored objects grows, on the filesystem store and, with a PostgreSQL-enabled build, on PostgreSQL. Each point reports boot time, isolated p50 and p99 latency, throughput at a fixed concurrency, the parent's RSS, the peak RSS of a worker and the p50 and p99 of every phase of a worker's start (`RESTACT_WORKER_PHASE_TIMING`). The script header lists its knobs; its results are one JSON line per point plus a summary table. The table adds a `startup` column, the time from the parent's `spawn` returning to the worker's first stamp (loader, `main`, telemetry set-up), derived from the two sides' lines, and a `lines_dropped` count of phase lines that reached the log damaged. Every point runs warm, because seeding leaves the store in the page cache, so the filesystem figures are not a cold start after a reboot. It reads `/proc` and `/sys`, so it is Linux only. Run it on an idle machine and from a release build. One axis can run alone, for example `BENCH_AXES=digests ./scripts/bench-isolation.sh RESULTS_DIR`; the script header lists the axes and the other knobs. The PostgreSQL leg needs `BENCH_BACKENDS="fs pg"` and `BENCH_PG_BIN`, the path of a host built with `--features postgres`. A large point can be seeded once and measured on later runs: `BENCH_STORE=DIR` keeps each point's store (filesystem points under `DIR`, PostgreSQL points in a docker volume the script names), and `BENCH_SEED_ONLY=1` with it seeds without measuring. The default verb uses no objects, so the `objects` axis shows a call that skips the object index. To include the load, set `BENCH_WASM` to a component that imports the `object` interface. The [envelope](#process-isolation-envelope) above comes from this script, run when every call loaded the index.

## Sizing

- **Memory, in process.** Start with the measured peak for your tier and concurrency. At 8 concurrent calls, Rust peaked at 59 MB, JavaScript at 54 MB and Python at 49 MB. That's 19, 13 and 10 MB above each tier's idle memory. A rough estimate of 40 MB plus 2 MB per Rust call or 1.5 MB per script call gives 56 MB for Rust and 52 MB for JavaScript or Python. That underestimates both Rust and JavaScript at this concurrency. Memory growth also changes with load. At 64 calls, the peaks were 67, 78 and 93 MB respectively, about 0.4 to 0.8 MB per additional call beyond the first. Add what your own verbs allocate and set your container limit well above the result. Sampling can miss short spikes. The per-verb `mem_mb` limit caps a single call without reserving memory. `RESTACT_MAX_VERB_MEMORY_MB` sizes the address space and does not reserve resident memory.
- **Memory, process isolation.** Every concurrent call is a worker process of its own, on top of the host. In the [envelope](#process-isolation-envelope) a worker running the Rust verb peaked at about 22 MB with one deployed route and about 100 to 110 MB with 10,000. A Python worker was seen at up to about 50 MB while it ran. These are upper bounds, because the pages a worker shares with the host are counted twice. Multiply by your concurrency and add the host before you set a memory limit. The host also keeps compiled components in memory to hand to its workers: up to 64 MiB of the ones in use, besides the script runners.
- **Loaded components.** The host keeps compiled components loaded in memory, up to `RESTACT_LOADED_COMPONENTS_MAX_BYTES` (default 512 MiB) in each process. A component is charged twice its compiled image, plus tens of bytes to a few kilobytes for each function, export, type and instantiation it contains (a type about 1 KiB, a module 16 KiB), rounded up to 64 KiB, so a verb of a few hundred kilobytes is charged about as many again and 512 MiB holds a few hundred of them, or four of the largest accepted (128 MiB each). The charge is an upper estimate of the memory, not a measurement of it. The JavaScript and Python runners are pinned and not counted: they were charged about 8.7 MB and 35.3 MB in the build measured, and every process that runs a script verb holds its runner, so in process isolation each worker adds that on top of the bound. A process's loaded-component memory is therefore the bound, plus the pinned runners, plus any component an in-flight call still holds after it was dropped for space. When the bound is full the least recently used components are dropped, a caller that holds more than its share loses them first, and a dropped component is loaded again from the compile cache at its next call: milliseconds with the disk cache on, a compile with it off. In process isolation a worker takes the compiled entry from the host, which has it in memory, reads it from the cache or compiles it, so a worker never touches the cache itself. Size the bound at least to the verbs you call in rotation.
- **Concurrency.** `RESTACT_MAX_INFLIGHT` (default 256) caps requests in flight across the host. Raise it only after you have confirmed that memory and the request timeout hold at the new value. Under authentication, unauthenticated requests may hold only `RESTACT_MAX_INFLIGHT_ANONYMOUS` of them (half by default), so that a flood of them leaves the other half to signed-in callers.
- **Request bodies.** `RESTACT_MAX_INFLIGHT_BODY_BYTES` (default 256 MiB) caps the bytes of request bodies buffered at once on a node, and it is the largest single term in worst-case memory: a host with a smaller memory limit should set it lower, but not below 12582912. Ordinary JSON traffic stays far under it; 21 concurrent uploads of the largest body (12 MiB) fill it, and the next gets a `503` to retry. Under authentication, unauthenticated requests may hold only `RESTACT_MAX_INFLIGHT_BODY_BYTES_ANONYMOUS` of it (half by default), so 10 concurrent 12 MiB anonymous uploads fill their share and the next gets a `429`.
- **Response bodies.** `RESTACT_MAX_INFLIGHT_RESPONSE_BYTES` (default 256 MiB) caps the bytes of responses over 64 KiB that the node holds for clients that have not read them yet, whatever their read rate. A `GET` that does not fit gets a `503` to retry; a write waits for room within the request deadline. Responses of 64 KiB or less are never charged, so health checks and error documents keep flowing at a full budget. The node's total for held bytes is this value plus `RESTACT_MAX_INFLIGHT_BODY_BYTES`, so size both against the memory limit.
- **Blocking reads.** `RESTACT_MAX_BLOCKING_READS` (default 64) caps the store reads that listings, `?meta`, `:verb` property reads, discovery, `/openapi.json`, event-subscribe gates (object and host topics, and each event of an open stream, which waits for its permit instead of being refused), a webhook delivery's reads before its signature check, the schedule and subscription list and item reads, a schedule or subscription create's reads, a poll, listing or cancel of a failed asynchronous operation whose reader may be shown `restact_failure`, a subscription delivery's gate (which waits instead of being refused) and the `/mcp` list tools may run at once on a node, so a flood of them cannot fill the blocking thread pool that verbs and the store share. Checking a delegate’s right to see compute units also takes a permit. If none is available in time, the host omits the count and keeps the original response. Other reads wait up to 1 s for a permit, then get a `503` to retry; under authentication anonymous callers (a webhook sender included) hold at most half (`RESTACT_MAX_BLOCKING_READS_ANONYMOUS`) and get a `429` past it. It holds no body bytes, so it adds nothing to the memory total.
- **Connections.** `RESTACT_MAX_CONNECTIONS` (default 1024) bounds open connections, so it also bounds the memory held by connections that do nothing. Measured against a local host in its own cgroup, with the cap's worth of 1000 connections: idle connections added 13 MiB to `memory.current`; connections each holding a 127 KiB unfinished request head added 134 MiB; and 300 connections whose heads were complete and waiting on the in-flight queue added 72 MiB. Budget about 135 MiB for a full cap of slow heads, on top of the figures above, or lower the cap. These are one-time numbers from a loopback test, so the socket buffers the kernel charges to a remote peer's cgroup are not in them.
- **Memory total.** A node's worst case is the in-process figures above, plus up to 256 MiB of buffered request bodies, plus about 135 MiB for a full connection cap of slow heads, plus what a node holds for clients that read slowly, about 687 MiB at the defaults: 256 MiB of response bodies, about 72 MiB of small responses and heads, about 144 MiB of live event frames, about 65 MiB of live events not yet read, about 21 MiB of event channel slots, and about 129 MiB of kernel send queue (`RESTACT_SEND_BUFFER_BYTES` doubled, per connection). A response larger than the response budget runs alone, so a verb allowed 512 MiB of memory adds up to that much more. A container's memory limit also counts the kernel's send queues and unread request bytes. The connection figures above come from a loopback test, and a real network can queue more bytes. Lower `RESTACT_MAX_CONNECTIONS` or `RESTACT_MAX_INFLIGHT_BODY_BYTES` if the sum does not fit your limit.
- **Process isolation, throughput.** With one deployed verb and 8 concurrent requests, the host served 490 calls a second for Rust, 310 for JavaScript and 82 for Python. Median latency was 16, 26 and 92 ms respectively. If you need more throughput, run more hosts against a shared database instead of raising the in-flight cap. See [Storage and scaling](storage.md). Keep `RESTACT_WORKER_TIMEOUT_MS` well above the cold-start times. For larger deployments, use the Calls/s column in the [process-isolation tables](#process-isolation-envelope). Match your store, route count, distinct component count and object count. Those tests used the Rust verb with 4 concurrent clients.
- **Disk.** The compile cache is bounded by `RESTACT_COMPILE_CACHE_MAX_BYTES` (2 GiB by default), and the host deletes the least recently used entries to stay under it. A cap below the set of verbs in use means recompiles: set it to at least 4/3 of those verbs' entries plus the runners (about 20 MB for the two current runners; the boot line gives the exact figure). Every entry counts at least 1/16,384 of the cap and a pass leaves three quarters, so past about 12,000 distinct compiled components on one host no cap keeps them all. Put the directory on a persistent volume (these runs used tmpfs) so a restart does not recompile the runners.
- **Fuel and wall time.** Per-verb `fuel` and `wall_ms` limits bound the work a single call may do. The figures above are for calls that finish in microseconds, so they say nothing about where those limits should sit for your verbs.

## Caveats

- The caveats below, except the last, are about the latency, cold-start and memory runs above, not the envelope or the [mixed workload](#mixed-workload-with-sign-in-results), which state their own conditions. One machine, one workload, one small body. Verbs that read or write objects, compose other verbs, call out over the network or return large bodies behave differently, and the store matters: these runs used the filesystem store and no authentication.
- The load generator shared the machine with the host. Latency under a separate client and a real network will be higher.
- Host start-up is timed from just before the process is launched to the first healthy answer to a `curl` poll every 10 ms, so it includes up to one poll. The cache-on figures held within about 25% across three repeats of the cold-start set. The cache-off figures under process isolation varied two to three times with machine load, so they are given as the range of the three repeat medians. The advice does not change: keep the compile cache on.
- Other work was running on the machine during those runs, as stated above. The process-isolation latency rows were taken at a load average of 13 to 23.
- Memory of those runs under process isolation is not tabulated. Workers live for a single request, and the 20 ms sampling misses most of them, so the peaks it produced were not stable enough to publish. The envelope's worker peaks come from a different measurement; measure your own deployment with your own verbs.
- OpenTelemetry adds cost that this page does not measure. The mixed workload runs with HS256 sign-in, but nothing here compares it with the same work without sign-in. The PostgreSQL store is measured only in the envelope, under process isolation.
