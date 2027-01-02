---
status: accepted
amends: [31]
summary: >-
  Behind RESTACT_POLICY_INHERITANCE=1 (feature object-policy-inheritance), an object without its
  own $policy is governed by the nearest ancestor whose $policy carries inherit:true, absolutely;
  its create list, else write, gates creation below it, and descendant $policy writes need the
  anchor's owner. The matcher inherited in an own read list adds the readers from above. Verbs stay
  policy-blind.
---
# ADR-0062 — Prefix-inherited object policy: tree-governed authorization

- Feature tokens: `object-policy-inheritance`, `inherited-matcher`
- Env flag: `RESTACT_POLICY_INHERITANCE=1` (off by default)

## Context

Object policy was strictly **per-object** ([ADR-0031](0031-object-policy-inheritance-accessors.md)):
every enforcement site reads `object_policy_from_attrs` over the object's OWN stored attrs, filling
unset dimensions from the global defaults, never from a parent. A runtime-created object therefore
belongs to whoever wrote it, and only that principal decides about it. Verbs cannot set `$policy`
(`set-at` rejects `$`-names); only an authenticated client's own `PUT` may. This blocks shared
workspaces, where the owner of the workspace decides who reads, writes and deletes every page, block
and row.

Per-property **value** inheritance (ADR-0031 §2) is separate from `$policy` and does not help.

The need: "share a workspace" is **one** policy write on a workspace root that covers all present
and future descendants, and runtime-created objects need no policy write at all.

## Decision

Introduce **prefix inheritance** of object policy, gated by `RESTACT_POLICY_INHERITANCE=1` and
advertised as `object-policy-inheritance`. `$policy` gains an OPTIONAL boolean marker `inherit`.

### Fail-closed resolution (restact#205)

Resolution never turns "cannot tell" into "no restriction". An unparseable own `$policy`, and a
store error or malformed `$policy` on any record the rule-2 ancestor walk visits, resolve to
deny-all (empty `read`, `write`, `delete` and `publish`). They never fall back to the default, nor to
the default of `publish` ([ADR-0223](0223-who-may-publish-to-a-topic.md)).

The surfaces split by what a caller can still learn:

- `GET`, `PUT`/`PATCH`, `DELETE`, `?meta=policy`, `?meta=provenance`, SSE open, and the creation
  and governed-`$policy`-write gates answer `503` for a store fault (an own record that cannot be
  read, or an unresolvable governing policy), never the denial's `404`/`403` and never a `2xx`.
- Listing and query keep omitting a row whose governance cannot be resolved (`200`), as they
  already omit any row the caller cannot read.
- Value inheritance answers `503` when an ancestor it must read cannot be read. It never treats that
  ancestor as holding no value.

With the feature off there is no walk for a marked anchor. The walk for a handed-down `read` list
([ADR-0226](0226-new-objects-are-private.md)) fails closed in the same way.

Operator recovery. An object whose own `$policy` is unparseable (corruption or legacy data only,
since the data plane validates `$policy` on PUT) answers `503` to everyone, its owner included, on
the single-object surfaces; listing and query omit the row instead. `POST /admin/reown` moves
`$owner` and does not touch `$policy`, so it cannot repair the record. The operator repairs the
`$policy` value in place in the store (the object's state file under the filesystem data directory,
or the PostgreSQL row). Deleting the state file is not enough on the filesystem backend, which may
leave the `objects.log` index entry.

### Resolution (the single point every object-plane gate funnels through)

For an object at `path` with own attrs `A`, the **effective** policy is:

1. **Own policy wins.** If `A` holds `$policy`, it self-governs exactly as
   ADR-0031; `owner`/`prop:` matchers resolve against `A`'s own `$owner`/members. Inheritance is not
   consulted for an object that stated a policy, except for an `inherited` entry in its `read` list
   (below). (An unparseable own `$policy` is not a policy: see
   Fail-closed resolution above.)
2. **Else the nearest marked ancestor governs.** Walk strict ancestors nearest-first; the first
   whose stored `$policy` carries `inherit:true` supplies the WHOLE effective record. Its `owner`/
   `prop:` matchers resolve against the **anchor's** `$owner`/members. An **unmarked** ancestor
   policy governs only its own object and is skipped (the marker means "this policy governs my
   subtree"). Stopping at the nearest stored policy regardless of marker is rejected: it would make
   every pre-existing stored policy start governing descendants the moment the feature is enabled.
3. **Else the global default, with the `read` list a folder hands down**
   ([ADR-0226](0226-new-objects-are-private.md)). This is the only outcome when the feature is off.

Resolving `owner` against the anchor is load-bearing: a block first-written by editor bob
(`$owner=bob`) inside alice's workspace still answers to alice's `delete=[owner]` as alice.

### The `inherited` matcher (feature `inherited-matcher`)

An object with its own `$policy` takes nothing from above, so a document that one more person should read
would have to repeat its folder's list and would miss every later change to it. The matcher `inherited` in
the `read` list of an object's `$policy` adds the readers from above:
`{"$policy":{"read":["inherited","sub:guest"]}}`.

- **It stands for the policy that rule 2 would give the object if it stored none**, and admits exactly
  whom that anchor's `read` list admits. `owner` and `prop:` of that list resolve against the anchor, the
  object's other entries against the object. It only adds a reader.
- **The walk starts above the object**, so the object's own `inherit` marker changes nothing. When the
  `read` list of the anchor found holds `inherited` too, the walk goes on from above that anchor. It only
  goes up, so it ends, and a path has a bounded depth.
- **No marked anchor above: the readers a folder hands down, else nobody.** The folder is the one
  [ADR-0226](0226-new-objects-are-private.md) would find for the object if it stored no `$policy`. The matcher
  never stands for the default.
- **Cannot tell: refused.** A store error or a malformed `$policy` on a record the walk visits answers
  `503` to every caller, as for a governed object, whatever the other entries say.
- **Only `read`.** In `write`, in `delete`, in `create`, in a per-property ACL and in verb policy it is a `400`.
  The `write` and `create` lists decide who may create below an anchor and who may become an owner there, and a
  `delete` list decides who may remove data, so an object that wants either says whom.
- The object is otherwise governed by its own `$policy`: `?meta=policy` answers `source: "self"` and shows
  `inherited` as an entry, and writing that `$policy` needs the anchor's owner like any other below an
  anchor.
- It is no use-grant for a connector or a secret ([ADR-0094](0094-mediated-outbound-call.md)), a
  secret is not born with it ([ADR-0087](0087-secrets-backend-and-mediated-mount.md)), it keeps
  the anchor from being deleted ([ADR-0199](0199-deleting-a-governing-anchor.md)), and a change to an anchor
  it reads moves the replay floor of the object ([ADR-0158](0158-sse-replay-authorization-floor.md)).
- The token is always advertised. With `RESTACT_POLICY_INHERITANCE` off there is no marked anchor, and the
  matcher stands for the readers a folder hands down.

### Full governance (α)

An inherited policy governs descendants **absolutely**; a descendant's own `$owner` gets no
exemption of its own. An anchor can admit that owner with `creator` in `write` or `delete`
([ADR-0232](0232-create-right-below-a-folder.md)). Taking the word out ends that right.
**Revoke means revoke**: removing a subject from the root policy removes their access to
everything under it, including objects they authored, unless `creator` admits them. The rejected alternative (β, owner override:
an inherited policy never denies an object's own owner) breaks revocation and weakens the
workspace owner's authority.

### Creation gate (rule 5)

A first write that would **create** an object under a governing anchor MUST be admitted by the
anchor's `create` list, or by its `write` policy where it has none
([ADR-0232](0232-create-right-below-a-folder.md)), evaluated **before** first-writer-owns assigns
`$owner` (the creator still becomes `$owner` of the new object). Otherwise strangers could plant
objects inside a private tree. The denial is **absent-indistinguishable from the read side**: a writer
the anchor also denies READ gets 404; a writer who may read but not create gets a truthful 403. An
inherited `write` grant never confers ownership; ownership is fixed (ADR-0111). Extended by ADR-0085
(governed creation).

### Manage-tightening (Q3)

On a descendant under a governing anchor, a nested anchor included
([ADR-0200](0200-nested-anchor-policy-managed-by-anchor-above.md)), writing the descendant's own `$policy`
is a **manage** act (the `Action::Manage` spirit of ADR-0060): it requires the **anchor's
owner**, not mere `write` access. Otherwise any editor the anchor's `write` admits could write
a `$policy` on a child and make it world-readable. On an object that somebody else owns, the anchor's
owner names all three lists (ADR-0031). An **ungoverned** object's `$policy` is its own
owner's (ADR-0031, ADR-0111). An anchor's OWN `$policy` is manage-gated too (ADR-0064).

### Deleting a marked anchor

Deleting a marked anchor needs the authority a `$policy` write needs, and is refused `409`
`governing-anchor` while a stored descendant takes its policy, or an `inherited` entry of it, from it
([ADR-0199](0199-deleting-a-governing-anchor.md)). It records a replay tombstone, and is refused `503`
when it cannot ([ADR-0158](0158-sse-replay-authorization-floor.md)).

### R2 — verbs stay policy-blind

No caller-parity relaxation, no object-policy-write token, no WIT or js-runner change. Verbs remain
forbidden to write `$policy` at any tier (`set`/`set-at` reject `$`-names). All `$policy` writes
stay client-side authenticated `PUT`s, so workspace create/share are authenticated client flows,
and an agent sidecar, an ordinary HTTP caller, can `PUT` `$policy` with its bearer. (ADR-0099, proposed, would amend R2 on acceptance.)

### `?meta=policy` source

When enabled, `?meta=policy` gains an additive `source` member (`"self"`, `"default"`, or the
governing anchor's path) so governance is auditable; the manage gate for reading it follows the
effective write authority. The `raw=1` view is unchanged (the object's own record, surfacing the
`inherit` marker). With the feature off, `source` is omitted.

### Unchanged, explicitly

Declared per-property ACLs remain authoritative for declared members (ADR-0023/0031 layering), and
the **management plane** (verb definitions and policies, deploy/redeploy ACLs: ADR-0007/0032/0060)
is untouched. Inheritance applies to the **object plane only**: data-plane GET/PUT/DELETE, the
listing/query row filter, the SSE subscribe gate, and the object capability, i.e. the two shared
cores `object_read_allowed` and `check_object_write`.

## Retroactivity and the additive-only rule

A write to object A now changes enforcement on object B, the first feature where that is true.
Additivity is kept at three layers, honestly weaker at the third:

1. **Deployment gate.** Off by default; servers without the token behave exactly as before
   (ADR-0013).
2. **State gate.** Even when enabled, no existing stored `$policy` governs anything new: only a
   policy rewritten with the explicit `inherit:true` marker becomes an anchor. Enabling the flag
   flips zero existing objects.
3. **The residual.** Once a marked anchor exists, policy-less descendants, including existing
   objects owned by other principals under that prefix, change meaning. On an open
   first-writer-owns host this admits **prefix squatting** (claim an unowned prefix object, mark a
   policy, govern the existing subtree). Bounds: off by default; operators and apps should seed and
   own their top-level prefixes; `?meta=policy.source` makes governance auditable. There is no
   migration step.

### The `inherit` member on a host with the feature off

A write whose `$policy` carries `inherit: true` is refused `400` `invalid-input`, and nothing of it is
stored: whoever marks a folder would otherwise believe that its rule protects what is below. The detail
names `RESTACT_POLICY_INHERITANCE` and the form `["read"]` of [ADR-0226](0226-new-objects-are-private.md), which
needs no setting. A seed entry with the marker refuses boot with the same words. `inherit: false` states the
default and is always accepted.

An object can still hold the marker from a time when the feature was on. It then governs nothing, the objects
below have the default, and the owner can rewrite the `$policy` without it.

Any other member the host does not know is a `400` on write. The host stores `$policy` in one canonical form,
in which `inherit` is left out when it is false.

## Cost model

- The walk for a marked anchor runs only when the feature is enabled and the object's own `$policy` is unset or its
  `read` list holds `inherited`:
  O(path-depth) lock-free `get_attrs` lookups per gate evaluation (workspace trees are 3-5 deep).
  The listing/query row filter is the real cost; a per-request anchor memo is a viable optimization.
- Ancestor reads are lock-free snapshots (no store lock across the walk), preserving the
  deadlock-safety rule. A concurrently changing anchor is a benign point-in-time TOCTOU, the same
  kind as the single-object policy read.
- No WIT change, no js-runner change, no store migration, no wire-format change.

## Implementation

`ExecCtx::policy_inheritance` (read once from env, so the isolation worker resolves identically),
`nearest_marked_anchor` / `effective_object_policy` / `object_read_allowed` / `check_creation_gate` /
`authorize_policy_write`; every object-level gate routes through them. Coverage:
`scripts/cas-test.sh` (both backends, process isolation, flag-off leg).

## Channel reach

Object plane on every channel (HTTP data plane, listing/query, SSE subscribe, verb `object`
capability). Nothing on the management plane.

## Residual risk

Prefix squatting on open first-writer-owns hosts (above).

**A fault above an object can show that it exists.** While an ancestor's record cannot be read, or
its `$policy` is malformed, a stored object that takes its policy from above answers `503` to every
caller, as "Fail-closed resolution" requires. An empty path, and an object whose own `$policy`
refuses the caller, still answer `404`. A caller who may not read the object can therefore learn
that something is stored at that path, and nothing about its content, owner or policy. A verb's
`get` and `get-at` differ the other way round: an empty path below an ancestor that cannot be read
fails `unavailable`, and an object whose own `$policy` refuses the caller reads as no value. This is
accepted. Hiding it would take an ancestor walk on every refusal, up to one store read per level on
an ordinary `404`, and answering `404` would tell rightful readers that their object is gone. The
difference ends when the record is repaired or the store answers again.

## References

ADR-0013, ADR-0023, ADR-0031, ADR-0060, ADR-0064, ADR-0085, ADR-0099, ADR-0111.
