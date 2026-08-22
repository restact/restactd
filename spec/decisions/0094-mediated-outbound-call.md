# ADR-0094 — The mediated outbound call: the host-side splice-and-send consumer of `resolve()` (amends ADR-0087; feature `mediated-egress`)

- Status: proposed
- Date: 2026-08-22
- Amends: [ADR-0087](0087-secrets-backend-and-mediated-mount.md) (the "no value-returning path" clause
  gains its first consumer — one that still returns no value)
- Env flags: `RESTACT_EGRESS_ALLOW` (the operator destination allowlist; unset by default — unset
  means the feature does not exist); `RESTACT_EGRESS_ALLOW_LOOPBACK` (an acknowledgement, for
  deterministic test harnesses only); `RESTACT_EGRESS_MAX_RESPONSE_BYTES`, `RESTACT_EGRESS_MAX_WALL_MS`,
  `RESTACT_EGRESS_MAX_INFLIGHT` (host ceilings with defaults; the implementing change owns the numbers)
- Feature token: `mediated-egress` (new; Specification Required registry addition)

## Context

This is an incoming ask from the downstream consumer (the embedder whose agent-integration program
drove [ADR-0087] and [ADR-0093]); its owner adopted the underlying design on 2026-08-22 after an
expert-board review, and pre-approved its filing. File:line cites below are at rev `8a1560d`.

[ADR-0087] shipped secrets as **references without values**: a secret's reference object is
governed, rotatable, listable, and auditable, but the host deliberately built **no value-returning
path anywhere** — "v1 has no value consumer and no value-returning path, anywhere: what ships is the
reference resource, its governance, its lifecycle, and the seam the first real consumer (the future
egress ADR) will resolve values through host-side at the point of use" (ADR-0087 Context, ll. 52–55).
`SecretsBackend::resolve()` exists, is conformance-tested, and has **zero callers**
(`host/src/secrets.rs:54`, `:67`).

The consumer now has the consumer that seam was reserved for. Its agent plane — a process outside the
host, driving the host as an ordinary API caller — must let an agent principal call an external HTTP
API (a SaaS endpoint, a model gateway) **with a credential the workspace owner holds**, and its board
ruled on the mechanism: the original draft released the secret value to the agent plane; the board
reshaped that (6/6) to **host-side splice-and-send**, because releasing the value would *reverse*
ADR-0087's clause while splicing host-side *honors* it. The evidence the board recorded: ADR-0087:54
names the intended consumer as host-side point-of-use; the MCP authorization specification names
token passthrough a MUST NOT; every surveyed production system that holds secrets on behalf of an
untrusted caller (cloud secret stores bound to workers, storefront function runtimes, MCP gateways)
**proxies the call** rather than releasing the secret.

The rejected [ADR-0051] left four salvage items "for any future per-ability gated interface"
(ADR-0051 §Salvage). This ADR consumes two of them directly — **(1) the SSRF / egress-allowlist
verification list** and **(4) destination-affinity secret injection** — and leaves purity classes
and the metering ladder to the companion typed-connector framework ([ADR-0095]), which builds on the
surface defined here.

**Why this is an embedder-facing host surface and not a verb capability or an HTTP route.** Three
callers could plausibly want "perform one outbound request with a secret spliced in":

1. An **uploaded verb**. Raw outbound HTTP from the guest is exactly the capability `world.wit`
   refuses ("intentionally NO wasi:sockets"), ADR-0051 was rejected for brokering it generically, and
   the consumer's own refusal list ("typed-connectors-only egress") forbids it. Verbs get *typed*
   interfaces ([ADR-0095]), never this surface.
2. **Any HTTP client**, via a new host route. That would mint a new route family beside `/v1` for a
   single consumer's process topology, and would make the host's outbound reach a public HTTP-plane
   affordance gated only by policy — one policy mistake from an open relay.
3. **The embedder's own code** — a native route or native verb registered through the
   [ADR-0052] embedding API, running as the request's authenticated principal. This is the only caller
   whose trust domain already *is* the host's (it is compiled into the same binary), and whose
   identity chain is already host-asserted.

The third is the right waist: the host performs the call, the embedder decides when to ask for it,
and the principal on whose behalf it is performed is the one the host authenticated. This is the
[ADR-0093] D6 posture ("a new ingress, not a new authority") applied to egress.

## Decision

### D1 — The connector record: the host's contract with a governed object

A **connector** is an ordinary object at any path, governed like any other object, whose members the
host reads when asked to perform a call through it. The host reads exactly these members (all string
values, per the draft §Representations string-value rule; JSON-encoded where structured):

| Member | Required | Meaning |
|---|---|---|
| `destination` | yes | JSON-encoded `{"host": "<dns-name>", "port": "<1–65535>", "tls": "required"}`. `host` is a DNS name — **never an IP literal** in v1 (an IP literal is refused at call time; the operator allowlist is the only place an address may be spelled). `tls` MUST be the literal `"required"`; any other value refuses the connector. |
| `secretRefs` | no | JSON-encoded array of object paths, each a reference object under the [ADR-0087] mount. The connector's **declared secret set**: only these references may be spliced into a call through this connector (D4). Absent or `[]` = a credential-free connector. |
| `pathPrefixes` | no | JSON-encoded array of URL path prefixes (each beginning with `/`). When present, a request path not under one of them is refused. Absent = any path on the destination. |
| `limits` | no | JSON-encoded `{"maxRequestBytes", "maxResponseBytes", "timeoutMs"}`, decimal strings. Each is **clamped to the host ceiling**, never raised past it (the ADR-0071 clamp posture). Absent members take the host ceilings. |

Every other member is the embedder's (the companion [ADR-0095] adds `kind`, `purity`, `meterTier`,
`budget`; an embedder may add its own). The host ignores members it does not read and never
validates them. A connector whose required members are absent or malformed is **refused with the
rule named** (`egress-connector-invalid`) — never partially honored.

The connector is **not** a new resource kind, route family, or registry: it rides the founding object
grammar, `$policy` evaluation, governed creation ([ADR-0085]), lifecycle events, and Problem Details,
exactly as [ADR-0087] D4 argued for the secret reference. Nothing in the host knows *where* connectors
live; the caller names one by path.

### D2 — The surface: one embedder-facing Rust method, no HTTP route

The embedding API ([ADR-0052]) gains one capability on the request context an embedder-registered
route handler already receives. Illustrative shape — the implementation owns the real signatures:

```rust
// Illustrative. On `RouteContext` (lib.rs:404), available only in the server process.
pub struct MediatedRequest {
    pub connector: String,                  // object path of the connector (D1)
    pub method: String,                     // GET/POST/PUT/PATCH/DELETE/HEAD only
    pub path_and_query: String,             // begins with `/`; placeholders REFUSED here (D4)
    pub headers: Vec<(String, String)>,     // values MAY carry `${secret:<path>}` placeholders
    pub body: Vec<u8>,                      // MAY carry placeholders (UTF-8 scanned)
}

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

1. **The principal is the route's authenticated principal, host-asserted.** The handler cannot
   name a principal; the call executes as whoever the identity chain (`host/src/auth.rs`) resolved
   for the inbound request. An **anonymous** principal is refused unconditionally
   (`egress-denied`, rule `anonymous`) — a credentialed outbound call on behalf of nobody is
   unattributable. A path-scoped sub-token ([ADR-0092]) is refused centrally, the [ADR-0093] D3
   precedent: its v1 authority is one read operation and nothing this surface does is that.
2. **Server process only.** The surface is reachable from routes, which are mounted only in the
   parent's router (lib.rs:497). It is deliberately **not** offered on `NativeCtx` in v1: a native verb
   runs in isolation workers too (ADR-0052), and the value must never be resolved in a process that
   `process_exec` re-execs per invocation with stdout as its response channel. Offering it to native
   verbs is a recorded increment whose prerequisite is a parent-side callback over the existing worker
   IPC (the ADR-0051 "worker calls back to the parent" consequence).
3. **Uploaded verbs cannot reach it**, by construction: there is no WIT method, and the
   `ALLOWED_IMPORT_PREFIXES` allowlist (`host/src/wasm_exec.rs`) is unchanged.
4. **Synchronous, one request, one response.** No streaming, no connection reuse the caller can
   observe, no request pipelining, no WebSocket upgrade. The call holds a blocking slot for its
   round-trip, counted against `RESTACT_EGRESS_MAX_INFLIGHT` (the ADR-0051 blocking-I/O consequence,
   bounded the same way).

### D3 — Authorization: the connector's `read` is the use-grant, and so is the secret's

"Who may call through this connector" is **`read` on the connector object**, evaluated by the host's
one policy engine under the calling principal — the inheritance, anchor, and manage rules of
[ADR-0062]/[ADR-0064]/[ADR-0085] all apply unchanged. A principal that cannot read the connector gets
the same refusal it would get reading it directly (absent-indistinguishable; no existence oracle).
There is **no new policy action** and no second authorization kernel — the exact structure
[ADR-0051] was rejected for importing, and the structure [ADR-0087] D5 R3 pinned for the mount.

[ADR-0087] deliberately deferred one question to this ADR: "Whether 'may bind this secret into an
outbound call' is `read` or a new `use` action" (ADR-0087 §What is NOT asked). **Decided: `read`, on
both objects.** A splice of `${secret:<path>}` requires the calling principal to hold `read` on the
reference object at `<path>` as well as on the connector. Rationale:

- It is the *only* reading under which [ADR-0087]'s shipped grant flow means what its author intended.
  That ADR's residual (i) says "a v1 grant confers metadata visibility only — there is no value access
  to confer until egress lands"; the consumer's grant flow already PUTs `read` onto the reference as
  the act of granting an agent a secret. Under a new `use` action, every existing grant would confer
  nothing and a migration would be owed for a distinction no consumer has asked to draw.
- A principal who may read a reference already learns the secret's existence, name, and rotation
  cadence — a `read` grant on a secret reference was never a "view metadata only" intent; it was the
  coarsest grant the host could express. Making it *also* the splice grant is the founding posture
  (expose existing authority, never mint a second kernel; [ADR-0079]).
- The destination-affinity rule (D4) is what makes `read`-as-use safe: holding `read` on a secret
  confers the ability to have it spliced **only into calls to the one destination its connector
  declares**. The grant is not "use this secret anywhere"; it is "use it where its owner bound it."

The refinement is recorded, not built: if a consumer ever needs "may see rotation metadata but may not
splice," that is a new canonical-policy action and a new ADR — the founding draft reserves finer
actions as an increment, and the decision here is the one that needs no migration.

Under `runs_as=owner` ([ADR-0044]) the frame's *effective* principal is the one evaluated, exactly as
for every other policy check in that frame; billing and metering (D6) stay the real caller's, rule 4
of that ADR untouched. (Routes have no authority switch; this sentence exists for the D2.2 increment.)

### D4 — Destination affinity: a secret travels only where its connector points

The `${secret:<path>}` placeholder grammar is `\$\{secret:([A-Za-z0-9_./-]+)\}`, where the capture is
an object path. Splicing is governed by five rules, each refusing with its name:

1. **Declared-set only (`secret-not-declared`).** `<path>` MUST be a member of the connector's
   `secretRefs`. A placeholder naming any other reference — even one the principal can read — is
   refused. This is [ADR-0051] salvage 4 made structural: the owner who writes `secretRefs` binds each
   secret to exactly one destination, and a caller cannot re-bind it by naming it.
2. **Mount-resident only (`secret-not-mount`).** `<path>` MUST match the configured
   `RESTACT_SECRETS_MOUNT` pattern ([ADR-0087] D3). A placeholder naming an ordinary object is refused
   — an ordinary object's members are already readable through the data plane, and the splice path
   must never become a second way to read one.
3. **Readable (`secret-denied`).** D3's `read` requirement on the reference.
4. **Header values and body only (`secret-in-url`).** Placeholders are honored in header values and
   in the request body. A placeholder in the method, the path, or the query string is refused. Reason:
   the request line is audited verbatim (D7); a URL-borne credential would either be logged or force
   a redaction pass over a field the audit must be able to trust. APIs that take a credential as a
   query parameter are out of v1's reach, stated rather than discovered.
5. **Whole-value substitution, never interpretation.** The resolved bytes replace the placeholder
   byte-for-byte. No encoding, templating, or escaping is applied; a caller that needs `Basic` base64
   stores the already-encoded form as the secret. The host never parses the surrounding value.

A placeholder that survives all five rules is resolved through `SecretsBackend::resolve()` on the
key derived from the reference's concrete path ([ADR-0087] R7) — **the first and only caller of that
method** — into a zeroize-on-drop buffer that lives exactly as long as the request is being
serialized onto the connection. An unresolvable reference (backend unreachable, key absent —
a reference whose backend entry vanished) refuses the whole call (`secret-unresolvable`, 503-class);
there is **never** a partial send with an empty credential.

### D5 — SSRF: verify, pin, refuse redirects

[ADR-0051] salvage 1, normatively:

1. **Operator allowlist, deny by default.** `RESTACT_EGRESS_ALLOW` is a comma-separated list of
   `host:port` entries, `host` a DNS name or a `*.`-prefixed suffix. A connector whose `destination`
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
   `localhost` is honored **only** when `RESTACT_EGRESS_ALLOW_LOOPBACK` is set (presence-checked), in
   which case that entry alone may use `tls:"optional"` in its connector and the block-list exemption
   covers exactly that address. Boot prints one `warning:` line naming the override. Without the
   acknowledgement, such an entry is a **fatal boot error** (not silently dropped — a harness that
   forgot the variable must fail loudly, and an operator who typed one by accident must see it).
   This is the only path by which a non-public destination is ever reachable, and it is never the
   default.

### D6 — Bounds and metering

- **Request**: `maxRequestBytes` (clamped to the host ceiling), methods restricted to the six in D2,
  header count and total header bytes capped by host constants, no `Transfer-Encoding`/`Connection`/
  `Host`/`Content-Length` from the caller (host-set).
- **Response**: body read up to `maxResponseBytes` (clamped to `RESTACT_EGRESS_MAX_RESPONSE_BYTES`)
  and then **cut, with `truncated: true`** — never silently complete; headers returned are a fixed
  allowlist (`content-type`, `content-length`, `retry-after`, `x-request-id`, and the provider-usage
  headers [ADR-0095] names), never `set-cookie`, never `authorization`/`www-authenticate` echoes.
- **Time**: `timeoutMs` clamped to `RESTACT_EGRESS_MAX_WALL_MS`, covering connect + TLS + full body.
- **Concurrency**: `RESTACT_EGRESS_MAX_INFLIGHT` across the process; exhaustion refuses
  (`egress-busy`, 429-class) rather than queues.
- **Metering (Tier 0 of ADR-0051 salvage 3)**: every call — including refusals past the policy gate
  — debits the calling principal's quota with `egress_calls`, `egress_bytes` (request + response), and
  `egress_wall_ms`, new dimensions on the existing per-principal windowed quota ([ADR-0057]). Safety
  bounds need no counterparty cooperation; the `MediatedResponse` returns the same Tier-0 facts so the
  embedder can ledger them (the spend plane is [ADR-0095] D6; this ADR makes the facts available, it
  does not decide where they are recorded).

### D7 — The invariant: a resolved value never enters a caller-visible or persisted string

Stated as a normative obligation with its test, because it is the whole reason the surface exists:

> A value returned by `resolve()` MUST NOT appear, in whole or in part, in: the `MediatedResponse`
> (body, headers, error detail); any Problem Details response; any log line, audit record, event
> payload, or stored object; any panic or backtrace text; or the process's stdout/stderr.

Mechanisms, each required:

1. **Response scrubbing.** Before a response is returned, every resolved value (and, for values ≥ 16
   bytes, every contiguous 16-byte-or-longer substring of one) is searched for byte-exact in the
   response body and headers and replaced with the fixed marker `[redacted:secret]`. An upstream that
   echoes the credential (an error page quoting the header it received, a debug endpoint) cannot
   launder it back through the host. Scrubbing is a *backstop*, stated as such: the primary guarantee
   is that nothing on the host's side ever formats the value into a string at all.
2. **Error discipline.** `EgressError.detail` is built from the rule name, the connector path, the
   secret reference *path* (never its resolved bytes, never its length), the destination, and the
   upstream status. The request body and headers are never quoted in an error.
3. **Zeroization.** The resolved buffer is `Zeroizing` ([ADR-0087] D1) and dropped before the
   response is returned to the caller; it is never cloned into a `String`, never captured by a
   tracing span, never serialized.
4. **The adversarial test, delivered with the implementation.** A black-box fixture plants a
   distinctive value as a secret, points a connector at a harness server that (a) echoes every
   request header and the body verbatim into its response, (b) answers with a `3xx` whose `Location`
   carries the value, and (c) returns a body larger than `maxResponseBytes` with the value straddling
   the cut; then asserts — grep-level over the returned response, the host's stdout/stderr, every
   audit line, every stored object, and every SSE frame emitted during the run — that the planted
   value occurs **zero** times, while the harness server's own log proves it **did** receive it. A
   second fixture runs the same call with the value present in the *request* the harness received
   and asserts the host's audit record names the reference path and not the value. A test that can
   only show the happy path is not this test.

### D8 — Discovery token `mediated-egress`, and when the feature exists

The feature exists iff `RESTACT_EGRESS_ALLOW` is set **and** the [ADR-0087] mount is in service
(`secrets-management` advertised). Either alone is a fatal boot error naming the other — half-on is
never a mode (the ADR-0087 D3 posture). When the feature does not exist, `RouteContext::mediated_call`
returns `None`, no quota dimension is registered, and the host is byte-identical.

| Token | What a client may rely on when it is advertised | Status | Reference |
|---|---|---|---|
| `mediated-egress` | The server can perform a bounded outbound HTTP request on behalf of an authenticated principal through a governed **connector object** (`destination` + optional `secretRefs`/`pathPrefixes`/`limits`), with `${secret:<path>}` placeholders in header values and body resolved host-side from the `secrets-management` mount at the moment of sending and never returned: the splice requires `read` on both the connector and each referenced secret under the caller's own principal; a secret may only travel to its connector's declared destination; destinations are operator-allowlisted, DNS-verified against private/link-local/metadata ranges, pinned to one verified address, TLS-required and hostname-verified; redirects are refused, never followed; responses are size- and time-bounded with truncation indicated and scrubbed of any resolved value; every call is metered to the principal and audited by reference path. The surface is embedder-facing (a native route may invoke it as the request's principal); no HTTP route, no verb capability, and no path on the server returns a secret value. | reserved | [ADR-0094](../decisions/0094-mediated-outbound-call.md) |

The token is a **client-facing** promise even though the surface is embedder-facing: an embedder's
own route that exposes a mediated call to its clients gates *that* route on this token, and a client
seeing it may rely on every bound above holding behind whatever embedder route it is offered. Absence
is meaningful per the registry's note: no token, no mediated call behind any embedder route.

### D9 — Audit and the error taxonomy

Every call — including every refusal — emits a host-side audit record in the [ADR-0087] D8 sense
(the standard logging surface, never an SSE topic): principal subject, connector path, destination
`host:port`, method, request path (query string included — safe by D4.4), the **set of secret
reference paths spliced** (never values, never lengths, never count-of-bytes), outcome, upstream
status, Tier-0 metering, and — on refusal — the rule name. Stable `restact_code` values, chosen so each
maps to a distinct caller fallback (the ADR-0051 §5 discipline):

| `restact_code` | HTTP class | Meaning |
|---|---|---|
| `egress-denied` | 403 | the principal lacks `read` on the connector (or is anonymous / a sub-token); rule named |
| `egress-connector-invalid` | 422 | required connector members absent/malformed, `tls` not `"required"`, IP-literal host |
| `egress-not-allowed` | 403 | destination not in `RESTACT_EGRESS_ALLOW`, or path not under `pathPrefixes` |
| `egress-blocked-address` | 403 | a resolved address falls in a blocked range |
| `secret-not-declared` / `secret-not-mount` / `secret-denied` / `secret-in-url` | 403 | D4 rules 1–4 |
| `secret-unresolvable` | 503 | backend unreachable or key absent at send time |
| `egress-redirect-refused` | 502 | upstream answered `3xx` |
| `egress-bounds-exceeded` | 413 | request exceeds `maxRequestBytes` / header caps |
| `egress-upstream-error` | 502 | connect/TLS/timeout failure (upstream `4xx`/`5xx` are **responses**, not errors) |
| `egress-busy` | 429 | `RESTACT_EGRESS_MAX_INFLIGHT` exhausted |

## What is NOT asked

- **No HTTP route.** The host mints no `/v1/…:egress` or similar. An embedder that wants its clients to
  reach a mediated call registers its own route and inherits every bound above. (Rationale in Context.)
- **No verb-tier access** — not uploaded verbs (no WIT), not native verbs in v1 (D2.2). Verbs get typed
  interfaces ([ADR-0095]).
- **No value-returning path, still.** This ADR *adds* a consumer of `resolve()` and *preserves*
  ADR-0087's clause verbatim: the value is consumed on the host's side of every boundary and returned
  across none. That is the amendment — the clause's "no consumer" sentence becomes "one consumer, which
  returns no value" — and its D7 test is how the amended claim stays true.
- **No `use` policy action** (D3 decides `read`; the refinement is named, not built).
- **No redirects, retries, caching, connection pooling observable to callers, streaming, WebSockets,
  HTTP/2 push, or request signing** (AWS SigV4-style signing needs the value in a computation, not a
  splice; a signing *typed* interface is the shape if ever wanted — never a raw-value return).
- **No URL-borne credentials** (D4.4).
- **No outbound from isolation workers** (D2.2).
- **No operator-wide secret** (every splice names a governed reference; there is no "the host's API
  key" — the consumer's refusal "no model credential in the host" is honored here by construction).

## Alternatives considered

- **Release the value to the embedder's agent plane** (the consumer's original draft) — rejected by its
  own board 6/6: reverses ADR-0087's clause, puts plaintext in a process with an LLM in it, and is the
  MCP-spec token-passthrough MUST NOT in another costume.
- **A value-returning `resolve` on `NativeCtx`/`RouteContext` for embedder code** ("the embedder is
  trusted anyway") — rejected: the embedder's *binary* is trusted, but every string it formats is one
  log line from a model-visible context, and the D7 invariant is only provable when the host never
  hands the bytes over at all. Splice-and-send keeps the proof local to one module.
- **A generic host HTTP route (`POST /v1/egress`)** — rejected (Context reason 2): a public relay
  affordance gated only by policy, a new route family for one topology, and a surface a conformant
  second implementation would not recognize.
- **A `use` policy action** — rejected for v1 (D3): a migration for a distinction no consumer draws;
  recorded as the refinement.
- **Following redirects to allowlisted destinations only** — rejected: a redirect is a destination
  the owner did not declare, and the affinity rule would have to be re-evaluated against a
  server-chosen target. Refuse and let the owner declare the real endpoint.
- **Allowing IP-literal destinations in connectors** — rejected: the allowlist is the one place
  addresses are spelled, by the operator; an owner-writable IP is a way around the DNS verification
  step.
- **`NativeCtx` access in v1 with a worker-side `resolve()`** — rejected: resolving in a
  re-exec'd-per-invocation process whose stdout is the response channel is the wrong place for
  plaintext to ever exist; the parent-callback increment is the right one.

## Consequences if accepted

- **Implementation surface**: a new `host/src/egress.rs` (connector read + D3 policy evaluation
  through the existing engine; D4 placeholder parsing and affinity rules; D5 resolver-pin +
  blocklist + redirect refusal; D6 bounds; D7 scrub + zeroize; D9 audit), the `RouteContext`
  method, three quota dimensions in `quota.rs`, the boot interlock in `serve()` (both env vars or
  neither; loopback acknowledgement), the conditional discovery push, and the first call site of
  `SecretsBackend::resolve()`. Registry row (D8), `featureToken` enum entry in
  `openapi/x-restact-extension.schema.json` **and its two vendored `plugins/` copies** (the ADR-0085
  precedent), and the `spec/decisions/README.md` index row land with this proposal; draft §-text with
  the implementing change (the [ADR-0084]/[ADR-0089] sequencing).
- **Test surface, delivered with the implementation**: the D7 adversarial fixture (the gate — no
  `accepted` without it); the D5 matrix (each blocked range, a partly-private name, a rebinding name
  via a harness resolver, `3xx` refusal, hostname mismatch); the D4 five-rule matrix; the D3 two-object
  `read` matrix under inheritance and under a sub-token; every D8 boot-interlock row; byte-identity
  with the env unset (zero edits to pre-existing tests); the loopback-acknowledgement warning pinned
  character-for-character.
- **Consumer end** (its side, recorded so the shape is testable end-to-end): the embedder registers a
  native route its agent plane calls with its agent principal's bearer; its connector objects carry
  D1's members plus its own; its agent-plane executor keeps performing **credential-free** calls
  itself and routes every credentialed one here; its drain smoke asserts the D7 invariant a second
  time at its own boundary.
- **Residuals, honest**: (i) the scrub is a backstop that cannot catch a value transformed by the
  upstream (base64-re-encoded, split across a JSON escape) — the primary guarantee is structural, the
  scrub exists for the echo case; (ii) a connector owner can point a secret at any allowlisted
  destination — affinity binds a secret to *its owner's* choice, not to the secret's original
  purpose (the operator allowlist is the ceiling on that choice); (iii) Tier-0 metering counts
  bytes and calls, not money — cost accounting is [ADR-0095]'s; (iv) the process-isolation increment
  (D2.2) is owed before native verbs can use this.

## Consequences if declined

`resolve()` keeps zero callers and the consumer's credentialed outbound work blocks: it either waits
for a revised shape or releases values to its agent plane — the design its own board rejected. The
companion [ADR-0095] loses its credential mechanism (the `llm` interface needs a model credential
spliced host-side) and would have to carry both halves.

## Open questions for the upstream maintainer

1. **Allowlist spelling** — `host:port` entries with `*.` suffixes is this draft's position; a
   file-based allowlist (the `RESTACT_SECRETS_URL=file:` precedent) is equally acceptable if
   comma-separated env is judged too cramped for real deployments.
2. **Header allowlist contents** (D6) — the fixed set is a starting point; the implementing change
   may widen it with non-credential-bearing headers, never with `set-cookie` or auth echoes.
3. **Scrub granularity** — 16-byte substrings is a judgement (short enough to catch a split value,
   long enough not to redact ordinary text); a different constant is fine, zero scrubbing is not.
4. **`NativeCtx` sequencing** — whether the parent-callback increment (D2.2) belongs in the
   implementing change or a follow-up; this draft prefers the follow-up so the first landing stays
   parent-only and small.

[ADR-0044]: 0044-runs-as-owner.md
[ADR-0051]: 0051-host-capability-tier-broker.md
[ADR-0052]: 0052-native-verbs-and-embedding-api.md
[ADR-0057]: 0057-windowed-quota.md
[ADR-0062]: 0062-prefix-inherited-object-policy.md
[ADR-0064]: 0064-manage-gated-anchor-policy-rewrite.md
[ADR-0071]: 0071-verb-object-query.md
[ADR-0079]: 0079-fresh-key-deploy-authorization.md
[ADR-0084]: 0084-identity-invoker.md
[ADR-0085]: 0085-governed-creation-gate.md
[ADR-0087]: 0087-secrets-backend-and-mediated-mount.md
[ADR-0089]: 0089-verb-deployment-history.md
[ADR-0092]: 0092-path-scoped-sub-tokens.md
[ADR-0093]: 0093-remote-mcp-facet.md
[ADR-0095]: 0095-typed-connectors-llm.md
