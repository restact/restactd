---
status: accepted
amends: [22, 47, 119, 164]
summary: >-
  Each process keeps at most RESTACT_LOADED_COMPONENTS_MAX_BYTES (512 MiB) of loaded components, each charged twice
  its compiled image plus a term per item Wasmtime builds. Runners are pinned. Eviction is LRU within fair shares
  that borrow. A reload that must compile takes a shared deploy-class turn. A component charged over 128 MiB is refused.
---

# ADR-0168 — The loaded-component cache has a byte bound

**Status.** Accepted 2026-11-17 by Nathan Byrd, for restactd#1393. Christopher Byrd approved the design questions on 2026-11-12: the
bound, its floor and default; reload compiles taking a deploy-class turn; fair shares with borrowing; this ADR rather
than a fold into ADR-0164; the compile-time ceiling on the charge (the 128 MiB figure stays); and the census in the
sealed entry (the amendment to ADR-0119 D4). **Feature token:** none. **Driven by:** restactd#1393. **Depends on:**
ADR-0164 (the compile child, its scheduler and the artifact cap) and ADR-0119 (the sealed compile cache).

**Amends** four earlier decisions:

- ADR-0022 item 8 (lazy compilation): a component the cache once held and let go is a reload, which no longer takes
  the lazy first-use priority when it must compile (D6);
- ADR-0047, the operator reset: it drops every unpinned entry and ghost and keeps the pinned runners and the disk
  cache, where it kept every compiled `InstancePre` (D5);
- ADR-0119 D4, the entry format: the sealed entry carries the component's census under the tag, behind a new header
  (D1);
- ADR-0164, in two places: a reload's class, and the shared ring item that replaces single-flight leadership for
  reloads (D6). A compile charged above the ceiling is a new refusal reason, `charge`, beside its memory and CPU ones.

**No draft, `wit/`, x-restact schema, registry or discovery change, and no feature token.** One deploy refusal gains a
detail; no response gains a status or code. The bound is the host's resource policy, not something a client or a verb
can ask for.

## Context

The executor keeps every component it loads in `pre_cache`, a map from sha to the linked `InstancePre`. A deploy
inserts its component and a first invocation inserts one. Nothing
removes an entry: not a delete, not a code replace, and not the operator reset, which ADR-0047 keeps whole on purpose.

After ADR-0164 an accepted artifact is at most 64 MiB, and a 1.3 KB upload with 64 sparse memories still reaches that.
The copy-on-write memory images Wasmtime builds at first instantiation add up to the same again. So one deploy of a
distinct sha can hold about 128 MiB until restart, and N deploys hold N times that. The heap Wasmtime builds for a
component is not bounded by its image either: a component of 65,536 exported globals holds 10.45 times its image,
and one of 65,536 distinct function types 3.29 times. `RESTACT_QUOTA_VERBS` is unset by default, so N is limited only
by how fast a principal can deploy.

**The attacker.** A principal allowed to deploy (under auth, anonymous callers may not mutate; on an open host, anyone)
controls every byte of each upload, how many it sends, and when it deletes or replaces them. Any caller who can invoke
a public verb, or write an object whose hook fires, chooses which stored sha gets loaded, though not its bytes. A
principal holds one credential unless the operator or the IdP issues more.

Removing an entry on undeploy is not enough: the live deployed set has no bound either. A byte bound needs eviction,
and eviction makes loads repeatable, which brings a second problem. A reload whose sealed artifact is on disk is a
verified open of milliseconds, but one whose artifact is missing (the disk cache off, a failed write, a sweep) is a
compile. Under ADR-0164 a lazy compile takes the priority class, ahead of every deploy on the host. A principal that
keeps more verbs than its share and calls them in rotation would then hold the one compile slot indefinitely. So the
bound and the reload's place in the compile queue are one decision.

Under process isolation the parent warms every deploy, but the only uploads it runs are data-plane hooks and their
callees (ADR-0120: data-plane hooks fire in the parent). Each worker keeps every distinct component its one request
loads, with no bound, for the life of that request.

Measured on a working host's compile cache (492 entries): small verbs 160 B to 1 MB, median about 350 KB; the
JavaScript runner about 3.7 MB; the Python runner about 16.9 MB.

## Decisions

**D1 — An entry is charged 64 KiB, plus twice its compiled image, plus a term per counted item, rounded up to
64 KiB; a compile charged above twice the artifact cap is refused.**

    charge = round_up(64 KiB + 2 × image + Σ c_k × n_k, 64 KiB)

The image is the length of `Component::image_range()`. The terms are:

- **twice the image:** the code, read-only data and serialized metadata, mapped once per process, and the copy-on-write
  memory images, which Wasmtime builds from the static images stored inside that same mapping, so together they are at
  most the image;
- **a term per counted item:** the heap Wasmtime builds from the metadata, which can be many times the image. Each
  coefficient is twice the heap one item takes, measured and rounded up to 16 B. The heap is charged on its own, not as
  an excess over the image, so the term holds however few bytes an item takes in the image;
- **the 64 KiB base:** the heap any component takes. With the rounding, a real component is charged at least 128 KiB.

The counted items are the component's census. They are read from the compiled form, not the upload, because
Wasmtime's heap follows what its translation builds: the inliner copies an exported instance's items once for every
name it is exported under, at every level, records an instantiation argument
whole, adds an initializer for every instantiation, and fuses adapter modules the upload never declares. So a 2 KB
upload can hold about 970,000 export leaves. After the compile, in the process that compiled, the census takes the
`.wasmtime.info` section out of the serialized artifact and decodes it as
`wasmtime_environ::component::ComponentArtifacts`, the same call on the same bytes that every load makes, and counts
lengths in the decoded value, summed over every static module. The coefficients are fitted on 64-bit glibc Linux (the
figures are in Consequences):

| # | Census field | Coefficient |
|---|---|---|
| 1 | core function, defined or imported | 80 B |
| 2 | core export | 320 B |
| 3 | core import | 320 B |
| 4 | global, defined or imported | 144 B |
| 5 | memory, table or tag | 320 B |
| 6 | data segment kept for the load, or passive element segment | 64 B |
| 7 | precomputed table slot, gaps included | 8 B |
| 8 | module type entry | 32 B |
| 9 | static module, adapter modules included | 16,384 B |
| 10 | interned core type, each member of a rec group counted | 1,120 B |
| 11 | valtype in a core type (parameters, results, struct fields, array element) | 112 B |
| 12 | byte of the component-level type tables, as encoded | 80 B |
| 13 | component export item | 288 B |
| 14 | component export name, at every level of every exported instance | 512 B |
| 15 | component initializer | 256 B |
| 16 | component import, and each segment of its path | 256 B |
| 17 | canonical entry: trampoline, options, imported or defined resource | 256 B |
| 18 | argument of a module instantiation | 160 B |
| 19 | distinct string in a module's string pool (export, import and module names) | 224 B |

Fields 3, 5, 9, 13, 14, 16, 17 and 18 have no cell that isolates them and keep their estimated values; every
hostile shape fits within them. Fields 1, 8, 10, 11, 12, 15 and 9 sit above a strict fit of twice the measured heap, which the
rule never lowers; fields 4, 6 and 19 sit at the 16 B round-up of it. The measurements are in Consequences.

Twice the heap covers hash tables at their worst load, another platform's allocator, and a Wasmtime patch release that
grows a structure. A test holds each component's code, memory images and heap within its charge, against real
components and against hostile shapes that push every field and every expansion (export fan-out, an empty-instance
ascription, repeated instantiation, adapter modules, high-offset table slots) to the largest count the upload cap
allows. A field that pools several kinds (fields 5, 6, 16 and 17) takes the largest coefficient fitted over its kinds,
and every shape the ceiling refuses has an accepted twin at the largest count under it, past the decoder's
preallocation, so each field is measured at its worst in an entry the cache keeps.

**Why the census is complete.** A loaded component's memory is the image, mapped once; the copy-on-write images, at most
the image's data section; the decoded artifacts; what the load builds beyond the decode (the engine's registration of
each core type, and a runtime module per static module); and the instance pre's resolved imports. The image terms pay
the first two. Every collection in the decoded artifacts is a census field, or fixed in size per component or per module
(paid by the base or by field 9), or one-to-one with a counted item (paid by that item's coefficient); string bytes are
paid by the metadata the image term leaves over. The census code destructures the decoded types with no rest pattern,
matches every enum they reach with no wildcard arm, and types every binding whose length it counts, so a field or
variant a Wasmtime upgrade adds, or a counted field whose type changes, fails the build until it is placed. The
component-level type tables keep their fields private, so they are counted by their encoded size, which follows any
table an upgrade adds; `ModuleTypes`, `CompiledFunctionsTable`, `ModuleExports`, `StringPool` and `WasmFuncType` also keep private
fields, counted through public lengths or bounded by the table, and a collection an upgrade adds inside one of them is
caught by the full-size charge test, not the build. By that classification nothing in Wasmtime 51.0.2 that grows with the input is uncounted, so the
charge needs no refusal cap beyond the ceiling. Memory a call's instantiation builds belongs to the call, not to the
entry.

An element segment's contents, in either encoding, are compiled into the module's startup function and are not kept
in the loaded metadata, so they cost image. The load keeps a passive segment's type and length (field 6), and one
function index per slot the translation precomputes for a table, up to the segment's top (field 7; at most 1,048,576
slots per table), so a one-entry segment at a high offset is charged for every slot below it.

**The census in the entry.** The census is computed on every compile, wherever the compile runs (ADR-0164's child,
or in-process), after ADR-0164's image check, inside `seal`. `seal` still takes only a `Component` and serializes it
itself (ADR-0119 D7); it hands its own artifact to a closure that computes the census, checks the ceiling and encodes
the result, then tags the header, the census and the artifact together. So the census comes from exactly the bytes
that are tagged, and the crate still has no way to tag bytes Wasmtime did not write. The census travels in the sealed
entry as length-prefixed data that the tag covers, behind a new header, so a reload from disk has it and the parent
never decodes compiler output for an upload. `open` verifies the tag, then hands the census to an admit closure that
checks the ceiling, and only then deserializes; `deserialize_verified` does not change. The census adds two direct
dependencies already in the lock: `wasmtime-environ`, at the version Wasmtime pins, and `postcard`. A test asserts the
lock holds one `wasmtime-environ`, at Wasmtime's version, so a major upgrade cannot leave the census decoding a new
format with old types, and the decode refuses trailing bytes, so a format that appends a field fails rather than
decoding. The encoding is fixed-width (a version byte and nineteen little-endian 64-bit counts, 153 bytes) and decoded
strictly. The version is bumped when the encoding or any coefficient changes, and an entry
with the old header or another version is a rejected entry and recompiles (ADR-0119 D5). The new header comes with
a new fingerprint format constant, so entries live in a new directory beside the old one, which ADR-0119 D6's sweep
removes, and two host versions on one cache root never reject each other's entries. The charge's arithmetic is
checked and saturates above the ceiling. A census that fails where the compile succeeded is refused like a charge over
the ceiling. restactd#1354's compiled-unit count is a separate compile-cost limit and does not change.

**The ceiling.** Twice the artifact cap: 128 MiB at ADR-0164's 64 MiB. Right after the census, a compile whose charge
exceeds it is refused with a new reason, `charge`, in the refused class: a deploy answers `400 invalid-component` with
a detail that ends "the compiled component needs more memory to keep loaded than this host allows (134217728 bytes)"
(after the usual `not a valid WebAssembly component: ` lead), written by
the parent from its own ceiling, and a lazy compile ADR-0164's stored-component `500`. Every open of a sealed entry
checks the ceiling too, before it deserializes, and an entry over it is a rejected entry, so a lowered ceiling or
artifact cap needs no version bump. So no entry is charged more than the ceiling, and the floor (D2) keeps every
component the host accepts. restactd#1354's count does not do this on its own: 50,000 sixteen-valtype types fit its
default and are charged about 190 MB, and the 970,000-leaf fan-out above is charged about 776 MB; neither globals nor
export leaves are counted by it.

What an attacker controls is every count and the image's length, through the upload's bytes and what Wasmtime builds
from them; not the decode, which reads Wasmtime's own output with Wasmtime's own types, the coefficients, the ceiling
or a sealed census. Ascription, wider arguments, repeated instantiation and adapter modules all show in the decoded
lengths. The most one upload can make a process keep is an entry charged at the ceiling. Resident memory and the memfd
sizes are not measured at insert: Wasmtime does not expose the image sizes, they appear only at first instantiation,
and resident memory cannot be attributed to one entry.

**D2 — `RESTACT_LOADED_COMPONENTS_MAX_BYTES`, per process.** Bytes, like `RESTACT_COMPILE_CACHE_MAX_BYTES`.

- **Floor:** D1's ceiling, twice the artifact cap: 128 MiB. Every accepted component can then be kept loaded.
- **Default:** four times the floor, 512 MiB. Room for a few hundred typical verbs, or four of the largest.
- **Refusals:** a value that is not a whole number, is empty, is below the floor, or is `0` or `off` refuses the boot,
  naming the variable (the below-floor refusal also names the computed floor). There is no unbounded setting, because that is the vulnerability.
- **Maximum:** none.
- **Scope:** each process. The in-process host has one cache. Under isolation the parent has one and each worker has
  its own; the worker gets the parent's resolved value over the wire and never reads the variable.

The floor and the default are computed from the artifact cap, so a change to the cap moves both. They rest on D1's
ceiling: without it the floor would have to be the largest charge any accepted upload can reach, several hundred MB
to about 1 GB, and a cache below that would use such a component for each call and never keep it.

**D3 — The registered script runners are pinned.** `register_script_runtime` inserts the runner as pinned. A pinned
entry is never evicted or dropped by D5, is not counted in the bound or any share, has no key, and survives reset. The
boot line prints the pinned total, about 44 MB: the JavaScript runner is charged about 8.7 MB and the Python runner about 35.3 MB.
Registration is host-only, so the pinned set is a few host-chosen shas.

- A script verb's stored record pins its runner's disk-cache entry (ADR-0172 D5), not its loaded entry: a withdrawn or
  replaced runner is dropped here and reloads, normally by an open, at the next call of a verb that names it.
- A pinned sha stays pinned whoever inserts it: a deploy of a runner's exact bytes as an ordinary verb finds the pinned
  entry and changes nothing.
- A pin counts per media type. A sha registered for two languages stays pinned until both have moved.
- Unpinning (re-registration with other bytes, or withdrawal) drops the entry and leaves a ghost (D6). Verbs that still
  name the old runner reload it like any other sha.

Pinning keeps a whole scripting tier from paying reloads, and keeps the runners warm across a reset, which ADR-0047
relied on. Keeping them outside the bound stops the floor from depending on which runners an install built.

**D4 — Eviction is least-recently-used within fair shares that may borrow.** Every unpinned entry belongs to one key,
the label `principal_inflight` and ADR-0164's ring already use:

- a deploy's insert: the deployer;
- a load during a request, for the invoked verb, its composed callees or any hook the request fires: the request's
  principal. For a data-plane write that is the writer, not the hook's registrant. For a write a verb makes through the
  `object` capability, it is the tree's root caller;
- a schedule or subscription firing: its registrant;
- the bootstrap's built-in verbs and other host work: a host key that cannot collide with a subject.

A hit by another key refreshes the entry's recency and leaves its key alone. Under auth each principal key's share is a
quarter of the bound, and all anonymous callers together, one key, have half. On an open host every caller is one key,
and borrowing lets it use the whole bound. When an insert by key K needs room, the cache evicts one entry at a time
until the new one fits:

1. if K holds at least its share, K's least-recently-used entry;
2. otherwise, the least-recently-used entry among keys over their share;
3. otherwise, the least-recently-used unpinned entry.

A principal alone uses the whole bound. One that borrowed loses entries first when anyone else needs room, however
recently it used them. One at its share churns only its own entries. Ordered maps make each pick logarithmic. The
cache's state sits under the existing `pre_cache` mutex, which is held for lookups, inserts and picks and, on a serving host, never across
a load or a compile (only an executor with no compile child, never a serving host, loads in process under it); evicted values are dropped after it is released. The cache hands out clones of its values only
under that mutex. An entry larger than the bound, possible only under a test bound, is used for that call and not kept.

The key travels with the call, not through every hook signature: the request's entry points set it in a thread-local
scope for the synchronous stretch that loads (the outermost scope wins, so a composed callee or a hook keeps the root
caller's key), and the write hook takes the writer as a parameter. No scope is held across an await.

The writer, not the registrant, is a hook's key because the writer holds the request's permit. With the registrant's
key, a writer could put code of its choosing, and reload compiles, on the registrant's account.

**D5 — Entries no route references are dropped.** A delete of the last route using a sha, a code replace or rollback
that moves the last such route away, and a resync on a multi-node PostgreSQL host that removes or re-points it, each
drop that sha's entry and leave a ghost. The registry reports the shas no uploaded route references any more; it scans
its entries for each removed sha, a cost linear in the routes, which the removal's own walk of every entry already pays
once. A sha with neither entry nor ghost here was never loaded in this process and is left alone. Pinned entries are
never dropped this way. The reset drops every unpinned entry and every ghost, and keeps the pinned runners and their
accounting; in process, the reseeded built-in verbs warm the cache again through their deploys; under isolation the parent never warmed uploads.

Correctness never depends on removal. The bound holds without it; removal returns memory sooner and keeps dead code
from costing live entries a reload.

**D6 — Ghosts tell a reload from a first use, and reloads that compile take a ring turn.**

*Amended by ADR-0180 (2026-11-18):* under process isolation a worker never compiles and holds no cache key. It asks the
server for each component, the server derives the ask's class (first use or reload) and ring key itself, and the server
runs the compile this decision describes. The worker opens the answer with the same census admit as an in-process open,
and charges its own loaded-component cache from the census inside the entry, under the bound the request carries.

- **Ghosts.** An evicted, dropped or unpinned sha stays in the map as a ghost, with no charge and no key, until the next
  reset or restart. A ghost outlives undeploy, so deleting and redeploying the same bytes does not make a sha new again.
  Ghosts are capped at 65,536. Past the cap the cache records no more and marks itself saturated until the next reset,
  and while saturated every miss is a reload. That fails safe: a first use loses its priority and waits for a ring
  turn, which costs latency, never a refusal. One warning is logged.
- **The weak map.** When the cache lets a value go while a call still holds it (`Arc::strong_count` above 1, read
  under the mutex), it records a `Weak` to it, in a map of its own capped at 1,024 that keeps recording while the
  ghosts are saturated. A reload that can upgrade the `Weak` takes that copy back, so a sha is never loaded twice while
  one copy is in use. When the map is full, dead `Weak`s are cleared first, then the oldest live one. That scan runs
  only when a record would pass 1,024 and costs about 2 µs at the cap, so an insert that evicts the most entries one
  insert can (1,024, since a real component is charged at least 128 KiB) stays within a few milliseconds under the
  mutex. An insert resolves the inserting key's id once, so eviction hashes no subject.

A load classifies the sha and pays as follows:

- an entry: a hit;
- a sha whose `Weak` upgrades: a revive, inserted again under D4 and charged to the invoking key, in one critical
  section;
- any other ghost, or any miss while saturated: a reload;
- anything else: a first use.

A reload or first use first tries the disk cache. A verified open is the whole cost and takes no compile slot. Reload
opens are single-flighted per sha, so waiters that arrive together share one open. On a
disk miss, a first use compiles in ADR-0164's priority class, unchanged: once per sha per process. A reload compiles in
the deploy class, as one ring item shared by every key that waits on it:

- The first waiter creates the item at the back of its own key's FIFO. A waiter of another key appends the same item
  to the back of that key's FIFO. The item is not counted against the per-key depth or the host-wide limit on queued
  deploys, which bound held deploy bodies; a reload holds none. The wasm caps bound the waiters.
- When the ring's turn of a key K reaches the item, one of K's waiters runs the compile in that turn, and the entry is
  charged to K. The item keeps its place in every other key's FIFO while it runs.
- A shared outcome (ok, refused, memory, cpu) goes to every waiter, and the item leaves every FIFO. A key whose FIFO
  held it got its answer without spending a turn.
- A waiter that gives up by ADR-0164's wait rule leaves the item, except that one waiting on a compile already running
  waits up to its deadline. A key whose last waiter left drops it from its FIFO.
- *Amended 2026-12-23, accepted by Christopher Byrd (restactd#1716):* ADR-0164's amended wait rule applies to reloads,
  which wait until the deadline less the CPU limit or for half of the time left, whichever is longer; a reload still
  holds its component's bytes while it waits.

Five rules settle the pick and the failures:

1. Picking the item and its runner, a waiter leaving, and the item leaving a FIFO happen in one critical section. A
   waiter picked to run cannot leave; it runs the compile to its end.
2. The runner is K's waiter with the most time left, since ADR-0164 bounds a compile by its runner's deadline.
3. A runner's deadline ending is handled like a crash: neither outcome is shared, and the other waiters keep waiting.
4. After either, the item goes to the back of K's FIFO only, while K still has a waiter, and keeps its place in every
   other key's FIFO. A failure in another key's turn never costs a waiter its place.
5. A waiter past its wait rule is never picked to run the item. When a run ends unshared and no waiter is left that can
   run it, the item leaves every FIFO and its waiters answer busy at once, rather than waiting for a turn nobody can take.

So no key can hold another key's reload at the back of its own queue: a reload compile runs no later than the first
ring turn of any key waiting on it. Following ADR-0164's single-flight instead, a follower would wait in its leader's
place, and a principal with a long queue of its own could lead a victim's reload from the back of it.

No load, first or reload, open or compile, is charged against `RESTACT_QUOTA_FUEL` or `RESTACT_QUOTA_CALLS`. Under
isolation every load in a worker is a first use, so charging reloads would make the same workload cost a quota on one
backend and not the other, and it would bill victims for evictions others caused. Compile CPU per principal is
restactd#1398's to count.

**D7 — Isolation.** Workers keep their own cache under the same bound, with one key, the request's principal. The
parent resolves the bound once and carries it in the worker request (`loaded_components_max_bytes`, 512 MiB when the
field is absent); the worker builds its cache from that value without checking it against the floor, and the worker's
environment allowlist does not name the variable (ADR-0177), so the worker never reads it. The parent runs data-plane hook trees and applies the full policy to them: keys, shares, ghosts and the shared
ring item, then a slot file. The parent keeps loaded only the pinned runners and those hook trees. Deploy does not warm the parent's cache for
uploads, because the parent runs a deployed
verb only when a write fires it as a hook, and warming every deploy would spend the parent's bound on code it never
runs, charged to the deployer. A hook's first fire after its deploy is an ordinary miss: a verified open, since the
disk cache is mandatory under isolation (ADR-0164), inserted under the writer's key. A worker charges an entry from
the census in the sealed entry it opens, so it charges a sha exactly what the parent would.

**D8 — Observability.** The boot line reads "loaded components: up to N bytes per process; runners pinned: M bytes". A
stats accessor for tests reports retained and pinned bytes, entries, ghosts, `Weak`s, saturation, evictions, first
loads, revives, reload opens and reload compiles. Logs carry one warning at saturation and a debug line per eviction,
naming the key's class (principal, anonymous or host), never the subject. A deploy charged
above the ceiling answers `400 invalid-component` with D1's detail; a lazy compile refused for the charge logs as
ADR-0164's lazy refusal does (`class=refused origin=lazy`). A reload that waits too long answers ADR-0164's existing busy `503`, and a refused reload its
existing lazy `500` or `503`. Amended 2026-11-19 (#1611): a component refused for the charge, at a deploy or at a first-use
load (in process or in a child), logs one line, `compile refused: class=refused reason=charge origin=<deploy|load>
sha256=<12 hex> charge=<bytes> ceiling=<bytes>`, in place of the lazy refusal's `origin=lazy` line; a repeat answered
from the refusal cache logs nothing.

**D9 — It builds on ADR-0164's scheduler.** The cache's wiring needs ADR-0164's in-process compile scheduler and its
loads outside the `pre_cache` mutex. Before them, a load holds the process-wide mutex across the disk open, the compile
and the link, so eviction would let one key that alternates two large verbs stall every other call on the host. There
is no interim version that evicts without them.

## Alternatives considered

- **Count entries instead of bytes.** Entries range from 160 B to 128 MiB of charge, so a count of 256 could still be
  32 GiB. Lost.
- **Plain global LRU.** One credential with four large deploys evicts everyone else's entries and keeps its own fresh by
  calling them. Lost to shares.
- **Strict per-key partitions.** A host where one service account deploys everything could use a quarter of the bound.
  Lost to borrowing.
- **Frequency-aware policies (SLRU, TinyLFU).** Calls are cheap, so an attacker promotes its own entries. They resist
  scans, but the threat here is a principal, not a scan. Lost.
- **Cost-aware eviction, such as never evicting an entry with no disk artifact.** With the disk cache off nothing could
  be evicted, so the bound would fail where it matters most. Lost; the reload's ring turn handles cost.
- **Refuse a deploy, or refuse to keep a load, when the bound is full.** The first lets one principal block every
  deploy; the second makes a full cache compile on every call. Lost.
- **Keep reload compiles in the priority class.** One credential calling its own verbs in rotation would hold the slot
  ahead of every deploy indefinitely. Lost.
- **ADR-0164's single-flight for reloads.** A follower waits in the leader's queue position, which a principal with a
  long queue can use to hold a victim's reload. Lost to the shared item.
- **Charge a shared reload to the key that created it.** The principal that joined first would own the victim's verb
  after every cycle. Lost to charging the key whose turn ran it.
- **Charge a shared reload to a waiting key within its share when the turn's key is over its share.** D4 evicts until
  an entry fits, not until a key is under its share, so a key often sits just under its share after its own evictions
  and can time its turn to keep the charge. The rule moves the cycle without closing it, and ties the scheduler's pick
  to the cache's totals. Lost; residual 7 states what remains.
- **Demote every lazy compile to the ring, with no ghosts.** It drops a sha's first-compile priority after a restart,
  which is bounded and keeps invocations working after a cold start. Lost.
- **Drop a ghost with its entry.** A delete and redeploy on one node would make the sha a first use again on another,
  and repeat a priority compile once per cycle. Lost to keeping ghosts until reset.
- **No saturated flag.** An overflowing ghost list would turn reloads back into first uses and give back the priority
  class. Lost.
- **No `Weak`, or the `Weak` inside the ghost.** Without it a sha reloaded while a call holds its old copy exists
  twice. Inside the ghost, reuse would stop for every sha once the ghosts saturate. Lost to a weak map of its own.
- **A key in each ghost.** Nothing reads it, and its size follows the subject's length, which the host does not cap.
  Lost.
- **Charge reloads to the fuel quota.** Diverges between the backends, bills victims, and needs eviction provenance.
  Lost.
- **Key a hook's load to its registrant.** A writer could then place code and reload compiles on the registrant's
  account. Lost.
- **Warm the isolation parent at deploy for verbs registered as hooks.** Saves one open per hook per process, but
  charges the deployer and lets a flood of hook deploys churn the parent's cache. Lost.
- **A separate, smaller bound for workers.** A second knob with another meaning, while a worker's exposure is already
  the order of its verbs' linear memory. Lost to one knob per process.
- **Remove entries on undeploy and reset only, with no byte bound.** The live set is unbounded. Lost.
- **Twice the image alone, or a larger multiplier.** The charge test found exported globals at 10.45 times their image,
  and more is reachable at the upload cap. A multiplier that covered them would charge every entry that much, and the
  bound would hold about a tenth as much. Lost to per-item terms.
- **Lower deploy-time caps on types, globals and data segments, keeping twice the image.** Absolute caps that keep it
  are about a hundred exported globals or a dozen large function types, which real components exceed. Caps relative to
  the image would still need three times the image, a 192 MiB floor and a 768 MiB default, and would refuse
  code-light components. Lost.
- **No ceiling, with the floor at the largest charge an accepted upload can reach.** Several hundred MB to about 1 GB,
  so a default of 2 to 4 GiB, to stay safe against one hostile upload. Lost.
- **No ceiling, with entries charged above the bound used and not kept.** Each call of such a component loads it afresh,
  and concurrent calls multiply that by the per-principal wasm cap. Lost.
- **Count in the parent at each load, or keep the counts beside the entry.** The first parses upload bytes in the
  parent, against ADR-0164; the second is not covered by the entry's tag, so a writer of the cache directory or a store
  row could make a component look cheap. Lost to the sealed census.
- **Compute the census first and seal the bytes.** It needs a public `seal` over a byte slice, so
  `deserialize_verified`'s safety would rest on every caller passing only Wasmtime's output, which the types would no
  longer enforce. That loosens ADR-0119 D7. Lost to the census closure inside `seal`.
- **Check the ceiling after `open` returns.** The parent would build an over-ceiling entry's heap before refusing it.
  Lost to the admit closure.
- **Count what the upload declares, before the compile.** Wasmtime's inliner copies an exported instance's items once
  per name at every level and adds initializers and adapter modules, so a syntactic count misses
  most of what a hostile component builds. Mirroring the inliner would be a second implementation that has to agree
  with Wasmtime's on every shape and every upgrade. Lost to reading Wasmtime's output.
- **Walk the component's public type for export leaves.** The type shows neither the initializers nor the adapter
  modules the load builds. Lost.
- **A refusal cap on export leaves and instantiations.** It needs the expanded counts anyway, and refuses by count
  rather than by memory. Lost to the ceiling.
- **Charge the metadata section's length times one ratio.** The ratio must cover the worst structure per encoded byte;
  core type registration puts it over 30 B per byte, which every real component would pay on all its metadata. Lost.
- **Count with a generic deserializer wrapper.** It would count a collection an upgrade adds without anyone placing
  it, but is more code on the compile path and still blind to what the load builds beyond the decode. Not taken for
  now.
- **Measure the heap with a counting allocator, `mallinfo2` or the cgroup.** Each needs `unsafe`, privileges or a quiet
  machine. Lost to the growth of `RssAnon` plus `VmSwap`, which only overstates.

## Consequences

- In every process, the unpinned entries the cache keeps are charged at most the bound at every moment. One credential
  can fill the bound while nobody else needs room, and holds its share once someone does.
- An evicted verb's next call pays a disk open, up to a few hundred milliseconds for a 64 MiB entry. With the disk
  cache off, or the artifact missing, it pays a compile no later than its key's ring turn, or ADR-0164's busy `503`.
  The same holds for a data-plane write whose hook was evicted, where a failed hook is logged and the write succeeds.
- A first compile of a sha keeps ADR-0164's priority, once per sha per process since the last reset.
- The charge over-counts: twice the image pays for each item's encoding, and its term pays for its heap again, so a
  code-heavy component is charged about twice what it holds and fewer fit than memory would allow. A typical verb's
  terms are small: 10,000 functions and 100 exports add about 830 KB. The runners are outside the bound.
- A component charged above the ceiling is refused though it compiles: a hostile shape, or an image within 32 KiB of
  the artifact cap. No real component comes near it; the Python runner, the largest, is charged about 35 MB. Lifts
  and lowers reach the ceiling near 35,000 pairs, while the runners have under 50 lowerings each.
- The census is refused only after a compile, so a component over the ceiling costs one compile in the child, which
  restactd#1354's count still bounds on a deploy. Each compile decodes its artifact's metadata once more, briefly
  holding the heap a load would.
- The census is tied to Wasmtime's serialized types: `wasmtime-environ` and `postcard` become direct dependencies. A
  Wasmtime upgrade that adds a field or variant, or changes a counted type, fails the build; one that leaves
  `wasmtime-environ` behind fails the lock test; one that appends to the format fails the decode and every compile;
  one that makes an item cost more than its headroom fails the charge test. None miscounts silently.
- The compile cache's sealing crate, the host's one `unsafe`, takes two closures, one in `seal` and one in `open`.
  Neither can make it tag or deserialize other bytes. The compile child keeps the `Component` through the seal, so its
  peak is the component, its serialization and the decode.
- Every compile-cache entry recompiles once after the upgrade that brings the census, and again after any change to
  the coefficients.
- The coefficients were fitted on 64-bit glibc Linux from the growth of `RssAnon` plus `VmSwap`, less the image, at two
  sizes per shape. Heap per item at the larger size, and the slope between the two sizes:

  | Field | Heap per item | Slope | Twice the slope | Committed |
  |---|---|---|---|---|
  | 1 function | 24.0 B | 24.1 B | 48.2 B | 80 B (above) |
  | 2 core export, with its function | 176.3 B | 176.3 B | 352.6 B | 320 B (shared with field 1) |
  | 4 global | 68.1 B | 68.1 B | 136.3 B | 144 B |
  | 6 segment (largest kind) | 23.9 B | 23.9 B | 47.8 B | 64 B |
  | 7 table slot | 4.0 B | 4.0 B | 8.0 B | 8 B |
  | 8 + 10 type entry and core type | 578.3 B | 578.2 B | 1,156 B | 32 B + 1,120 B + 112 B (its valtype) |
  | 10 + 11 sixteen-valtype type | 1,318 B | 1,317.8 B | 2,636 B | 1,120 B + 16 x 112 B |
  | 11 valtype | 48.3 B | 48.3 B | 96.5 B | 112 B |
  | 12 component type byte | 24.1 B | 24.1 B | 48.2 B | 80 B (above) |
  | 15 initializer | 112.9 B | 115.8 B | 231.6 B | 256 B |
  | 19 interned string | 105.2 B | 105.2 B | 210.3 B | 224 B |
  | 9 static module | about 1.5 KB | 1,549.8 B | 3,100 B | 16,384 B (estimate) |

  Every accepted shape at full size has a total at most 0.56 of its charge, except the ones the image itself drives
  (a dense memory image at 0.999, long export names at 0.74). A tiny component's heap is 27,232 B to 31,328 B, under the
  64 KiB base. Real components: every example and both runners measure 0.36 to 0.56 of their charge, the Python runner
  highest.
- The reset no longer keeps uploads loaded. In process, the reseeded built-in verbs and any verb deployed after the
  reset are warmed by their deploys, so nothing is slower; under isolation the parent never warmed uploads. ADR-0047's
  "the content-addressed `InstancePre`/wasmtime compile caches" surviving becomes the runners and the disk cache
  surviving.
- ADR-0164's scheduler gains a second kind of item, which sits in several FIFOs at once.
- The registry scans for the shas a removal leaves unreferenced, on every insert-replace and removal path.
- A worker's cache can now evict within a large tree, which costs that tree disk opens.
- A process's loaded-component memory is the bound, plus the pinned runners, plus what running calls still hold after
  eviction: at most one copy of each component on a running stack while its `Weak` is kept. The operator's performance
  guide states this.
- Both backends answer the same: no reload is charged to a quota, a starved reload answers the same `503`, and a
  reload whose artifact is on disk takes no slot. Mem, Fs and PostgreSQL feed the registry the same way, so removal
  behaves the same on each; on a multi-node PostgreSQL host each node has its own cache and bound.

## Channel reach

- **HTTP API.** One new detail on an existing `400 invalid-component`, for a deploy charged above the ceiling; no new
  status or code. An evicted verb or hook pays a reload in latency, and with the artifact
  missing on disk can answer ADR-0164's existing busy `503`. The boot line and the new boot refusal are operator-side.
- **`restact mcp` bridge and `restact` CLI.** No change; they relay the answer as they do any `400` or `503`.
- **`plugins/` skills.** The host configuration cheat-sheet lists the new variable beside the compile-cache rows, and
  the SDK cheat-sheet's note on a refused deploy gains the new detail. No skill behaviour changes.

## Residual risk

1. **Entries held by running calls outlive their eviction.** Their memory stays until the frame returns. The weak map
   keeps it to one copy per sha. The held total is bounded by the frames running at once, which the instance pool or,
   on its on-demand fallback, the wasm permits bound, not by this bound. Past 1,024 held values, which only the
   on-demand fallback can reach, a second copy of a sha becomes possible.
2. **Several credentials hold several shares.** Four principal keys, or two and the anonymous key under auth, can hold
   all of the bound and push others to reloads. Issuing credentials is the operator's or the IdP's control.
3. **Reload opens are not charged.** A principal calling more than its share of its own verbs in rotation makes the host
   open and verify up to 64 MiB per call, costing CPU and disk bandwidth without fuel, bounded by the per-principal
   wasm cap. Each open also reads the sealed file into a transient buffer of up to 64 MiB, freed when the open returns.
4. **The disk compile cache has no runtime bound yet** (restactd#1406). Until it does, a full disk makes artifact
   writes fail and turns later reloads into compiles, which stay in the ring but are slow. Once its bound evicts, a
   deploy flood can push a victim's artifact off the disk, and the victim's next reload compiles, no later than its own
   ring turn.
5. **Ghost saturation** takes first-use priority away from new shas until the next reset or restart. Reaching it costs
   65,536 distinct compiles in the attacker's own ring turns, and the cost falls evenly: every first use waits for a
   ring turn. The weak map keeps working.
6. **A host with fewer than four active principals** can see one of them borrow most of the bound; the others take it
   back as soon as they load.
7. **The loader owns the charge.** A caller who loads a victim's public verb first, by a call or by a write that fires
   the victim's hook, holds that entry's charge and can evict it again with its own churn. With the disk cache off, the
   same holds when a shared reload runs in the caller's turn, so a caller that joins each reload of the verb and keeps
   its own queue short can keep the entry off the victim's account for as long as it keeps this up. Each cycle costs
   the victim one reload, served no later than its own ring turn, and costs the caller a call of the verb plus enough
   loads of its own to churn the entry out. With the disk cache on, keeping the charge means reloading before the
   victim calls, which spares the victim the reload. Anonymous callers under auth share one key and one queue.
8. **Heap the census does not count.** A Wasmtime upgrade's structural changes fail the build, the lock test or the
   strict decode, and an item past its coefficient's headroom fails the scaled charge test. What remains is a collection inside a type with private fields (D1 names them), a cost
   only full size shows, or a structure an upgrade adds to what the load builds beyond the decode. The charge test
   covers every field and every expansion at the upload cap on Wasmtime 51.0.2, and runs at full size again with each
   upgrade.
9. **The fit is for 64-bit glibc Linux.** Another allocator or architecture has twice the measured heap as headroom,
   and no measurement.
10. **A stored verb refused after a coefficient change.** The census version changes and every entry recompiles; a
    stored component whose new charge exceeds the ceiling answers ADR-0164's stored-component `500` at its next load
    until its owner deploys something smaller. Only a hostile shape or one within a few KiB of the ceiling can be in
    that position.
11. **A reload costs one blob read and hash per waiting caller** (restactd#1573), where ADR-0164's single-flight paid
    once per component. It is latency and CPU inside the per-invocation memory envelope, not a memory bound.
12. **An isolation parent that waited for a compile slot does not re-check the disk cache** (restactd#1577), so it can
    recompile an entry a worker has just written. A wasted compile, bounded by the compile slots; it predates this
    decision and matters more now that the parent's lazy path is the norm under isolation.

## References

- restactd#1393 (this decision); restactd#1386 and ADR-0164 (the compile child, the scheduler and the artifact cap);
  restactd#1406 (the disk cache's runtime bound); restactd#1398 (compile seconds per principal); restactd#1354 (the
  compiled-unit cap); restactd#1399.
- ADR-0022 item 8 (lazy compilation); ADR-0047 (operator clean reset); ADR-0119 (verified compile cache); ADR-0120
  (hooks fire in the parent under isolation).
- `host/src/wasm_exec/pre_cache.rs` (the policy), `host/src/wasm_exec/component_charge.rs` (the census, the charge and
  the bound's parsing), `host/src/wasm_exec.rs` (`pre_for_sha_linked`, the reset), `host/src/wasm_exec/deploy.rs`
  (`register_script_runtime`, the deploy's insert), `host/src/wasm_exec/lifecycle.rs`, `host/src/server/serve.rs`,
  `host/src/registry.rs`, `host/src/process_exec.rs`, `host/src/worker.rs`, `host/src/compile_cache/sched.rs` (the
  shared reload item), `host/src/compile_cache.rs` and `host/cwasm` (the sealed entry).
- `scripts/isolation-test.sh`, `scripts/lifecycle-test.sh`, `scripts/schedule-test.sh`,
  `scripts/compile-ceiling-test.sh`.
- `docs/configuration.md`, `docs/operate/performance.md`,
  `docs/architecture/subsystems/restact-execution-engine.md`.
- Wasmtime 51.0.2: `Component::image_range`, the copy-on-write memory images (`vm/cow.rs`), `ModuleInner::drop` and
  `purge_module`, `Component::from_parts`. `wasmtime-environ` 51.0.2: `component::ComponentArtifacts`,
  `obj::ELF_WASMTIME_INFO`, the inliner (`component/translate/inline.rs`, `component/dfg.rs`,
  `component/translate.rs`) and table initialization (`compile/module_environ.rs`). wasmparser 0.263's limits
  (`limits.rs`).

