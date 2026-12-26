# Seeding playbook

The step-by-step of standing an application up on a running host. Pairs with
`seed-template.sh` (the runnable skeleton) and `scripts/preflight.sh` (the gate). Distilled
from a production seed script.

## The invariant, expanded

### 0. Preflight — fail fast, by name

Never seed onto a host that can't run the app. Fetch `/.well-known/restact` and assert every
required feature token and source language up front:

```sh
scripts/preflight.sh "$B" \
  --require schedules --require runs-as-owner --require prop-matchers \
  --require-lang text/javascript --require-lang text/x-python
```

The script prints an OK/MISSING table and exits 1 on any gap. Interpreting a miss:

- **A missing feature** — the host was built or configured without it (a Cargo feature off, an
  env kill-switch set). Enable it host-side (see restact-host-config-deploy) or drop the
  dependency.
- **A missing source language** — no runner is installed for it, so a source `PUT`/`POST` of
  that MIME returns **`415`**. Install/point at the runner (`RESTACT_JS_RUNNER_WASM` /
  `RESTACT_PY_RUNNER_WASM`) or author those verbs in another supported language.

### 1. Mint the seeding principal's token

With auth on (`RESTACT_JWT_SECRET`), an anonymous caller **may not mutate** (M3): deploy,
management-plane writes, and data-plane `PUT`/`DELETE` return `401`. So mint a bearer for the
seeding principal ("admin"/"wizard") with `restactd token mint` and use it for every write. The token's `roles` map to
`Principal.roles`, so `role:admin` property ACLs and admin verbs are enforced by the host. Use
the same secret the host runs with. (With no auth configured the host is intentionally open and
anonymous may write — but seed with a token anyway so the app is portable to an authed host.)

### 2. Create objects owner-first

`PUT /act/<path>` each object, all owned by the seeding principal:

1. Prototype/collection roots (`app`, `app/widget`) and system objects (`system`, `registry`).
2. Every concrete per-object noun the app needs.

This ordering is what makes the seed **strict-binding-safe** (see below). The first writer of an
object owns it (`$owner`) and only the owner may write its *undeclared* properties.

### 3. Bind verbs

`POST /act/modules?verb=<obj>:<verb>&kind=function|action[&lang=...][&calls=...][&runs_as=owner][&exec=public]`.

**A new verb is born owner-only** (ADR-0108, discovery feature `verb-private-default`): `read`,
`execute` and `write` all start as `owner`, the seeding principal. A seed that deploys with no
`exec` leaves every non-admin user with `403` on an auth host. Pass `exec=public` on each verb the
app's users must call (it sets `execute` only), and choose per verb — admin-only verbs omit it.
Finer grants: `PUT /act/<obj>:<verb>/policy`. An owner re-deploy keeps the verb's policy, so
re-running the seed does not reset it. Older hosts (no token) were public-execute and ignore the
choice.

- A **generic base verb** on a collection (`app:view`) is inherited by every object beneath it
  via the ancestor walk; a **more-specific definition** (`app/widget:view`, `app/widget/1001:view`)
  overrides it by depth. This is the core inheritance idea — one deployment serves a whole subtree.
- A **composing verb** must declare every call edge (`&calls=system:log`); an undeclared edge is
  `403` at invoke. A `function` may only call functions. Each edge's kind is recorded when the caller
  is deployed, so redeploy callers after a callee changes kind.
- A **`runs_as=owner`** verb executes with its owner's authority (setuid-style) — for a curated
  mutation any caller may trigger but only the owner's authority may perform.

### 4. Set property ACLs + object `$policy` — after the verbs exist

A declared property's ACL lives on its **carrier verb**: `PUT /act/<obj>:<verb>/props` with a JSON
object `{"dataProperties": [{name, acl:{read:[...], write:[...]}, ...}]}` (a bare array is `400`). Matchers are the canonical vocabulary
(`public`, `owner`, `sub:`, `role:`, `group:`, `scope:`, `claim:k=v`, and per-instance `prop:<name>`).
An object baseline `$policy` (`{read,write,delete,publish}`) is written on the data plane. A verb publishes
to an object only if its `publish` list, else the host default (the owner and the owner's code), admits it, and
with nothing stored and no anchor above it a path has no owner, so create topic objects first, with their lists, using the credential that should own them; **a `$policy`
dimension write REPLACES that dimension's list**, so include every matcher you still want.

### 5. Register schedules/subscriptions + role config last

`POST /act/schedules` (interval → target action) and `POST /act/subscriptions` (topic+event →
target action). Both are owner-scoped and capped per tenant.
A subscription's topic object must already exist and be readable by the registering principal
(else `404`; ADR-0110), so create the topic objects first.

## Idempotency — the re-seed must converge

- **Objects/verbs/props** — `PUT`/`POST` are naturally convergent (a re-`PUT` overwrites).
- **Registrations** — `POST` creates a *new* one each time, so **delete this principal's existing
  registrations by id first** (enumerate via `GET /act/schedules` / `GET /act/subscriptions`), then
  re-create. Otherwise a re-seed multiplies them and hits the per-tenant cap.
- **Monotonic counters** — an allocator's `next` must never roll backward: read the live value and
  keep `max(live, seed)`, or a re-seed reissues ids for objects that still exist.

## Reset (optional, if `admin-reset` advertised)

`RESTACT_ADMIN_RESET=<matcher>` enables `POST /admin/reset`. A clean rebuild: probe discovery for
the `admin-reset` token → `POST /admin/reset` as an admitted principal (wipes ALL tenant state,
re-runs the startup wiring and `RESTACT_SEED_DIRS` seeding — restart-over-fresh-data-dir equivalence, though the event `seq`
survives for SSE cursors; it answers `409 conflict` while a checkpoint runs, so retry) → re-run the idempotent seed. Without the feature, the seed's own
idempotency is the reset; groom prior-session strays with individual `DELETE`s. On PostgreSQL the reset is not atomic across nodes: stop the other nodes and have no management writes in flight, reset on one, then restart them.

Treat the seed script + its object-data file as the app's **restorable checkpoint**. Stamp the
data file with a format version and have the seed refuse a stale/foreign file (the
un-self-identifying dump is the cautionary tale).

## Common failure codes while seeding

| Code | Meaning while seeding |
|---|---|
| `401` | Mutating anonymously on an authed host (M3) — mint and send a token. |
| `403` | Not the owner (strict-mode bind on an object you don't own), or an undeclared compose edge, or an ACL denial. |
| `409` | `strict` object binding: deploying a verb on a missing object. Create the object first. |
| `415` | No runner for the source language. Check `acceptedSourceLanguages`. |
| `422` | A source verb that doesn't parse (`invalid-source`) — fix the syntax. |
