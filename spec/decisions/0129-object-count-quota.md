---
status: accepted
amends: [28, 44, 118]
summary: >-
  RESTACT_QUOTA_OBJECTS caps the stored objects a principal owns (unset or off: no cap; a number
  sets it; anything else refuses boot). Each store keeps an exact per-owner count in the lock or
  transaction of the write it derives from, and a creation over the cap is refused with 429 quota.
  The object's $owner is charged, in runs_as=owner frames too. Not advertised.
---
# ADR-0129 — Per-principal object-count quota (restact#391)

Amended by [ADR-0152](0152-residency-storage-quota.md): the per-owner tally gains a bytes dimension.

Amended by [ADR-0189](0189-remove-auto-create-binding.md): a deploy never creates an object, so the "auto-create at deploy" creation site and D4's deploy case no longer apply.

Accepted 2026-10-27. Driven by restact#391. The scope: an
object count, one environment variable, checked when an object is created, shipped before the
open-source release; the byte ledger (restact#183) comes after the release. The design decisions:
the count follows `$owner`, in `runs_as=owner` frames too (D1), and the cap is off by default
(D6). Not implemented.

Amends [ADR-0044](0044-runs-as-owner.md) §4 ("billing does not switch"): fuel and calls stay the
real caller's, but an object created in a `runs_as=owner` frame counts against the verb's owner
(D1). Also amends [ADR-0118](0118-ancestor-claims-and-verb-shadowing.md) (the admission function runs the
count check before the ancestry probe, D4) and [ADR-0028](0028-object-collection-listing.md) (the
filesystem index is rewritten under a cross-process lock, D2).

No standard change. The refusal is the registered `429 quota` (D5), a guest already receives the
code `quota` through the existing `invocation-error` record, and nothing is advertised (D7). The
draft, the registries, `wit/` and the x-restact schema are unchanged. No feature token.

## Context

Nothing bounds how many objects one principal creates. An object's attributes are capped at 1 MiB,
`RESTACT_QUOTA_CALLS` bounds invocations only when an operator sets it, and
`RESTACT_QUOTA_STORAGE_BYTES` counts blob bytes only, in memory, per node. Any principal can grow
the store without limit, and so can the anonymous one, on an open host or through a public
run-as-caller action on an authenticated host. Two ADR-0118 residuals grow with the same number:
H3 (a planted descendant blocks its ancestor's creation) and H4b (the probe's latency grows with
the creator's own rows; K = 10,000 rows bounds one probe). The cap bounds both once an operator
sets it.

Objects are created at these sites, each of which already calls `ExecCtx::admit_creation` under the
object's write lock after its authorization gates:

- the shared write core: a data-plane `PUT`, the verb tier's `set-at`, `set-at-if` and bound `set`,
  native verbs (which call the same `set_at`), and auto-create at deploy;
- the binary-value write and the secrets-mount value write;
- a verb invocation's commit, per key or as one atomic batch, which runs admission again as the
  race backstop for the check made at the call.

## Decisions

### D1. The object's owner is charged

A principal's count is the number of stored objects whose `$owner` is its label. A creation is
charged to the `$owner` it stamps, which is the principal of the frame that creates it:

| Created by | Charged to |
|---|---|
| a data-plane `PUT`, binary or secrets-mount value included | the caller |
| a run-as-caller verb or a native verb | the caller |
| a delegated token | its subject (the user), not the actor |
| a `runs_as=owner` frame | the verb's owner |
| a lifecycle hook, a schedule or a subscription | the registrant |
| auto-create at deploy | the deployer |
| an anonymous caller | the one shared `anonymous` principal |

The charge can't be aimed at someone else. Ownership is fixed ([ADR-0111](0111-ownership-is-fixed-admin-reown.md)):
`$owner` is stamped from the frame's principal on create, and an incoming `$owner` is accepted only
as a no-op restatement of the current owner. A row with no `$owner` is not counted. The host's
internal rows (`@shared/…`, `@events`) carry none, and a test pins that.

**runs_as=owner.** ADR-0044 keeps billing with the real caller so that calling a public
runs-as-owner verb in a loop can't drain its owner's quota. That stays true for fuel and calls,
which are spent and gone. An object is different: it is a level the owner holds, and the owner can
read it, change it and delete it. Charging the caller would fill the caller's count with objects
the caller can never delete, and would need a second, hidden attribution on every row. The count
therefore follows `$owner`, the way hooks already charge their registrant
([ADR-0039](0039-lifecycle-hooks-and-events.md)). The cost is that callers of a public
runs-as-owner verb that creates objects can fill its owner's count. The owner chose the flag, the
execute policy and code that creates per call, and can delete what it created.

**Anonymous.** Every anonymous creator shares one count, keyed `anonymous` as the other quotas key
it. That bounds anonymous growth across the host, H3's anonymous planting included. One anonymous
creator can use up the count for all the others. A host that needs anonymous creation at scale
requires authentication, or creates through a runs-as-owner verb.

**No operator exemption.** No quota exempts the operator today, and the ancestor-claim operator
signal (ADR-0118) does not extend to the count. Bulk seeding raises the cap or turns it off. An
operator's reown, over HTTP or `restactd reown`, is never refused by the count (D2): it moves
objects, it doesn't create them.

### D2. The store keeps an exact count, derived from each write

Each store maintains `count(owner)` itself, from the row it replaces and the row it writes, inside
the lock or transaction of that write:

- a write that gives a row an owner it lacked (a new row, or a stored row without one) adds 1 to
  that owner;
- a write that changes the owner (only reown does this) moves 1 from the old owner to the new one;
- a delete subtracts 1 from the deleted row's owner, whoever deletes it;
- a write that keeps the owner changes nothing.

Callers don't declare creations. Every write path keeps the count right, including later ones and
test seeds, so a site that forgets something can't undercount.

The cap is a store setting (none, or a number) fixed when the store opens. A write that would take
an owner's count above the cap writes nothing and fails with a typed refusal, which every caller
maps to `429 quota` (D5). A caller that misses the mapping reports a store fault, and still nothing
is written. The one write that ignores the cap is the owner move made by reown, which may leave the
new owner above the cap; that owner's next creation is refused until it is below. Lowering the cap
below an owner's count refuses only further creations.

A batch (the atomic commit, [ADR-0046](0046-atomic-invocation-consistency.md)) is checked whole
before any row is written: creations are summed per owner, and the batch is refused if any owner
would go over. A count refusal never leaves part of a batch written, on any store.

**Memory store.** The counts live under the mutex that guards the rows. A memory store starts
empty, so it has nothing to rebuild.

**Filesystem store.** The counts are a file in the data directory, guarded by a new lock file,
`locks/object-index.lock`: an exclusive `flock` on a fresh descriptor per acquisition, as
[ADR-0072](0072-cross-process-write-coordination.md) does for stripes, so the parent and its
workers serialize on it. The rules:

- `put_attrs` reads the row's current state file to learn the old owner. That is one extra read per
  write. The writer holds the object's stripe lock, so the row can't change in between.
- A write that changes a count takes the lock, reads the counts, checks the cap, writes the counts,
  writes the state file and updates `objects.json`, in that order. A failed state write credits the
  count back before the lock is released. A write that changes no count takes the lock only when it
  must update `objects.json`.
- A delete removes the state file, then takes the lock and credits the owner.
- The lock is innermost: taken after the stripe locks, and nothing else is taken while it is held.
- Every read-modify-write of `objects.json` happens under this lock, which closes the
  cross-process interleave described in restact#230. Its rebuild and crash-gap items stay open.

A crash, or a worker killed between the two steps, leaves an overcount and never an undercount. The
parent repairs it at every boot. While it holds the data-directory lock
([ADR-0125](0125-data-directory-lock-checkpoint-restore.md) D1), and before it serves, it recounts
by reading `$owner` from every state file. It does not use `objects.json`, which can miss a row.
Workers and the offline commands never recount. The counts file is derived: a checkpoint may carry
it, and the next boot rewrites it either way.

**PostgreSQL store.** A table `object_counts(owner text primary key, n bigint not null check
(n >= 0))`, created by the next migration, which also fills it from the rows already stored. Each
write reads the old owner in the same statement or transaction as its upsert. A creation increments
through a conditional upsert that succeeds only while `n + k <= cap`, and the row is written only
if the increment succeeded. A delete returns the deleted row's owner and decrements in the same
statement. A batch runs in its existing transaction and touches counts rows in ascending owner
order. The reset's `TRUNCATE` includes the table. Every node shares it, so the count is exact
across nodes with no work at boot.

Illustrative only, not the implementation: a creation of `k` rows for `$1` under cap `$3`, where no
returned row means refused.

```sql
INSERT INTO object_counts (owner, n) SELECT $1, $2 WHERE $2 <= $3
ON CONFLICT (owner) DO UPDATE SET n = object_counts.n + $2
  WHERE object_counts.n + $2 <= $3
RETURNING n;
```

The counts are kept whether or not a cap is set, so every store does the same work in every
configuration and turning the cap on later needs no rebuild.

### D3. The lock that covers two creates at the cap

Two creates by one principal at different paths take different stripe locks, so the object lock
can't order them. The count's own lock does: the memory store's mutex, the filesystem
`object-index.lock` (across the parent and its workers), and on PostgreSQL the row lock on that
owner's `object_counts` row. Two first creations by a new owner serialize on the primary key, and
the second takes the `ON CONFLICT` branch, which checks the cap against the committed count. With
the owner at `cap - 1`, one create commits and the other is refused.

### D4. Where the check runs

A creating site checks, in order: authorization, preconditions, the connector birth rule, the size
limit, the count, the ancestry probe, then the store write.

- **The advisory check.** The count check before the store write is a cheap read of the owner's
  count, made only when a cap is set. It runs inside `admit_creation`, the admission function every creating site already calls,
  ahead of that function's early return when the ancestry guard is off, so no site can run one
  without the other. Because it runs before the probe, a caller at its cap can't drive the probe's
  K-row scan (H4b). The store's conditional write is the authoritative check and catches a race the
  advisory read lost.
- **Verb frames.** At a `set-at` or bound `set` call the advisory check also counts the
  invocation's pending creations for that owner, and the guest gets the code `quota` at the call.
  At commit, a count refusal is handled like an ancestor-claim refusal there: the invocation's
  writes are discarded and the caller receives `429 quota`, in atomic and non-atomic mode alike.
  The commit returns an error today only for an ancestor claim; this is the second case.
  A lifecycle hook fired inside an invocation is checked against the same pending creations, for
  the owner it runs as, and what it stores or deletes counts for the calls that follow.
- **Hidden objects.** A write to a stored object the caller may not read gets the answer the same
  write would get at an empty path. The count is part of that answer: `429` at the cap, the
  existing `404` below it. Otherwise `429` against `404` at the cap would tell a caller whether an
  object it can't read exists.
- **Secrets mount.** The count is checked before the backend value is written. A refusal at the
  store write takes the same path as a failed reference write (restact#592), so no backend value is
  left without its reference.
- **Deploy with auto-create.** The deploy is refused `429 quota` and stores nothing. A deploy that
  fails after creating its object discards it, which credits the count.

### D5. The refusal

`429` with the registered code `quota` ("per-tenant quota or rate exceeded"), which the draft
already uses for a per-subject cap on live grants. There is no `Retry-After`: the count is a level,
and waiting doesn't lower it, as with the storage quota. The `detail` follows the storage quota's
wording: the object quota is exhausted, objects don't expire with time, and deleting objects frees
budget. Internally it is a `QuotaHit` with the dimension `objects`. In a verb frame the guest sees
an `invocation-error` with the code `quota`.

### D6. Configuration

`RESTACT_QUOTA_OBJECTS`:

- unset, or set to the empty string: no cap;
- `off`: no cap, stated explicitly;
- a whole number: that cap (`0` is a cap of zero, so no principal can create an object);
- anything else, a negative number or a unit suffix included: the host refuses to start and names
  the variable.

Off by default, like every other quota variable: an operator opts
in to each quota. The counts are kept either way (D2), so turning the cap on later needs no rebuild
and takes effect at the next start. A host that serves untrusted callers should set it; the
documentation suggests 10000 as a starting point. That is K, the ancestry probe's bound, so one
principal's rows stay within what a probe already budgets for, and with the 1 MiB attribute cap it
bounds one principal's attribute bytes at about 10 GiB.

The other quota variables read a bad value as unlimited. This one refuses to start instead, so a
typo can't leave a host the operator meant to cap without one; `RESTACT_SOURCE_VALIDATE_WALL_MS`
([ADR-0123](0123-source-validation-budget.md)) does the same. The parent resolves the value once
and hands it to each worker explicitly (`off` or the number), the way it hands over the ancestry
guard, and a worker started without it refuses to start. The boot posture line gains
`objects=<n|off>` and prints, as now, only when some quota is set.

### D7. Discovery

Not advertised, like fuel, calls, storage and egress. A client sees only the registered
`429 quota`, which it already handles. Advertising the cap would need a feature token in the
restact-specs registry or a new limits member, and the matching x-restact schema change, for a
number a client can't use beyond the 429. So there is no feature token and no conformance check;
the host tests and `scripts/quota-test.sh` cover the behaviour.

## Threat model

An attacker who controls a verb, an object value or a request can create objects only as the
principal of its frame: itself, or the owner of a runs-as-owner verb or hook registration that
opted in. It can't move the charge to a victim (D1), and the check only refuses; it grants nothing.
It can exhaust its own count, the shared anonymous count, or an opted-in owner's count through that
owner's public verb, and the owner recovers by deleting. A caller of a runs-as-owner verb learns
one bit, whether the owner's count is full. The check runs after the authorization gates, so an
unauthorized caller learns nothing from it. It runs before the ancestry probe, so it adds no
ancestry oracle and caps the probe's amplification. Hidden objects answer as empty paths do (D4).
The only write that ignores the cap is the operator's reown. All of this holds once a cap is set;
on a host without one, object creation stays unbounded (R8).

## Alternatives considered

- **`COUNT(*)` at create time, no stored counter.** On PostgreSQL it needs an expression index on
  `$owner` and is still racy: two creates at `cap - 1` on different paths both read `cap - 1`
  unless a per-owner lock is added, which is D3's lock without D2's exactness. The filesystem store
  has no owner index, so each create would read every state file. Rejected.
- **Creating sites declare births to the store.** It avoids the filesystem store's extra read and
  the heavier PostgreSQL statement, but a site that forgets or misclassifies a write undercounts
  without a trace, and reown, or any write that stamps an owner on a stored ownerless row, would
  need its own declaration.
  Rejected for D2's derivation.
- **A check at each creating site only, with no cap in the store.** A site that misses the check is
  a bypass, and the race needs the store's lock anyway. Kept only as the advisory step (D4).
- **Charge the real caller under runs_as=owner (ADR-0044 as written).** Every row would need a
  hidden "charged to" attribute, a new reserved property and so a standard change. The charged
  caller couldn't delete the objects that fill its count, so a verb owner could fill its callers'
  counts. Rejected; D1 amends ADR-0044 instead.
- **No cap for anonymous creators, or a count per client address.** The first leaves #391 open on
  the hosts with the least protection. The second needs a client identity the host lacks behind a
  proxy. Rejected.
- **Exempt the operator, as the ancestor-claim signal does.** It widens what the operator's
  everyday bearer can do, and no other quota does it. Rejected.
- **A new error code or problem type.** A standard change, and `quota` already covers a per-tenant
  quota. Rejected.
- **Advertise the cap.** A registry and schema change for no client behaviour (D7). Rejected.
- **On by default at 10,000 (K).** It would bound every unconfigured host, the open development
  host included, with no operator action. Rejected: off
  matches the other quotas, where the operator opts in. The cost is R8.
- **Suggesting 1,000 as the starting value.** Tight for an ordinary application that keeps a row
  per item per user, and with no link to K. Rejected.
- **Filesystem: recount only after an unclean shutdown.** Every crash and kill path would have to
  leave a reliable marker; the recount at every boot needs none. Rejected for now, at the cost of
  one read per object at boot.
- **Filesystem: an in-memory counter.** Workers are separate processes and would each see a
  different count. Rejected.
- **Keep counts only while a cap is set.** Turning the cap on would then need a rebuild, and the
  stores would behave differently by configuration. Rejected.
- **Wait for the byte ledger (restact#183).** Ruled out by the 2026-10-27 scope.

## Consequences

- Every store write maintains the count. The filesystem store adds one state-file read per write
  and a lock plus a counts-file write per creation or delete. PostgreSQL's write becomes one larger
  statement. The memory store's cost is negligible.
- A filesystem boot reads every state file once. ADR-0118's measurement of a comparable scan was
  342 ms per 10,000 rows.
- An owner's creations and deletes serialize on the count lock: on PostgreSQL a hot row for a busy
  owner, `anonymous` above all; on the filesystem one lock for the whole host.
- The `Store` trait gains a count read, the owner move used by reown, and the filesystem recount.
  None has a default, so every store and test wrapper must implement them, as with
  `probe_foreign_descendant`.
- A new PostgreSQL migration.
- An unconfigured host has no cap but still keeps the counts, and pays their cost.
- The boot posture line gains `objects=`, so the log pins that count it change.
- The object count is exact on every store, which the storage-bytes quota is not. The two stay
  separate until restact#183.

## Channel reach

- **HTTP API.** A creating write can answer `429 quota`: a data-plane `PUT` (binary and
  secrets-mount values included), an action whose verb creates, and a deploy that auto-creates its
  object. No route, header or discovery member changes.
- **restact-mcp bridge.** No change. It passes a problem response through as a tool error with its
  status and code (`mcp/src/problem.rs`). The host's own `/mcp` facet goes through the same
  executor and answers the same way.
- **plugins/.** `restact-http-basics/references/error-codes.md` (the 429 line names object count),
  `restact-data-plane/references/objects.md` (a create can be refused for quota), and
  `restact-host-config-deploy` (`SKILL.md`, `references/config-cheatsheet.md`,
  `references/docker-postgres.md`) for the variable and its default. Then `make plugins-sync` and
  `make plugins-check`.
- **Downstream.** An embedder sees no change until it sets `RESTACT_QUOTA_OBJECTS`.

## Testing

Store tests on memory, filesystem and PostgreSQL: creation, update, delete credit, ownerless and
internal rows, the cap, whole-batch refusal, the owner move, the race at `cap - 1` (filesystem with
two store handles on one directory; PostgreSQL with two connections), and the filesystem recount
after a tampered or missing counts file. Host tests on both executor backends for every creating
site, the charged principal per row of D1's table, the hidden-object answer, the order against the
ancestry probe, the configuration values, and the worker hand-over. `scripts/quota-test.sh` gains
an objects leg on both backends, including a restart on the same data directory.

## Residual risk

- **R1, filesystem overcount.** A crash, or a worker killed during its commit, overcounts the owner
  of the rows it was writing until the next boot. The deadline margin given to workers normally
  lets a commit finish before the kill.
- **R2, edits outside the host.** A hand edit to `object_attrs` bypasses the counter on
  PostgreSQL; the documented recount query repairs it. On the filesystem the next boot does.
- **R3, the shared anonymous count.** One anonymous creator can exhaust it for every anonymous
  creator, through public run-as-caller actions too.
- **R4, opted-in owners.** Callers of a public runs-as-owner verb, or the triggers of a hook, can
  fill the owner's count with real objects, which the owner deletes.
- **R5, other state.** Verb definitions, registrations, schedules, subscriptions, grants and blob
  bytes are not objects and are not counted here; restact#183 covers bytes.
- **R6, many identities.** A per-principal cap doesn't bound one person holding many principals,
  for example through open sign-up at an identity provider.
- **R7, mismatched nodes.** Each PostgreSQL node enforces its own configured cap against the shared
  count. Nodes should share one value; nothing checks that they do.
- **R8, off by default.** A host whose operator never sets the variable has no object bound, and
  H3 and H4b stay as ADR-0118 left them there. The configuration guide and the production
  checklist tell operators of hosts with untrusted callers to set it.

## Implementation plan

1. Tests first for the store layer (memory, filesystem, PostgreSQL), then the store layer: the
   derived count, the cap and its typed refusal, the batch check, the owner move, the filesystem
   lock, counts file and boot recount, the migration, the reset.
2. Tests first for the host, then the wiring: the variable and its boot refusal, the worker
   hand-over, the advisory check in `admit_creation`, the `quota` mapping at every site, the commit
   refusal, the hidden-object answer, reown's owner move, the posture line.
3. Documentation: `docs/configuration.md` (the quota table, the security notes, the production
   checklist, each suggesting 10000 for a host with untrusted callers), the plugin cheat-sheets,
   the changelog.

Each step is reviewed before the next. The secrets-mount ordering in D4 lands with or after
restact#592.

## Implementation notes (2026-10-27)

The code settled four points the decisions left open.

- The count is judged before the ancestor probe, so a refused creation costs no ancestry reads.
- A lifecycle hook's write at the registrant's cap gets the guest `quota` code, while the write that
  triggered the hook stands.
- Non-atomic and atomic invocation frames both count their staged creations against the cap.
- The cap is carried by the store (`Store::object_cap`), so every path that reaches the store,
  including isolation workers, sees the same value.

## References

- restact#391 (this ADR), restact#183 (byte ledger), restact#230 (filesystem index), restact#592
  (secrets-mount commit).
- ADR-0028, ADR-0039, ADR-0044, ADR-0046, ADR-0047 (reset), ADR-0050 (PostgreSQL), ADR-0057
  (windowed and storage quotas), ADR-0072, ADR-0111, ADR-0118 (H3, H4b, K), ADR-0123, ADR-0125.
- The draft's Errors section (`quota`, 429) and its rule that a server may apply per-tenant quotas.
- `host/src/quota.rs`, `host/src/store.rs`, `host/src/pg/store.rs`,
  `host/src/wasm_exec/ancestry.rs`, `host/src/wasm_exec/data.rs`, `host/src/wasm_exec.rs`,
  `host/src/process_exec.rs`, `host/src/reown.rs` (`move_object_owner`, the one owner write both
  reown doors share), `host/src/admin_reown.rs`.
