# TODO

Prioritized deferred work selected for implementation, ranked by importance to a complete,
production-ready implementation. Sourced from [`DEFERRED.md`](DEFERRED.md); see the linked ADRs for
full context.

> Note: "Cryptographic signing + transparency log" was intentionally left out for now.

## Tier 1 — Production auth (highest leverage)

- [x] **1. Generic JWT verification (RS256/ES256 + JWKS / OIDC)** — [ADR-0026](spec/decisions/0026-frontend-agnostic-identity-seam.md) Phase 2 — **DONE** (`host/src/oidc.rs`; `jsonwebtoken` + `ureq`/rustls JWKS fetch behind an injectable seam; alg pinned from the JWK, audience mandatory, `iss`/`aud`/`exp`/`nbf`/`iat` fail-closed; HTTPS-enforced + throttled JWKS cache; `scripts/oidc-test.sh`)
  - The auth *model* (identity → principal → MOO policy → runs-as-caller) is built and CI-tested, but
    only with HS256 + shared secret or a trusted forwarded-identity header. No real IdP can be plugged
    in today.
  - **Where:** additive, behind the same ordered identity chain in `authenticate_request` /
    `auth::authenticate()`. Config `RESTACT_OIDC_ISSUER` / `RESTACT_OIDC_JWKS_URL` /
    `RESTACT_OIDC_AUDIENCE` (audience **must** be validated) / `RESTACT_OIDC_JWT_HEADER` /
    `RESTACT_OIDC_SUBJECT_CLAIM`. Cache JWKS (TTL + refetch on unknown `kid`, fail-closed), pin
    RS256/ES256 per JWK, verify `iss`/`aud`/`exp`/`nbf`/`iat` (fail-closed on zero clock), reuse
    `auth.rs:scalar_claims`. Adds an RS256/JWKS verifier + an HTTPS client. Supersedes Phase 1's trust
    assumption (config-only switch).

- [x] **2. Canonical verb-policy matchers (`role:`/`scope:`/`claim:`/`group:`)** — **DONE**
    ([ADR-0032](spec/decisions/0032-canonical-verb-policy-matchers.md)). Verb policy generalized from
    the MOO `public`/`owner` subset to `Vec<Subject>` OR-lists over the full canonical vocabulary
    (shared with per-property ACLs + object `$policy`), behind the unchanged `Policy::allows()` API;
    new `group:` matcher + `Principal.groups` (HS256/OIDC `groups` claim + `RESTACT_TRUSTED_GROUPS_HEADER`).
    Backward-compatible wire/storage (single matcher = string, list = array), fail-closed parse.

## Tier 2 — Complete the object / capability model

- [x] **3. Object-data capability: `list` + `set-at` + binary values** — [ADR-0033](spec/decisions/0033-object-capability-shape-and-set-at.md) (ADR-0023 increment)
  - **DONE (list + set-at):** `shape`/`shape-at` enumerate an object's full shape — readable
    **properties** + readable direct **children** + invokable **verbs** (`list` is a reserved WIT
    keyword, so the funcs are `shape`/`shape-at` over an `object-shape` record); `set-at` does the
    arbitrary-path write with cross-object write-policy intersection (reuses the data-plane write core
    extracted onto `ExecCtx` — confused-deputy-safe, runs-as-caller). Exposed in the Rust component +
    JS + Python tiers; tested on both executor backends.
  - **Deferred:** binary (non-UTF-8) property values — needs new `*-bytes` WIT methods + a binary
    storage encoding; tracked in [`DEFERRED.md`](DEFERRED.md). The most invasive + lowest-value of the
    three (most data is text/JSON).

- [x] **4. Object ownership transfer / grant + readable `$policy`** — **DONE**
    ([ADR-0034](spec/decisions/0034-object-ownership-transfer-and-raw-policy.md)). Ownership **transfer**:
    `PUT /v1/<obj> {"$owner":"<subject>"}` reassigns `$owner`, gated **owner-only** (a delegated
    write-manager cannot seize it — *grant* is `$policy.write`, *transfer* is `$owner`). The
    owner-visible `$policy` read shipped in ADR-0031 (`?meta=policy` returns the effective policy +
    `$owner`); this adds the **raw** view (`?meta=policy&raw=1`) distinguishing an explicitly-set
    dimension from a default-by-omission. Tested on both executor backends.

## Tier 3 — Large optional feature

- [ ] **5. Events / triggers / scheduling** — [ADR-0014](spec/decisions/0014-events-triggers-scheduling.md)
  - Server-initiated invocation: lifecycle hooks, subscriptions, schedules. Unlocks the flagship
    `profile-interaction` demo. **Optional in the draft** — its wire format is reserved for a future
    profile; a conformant server need not implement it.
  - **Where:** new `event` capability interface (publish) + subscription/schedule resources; runs
    through the existing invocation path with the registrant's attenuated authority.
  - Follow-on: **`profile-interaction` example** — `onEnter`/`onPoke` lifecycle hook + a visitor-facing
    verb, once events land. (Authority mechanics already proven by `scripts/auth-test.sh`.)

## Tier 4 — Ecosystem & ergonomics

- [ ] **7. Reusable `restact-sdk` guest crate**
  - A `Verb` trait + `log`/`compose` helpers + an `export_verb!` macro. Authoring works today via the
    `cargo-component` examples; this lowers the barrier. Blocked on a `wit-bindgen` 0.44 snag
    (`pub_export_macro` double-defines the world cabi macro) — a focused integration task.
  - **Where:** `sdk/rust/` using `wit-bindgen`'s reusable cross-crate export.

- [ ] **8. Remaining accessors (`:set`, `:list`) + Collections / JSON:API representation**
  - [ADR-0031](spec/decisions/0031-object-policy-inheritance-accessors.md) shipped
    `:get`/`:update`/`:create`/`:delete`. Remaining: single-property `:set` and
    collection-enumeration `:list` accessors, plus the broader Collections / JSON:API representation
    feature (draft §Collections, §Representations).
  - **Where:** new advertised `featureToken`s + handlers.
