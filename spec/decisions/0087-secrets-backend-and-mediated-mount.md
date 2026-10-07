# ADR-0087 — External secrets backend and the natively mediated secrets mount (feature `secrets-management`)

- Status: accepted 2026-09-02 — implemented in three tranches: [PR #66](https://github.com/cognitivegears/restact/pull/66) (tranche (a) — the `SecretsBackend` trait, the file adapter, and D3's both-or-neither boot interlocks), [PR #67](https://github.com/cognitivegears/restact/pull/67) (tranche (b) — the OpenBao adapter behind the `openbao` Cargo feature), and [PR #68](https://github.com/cognitivegears/restact/pull/68) (tranche (c) — the mediated mount, D4–D8: value-stripping PUT, metadata-only GET, purge-before-reference DELETE, the born-owner-only `$policy` stamp, the `secrets-management` discovery token, and metadata-only audit). Advertised at `host/src/discovery.rs:261` and consumed downstream since the consumer's M18 secrets milestone. **Amended by ADR-0094** (the `Amended by` line below): its host-side splice-and-send call is `resolve()`'s first and only consumer, and answers the `read`-vs-`use` question deferred here.
- Date: 2026-08-11
- Env flags: `RESTACT_SECRETS_URL` + `RESTACT_SECRETS_MOUNT` (both-or-neither; unset by
  default — unset means the feature does not exist); `RESTACT_SECRETS_TOKEN_FILE` (OpenBao
  adapter only)
- Feature token: `secrets-management` (new; Specification Required registry addition)
- Cargo feature: `openbao` (the `postgres` precedent — the default build gains zero
  dependencies)
- Amended by: [ADR-0094](0094-mediated-outbound-call.md) (2026-08-22, proposed) — the first and
  only consumer of `resolve()`: a host-side splice-and-send outbound call that returns no value. The
  "no value-returning path" clause below stands verbatim; the "nothing calls it at this rev"
  sentence in D1 and the deferred `read`-vs-`use` question in "What is NOT asked" are answered there.

## Context

This is an incoming ask from the downstream consumer (tabularasa), whose owner adopted the
underlying design on 2026-08-08 (its `docs/notes/secrets-external-backend-proposal.md`; its own
milestone decision record is its ADR-0026 decision 5). The consumer needs user/app-level
secrets — a Stripe key, a service token an app's verbs will eventually use — to exist as named,
governed, rotatable resources. Today they have no home anywhere in the stack.

**Why the values must not live in the object store**, priced by the consumer and concurred with
here:

1. The store is the plane untrusted verbs read and write. The `object` capability gives any
   granted verb `get-at` over any path its runs-as-caller can read (draft §Object Data Access);
   one policy mistake turns a data-disclosure blast radius into a credential-disclosure one. A
   verb's only outputs are catalog documents and object writes — both client-readable, both
   exfiltration channels for a value and nothing else.
2. Backups would carry values. The consumer's operational posture is deliberately the opposite
   (its `RESTACT_JWT_SECRET` is not in the data directory and a restore does not carry it);
   values-in-objects silently reverses that for every user secret.
3. At-rest encryption, audit, rotation/versioning, and lease semantics are ecosystem problems
   with mature open-source answers; rebuilding even the KV subset means owning key management,
   memory hygiene, and audit formats forever.

**Why this is host structure plus one token, not new protocol grammar.** The founding draft
deliberately leaves storage implementation-defined ("the storage engine, durability, and any
replication … are entirely implementation-defined", draft §Consistency), and this host already
ships the exact idiom the ask needs: `trait Store` (`host/src/store.rs`), `trait EventTransport`
(`host/src/events.rs`), env-selected with a fail-fast boot check (`host/src/lib.rs`; recorded in
ADR-0050). The protocol-visible surface reduces entirely to founding mechanisms: standard HTTP
methods on object paths (draft §"Object data (the noun)"), the draft's own accessor-mediation
provision ("a server MAY instead mediate any of these methods through a defined accessor verb",
same section; mechanism in draft §Active Properties), `$policy` evaluation by the host's one
authorization engine (draft §Authorization and Identity, §Prefix-inherited object policy),
collection listing (draft §Object collection listing), lifecycle events (draft §Publishing
events), Problem Details (draft §Errors), and one new feature token through the registry's own
extension point (draft §Conformance, §Discovery, §IANA).

**The defining scope fact: there is no guest egress at this rev.** `wit/world.wit` has no
sockets and no filesystem by design; `rest-act:plugin/egress` is reserved, not in service
(`spec/registries/capability-interfaces.md`). A verb handed a secret value today could do
nothing legitimate with it. So v1 has **no value consumer and no value-returning path,
anywhere**: what ships is the reference resource, its governance, its lifecycle, and the seam
the first real consumer (the future egress ADR) will resolve values through host-side at the
point of use. That is not a gap; it is the design.

## The ask (Decision)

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
    /// Value resolution — callable ONLY from host internals. Nothing calls it
    /// at this rev; the future egress consumer will. No HTTP surface and no
    /// WIT method reaches this. Zeroize-on-drop the returned buffer.
    fn resolve(&self, key: &str) -> io::Result<Option<Zeroizing<Vec<u8>>>>;
    fn ping(&self) -> io::Result<()>;
    fn label(&self) -> &'static str;
}
```

`SecretMeta` carries the version (monotonic, bumped per rotation) and timestamps — **never a
value and never a value length**. Backend keys are derived mechanically from the reference
object's full concrete path (injective; not user-visible; no per-deployment naming knob).

**Non-preclusion clause:** if a capability-provider tier (ADR-0051, rejected 2026-08-08 and
never implemented) is ever built, its secrets provider consumes *this* trait rather than
defining a second one.
That is the entire relationship between this ADR and ADR-0051 — no part of this design depends
on it.

### D2 — The two adapters

**File backend (the default; what dev and every CI leg use).** A single JSON map at the
operator-configured path — which MUST lie outside the data directory, so backups structurally
exclude values. Boot refuses permissions looser than `0600` (fail-closed, the posture of this
host's other boot interlocks). Writes are atomic (write-temp → fsync → rename → fsync-parent).
At-rest posture, stated and accepted rather than discovered: plaintext in a root-owned `0600`
file — exactly the trust domain the consumer's `RESTACT_JWT_SECRET` env-file already occupies,
so no new exposure class; age-encryption is a recorded later hardening, not v1. Deterministic,
credential-free, no daemon.

**OpenBao adapter (the primary documented production backend).** Feature-gated behind the
`openbao` Cargo feature (the `postgres` precedent; default build unchanged). Speaks KV v2
(`GET/POST /v1/<kv-mount>/data/<key>`) over `ureq` + rustls — the host's existing C-free
HTTP/crypto posture. The backend credential (an OpenBao token) is read from the file named by
`RESTACT_SECRETS_TOKEN_FILE`, never inline env. A `docker-compose` harness file ships for local
development (the `docker-compose.postgres.yml` precedent) and stays **out of CI**. Boot refuses
a token file with permissions looser than `0600` — the same refusal the file backend carries,
and the adopted design's stated posture for the backend credential. OpenBao is
MPL-2.0 under the Linux Foundation; HashiCorp Vault itself has been BUSL-1.1 since 2023 and is
not open source — the two MUST NOT be conflated in docs or code comments.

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
GET    /v1                  → the root object-collection listing (draft §Object collection
                                              listing, token `object-listing`) — ACL-filtered as
                                              always, so a reference the caller cannot read is
                                              omitted entirely (no existence oracle); paginated;
                                              `filter=`/`read_mask=` under `object-query`
DELETE /v1/<mount-path>     → backend purge first, then the reference; fail closed (R5)
```

One surface fact, stated so no consumer discovers it late: **path-scoped enumeration of the
mount is not an HTTP-plane capability at this rev** — the founding listing is `GET` at the API
root only, with no prefix parameter and no collection-path GET. A consumer scopes client-side
over the returned `path` entries (or verb-side via `verb-object-query`, which is prefix-scoped).
This ADR deliberately does not add a mount-scoped listing; if one is ever wanted it is its own
protocol ask.

The founding hook is the accessor-mediation provision (draft §"Object data (the noun)",
§Active Properties). The mediating code MUST be **native** (the ADR-0052 native-verb sense:
host-side, `world.wit` untouched, indistinguishable to callers) — it cannot be an uploaded
verb, because no guest has a path to the backend and no guest may ever hold a value.

**Realization latitude, deliberately granted** (confirmed by the consumer's owner in adoption):
whether this lands as literal native accessor verbs registered on the mount pattern
(`:update`/`:delete`/`:get`, dispatched under `RESTACT_ACCESSOR_DISPATCH` as today) or as
built-in handling of the configured mount inside the data-plane path is the implementation's
choice. The protocol-visible surface MUST be identical either way, and R1–R7 bind both
realizations equally. One rule the accessor realization does not get for free: the draft makes
a dispatched accessor's `execute` policy *the* object-level authorization for the operation
(draft §Active Properties — it layers **above** the baseline object policy, replacing it, not
adding to it), so under that realization the mediation MUST itself evaluate the reference's
effective `$policy` (R3's `read`/`write`/`delete` gates) through the host's own engine before
acting — an accessor registered with an open execute policy must never become an unguarded
mount.

### D5 — The seven pinned requirements

R1. **The `value` member is never persisted** — in any store, any log, any event payload, any
    audit record. It is forwarded to the backend and zeroized. Metadata written back on a
    successful put: a `version` member (a decimal-integer string starting at `"1"`, per the
    draft §Representations UTF-8-string value rule) plus the founding
    `$create_time`/`$update_time` system fields — created/rotated timestamps for free.
    R1 binds **every write tier, exhaustively**: a data-plane PUT whose body carries `value` is
    the mediated create/rotate; a data-plane PUT **without** `value` remains an ordinary object
    write **of non-reserved members only** (this is load-bearing — the consumer's grant flow
    PUTs `$policy` to the reference path as a manage act, and MUST keep working); an
    **uploaded-verb** write (`set`/`set-at`) naming `value` on a mount path is **refused** — no
    guest is ever on the value path, and the refusal lives in the shared write core so
    in-process and `RESTACT_ISOLATION=process` behave identically; a **non-JSON (blob) PUT** on
    a mount path is refused — a blob is content-addressed stored bytes, i.e. a persisted value.
    **`version` is mediation-owned**, the second reserved member on mount paths: a non-value
    PUT naming `version`, and any verb-tier write naming it, is refused (the `$`-member
    treatment applied to a user-namespace name) — otherwise any write-granted principal could
    PUT `{"version":"99"}`, desyncing the reference from the backend and forging the rotation
    signal R6 advertises.
R2. **`$`-members remain host-processed** (`$policy`, `$owner` on PUT, per draft
    §Representations); the mediation sees only user members and **never accepts caller-supplied
    `$`-members on the creating PUT** (refused — D6), while itself injecting R4's stamp into
    that same write. Post-birth, `$`-member writes follow the ordinary host rules unchanged —
    which is exactly the channel the consumer's grant flow uses.
R3. **Authorization is the reference object's effective `$policy`, evaluated by the host's own
    engine** — `write` gates PUT, `delete` gates DELETE, `read` gates GET and governs the
    reference's inclusion in the root listing — with **no second authorization kernel
    anywhere** (including under the accessor realization; D4's rule).
R4. **Born governed, born private.** The mediation stamps an explicit owner-only `$policy`
    (`read`/`write`/`delete`: `["owner"]`, **unmarked** — a reference governs only itself, never
    a subtree) into the creating write itself. This removes the ADR-0031 default-public birth on
    any host, gate or no gate. The stamp's normative interaction with governed creation and
    manage-tightening is D6.
R5. **Mutation-path exclusivity fails closed.** Mount configured + backend unreachable at boot →
    refuse to start (D3). Backend unreachable at runtime → `503` Problem Details on the mediated
    paths, carrying the operation and the secret *name*, never material — and **never** a
    fallback to storing the value. `DELETE` purges the backend **before** removing the
    reference; a failed purge leaves the reference (503) rather than orphaning material; a purge
    finding the key already absent counts as purged (idempotent), so a crashed half-delete can
    complete. No mount configured → the feature does not exist: no token, no mediation, nothing
    seeded.
R6. **Lifecycle events fire as for any data-plane mutation** (draft §Publishing events):
    `onCreate` on first PUT, `onChange` on rotation, `onDelete` on removal — zero new event
    machinery, and a watcher observes *rotation* (version bump) with no path to the value.
R7. **Backend key derivation is mechanical and not user-visible**: the reference object's full
    concrete path (for OpenBao, the KV v2 key under the mount named in `RESTACT_SECRETS_URL`).

What this buys over a bespoke route family: ACL-filtered listing with no existence oracle,
policy evaluation, governed creation, lifecycle events, Problem Details, and `OPTIONS`
discoverability all arrive from the founding spec for free, because the surface *is* the
protocol rather than beside it.

### D6 — The born-owner-only stamp is compatible with the governed-creation gate, normatively

Stated as a decision so no implementer or reviewer has to rediscover it:

1. Because R4's stamp rides **the creating write's own incoming attrs** (never a
   stamp-after-create second step), a mediated creation at a path no anchor governs satisfies
   ADR-0085's gate by **branch 2, self-anchoring** — on a `RESTACT_GOVERNED_CREATION=1` host,
   the gate **admits** every mediated creation with no anchor required over the mount, by
   construction.
2. Where a **marked governing anchor** does govern the mount path (the consumer's workspace
   roots), the same `$policy`-carrying creation is a **manage act reserved to the anchor's
   owner** (ADR-0062 Q3 / ADR-0064 — which ADR-0085 deliberately does not carve creation out
   of). Consequence, intended and normative: **under a governed workspace, only the anchor's
   owner can create a secret**. "Even a secret's existence is granted, not inherited" is the
   consumer's adopted posture; the founding manage rule enforces it structurally.
3. Caller-supplied `$`-members on the creating mediated PUT are **refused — all of them**
   (R2): `$policy` so the birth posture is single-valued (the owner widens it post-birth
   through the ordinary manage act — which is precisely the consumer's grant flow, unchanged),
   and `$owner` because born-owner-only means the creator *is* the owner — accepting a
   caller-supplied `$owner` at birth would mint a reference owned by a principal who never
   performed the value operation. Ownership transfer remains available post-birth through the
   ordinary host-processed channel.
4. **The stamp is `unmarked`, and that is safe, decided here:** an unmarked record self-governs
   from birth (ADR-0062 resolution step 1 — the reference's own policy wins over any anchor's
   editor/viewer tiers for `read`/`write`/`delete`, which is the stamp's entire purpose)
   without making a leaf name a governing anchor over a subtree that must never exist, and
   ADR-0085's gate admits marked and unmarked alike. Under a marked anchor the reference's own
   later `$policy` rewrite remains an anchor-owner manage act regardless (point 2's rule). One
   latent consequence recorded honestly: at an **ungoverned** mount path, rewriting the
   reference's own `$policy` rides ADR-0031's ordinary gate — so a future **write** grant would
   confer policy-rewrite authority there. Moot in v1 (grants confer `read` only; `write` stays
   `["owner"]`), and priced here so the egress-era grant design inherits it as a stated fact.
5. The stamp does not depend on the gate: on a gate-off host it still removes the
   default-public birth. The gate and the stamp are independent protections that compose.

### D7 — Discovery token: `secrets-management`

A new token in the Feature Tokens registry (Specification Required), pushed from the existing
conditional-token site in `host/src/discovery.rs` **iff the mount is in service** (configured
and boot-verified; D3 makes those the same condition). Proposed registry row:

| Token | What a client may rely on when it is advertised | Status | Reference |
|---|---|---|---|
| `secrets-management` | A secrets mount is in service: object paths under the configured mount are natively mediated — a `value` member on a `PUT` is forwarded to an external backend and never persisted, stored, logged, or returned; `GET` serves metadata only, and the root listing omits unreadable references as always; the reserved members are refused outside the mediation on every tier (verb-tier writes naming `value` or `version`; non-value data-plane `PUT`s naming `version`) and non-JSON `PUT`s on mount paths are refused; mediated-path failures are `503`, never a value fallback. No path on the server returns a secret value. | provisional | draft §"Object data (the noun)", §Active Properties; [ADR-0087](../decisions/0087-secrets-backend-and-mediated-mount.md) |

Absence is meaningful, per the registry's own note: a client finding no token takes the
unadvertised path (the consumer's panel does not exist), never probes. The mount *pattern* is
not advertised in v1 — a consumer knows its own path convention; advertising it in discovery is
a recorded possible increment if a generic consumer ever needs one (Residuals).

### D8 — Metadata-only audit records

Every mediated operation — including denials — emits a host-side **audit record** (the host's
standard logging surface, not an SSE topic; the SSE plane is R6's job): who (principal), which
secret *name*, which operation, outcome, when. Never a value, never a value length. OpenBao's
audit device is an optional operator layer on top; the file backend gets host-side audit only —
a stated capability difference between backends (the one D2b exception), not a hidden one.

## What is NOT asked

- **No guest WIT surface** — no `secrets` interface in any world; `world.wit` byte-unchanged.
  Reference *metadata* a verb legitimately wants is already reachable via `object.get-at` on the
  reference, ACL-gated (rotation detection via the `version` member costs zero new WIT).
- **No value-returning path, in any version of this feature.** A value-returning `secrets.get`
  converts every verb-tier bug into credential disclosure for a use case the architecture
  satisfies without the guest ever holding material (host-side point-of-use resolution, via
  `resolve()`, when egress lands). If anyone ever wants one, that is a new ADR with this
  paragraph to answer.
- **No leases, TTLs, or dynamic secrets** — static versioned KV semantics only; OpenBao gives
  runway if that ever changes.
- **No broker.** ADR-0051 stays untouched; D1's non-preclusion clause is the entire coupling.
- **No new policy action.** Whether "may bind this secret into an outbound call" is `read` or a
  new `use` action is **deferred to the egress ADR**, deliberately — the founding draft reserves
  finer actions as an increment, and the consumer's grant objects carry `action` as a string
  precisely so `"use"` can arrive without schema change. Recorded so the omission reads as
  sequencing, not oversight.
- **No KMS/signing/token-exchange operations** beyond KV.
- **No CI dependency on OpenBao** — the compose harness is out-of-CI, exactly like the postgres
  one; CI and every deterministic leg run the file backend.

## Alternatives considered

- **Secret values as tight-policy objects in the object store** — loses on the Context grounds:
  verb-plane blast radius, reversed backup posture, and rebuilding solved
  encryption/audit/rotation problems forever.
- **A bespoke host route family** (`/v1/ws/{id}/secrets/*` as parallel plumbing) — re-derives
  authorization beside the protocol instead of riding it, forfeits the
  listing/events/governed-creation machinery the data plane provides free, and adds nonstandard
  surface a second REST/ACT implementation would not recognize.
- **ADR-0051's `MaterialProvider` as the vehicle** — rejected 2026-08-08 and never implemented;
  a frame, not a foundation. The downstream consumer's adopted roadmap independently ruled it
  stays untouched. Kept only as D1's non-preclusion clause.
- **A broker/PEP as the grant enforcement point** — the host already evaluates `$policy` on
  every data-plane access; a second enforcement point is a duplicated authorization kernel.
- **Grant application through a verb** — impossible by founding rule, embraced rather than
  fought: the verb capability refuses `$`-namespace writes, and a governed descendant's policy
  write is an anchor-owner manage act. The consumer's shell performs the manage act, as its
  share dialog already does.
- **A value-returning `secrets.get` WIT method** — see non-goals; no legitimate sink exists at
  this rev and point-of-use host resolution makes it permanently unnecessary.
- **HashiCorp Vault as the backend** — BUSL-1.1 since 2023; fails the open-source requirement.
  OpenBao is the open continuation with the same API shape.
- **Infisical** — MIT core, but a Node.js service plus PostgreSQL plus Redis: three services on
  a deployment story that is one binary and a proxy. Loses on operational weight.
- **SOPS + age as the primary** — an encrypt-files-at-rest discipline, not a server; on a single
  host the age key sits in an equivalent `0600` file, so it buys copy/backup-leak protection
  only. Recorded as the file backend's optional later hardening, not a primary.
- **Embedder-side mediation (no host change)** — the value-stripping guarantee and policy
  evaluation must live where the policy engine lives; an embedder re-derives ACL/inheritance
  evaluation (the duplicated kernel again) and strands the seam where the future egress
  resolver cannot reach it.

## Consequences if accepted

- **Implementation surface** (three self-contained tranches, tests first, matching the
  consumer's planned briefs): (a) the trait, `SecretMeta`, the file backend, selection and the
  D3 boot interlocks, zeroization, and the D2b conformance suite; (b) the OpenBao adapter, the
  token-file credential, the compose harness; (c) the mount mediation (R1–R7, D6), the
  discovery push, the D8 audit records. Plus a `secrets-management` entry in the schema's
  `$defs/featureToken` enum (`openapi/x-restact-extension.schema.json` **and its two vendored
  `plugins/` copies** — the ADR-0085 precedent), the feature-tokens registry row (D7), the
  `spec/decisions/README.md` index row, and an operator appendix in the deploy docs (file
  posture, OpenBao appendix, backup exclusion).
- **Test surface, delivered with the implementation**: the shared conformance suite green on
  both backends; a mediation matrix over real HTTP with auth asserting — grep-level — that no
  response body, stored object, log line, event payload, or audit record ever contains a
  planted value; version bump on rotate; born-policy stamp present and unmarked; the D6
  matrix on a gated host (self-anchoring admit; anchored non-owner creation refused); the R1
  reserved-member refusals on both the data plane (non-value `PUT`s naming `version`) and the
  verb tier (`value`/`version` writes, both executor paths) plus the blob refusal; the R5 purge
  ordering and 503 posture;
  every D3 fatal row; token present iff mount in service; and unset-env byte-identity (zero
  edits to pre-existing tests).
- **Consumer end** (its side, recorded so the shape is testable end-to-end): tabularasa gates
  its Secrets panel on the token, drives create/rotate/delete through the mediated data plane,
  runs its grant flow as `$policy` manage acts on the references, and smoke-tests against the
  file backend at a scratch path — deterministic, credential-free (its ADR-0026 decision 5).
- **Residuals, honest**: (i) a v1 grant confers metadata visibility only — there is no value
  access to confer until egress lands, which is the design, not a gap; (ii) the mount pattern
  is application convention, not discovery surface — a possible future increment; (iii) the
  file backend's plaintext-at-rest is an accepted posture (the existing env-file trust domain),
  with age-encryption recorded as later hardening; (iv) the audit capability difference between
  backends (D8) is stated, not hidden; (v) two backends is a standing equivalence liability,
  bounded by D2b for as long as both exist.

## Consequences if declined

The host keeps zero secrets machinery — also a coherent posture, stated honestly: the
consumer's secrets milestone then either blocks on this ADR's revision or falls back to the
values-in-object-store design its owner already rejected on the Context grounds. The reserved
egress interface loses its natural companion seam (point-of-use resolution needs a backend to
resolve *from*), so the egress ADR would have to carry both halves at once.

## References

- Founding: draft §Consistency (storage implementation-defined), §"Object data (the noun)" +
  §Active Properties (the mediation provision), §Representations (system fields; string
  values), §Authorization and Identity + §Prefix-inherited object policy (the policy engine
  and manage rules), §Object collection listing, §Publishing events, §Errors, §Conformance /
  §Discovery / §IANA (the token extension point); `spec/registries/feature-tokens.md`;
  `spec/registries/capability-interfaces.md` (the reserved `rest-act:plugin/egress` slot this
  ADR deliberately does not touch).
- Shipped structure this ADR mirrors: `trait Store` (`host/src/store.rs`), `trait
  EventTransport` (`host/src/events.rs`), the env-selected fail-fast backend boot
  (`host/src/lib.rs`; ADR-0050); the native-verb kind (ADR-0052); accessor dispatch
  (ADR-0031, ADR-0012); Problem Details conventions.
- Interacting decisions: ADR-0085 (governed-creation gate; D6), ADR-0062/ADR-0064
  (manage-tightening; D6), ADR-0031 (default-public baseline R4 removes at birth), ADR-0051
  (non-preclusion only), ADR-0083/ADR-0085 (the behavior-changing-token-advertised-when-live
  precedent D7 follows).
- Consumer records (tabularasa): `docs/notes/secrets-external-backend-proposal.md` (the
  adopted design this ADR transcribes; its §4.2 is R1–R7's source), ADR-0026 decision 5 (the
  panel, grant flow, and two-write approval ordering that consume this surface).

## Amendment 2026-10-07 — value-less slots are born owner-only (R1/D6)

R1 said a body WITHOUT `value` on a mount path is an ordinary object write. That left a
secret "slot" created by `PUT {}` with `$owner` and no `$policy`, so it inherited the
workspace grant, and the first `value` write was then classed a rotate (it checks `$owner`),
never reaching the birth stamp. An ungranted editor could read the slot's metadata and
replace its value. The spec already requires a secret to be born owner-only in its creating
write; this amendment makes the host conform. No spec text changes.

1. **Birth stamp on every creating write.** A NEW object under the mount (creation = `$owner`
   absent, the one notion `check_creation_gate`, `secret_mount_put` and
   `write_object_props_pre` all share) is stamped with the birth policy in its creating
   write, whatever the body: value-less `{}`, other members, `If-Match`, or verb-tier
   `set-at`. A creating write carrying its OWN `$policy` stands (alone or beside other
   members). The stamp is inserted before the creation-admission and manage gates, so a
   value-less create is exactly as gated as a value-bearing one.
2. **Editor value-less creation under a governed anchor is refused**, like the
   value-bearing create (D6.2): only the anchor's owner may create a secret.
3. **Legacy stamp (rule 2).** A mediated `value` write onto an existing mount object with NO
   own `$policy` stamps the birth policy in the same write, but only when the writer IS the
   slot's `$owner`; any other writer is refused with nothing written. Otherwise a planter
   would lock the real owner out while keeping the power to substitute the value. Its audit
   line stays `op=rotate` (it is not a birth) and carries `restamped=true`, so operators can
   list slots that had been exposed. A slot with its own explicit `$policy` is never
   clobbered.
4. **Verb tier.** Synchronous `object.set-at` / `set-at-if` creating a mount object take the
   stamp (item 1) and its gates. A BUFFERED verb write (bound `object.set`, or the
   atomic-invocation foreign `set-at`) can neither stamp nor clear the manage gate, so it
   never creates a mount object: it is refused AT THE CALL (the guest sees `forbidden`, so
   the invocation's other writes are not silently lost) when the target has no `$owner`, and
   the commit re-checks under the lock as the race backstop (dropped for a bound set,
   discarded for an atomic write set). The two consistency modes therefore diverge on one
   shape: in conditional mode the anchor owner's synchronous `set-at` create is admitted
   (and stamped), while in atomic-invocation mode the same create is refused. A secret is
   born only through the mediated PUT or a stamped, gated data-plane/synchronous `set-at`
   write.
5. **Order of the legacy-stamp refusal.** Item 3's owner check runs after the ordinary write
   gate, so a caller who cannot write the slot gets that gate's refusal, never text that
   reveals the slot's unprotected state.
