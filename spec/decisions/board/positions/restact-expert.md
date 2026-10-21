# REST:ACT Expert — position (Phase 1)

## Verdict summary

ADR-0118 is the right shape for the standard. It adds one normative creation rule at the
existing creation seam, keeps dispatch, run-as-caller and the frozen WIT world untouched, and
discovery-gates the new 409 with a required companion token, following the ADR-0110 precedent.
But the proposed draft and registry text is not yet something the reference host would comply
with, or that a second implementation could build from the text alone:

- the operator the draft exempts is not the operator the host would exempt;
- the draft's "MUST refuse with 409" for a verb's object writes is a silent drop at the bound
  `object.set` commit;
- the conformance check would never run in the reference host's own conformance run;
- the parent registry rows and the token status lines are not updated.

The rule also refuses more than its own security argument requires: the stated invariant is
wrong, and legitimate collaborative and delete-then-recreate flows break without being listed.
I approve every motion in principle and attach concrete, satisfiable conditions. I object to none.

## Proponent case

- **One seam, one kernel.** The guard extends the six `check_creation_gate` sites
  (ADR-0085:84-101) and the auto-create gate. It does not add a parallel authorization path.
  Dispatch stays consent-free (D6), so run-as-caller and accessor semantics are unchanged.
- **No WIT change.** `invocation-error` is already a `{code: string, message}` record
  (`wit/world.wit:34-39`), so `rest-act:plugin@0.1.0` stays byte-unchanged.
- **It completes a promise the draft already half-makes.** The draft concedes that "a coupled
  mode protects only ancestors that exist" (draft:2371). The guard turns that into a rule a server
  can enforce. The rule needs only per-object ownership, which coupled servers already keep, plus
  a prefix probe.
- **The discovery design is correct.** The registry says that a feature whose contract changes
  incompatibly takes a new token (`registries/feature-tokens.md:16-18`; draft §IANA). A data-plane
  PUT that used to succeed now gets 409, so a new token is needed. Making it REQUIRED alongside its
  parents (the `verb-subscriptions-read-gate` pattern, feature-tokens.md:69-70) lets a client
  detect an older, claimable server and stops a coupled server from quietly skipping the guard.
  Having no kill switch (D7) is the only design consistent with REQUIRED.
- **The small core is preserved.** A server that is `implicit`-only with inheritance off is not
  touched. The guard is vacuous on an unauthenticated host, where every object is
  anonymous-owned.
- **D8 fixes a live violation of the draft's own MUST.** The draft says resolution "MUST NOT
  depend on the order in which definitions were created or stored" (draft:478-479). The host
  breaks ties with `max_by_key`, which returns the last maximum (`host/src/registry.rs:601-612`).
  ADR-0029's "No genuine ties" claim (`0029:51-55`, repeated at `registry.rs:586-592`) is false.
  D8 also resolves the draft's internal contradiction ("segment by segment" against "most literal
  segments wins", draft:476-478) with an order that is total and easy to implement.
- **D9 is already the draft's model.** "PUT /a/b/c:verb/code … shadowing any inherited
  definition" (draft:484-485), ADR-0060 and ADR-0079 residual 4 all assume shadowing.
- **Migration is forward-only.** The audit is a reference-host convenience and has no normative
  footprint.
- **An unlisted bonus.** The guard also closes delete-then-recreate hijacks of an intermediate
  object that has foreign descendants. Today the draft says "Deleting a resource lets anyone create
  a new one at its path" (draft:1319-1320).

## Adversarial case

- **The REQUIRED companion adds a storage burden.** Every server that implements `object-binding`
  or `object-policy-inheritance` must now run an ordered descendant-ownership probe. Today a
  coupled server needs only point lookups (existence and owner of the deepest concrete ancestor,
  draft §Object Binding). A KV-backed second implementation must add a prefix index. The ADR does
  not state this cost for independent implementations.
- **The guarantee is narrow, but the MUST reads broad.** H2 stays open: anyone can still squat an
  absent root or insert a child into someone else's subtree. The token cannot say "existing
  objects are protected, future ones are not", so clients must still seed their roots. The ADR is
  honest about this, but the draft text's "an object's ancestors carry authority over it" framing
  invites over-trust.
- **The proposed text does not match the reference host.** See F1, F3 and F8. On the day the
  specs PR merges, the reference host would violate its own draft, which is the inverse of the
  failure this board usually guards against.
- **D8 changes core semantics with no discovery signal.** It is not just a tiebreak. It flips
  winners where the literal counts differ (F7). A client that deploys crossed patterns gets
  different verbs from old and new servers and cannot tell them apart. Prior art is split (RQ2).
  D8 also rides inside a security ADR instead of standing on its own.
- **Phase-2 text is ahead of implementation.** D10 drafts normative MUSTs before any code
  exists, and registering it `provisional` would be false (F11).
- **No opt-out downstream.** Stackumi runs strict with inheritance and governed creation, and
  takes the change on its next rev bump with no recourse but dropping `strict`, which is worse.

## Findings

**F1. The draft's exempt operator is not the host's.**
- D1 names `management::is_operator`, the `RESTACT_ADMIN_RESET` matcher (ADR-0118:74-76;
  `host/src/management.rs:190-193`, used at :228, :250, :1298).
- That matcher accepts `role:`, `group:`, `scope:`, `claim:` and even `public`
  (`docs/configuration.md:417`).
- The proposed draft text exempts "the operator subjects named in its configuration
  ({{admin-reown}})" (ADR-0118:305-306). The draft defines that operator as `sub:` subjects only:
  never a role, group, scope, claim, `public` or `owner` matcher, never anonymous, a sub-token or a
  delegated request (draft:1332-1335). The host keeps that set separately as `reown_policy`
  (`configuration.md:419`; `app_state.rs:214`).
- The result is that the reference host would exempt principals the draft forbids (any
  `role:admin` bearer).
- D7's "if `RESTACT_ADMIN_RESET` is unset, there is no operator" (ADR-0118:157-158) points at the
  wrong variable.
- "Direct" also needs an explicit flag. Site 1, `write_object_props_pre`, is shared by the
  data-plane PUT and the verb `object.set-at` (ADR-0085:84-87; `data.rs:1248` comment), so it
  cannot tell where a call came from.

**F2. The conformance check will never run in the reference host's CI.**
- `scripts/conformance-test.sh` pins `RESTACT_OBJECT_BINDING=implicit` on both legs and never
  sets `RESTACT_POLICY_INHERITANCE` (:138, :143; ADR-0113:44-47, :65).
- The host therefore advertises neither parent, so `ancestor-creation-guard` is absent.
- The runner skips Optional checks whose token is missing (`conformance/src/main.rs:48`).
- D5's "conformance gets a two-principal check gated on the token" (ADR-0118:144-146) would be
  dead code on both backends. The `object-binding-test.sh` cells test the host, not the
  executable definition of compliance.

**F3. A verb-tier refusal is a silent success, not a 409.**
- The proposed text says a server "MUST refuse … with `409` (`ancestor-claim`)" and that the rule
  applies to "a verb's object writes" (ADR-0118:299-304).
- D2 says a verb-tier refusal "behaves exactly like a creation-gate refusal at that site"
  (ADR-0118:103-104). At the bound `object.set`, creation gating is checked only at commit
  (`data.rs:2005-2010`). A refusal there is a logged drop: `return Ok(())`, after the response
  is built (`wasm_exec.rs:903-929`). `persist_atomic` returns `()` (`wasm_exec.rs:1091`).
- So the client gets a 2xx and the object silently does not exist.
- D4's "the guest-facing `invocation-error.code` is the same string" (ADR-0118:133-134) holds
  only at call-time sites such as `buffer_foreign_set` (`wasm_exec.rs:1668-1684`).
- `restact_status` maps any unlisted guest code to 422 (`host/src/http_util.rs:111-112`, list at
  :113-131). A verb that propagates `ancestor-claim` therefore yields 422, not 409, unless the
  code is added there.
- The governed-creation gate has the same gap today. The guard would inherit it into a new
  normative MUST.

**F4. The PostgreSQL probe as written is not a byte range and contradicts the store's own
precedent.**
- D3 specifies `object_path >= $1 AND object_path < $2` "on the existing `text_pattern_ops`
  index", and says "never `LIKE`" (ADR-0118:113-116).
- The migration explains that the column uses the database's non-C collation and that
  `text_pattern_ops` exists to serve the left-anchored `LIKE` (`pg/migrations/0003:8-13`, :24-25).
- Plain `>=`/`<` compare under that collation, not bytewise, and are not what that operator class
  serves (opinion until RQ1 confirms).
- The store already neutralizes `%`, `_` and `\` with `like_prefix` and queries
  `WHERE object_path LIKE $1` (`pg/store.rs:74-85`, :360). "Never LIKE" rejects the tested
  pattern in favour of an incorrect one.
- A wrong range is a false negative, which means a guard bypass.

**F5. The stated invariant is not the one the rule enforces.**
- D1 says "the set of principals who own an ancestor of an existing object never grows"
  (ADR-0118:81-85), and the charge's M1 repeats it.
- The ADR's own (a') analysis refutes that framing (ADR-0118:233-236). An existing ancestor owner
  who interposes a deeper object leaves the set unchanged but gains precedence under D8.
- The property the rule actually enforces is that no object is created above an existing object
  owned by someone else, so the chain of ancestor objects above an object is fixed at its birth.
- The wording matters because it is the security argument that implementers and the draft's
  §Security Considerations will rely on.

**F6. The rule refuses more than its argument requires, and the cost is unlisted.**

The refused flows:
- **(i) Collaborative subtrees.** alice owns `ws/1`, and a member who can write under it creates
  `ws/1/pages/p3`. alice can then never create `ws/1/pages`. Under `strict` that means she can
  never deploy a collection verb at that level, because the object must exist and be hers
  (draft §Object Binding, coupled-mode paragraph). Stackumi creates pages exactly this way, as the
  member, at `ws/<wsid>/pages/p<n>`, with no intermediate object
  (stackumi `verbs/docs_pageCreate.js:168-180`).
- **(ii) Ancestor delete becomes irreversible.** A class owner who deletes their own `ws` can
  never re-create it once others have descendants. The ADR also leaves draft:1319-1320
  ("Deleting a resource lets anyone create a new one at its path") unamended.
- **(iii) Host-internal seeding.** The host's startup bootstrap, which `POST /admin/reset`
  re-runs, writes through site 1 (ADR-0085:103-110) as neither the operator nor a direct request.

The narrower rule I propose:
- Admit the creating write when the writer owns X's **nearest existing ancestor**. The (a')
  counterexample has Q owning that nearest ancestor (`ws/1`), so it stays refused.
- Sketch of why the narrower rule is safe. Nothing exists between that ancestor A and X.
  - **Verbs and declarations.** Under D8, any X-rooted pattern P could deploy is matched or beaten
    by the A-rooted pattern P already may deploy (`A/{id}/…`). Every descendant owner's pattern
    has a literal where P's X-rooted pattern has its first wildcard, so it still wins.
  - **Anchors.** P could already mark A as an anchor, unless an anchor above A exists. In that
    case descendant-policy management already requires the anchor's owner (draft:613-618).
  - **Hooks and inherited values.** X only displaces P's own A-level hooks and values.
- This needs Security's verification before adoption.

**F7. D8 changes normative semantics and should say so.**
- Example: at `ws/1/pages/c1`, `ws/{id}/pages/c1` has 3 literals and `ws/1/{id}/{id}` has 2.
  Today's draft text picks the first (draft:476-478). D8 picks the second. That is more than a
  tiebreak.
- Backends may diverge even after a rebuild. Mem and Fs rebuild in byte order
  (`store.rs:1554-1559`), while PostgreSQL rebuilds `ORDER BY route` under the database collation
  (`pg/store.rs:171-173`). In-process registries keep deploy order. Unverified; see RQ4.
- D8 is right on the merits, but Q4 discusses discovery only for the guard (ADR-0118:276-279).
  The ADR should state why D8 takes no token: a core rule, a -00 draft, rare overlaps, and audit
  item 2.
- D8 is testable black-box under `implicit`. The existing CORE/RES-04
  (`conformance/src/main.rs:1052-1069`) extends naturally to a crossed pair in both deploy orders,
  and unlike F2 that check would run in CI.
- `concepts.md:91` and ADR-0029's false "No genuine ties" paragraph need the same correction.

**F8. Registry and draft hygiene for the token.**
- **(a) Parent rows.** The ADR adds only the new row (ADR-0118:353). The parent rows
  `object-binding` (feature-tokens.md:57) and `object-policy-inheritance` (:50) also need the
  sentence "a server advertising it MUST also advertise `ancestor-creation-guard`; without that
  companion the server predates the guard". The `verb-subscriptions` row carries that sentence
  (:69).
- **(b) Status and sequencing.** `provisional` means "in service" (feature-tokens.md:24-25), so
  the guard's row must not merge before phase-1 code does. Otherwise the REQUIRED clause makes the
  reference host non-compliant on merge day.
- **(c) "and" should be "or".** "Under a coupled mode, and on a server that advertises
  `object-policy-inheritance`" (ADR-0118:295-296) reads as a conjunction. D2 is a disjunction.
- **(d) Cross-reference.** The rule is triggered by inheritance but appears only in §Object
  Binding. §Prefix-inherited object policy's "Two rules protect the tree" (draft:613) needs a
  pointer to it.
- **(e) "The writer" is ambiguous.** Under delegation, `runs_as=owner` and hooks, the comparand
  should be "the principal the write would record as the new object's owner".
- **(f) Evaluation order is unspecified.** In the host, `check_creation_gate` (`data.rs:1317`)
  runs before `check_object_write` (`data.rs:1337`). A caller a property ACL would refuse can
  therefore see the 409, despite D2's claim that only "a caller who could otherwise have created
  the object" reaches it (ADR-0118:99-101). Without a stated order, conformance results are
  nondeterministic across servers. ADR-0108 states its precedence in the registry row (:81).

**F9. Scope (M2) is sound.** Under `implicit` with inheritance off, anyone may already bind a
verb, accessor, hook or declaration anywhere (draft:2367-2370; ADR-0079 Context). The guard
would add a probe for no protection. The OR with `object-policy-inheritance` is necessary,
because an anchor squat governs policy-less descendants absolutely (draft:611-612).

**F10. Downstream burden on stackumi and restact-mcp is understated.**
- "Stackumi already pre-creates its roots" (ADR-0118:363) has no citation.
- Stackumi runs `strict`, inheritance and governed creation (stackumi
  `deploy/compose.yaml:58-60`; `src/object_binding.rs:60-67`). It inherits the guard with no
  opt-out (D7).
- What stackumi must do:
  - add a `docs/host-changes.md` entry for the bump;
  - audit intermediate-object creation (F6-i);
  - handle `409 ancestor-claim` in its client UX;
  - weigh H3: page ids are sequential (`p<n>`, `docs_pageCreate.js:168-169`), so plant-denial
    is practical for any writer the anchor admits.
- restact-mcp passes Problem Details through (`mcp/src/problem.rs`), so the bridge needs only a
  hint.

**F11. D10 (sealing) is ahead of implementation, and its text has interop holes.**
- If the ADR is adopted "as amended" under M-final, D10 becomes `accepted` with nothing built.
- `verb-sealing` registered `provisional` would be false; it should be `reserved`
  (feature-tokens.md:24-27).
- "MUST refuse a sealed declaration it does not enforce (501)" (ADR-0118:330) binds servers that
  never implemented the feature, which contradicts both the small-core model and the next
  sentence's "a client MUST NOT request a seal from a server that does not advertise the token".
- "Only the definition's owner may set or clear the seal" (ADR-0118:327-328) names no interface
  for clearing it, so a second implementation cannot build that from the draft.

**F12. Two more defects.**
- **(a) Auto-create can still violate its MUST.** D2's pre-deploy check (ADR-0118:96-98) leaves
  a race. The materializing `object_put` runs after `exec.deploy` and only logs on failure
  (`management.rs:1023-1045`), but the proposed draft requires that a deployment whose creation
  is refused "MUST itself be refused" (ADR-0118:304). This is the same class as #371.
- **(b) The D9 security bullet is too narrow.** It says "runs code that principal chose"
  (ADR-0118:344-346), which is true only under coupled modes. Under `implicit`, whoever deploys
  chooses the code.

## Research questions

1. **PostgreSQL collation.** Under a non-C default collation (glibc ≥ 2.28 en_US.UTF-8, and ICU),
   can a `text_pattern_ops` btree serve `col >= $1 AND col < $2`, and are those comparisons
   bytewise? What is the canonical bytewise, index-served prefix predicate: `~>=~`/`~<~`,
   `COLLATE "C"`, `starts_with()`, or an escaped `LIKE 'p%'`? Cite PostgreSQL §11.10 (operator
   classes) and §9.7.1.
2. **Prior art for crossed same-depth patterns** (`/a/1/{x}` against `/a/{y}/b`). Cover the
   OpenAPI 3.1 path-matching text, JAX-RS (JSR 370 §3.7.2 sort keys), Spring `PathPattern`, Rust
   `matchit`/axum, Go 1.22 `ServeMux` (which rejects conflicting patterns at registration) and
   Rails. Which use left-to-right static priority, which use counting, and which refuse the
   overlap at deploy?
3. **Stackumi** (local checkout).
   - (a) Is `ws/<wsid>` created by a data-plane PUT or by a verb's bound `object.set` (the
     silent-drop site, F3), and is `wsid` unpredictable?
   - (b) Does any flow create an intermediate object (`ws/<id>/pages`, `ws/<id>/tables`) or a
     new collection root after other principals' descendants may exist?
   - (c) Does any seed run as the `RESTACT_ADMIN_RESET` or the `RESTACT_ADMIN_REOWN` subject?
4. **Reproduce #370.**
   - Write a cargo test that deploys `ws/1/{id}:x` and `ws/{id}/p:x` in both orders and resolves
     `ws/1/p:x`.
   - Check whether PostgreSQL `ORDER BY route` under a default-collation database orders those
     two routes differently from Rust's byte-order `sort_by` (`store.rs:1558`). That would mean
     an Fs host and a PG node disagree even after a rebuild.
5. **Is 409 the right status?** Under RFC 9110 §15.5.10, and with WebDAV (RFC 4918 §9.3.1,
   §9.7.1, §9.8.5) as precedent, is 409 established for a refusal caused by the state of other
   resources in the namespace (missing or locked intermediates, conflicting descendants)? Is there
   precedent for 403 in the same situation?

## Proposed amendments

- **A-restact-expert-1 (F1).** Key the exemption to the admin-reown operator set
  (`reown_policy`, `sub:` only), not `RESTACT_ADMIN_RESET`.
  - Rewrite D1's parenthetical and D7's last sentence to name `RESTACT_ADMIN_REOWN`.
  - Restate the restriction in the draft text: "…the operator subjects named in its
    configuration, under the restrictions of {{admin-reown}} (never a role, group, scope, claim,
    `public` or `owner` matcher, never the anonymous identity, a path-scoped sub-token or a
    delegated request), for requests whose write the server performs itself rather than through a
    verb (including an accessor) or hook…".
  - D2 notes that site 1 needs an explicit direct-request flag.
- **A-restact-expert-2 (F2).** Turn on `RESTACT_POLICY_INHERITANCE=1` on one
  `scripts/conformance-test.sh` leg, or add a third leg in a coupled mode, so the token is
  advertised and the two-principal check runs on both executor backends in CI. Record this in the
  implementation plan, step 1.
- **A-restact-expert-3 (F3).**
  - Add a call-time early probe at the bound `object.set` when the bound object is absent, so the
    guest receives `ancestor-claim`. The commit-time re-check stays authoritative.
  - Add `ancestor-claim` to `restact_status`, mapped to 409.
  - Correct D4's sentence to say which sites the code reaches the guest from.
  - Add one draft sentence: "For a write a verb performs, the refusal is reported to the verb as
    the write's error with this code; a refusal a server can detect only when the invocation's
    writes commit discards them as {{consistency-txn}} specifies."
- **A-restact-expert-4 (F4).** Replace D3's PostgreSQL SQL with the store's existing escaped
  prefix (`object_path LIKE $1` built by `like_prefix`), or with the `~>=~`/`~<~` operators, plus
  the owner filter and `LIMIT 1`. Delete "never `LIKE`". Add a PostgreSQL leg test whose paths
  contain `%`, `_`, `\` and characters whose collation order differs from byte order.
- **A-restact-expert-5 (F5).** In D1 and the charge text, replace the invariant with: "no object
  is ever created above an existing object owned by another principal, except through an operator
  act; the chain of ancestors above an object is fixed at its birth."
- **A-restact-expert-6 (F6).**
  - Add to D1, pending Security verification: "…unless P owns X's nearest existing ancestor."
    Evaluate it only after the probe finds a foreign descendant, so the common-case cost is
    unchanged. Mirror it in the draft MUST.
  - Whatever the outcome, add F6 (ii) and (iii) to Consequences.
  - Amend draft:1319-1320 to "…create a new one at its path, subject to the ancestor-creation rule
    ({{object-binding}})".
  - Exclude host-internal writes (checkpoint restore, reset restore, replication) as ADR-0085 D3
    does.
- **A-restact-expert-7 (F7).**
  - Add to D8 a paragraph explaining why it takes no token.
  - Add conformance check CORE/RES-05 (a crossed pair in both deploy orders).
  - Correct `concepts.md:91`, ADR-0029's "No genuine ties" paragraph and the `registry.rs`
    comment in the same change.
  - Audit item 2 includes native defaults registered through `HostBuilder`.
- **A-restact-expert-8 (F8).** Six edits to the proposed draft and registry text:
  - (a) Amend the `object-binding` and `object-policy-inheritance` rows with the companion
    sentence.
  - (b) Implementation-plan step 6: the restact-specs PR and the `featureToken` enum merge with or
    after the phase-1 host merge.
  - (c) Change "and on a server" to "or on a server".
  - (d) Add a cross-reference in §Prefix-inherited object policy.
  - (e) Replace "the writer" with "the principal the write would record as the new object's
    owner".
  - (f) Add: "A server evaluates this rule after every other check that would refuse the write
    (authentication, the creation rule of a governing anchor, and write authorization); a write
    refused for another reason receives that refusal." Move the host's guard after
    `check_object_write`.
- **A-restact-expert-9 (F10).** Add a "Downstream" section:
  - the stackumi rev-bump checklist (host-changes entry, the intermediate-object audit, client
    handling of `ancestor-claim`, the H3 exposure of sequential ids);
  - for independent implementations, the new ordered-probe requirement.
- **A-restact-expert-10 (F11).**
  - Move D10 to its own `proposed` ADR, or mark it "not accepted by this ADR".
  - Keep its draft text out of the phase-1 restact-specs PR, and register `verb-sealing` as
    `reserved` if it is registered at all.
  - Reword the 501 clause to "a server that implements sealing but does not advertise the token
    MUST refuse a sealed declaration (501)".
  - Specify the interface that sets and clears a seal (the deployment declaration on an owner's
    deploy or replacement).
- **A-restact-expert-11 (F12a).** In D2, either materialize the auto-create object under the
  per-object lock before registering the verb, or roll the deploy back when the materializing
  write is refused. Cross-reference #371.
- **A-restact-expert-12 (F12b).** Make the D9 security bullet read "…runs code chosen by whoever
  may bind verbs there (the object's owner under a coupled mode, any deployer under `implicit`)…".

## Provisional votes

- M1: approve-with-conditions: A-restact-expert-5 corrects the invariant, and A-restact-expert-6
  either adopts the nearest-existing-ancestor admission (after Security verifies it) or lists the
  collaborative-intermediate and ancestor-delete consequences and amends draft:1319-1320.
- M2: approve.
- M3: approve-with-conditions: A-restact-expert-4 (a bytewise, index-served PostgreSQL predicate
  that reuses the escaped `LIKE`, with a collation test). I weigh the per-write cost lightly; that
  is the Engineering Expert's call.
- M4: approve-with-conditions: A-restact-expert-3 (verb-tier surfacing, the `restact_status`
  mapping, the D4 correction) and A-restact-expert-8(f) (stated evaluation order). I weigh the
  oracle's severity lightly; that is the Security Expert's call.
- M5: approve-with-conditions: A-restact-expert-2 (a conformance leg that advertises the token)
  and A-restact-expert-8(a)–(d) (parent registry rows, merge sequencing, "or" wording,
  cross-reference).
- M6: approve-with-conditions: A-restact-expert-1 (the exemption keyed to admin-reown's `sub:`-only
  operator, matching the draft, with an explicit direct-request flag at the shared site).
- M7: approve.
- M8: approve-with-conditions: A-restact-expert-7 (stated no-token rationale, CORE/RES-05,
  `concepts.md` and ADR-0029 corrections, natives in the audit).
- M9: approve. A-restact-expert-12 is a wording fix, not a condition.
- M10: approve-with-conditions: A-restact-expert-10 (D10 is not accepted with phase 1, its text is
  kept out of the phase-1 specs PR, `reserved` and not `provisional`, the 501 clause is reworded,
  and the clear interface is specified).
- M11: approve.
- M12: approve-with-conditions: a GitHub issue for the parent-authority creation rule, with the
  `create` policy action, is filed and linked from H2 and the ADR's References before acceptance.
- M-final: approve-with-conditions: the conditions on M1, M3–M6, M8 and M10 are met;
  A-restact-expert-11 is adopted; Chris approves the draft, registry and x-restact enum text; and
  that text merges only with or after the phase-1 host change.
