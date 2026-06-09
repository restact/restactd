# moo-demo — Session State / Handoff

**Last updated:** 2026-06-05 (session 7 — showcase deepening: inheritance/override, property defaults,
custom verbs + grammar, async, the adversary sandbox).
**Branch:** `moo-demo`.

## ✅ SESSION 7: showcase deepening — five improvements, all gates green

A Lead-Engineer review (vs. the REST/ACT spec and rdaum/moor + the mooR Book) found four things
under-showcased; all are now built (host + demo, additive + discovery-gated + conformance-tested):

1. **Inheritance & override via the path hierarchy (ADR-0005), no host change.** Objects moved under
   prototype subtrees (`moo/room/{id}`, `moo/thing/{id}`, `moo/exit/{id}`, players `moo/u/<subject>`).
   A generic `moo:look` base is inherited by all; `moo/room:look` overrides it for rooms; and
   `moo/thing/1005:look` overrides it for one object. Override is by **depth** (within a depth,
   literal-vs-wildcard is insertion-order — so base verbs live on collections, overrides go deeper).
   `look` returns a `via` the client surfaces (`⟐ … → resolved moo/room:look`).
   Files: `tools/to-objects.mjs`, `verbs/look*.js`, `scripts/seed.sh`, `web/moo.html`.
2. **Property-value inheritance (ADR-0031), host change.** `PropertyDef.default` was parsed but never
   read; now `prop_read` / `object.get-at` / the data-plane representation fall back to the resolved
   default. New `property-defaults` feature + `Registry::properties_for` + `OPT/PROPDEF-01` conformance
   + ADR-0031 + OpenAPI token. Demo declares an `aura` default on root `moo:examine`, surfaced by
   `examine.py`. Files: `host/src/wasm_exec/props.rs`, `…/data.rs`, `wasm_exec.rs`, `registry.rs`,
   `discovery.rs`, `openapi/x-restact-extension.schema.json`, `conformance/src/main.rs`.
3. **Custom per-object verbs + full grammar.** A bespoke `moo/thing/1007:poke` (the cockatoo),
   discovered + dispatched against the direct object (`tryOnObject`); `put <thing> in <container>` and
   `give <thing> to <player>` exercising `verb dobj prep iobj` + get-at on a 2nd object.
   Files: `verbs/poke.js`, `verbs/put.js`, `verbs/give.js`, `web/moo.html`.
4. **async-operations made real + owner-scoped.** `verbs/ritual.js` invoked with `Prefer:
   respond-async` (202 + `/operations/{id}`, polled). Host hardening: `Operation.owner`, a quota
   pre-check, and owner-scoped poll/cancel (non-owner → 404) + `AUTHZ/ASYNC-OWNER` conformance.
   Files: `host/src/app_state.rs`, `host/src/invoke.rs`, `host/src/main.rs`.
5. **The adversary's sandbox + metering visibility (capstone).** A client panel deploys hostile verbs
   through `@program` and shows each contained (loop→429, memory→killed, `fetch`/host APIs→undefined,
   undeclared compose→refused, secret→ACL-gated); per-call limits shown from discovery. Demo-only,
   `web/moo.html`.

**All gates green:** host unit tests **137/0**; **moo-smoke 57/0**; **browser e2e 21/0**;
**conformance 71/0 on BOTH backends** (incl. `OPT/PROPDEF-01`, `AUTHZ/ASYNC-OWNER`); OpenAPI validate
OK. New ADR `spec/decisions/0031-property-value-inheritance.md`. Docs updated (`DESIGN.md`,
`COVERAGE.md`). The session-6 detail below is retained for history.

## ✅ SESSION 6: session-5 deferred items RE-VERIFIED — all gates green

Session 5's four deferred items are committed (`851bb01` host D1/D2/D4, `0d1587f` runners+demo D3,
`b36da19` docs). Session 5 ended as a checkpoint — disk had filled mid-D4, the runner `.wasm`s were
cleaned, and the full gate plus the D4 process-isolation **runtime** path were never re-run. Session 6
ran the entire resume checklist from a clean state and **everything is green**:

- Rebuilt both runners (`build-js-runner.sh` QuickJS / `build-py-runner.sh` monty); py-runner
  sha256 `cb57fdbe…`. Host builds; **unit tests 136/0**.
- **moo-smoke 37/37**, **browser e2e 13/13** (multiplayer say + live-authored verb + SSE presence).
- **spike-smoke 203/0**, **conformance 69/0 on BOTH backends** (incl. `OPT/EVENT-PUBLISH`), OpenAPI
  validate OK.
- **D4 verified at runtime** (the one path session 5 never exercised): under
  `RESTACT_ISOLATION=process`, a worker-run verb's `event.publish` is captured into the
  `WireResponse` and re-published by the parent — both movement `onEnter` and guest `say`
  (`events:post`) arrive over SSE. With `RESTACT_DURABLE_EVENTS=1`, the SSE replay survives a host
  restart. (Repro: `/tmp/d4-verify.sh durable`, 6/6.)

Working tree is clean except the pre-existing `CLAUDE.md` ADR-range edit (not part of this work).
Nothing new to commit. The session-5 detail below is retained for history.

## ⏯️ SESSION 5: deferred items addressed — CHECKPOINT (now verified by session 6 above)

Worked the four deferred items the user selected. Disk filled mid-D4 (APFS purgeable space);
recovered. **The host code COMPILES and host unit tests pass (136/0)**, but the runner `.wasm`
artifacts were cleaned and the full browser/conformance gate was **not** re-run after the disk event —
so **re-verify after restart** (steps below). *(Session 6 did exactly this — all green.)*

- **D1 SSE timeout exemption** ✅ done + verified. `main.rs` replaces the blanket `TimeoutLayer` with a
  `from_fn` middleware that exempts `Accept: text/event-stream` (everything else still 408s). Verified
  earlier: SSE held 2.5s under a 1s timeout.
- **D2 `event=deny` knob** ✅ done + verified (403 on a denied publish). `DeployOptions.grant_event`
  threaded through `management.rs` (`?event=deny`), `types.rs`, `deploy.rs`, and all construction
  sites (`bootstrap.rs`, `wasm_exec/manage.rs`, `process_exec.rs`).
- **D3 guest `event.publish` + chat-over-SSE** ✅ done; verified BEFORE the disk event (moo-smoke 37,
  e2e 13, conformance 69). **Both runners** now target `plugin-object-compose-event` and expose
  `publish(topic,name,data)` (`examples/{js,py}-runner/src/lib.rs` + `Cargo.toml` + regenerated
  `bindings.rs`). MOO chat migrated: `verbs/events-post.js` publishes (room topic / recipient player
  topic); `web/moo.html` tails room + own-player SSE and the `events:feed` poll is removed;
  `verbs/go.js` already dropped manual broadcast. Conformance `OPT/EVENT-PUBLISH` added.
  ⚠️ **Runner `.wasm`s were deleted** (gitignored build artifacts) — rebuild them (step 1).
- **D4 process-isolation events + opt-in durable log** ⚠️ **code complete, COMPILES + unit-tested,
  but the process-isolation RUNTIME path is NOT yet verified.** `events.rs` gained capture mode
  (`start_capture`/`drain_captured`) + an opt-in durable log (`with_store`, gated by
  `RESTACT_DURABLE_EVENTS`); `process_exec.rs` `WireResponse.events` + parent republish; `main.rs`
  `run_worker` captures + drains; `wasm_exec/lifecycle.rs` builds the durable bus when enabled.

### Resume checklist (run in order; all should be green)
1. **Rebuild the runners** (deleted): `scripts/build-js-runner.sh` (needs cargo-component + the WASI
   SDK the rquickjs build fetches) and `scripts/build-py-runner.sh` (pure-Rust monty).
2. `cargo build -p restact-host` (already compiles) and `cargo test -p restact-host --bins` (136/0).
3. `moo-demo/scripts/moo-smoke.sh` → expect **57/57** (incl. SSE replay, `If-Match`→412, guest-publish
   chat, page, the onChange reactive profile). `node moo-demo/tests/moo-e2e.mjs` against a seeded host.
4. `./scripts/spike-smoke.sh` (274) and `./scripts/conformance-test.sh` → **76/0 both backends**
   (incl. `OPT/EVENT-PUBLISH`). `openapi/scripts/validate.py` (use a venv w/ pyyaml+jsonschema).
5. **Verify D4 (the one unverified path):** start a host with `RESTACT_ISOLATION=process` +
   `RESTACT_DATA_DIR=…`, seed, then over SSE on a room confirm a worker-run verb's publish arrives
   (e.g. `say` via `events:post`, or movement `onEnter`). Optionally `RESTACT_DURABLE_EVENTS=1` and
   confirm SSE replay survives a host restart.
6. **Commit** the deferred-items work. Suggested split: (a) host — D1/D2/D4 (`main.rs`,
   `management.rs`, `types.rs`, `deploy.rs`, `bootstrap.rs`, `wasm_exec/*`, `process_exec.rs`,
   `events.rs`, `conformance/src/main.rs`); (b) runners + demo — D3 (`examples/{js,py}-runner/*`,
   `moo-demo/verbs/events-post.js`, `moo-demo/web/moo.html`, `moo-demo/scripts/moo-smoke.sh`);
   (c) docs (`DEFERRED.md`, `moo-demo/{README,DESIGN,COVERAGE,STATE}.md`). Leave `CLAUDE.md` (it had
   pre-existing uncommitted edits — not mine).

### Disk note
Root volume filled during D4 from build artifacts + APFS local snapshots holding freed space as
*purgeable*. Recovered by deleting `target/` and caches. If it recurs: `cargo clean`, clear
`~/.cargo/registry/cache`, and `tmutil thinlocalsnapshots / <bytes> 4` (or a restart). The three
prior commits (`40fd553`/`d47f19a`/`4410fe1`) are safe; session-5 work is **uncommitted** (survives a
restart as working-tree changes).

## ✅ SESSION 4: events/hooks host feature (ADR-0039) + demo showcase — all green

> **Reconciled on merge into `main`:** the host now ships ONLY the general data-plane lifecycle hooks
> `onCreate`/`onChange`/`onDelete`. The MOO-specific `onEnter`/`onLeave`/`onLook` were removed from the
> host (it stays general for REST/ACT) and re-expressed in the demo: movement publishes room presence
> from `go.js`; the reactive profile is a general `onChange` hook. ADRs renumbered 0029/0030/0031 →
> 0038/0039/0040. The notes below are corrected to that state.

Added the server-initiated-invocation tier and used it in the demo:
- **Host (ADR-0039, implementing ADR-0014):** the general `on<Event>` lifecycle hooks
  (onCreate/onChange/onDelete) fired under **registrant authority**, depth-capped; the gated
  `event.publish` capability (`wit/event.wit`, new superset world `plugin-object-compose-event`); the
  host **auto-publishes** lifecycle events; **SSE** on the topic path (`Accept: text/event-stream`).
  Plus **data-plane conditional requests** (ETag / `If-Match`→412). Two new feature tokens
  (`lifecycle-hooks`, `event-subscriptions`), suppressible via `RESTACT_LIFECYCLE_HOOKS`/`RESTACT_DISABLE_EVENTS`.
  Conformance: `OPT/HOOK-ONCREATE`, `OPT/HOOK-NO-FAIL-TRIGGER`, `OPT/EVENT-SSE-GATE`.
- **Demo:** movement now **publishes** `onEnter`/`onLeave` from `go.js` (general `event.publish`, no
  host MOO concept), **pushed over SSE** (EventSource per room, "live" indicator); the `@program` panel
  preloads an **onChange reactive profile** on your own object; a discovery-driven **Verbs catalog** +
  **`@show`** (read code/policy/meta); `describe` uses **If-Match** and `create`/`dig` use
  **Idempotency-Key**. Identity
  labels are now the in-world names (Ari/Bex/Wizard). New docs: `COVERAGE.md` + philosophy in README.
- **Deferred (DEFERRED.md):** guest `event.publish` from the JS/Python tiers (needs a runner rebuild —
  so chat still uses `events:post`/`events:feed` poll; presence is SSE); events under process
  isolation; SSE/outer-timeout exemption (EventSource reconnects with Last-Event-ID meanwhile).

**Tests (all green):** moo-smoke 36/36, e2e 13/13 (browser), host unit 135, spike-smoke 203,
conformance 68 (both backends), OpenAPI validate. NOT committed (CLAUDE.md: commit only when asked).

## ✅ SESSION 3: idiomatic rework COMPLETE — all phases done, all tests green

The MOO was rebuilt to use the REST/ACT spec **as purely as possible**: each MOO object is a real
REST/ACT noun (`moo/{id}`, players at `moo/u/{subject}`), verbs bind to entity patterns, mutations are
real `GET`/`PUT`/`POST` per-object calls, and authorization (ownership, `role:wizard`, `exec=owner`)
is host-enforced. JavaScript **and** Python verb tiers are both used. Run:
`moo-demo/scripts/run.sh` → `http://127.0.0.1:8080/moo`.

**Tests (all green):**
- `moo-demo/scripts/moo-smoke.sh` — **27/27** HTTP assertions (self-contained; JS+Python).
- `node moo-demo/tests/moo-e2e.mjs` — **9/9** multi-user browser checks (needs `npm i -D playwright`
  + a running host).
- Host CI for the one host change: `./scripts/spike-smoke.sh` (203/0), `./scripts/conformance-test.sh`
  (65/0 both backends), `openapi/scripts/validate.py` — all pass.

NOT committed yet (CLAUDE.md: commit only when asked).

## The one host change (ADR-0029)

`GET /v1` gained AIP-160 `filter=key=value` + AIP-161 `read_mask=a,b` (the "what's in this room?"
query). Additive, discovery-gated (`object-query` feature), ACL-safe (reuses `object_get`). Touches:
`host/src/object_list.rs`, `host/src/main.rs`, `host/src/discovery.rs`,
`openapi/x-restact-extension.schema.json`, `spec/decisions/0029-object-collection-query.md`,
`spec/draft-byrd-restact-protocol-00.md`, `conformance/src/main.rs` (`OPT/OBJQUERY-01`). Everything
else is demo-side, using the protocol as-is.

## Architecture (see DESIGN.md for the full version)

- **Nouns:** `moo/{id}` (rooms/things/exits), `moo/u/{subject}` (players, path derived from identity →
  first-writer owns own object), `events` (shared `log:<room>` stream), `registry` (`next` id counter),
  `meta` (world config + `role:wizard` ACLs).
- **Verbs (entity patterns):** `moo/{id}:look` (fn), `moo/{id}:examine` (**Python** fn), `moo/{id}:take`/
  `:drop` (action), `moo/u/{id}:go` (action), `moo/{id}:recycle` (action, `exec=owner`). Fixed verbs:
  `events:post`/`events:feed`, `registry:allocate`, `moo:parse`, `meta:config`.
- **Three techniques** that make per-object work without lifting the host's exact-match-compose /
  single-object-write limits: (1) self-mutation verbs (each writes only its bound object), (2) a fixed
  `events:post` as the one shared-effect compose target (exact-name), (3) parse-don't-dispatch (client
  resolves nouns via the query and issues the real REST call).
- **Authorization:** per-creator ownership = undeclared props + first-writer (data-plane 403);
  `role:wizard` = *declared* ACLs on `meta` (because declared-`owner` = verb-declarer, not object
  owner — a real model subtlety, documented in DESIGN.md); `exec=owner` admin verb; in-verb
  `caller.subject()` guard on `go`.

## Key files

- Verbs: `moo-demo/verbs/{look,take,drop,go,recycle,events-post,events-feed,allocate,parse,meta-config}.js`
  + `examine.py` + `_lib.js` (per-object helpers; served as `/moo-lib.js` for @program).
- Seed: `moo-demo/tools/to-objects.mjs` → `seed/objects.json`; `scripts/seed.sh` (deploys verbs,
  declares meta ACLs, PUTs nouns, mints wizard token with `roles:["wizard"]`).
- SPA: `moo-demo/web/moo.html` (parse-don't-dispatch client; queries for contents/inventory/who;
  @program authors JS or Python; deploy adds `calls=events:post` so authored verbs can broadcast).
- `scripts/run.sh` (now requires both runners), `scripts/moo-smoke.sh`, `tests/moo-e2e.mjs`,
  `DESIGN.md`, `README.md`.

## Gotchas learned this session

- **monty (Python runner) local-slot bug:** assigning a host-bridge call result (e.g.
  `caller.subject()`) to a *new* local *after* ≥2 locals already exist mis-slots an earlier local
  (`NameError`). Workaround: read `caller.subject()` **first**, before other locals. See `examine.py`.
- **Declared-property `owner` ≠ object owner.** In a declared ACL, `owner` matches the verb-declarer's
  owner (fixed at deploy), not the per-instance `$owner`. Per-creator gating therefore uses *undeclared*
  props (first-writer-owns, enforced only on the data-plane PUT path, not the verb `obj.set` path).
- **Authored verbs that broadcast** need `calls=events:post` in their deploy (the SPA adds it).
- cargo still needs `. "$HOME/.cargo/env"` prefix on this box. Disk was tight — freed via
  `brew cleanup` + clearing `~/Library/Caches/Homebrew/downloads`.
