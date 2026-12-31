---
status: accepted
amends: [87]
summary: >-
  The host performs one bounded outbound HTTPS request on an authenticated principal's behalf through a governed connector object, splicing owner-declared ${secret:path} placeholders host-side and never returning a value. A secret travels only where both owners point (two-sided binding), under an operator allowlist, DNS pinning and no redirects. Embedder-facing only; advertised as mediated-egress.
---
# ADR-0094 — The mediated outbound call: the host-side splice-and-send consumer of `resolve()` (feature `mediated-egress`)

- Env flags: `RESTACT_EGRESS_ALLOW` (the operator destination allowlist; unset by default — unset
  means the feature does not exist); `RESTACT_EGRESS_CONNECTOR_PREFIX` (required when ALLOW is
  set: where connector objects are born, D1/D8); `RESTACT_EGRESS_ALLOW_LOOPBACK` (an
  acknowledgement, deterministic test harnesses only); host ceilings
  `RESTACT_EGRESS_MAX_REQUEST_BYTES`, `RESTACT_EGRESS_MAX_RESPONSE_BYTES`,
  `RESTACT_EGRESS_MAX_WALL_MS`, `RESTACT_EGRESS_MAX_INFLIGHT`,
  `RESTACT_EGRESS_MAX_REQUEST_HEADERS`, `RESTACT_EGRESS_MAX_REQUEST_HEADER_BYTES`; and the
  per-principal quota caps `RESTACT_QUOTA_EGRESS_{CALLS,BYTES,WALL_MS}` (D6). Defaults and
  semantics: `docs/configuration.md` and `CLAUDE.md`.
- Feature token: `mediated-egress` (Specification Required registry addition)
- Amends [ADR-0087]: its "no value-returning path" clause gains a consumer, one that still
  returns no value. Webhook verification, at a delivery and at the deploy-time check, also calls `resolve()`
  ([ADR-0161](0161-http-shaped-verbs-in-the-reference-host.md)), and `SecretValue` lives in `secrets.rs`.
- Anchors: the labels **A1–A6** (refinements to D2.1, D4.4, D1 rule 3, D6, scope and D1
  respectively), **OQ5** (the connector prefix) and the scrub-hardening labels in D7.1 are cited
  from `host/src/egress.rs`; they are stable names, not a history.

## Context

[ADR-0087] shipped secrets as **references without values**: a secret's reference object is
governed, rotatable, listable and auditable, but the host deliberately built **no value-returning
path anywhere**; the seam for the first real consumer is host-side resolution at the point of use.

An embedder's agent plane — a process outside the host, driving it as an ordinary API caller —
must let an agent principal call an external HTTP API (a SaaS endpoint, a model gateway) **with a
credential the workspace owner holds**. Releasing the secret value to the agent plane would
*reverse* ADR-0087's clause; splicing host-side *honors* it. Further reasons: the MCP
authorization specification names token passthrough a MUST NOT, and every surveyed production
system that holds secrets on behalf of an untrusted caller (cloud secret stores bound to workers,
storefront function runtimes, MCP gateways) **proxies the call** rather than releasing the secret.

The rejected [ADR-0051] left seven salvage items. This ADR consumes two directly — **(1) the SSRF /
egress-allowlist verification list** and **(4) destination-affinity secret injection** — and
leaves purity classes and the metering ladder to the typed-connector framework ([ADR-0095]),
which builds on this surface.

**Why this is an embedder-facing host surface, not a verb capability or an HTTP route.** Three
callers could plausibly want "perform one outbound request with a secret spliced in":

1. An **uploaded verb**. Raw outbound HTTP from the guest is exactly the capability `world.wit`
   refuses ("intentionally NO wasi:sockets"); ADR-0051 was rejected for brokering it generically.
   Verbs get *typed* interfaces ([ADR-0095]), never this surface.
2. **Any HTTP client**, via a new host route. That would mint a new route family beside `/act` for a
   single consumer's topology, and make the host's outbound reach a public affordance gated only
   by policy — one policy mistake from an open relay.
3. **The embedder's own code** — a native route or native verb registered through the [ADR-0052]
   embedding API, running as the request's authenticated principal. This is the only caller whose
   trust domain already *is* the host's (it is compiled into the same binary), and whose identity
   chain is host-asserted.

The third is the right waist: the host performs the call, the embedder decides when to ask for it,
and the principal is the one the host authenticated. This is the [ADR-0093] D6 posture ("a new
ingress, not a new authority") applied to egress.

## Decision

### D1 — The connector record: the host's contract with a governed object

A **connector** is an ordinary object at any path, addressed and governed under the founding object
grammar, whose members the host reads when asked to perform a call through it. The host reads exactly
these members (all string values, per the draft §Representations string-value rule; JSON-encoded
where structured):

| Member | Required | Meaning |
|---|---|---|
| `destination` | yes | JSON-encoded `{"host": "<dns-name>", "port": "<1–65535>", "tls": "required"}`. `host` is a DNS name — **never an IP literal** (an IP literal is refused at call time; the operator allowlist is the only place an address may be spelled). `port` is written in decimal digits with no sign and no leading zero. `tls` MUST be the literal `"required"` — **everywhere, with no connector-side exception**; any other value refuses the connector. (The harness-only loopback transport downgrade of D5.5 lives in operator configuration, never in this owner-writable object.) |
| `secretRefs` | no | JSON-encoded array of object paths, each the name of a secret ([ADR-0087]). The connector's **declared secret set**: only these references may be spliced into a call through this connector (D4). Absent or `[]` = a credential-free connector. |
| `splice` | required iff `secretRefs` is non-empty **and the connector is untyped** (`kind` absent or `"http"` — a connector used through this surface); a connector of a typed `kind` ([ADR-0095]) MUST NOT carry `splice`, because the typed interface's registry row owns its splice sites. (On this surface any non-`http` kind is refused first, `connector-kind-mismatch`; typed connectors go through their own interface.) | JSON-encoded `{"headers": {"<header-name>": "<template>", …}, "body": {"<json-pointer>": "<template>", …}}` — the **only places a placeholder is honored** (D4.4). Each template is an owner-written string that MAY contain `${secret:<path>}` placeholders; header names are lowercase; body pointers are RFC 6901 pointers into a JSON request body. |
| `pathPrefixes` | no | JSON-encoded array of URL path prefixes (each beginning with `/`). When present, a request path not under one of them is refused. Absent = any path on the destination. |
| `limits` | no | JSON-encoded `{"maxRequestBytes", "maxResponseBytes", "timeoutMs"}`, decimal strings. Each is **clamped to the host ceiling**, never raised past it (the ADR-0071 clamp posture). Absent members take the host ceilings. |

Absent means that the member has no value: the record does not store it, and no inherited value or declared default applies to it. A call is refused `egress-connector-invalid` when a member the host needs has a value the caller may not read, whether the record stores it, an ancestor holds it or it is the declared default. The host never passes over such a value for a farther one or for the default. The answer does not name the member.

Every other member is the embedder's (the companion [ADR-0095] adds `kind`, `purity`, `meterTier`,
`budget`; an embedder may add its own). The host ignores members it does not read and never
validates them. A connector whose required members are absent or malformed is **refused with the
rule named** (`egress-connector-invalid`) — never partially honored.

**Born governed, born explicit.** A connector is a capability — holding `read` on one means "the
host will splice its owner's credential on my behalf" — and a capability MUST NOT be inherited by
accident. Two rules, both host-enforced:

1. A connector MUST carry its **own** `$policy`, established in the creating write (the [ADR-0087]
   R4 / [ADR-0085] self-anchoring birth idiom). Two enforcement points. **At birth (OQ5, A6):** the
   operator declares the positional prefix connectors live under
   (`RESTACT_EGRESS_CONNECTOR_PREFIX`, a path pattern in which `*` and `{seg}` each
   match one segment); a direct write that CREATES an object under it (data-plane or embedder,
   members or bytes) must carry its own
   `$policy` whose `write` and `delete` are each exactly `["owner"]` (rule 3), else the write is
   refused `connector-birth-ungoverned` (422). The ENGINE enforces it inside the object write lock,
   after the write-authorization gates, so it costs no extra store read and an unauthorized writer
   never learns whether the object existed. A direct update of an existing object is an ordinary
   write. **A verb changes nothing under the prefix.** A create, a write, a removal, a binary write
   or a delete of an object there by a verb is refused with the same code, whoever the verb runs as:
   a connector decides where its owner's credential goes, and to run a verb is not to agree to a new
   destination. The rule covers every object call, composed verbs, accessors, hooks, schedule and
   subscription firings and native verbs, at both consistency levels. The path alone decides, before
   the write is authorized, so the answer does not say whether an object exists. The commit checks
   every object it would write again, and a refusal there fails the invocation. A verb's `shared` state
   is not an object, so the rule does not apply to it. The
   predicate is positional, not structural: the host cannot tell a connector from any other object
   by its members, so the prefix supplies a **place** whose occupants must be born governed; the
   host learns one prefix and nothing about any individual connector. **At call time:** a call
   through a connector whose stored record has no `$policy` of its own is refused
   (`egress-connector-ungoverned`), the rule named. Connectors outside the prefix stay callable,
   governed by rules 1 and 3 at call time only (defense in depth). An embedder's creation flow
   writes the policy with the object;
   under a marked governing anchor that creation is an anchor-owner manage act ([ADR-0062] Q3 /
   [ADR-0064]), so under a governed tree only the anchor's owner can create a connector — the same
   "even existence is granted" posture [ADR-0087] D6.2 records for secrets.
2. **The use-grant is the connector's own explicit `read` list, never an inherited one.** The host
   evaluates the calling principal against the connector's stored `$policy.read` matchers (through
   its one engine — `owner`, `sub:`, `role:`, `group:`, `scope:`, `claim:`, `prop:` all resolve as
   [ADR-0062] resolution step 1 says an unmarked self-governing record resolves them); an anchor's
   viewer/editor tiers never satisfy it. An `inherited` entry ([ADR-0062]) hands on exactly those
   readers, so the use-grant skips it, for the connector and for each secret it references: a
   principal whom only that entry admits may see the connector and is refused its use as one who may
   not read it. The inherited read-as-use leak under a governed anchor is
   refused. IAM's `iam:PassRole` is the precedent: it treats handing a credential to a service as a distinct action from
   seeing that the role exists, because every system that has let visibility equal authority has
   documented regrets. A connector born owner-only and widened by an explicit grant is the only
   shape under which "who may reach this destination with this credential" is a list someone wrote.
3. **The host-read members are owner-only — a `write` grant cannot mutate them (A3).** `destination`,
   `secretRefs`, `splice`, and `pathPrefixes` together *are* the capability (where, with what, into
   which slots, on which paths); a non-owner with `write` who could rewrite `splice` or
   `pathPrefixes` would move the owner's credential into different headers, body slots, and paths
   at the same destination. A connector's own `$policy` MUST therefore carry `write: ["owner"]` and
   `delete: ["owner"]`, and the host refuses a call through a connector whose stored policy admits
   any other writer (`egress-connector-ungoverned`, the rule named) — the same posture [ADR-0095]
   D6 requires of a budget's `state`. Widening `read` is the only grant a connector takes. The
   check is **literal equality** on the stored matcher lists: `write` and `delete` are each a
   JSON array of exactly the single string `"owner"`, and every other list refuses — including
   `sub:<the owner's subject>` and `["owner", "role:ops"]`. **A `$policy` that omits
   `write`/`delete` is refused too**, deliberately: the host default is owner-only, so the refusal
   narrows no authority, but it makes the record *say so* — a capability's governance must be
   readable off the stored bytes, not reconstructed from a host default. "Compute whether the list
   happens to admit only the owner" would make the check depend on a semantic-equivalence
   judgement over principal- and instance-dependent matchers (`prop:`, `group:`, `claim:`).

The connector is **not** a new resource kind, route family, or registry: it rides the founding object
grammar, `$policy` evaluation, governed creation ([ADR-0085]), lifecycle events, and Problem Details,
exactly as [ADR-0087] D4 argued for the secret reference. The caller names a connector by path;
the host knows only the one declared birth prefix.

### D2 — The surface: one embedder-facing Rust method, no HTTP route

The embedding API ([ADR-0052]) gains one capability on the request context an embedder-registered
route handler already receives. Illustrative shape — the implementation owns the real signatures:

```rust
// Illustrative. On `RouteContext`, available only in the server process.
pub struct MediatedRequest {
    pub connector: String,                  // object path of the connector (D1)
    pub method: String,                     // GET/POST/PUT/PATCH/DELETE/HEAD only
    pub path_and_query: String,             // begins with `/`
    pub headers: Vec<(String, String)>,     // caller data — NEVER substituted (D4.4, A2)
    pub body: Vec<u8>,                      // caller data — NEVER substituted (D4.4, A2)
}
// Placeholders live only in the connector's owner-written `splice` templates (D1): the
// caller supplies data, the owner supplies the slots, and the host joins them.

pub struct MediatedResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,     // the allowlisted subset (D6)
    pub body: Vec<u8>,                      // bounded (D6), scrubbed (D7)
    pub truncated: bool,
    pub metering: EgressMetering,           // Tier-0 facts: wall_ms, request_bytes, response_bytes
}

impl RouteContext {
    /// `None` when the feature does not exist on this host (D8). Every `Err` carries a
    /// stable `restact_code` (D9) and names the rule that refused.
    pub fn mediated_call(&self, req: MediatedRequest) -> Option<Result<MediatedResponse, EgressError>>;
}
```

Normative obligations on the surface, independent of its exact Rust shape:

1. **The principal is the route's authenticated principal, host-asserted (A1).** The handler
   cannot name a principal; the call executes as whoever the identity chain resolved for the
   inbound request. Normatively: the host resolves it itself (`authenticate_request`), once,
   from the request's own headers, **before the handler runs** (`custom_route_handler`), and
   carries it in a field the handler cannot set. `mediated_call` MUST NOT accept a `Principal`
   — or any caller-nominated identity — in any form, and MUST NOT re-derive it from
   `RouteContext.headers`, which is `pub` on a context the handler owns. A `&Principal` parameter
   would let any embedder-registered native route spend any principal's credential, and
   re-derivation from the headers let an anonymous request reach the send seam as the connector's
   owner by appending one header. A request with no credential resolves
   anonymous and so yields `egress-denied`, structurally rather than by a separate check. A request
   that presents a credential which fails verification never reaches the handler: it is answered
   `401` with the `/act` body. An **anonymous** principal is refused unconditionally
   (`egress-denied`, rule `anonymous`) — a credentialed outbound call on behalf of nobody is
   unattributable. A path-scoped sub-token ([ADR-0092]) is refused centrally, the [ADR-0093] D3
   precedent: its v1 authority is one read operation and nothing this surface does is that.
2. **Server process only — ONE execution locus for every credentialed call.** The surface is
   reachable from routes, which are mounted only in the parent's router. **An isolation
   worker never resolves a secret value**, under this ADR or any typed interface built on it
   ([ADR-0095] D7 states the same rule from the verb tier's side): the value must never exist in a
   process that `process_exec` re-execs per invocation with stdout as its response channel. The
   surface is therefore **not** offered on `NativeCtx` in v1 (a native verb runs in workers too,
   ADR-0052). The worker↔parent channel is a request frame on stdin, the worker's artifact queries and the parent's answers, and a reply frame on stdout (`process_exec.rs`, `frames.rs`); stdin stays open for that exchange ([ADR-0180](0180-workers-hold-no-compile-cache-key.md)). It has no query kind for a call, so there is no mid-invocation path by which a worker could ask the parent to perform the call on its behalf.
   Offering the surface to native verbs, and typed calls under process isolation, share one
   prerequisite: a bidirectional worker↔parent channel over which the **parent** performs the call
   and returns the bounded, scrubbed response (restact#196). Until it exists, the answer under
   process isolation is refusal, not a weaker locus.
3. **Uploaded verbs cannot reach it**, by construction: there is no WIT method, and the
   `ALLOWED_IMPORT_PREFIXES` allowlist (`wasm_exec/types.rs`) is unchanged.
4. **Synchronous, one request, one response.** No streaming, no connection reuse the caller can
   observe, no request pipelining, no WebSocket upgrade. The call holds a blocking slot for its
   round-trip, counted against `RESTACT_EGRESS_MAX_INFLIGHT`.

### D3 — Authorization: the connector's own `read` is the use-grant, and so is the secret's

"Who may call through this connector" is **`read` in the connector object's own explicit `$policy`**
(D1's two birth rules), evaluated by the host's one policy engine under the calling principal. The
manage rules of [ADR-0062]/[ADR-0064]/[ADR-0085] govern who may *write* that policy (under a marked
anchor, the anchor's owner); inheritance never *supplies* it. A principal that cannot read the
connector gets the same refusal it would get reading it directly (absent-indistinguishable; no
existence oracle). There is **no new policy action** and no second authorization kernel — the exact structure
[ADR-0051] was rejected for importing, and the structure [ADR-0087] D5 R3 pins for secrets.

Whether "may bind this secret into an outbound call" is `read` or a new `use` action is **decided:
`read`, on both objects.** A splice of `${secret:<path>}` requires the calling principal to hold `read` on the
secret at `<path>` as well as on the connector. Rationale:

- It is the *only* reading under which [ADR-0087]'s shipped grant flow means what its author intended.
  A grant flow already PUTs `read` onto the reference as the act of granting an agent a secret.
  Under a new `use` action, every existing grant would confer
  nothing and a migration would be owed for a distinction no consumer has asked to draw.
- A principal who may read a reference already learns the secret's existence, name, and rotation
  cadence — a `read` grant on a secret was never a "view metadata only" intent; it was the
  coarsest grant the host could express. Making it *also* the splice grant is the founding posture
  (expose existing authority, never mint a second kernel; [ADR-0079]).
- The **two-sided** destination-affinity rule (D4.1) is what makes `read`-as-use safe: holding `read`
  on a secret confers the ability to have it spliced **only through a connector the secret's own
  owner has bound it to**, and therefore only to that connector's declared destination. A grantee
  who creates their own connector and lists the reference in `secretRefs` gets nothing — the secret
  does not list *their* connector. The grant is not "use this secret anywhere"; it is "use it where
  its owner bound it."

The refinement is recorded, not built: if a consumer ever needs "may see rotation metadata but may not
splice," that is a new canonical-policy action and a new ADR — the founding draft reserves finer
actions as an increment, and the decision here is the one that needs no migration.

Under `runs_as=owner` ([ADR-0044]) the frame's *effective* principal is the one evaluated, exactly as
for every other policy check in that frame; billing and metering (D6) stay the real caller's, rule 4
of that ADR untouched. (Routes have no authority switch; this sentence exists for the D2.2 increment.)

### D4 — Destination affinity: a secret travels only where BOTH its owners point

The `${secret:<path>}` placeholder grammar is `\$\{secret:([^}]+)\}`, where the capture MUST be a
syntactically valid object path under the draft's addressing grammar with no `.` or `..` segment,
and MUST match a `secretRefs` entry **byte-for-byte** — no normalization on either side, so the
connector and the lookup can never disagree about which secret is named.
Splicing is governed by six rules, each refusing with its name:

1. **Two-sided binding (`secret-not-declared` / `secret-not-bound`).** `<path>` MUST be a member of
   the connector's `secretRefs` — **and** the connector's path MUST be a member of the secret
   reference's own `connectors` member: an array of connector paths, which whoever may `write` the
   secret sets at `/secrets/<name>` ([ADR-0087] D4). Both sides must agree, or nothing splices. This is [ADR-0051]
   salvage 4 made structural *from the secret's side* — "`stripe/key` can only ever travel to
   `api.stripe.com`" becomes: the key's owner lists the connectors it may ride, each of which names
   one destination — and it closes the rebinding gap a connector-side-only rule leaves (a grantee
   creating their own connector at another allowlisted destination). The host takes `connectors` from
   the secret's own record. A secret is no object, so nothing is inherited by it and no default applies: one that lists
   no connector is refused `secret-not-bound`.
2. **Secrets only.** `<path>` names a secret, never an object: the lookup asks `/secrets`' records alone, so the splice path
   is no second way to read an object.
3. **Readable (`secret-denied`).** D3's `read` requirement on the reference.
4. **Connector-declared slots only — never caller data (A2).** A placeholder is honored in
   exactly two places: the value templates of the connector's `splice.headers` map, and the string
   templates the connector's `splice.body` map inserts at its JSON-pointer slots. The caller's own
   headers and body are **data, never substituted**: no placeholder appearing in them is ever
   honored, expanded or resolved. They *are* examined, exactly once, for the literal byte
   sequence `${secret:`, and that examination can produce only one outcome, the refusal
   `placeholder-in-caller-data` — a scan that can refuse but never splice is not a substitution
   site. Three distinct refusals keep the slots the owner's: a caller
   header whose name collides with a `splice.headers` entry, or a `splice.body` pointer whose target
   already exists and is non-null in the caller's body, is refused (`splice-slot-conflict` — the
   caller chose a name the owner reserved); a caller body that is not JSON when `splice.body` is
   non-empty is refused (`splice-body-not-json` — the caller sent the wrong shape); and the literal
   byte sequence `${secret:` appearing **anywhere in caller-supplied data** is refused
   (`placeholder-in-caller-data`) rather than passed through — an injected
   placeholder (a model-authored body carrying one, a copied log line) must surface as a named
   refusal, never as a silent no-op the next reviewer reads as "it was spliced." The request line
   (method, path, query) carries no slots at all: it is audited verbatim (D9), and a URL-borne
   credential would either be logged or force a redaction pass over a field the audit must be able to
   trust. APIs that take a credential as a query parameter are out of v1's reach, stated rather than
   discovered.
5. **Whole-value substitution, never interpretation.** The resolved bytes replace the placeholder
   byte-for-byte within the owner's template. No encoding, templating, or escaping is applied beyond
   JSON string escaping when a body slot is written; an owner that needs `Basic` base64 stores the
   already-encoded form as the secret. The host never parses the surrounding value.
6. **Every declared placeholder resolves, or nothing sends (`secret-unresolvable`).** Below.

Rules 1 (its second half) and 3 are the server's own form of the lookup. Where an embedder supplied one, its answer replaces them:
`secret-denied`, `secret-not-bound`, or `secret-unresolvable` when it has no value or failed. The first half of rule 1 and the
others hold for both forms.

A placeholder that survives rules 1–5 is resolved through `SecretsBackend::resolve()` on the
key derived from the reference's concrete path ([ADR-0087] R7) into a zeroize-on-drop buffer that lives exactly as long as the request is being
serialized onto the connection. An unresolvable reference (backend unreachable, key absent —
a reference whose backend entry vanished) refuses the whole call (`secret-unresolvable`, 503-class);
there is **never** a partial send with an empty credential.

### D5 — SSRF: verify, pin, refuse redirects

[ADR-0051] salvage 1, normatively:

1. **Operator allowlist, deny by default.** `RESTACT_EGRESS_ALLOW` is a comma-separated list of
   `host[:port]` entries, `host` a DNS name, a `*.`-prefixed suffix, or an address literal (the one
   place an address may be spelled). A connector whose `destination`
   matches no entry is refused (`egress-not-allowed`). The allowlist is the operator's reach ceiling;
   the connector is the owner's choice within it; the principal's `read` is the grant. Three layers,
   each only narrowing.
2. **Resolve once, verify every address, pin one.** The host resolves `destination.host` itself,
   refuses the call if **any** resolved address falls in a blocked range — loopback, link-local,
   unique-local/private (RFC 1918, fc00::/7), multicast, unspecified, and the cloud-metadata
   addresses (`169.254.169.254`, `fd00:ec2::254`) — and then connects to **exactly one verified
   address**, with TLS SNI and the `Host` header both set to `destination.host`. The connection is
   never re-resolved mid-call (no DNS-rebinding window). "Any address blocked ⇒ refuse" rather than
   "pick a good one" is deliberate: a name that resolves partly into a private range is itself the
   signal.
3. **TLS required, verified.** Certificate verification against the platform trust store, hostname
   verified against `destination.host`. No option disables verification. (Implementation latitude:
   the host's existing `ureq` + rustls posture from the [ADR-0087] OpenBao adapter; a custom resolver
   hook is how the pin lands.)
4. **Redirects are refused, never followed.** A `3xx` response is returned to the caller as a
   **refusal** (`egress-redirect-refused`, carrying the status and a redacted `Location` host — never
   the full `Location`), not as a response body and never followed. Following a redirect would
   re-open every rule above against a destination the owner never declared.
5. **The loopback acknowledgement.** Deterministic test harnesses need a destination on the loopback
   interface with plain `http`. An allowlist entry whose host is the literal `127.0.0.1`, `::1`, or
   `localhost` is honored **only** when `RESTACT_EGRESS_ALLOW_LOOPBACK` is set (presence-checked).
   Under the acknowledgement the **host itself** downgrades the transport for that entry alone
   (plain `http`, the block-list exemption covering exactly that address); the connector's
   `destination.tls` stays the literal `"required"` as D1 demands — the exception is a property of
   operator configuration, never of an owner-writable object, so no connector anywhere can *ask* for
   it. Boot prints one `warning:` line naming the override. Without the
   acknowledgement, such an entry is a **fatal boot error** (not silently dropped — a harness that
   forgot the variable must fail loudly, and an operator who typed one by accident must see it).
   This is the only path by which a non-public destination is ever reachable, and it is never the
   default.

### D6 — Bounds and metering

- **Request**: `maxRequestBytes` (clamped to `RESTACT_EGRESS_MAX_REQUEST_BYTES`), methods
  restricted to the six in D2 (`invalid-input`), header count and total header bytes
  capped by host constants (`RESTACT_EGRESS_MAX_REQUEST_HEADERS`,
  `RESTACT_EGRESS_MAX_REQUEST_HEADER_BYTES`; over either → `egress-bounds-exceeded`, before a
  socket exists), no `Transfer-Encoding`/`Connection`/`Host`/`Content-Length` from the caller
  (host-set).
- **Identity headers**: a call that carries one of the four headers the host reads an unsigned
  identity from (`RESTACT_TRUSTED_IDENTITY_HEADER` and its roles, scopes and groups forms) is
  refused `invalid-input`, and a connector whose `splice.headers` names one is
  `egress-connector-invalid`, whatever the destination and the letter case. A destination that is
  this host itself, reached from an address it trusts, would take the header at its word. The names
  come from the resolved authentication configuration. An `llm` connector ([ADR-0095]) names no
  header, so the rule has nothing to refuse there.
- **Response**: body read up to `maxResponseBytes` (clamped to `RESTACT_EGRESS_MAX_RESPONSE_BYTES`)
  and then **cut, with `truncated: true`** — never silently complete. Headers returned are a
  fixed five-name allowlist (A4): `content-type`, `content-length`, `retry-after`, `x-request-id`
  and `mcp-session-id`, never `set-cookie`, never `authorization`/`www-authenticate` echoes.
  `mcp-session-id` (follow-up fix (1)) is present so an embedder building a stateless MCP-over-HTTP proxy can SEE a
  session id in order to refuse it (the host holds no session state across mediated calls); a
  stripped header cannot be seen, and exposing it grants the host no session semantics. Provider
  usage is read from the response *body* ([ADR-0095]), not from headers; a typed interface that
  ever needs a usage header widens the set there, naming it.
- **Time**: `timeoutMs` clamped to `RESTACT_EGRESS_MAX_WALL_MS`, covering connect + TLS + full body.
- **Concurrency**: `RESTACT_EGRESS_MAX_INFLIGHT` across the process; exhaustion refuses
  (`unavailable`, 503) rather than queues.
- **Metering (Tier 0 of ADR-0051 salvage 3)**: every call — including refusals past the policy
  gate — debits the calling principal's quota with `egress_calls`, `egress_bytes` (request +
  response) and `egress_wall_ms`, new dimensions on the existing per-principal windowed quota
  ([ADR-0057]; caps `RESTACT_QUOTA_EGRESS_{CALLS,BYTES,WALL_MS}`). A caller over one of the three
  gets the frozen draft's reserved `quota` code (429), not `unavailable`, which means "every slot
  is full, retry now". `MediatedResponse` returns the same Tier-0 facts so the embedder can ledger
  them (the spend plane is [ADR-0095] D6). The three dimensions are tallied **per node**, like the
  `storage` dimension (ADR-0053), even on PostgreSQL; cross-node accounting needs a `quota_usage`
  schema migration and a widened `QuotaStore`, so on an N-node cluster the effective caps are N×.

### D7 — The invariant: a resolved value never enters a caller-visible or persisted string

> A value returned by `resolve()` MUST NOT appear, in whole or in part, in: the `MediatedResponse`
> (body, headers, error detail); any Problem Details response; any log line, audit record, event
> payload, or stored object; any panic or backtrace text; or the process's stdout/stderr.

Mechanisms, each required:

1. **Response scrubbing.** Every resolved value is searched for byte-exact in the response body
   and headers and replaced with the fixed marker `[redacted:secret]`, so an upstream that echoes
   the credential (an error page quoting the header it received, a debug endpoint) cannot launder
   it back through the host. Scrubbing is a *backstop*; the primary guarantee is that nothing on
   the host's side ever formats the value into a string at all. It is built in labeled layers:
   - **Base (fix round 1).** The whole value, and — for values ≥ 16 bytes — every contiguous
     16-byte-or-longer window of the raw value. A shorter window would redact ordinary text; a
     longer one would miss a value split across a boundary.
   - **Floor and re-encodings (fix round 2, C1).** A resolve-time floor `MIN_SECRET_LEN` of 8
     bytes: a shorter value cannot be scrubbed without also redacting ordinary text of the same
     length, so the call is refused before it is spliced or sent (`secret-too-short`). A fixed set
     of exact-match re-encodings learned per value alongside the raw bytes: JSON-string-escaped,
     percent-encoded (upper and lower hex), and base64 (standard and URL-safe, padded and
     unpadded). A transform outside this list (a cipher, a hash) is NOT caught; the structural
     guarantee covers it.
   - **Truncation-tail trim (fix round 3, R3; body only — follow-up fix (2)).** If the SCRUBBED
     body of a response the read actually cut at the cap ends in a proper prefix (1–15 bytes) of
     any learned form, that tail is cut too (longest match wins; `truncated` stays as the read set
     it). It is applied only to a truncated body, never a header value or `EgressError::detail`:
     headers are never cut by this host's read, so trimming them could only be a false positive.
     A tail that is not a prefix of anything learned is left byte-for-byte.
   **What is guaranteed, exactly:** redaction of (1) the WHOLE value, in any listed encoding,
   appearing as a standalone run; (2) any 16-byte-or-longer contiguous window of the RAW value;
   (3) a truncation tail on a truncated body. Nothing else is claimed: a fragment that is not a
   prefix (the value's middle or suffix surviving elsewhere than the end of a truncated plane) or
   an unlisted transform is covered, if at all, only by the structural guarantee.
2. **Error discipline.** `EgressError.detail` is built from the rule name, the connector path, the
   secret reference *path* (never its resolved bytes, never its length), the destination and the
   upstream status. The request body and headers are never quoted in an error.
3. **Zeroization.** The resolved buffer is `Zeroizing` ([ADR-0087] D1) and dropped before the
   response is returned; it is never cloned into a `String`, never captured by a tracing span,
   never serialized.
4. **The adversarial test obligation.** A black-box fixture plants a distinctive value as a
   secret and points a connector at a harness server that echoes every request header and body
   into its response, answers with a `3xx` whose `Location` carries the value, and returns a body
   larger than `maxResponseBytes` with the value straddling the cut. It asserts — grep-level over
   the returned response, stdout/stderr, every audit line, every stored object and every SSE
   frame — that the planted value occurs **zero** times while the harness's own log proves it
   *did* receive it. Companion fixtures: the audit record names the reference path and not the
   value; and a planted `${secret:<path>}` (real, declared, readable) inside the *caller's* body
   and a caller header is refused (`placeholder-in-caller-data`) with the harness receiving
   **nothing**. A test that can only show the happy path is not this test.

### D8 — Discovery token `mediated-egress`, and when the feature exists

The feature is **opt-in and absent by default**, and the interlock is deliberately **asymmetric**:

- `RESTACT_EGRESS_ALLOW` unset → the feature does not exist, whatever else is configured. A host
  with secrets ([ADR-0087]) in service and no allowlist boots **exactly as without this ADR** —
  no warning, no token, `RouteContext::mediated_call` returns `None` (an embedder's route answers
  `404 not-found`), no quota dimension registered, byte-identical.
- `RESTACT_EGRESS_ALLOW` set **without** a source of secrets (`RESTACT_SECRETS_URL`, or an embedder's lookup, [ADR-0087](0087-secrets-backend-and-mediated-mount.md#a-lookup-an-embedder-supplies-restactd2776)), **or without
  `RESTACT_EGRESS_CONNECTOR_PREFIX`** → a **fatal boot error** (an `error:` line naming the
  missing variable): an allowlist with nothing to splice, or with no declared place for connectors
  to be born governed, is a misconfiguration.
- All present → the feature exists and the token is advertised.

The registry row for `mediated-egress` in `spec/registries/feature-tokens.md` is normative and the
Connectors draft carries §mediated-egress. The token is a **client-facing** promise even though the surface
is embedder-facing: an embedder's own route that exposes a mediated call gates *that* route on
this token, and a client seeing it may rely on every bound above holding behind whatever embedder
route it is offered. No token, no mediated call behind any embedder route.

### D9 — Audit and the error taxonomy

Every call — including every refusal — emits a host-side audit record in the [ADR-0087] D8 sense
(the standard logging surface, never an SSE topic): principal subject, connector path, destination
`host:port`, method, request path (query string included — safe by D4.4), the **set of secret
reference paths spliced** (never values, never lengths), outcome, upstream status, Tier-0
metering, and — on refusal — the rule name. Stable `restact_code` values, each mapping to a
distinct caller fallback:

| `restact_code` | HTTP class | Meaning |
|---|---|---|
| `egress-denied` | 403 | the principal lacks `read` in the connector's own policy (or is anonymous / a sub-token); rule named |
| `egress-connector-invalid` | 422 | required connector members absent/malformed, `tls` not `"required"`, IP-literal host, `secretRefs` without `splice` on an untyped connector, `splice.headers` naming a header the host reads an identity from |
| `connector-kind-mismatch` | 422 | a typed connector reached this untyped surface (any non-`http` kind is refused first, before `splice` validation) |
| `egress-connector-ungoverned` | 403 | the connector carries no `$policy` of its own, or its policy is not D1 rule 3's literal owner-only |
| `connector-birth-ungoverned` | 422 | D1 rule 1's write rule: a direct create under the connector prefix is not born governed, or a verb changes an object there (a separate code from the 403 above, which refuses a CALL through a stored connector) |
| `invalid-input` | 422 | method outside D2's six, or a header the host reads an identity from |
| `splice-slot-conflict` / `splice-body-not-json` | 422 | D4 rule 4's caller-shape refusals |
| `egress-not-allowed` | 403 | destination not in `RESTACT_EGRESS_ALLOW`, or path not under `pathPrefixes` |
| `egress-blocked-address` | 403 | a resolved address falls in a blocked range |
| `secret-not-declared` / `secret-not-bound` / `secret-denied` / `placeholder-in-caller-data` | 403 | D4 rules 1–4 |
| `secret-too-short` | 403 | D7.1's floor: refused before it is spliced |
| `secret-unresolvable` | 503 | backend unreachable or key absent at send time |
| `secret-not-utf8` | 422 | D4.5 forbids interpretation, so a value that cannot be spelled into a header or JSON string is refused rather than sent mangled |
| `egress-redirect-refused` | 502 | upstream answered `3xx` |
| `egress-bounds-exceeded` | 413 | request exceeds `maxRequestBytes` / header caps |
| `egress-upstream-error` | 502 | connect/TLS/timeout failure (upstream `4xx`/`5xx` are **responses**, not errors) |
| `unavailable` | 503 | `RESTACT_EGRESS_MAX_INFLIGHT` exhausted |

With mediated egress unavailable, the `llm` path answers `501 unsupported-feature` and an embedder route
that gets `None` answers `404 not-found`
([ADR-0150](0150-host-error-codes-registered-or-mapped.md)). `secret-not-utf8` is `422` because the stored
value stays unusable until its owner rewrites it.

## What is NOT asked

- **No HTTP route.** The host mints no `/act/…:egress` or similar. An embedder that wants its
  clients to reach a mediated call registers its own route and inherits every bound above.
- **No verb-tier access** — not uploaded verbs (no WIT), not native verbs (D2.2). Verbs get typed
  interfaces ([ADR-0095]).
- **No value-returning path, still.** The value is consumed on the host's side of every boundary
  and returned across none; D7's test is how that claim stays true.
- **No `use` policy action** (D3 decides `read`).
- **No redirects, retries, caching, connection pooling observable to callers, streaming,
  WebSockets, HTTP/2 push, or request signing** (AWS SigV4-style signing needs the value in a
  computation, not a splice; a signing *typed* interface is the shape if ever wanted).
- **No URL-borne credentials, and no placeholders in caller data** (D4.4).
- **No resolve, and no outbound, from isolation workers** (D2.2).
- **No operator-wide secret** (every splice names a governed reference).
- **No MCP transport semantics (A5).** A **stateless, JSON-answering** MCP request — one POST, one
  JSON response, no session — is an ordinary request/response pair and fits D2.4; an embedder
  that wants a credentialed one registers its own route. An MCP server that answers a POST with
  an **SSE stream**, or establishes a **session** (`Mcp-Session-Id`) whose continuity the caller
  must observe, does not fit (D2.4 forbids streaming and caller-observable connection reuse) and
  stays credential-free. This is a scope statement, not a refusal: nothing in D5/D6 inspects the
  response's content type, so an SSE-answering server yields a truncated, useless body rather than
  an error; an embedder that receives `content-type: text/event-stream` has reached a server
  outside this scope. ([ADR-0093]'s facet is the *ingress* side and is unaffected.)

## Alternatives considered

- **Release the value to the embedder's agent plane** — rejected: reverses ADR-0087's clause, puts
  plaintext in a process with an LLM in it, and is the MCP-spec token-passthrough MUST NOT in
  another costume.
- **A value-returning `resolve` on `NativeCtx`/`RouteContext` for embedder code** ("the embedder
  is trusted anyway") — rejected: the embedder's *binary* is trusted, but every string it formats
  is one log line from a model-visible context, and the D7 invariant is only provable when the
  host never hands the bytes over. Splice-and-send keeps the proof local to one module.
- **A generic host HTTP route (`POST /act/egress`)** — rejected: a public relay affordance gated
  only by policy, a new route family for one topology, and a surface a second implementation
  would not recognize.
- **A `use` policy action** — rejected (D3): a migration for a distinction no consumer draws.
- **Following redirects to allowlisted destinations only** — rejected: a redirect is a
  destination the owner did not declare; refuse and let the owner declare the real endpoint.
- **Allowing IP-literal destinations in connectors** — rejected: an owner-writable IP is a way
  around the DNS verification step.
- **`NativeCtx` access with a worker-side `resolve()`** — rejected: plaintext must never exist in
  a re-exec'd-per-invocation process whose stdout is the response channel.
- **Let a verb change a connector its principal owns** — rejected: running a verb would then be enough
  to agree to a new destination for one's credential. The owner changes a connector with a direct write.

## Consequences

- A new `host/src/egress.rs` holds the surface; the registry row, the `featureToken` enum entry
  in `openapi/x-restact-extension.schema.json` and its vendored `plugins/` copies, and the
  discovery push accompany it. `SecretsBackend::resolve()` has two callers: the secret lookup
  (`host/src/secret_lookup.rs`), which this call and the deploy-time check of a `verify` declaration ask, and the webhook key cache
  ([ADR-0161](0161-http-shaped-verbs-in-the-reference-host.md)). None returns a value to a caller.
- The D7 adversarial fixture is the acceptance gate; the D5 matrix (each blocked range, a
  partly-private name, a rebinding name, `3xx` refusal, hostname mismatch), the D4 six-rule
  matrix (both halves of the two-sided binding), the D1/D3 governance matrix (including an
  inherited-only `read` refused), and every D8 interlock row including the asymmetry are pinned
  by tests (`scripts/egress-test.sh`, host tests).
- **Residuals, honest:** (i) the scrub is a backstop that cannot catch a value transformed by the
  upstream outside D7.1's listed set — the primary guarantee is structural, and the
  injected-placeholder path is closed by refusal (D4.4), not by the scrub; (ii) affinity is a
  statement of two owners' intent, not of the secret's *purpose*: an owner who lists a connector
  at the wrong allowlisted destination has bound it there (the operator allowlist is the ceiling
  on that mistake, and the audit record names every destination a reference was spliced toward);
  (iii) Tier-0 metering counts bytes and calls, not money (cost accounting is [ADR-0095]'s), and
  is per node (D6); (iv) native verbs and typed calls under process isolation are owed the
  bidirectional worker channel (D2.2, restact#196); (v) the positive TLS path has no local test:
  D5.3's rejection cases are tested (a certificate for another name, a self-signed certificate
  for the right name), but nothing in this host can add a trust root or disable verification, so
  a *successful* TLS call to a test-owned origin cannot be written without weakening that guard,
  and the transport path is exercised over plain `http` under the D5.5 acknowledgement.

[ADR-0031]: 0031-object-policy-inheritance-accessors.md
[ADR-0044]: 0044-runs-as-owner.md
[ADR-0051]: 0051-host-capability-tier-broker.md
[ADR-0052]: 0052-native-verbs-and-embedding-api.md
[ADR-0057]: 0057-windowed-quota.md
[ADR-0062]: 0062-prefix-inherited-object-policy.md
[ADR-0064]: 0064-manage-gated-anchor-policy-rewrite.md
[ADR-0071]: 0071-verb-object-query.md
[ADR-0079]: 0079-fresh-key-deploy-authorization.md
[ADR-0085]: 0085-governed-creation-gate.md
[ADR-0087]: 0087-secrets-backend-and-mediated-mount.md
[ADR-0092]: 0092-path-scoped-sub-tokens.md
[ADR-0093]: 0093-remote-mcp-facet.md
[ADR-0095]: 0095-typed-connectors-llm.md
