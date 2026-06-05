# moo-demo — Session State / Handoff

**Last updated:** 2026-06-05 (session 4 — lifecycle hooks + events + self-describing demo).
**Branch:** `moo-demo`.

## ✅ SESSION 4: events/hooks host feature (ADR-0030) + demo showcase — all green

Added the server-initiated-invocation tier and used it in the demo:
- **Host (ADR-0030, implementing ADR-0014):** convention `on<Event>` lifecycle hooks
  (onCreate/onChange/onDelete/onEnter/onLeave/onLook) fired under **registrant authority**; the gated
  `event.publish` capability (`wit/event.wit`, new superset world `plugin-object-compose-event`); the
  host **auto-publishes** lifecycle events; **SSE** on the topic path (`Accept: text/event-stream`).
  Plus **data-plane conditional requests** (ETag / `If-Match`→412). Two new feature tokens
  (`lifecycle-hooks`, `event-subscriptions`), suppressible via `RESTACT_DISABLE_HOOKS`/`_EVENTS`.
  Conformance: `OPT/HOOK-ONCREATE`, `OPT/HOOK-NO-FAIL-TRIGGER`, `OPT/EVENT-SSE-GATE` (68 total).
- **Demo:** movement now fires host `onEnter`/`onLeave` (go.js dropped its manual `post()`), **pushed
  over SSE** (EventSource per room, "live" indicator); the `@program` panel preloads an **onLook
  reactive profile** on your own object; a discovery-driven **Verbs catalog** + **`@show`** (read
  code/policy/meta); `describe` uses **If-Match** and `create`/`dig` use **Idempotency-Key**. Identity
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
