---
status: accepted
summary: >-
  Secret values live in an external backend behind a host-internal SecretsBackend trait (file or OpenBao), never in the object store. PUT, GET, DELETE and a list at /secrets manage them, outside the object tree; a metadata record keeps the owner, policy, bindings and a random version naming the value in service. No path returns a value and no verb reaches a secret. Feature secrets-management.
---
# ADR-0087 — External secrets backend and secrets at `/secrets` (feature `secrets-management`)

- Env flags: `RESTACT_SECRETS_URL` (unset by default, and then `/secrets` does not exist); `RESTACT_SECRETS_TOKEN_FILE`
  (OpenBao adapter only)
- Feature token: `secrets-management`
- Cargo feature: `openbao` (the `postgres` precedent: the default build gains zero dependencies)
- The values are used by [ADR-0094](0094-mediated-outbound-call.md)'s host-side splice-and-send call and by webhook
  verification ([ADR-0161](0161-http-shaped-verbs-in-the-reference-host.md)). Neither returns one.
- The normative text is the Connectors draft's (restact/restact#434, restact/restact#435). This ADR says why, and what this
  server chose where the draft leaves a choice.

## Context

Applications need user- and app-level secrets, a Stripe key or a service token, to exist as named, governed, rotatable
resources. They have no other home in the stack.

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

**No guest ever holds a value.** `wit/world.wit` has no sockets and no filesystem by design. A value is used only in the
server process, at the moment of use, through `resolve()`. A server that an embedder gives its own lookup has no backend, and
its values come from that lookup at the same points ([below](#a-lookup-an-embedder-supplies-restactd2776)).

**Why not on object paths.** The first form of this decision kept each secret as an object below a configured path pattern,
with a server-provided action for the value. Every rule of the object plane then needed an exception on those paths: writes
from verbs, blobs, accessors, inheritance, hooks, events, listings, seeds, the MCP facet, and a verb name reserved everywhere.
A mistyped path was an ordinary readable object. A root of its own needs none of these: what is not an object cannot be reached
as one, and a server without the feature answers `404` and stores nothing.

## Decision

### D1 — The `SecretsBackend` trait (host structure)

A host-internal trait in the `Store`/`EventTransport` idiom (sync `io::Result`, `Send + Sync`, `ping()`, `label()`):

```rust
// Illustrative shape: the implementation owns the real signatures.
pub trait SecretsBackend: Send + Sync {
    /// Keep a value under its name and the version the caller chose.
    fn put(&self, key: &str, version: &str, value: &[u8]) -> io::Result<()>;
    /// An absent value counts as removed.
    fn delete(&self, key: &str, version: &str) -> io::Result<()>;
    fn purge(&self, values: &[(String, String)]) -> io::Result<()>;
    /// The value kept under that name and version, or None. Callable only from host internals.
    fn resolve(&self, key: &str, version: &str) -> io::Result<Option<Zeroizing<Vec<u8>>>>;
    fn ping(&self) -> io::Result<()>;
}
```

Values are keyed by name **and** version, so two values of one name never overwrite each other and nothing is numbered by the
backend. If a capability-provider tier ([ADR-0051](0051-host-capability-tier-broker.md), rejected) is ever built, its secrets
provider uses this trait and defines no second one.

### D2 — The two adapters

**File backend (the default; what dev and every CI leg use).** A single JSON map at the
operator-configured path — which MUST lie outside the data directory, so backups structurally
exclude values. Boot refuses permissions looser than `0600` (fail-closed). Writes are atomic
(write-temp → fsync → rename → fsync-parent). At-rest posture, stated and accepted: plaintext in
a root-owned `0600` file — the trust domain the JWT-secret env file already occupies, so no new
exposure class; age-encryption is a recorded later hardening. Deterministic, credential-free, no
daemon. It belongs to one node, since a file for each node leaves a secret without a value on the others, so a boot with
`RESTACT_DATABASE_URL` warns. The lock of D6 covers one secret and the file holds all of them, so each change of the file also
takes an exclusive lock on `<file>.lock` beside it: servers that share one file on one machine lose no change and bring no
removed value back. Several nodes use OpenBao.

**OpenBao adapter (the primary documented production backend).** Feature-gated behind the
`openbao` Cargo feature. Speaks KV v2 (`GET/POST /v1/<kv-mount>/data/<key>`) over `ureq` +
rustls — the host's C-free HTTP/crypto posture. The backend credential (an OpenBao token) is
read from the file named by `RESTACT_SECRETS_TOKEN_FILE`, never inline env. A `docker-compose`
harness ships for local development and stays **out of CI**. Boot refuses a token file with
permissions looser than `0600`, the same refusal the file backend carries. OpenBao is MPL-2.0
under the Linux Foundation; HashiCorp Vault itself has been BUSL-1.1 since 2023 and is not open
source — the two MUST NOT be conflated in docs or code comments.

### D2b — Both adapters pass one test

A single test, written against the trait, runs over both adapters (file always; OpenBao under the compose harness, out of CI):
a value is kept by name and version, `resolve` gives nothing for another version, a purge removes what it names and no more, a
delete of an absent value succeeds, `ping`. A behaviour passes on both or is a bug on one, except the audit device (D8).

### D3 — Selection and boot

One variable, dispatched on its scheme, as `RESTACT_DATABASE_URL` is:

| Configuration | Behavior |
|---|---|
| `RESTACT_SECRETS_URL` unset | No token, no backend, and every method on `/secrets` is `404`. |
| `file:/path/to/secrets.json` | File backend. Boot runs `ping()` (open, parse, the `0600` check); failure is fatal. |
| `https://…` (or `http://` loopback) | OpenBao adapter. Boot runs an authenticated `ping()`; failure is fatal. |
| OpenBao URL with `RESTACT_SECRETS_TOKEN_FILE` unset, unreadable, or looser than `0600` | Fatal. |
| OpenBao URL with userinfo, a query or a fragment | Fatal, naming the variable and never the value. Plaintext `http://` to another host only warns. |
| `https?://` without the compiled `openbao` feature, or another scheme | Fatal. A server that offers less than its configuration says would refuse every use of a secret without a reason. |
| `RESTACT_SECRETS_MOUNT` set | Fatal, naming the replacement: the paths it named are ordinary objects now, and ignoring it would hide that. |
| `file:` with entries that an earlier release wrote | Fatal, naming how many. No record can name such a value, so it would stay in the file unnoticed, and the earlier release refuses the file once a new entry is in it, so the operator keeps the old file for a rollback and names a new one. |
| `file:` with `RESTACT_DATABASE_URL` | Boots, with a warning. |
| No authentication configured | Boots, with a warning: every caller is the same anonymous owner. |

The checks run in `serve()` only. An isolation worker holds no backend and no setting of it.

### D4 — `/secrets`, beside `/act`

```
PUT     /secrets/<name>   create, rotate, or change connectors, verifiers and $policy
GET     /secrets/<name>   the members except the value; ?meta=policy and ?meta=access
DELETE  /secrets/<name>   remove every value, then the record
GET     /secrets          the secrets the caller may read
```

The routes exist only where a backend is configured (`server/secrets.rs`). The reference is
[HTTP API: Secrets](../../docs/http-api.md#secrets).

- **The record.** A secret is a metadata record in the object store under the key `@secrets/<name>`, as `@shared/` keys are.
  No object path has an `@` segment, so the data plane, the `object` capability, `query`, `shape`, listings, hooks, events and
  discovery already pass it by, with no check for secrets in any of them.
- **The edge decides first what the request alone decides**: the credential, the name, the parameters, the body's shape. These
  answers are the same for every name. No answer quotes a body, a parser's message included, since a client may have put the
  secret anywhere in it.
- **One audit line for each request**, a refusal included (D8). The line of a `PUT` or `DELETE` is written with the work itself, since the
  handler is dropped when the client disconnects while the work runs on.

### D5 — The rules

R1. **A value is never stored, logged or returned.** It goes from the request to the backend and is zeroized. The record holds
    the version, the two lists, `$owner`, `$policy` and the system stamps.
R2. **A `PUT` merges**, and its members are checked by type. A create without a value is allowed: the bindings can be made
    first. A value is at most 32,768 bytes of UTF-8, and a longer one is `413` before anything stored is read. The OpenBao adapter reads
    at most 64 KiB of an answer, base64 included, so without a limit it could accept a value that it can never give back, and the file
    backend reads every value at each use.
R3. **Authority is what it would be over an object at the same path that carries the secret's own `$policy`**, judged by the same
    engine (`creation.rs` for a create, the effective object policy after it). There is no second set of rules. One rule differs:
    **only the secret's own owner may change its `$policy`**, whatever governs the path (Nathan, 2026-12-27). An anchor created
    above a secret later, or one that changed hands, would otherwise let its owner add themselves to `read` and use a credential
    somebody else supplied.
R4. **Born owner-only.** The creating write stores `{"read":["owner"],"write":["owner"],"delete":["owner"]}`, and a creating
    `$policy` broader than that is `400`: a mistake at birth would share a credential before its owner has looked. The policy
    comes with the creating write, so governed creation is satisfied by it and a governing anchor above reserves the create
    to its owner ([ADR-0085](0085-governed-creation-gate.md), [ADR-0062](0062-prefix-inherited-object-policy.md)).
R5. **Backend first, then the record, fail closed.** Every new value gets a random version. `PUT` stores the value under it, then
    writes the record that names it. A backend failure is `503` and the record is unchanged. A record without a `version` never
    resolves, and a use asks only for the version the record names, so a value that a crash, a reset or a failed write left behind
    is never used.
R6. **Old values go too.** The record that names a new version also remembers, under an internal member, the versions whose
    removal is not confirmed. The server removes them after the write: at most four left by former writes, then the one just replaced,
    and it stops at the first failure or at the request's deadline, so a backend that does not delete cannot hold the secret's lock for
    longer with every rotation. A later write or the `DELETE` tries again. After a
    `204` no value that the secret ever had in service is left in the backend, but for the late write below.
R7. **The name is the key.** A name is a concrete object path that needs no escaping in a URL (printable ASCII without
    `:?#%\{}`, no segment that is empty, `.`, `..` or starts with `@`), so the connector rule, the URL and the backend key agree.

**A failed record write.** The new value is removed only after a definite refusal by the store: a quota, or an error that the database itself
reports. A write that ended in any other way (a lost connection, a timeout) can still commit later, so a read that shows the earlier record
proves nothing, and the value stays and is logged. If the write lands, the secret works with the new value. If it never does, a value is
left that nothing can use. The client gets `503` and settles it by sending the `PUT` again.

One case stays open. The record is written by key, with no condition on what it held, so a late write can land after a later `PUT` that
succeeded, and replace its record. The secret then works with the value of the first `PUT`, and the version of the later one is named nowhere, so
a `DELETE` leaves that value behind. For the same reason the server does not write the earlier record back after an unclear failure: a write
that succeeds does not prove that the first can no longer land. Closing it needs the record written in the transaction that holds the lock.

### D6 — One lock for each secret

A `PUT` and a `DELETE` hold the record's write lock from the first read to the last write, backend calls included, so writes of one
secret never interleave.

- **A `DELETE` that fails** answers `503` and leaves the record. Earlier values may be gone by then, and the one in service goes
  last, so the secret works until that one is removed. When the backend removed it and the answer was lost, the record names a value
  that is gone, and a use is refused `secret-unresolvable`.
- **It ends in one of two ways.** Another `DELETE` removes what is left and then the record. A `PUT` with a value puts the secret back
  in service under a new version. A `PUT` without a value stays `200`: it changes the lists or the policy and restores nothing.
- **A `DELETE` may remove a write that landed after it was decided only if it is decided again on that newer record.** Here
  authority and precondition are judged under the lock that covers the removal, so nothing can land in between.
- **On PostgreSQL the lock is only as good as its connection**, as for every object write: when the connection that holds it is lost,
  another node can take it while the first still works. Random versions bound the harm. Neither node can put the other's value under
  the version its own record names, so no secret ever has the wrong value. What can happen is a secret without a value, a leftover value
  that nothing names, or a `DELETE` that removes the record of a secret which another node has rotated or created again in the meantime, a new
  owner's included; the value of that one stays behind.
- **A create takes no lock on the folders above the name**, unlike the create of an object
  ([ADR-0209](0209-a-write-below-a-governing-anchor-holds-the-anchor.md)). No write of an object reads a secret, so whichever of the two lands first, the result is one that
  a valid order gives. The secret has its own owner-only `$policy` from birth, so an anchor created meanwhile gains no authority over it. The
  lock would also let a slow backend block writes to somebody else's folder.

### D7 — Discovery: `secrets-management`

Advertised exactly when the backend is configured. There is no further member: the root is fixed, so a client that sees the token
knows where to go. The MCP facet and the `restact mcp` bridge have no tool for `/secrets`.

### D8 — Audit

One line for each request but `OPTIONS`, refusals included: operation, name, caller, outcome, time. A request that ends before its work
began is `cancelled`; a write that had begun is finished and its line names the real outcome. Never a value or its length. A name that is
not a valid one is not logged. OpenBao's audit device is an optional layer on top, and the only stated difference between the
adapters.

### D9 — What else touches a secret

- **Quota.** A record counts as one object of its owner.
- **Reset** (`/admin/reset`) removes the records with the other client-created state, then the values as far as the backend answers.
- **Reown** never moves a secret: the new owner would gain the use of a credential the old one supplied. The report counts them in
  `skipped.secrets` ([ADR-0111](0111-ownership-is-fixed-admin-reown.md)). So the secret of an owner who is gone, or of `anonymous` once
  authentication is configured, stays until somebody its policy names in `delete` removes it, or a reset does.
- **The list can end a page early**, with a token, after it has examined many records the caller may not read. So an empty page with a token
  tells that there are many, as in the object listing. Accepted: it names none of them and gives no count.
- **An object at the same path is unrelated.** It neither governs the secret nor is governed by it.

## What is not offered

- **No guest interface**, metadata included. A verb that needs to know of a rotation is told by whoever rotates.
- **No path that returns a value, in any version of this feature.** It would turn every bug of the verb tier into a credential
  disclosure. Wanting one would be a new ADR.
- **No event and no hook.** An event would tell a reader of the topic when a credential changes, and a hook would run code in the
  middle of a change to one.
- **No leases, TTLs, dynamic secrets, signing or token exchange.** Static values only.
- **No new policy action.** Use is `read` on the secret plus its own list of connectors or verifiers (ADR-0094 D4).
- **No CI dependency on OpenBao.** The compose harness is out of CI.

## Alternatives considered

- **Secret values as objects with a tight policy**: see Context.
- **References as objects below a mount pattern, with an action that takes the value**: the first form, see Context.
- **The value in a `PUT` of an object path**: a secret on a mount path and plain data everywhere else, so a mistyped path or a
  server without the feature stored the secret as a readable property with the same `2xx`.
- **Version numbers that count up**: they start again after a `DELETE` or a reset, so a value kept on another node under the name and
  number could serve the next secret of that name.
- **Marking a record whose `DELETE` failed, and refusing a `PUT` without a value**: needed where the removal runs outside the lock.
  Here the lock covers it.
- **A governing anchor's owner manages the policy of secrets below it**, as for objects: rejected for R3's reason.
- **A broker as the enforcement point**: the host already evaluates `$policy`, and a second engine would drift.
- **HashiCorp Vault**: BUSL-1.1 since 2023, so not open source. OpenBao has the same API shape.
- **Infisical**: a Node.js service, PostgreSQL and Redis, for a server that is one binary.
- **SOPS and age as the primary**: encryption of files at rest, not a server. A possible later hardening of the file backend.

## Consequences

- **Tests.** With a planted value, no answer, stored record, log line, trace, event or audit line contains it, on every store and in
  both executor modes. The conformance checks are `OPT/SECRETS-*`, gated on `secrets-management`.
- **Residuals.** (i) A `read` grant lets a principal use the secret through the connectors its owner listed. (ii) The file backend
  keeps plaintext in an owner-only file. (iii) The backend and the object store are two systems: a crash can leave a value behind,
  which is never used and which only a `DELETE` or a later write of the same record can remove, or nobody if no record names it.
  (iv) The request body and the parsers' copies of the value are freed, not zeroed. (v) The metadata record is not reachable by
  verbs, so an application that shows its users which secrets exist asks `/secrets` itself.
- **Upgrade.** Nothing is moved from object paths: [Upgrade from a secrets mount](../../docs/operate/storage.md#upgrade-from-a-secrets-mount).

## A lookup an embedder supplies (restactd#2776)

What webhooks and connectors need of secrets is one question: may this principal use this secret for this purpose, and what is
its value? A program that embeds the server and already keeps its users' secrets, with its own rules, had to copy them into the
server to be asked it. It can now answer the question itself.

- **One trait.** `HostBuilder::secret_lookup` takes a `SecretLookup`: the name, the principal and the use in, a `SecretValue` or a
  `SecretRefusal` out. The use is a connector's path, or a verb's route and owner. The server's own form asks the same internal
  seam (`host/src/secret_lookup.rs`): `read` in the secret's own policy, the list its record stores, the backend's value.
- **The embedder decides.** Its code decides permission and binding, and the server checks neither again. It gets the name as the
  connector or the deployment wrote it, without one leading `/`.
- **Four refusals, no text.** `Denied` (a secret that does not exist included), `NotBound`, `NoValue` and `Failed`. Every error
  type converts into `Failed` and loses its text there, because the text can quote the key. A panic counts as `Failed`. The codes
  are those of ADR-0094 D9 and ADR-0161 D22.
- **Asked at every use.** Neither the value nor the decision is kept, so a refusal holds at the next call. An embedder that calls
  another service caches there, by its own rules.
- **A deployment asks before it takes a lock.** The lookup can be as slow as the service it asks, and the deployment's lock covers
  the object the verb hangs from and, on PostgreSQL, a pooled connection. Under the lock the answer counts only if the secret, scheme,
  route and owner are still the ones asked about; otherwise the deployment is `503` and can be repeated. Each delivery asks again.
- **A call nobody waits for is not sent.** Where the lookup outlasts the request, the connector call is refused before the send.
- **One source per server.** Two lookups, or one beside `RESTACT_SECRETS_URL`, refuse the boot.
- **Discovery.** `webhook-verification`, `mediated-egress` and `llm-connector` need a source of secrets, of either form.
  `secrets-management` is advertised only for the server's own. The `x-restact` schema no longer ties the first to the last.
- **The server process only.** An isolation worker holds no lookup and asks for none, as it holds no backend. The value gets the
  treatment of a built-in one: it is zeroized on drop, held to the length floor and scrubbed from an upstream's answer.

**A value belongs to a version.** The server's own form uses a value only if the backend holds it under the `version` the record
names at that use (D5 R5), and the webhook key cache is keyed by name and version. Versions are random, so a cache on another node
serves neither a rotated key nor that of a deleted secret whose name was created again.

**Rejected.** *An embedder's `SecretsBackend`*: it answers only for the value, so the permission and the binding
would still need a record of each secret in this server. *An error type with a text*: whatever the server did with it, the text would be
one log line away from the key. *Caching an embedder's answer*: a revoked permission would hold on for as long as the entry.
Reach: Rust embedders. There is no environment variable and nothing new on the wire.
