---
status: accepted
summary: >-
  Secret values live in an external backend behind a host-internal SecretsBackend trait (file or OpenBao), never in the object store. A configured mount pattern is natively mediated over the ordinary data plane: PUT {"value"} forwards the value, only metadata persists, references are born owner-only, and no path returns a value. Advertised as secrets-management.
---
# ADR-0087 — External secrets backend and the natively mediated secrets mount (feature `secrets-management`)

Amended by [ADR-0161](0161-http-shaped-verbs-in-the-reference-host.md): webhook verification is a second caller of `SecretsBackend::resolve`, behind a 30-second key cache.

- Env flags: `RESTACT_SECRETS_URL` + `RESTACT_SECRETS_MOUNT` (both-or-neither; unset by
  default — unset means the feature does not exist); `RESTACT_SECRETS_TOKEN_FILE` (OpenBao
  adapter only)
- Feature token: `secrets-management` (Specification Required registry addition)
- Cargo feature: `openbao` (the `postgres` precedent — the default build gains zero
  dependencies)
- Extended by [ADR-0094](0094-mediated-outbound-call.md): its host-side splice-and-send call is
  `resolve()`'s only consumer and returns no value. The "no value-returning path" clause below
  stands verbatim.

## Context

A downstream consumer needs user/app-level secrets — a Stripe key, a service token an app's verbs
use — to exist as named, governed, rotatable resources. They have no other home in the stack.

**Why the values must not live in the object store:**

1. The store is the plane untrusted verbs read and write. The `object` capability gives any
   granted verb `get-at` over any path its runs-as-caller can read (Objects draft §Object Data Access);
   one policy mistake turns a data-disclosure blast radius into a credential-disclosure one. A
   verb's only outputs are catalog documents and object writes — both client-readable, both
   exfiltration channels for a value and nothing else.
2. Backups would carry values. The deliberate posture is the opposite: the JWT-secret env file is
   not in the data directory and a restore does not carry it; values-in-objects silently reverses
   that for every user secret.
3. At-rest encryption, audit, rotation/versioning, and lease semantics are ecosystem problems
   with mature open-source answers; rebuilding even the KV subset means owning key management,
   memory hygiene, and audit formats forever.

**Why this is host structure plus one token, not new protocol grammar.** The founding draft
leaves storage implementation-defined (draft §Consistency), and this host already ships the
idiom: `trait Store` (`host/src/store.rs`), `trait EventTransport` (`host/src/events.rs`),
env-selected with a fail-fast boot check (ADR-0050). The protocol-visible surface reduces
entirely to founding mechanisms: standard HTTP methods on object paths (draft §"Object data (the
noun)"), accessor mediation (Objects draft §Active Properties), `$policy` evaluation by the
one authorization engine (draft §Authorization and Identity, Objects draft §Prefix-inherited object policy),
collection listing, lifecycle events, Problem Details, and one new feature token.

**The scope fact: no guest ever holds a value.** `wit/world.wit` has no sockets and no
filesystem by design. There is **no value-returning path anywhere**: values are consumed only
host-side at the point of use, through `resolve()` (the sole consumer is the ADR-0094 mediated
outbound call).

## Decision

### D1 — The `SecretsBackend` trait (host structure)

A host-internal trait in the shipped `Store`/`EventTransport` idiom (sync `io::Result`,
`Send + Sync`, `ping()`, `label()`):

```rust
// Illustrative shape — the implementation owns the real signatures.
pub trait SecretsBackend: Send + Sync {
    /// Create or rotate: every put bumps the version. Returns metadata only.
    fn put(&self, key: &str, value: &[u8]) -> io::Result<SecretMeta>;
    fn meta(&self, key: &str) -> io::Result<Option<SecretMeta>>;
    fn delete(&self, key: &str) -> io::Result<()>;
    /// Value resolution — callable ONLY from host internals (the mediated outbound
    /// call, ADR-0094). No HTTP surface and no WIT method reaches this.
    /// Zeroize-on-drop the returned buffer.
    fn resolve(&self, key: &str) -> io::Result<Option<Zeroizing<Vec<u8>>>>;
    fn ping(&self) -> io::Result<()>;
    fn label(&self) -> &'static str;
}
```

`SecretMeta` carries the version (monotonic, bumped per rotation) and timestamps — **never a
value and never a value length**. Backend keys are derived mechanically from the reference
object's full concrete path (injective; not user-visible; no per-deployment naming knob).

**Non-preclusion clause:** if a capability-provider tier (ADR-0051, rejected, never implemented)
is ever built, its secrets provider consumes *this* trait rather than defining a second one.
Nothing else couples the two.

### D2 — The two adapters

**File backend (the default; what dev and every CI leg use).** A single JSON map at the
operator-configured path — which MUST lie outside the data directory, so backups structurally
exclude values. Boot refuses permissions looser than `0600` (fail-closed). Writes are atomic
(write-temp → fsync → rename → fsync-parent). At-rest posture, stated and accepted: plaintext in
a root-owned `0600` file — the trust domain the JWT-secret env file already occupies, so no new
exposure class; age-encryption is a recorded later hardening. Deterministic, credential-free, no
daemon.

**OpenBao adapter (the primary documented production backend).** Feature-gated behind the
`openbao` Cargo feature. Speaks KV v2 (`GET/POST /v1/<kv-mount>/data/<key>`) over `ureq` +
rustls — the host's C-free HTTP/crypto posture. The backend credential (an OpenBao token) is
read from the file named by `RESTACT_SECRETS_TOKEN_FILE`, never inline env. A `docker-compose`
harness ships for local development and stays **out of CI**. Boot refuses a token file with
permissions looser than `0600`, the same refusal the file backend carries. OpenBao is MPL-2.0
under the Linux Foundation; HashiCorp Vault itself has been BUSL-1.1 since 2023 and is not open
source — the two MUST NOT be conflated in docs or code comments.

### D2b — Behavioral equivalence is pinned by a shared conformance test

Two backends drift unless one suite holds them together. A single backend-conformance test,
written against the trait, runs over **both** adapters (file always; OpenBao under the compose
harness, out of CI): put/meta/delete round-trips, version monotonicity across rotation,
delete-then-meta absence, `resolve` returning the last-put bytes, idempotent delete of an
absent key, and `ping` semantics. A behavior either passes on both or is a bug on one — never a
documented difference, with exactly one exception stated in D8 (the audit-device layer).

### D3 — Selection and boot interlocks

One env var, scheme-dispatched, mirroring `RESTACT_DATABASE_URL`:

| Configuration | Behavior |
|---|---|
| `RESTACT_SECRETS_URL` and `RESTACT_SECRETS_MOUNT` both unset | The feature does not exist: no token, no mediation, no trait object constructed. **Byte-identical host.** |
| `RESTACT_SECRETS_URL=file:/path/to/secrets.json` + mount set | File backend. Boot runs `ping()` (open/parse + the `0600` check); failure is fatal. |
| `RESTACT_SECRETS_URL=https://…` (or `http://` loopback) + mount set | OpenBao adapter. Boot runs an authenticated `ping()`; failure is fatal (the `"fatal: cannot connect to RESTACT_DATABASE_URL"` precedent). |
| OpenBao URL with `RESTACT_SECRETS_TOKEN_FILE` unset, unreadable, or permissions looser than `0600` | **Fatal at boot** — the credential posture is part of the configuration, not advice. |
| OpenBao URL carrying userinfo (`user:password@`), or a query string or fragment (`?`/`#`) | **Fatal at boot**, naming the variable and never the value: the credential is the token file, and a query or fragment would leak through error text and is never functional for a KV v2 mount path. Plaintext `http://` to a non-loopback host only warns. |
| URL scheme `https?://` without the compiled `openbao` feature | **Fatal at boot.** Deliberately *stronger* than the `RESTACT_DATABASE_URL` warning precedent: that warning is safe because FsStore is a functional fallback. Here there is none — continuing would leave the mount an ordinary prefix where a client's `{"value":…}` PUT persists the value in the object store, the exact class this feature removes. |
| Exactly one of URL / mount set | **Fatal at boot** — never half-on (the OIDC partial-config precedent). |

`RESTACT_SECRETS_MOUNT` names the mediated mount as a path pattern in the host's **existing**
route-pattern grammar (e.g. `ws/{ws}/secrets/{name}`) — the final segment names the secret; no
second pattern grammar is introduced. The **boot interlocks** above run in `serve()` only,
never on the `RESTACT_WORKER` re-exec path (which never binds a socket and never serves HTTP;
the mediation below is server-process code). The **mount pattern itself**, however, MUST reach
the worker's `ExecCtx` exactly the way `governed_creation` does (the ADR-0085 D1 precedent:
the env var is inherited, and parent and worker build their `ExecCtx` through the same
constructor, so no separate mirroring code) — R1's verb-tier refusals execute in the shared
write core, which under `RESTACT_ISOLATION=process` runs in the worker.

### D4 — The mediated mount: the protocol's own data plane, natively mediated

**There is no new route family and no new grammar.** Each secret owns a **reference object** at
its mount path — an ordinary object under the founding addressing grammar — and the management
operations are the standard methods the draft already defines for an object path:

```
PUT    /v1/<mount-path>     ← {"value":"…"}   create or rotate; value → backend, metadata only
                                              persists, version bumps
GET    /v1/<mount-path>     → metadata representation (the value was never stored, so there is
                                              nothing to strip; ordinary stored-representation GET)
GET    /v1                  → the root object-collection listing (Objects draft §Object collection
                                              listing, token `object-listing`) — ACL-filtered as
                                              always, so a reference the caller cannot read is
                                              omitted entirely (no existence oracle); paginated;
                                              `filter=`/`read_mask=` under `object-query`
DELETE /v1/<mount-path>     → backend purge first, then the reference; fail closed (R5)
```

One surface fact: **path-scoped enumeration of the mount is not an HTTP-plane capability** — the
founding listing is `GET` at the API root only, with no prefix parameter. A consumer scopes
client-side over the returned `path` entries (or verb-side via `verb-object-query`, which is
prefix-scoped). A mount-scoped listing would be its own protocol ask.

The founding hook is the accessor-mediation provision (draft §"Object data (the noun)",
Objects draft §Active Properties). The mediating code MUST be **native** (the ADR-0052 native-verb sense:
host-side, `world.wit` untouched, indistinguishable to callers) — it cannot be an uploaded
verb, because no guest has a path to the backend and no guest may ever hold a value.

**Realization latitude, deliberately granted:** whether this lands as literal native accessor
verbs registered on the mount pattern (`:update`/`:delete`/`:get`, dispatched under
`RESTACT_ACCESSOR_DISPATCH`) or as built-in handling of the configured mount inside the
data-plane path is the implementation's choice. The protocol-visible surface MUST be identical
either way, and R1–R7 bind both. One rule the accessor realization does not get for free: the
draft makes a dispatched accessor's `execute` policy *the* object-level authorization (it layers
**above** the baseline object policy, replacing it), so under that realization the mediation MUST
itself evaluate the reference's effective `$policy` (R3's `read`/`write`/`delete` gates) through
the host's own engine before acting — an accessor registered with an open execute policy must
never become an unguarded mount.

### D5 — The seven pinned requirements

R1. **The `value` member is never persisted** — in any store, any log, any event payload, any
    audit record. It is forwarded to the backend and zeroized. Metadata written back on a
    successful put: a `version` member (a decimal-integer string starting at `"1"`, per the
    draft §Representations UTF-8-string value rule) plus the founding
    `$create_time`/`$update_time` system fields.
    R1 binds **every write tier, exhaustively**: a data-plane PUT whose body carries `value` is
    the mediated create/rotate; a data-plane PUT **without** `value` remains an ordinary object
    write **of non-reserved members only** (load-bearing: a grant flow PUTs `$policy` to the
    reference path as a manage act, and MUST keep working); an **uploaded-verb** write
    (`set`/`set-at`) naming `value` on a mount path is **refused** — no guest is ever on the
    value path, and the refusal lives in the shared write core so in-process and
    `RESTACT_ISOLATION=process` behave identically; a **non-JSON (blob) PUT** on a mount path is
    refused — a blob is content-addressed stored bytes, i.e. a persisted value.
    **`version` is mediation-owned**, the second reserved member on mount paths: a non-value
    PUT naming `version`, and any verb-tier write naming it, is refused — otherwise any
    write-granted principal could PUT `{"version":"99"}`, desyncing the reference from the
    backend and forging the rotation signal R6 advertises.
    **Every creating write is born governed** (creation = `$owner` absent, the one notion
    `check_creation_gate`, `secret_mount_put` and `write_object_props_pre` share): a NEW object
    under the mount gets R4's birth stamp in its creating write whatever the body — value-less
    `{}`, other members, `If-Match`, or verb-tier synchronous `set-at`/`set-at-if`. A creating
    write carrying its OWN `$policy` is refused unless that policy is owner-only (see the 2026-11-29
    amendment below). The stamp is inserted before the creation-admission
    and manage gates, so a value-less create is exactly as gated as a value-bearing one.
    A BUFFERED verb write (bound `object.set`, or the atomic-invocation foreign `set-at`) can
    neither stamp nor clear the manage gate, so it never creates a mount object: it is refused AT
    THE CALL (the guest sees `forbidden`, so the invocation's other writes are not silently lost)
    when the target has no `$owner`, and the commit re-checks under the lock as the race backstop
    (dropped for a bound set, discarded for an atomic write set). The two consistency modes therefore diverge on
    one shape: in conditional mode the anchor owner's synchronous `set-at` create is admitted
    (and stamped); in atomic-invocation mode the same create is refused. A secret is born only through the mediated
    PUT or a stamped, gated data-plane/synchronous `set-at` write.
R2. **`$`-members remain host-processed** (`$policy`, `$owner` on PUT, per draft
    §Representations); the mediation sees only user members and **never accepts caller-supplied
    `$`-members on the creating PUT** (refused — D6), while itself injecting R4's stamp into
    that same write. Post-birth, `$`-member writes follow the ordinary host rules unchanged —
    which is exactly the channel a grant flow uses.
R3. **Authorization is the reference object's effective `$policy`, evaluated by the host's own
    engine** — `write` gates PUT, `delete` gates DELETE, `read` gates GET and governs the
    reference's inclusion in the root listing — with **no second authorization kernel
    anywhere** (including under the accessor realization; D4's rule).
R4. **Born governed, born private.** The mediation stamps an explicit owner-only `$policy`
    (`read`/`write`/`delete`: `["owner"]`, **unmarked** — a reference governs only itself, never
    a subtree) into the creating write itself. This removes the ADR-0031 default-public birth on
    any host, gate or no gate. The stamp's interaction with governed creation and
    manage-tightening is D6.
R5. **Mutation-path exclusivity fails closed.** Mount configured + backend unreachable at boot →
    refuse to start (D3). Backend unreachable at runtime → `503` Problem Details on the mediated
    paths, carrying the operation and the secret *name*, never material — and **never** a
    fallback to storing the value. `DELETE` purges the backend **before** removing the
    reference; a failed purge leaves the reference (503) rather than orphaning material; a purge
    finding the key already absent counts as purged (idempotent), so a crashed half-delete can
    complete. No mount configured → the feature does not exist: no token, no mediation, nothing
    seeded.
    On a mount path no method dispatches to an accessor (`GET` included), whether it is deployed
    at the slot pattern or at an ancestor: no guest ever holds a slot's value, so the data plane is
    the only writer and the visible surface is the native one. A `value` member stored at a mount
    path before the mount was configured is never returned by a read path, is never inherited by
    a descendant, and never orders a query page (while a mount is configured, a mount-slot row orders by `value` as a row
    where it is absent, with order value `text("")`, except on PostgreSQL, which still reports path order); the next mediated write drops it. Binary content stored at a mount path
    before the mount was configured is likewise never served by any read path, and the next mediated
    write drops its reference.
R6. **Lifecycle events fire as for any data-plane mutation** (Events draft §Publishing events):
    `onCreate` on first PUT, `onChange` on rotation, `onDelete` on removal — zero new event
    machinery, and a watcher observes *rotation* (version bump) with no path to the value.
R7. **Backend key derivation is mechanical and not user-visible**: the reference object's full
    concrete path (for OpenBao, the KV v2 key under the mount named in `RESTACT_SECRETS_URL`,
    encoded segment by segment so OpenBao's single decode yields exactly that path). A mount
    slot's path must satisfy the connector reference rule (printable ASCII with no space or any
    of `:?#%\`, and no empty, `.` or `..` segment), or a `PUT` to it is refused `400` before
    anything is stored.

What this buys over a bespoke route family: ACL-filtered listing with no existence oracle,
policy evaluation, governed creation, lifecycle events, Problem Details, and `OPTIONS`
discoverability all arrive from the founding spec, because the surface *is* the protocol rather
than beside it.

### D6 — The born-owner-only stamp is compatible with the governed-creation gate

1. Because R4's stamp rides **the creating write's own incoming attrs** (never a
   stamp-after-create second step), a mediated creation at a path no anchor governs satisfies
   ADR-0085's gate by **branch 2, self-anchoring** — on a `RESTACT_GOVERNED_CREATION=1` host,
   the gate **admits** every such creation with no anchor required over the mount.
2. Where a **marked governing anchor** does govern the mount path (a workspace root), the same
   `$policy`-carrying creation is a **manage act reserved to the anchor's owner** (ADR-0062 Q3 /
   ADR-0064). Intended and normative: **under a governed workspace, only the anchor's owner can
   create a secret** — value-bearing or value-less; an editor's create is refused. Even a
   secret's existence is granted, not inherited.
3. Caller-supplied `$`-members on the creating mediated PUT are **refused — all of them**
   (R2): `$policy` so the birth posture is single-valued (the owner widens it post-birth
   through the ordinary manage act — a grant flow, unchanged), and `$owner` because
   born-owner-only means the creator *is* the owner. Ownership is fixed after birth (ADR-0111).
4. **The stamp is `unmarked`, and that is safe:** an unmarked record self-governs from birth
   (ADR-0062 resolution step 1 — the reference's own policy wins over any anchor's editor/viewer
   tiers for `read`/`write`/`delete`) without making a leaf name a governing anchor over a
   subtree that must never exist, and ADR-0085's gate admits marked and unmarked alike. Under a
   marked anchor the reference's own later `$policy` rewrite remains an anchor-owner manage act.
   One standing consequence: at an **ungoverned** mount path, rewriting the reference's own
   `$policy` rides ADR-0031's ordinary gate — so a `write` grant on an ungoverned reference
   would confer policy-rewrite authority there. Grants confer `read` only; `write` stays
   `["owner"]`.
5. The stamp does not depend on the gate: on a gate-off host it still removes the
   default-public birth. The gate and the stamp are independent protections that compose.
6. **Legacy restamp.** A mediated `value` write onto an EXISTING mount object with NO own
   `$policy` stamps the birth policy in the same write, but only when the writer IS the slot's
   `$owner`; any other writer is refused with nothing written (otherwise a planter would lock the
   real owner out while keeping the power to substitute the value). The owner check runs after
   the ordinary write gate, so a caller who cannot write the slot gets that gate's refusal, never
   text revealing the slot's unprotected state. The audit line stays `op=rotate` (not a birth)
   and carries `restamped=true`, so operators can list slots that had been exposed. A slot with
   its own explicit `$policy` is never clobbered.

### D7 — Discovery token: `secrets-management`

Pushed from the conditional-token site in `host/src/discovery.rs` **iff the mount is in service**
(configured and boot-verified; D3 makes those the same condition). The registry row in
`spec/registries/feature-tokens.md` is normative: object paths under the mount are natively
mediated, a `value` is forwarded and never persisted, stored, logged or returned, reserved
members are refused on every tier, and no path returns a secret value.

Absence is meaningful: a client finding no token takes the unadvertised path, never probes. The
mount *pattern* is not advertised; a consumer knows its own path convention.

### D8 — Metadata-only audit records

Every mediated operation — including denials — emits a host-side **audit record** (the host's
standard logging surface, not an SSE topic; the SSE plane is R6's job): who (principal), which
secret *name*, which operation, outcome, when. Never a value, never a value length. OpenBao's
audit device is an optional operator layer on top; the file backend gets host-side audit only —
a stated capability difference between backends (the one D2b exception).

## What is NOT asked

- **No guest WIT surface** — no `secrets` interface in any world; `world.wit` byte-unchanged.
  Reference *metadata* a verb legitimately wants is reachable via `object.get-at` on the
  reference, ACL-gated (rotation detection via the `version` member costs zero new WIT).
- **No value-returning path, in any version of this feature.** A value-returning `secrets.get`
  converts every verb-tier bug into credential disclosure for a use case the architecture
  satisfies without the guest ever holding material (host-side point-of-use resolution via
  `resolve()`, ADR-0094). Wanting one would be a new ADR.
- **No leases, TTLs, or dynamic secrets** — static versioned KV semantics only.
- **No broker.** ADR-0051 stays untouched; D1's non-preclusion clause is the entire coupling.
- **No new policy action.** Binding a secret into an outbound call is the existing `read` action
  on the reference (ADR-0094 D3), not a new `use` action.
- **No KMS/signing/token-exchange operations** beyond KV.
- **No CI dependency on OpenBao** — the compose harness is out-of-CI, exactly like the postgres
  one; CI and every deterministic leg run the file backend.

## Alternatives considered

- **Secret values as tight-policy objects in the object store** — loses on the Context grounds:
  verb-plane blast radius, reversed backup posture, rebuilding solved problems forever.
- **A bespoke host route family** (`/v1/ws/{id}/secrets/*`) — re-derives authorization beside the
  protocol, forfeits the listing/events/governed-creation machinery, and adds nonstandard surface
  a second implementation would not recognize.
- **ADR-0051's `MaterialProvider` as the vehicle** — rejected, never implemented; kept only as
  D1's non-preclusion clause.
- **A broker/PEP as the grant enforcement point** — the host already evaluates `$policy` on every
  data-plane access; a second enforcement point is a duplicated authorization kernel.
- **Grant application through a verb** — impossible by founding rule: the verb capability refuses
  `$`-namespace writes, and a governed descendant's policy write is an anchor-owner manage act.
  The client shell performs the manage act.
- **A value-returning `secrets.get` WIT method** — see non-goals.
- **HashiCorp Vault as the backend** — BUSL-1.1 since 2023; fails the open-source requirement.
  OpenBao is the open continuation with the same API shape.
- **Infisical** — a Node.js service plus PostgreSQL plus Redis: three services on a deployment
  story that is one binary and a proxy.
- **SOPS + age as the primary** — an encrypt-files-at-rest discipline, not a server; on a single
  host the age key sits in an equivalent `0600` file, so it buys copy/backup-leak protection
  only. Recorded as the file backend's optional later hardening.
- **Embedder-side mediation (no host change)** — the value-stripping guarantee and policy
  evaluation must live where the policy engine lives; an embedder re-derives ACL/inheritance
  evaluation and strands the seam where the host-side resolver cannot reach it.

## Consequences

- A `secrets-management` entry in the schema's `$defs/featureToken` enum
  (`openapi/x-restact-extension.schema.json` and its vendored `plugins/` copies), the
  feature-tokens registry row, and an operator appendix in the deploy docs.
- Obligation on the test surface: grep-level, over real HTTP with auth, no response body, stored
  object, log line, event payload or audit record ever contains a planted value; every D3 fatal
  row; token present iff mount in service; unset-env byte-identity.
- **Residuals:** (i) a grant confers metadata visibility only, plus the ADR-0094 splice through
  connectors the owner bound; (ii) the mount pattern is application convention, not discovery
  surface; (iii) the file backend's plaintext-at-rest is an accepted posture, with
  age-encryption as later hardening; (iv) the audit capability difference between backends (D8)
  is stated, not hidden; (v) two backends is a standing equivalence liability, bounded by D2b.

## References

- Founding: draft §Consistency, §"Object data (the noun)" + §Active Properties (the mediation
  provision, Objects draft), §Representations, §Authorization and Identity + Objects draft §Prefix-inherited object policy,
  Objects draft §Object collection listing, Events draft §Publishing events; draft §Errors, §Conformance / §Discovery / §IANA;
  `spec/registries/feature-tokens.md`.
- Shipped structure mirrored: `trait Store` (`host/src/store.rs`), `trait EventTransport`
  (`host/src/events.rs`), env-selected fail-fast backend boot (`host/src/boot.rs`; ADR-0050), the
  native-verb kind (ADR-0052), accessor dispatch (ADR-0031, ADR-0012).
- Interacting decisions: ADR-0085 (governed-creation gate; D6), ADR-0062/ADR-0064
  (manage-tightening; D6), ADR-0031 (default-public baseline R4 removes at birth), ADR-0051
  (non-preclusion only), ADR-0094 (`resolve()`'s consumer), ADR-0111 (ownership fixed).

## Amendment (2026-11-29, restactd#1850): a creating write may not widen the born policy

Ruled by Nathan Byrd, 2026-11-29 (restactd#1850, stackumi/restact#233; spec text stackumi/restact#238).

R1's rule that a creating write carrying its own `$policy` stands is replaced. A creating write at a mount
path, with or without `value`, is refused `400` `invalid-input` when its `$policy` is broader than
owner-only, and nothing is created. A creating write with no `$policy` still gets R4's owner-only stamp, `$`
members beside `value` are still refused, and the owner can widen the policy after birth with an ordinary
`$policy` write.

Owner-only is judged by what the stored record would grant: `read`, `write` and `delete` each admit only
`owner`. An `inherit` mark is not judged: it widens no access to the reference itself. A list left out or
empty falls back to the object default, so a record without a `read` list grants public read and is
broader. R4's own stamp stays unmarked; a caller's owner-only policy carrying an `inherit` mark stands.

The refusal names the rule and no principal. The engine decides it in `write_object_props_held`, under the
object's write lock and after the authorization gates, from the stored state it just read, so a concurrent
first write cannot turn a create into an update. A caller who may not read a stored reference is answered as
at an empty path, by the same refusal, so a broader policy is `400` whether or not the name exists, and an
owner-only one stays `404`. The verb tier cannot reach it: `$policy` is reserved there.
Conformance covers it as `OPT/SECRETS-BIRTH-POLICY`, gated on `secrets-management`.
