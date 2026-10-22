# Developer Experience Expert — position (Phase 1)

## Verdict summary

I support the design. One sentence states the rule ("you cannot create an object above someone
else's objects"). It adds one status code, one feature token and no required environment variable,
and it replaces a hijack the victim never sees with a refusal. My concern is how that refusal reaches
people. At the verb tier the ADR adopts the existing commit-time behaviour, which drops a refused
write, returns success and logs a `warning:` to the operator. That makes the planting denial (H3)
invisible on exactly the path verb-driven apps use. The ADR also keys its token on a feature that the
reference host advertises in every mode, and its exemption comes from the switch that turns on
`/admin/reset`, which also accepts `public`. All three gaps can be fixed with amendments. I vote
approve-with-conditions overall and object to no motion.

## Proponent case

- **Small surface for what it closes.** It adds one `Store` method, one `restact_code`, one required
  companion token and an optional audit variable. There is no new knob to turn the guard on: it
  follows the posture an authenticated host already defaults to (ADR-0113). That is safe by default.
  The alternatives in Q1 (b) and (d) would change storage, listing or leaf-first clients, and every
  client author would feel that.
- **Loud instead of silent, on the data plane.** Today alice's own `GET /v1/ws/1` is answered by
  bob's code and nothing tells her (#292 probe). After this change the squat attempt itself gets a
  `409`, and alice's requests behave as she expects. A `409` that carries its own `restact_code` fits
  RFC 9110's "conflict with the current state of the target resource". It is also distinct from
  `forbidden`, which is right, because changing credentials is not what fixes it.
- **Legitimate flows are mostly unaffected.** The shipped seeding guidance already creates roots
  first (`plugins/restact-builder/skills/restact-build-application/references/seeding-playbook.md:37-46`,
  `seed-template.sh:134-139`). An owner creating an intermediate object above their own objects still
  works. A re-`PUT` of an existing root is an update, not a creation, so re-seeds converge.
- **The precedence change (D8) makes resolution explainable.** "Read the two patterns left to right.
  At the first segment where one has a literal and the other a wildcard, the literal wins." A verb
  author can apply that rule by hand. Today the winner of a same-count tie depends on `Vec` order
  (`host/src/registry.rs:601-611`, `max_by_key`), even though the draft promises "MUST NOT depend on
  the order in which definitions were created" (draft:478-479) and the builder plugin promises
  "deterministically" (`app-architecture.md:43-44`).
- **Migration is forward-only.** No deployed verb or stored object is refused or re-owned at
  upgrade. The day-thirty upgrade does not break anything that already exists.
- **The refusal never names who or what is below**, so the copy cannot be used to enumerate.

## Adversarial case

- **On the verb tier the denial is invisible.** The ADR's own D2 bullet ("a refusal behaves exactly
  like a creation-gate refusal at that site") means a bound `object.set` that creates its object is
  dropped at commit with only a stderr warning. The HTTP caller gets `200`, the verb's `set` returned
  `Ok`, and a later `GET` is `404` (F1). That contradicts the published author contract and turns H3
  into a debugging mystery for app authors and their end users.
- **The exemption comes from the wrong switch.** The only way to create above other principals'
  objects is to be the `RESTACT_ADMIN_RESET` subject. Configuring that subject also enables a route
  that wipes every tenant's state, and the variable accepts `public`, which makes every
  authenticated caller exempt while discovery still advertises the guard (F3).
- **The discovery inference is built on a token that does not mean what the ADR assumes.** The
  reference host advertises `object-binding` in every mode, `implicit` included (F2).
- **New traps appear on day thirty.** A collection owner who deletes her root can never re-create it
  while other users' children exist (F5). Recovering a squatted ancestor needs two differently shaped
  admin matchers and several manual steps (F3, F7). A seed that adds a new root after users have
  written under it gets a `409`, which the shipped seed template only logs before carrying on
  (`seed-template.sh:62-70`).
- **The asymmetry is hard to explain.** Alice may not create above bob, but bob may still create
  inside alice's subtree (H2). The docs have to state this plainly, or users will read the guard as
  "subtrees are protected".
- **Upgrade surprise from D8.** Dispatch can change for overlapping same-level patterns, and nothing
  prints unless the operator already knew to run the audit (F7).

## Findings

**F1 (High). A guard refusal at the most common verb write is silently dropped.** The draft says a
verb's own writes "bring that instance into existence" (`restact-specs/draft-byrd-restact-protocol-00.md:556`).
That is the bound `object.set`, and the creation gate checks it only at commit:
- On refusal it logs `warning: dropped bound object.set create …` and returns `Ok(())`
  (`host/src/wasm_exec.rs:904-932`).
- The atomic commit logs `DISCARDED` and returns a `Trap` (`wasm_exec.rs:1194-1227`), but
  `persist_object_data` returns `()` and its outcome never reaches the response
  (`wasm_exec.rs:811`, `:2803-2807`). In `persist_atomic`, `committed` gates only the hooks
  (`wasm_exec.rs:1302-1312`).

ADR-0118 D2 adopts this as-is (ADR 103-104). Walkthrough: mallory plants `ws/acme/x`. Alice's app
invokes `ws/{id}:create` on `ws/acme`. The JS verb runs `obj.set("title", …)` without error and
returns `{"ok":true}`. Alice gets `200`, then `GET /v1/ws/acme` returns `404`, and only the
operator's stderr says why. With accessor dispatch the same thing happens on a bare `PUT`
(`host/src/lib.rs:3651-3690`): `PUT /v1/ws/acme` is `409` with no accessor and `2xx` with nothing
written when a collection `:create`/`:update` exists. This breaks the documented contract that
`set` "returns an error on a write-ACL denial … or `property-final`"
(`docs/authoring-verbs.md:147-148`) and that `obj.set` "throws/raises on ACL denial"
(`plugins/restact-client/skills/restact-publish-verbs/references/script-verb-contract.md:49`).
The fix has an accepted precedent. ADR-0087 R1 refuses a buffered create at the call "so the
invocation's other writes are not silently lost" and keeps the commit check as the race backstop
(`spec/decisions/0087-secrets-backend-and-mediated-mount.md:199-203`; `wasm_exec.rs:1651`).

**F2 (Medium). D5 keys the token on a feature the reference host always advertises.**
`host/src/discovery.rs:96` pushes `object-binding` unconditionally. `scripts/object-binding-test.sh:73`
asserts it under `implicit`, and the registry row says it means "a coupled object-binding mode … is
in effect" (`restact-specs/registries/feature-tokens.md:57`). D5 (ADR 139-146) and the proposed
draft text (ADR 309-310) say the guard token is advertised "exactly when it advertises
`object-binding`". Read literally, a new `implicit` host either advertises a guard that never fires
or, keyed on coupling, makes D5's client inference ("sibling present, guard absent, so older
server") misfire. Clients need a signal that cannot lie: `service.objectBinding` (discovery.rs:360)
is the field that carries the mode. The host/registry divergence on `object-binding` should be
filed separately.

**F3 (Medium). The exemption depends on the reset switch and can be widened to every caller.**
- `is_operator` is the `RESTACT_ADMIN_RESET` matcher (`host/src/management.rs:189-193`).
  `parse_admin_matchers` accepts `public`, `role:`, `group:` and `claim:` (`host/src/policy.rs:437-457`),
  and `public` matches every principal (`policy.rs:376`). The docs recommend `public` for the open
  localhost host (`docs/configuration.md:417`). The builder cheat-sheet calls `public` on an exposed
  host the "wipe-the-world button" (`restact-host-config-deploy/references/config-cheatsheet.md:110`).
- Effects:
  - (a) An operator who must seed a root after users exist has to enable `POST /admin/reset`.
    Neither the variable's name nor its boot line (`admin reset: on for […]`, `host/src/lib.rs:1380-1384`)
    says it is also the identity that may create above others.
  - (b) A `public` value carried onto an authenticated host exempts everyone. The guard then never
    fires while discovery advertises `ancestor-creation-guard`. Because the guard never fires on an
    open host anyway (ADR D2), dropping `public` from the exemption costs nothing.
  - (c) D11's remediation needs `RESTACT_ADMIN_REOWN`, which accepts only `sub:` matchers
    (`policy.rs:463-476`). A full recovery therefore needs two admin variables that accept different
    matcher sets, and the docs say neither.

**F4 (Medium). The ADR does not cover two kinds of host-originated writes.**
- (a) Accessor dispatch runs for every principal without a sub-scope, the operator included
  (`lib.rs:3651`). The operator's direct `PUT /v1/a/b` under an `a:update` accessor becomes a verb
  write, gets no exemption under D1, and per F1 is silently dropped. D1 does not say this happens.
- (b) Bootstrap's `ensure_backing_object` creates the backing object as `anonymous` through
  `object_put` and then `write_object_props_pre` (`host/src/bootstrap.rs:34-49`;
  `host/src/wasm_exec/data.rs:176-201`), and it ignores the result (`let _ =`). Under the guard, a
  refused root leaves the bootstrap verbs deployed without their object. That is the state D2 rules
  out for `auto-create` (`management.rs:1020-1040`). ADR-0085 stated bootstrap's degrade path
  explicitly for governed creation (`spec/decisions/0085-governed-creation-gate.md:105-108`).
  ADR-0118 should do the same, and the failure should print a boot `warning:`.

**F5 (Medium). An owner who deletes an ancestor cannot re-create it.** A coupled `DELETE` removes
the object and the verbs bound to it, not its descendants (draft:544-548). After this ADR, alice
owns `ws` and deletes it, for example to clear its data or rebuild its verbs. While any other user's
`ws/*` exists, re-creating `ws` is `409 ancestor-claim`. That is consistent with the invariant
(ADR 81-82), but it is irreversible for her, and the ADR records it in neither Consequences
(ADR 360-374) nor Residual risk (ADR 387-403). Recovery takes an operator `PUT` (needs
`RESTACT_ADMIN_RESET`) and then `/admin/reown` back to alice (needs `RESTACT_ADMIN_REOWN`). Users
need to learn this before they delete, not after.

**F6 (Low–Medium). The refusal's status depends on the route that reached it, and its copy has no
direction.**
- Status: `restact_status` maps unknown codes to `422` (`host/src/http_util.rs:211`). Guest and
  `Refused` codes pass through it (`http_util.rs:72`, `:97`), and the JS runner preserves an
  uncaught host code (`examples/js-runner/src/lib.rs:579-583`). Without a table row,
  `ancestor-claim` is `409` on the data plane and `422` through a verb.
- Copy: D4 (ADR 131-137) says what the detail must not contain, not what it must. The restact-mcp
  bridge passes Problem Details through untouched, and its only code hint is for `422`
  (`mcp/src/forge.rs:659-662`), so the `detail` text is all the guidance an agent gets. The strict
  deploy refusal tells users to "create it (PUT /v1/{obj}) before deploying" (`management.rs:383-386`),
  and following that advice now leads straight to this refusal, so this one has to give the next
  step. The governed-creation refusal is the in-house precedent for naming the remedy
  (`data.rs:2447-2449`).

**F7 (Low). The upgrade and audit flow is hard to act on.**
- D8 can change dispatch on upgrade (ADR 369-370). Audit item 2 comes from the registry alone
  (ADR 221-222) but runs only behind `RESTACT_AUDIT_ANCESTRY`, which an operator will not know to
  set.
- The audit is "one-shot" only if the operator unsets the variable again. On PostgreSQL
  active-active (ADR-0050) every node would run the scan.
- Naming: it would be the first `RESTACT_AUDIT_*` variable, while the host already prints
  `egress-audit:` lines (`host/CLAUDE.md`, egress section) and Q5 names the alternative route
  `ancestry-audit`.
- The remediation it points to (ADR 224-225) needs a runbook, because it crosses two admin
  variables (F3) and the delete trap (F5).

**F8 (Low). The channel-reach list (ADR 376-385) misses where users learn the rule.** Missing:
- the builder plugin's `seeding-playbook.md:107-110` (its `409` row) and `seed-template.sh:62-70`;
- `app-architecture.md`, which should recommend unpredictable ids for user-created parents (H2/H3);
- `config-cheatsheet.md:110`;
- `docs/authoring-verbs.md:147-148`, `script-verb-contract.md:49`, and `sdk-cheatsheet.md:46` (its
  code examples);
- the ADR-0113 `implicit` boot warning (`lib.rs:1316-1321`), which should now also say the guard
  is off;
- a boot line that states the guard's state, following `object binding: … (ADR-0030)` (`lib.rs:1339`)
  and `admin reown: on/off (…)`.

**F9 (Opinion, Low). Naming.** "Guard" is a new word here. The code and the registry say "gate"
(`check_creation_gate`, `verb-subscriptions-read-gate`, "binding gate"). `ancestor-creation-gate`
would fit the existing vocabulary. `ancestor-claim` names what the request would do rather than the
state that refuses it, but it is short and memorable, and I would accept it. This is not a
condition.

**F10 (Opinion, Low). Shadows stay invisible to the visitor (H5).** A visitor cannot tell which
definition answered. `GET :verb/code` names the defining object via `Content-Location`
(`management.rs:1362-1368`), but verbs are born `read: owner` (ADR-0108), so a visitor cannot use
it. D9 accepts this, and the S5 client pin is the right later fix. I would note in the ADR that
restact-mcp should surface the pin first, since agents are the visitors least able to judge
substituted code.

## Research questions

1. How do OpenAPI 3.1 path matching ("concrete before templated") and mainstream routers (Go
   httprouter, Rust matchit and axum, Spring `PathPattern`, ASP.NET Core route precedence) order two
   overlapping templated paths of the same length? Do they use the first differing segment, with
   static before parameter, or the count of literal segments? This tells us whether D8 matches what
   developers already expect.
2. In hierarchical namespaces where ownership above a node is fixed or inherited (Kubernetes
   namespaces, the Google Cloud resource hierarchy, ZooKeeper or etcd, WebDAV collections under
   RFC 4918), can a former owner re-create a deleted parent while other principals' children remain?
   Is there a tombstone or former-owner exemption? This bears on F5.
3. RFC 9110 §15.5.10 says a `409` response SHOULD let the user "recognize the source of the
   conflict". How do large APIs word a conflict caused by resources the caller cannot see (Google
   AIP-193 `ErrorInfo.reason`, GitHub, Stripe) without becoming an existence oracle? This informs the
   D4 copy.
4. How do comparable self-hosted servers deliver a one-shot, read-only integrity audit: an env var
   at boot, a CLI subcommand (Vault `operator diagnose`, Mastodon `tootctl`, GitLab
   `gitlab:check`), or an admin endpoint? How do they avoid running it on every node of a cluster?
   This informs D11 and Q5.

## Proposed amendments

- **A-dx-expert-1 (D2, last bullet; Implementation plan step 3).** Replace "a refusal behaves
  exactly like a creation-gate refusal at that site" with this rule. A bound `object.set` that would
  create the bound object runs the guard at the call, once per invocation with the result cached in
  the frame's buffer, and fails with guest-visible `invocation-error` `ancestor-claim`. The
  synchronous `set-at` and `buffer_foreign_set` already refuse at the call. Commit-time re-checks
  stay as the race backstop only. Cite ADR-0087 R1. Add a test cell: a JS verb's uncaught
  `obj.set` refusal produces a caller-visible `409 ancestor-claim`, and the same cell runs through
  accessor dispatch.
- **A-dx-expert-2 (D4; Implementation plan step 3).** Add `"ancestor-claim" => 409` to
  `restact_status` (`host/src/http_util.rs:111-211`), so the data plane, a verb's propagated error,
  an isolation worker and the auto-create deploy all render the same status and code. Test it on
  both backends.
- **A-dx-expert-3 (D4).** Specify the detail. It names the requested path X, which the caller
  chose, and the next step, and never names a descendant or an owner. Proposed copy: "cannot create
  'X': objects owned by another principal already exist below it, and an object may not be created
  above another principal's objects. Create a different path, or ask the host operator to create
  'X'." The text is the same for every caller and every site.
- **A-dx-expert-4 (D5, draft text, registry row, D7).** Advertise `ancestor-creation-guard` exactly
  when `service.objectBinding` is `auto-create` or `strict`, or `object-policy-inheritance` is
  advertised. Rewrite D5's client rule in those terms and never key it on the `object-binding`
  token. File the `object-binding` host/registry divergence as an issue. Print a boot posture line,
  `ancestor-creation guard: on (strict binding)` or `off (implicit binding, policy inheritance off)`,
  and extend ADR-0113's `implicit` warning to say the guard is off as well.
- **A-dx-expert-5 (D1, D7).** The exemption never applies through a `public` matcher. Add one
  sentence giving the reason: on an open host the guard never fires, and on an authenticated host
  `public` would exempt every caller while the token is advertised. Recommended, not a condition:
  print a boot `warning:` when `RESTACT_ADMIN_RESET` contains `public` and authentication is
  configured. Change the boot line to say what the matcher governs (reset, root-scope binding,
  ancestor creation). Add a short "The operator" subsection to `docs/configuration.md` that says
  one variable carries all three powers.
- **A-dx-expert-6 (D1/D2).** State both host-originated cases outright.
  - An operator's direct request that accessor dispatch hands to a verb counts as a verb write and
    gets no exemption. Document the workaround: create the intermediate object before binding the
    accessor, or seed with `RESTACT_ACCESSOR_DISPATCH=off`.
  - Startup bootstrap writes follow ADR-0085's degrade path. Name the outcome (exempt as an operator
    act, or refused), and make `ensure_backing_object` print a boot `warning:` instead of discarding
    the result.
- **A-dx-expert-7 (Consequences, Residual risk, docs).** Record F5: deleting an ancestor that sits
  above other principals' objects cannot be undone without the operator. Put the same sentence next
  to the coupled-`DELETE` cascade text in `docs/configuration.md` and the client `objects.md`
  cheat-sheet.
- **A-dx-expert-8 (D11).**
  - Each audit line carries a stable prefix (`ancestry-audit:`) and names the ancestor, its owner,
    the `after`/`before`/`unknown` class, the descendant count, the number of other owners, what it
    hosts, and the remediation call to make.
  - Add a "Recovering a claimed ancestor" runbook to `docs/configuration.md` covering reown, verb
    removal, and re-creating a deleted root (F5), and naming both admin variables.
  - With the audit off, print a single boot line, only when N > 0: "N same-level pattern pairs
    resolve differently since ADR-0118; set … to list them". This needs no store scan.
  - Prefer the name `RESTACT_ANCESTRY_AUDIT`. Say that the audit runs on every boot while the
    variable is set, and that on PostgreSQL it should be set on one node only.
- **A-dx-expert-9 (Channel reach).** Add the F8 list: the builder `seeding-playbook.md` `409` row
  ("seed new roots as the operator subject if users may already have written under them"),
  `app-architecture.md` (unpredictable ids for user-created parents; H2 and H3 explained once),
  `config-cheatsheet.md`, `docs/authoring-verbs.md`, `script-verb-contract.md`,
  `sdk-cheatsheet.md`, and the client `error-codes.md` row, which should give the next step and
  not only the meaning.
- **A-dx-expert-10 (D10, M10).** Mark the phase-2 section a sketch. Its draft and registry text are
  not sent to restact-specs with phase 1, and phase 2 returns for review before implementation. That
  review should ask whether `RESTACT_VERB_SEALING=off` earns its place, since it silently stops
  enforcing seals that class owners believe hold.
- **A-dx-expert-11 (naming, optional).** Consider `ancestor-creation-gate` for the token, to match
  `check_creation_gate` and `verb-subscriptions-read-gate`.

## Provisional votes

- M1: approve-with-conditions: Consequences and Residual risk record that deleting an ancestor above other principals' objects cannot be undone without the operator, and the docs say so next to the coupled-DELETE text (A-dx-expert-7).
- M2: approve
- M3: approve (weighed lightly: store mechanics and cost are the Engineer's lens; I checked only that the probe adds no client-visible surface)
- M4: approve-with-conditions: a bound `object.set` create is refused at the call so the guest and the caller see `ancestor-claim`, with commit checks kept only as the race backstop (A-dx-expert-1); `ancestor-claim` maps to 409 in the host status table on every path (A-dx-expert-2); the detail names the requested path and the next step and never a descendant or owner (A-dx-expert-3).
- M5: approve-with-conditions: the token and the client inference key on `service.objectBinding` ∈ {auto-create, strict} or `object-policy-inheritance`, never on the `object-binding` token the reference host advertises in every mode, and the boot prints the guard's state (A-dx-expert-4).
- M6: approve-with-conditions: the exemption never applies through a `public` matcher, and the ADR states that an operator's direct request handed to an accessor is a verb write (no exemption) and names bootstrap's outcome (A-dx-expert-5, A-dx-expert-6).
- M7: approve
- M8: approve
- M9: approve
- M10: approve-with-conditions: the phase-2 section is recorded as a sketch whose draft and registry text are not sent with phase 1 and which returns for review before implementation (A-dx-expert-10).
- M11: approve-with-conditions: audit lines carry a stable prefix and a concrete remediation, and `docs/configuration.md` gains a "Recovering a claimed ancestor" runbook naming both admin variables (A-dx-expert-8, first two bullets).
- M12: approve
- M-final: approve-with-conditions: the M4, M5 and M6 conditions pass, and the Channel reach list is extended per A-dx-expert-9.
