---
status: accepted
amends: [50, 60, 108, 111]
summary: >-
  On PostgreSQL every verb management write takes a cluster-wide advisory lock on its canonical
  (pattern, verb) key, in the same call as the coupled object anchor, and re-reads that key's
  committed deployment row before its gates run. Create-only and If-Match then hold across nodes. A
  stored verb this node cannot load refuses the write with 503, except a repair of lost code by its
  owner or an operator. No token, migration, WIT, schema or draft change.
---
# ADR-0155 — Verb management writes are serialized across PostgreSQL nodes

Accepted 2026-11-05. An amendment of ADR-0050, ADR-0060, ADR-0108 and ADR-0111, not a contradiction of any of them.
Implemented by restact#1176 and its follow-ups (#1167, #1168, #1169, #1177). Feature token: none. Driven by:
restact#204. No `wit/` change. ADR-0108 D11 carries the same design
in running text; this record is the decision and its rationale.

## Context

ADR-0108 D11 runs every management write to a verb inside one critical section. A process mutex with gates that
read the node-local registry is not enough for it: on PostgreSQL that registry converges only eventually
(ADR-0050). On a node that has not yet loaded a peer's change, a fresh-looking key would skip the ADR-0060
replacement gate (a verb hijack), a re-upload would re-persist a policy the owner had narrowed elsewhere, a
policy or property write would resurrect a verb deleted elsewhere or undo a reown, a stale `If-Match` would pass,
and two nodes could each answer 201 to a create-only deploy. The draft requires the create-only check and
creation to be one atomic step, and forbids a replacement from changing a verb's owner or, without
manage, its policy.

ADR-0060 called the replacement race harmless ("no privilege is gained by the race, so no new locking").
That holds in one process. Across PostgreSQL nodes a stale check grants privilege, so the premise is false
there. ADR-0060's D1 to D3 are unchanged.

## Decisions

- **D1 — One cluster lock per verb key.** `verb_section` (`host/src/management.rs`) is the single entry
  point for every verb write. When the coordinator reports `spans_nodes()` (PostgreSQL only) it adds the key
  `verb:<canonical (pattern, verb)>` to any caller-held keys (the ADR-0030 object anchor under a coupled
  binding, and `props:<object pattern>` for `PUT …:verb/props`) and takes them all in one
  `Coordinator::with_locks` call. The PostgreSQL coordinator hashes each key with `hashtextextended` and
  acquires them in sorted order on one lock-pool connection, so the anchor is not necessarily first; the
  total order is what prevents deadlock against the object paths and a strict-mode delete of the anchor.
  The in-process `verb_key` mutex is then taken inside. A single-node host adds no cluster lock and no
  store read. The `props` lock is one per number of path segments ([ADR-0220](0220-property-rules-of-two-owners-add-up.md)).
- **D2 — The held key is re-read inside the lock.** After the locks are held, `Executor::refresh_held`
  reads the route's committed deployment row and applies it unconditionally (an absent row removes the
  entry). It takes no registry reconcile mutex, so a management write never waits on a resync while it
  holds a cluster lock; the lock guarantees no writer changes that row meanwhile. The gates (replacement,
  create-only, `If-Match`) and the write then decide on committed state. Reown passes no executor: it
  reads each record from the store itself inside the section.
- **D3 — Instance-path writes resolve their definition from the store.** A write at a concrete path of a
  wildcard verb calls `refresh_definitions` before any lock, since it may wait on the reconcile mutex. It
  first reads the exact key; if that is absent it refreshes every stored definition that could resolve
  the path. If the exact key was stored but is gone once the lock is held (a peer deleted it), the
  fallback definition was not re-read under the lock, so the write answers `503` and stores nothing.
- **D4 — Reads fail closed.** A store or blob read error, a lock that cannot be taken within
  `RESTACT_PG_OP_TIMEOUT_MS`, or a stored row this node cannot load makes the write answer
  `503 unavailable` and write nothing. One write is let through: when the row's code is missing or damaged,
  the verb's owner may replace the code, roll it back or delete the verb, and an operator may delete a
  root-scope verb. The caller is judged from the stored row; the node then fences it (ADR-0016) and every
  other gate still runs. A redeploy does not repair the shared runner of a script verb: a node checks the
  stored copy of its own runner when it starts, and stores it again if that copy is missing or damaged.
  The unloadable case says an operator must repair it, since a retry
  cannot clear it. A failed read or lock carries `Retry-After: 1`; the
  unloadable case does not. Convergence is unchanged: the deployment LISTEN handler
  keeps the local entry for a row it cannot load and logs a skip warning (ADR-0050), and `reload_all`
  fences a row whose code it cannot read (ADR-0016).
  Only a management write refuses on it, so it is never judged on a stale loadable entry whose stored
  row is unloadable. Reads and invocation stay eventually consistent.
- **D5 — Coverage.** `POST /act/modules` (plain and create-only), `PUT …/code|policy|props`,
  `DELETE …/code`, `POST …/rollback`, and each verb moved by reown. Reown takes the coupled anchor lock
  (`lock_anchors`) around each verb, as a deploy does, both online (`/admin/reown`) and offline
  (`restactd reown`).

## Alternatives considered

A version column with compare-and-swap writes: a migration, a Store trait change on every backend, version
threading through every write path and a retry loop, and it still needs D2's fresh read to stop the
hijack. Withholding `verb-conditional-requests` on PostgreSQL: fixes none of the replacement violations and
makes discovery depend on the backend. A read-through without a lock: leaves the race between two nodes
that both see a key as absent.

## Consequences

- ADR-0108 D11's section spans nodes; `verb-conditional-requests` stays advertised and create-only is
  atomic cluster-wide. ADR-0060's replacement race grants no privilege on any backend. ADR-0111's peer
  `set_policy` undo is closed and its concurrent-deploy exclusion spans nodes.
- Each PostgreSQL management write holds one lock-pool connection and costs one indexed read under the lock. A
  mutating `:verb/*` write adds the exact-key read before the lock and, when that key is absent, the definition scan
  (which an authenticated caller can trigger before authorization).
  `RESTACT_PG_LOCK_POOL_SIZE` bounds object and management writes together.
- Mem, Fs and the file-lock coordinator keep their code path; their `spans_nodes` is false.
- Every node of a cluster must run the same `RESTACT_OBJECT_BINDING`, native verb set and binary, since
  the lock keys and the coupled anchor are derived from them.

## Channel reach

Host-side and channel-neutral. The HTTP API carries it directly; the `restact mcp` bridge and the plugin
scripts are HTTP callers and inherit it (a 503 surfaces as a tool error). No WIT, guest or discovery change.

## Residual risk

Authorization on reads, discovery and invocation on a peer stays eventually consistent. A definition a
peer creates during the lock wait is not seen. Advisory-lock sections carry no fencing, so a connection
that dies mid-write releases its locks before the write ends, as for ADR-0050's object locks.

## Tests

`host/src/tests/verb_section_pg_tests.rs` (`pg_vcr_*`), `host/src/tests/multi_node_mem_tests.rs`, and
`scripts/postgres-test.sh` Phase D (create-only and policy races across two nodes) and Phase T (a stale
node's write decided on the stored row).

## References

ADR-0030, ADR-0050, ADR-0060, ADR-0108, ADR-0111; restact#204, #1167, #1168, #1169, #1177; draft §Verb
declaration (Replacement), §Conditional verb management.
