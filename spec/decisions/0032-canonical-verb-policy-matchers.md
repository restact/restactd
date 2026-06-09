# ADR-0032 — Canonical verb-policy matchers (`role:`/`group:`/`scope:`/`claim:`) + `Principal.groups`

- Status: accepted
- Date: 2026-06-07

## Context

[ADR-0007] set out a rich authorization-subject vocabulary and explicitly said "define rich,
implement a subset." The subset shipped: **verb policy** ([ADR-0017]) was the MOO simple profile —
each action (`read`/`execute`/`write`) had a `Visibility` of `public` (anyone) or `owner` (the verb's
owner). Meanwhile the **canonical subject matchers** (`public`/`owner`/`sub:`/`role:`/`scope:`/
`claim:`, the `Subject` enum) were implemented and already back **per-property ACLs** ([ADR-0020]) and
the object-level `$policy` ([ADR-0031]). So a deployer could gate object *data* by role/scope/claim,
but could only gate a *verb* by public/owner.

This pairs directly with [ADR-0026] Phase 2 (generic OIDC/JWKS verification): once a real IdP delivers
genuine `roles`/`groups`/`scopes`, verb policy should be able to use them. Two gaps remained: verb
policy couldn't express them, and the `group:` matcher didn't exist at all (the `groups` claim is
multi-valued, which the scalar `claim:<k>=<v>` map can't represent).

## Decision

**1. Verb policy uses the full canonical matcher vocabulary, as OR-lists.** `Policy.{read,execute,
write}` change from a single `Visibility` to a `Vec<Subject>`: each action is a list of canonical
matchers, and `Policy::allows(action, principal)` grants iff **some** matcher in the list admits the
principal (default-deny; an empty list admits no one). This is exactly the model `PropAcl` and
`ObjectPolicy` already use, so the engine (`Subject::matches`) is shared and the three policy surfaces
now speak one vocabulary. `public`/`owner` remain the defaults (`read`/`execute` = `[public]`,
`write` = `[owner]`) and the common case. The external `Policy::allows()` API is unchanged.

**2. New `group:<g>` matcher + `Principal.groups`.** A dedicated `groups: Vec<String>` on `Principal`
(not a scalar claim, since groups are multi-valued), populated from a `groups` claim on both the HS256
([ADR-0017]) and OIDC ([ADR-0026]) paths, and from a new `RESTACT_TRUSTED_GROUPS_HEADER` on the
trusted-forwarded-identity path (symmetry with `RESTACT_TRUSTED_ROLES_HEADER`/`_SCOPES_HEADER`).
`Subject::Group(g)` matches against it. The `groups` value is propagated to the process-isolation
worker in `WireRequest`, so matchers behave identically on both executor backends.

**3. Backward-compatible wire + storage format.** The persisted `DeploymentRecord.{read,execute,
write}` change from `String` to `Vec<String>`, but a custom `de_string_or_vec` deserializer loads a
pre-existing single-string record (`"public"`) as a one-element list — **no migration step**. The
management plane (`PUT …/policy`) accepts either a bare matcher string or an array of matcher strings
per action; `GET …/policy` renders a single matcher as a string and a multi-matcher list as an array.
So the simple case looks exactly as before on the wire. Parsing stays **fail-closed**: an unrecognized
matcher (`"Owner"`, `claim:` without `=`, an unknown prefix) or an empty list is a `400`
(`Subject::try_parse`), never a silent deny-all or open-up. On the lenient persisted-record load path,
an unknown token parses to `Subject::Never` (denies), never to public.

This stays **deployment/authorization config, not a protocol capability**: verb policy is not in the
discovery document, so there is no conformance change. The `subjectMatcher` schema in the `x-restact`
OpenAPI extension gains `group:` (it already governed the per-property ACL / `$policy` matchers).

## Rationale

- Unifying verb policy onto `Vec<Subject>` reuses the audited `Subject::matches` engine and gives all
  three authorization surfaces (verb, per-property, object) one vocabulary and one mental model.
- OR-lists are the minimum needed to express the common "either of these roles" case without inventing
  a role/group that unions them; AND-semantics is intentionally out of scope (compose matchers via the
  IdP's claims instead).
- A dedicated `groups` field (vs `claim:groups=…`) is the correct shape for a multi-valued claim and
  matches how `roles`/`scopes` are already handled.
- The string-or-array shim keeps every existing deployment manifest, management client, and test
  working unchanged while enabling the richer form — the same "simple stays simple" posture as the
  rest of the profile.

## Consequences

- `host/src/policy.rs`: `Visibility` is removed (its public/owner semantics are now `Subject::Public`/
  `Subject::Owner`); `Policy` holds `Vec<Subject>`; `Subject` gains `Group` + `try_parse` (strict).
  `host/src/auth.rs`: `Principal.groups` + `TrustedHeaders.groups_header`. `host/src/store.rs`:
  `DeploymentRecord` policy fields are `Vec<String>` with `de_string_or_vec`. `management.rs`,
  `wasm_exec/{deploy,lifecycle}.rs`, `process_exec.rs`, `main.rs` updated accordingly.
- Covered by `policy.rs`/`auth.rs` unit tests (group matcher, OR-list allow/deny, strict parse,
  groups extraction), an `http_tests.rs` integration test (role OR-list + group via the management
  plane + invocation, string↔array round-trip, 400 on bad/empty), and the black-box `auth-test.sh`
  canonical-matchers section.
- **Roll-forward only across this change.** A new host writes a multi-matcher action as a JSON array;
  an *older* binary (whose `DeploymentRecord` field is still a `String`) cannot deserialize that array
  and will refuse the record (the safe direction — it never misreads an OR-list). So once any verb uses
  a multi-matcher policy, downgrading the host is unsupported; re-policy affected verbs to a single
  matcher first, or roll forward. A persisted *empty* action list loads as deny-all (fail-closed,
  recoverable by the owner via `PUT …/policy` since `write` keeps its own list) rather than
  re-defaulting open. Both are documented in `docs/configuration.md`.
- A verb owner who re-policies `execute` to a role/group list **no longer implicitly retains execute**
  unless they also match it — `execute:[role:editor]` denies the owner-without-the-role. `write`
  still defaults to `[owner]`, so the owner can always re-policy. This is intended (the policy author
  chose role-based execute) and documented in `docs/http-api.md`.

[ADR-0007]: 0007-authorization-policy-with-moo-profile.md
[ADR-0017]: 0017-auth-depth-reference-host.md
[ADR-0020]: 0020-declared-data-properties.md
[ADR-0026]: 0026-frontend-agnostic-identity-seam.md
[ADR-0031]: 0031-object-policy-inheritance-accessors.md
