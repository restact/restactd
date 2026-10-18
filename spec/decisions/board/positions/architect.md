# Architecture Expert — position (Phase 1)

## Verdict summary

The decomposition is right. The guard sits in the engine's creating-write core, which the data plane
and the verb tier share. The probe is one `Store` primitive. Dispatch is untouched (D6). D8 is a
change to the single `most_specific` helper that already serves verb, accessor, hook and
declared-property resolution. Nothing grows a second kernel. Six problems need fixing before
adoption, all satisfiable:
1. D1 states a weaker invariant than the guard enforces, and Q1(a') contradicts it.
2. The guard's on/off switch would be re-derived wrongly in the isolation worker (it fails open on
   the process backend).
3. D5 keys the token on `object-binding`, which this host advertises on every host.
4. The operator exemption uses the weaker of the host's two operator matchers and cannot see
   delegation.
5. The PostgreSQL probe compares under the database collation, not byte order.
6. Sealing (D10) can be bypassed through accessor name preference, and under `implicit` it lets
   anyone take over a verb name.

I vote approve-with-conditions on the ADR and object to no motion.

## Proponent case

- **The creation seam is the only seam where consent can be decided from current state alone.**
  A bind-time guard (refuse to deploy on X when foreign objects exist under X) would kill class
  evolution: `notes`'s owner could never add a validator after users write `notes/*`. It could only
  be rescued with per-object creation history (`$provenance` has one-second, wall-clock resolution,
  `provenance.rs:34-36`). A dispatch-time check (Q2) costs a read per request and breaks
  collection validators (ADR-0031/0037). At creation, "no foreign object exists below X" is a fact
  about the present state that one ordered-index seek answers. That is the right kind of rule: a
  state invariant, with no history and no per-request cost.
- **One rule covers every consumer.** Verbs, accessors and hooks need their concrete ancestor to
  exist under a coupled mode (`management.rs:343-392`). Declarations ride on verbs. Anchors are
  `$policy` on an existing object. I checked for a consumer the Context table misses. Budget roots
  are not one: they use explicit paths and owner equality with no ancestor walk
  (`budget.rs:243-266`). So "every consumer needs the prefix to exist" (ADR:84-86) holds.
- **The layering is clean.** The guard goes in the engine (`write_object_props_pre` and the
  verb-tier commit paths), so the in-process and isolation backends and all three stores share one
  rule. D8 is a single-function change (`registry.rs:601-612`), and it repairs a live violation of a
  MUST that is already in the draft (F11). Phase 2 sealing is correctly kept apart from phase 1.
- **It holds up over two years.** The descendant probe is the primitive a later "parent must exist" /
  `create`-authority model (H2, M12) also needs (refusing to delete a populated parent, auditing).
  The guard and a parent-authority rule complement each other: one stops insertion above an object,
  the other stops insertion below one. Neither makes the other redundant.

## Adversarial case

- **The stated invariant is not the enforced one.** "The owner set never grows" (ADR:81-85) would
  allow the fast path Q1(a') rejects. The ADR reaches the right rule by an argument it does not
  write down. Invariants that live only in reviewers' heads are what later "optimizations" break
  (F1).
- **The ADR names a single creation predicate where the code has two**, and it puts the guard ahead
  of part of write authorization while claiming the opposite (F2, F3).
- **The guard's on/off switch is a server-process concept** (the binding mode is resolved "server
  process only"). Verb-tier creates run in the isolation worker, which cannot see the JWT secret.
  A plain implementation fails open on one backend only (F4). That is exactly the backend asymmetry
  this host has spent many ADRs removing.
- **Discovery and the operator exemption are keyed to the wrong existing artifacts.** One is a
  feature token the host advertises on every host. The other is an operator matcher that accepts
  `public` and roles. Both turn an apparently local rule into something that is off, or that lies,
  in common configurations (F5, F6).
- **"Byte range on the existing pattern index" is wrong twice on PostgreSQL**: the operators do not
  use that index, and under the default collation they are not byte order. The three stores would
  disagree on what "below X" means (F7).
- **The guard makes DELETE of a populated ancestor irreversible.** Without the operator, its owner
  can never recreate it, and its owner's wildcard verbs keep running but can no longer be managed
  (F9). The ADR does not record this.
- **Sealing as written gives class owners a promise accessor dispatch does not keep.** Under
  `implicit` it becomes a way to take over a verb name host-wide (F12).

## Findings

**F1 — The stated invariant is weaker than the rule, and Q1(a') contradicts it.** D1 says "the set
of principals who own an ancestor of an existing object never grows" (ADR:81-85). Take P owning
`ws` and Q owning `ws/1/pages/c1`. P is already in that set, so P creating `ws/1/pages` does not grow
it. The (a') fast path therefore preserves the stated invariant, yet the ADR correctly rejects it
(ADR:233-236). The rejection is sound only under a stronger invariant: *once an object O exists, a
new ancestor of O may be created only by O's owner (or the operator)*. That fixes the ancestor
chain, not just the owner set. The chain is what matters, because resolution walks deepest-first
(`registry.rs:220-235`). The (a') argument also does not need D8: under today's literal counting,
P's `ws/1/pages/{id}` (3 literals) already outranks Q's `ws/1/{id}/{id}` (2).

**F2 — Two creation predicates; D2 must name one.** `write_object_props_pre` stamps `$owner` and
`$provenance.created` on `was_created = fresh.is_empty()` (`wasm_exec/data.rs:1279`,
`:1372-1377`). `check_creation_gate` treats `$owner`-absent as creation (`data.rs:2440`; the
divergence is acknowledged at `data.rs:1290-1293`). D2 says both "the same predicate that stamps
`$owner`" (ADR:95) and "the six `check_creation_gate` sites" (ADR:92-94). The two predicates
disagree exactly on legacy ownerless objects that carry attributes (ADR-0111). Keyed on
`$owner`-absent, the guard would refuse writes to an existing ownerless ancestor that has foreign
descendants, which breaks D11's "no existing object is refused" (ADR:212-213). The rule must be
`was_created`.

**F3 — The guard must run after the site's whole write authorization, and that position is not
inside `check_creation_gate`.** The ADR claims the 409 "is reached only by a caller who could
otherwise have created the object", but it orders the guard only after authentication, M3 and
governed creation (ADR:99-102). In `write_object_props_pre`, `check_creation_gate` (`data.rs:1317`)
runs before the manage gates and `check_object_write` (`data.rs:1337`). `check_object_write` can
refuse a creating write on declared-property ACLs or `$policy`. The verb-tier sites call
`check_creation_gate(..).and_then(check_object_write(..))` (`wasm_exec.rs:1193-1206`,
`:1669-1683`). So the one function all six sites share sits before full authorization. Putting the
probe there would give the one-bit oracle to callers who are not authorized to create. The right
position is next to ADR-0094's connector-birth refusal, which sits after authorization for the same
oracle reason (`data.rs:1346-1365`). Today no existing seam is both shared by every site and
correctly ordered. The ADR should define one: a single creation-admission function called after
authorization at each site, with an explicit request-or-verb origin. The M12 follow-up then plugs
into the same function.

A smaller point: at the non-atomic bound `object.set` commit, a refused create is dropped after the
verb returns (`wasm_exec.rs:897-930`). So D4's "guest sees `ancestor-claim`" (ADR:134-135) holds
only at call-time sites.

**F4 — In-process and isolation backends can disagree on the guard's switch (it fails open on the
worker).** `resolve_object_binding` is "read once at boot, server process only"
(`policy.rs:103-108`, called at `lib.rs:1314`). The engine carries `policy_inheritance` and
`governed_creation` but no binding mode (`wasm_exec.rs:195-204`). Under `RESTACT_ISOLATION=process`
the verb-tier creating sites run in the worker: `persist_object_data` (`wasm_exec.rs:811`),
`persist_atomic` (`:1091`) and `buffer_foreign_set` (`:1584`). The worker is spawned with
`RESTACT_JWT_SECRET` removed (`process_exec.rs:297`). A worker that re-derives the mode on an
HS256-only host with the mode unset (the default auth posture, and the #292 repro configuration)
resolves `implicit`, so the guard is off for every verb-tier create on the isolation backend only.
The host already has the fix pattern: ADR-0109 D12 passes the parent's computed value as
`RESTACT_DELEGATION` (`process_exec.rs:298-302`). The ADR does not specify this, and its per-site
unit tests are in-process.

**F5 — D5's trigger names a token this host advertises on every host.** `object-binding` is in the
unconditional feature list (`discovery.rs:96`). The mode itself travels as `service.objectBinding`
(`discovery.rs:360`). `scripts/object-binding-test.sh:73` asserts the token under `implicit`, and
conformance OPT/OBJBIND-01 accepts `implicit` (`conformance/src/main.rs:991-1001`). The registry
instead says the token means "a coupled object-binding mode is in effect"
(`restact-specs/registries/feature-tokens.md:57`), which is a divergence that predates this ADR.
Implemented literally, D5 (ADR:139-140) advertises the guard on `implicit` hosts where D2 says it is
off. The proposed draft sentence "MUST do so whenever it advertises `object-binding`" (ADR:309-310)
would then oblige `implicit` hosts to enforce it. Concretely, `scripts/conformance-test.sh` pins
`implicit` on both legs (lines 138, 143), so the D5 conformance check would run against a guard
that is not enforced, and fail. The token and the enforcement need one predicate, computed once.
The precedent is how `policy_inheritance` is captured on `AppState` "so the advert can't drift"
(`discovery.rs:236-243`).

**F6 — The operator exemption uses the weaker operator definition and cannot see delegation.** D1
names `management::is_operator` over the `RESTACT_ADMIN_RESET` matcher, "never a sub-scoped or
delegated principal" (ADR:75-80). The code does not match that description:
- `is_operator` excludes only `sub_scope` (`management.rs:190-193`). Delegation is a separate record,
  and the host's own rule is that a delegation refusal "keys on the delegation record, never on the
  principal" (`lib.rs:2111-2115`).
- The RESET matcher accepts `role:`, `group:`, `scope:`, `claim:` and `public`
  (`policy.rs:437-457`; `docs/configuration.md:417`). `RESTACT_ADMIN_RESET=public` on an
  authenticated host therefore makes every authenticated principal "operator" and silently turns
  off the guard for every direct write.
- The ADR's own draft text exempts "operator subjects named in its configuration
  ({{admin-reown}})" (ADR:305-307). That definition is `sub:`-only, never role/group/scope/claim/
  public, and refuses delegation (draft lines 1332-1335), matching the `RESTACT_ADMIN_REOWN` parser
  (`policy.rs:459-463`). D1 and the draft text disagree.

"Direct" also needs a structural definition. The candidates are the `Executor` entry points (the
data plane at `data_plane.rs:248/354/454`, the auto-create materialization at
`management.rs:1028`, the embedder's `RouteExecutor` at `lib.rs:426-448`, and bootstrap) as opposed
to any verb frame: wasm, script, or native, whose writes go through the same capability host
(`wasm_exec/native.rs:57-71`). Embedder routes are trusted code and are already refused under
delegation (`lib.rs:2111-2117`), so classing them as direct is consistent. One consequence to
record: an operator PUT that accessor dispatch turns into a verb call is no longer direct.

**F7 — The PostgreSQL probe is neither served by the cited index nor byte-ordered.** D3 proposes
`object_path >= $1 AND object_path < $2` "on the existing `text_pattern_ops` index" (ADR:113-117).
Migration 0003 says the default collation is non-C and that the pattern index exists because
ordinary comparisons cannot use it (`pg/migrations/0003_query_indexes.sql:8-25`). Plain `<`/`>=`
compare under the column collation, so the range `[X/, X0)` is the set of byte-prefix `X/` paths
only under "C". Under a linguistic collation it can miss real descendants (the guard fails open) or
include non-descendants (spurious 409s and an oracle across paths). The exact cases are for
research Q1. Mem (`BTreeSet<String>`, `store.rs:1519`) and Fs (a `BTreeSet` in `objects.json`) are
byte-ordered, so PG must be too, using any of:
- `COLLATE "C"`;
- the `~>=~`/`~<~` operators, which the existing pattern index serves;
- the escaped `like_prefix` (`pg/store.rs:76-86`) that `query` already uses.

`like_prefix` already neutralizes `%` and `_`, so the ADR's "never `LIKE`" concern is already
handled by existing code.

**F8 — One default probe serves Mem and Fs. The contract should generalize, and it inherits a known
gap in the Fs index.**
- **One default is enough.** Both stores already range a sorted path index in `query`
  (`store.rs:1046-1050`, `query_path_ordered_resume`). A default built on `Store::query` (prefix `X/`,
  path-ordered, paged, early exit) gives identical semantics by construction, and only PG needs an
  override. The ADR proposes three implementations (ADR:107-117).
- **The Fs cache step already exists.** The write path that "should refresh its cached parse"
  (ADR:110-112) already does so (`store.rs:2421-2427`).
- **Generalize the contract.** A `first_descendant(prefix, except_owner: Option<&str>)` would serve
  "any descendant" too, which F9 and a future parent-must-exist model need.
- **The probe inherits a known Fs gap.** The Fs index has a known lossy cross-process interleave ("a
  rare cross-process interleave can still drop a concurrent first-write from the index",
  `store.rs:2408-2413`). Under Fs plus process isolation, a descendant whose index entry was
  dropped is invisible to the probe until its next write. The ADR should name this residual or fix
  the interleave.

**F9 — DELETE of a populated ancestor becomes irreversible except by the operator.**
1. Under a coupled mode, DELETE cascades only to verbs bound exactly to the path
   (`registry.rs:390`; draft line 545).
2. After bob deletes `ws`, his `ws/{id}:*` verbs survive and still resolve on alice's `ws/1`.
3. Managing those verbs requires `ws` to exist and be his (`management.rs:366-391`), so a strict
   host answers 409 while `ws` is absent.
4. Today bob recovers by recreating `ws`. Under D1 that is refused, because foreign descendants
   exist.
5. His wildcard verbs keep running over other principals' objects, and only the operator can clean
   them up.

The Consequences section (ADR:361-375) does not record this. The probe in F8 makes "refuse a
coupled DELETE of an object that has foreign descendants" cheap and symmetric with D1.

**F10 — Auto-create has two enforcement points and depends on #371.** The pre-deploy probe
(ADR:96-98) runs before `exec.deploy` (`management.rs:1018-1022`). The materialization re-enters
the creating core afterwards (`management.rs:1026-1045`), where a refusal only logs. The pre-check
narrows the race but does not close it, and the race outcome is a verb with no object, which is
exactly what the bullet wants to prevent. The gate's existence test is `object_owner`, which returns
`None` for an existing ownerless object (`wasm_exec.rs:290-292`; restact#371). That sends the object
down `AutoCreate`, where the guard would probe an object that is not being created. Three fixes:
the pre-check should call the engine's guard through the `Executor` trait (not a copy kept in
management), a failed materialization should roll back its deploy, and #371's predicate should be
fixed first.

**F11 — D8 is correct and total, but its stated consequence holds per verb name only.**
- **The order is total.** For a fixed path, each same-length candidate is a literal/wildcard bit
  vector; distinct patterns give distinct vectors, and left-to-right comparison is a strict total
  order.
- **D8 is independent of D1, and it fixes an existing MUST.** The draft already says the selection
  "MUST NOT depend on the order in which definitions were created or stored" (draft line 478).
- **The tie is real (verified by reading).**
  - `insert` appends (`registry.rs:205-214`).
  - `max_by_key` returns the last maximum (`registry.rs:601-612`).
  - Fs `deployments()` sorts by byte order (`store.rs:2163-2169`).
  - PG `ORDER BY route` sorts by collation (`pg/store.rs:168-176`).

  A live process, a restarted Fs host, a PG node and an isolation worker can therefore each pick a
  different winner.
- **"At any level the definition bound to the deeper owner's object wins" (ADR:169-173) is false at
  the accessor layer.** ADR-0037's name preference beats ancestry (`lib.rs:3657-3662`,
  `accessor_for_method` `lib.rs:3918-3926`). `http_tests.rs:7212-7240` pins a parent `:set`
  preempting a more specific `{id}:update` on PATCH. H2 insertion also lets a shallower owner
  become a deeper one.

**F12 — D10 sealing has two holes and an unstated dependency.**
- **(a) A seal on one verb name does not cover the HTTP method's other accessor names.** A sealed
  `ws/{id}:update` is bypassed on PATCH by anyone's `:set` anywhere in the ancestry (same evidence
  as F11). The ADR nonetheless claims a seal makes a validator "impossible to bypass" (ADR:199-201).
- **(b) Under `implicit` there is no binding gate.** Any principal can deploy and seal a verb at any
  pattern that is not root scope; root-scope accessors and hooks are operator-only
  (`management.rs:175-245`), but `ws/{id}:pageView` is not. A seal there freezes every other
  principal's override. ADR:202-203 notes that sealing depends on D1, but D2 turns D1 off under
  `implicit`.
- **(c) The lowest-to-highest walk (ADR:190-194) presupposes a total precedence order**, so sealing
  depends on D8.

**F13 — The D8 audit runs after D8 is already live.** The boot audit (ADR:212-222) runs inside the
new binary, which already resolves under D8. Consequences says the audit lists changes "before the
upgrade takes effect" (ADR:370-371), which needs a mode that runs the audit and exits without
serving. The before/after ordering uses wall-clock `$provenance` seconds (`provenance.rs:34-36`),
so on multi-node PG it is subject to clock skew, not just same-second ties. Audit item 1 should use
the same probe primitive as the guard, so that "foreign descendant" means the same thing in both.

**Side findings (pre-existing, for Chris; not conditions on this ADR):**
- The host advertises `object-binding` unconditionally, while the registry defines it as "a
  coupled mode is in effect" (F5).
- The restact#279 root-scope gate uses the same `is_operator`. So a `public` or role-based
  `RESTACT_ADMIN_RESET`, or a delegated token whose subject is the operator, may pass it. This is
  from reading only, not verified.
- PG's `ORDER BY object_path` in `query` and `ORDER BY route` in `deployments` are collation-ordered,
  while Mem/Fs are byte-ordered. That contradicts the "cross-backend
  ordering/pagination is identical" note (`store.rs:713-716`).

## Research questions

1. **PostgreSQL range semantics.** Under the default collation of common managed PostgreSQL
   (`en_US.UTF-8` with glibc ≥ 2.28, and the ICU `und` / `en-US` collations), does
   `object_path >= 'ws/' AND object_path < 'ws0'` select exactly the rows whose bytes begin `ws/`?
   Test `ws/zeta`, `WS/a`, `ws-a` and `ws/{id}`. Separately, confirm from the PostgreSQL docs that a
   btree index with `text_pattern_ops` serves only `~<~ ~<=~ ~>=~ ~>~` and left-anchored `LIKE`, not
   `<` or `>=`.
2. **PostgreSQL ordering against byte order.** Under those collations, does `ORDER BY` on text
   disagree with byte order for the characters restact paths and routes may contain (`{`, `}`, `-`,
   `_`, `.`, uppercase, digits against letters)? This bears on store parity and on the D8 audit.
3. **Route precedence in common routers.** Among same-length overlapping route patterns, which
   precedence rule do widely used routers apply: left-to-right static-segment priority or a count of
   literals? Examples: matchit/axum, Express `path-to-regexp`, Rails, Envoy and Spring
   `PathPattern`. This checks D8 against common expectations.
4. **Creating a parent above existing children.** How do hierarchical namespaces with per-object
   owners treat creating a parent above existing children owned by others? Examples: GCS buckets
   with hierarchical namespace or managed folders, ADLS Gen2, S3 directory buckets, WebDAV
   (RFC 4918 §9.7.1) and POSIX. Is "the parent must exist" plus parent-granted creation the dominant
   end state? This informs whether D1 is a compatible step toward the M12 model or a permanent rule.

## Proposed amendments

- **A-architect-1 (D1, ADR:81-85; Q1(a'), ADR:233-236).** Restate the invariant: "Once an object
  exists, a new ancestor of it may be created only by its owner or by the operator; the ancestor
  chain present at an object's creation is extended later only by that object's owner." Re-argue
  (a') from this invariant, dropping its dependence on D8.
- **A-architect-2 (D2, ADR:95).** Define a creating write as "the object had no stored state before
  this write (`was_created`), the predicate that stamps `$owner` and `$provenance.created`". Add:
  "A write to an existing ownerless object is not a creation and the guard never refuses it."
- **A-architect-3 (D2, ADR:99-104; plan step 3, ADR:420-422).** The guard runs after the site's
  complete write authorization: after `check_object_write`, beside the ADR-0094 connector-birth
  refusal. Specify one engine creation-admission function that every creating site calls with an
  explicit origin (`Request{operator_exempt}` or `VerbFrame`), and say that the M12 parent-authority
  rule will plug into the same function. Restrict D4's guest-visible-code sentence to the sites
  that refuse at call time.
- **A-architect-4 (D2).** Add: "The guard's switch (resolved binding mode coupled, or inheritance
  on) is computed once in the server process and stored on `AppState`. Discovery reads that same
  field, and every isolation worker receives it explicitly, as `RESTACT_DELEGATION` is passed
  (ADR-0109 D12). A worker never re-derives it." Add test cells for verb-tier creates above foreign
  objects (`set-at`, bound `set`, both consistency levels) under `RESTACT_ISOLATION=process`, on an
  HS256-only host with the binding mode unset.
- **A-architect-5 (D5, ADR:139-147; draft text, ADR:309-310).** Advertise the token from the same
  predicate (A-architect-4), never from the `object-binding` token. Draft wording: "…and MUST do so
  whenever its advertised object-binding mode is `auto-create` or `strict`, or it advertises
  `object-policy-inheritance`." File the `object-binding` meaning divergence as its own issue. State
  which leg exercises the conformance check, since `conformance-test.sh` pins `implicit`.
- **A-architect-6 (D1/D7, ADR:75-80, 154-159).** The exempt principal is matched only by exact
  `sub:` operator subjects (the definition the draft text already cites through {{admin-reown}}),
  never by `public`, `role:`, `group:`, `scope:` or `claim:`. It also requires no delegation record
  and no sub-scope. Name the configuration source (Chris's call: `RESTACT_ADMIN_REOWN`, or the
  `sub:` entries of `RESTACT_ADMIN_RESET`). Define "direct" as an `Executor` entry point (data
  plane, auto-create materialization, embedder `RouteExecutor`, host bootstrap), never a verb frame
  of any kind (wasm, script, native). Record that an operator write which accessor dispatch turns
  into a verb call is not exempt.
- **A-architect-7 (D3 PG, ADR:113-117).** Replace with a byte-ordered predicate: either
  `object_path ~>=~ $1 AND object_path ~<~ $2`, which the `object_attrs_path_pattern` index serves,
  or the escaped `like_prefix` that `query` already uses. Delete the "never `LIKE`" rationale. Add
  PG test rows `WS/a`, `ws-a` and `ws/zeta`.
- **A-architect-8 (D3 contract).** Use `first_descendant(prefix, except_owner: Option<&str>)`, with
  a default on `Store::query` (path-ordered, paged, early exit) that Mem and Fs use unchanged, and a
  PG-only override. Drop the Fs cache bullet, since it already exists. Add the Fs `objects.json`
  cross-process interleave as a named residual.
- **A-architect-9 (Consequences/Residual).** Record F9. File an issue to choose between refusing a
  coupled DELETE of an object with foreign descendants (using A-architect-8) and cascading verbs
  whose concrete ancestor is the deleted object.
- **A-architect-10 (D2 auto-create, ADR:96-98).** The pre-check calls the engine's guard through the
  `Executor` trait. A failed materialization rolls back the deploy it followed. Name restact#371's
  existence-predicate fix as a prerequisite: an existing ownerless object counts as present and
  owned by `anonymous`.
- **A-architect-11 (D8, ADR:169-175).** Add: "This holds per verb name. Accessor dispatch first
  applies the method's name preference (ADR-0037), so a preferred-name candidate at any depth
  precedes it; and a principal who creates inside another's subtree (H2) can become the deeper
  owner." State that D8 does not depend on D1 and that D10 depends on D8.
- **A-architect-12 (D10, ADR:186-209).**
  - (a) A seal on an accessor covers that HTTP method's whole candidate list: where the sealed
    definition matches, a candidate of any name in the method's preference list that is owned by
    someone other than the sealer is ineligible.
  - (b) `verb-sealing` is offered only where the guard is active, and a seal is refused `501`
    elsewhere.
  - (c) The ADR states the dependency on D8.
- **A-architect-13 (D11, ADR:212-226; Consequences, ADR:370-371).** The D8 audit must be runnable
  before the new precedence serves traffic: a mode that runs the audit and exits without `serve()`.
  Audit item 1 uses the same probe primitive as the guard. Before/after ordering is labeled
  advisory, since it is wall-clock based and subject to clock skew across nodes.
- **A-architect-14 (draft text, ADR:295-296).** Change "Under a coupled mode, and on a server that
  advertises…" to "Under a coupled mode, or on a server that advertises…". As written, "and" reads
  as a conjunction.

## Provisional votes

- M1: approve-with-conditions: A-architect-1 (invariant restated as the fixed ancestor chain) and
  A-architect-2 (creation means `was_created`).
- M2: approve-with-conditions: A-architect-3 (guard runs after full write authorization, via one
  creation-admission function), A-architect-4 (switch computed in the parent and passed to the
  worker) and A-architect-10 (auto-create rollback and #371 first).
- M3: approve-with-conditions: A-architect-7 (byte-ordered PG predicate) and A-architect-8 (one
  default built on `query`, PG override only, Fs index residual named).
- M4: approve. A distinct 409 for a distinct remediation is right structurally. I weighed the
  wording and DX parts lightly.
- M5: approve-with-conditions: A-architect-5 (token keyed on the guard's own switch, not on
  `object-binding`). I agree there should be no separate kill switch.
- M6: approve-with-conditions: A-architect-6 (`sub:`-only operator, delegation record checked,
  "direct" defined by entry point).
- M7: approve.
- M8: approve-with-conditions: A-architect-11 (state that D8 holds per name, beneath ADR-0037 name
  preference).
- M9: approve.
- M10: approve-with-conditions: A-architect-12 (a seal covers the method's whole candidate list,
  sealing only where the guard is active, dependency on D8).
- M11: approve-with-conditions: A-architect-13 (audit runnable before D8 serves traffic, and it
  reuses the probe).
- M12: approve. The creation-admission function in A-architect-3 is where that follow-up lands.
- M-final: approve-with-conditions: adopt as amended by A-architect-1 through 8 and 10 through 14,
  with A-architect-9 filed as an issue. A-architect-4, 5, 6 and 7 must land; without them the
  guard is off or advertised falsely in common configurations.
