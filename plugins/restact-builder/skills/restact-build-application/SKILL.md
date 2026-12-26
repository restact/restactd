---
name: restact-build-application
description: Build a whole application on a REST:ACT host by seeding it over HTTP — objects, verbs, policies. Use when writing a seed/bootstrap script for a restact deployment, modeling an app as objects plus bound verbs, or working under RESTACT_OBJECT_BINDING=strict where verbs may only bind to existing owned objects. Covers the seeding order invariant (preflight features → create objects owner-first → bind verbs → set property ACLs/policies → idempotent reset), why strict binding forces PUT-then-bind, shared-library concatenation for JS/Python source verbs (no module system), entity/{id} ancestor-walk inheritance, and the moo-style application pattern. Includes a feature-preflight script and an annotated seed template.
---

# Building an application on REST:ACT

> If the restactd repo is checked out, prefer its canonical docs (`docs/`) — the references bundled here are self-contained distillations for when it is not.

An application here is not a monolith — it is **objects** (server-side data at `/act/<path>`)
with **verbs** bound to them (`GET /act/obj:fn`, `POST /act/obj:action`) plus the **policies**
that gate both. You build it by seeding those over plain HTTP against a running host. This
skill is the seeding discipline; the raw request mechanics (tokens, `POST /act/modules`) are
the `restact-publish-verbs` skill (restact-client plugin, if installed).

## The seeding order invariant

Seed in this order — each step depends on the previous, and the order is what makes the
script safe under every object-binding mode:

1. **Preflight the host's features.** Fail fast, by name, if the host doesn't advertise what
   the app needs. Run `scripts/preflight.sh <base> --require <feature>... --require-lang
   <mime>...` — it parses `/.well-known/restact` and prints an OK/MISSING table, exit 1 on
   any gap. (A missing feature = host built/configured without it; a missing language = no
   runner, so a source upload of that type returns `415`.)
2. **Create objects owner-first** with `PUT /act/<path>` — prototypes/system objects first,
   then every per-object noun, all owned by the seeding principal (the "wizard").
3. **Bind verbs** with `POST /act/modules?verb=<obj>:<verb>&kind=...`. Generic base verbs on a
   collection are inherited by every object beneath; more-specific definitions override by
   depth (the ancestor walk). **A new verb is born owner-only** (feature `verb-private-default`,
   ADR-0108): pass `&exec=public` for every verb the app's other users must call, or they get
   `403`; omit it only for admin-only verbs. Finer grants go through `PUT /act/<obj>:<verb>/policy`.
4. **Set property ACLs and object `$policy`** with `PUT /act/<obj>:<verb>/props` and data-plane
   `$policy` writes — *after* the verbs exist (a property ACL is declared on its carrier verb).
5. **Register schedules/subscriptions** and any per-role config last.

Make the whole script **idempotent**: re-running it must converge, not duplicate. Delete
existing owner-scoped registrations by id before re-registering; a counter (allocator, `next`)
must never roll backward on a re-seed (keep `max(live, seed)`).

## Why object-first — strict binding

Under `RESTACT_OBJECT_BINDING=strict` a verb may be deployed **only on an object that already
exists AND is owned by the deployer, who may write it** (ADR-0030);
`implicit` treats the planes as independent. Object-first ordering works under **both**
modes — so write the seed object-first even if you target `implicit` today, and it stays
portable. Everything the seed creates is owned by the seeding principal, so that principal can
bind the shared prototype verbs; per-object verbs bind to their concrete nouns, which exist by
then. `DELETE /act/<obj>` cascades to every verb anchored at the object + shared state under `strict`, and is
`409` while one of them runs as its owner or has the invoker grant (delete that verb's code first), or, with objects stored below, has a `shared` or not publicly readable data property (declare it open with `PUT …/props` first). `?_cascade=refuse` (feature `delete-refuse-cascade`) refuses it while any verb would go.

## Shared-library concatenation for script verbs

The JS and Python tiers have **no module system** — a source verb is one self-contained file
defining `invoke(input)`. To share helpers across verbs, **concatenate** a `_lib.js` (or
`_lib.py`) ahead of each verb's own source at deploy time:

```sh
body="$(cat "$LIB" "$VERBS/${base}.js")"     # lib first, then the verb
curl -X POST -H 'Content-Type: text/javascript' -H "Authorization: Bearer $TOK" \
  --data-binary "$body" "$B/act/modules?verb=${enc}&kind=${kind}&lang=text/javascript"
```

Keep the library free of a trailing `invoke` so the verb file supplies it. See
`references/seed-template.sh` for the full `deploy_js`/`deploy_py`/`put_obj`/`mint` helpers.

## Idempotent reset

If the host advertises `admin-reset` (enabled by `RESTACT_ADMIN_RESET=<matcher>`), a clean
re-seed is: probe discovery for the token → `POST /admin/reset` as an admitted principal (wipes
ALL tenant state, re-runs the startup wiring and `RESTACT_SEED_DIRS` seeding) → re-run the idempotent seed onto the clean
slate. Without the feature, the seed's own idempotency is the only reset — groom strays with
individual `DELETE`s. Treat the seed script + its object data file as the app's restorable
checkpoint (stamp the data file with a format version so a stale/foreign file is refused).

## Non-negotiable rules

- **Preflight before you seed.** A half-seeded app on a host missing a feature is worse than a
  fast failure. `scripts/preflight.sh` is the gate.
- **URL-encode `{`/`}` in routes** — `{id}` must be `%7Bid%7D` (curl's glob expansion mangles a
  bare `{id}` unless you also pass `-g`).
- **Auth posture matters.** With any auth configured (M3), an anonymous caller may not MUTATE
  (deploy, management writes, data-plane PUT/DELETE → `401`); mint a token for the seeding
  principal. With no auth the deployment is intentionally open and anonymous may write.
- **Design the object model first**, then the verbs — see `references/app-architecture.md`
  (function vs action taxonomy, entity/{id} inheritance, props vs verb state, runs_as owner vs
  caller, role/group token design, the browser-SSE same-origin caveat).

## Related skills

- **restact-rust-verb-sdk** (this plugin) — authoring the compiled Rust verbs a seed deploys.
- **restact-embed-host** (this plugin) — native primitives an uploaded verb composes.
- **restact-host-config-deploy** (this plugin) — the `RESTACT_OBJECT_BINDING` / `RESTACT_ADMIN_RESET`
  knobs this seed depends on; `../restact-host-config-deploy/references/config-cheatsheet.md`.
- **restact-publish-verbs** (restact-client plugin, if installed) — the deploy/token HTTP mechanics.
