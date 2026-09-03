# ADR-0094 — The mediated outbound call: the host-side splice-and-send consumer of `resolve()` (amends ADR-0087; feature `mediated-egress`)

- Status: accepted 2026-09-02 — implemented in [PR #88](https://github.com/cognitivegears/restact/pull/88)
  (T24b.20–T24b.23, twelve commits: the surface + D8 interlock + connector validation, D4 affinity +
  splice, D5 SSRF + D6 bounds + quota, the D7 adversarial fixture + TLS tests + black-box suite, and
  three adversarial re-review rounds closing a critical D7.1 scrub gap — C1, an unmodified <16-byte or
  re-encoded value survived the response scrub whole — plus 20 lesser findings, each closed with an
  EXECUTED mutation proof). Advertised as `mediated-egress` (`host/src/discovery.rs`); the D8
  interlock keeps a host with the mount configured but the allowlist unset byte-identical to a host
  built without this ADR.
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
egress ADR) will resolve values through host-side at the point of use" (ADR-0087 Context, the
"defining scope fact" paragraph). `SecretsBackend::resolve()` exists, is conformance-tested, and has
**zero callers** (`host/src/secrets.rs:54`, `:67`).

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

A **connector** is an ordinary object at any path, addressed and governed under the founding object
grammar, whose members the host reads when asked to perform a call through it. The host reads exactly
these members (all string values, per the draft §Representations string-value rule; JSON-encoded
where structured):

| Member | Required | Meaning |
|---|---|---|
| `destination` | yes | JSON-encoded `{"host": "<dns-name>", "port": "<1–65535>", "tls": "required"}`. `host` is a DNS name — **never an IP literal** in v1 (an IP literal is refused at call time; the operator allowlist is the only place an address may be spelled). `tls` MUST be the literal `"required"` — **everywhere, with no connector-side exception**; any other value refuses the connector. (The harness-only loopback transport downgrade of D5.5 lives in operator configuration, never in this owner-writable object.) |
| `secretRefs` | no | JSON-encoded array of object paths, each a reference object under the [ADR-0087] mount. The connector's **declared secret set**: only these references may be spliced into a call through this connector (D4). Absent or `[]` = a credential-free connector. |
| `splice` | required iff `secretRefs` is non-empty **and the connector is untyped** (`kind` absent or `"http"` — a connector used through this surface); a connector of a typed `kind` ([ADR-0095]) MUST NOT carry `splice`, because the typed interface's registry row owns its splice sites, and one that does is refused (`egress-connector-invalid`) | JSON-encoded `{"headers": {"<header-name>": "<template>", …}, "body": {"<json-pointer>": "<template>", …}}` — the **only places a placeholder is honored** (D4.4). Each template is an owner-written string that MAY contain `${secret:<path>}` placeholders; header names are lowercase; body pointers are RFC 6901 pointers into a JSON request body. |
| `pathPrefixes` | no | JSON-encoded array of URL path prefixes (each beginning with `/`). When present, a request path not under one of them is refused. Absent = any path on the destination. |
| `limits` | no | JSON-encoded `{"maxRequestBytes", "maxResponseBytes", "timeoutMs"}`, decimal strings. Each is **clamped to the host ceiling**, never raised past it (the ADR-0071 clamp posture). Absent members take the host ceilings. |

Every other member is the embedder's (the companion [ADR-0095] adds `kind`, `purity`, `meterTier`,
`budget`; an embedder may add its own). The host ignores members it does not read and never
validates them. A connector whose required members are absent or malformed is **refused with the
rule named** (`egress-connector-invalid`) — never partially honored.

**Born governed, born explicit.** A connector is a capability — holding `read` on one means "the
host will splice its owner's credential on my behalf" — and a capability MUST NOT be inherited by
accident. Two rules, both host-enforced:

1. A connector MUST carry its **own** `$policy`, established in the creating write (the [ADR-0087]
   R4 / [ADR-0085] self-anchoring birth idiom this ADR's companion already applies to ledger rows).
   The host cannot recognize "a connector" at creation time — it is an ordinary object until
   something calls through it — so the rule bites at **call time**: a call through a connector whose
   stored record has no `$policy` of its own is refused (`egress-connector-ungoverned`), and the
   refusal names the rule. An embedder's creation flow therefore writes the policy with the object;
   under a marked governing anchor that creation is an anchor-owner manage act ([ADR-0062] Q3 /
   [ADR-0064]), so under a governed tree only the anchor's owner can create a connector — the same
   "even existence is granted" posture [ADR-0087] D6.2 records for secrets.
2. **The use-grant is the connector's own explicit `read` list, never an inherited one.** The host
   evaluates the calling principal against the connector's stored `$policy.read` matchers (through
   its one engine — `owner`, `sub:`, `role:`, `group:`, `scope:`, `claim:`, `prop:` all resolve as
   [ADR-0062] resolution step 1 says an unmarked self-governing record resolves them); an anchor's
   viewer/editor tiers never satisfy it. This is the downstream owner's board amendment, adopted
   6/6 (its `docs/plans/north-star-agent-harness.md`, "Board amendments"): *the inherited
   read-as-use leak under a governed anchor is refused*. The precedent they cited is the one that
   applies — IAM's `iam:PassRole` treats handing a credential to a service as a distinct action from
   seeing that the role exists, because every system that has let visibility equal authority has
   documented regrets. A connector born owner-only and widened by an explicit grant is the only
   shape under which "who may reach this destination with this credential" is a list someone wrote.
3. **The host-read members are owner-only — a `write` grant cannot mutate them.** `destination`,
   `secretRefs`, `splice`, and `pathPrefixes` together *are* the capability (where, with what, into
   which slots, on which paths); a non-owner with `write` who could rewrite `splice` or
   `pathPrefixes` would move the owner's credential into different headers, body slots, and paths
   at the same destination. A connector's own `$policy` MUST therefore carry `write: ["owner"]` and
   `delete: ["owner"]`, and the host refuses a call through a connector whose stored policy admits
   any other writer (`egress-connector-ungoverned`, the rule named) — the same posture [ADR-0095]
   D6 requires of a budget's `state`. Widening `read` is the only grant a connector takes; the
   refinement that would let the host refuse the offending *write* itself (rather than the next
   call) is the connector-prefix declaration of open question 5.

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
    pub path_and_query: String,             // begins with `/`
    pub headers: Vec<(String, String)>,     // caller data — NEVER scanned for placeholders (D4)
    pub body: Vec<u8>,                      // caller data — NEVER scanned for placeholders (D4)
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

1. **The principal is the route's authenticated principal, host-asserted.** The handler cannot
   name a principal; the call executes as whoever the identity chain (`host/src/auth.rs`) resolved
   for the inbound request. An **anonymous** principal is refused unconditionally
   (`egress-denied`, rule `anonymous`) — a credentialed outbound call on behalf of nobody is
   unattributable. A path-scoped sub-token ([ADR-0092]) is refused centrally, the [ADR-0093] D3
   precedent: its v1 authority is one read operation and nothing this surface does is that.
2. **Server process only — ONE execution locus for every credentialed call.** The surface is
   reachable from routes, which are mounted only in the parent's router (lib.rs:497). **An isolation
   worker never resolves a secret value**, under this ADR or any typed interface built on it
   ([ADR-0095] D7 states the same rule from the verb tier's side): the value must never exist in a
   process that `process_exec` re-execs per invocation with stdout as its response channel. The
   surface is therefore **not** offered on `NativeCtx` in v1 (a native verb runs in workers too,
   ADR-0052). The worker↔parent channel at this rev is one-shot — a `WireRequest` on stdin, stdin
   closed, a `WireResponse` on stdout (`host/src/process_exec.rs:26-60`, `:199-227`) — so there is no
   mid-invocation path by which a worker could ask the parent to perform the call on its behalf.
   Offering the surface to native verbs, and typed calls under process isolation, share one
   prerequisite and one trigger: a bidirectional worker↔parent channel over which the **parent**
   performs the call and returns the bounded, scrubbed response (ADR-0051's "worker calls back to the
   parent broker" consequence). Until it exists, the answer under process isolation is refusal, not
   a weaker locus.
3. **Uploaded verbs cannot reach it**, by construction: there is no WIT method, and the
   `ALLOWED_IMPORT_PREFIXES` allowlist (`host/src/wasm_exec.rs`) is unchanged.
4. **Synchronous, one request, one response.** No streaming, no connection reuse the caller can
   observe, no request pipelining, no WebSocket upgrade. The call holds a blocking slot for its
   round-trip, counted against `RESTACT_EGRESS_MAX_INFLIGHT` (the ADR-0051 blocking-I/O consequence,
   bounded the same way).

### D3 — Authorization: the connector's own `read` is the use-grant, and so is the secret's

"Who may call through this connector" is **`read` in the connector object's own explicit `$policy`**
(D1's two birth rules), evaluated by the host's one policy engine under the calling principal. The
manage rules of [ADR-0062]/[ADR-0064]/[ADR-0085] govern who may *write* that policy (under a marked
anchor, the anchor's owner); inheritance never *supplies* it. A principal that cannot read the
connector gets the same refusal it would get reading it directly (absent-indistinguishable; no
existence oracle). There is **no new policy action** and no second authorization kernel — the exact structure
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
declared-set check and the mount check below can never disagree about which object is named.
Splicing is governed by six rules, each refusing with its name:

1. **Two-sided binding (`secret-not-declared` / `secret-not-bound`).** `<path>` MUST be a member of
   the connector's `secretRefs` — **and** the connector's path MUST be a member of the secret
   reference's own `connectors` member: a JSON-encoded array of connector object paths that the
   secret's owner writes onto the reference through the ordinary non-value data-plane `PUT` that
   [ADR-0087] R1 already admits for non-reserved members (a manage act on the reference; under a
   marked anchor, the anchor owner's). Both sides must agree, or nothing splices. This is [ADR-0051]
   salvage 4 made structural *from the secret's side* — "`stripe/key` can only ever travel to
   `api.stripe.com`" becomes: the key's owner lists the connectors it may ride, each of which names
   one destination — and it closes the rebinding gap a connector-side-only rule leaves (a grantee
   creating their own connector at another allowlisted destination).
2. **Mount-resident only (`secret-not-mount`).** `<path>` MUST match the configured
   `RESTACT_SECRETS_MOUNT` pattern ([ADR-0087] D3). A placeholder naming an ordinary object is refused
   — an ordinary object's members are already readable through the data plane, and the splice path
   must never become a second way to read one.
3. **Readable (`secret-denied`).** D3's `read` requirement on the reference.
4. **Connector-declared slots only — never caller data.** A placeholder is honored in exactly two
   places: the value templates of the connector's `splice.headers` map, and the string templates the
   connector's `splice.body` map inserts at its JSON-pointer slots. The caller's own headers and body
   are **data, never scanned**, and three distinct refusals keep the slots the owner's: a caller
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

A placeholder that survives rules 1–5 is resolved through `SecretsBackend::resolve()` on the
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

- **Request**: `maxRequestBytes` (clamped to the host ceiling), methods restricted to the six in D2,
  header count and total header bytes capped by host constants, no `Transfer-Encoding`/`Connection`/
  `Host`/`Content-Length` from the caller (host-set).
- **Response**: body read up to `maxResponseBytes` (clamped to `RESTACT_EGRESS_MAX_RESPONSE_BYTES`)
  and then **cut, with `truncated: true`** — never silently complete; headers returned are a fixed
  allowlist (`content-type`, `content-length`, `retry-after`, `x-request-id`, `mcp-session-id` —
  present so a stateless MCP-over-HTTP embedder proxy can SEE a session id in order to refuse it,
  amendment below — and the provider-usage headers [ADR-0095] names), never `set-cookie`, never
  `authorization`/`www-authenticate` echoes.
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
   and asserts the host's audit record names the reference path and not the value. A **third**
   fixture plants `${secret:<path>}` — the real, declared, readable reference — inside the
   *caller's* body and a caller header, and asserts the call is refused
   (`placeholder-in-caller-data`), that the harness received **nothing**, and that the audit record
   names the rule: the injected-placeholder path must be proven closed, not assumed. A test that can
   only show the happy path is not this test.

### D8 — Discovery token `mediated-egress`, and when the feature exists

The feature is **opt-in and absent by default**, and the interlock is deliberately **asymmetric**:

- `RESTACT_EGRESS_ALLOW` unset → the feature does not exist, whatever else is configured. A host
  with the [ADR-0087] mount in service and no allowlist boots **exactly as today** — no warning, no
  token, `RouteContext::mediated_call` returns `None`, no quota dimension is registered, and the host
  is byte-identical. Every shipped `secrets-management` deployment is untouched by this ADR.
- `RESTACT_EGRESS_ALLOW` set **without** the mount in service → a **fatal boot error** naming the
  mount: an allowlist with nothing to splice is a misconfiguration, and the [ADR-0087] D3 posture
  (never half-on *within one feature*) applies to this feature's own two halves.
- Both → the feature exists and the token is advertised.

| Token | What a client may rely on when it is advertised | Status | Reference |
|---|---|---|---|
| `mediated-egress` | The server can perform a bounded outbound HTTP request on behalf of an authenticated principal through a governed **connector object** (`destination` with `tls:"required"`, optional `secretRefs`/`splice`/`pathPrefixes`/`limits`) that carries its **own explicit `$policy`** — an inherited `read` is never a use-grant — with `${secret:<path>}` placeholders honored **only** in the connector's owner-written `splice` templates (named header values, JSON-pointer body slots; never the caller's data, never the URL) and resolved host-side from the `secrets-management` mount at the moment of sending and never returned: the splice requires `read` on the connector's own policy and on each referenced secret under the caller's own principal, and the binding is **two-sided** — the connector lists the secret and the secret lists the connector — so a secret travels only to a destination both owners chose; destinations are operator-allowlisted, DNS-verified against private/link-local/metadata ranges, pinned to one verified address, TLS-required and hostname-verified; redirects are refused, never followed; responses are size- and time-bounded with truncation indicated and scrubbed of any resolved value; every call is metered to the principal and audited by reference path. The surface is embedder-facing (a native route may invoke it as the request's principal) and executes only in the server process; no HTTP route, no verb capability, and no path on the server returns a secret value. | provisional | [ADR-0094](../decisions/0094-mediated-outbound-call.md) |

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
| `egress-denied` | 403 | the principal lacks `read` in the connector's own policy (or is anonymous / a sub-token); rule named |
| `egress-connector-invalid` | 422 | required connector members absent/malformed, `tls` not `"required"`, IP-literal host, `secretRefs` without `splice` on an untyped connector, `splice` on a typed one |
| `egress-connector-ungoverned` | 403 | the connector carries no `$policy` of its own, or its policy admits a non-owner `write`/`delete` (D1 rules 1 and 3) |
| `splice-slot-conflict` / `splice-body-not-json` | 422 | D4 rule 4's caller-shape refusals (a reserved header name or occupied body slot; a non-JSON body with body slots) |
| `egress-not-allowed` | 403 | destination not in `RESTACT_EGRESS_ALLOW`, or path not under `pathPrefixes` |
| `egress-blocked-address` | 403 | a resolved address falls in a blocked range |
| `secret-not-declared` / `secret-not-bound` / `secret-not-mount` / `secret-denied` / `placeholder-in-caller-data` | 403 | D4 rules 1–4 |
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
- **No URL-borne credentials, and no placeholders in caller data** (D4.4).
- **No resolve, and no outbound, from isolation workers** (D2.2) — the same rule [ADR-0095] D7
  states for typed calls, which are refused under process isolation in v1.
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
  method, three quota dimensions in `quota.rs`, the boot interlock in `serve()` (allowlist without
  the mount is fatal; allowlist unset is feature-absent and byte-identical; loopback acknowledgement), the conditional discovery push, and the first call site of
  `SecretsBackend::resolve()`. Registry row (D8), `featureToken` enum entry in
  `openapi/x-restact-extension.schema.json` **and its two vendored `plugins/` copies** (the ADR-0085
  precedent), and the `spec/decisions/README.md` index row land with this proposal; draft §-text with
  the implementing change (the [ADR-0084]/[ADR-0089] sequencing).
- **Test surface, delivered with the implementation**: the D7 adversarial fixture (the gate — no
  `accepted` without it); the D5 matrix (each blocked range, a partly-private name, a rebinding name
  via a harness resolver, `3xx` refusal, hostname mismatch); the D4 six-rule matrix including both
  halves of the two-sided binding, the caller-header name collision and occupied body slot
  (`splice-slot-conflict`), and the non-JSON body (`splice-body-not-json`); the D1/D3 matrix — a
  connector with no own `$policy` refused, a connector whose policy grants a non-owner `write`
  refused, a typed-`kind` connector carrying `splice` refused, a principal holding only *inherited* anchor `read` refused
  while the same principal named in the connector's own list is admitted, the secret-side `read`
  under a sub-token refused; every D8 interlock row **including the asymmetry** (mount without
  allowlist boots unchanged and advertises no token; allowlist without mount is fatal);
  byte-identity with the allowlist unset on a mount-in-service host (zero edits to pre-existing
  tests); the loopback-acknowledgement warning pinned character-for-character.
- **Consumer end** (its side, recorded so the shape is testable end-to-end): the embedder registers a
  native route its agent plane calls with its agent principal's bearer; its connector objects carry
  D1's members plus its own; its agent-plane executor keeps performing **credential-free** calls
  itself and routes every credentialed one here; its drain smoke asserts the D7 invariant a second
  time at its own boundary.
- **Residuals, honest**: (i) the scrub is a backstop that cannot catch a value transformed by the
  upstream (base64-re-encoded, split across a JSON escape) — the primary guarantee is structural, the
  scrub exists for the echo case — and the injected-placeholder path is closed by refusal (D4.4),
  not by the scrub; (ii) affinity is a statement of two owners' intent, not of the secret's
  *purpose*: a secret's owner who lists a connector at the wrong allowlisted destination has bound
  it there (the operator allowlist is the ceiling on that mistake, and the audit record names every
  destination a reference has been spliced toward); (iii) Tier-0 metering counts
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
4. **The bidirectional worker channel** (D2.2) — the one prerequisite shared by `NativeCtx` access
   and typed calls under process isolation; this draft keeps it out of the implementing change so
   the first landing stays parent-only and small, and asks that it be tracked as its own
   `DEFERRED.md` row with both consumers named as its trigger.
5. **Connector recognition at creation** — D1 rule 1 bites at call time because the host cannot
   tell a connector from any other object when it is written. If the project would rather the
   embedder declare a connector prefix (an env pattern, the `RESTACT_SECRETS_MOUNT` shape) so the
   born-explicit rule can refuse at the creating write, that is additive and strictly stronger.
6. **Token placement** — this draft files the token in the Registered table as `provisional` at
   proposal time, matching the ADR-0087/0092/0093 precedent rather than the registry's literal
   "in service" definition; the maintainer may prefer the Reserved table until implementation.

[ADR-0031]: 0031-object-policy-inheritance-accessors.md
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

## Amendment (2026-09-02) — principal resolution, scan semantics, owner-only, cross-reference, MCP scope, connector prefix

The downstream consumer's owner ruled on 2026-09-02 — in the same ruling that accepted [ADR-0087]
and adopted [ADR-0095]'s companion amendment — that this ADR is adopted **with the six items
below**. They are clarifications, one withdrawn cross-reference, and one taken open question:
**no D-section is rewritten and no decision changes direction**. Each item names the text it
governs so an implementer reading a D-section reaches the binding reading from here. This ADR's
own `Status` stayed `proposed` until the implementing change landed (the [ADR-0093] sequencing:
`accepted` was set by the PR that shipped D7's fixture — PR #88, 2026-09-02).

### 1 — D2.1: `mediated_call` resolves the principal itself and takes no `Principal` parameter

D2 obligation 1 decides *whose* authority a mediated call carries:

> **The principal is the route's authenticated principal, host-asserted.** The handler cannot
> name a principal; the call executes as whoever the identity chain (`host/src/auth.rs`) resolved
> for the inbound request.

That is the decision; this is the **mechanism**, now normative, because the decision is not
self-enforcing against the surrounding idiom:

- The principal MUST be resolved by the **host**, through its own identity chain
  (`authenticate_request`), from the inbound request the `RouteContext` was built from — either
  inside `mediated_call` from the context's own headers, or by a host-populated field on
  `RouteContext` the handler cannot set. No embedder-supplied shortcut and no second path.
- It MUST NOT accept a `Principal` — or any other caller-nominated identity — as a parameter, in
  any form.
- A `RouteContext` whose headers carry no credential the identity chain accepts resolves the
  anonymous principal and therefore yields `egress-denied`, rule `anonymous` (D2.1's existing
  refusal, reached structurally rather than by a separate check).
- D2.1's **second** refusal is unaffected and equally structural: a path-scoped sub-token
  ([ADR-0092]) is refused centrally, before this surface is reached, on the [ADR-0093] D3
  precedent. "Resolved by the host, and only that way" governs *which* principal the call carries;
  it does not widen *which kinds* of principal may carry one.

Why this must be spelled out: at rev `8a1560d` `RouteContext` (`host/src/lib.rs:404-418`) carries
method, path, query, headers and body, and hands the handler a `RouteExecutor` whose every method
takes an explicit `&Principal` — its doc comment states that "auth resolution is the handler's own
concern" (`:320-326`). An implementer who follows that idiom would give `mediated_call` a
`&Principal` argument, and **any embedder-registered native route could then spend any principal's
credential** by naming them. The identity chain is already reachable from the headers the context
carries (`authenticate_request(&state, &parts.headers)`, `lib.rs:1485`); D2.1 is honored by calling
it inside the surface, and only by that.

### 2 — D2's illustrative comment and D4 rule 4: "never scanned" means "never *substituted*"

The illustrative `MediatedRequest` in D2 annotates both caller-data fields:

> `pub headers: Vec<(String, String)>,     // caller data — NEVER scanned for placeholders (D4)`
> `pub body: Vec<u8>,                      // caller data — NEVER scanned for placeholders (D4)`

and D4 rule 4 uses the same words in its own body — "The caller's own headers and body are **data,
never scanned**" — while the *same rule* requires that "the literal byte sequence `${secret:`
appearing **anywhere in caller-supplied data** is refused (`placeholder-in-caller-data`)", which
is only decidable by scanning. Both occurrences are replaced by this reading:

> Caller headers and body are never scanned **for substitution** — no placeholder appearing in
> caller data is ever honored, expanded, or resolved. They **are** examined, exactly once, for the
> literal byte sequence `${secret:`, and that examination can produce only one outcome: the
> refusal `placeholder-in-caller-data`. A scan that can refuse but can never splice is not a
> substitution site.

Nothing about which slots are honored changes: the connector's owner-written `splice.headers`
values and `splice.body` pointer templates remain the only two, and the request line still carries
none.

### 3 — D1 rule 3: "owner-only" is literal-equality on the stored matcher lists

D1 rule 3 states the requirement and its refusal:

> A connector's own `$policy` MUST therefore carry `write: ["owner"]` and `delete: ["owner"]`, and
> the host refuses a call through a connector whose stored policy admits any other writer
> (`egress-connector-ungoverned`, the rule named)

"Admits any other writer" is the underspecified half. **The check is literal**: the stored record's
`write` and `delete` lists MUST each be exactly the single matcher `owner` — a JSON array of
exactly one element, the string `"owner"` (the stored `$policy` record's `write`/`delete` members
are arrays; [ADR-0031]/[ADR-0062]), and **every other list refuses**, including one that names the
owner by a different matcher (`sub:<the owner's subject>`) or that adds anything beside it
(`["owner", "role:ops"]`).

**A `$policy` that omits `write`/`delete` entirely is refused too, deliberately.** An omitted
dimension already falls back to the host's own default, which *is* owner-only — so the refusal buys
no additional authority narrowing; it buys the record **saying so**, which is what D1's
"born governed, born explicit" posture is for. A capability's governance must be readable off the
stored bytes, not reconstructed from a host default a reader has to know.

The alternative reading — "compute whether the list happens to admit only the owner" — makes a
capability's governance check depend on a semantic-equivalence judgement over matchers whose
resolution is principal- and instance-dependent (`prop:`, `group:`, `claim:`), i.e.
implementation-defined at exactly the point where it must be decidable by inspection. An owner who
wants a second writer does not get one; that is the decision D1 rule 3 already made.

### 4 — D6: the cross-reference to "the provider-usage headers ADR-0095 names" is withdrawn

D6's response-header allowlist reads:

> headers returned are a fixed allowlist (`content-type`, `content-length`, `retry-after`,
> `x-request-id`, and the provider-usage headers [ADR-0095] names), never `set-cookie`, never
> `authorization`/`www-authenticate` echoes.

**[ADR-0095] names no provider-usage headers.** Provider usage there is read from the *response
body*: its D3 `usage` record, its D5 tier-2 row ("the protocol response's usage block"), and the
LLM Providers registry row, which pins "the usage-block field mapping for Tier 2". The clause is
withdrawn and the allowlist is exactly `content-type`, `content-length`, `retry-after`,
`x-request-id`, `mcp-session-id` — with `set-cookie` and auth echoes excluded as stated.
`mcp-session-id` was added by the follow-up fix below: an embedder building a stateless
MCP-over-HTTP proxy on top of this surface must be able to SEE a session id on the response in
order to refuse it, and a stripped header cannot be seen. Widening the set remains open question
2's business, and a typed interface that ever does need a usage *header* widens it there, naming
the header.

### 5 — Scope, under "What is NOT asked": no MCP transport semantics

This ADR never mentions MCP outside its Context and Alternatives, and [ADR-0095]'s own "What is
NOT asked" says a credentialed remote-MCP call "is a mediated outbound call ([ADR-0094]) on that
plane's side" — a sentence that is true only for part of the MCP transport. Stated as scope:

> **No MCP transport semantics.** A **stateless, JSON-answering** MCP request — one POST, one JSON
> response, no session — is an ordinary HTTP request/response pair and fits D2.4 exactly; an
> embedder that wants a credentialed one registers its own route and gets it with nothing further
> from this ADR. An MCP server that answers a POST with an **SSE stream**, or that establishes a
> **session** (`Mcp-Session-Id`) whose continuity the caller must observe across requests, does
> **not** fit: D2.4 forbids streaming and caller-observable connection reuse. Such servers are out
> of reach of a credentialed mediated call and stay credential-free until a later ADR widens the
> surface deliberately. ([ADR-0093]'s facet is the *ingress* side and is unaffected by this
> paragraph.)
>
> **This is a scope statement, not a refusal**: nothing in D5/D6 inspects the response's content
> type, so the surface reads *any* response as one bounded body — an SSE-answering server yields a
> truncated, useless body rather than an error. A caller cannot know in advance which a server
> will do; an embedder that receives `content-type: text/event-stream` has reached a server
> outside this scope, and reading that as a normal response is its own bug to catch.

### 6 — Open question 5 is taken: connectors are declared by prefix

Open question 5 asked whether the embedder should declare a connector prefix (the
`RESTACT_SECRETS_MOUNT` shape) so D1 rule 1's born-explicit rule can refuse at the **creating
write** instead of at the first call. **Taken**, as the question itself notes it is additive and
strictly stronger: connectors live under an operator/embedder-declared prefix, and a write that
creates an object under that prefix without its own `$policy` — or with a `write`/`delete` list
that is not D1 rule 3's — is refused at that write. The predicate is positional, not structural:
the host still cannot tell a connector from any other object by its members (D1 rule 1's own
reason for biting at call time), so what the prefix supplies is a **place** whose occupants must
be born governed. The implementing change owns the spelling of the declaration and the exact
creation-time predicate.

This narrows D1's closing "Nothing in the host knows *where* connectors live": the host learns
**one declared prefix**, and nothing about any individual connector. Connectors outside a declared
prefix remain admissible and are governed by D1 rules 1 and 3 at call time only.

The call-time refusals of D1 rules 1 and 3 are **retained unchanged** (defense in depth, and the
only rule available for any object outside a declared prefix): what the prefix removes is the
window in which an ungoverned connector object sits inheritable-readable under a governing anchor
until something first calls through it. Open questions 1, 2, 3, 4 and 6 are untouched by this
amendment and remain the maintainer's.

## Amendment (2026-09-02) — codes added at implementation, and two residuals closed

Append-only, filed with the implementing change. D9's table is unchanged; these are the codes the
implementation needed that D9 does not name, each chosen so it maps to a distinct caller fallback
(D9's own discipline) and each registered in the host's ONE code→status table:

| `restact_code` | HTTP | Why D9 has no row |
|---|---|---|
| `egress-method-refused` | 422 | D6 restricts methods to D2's six but names no code |
| `connector-typed-not-http` | 422 | a typed connector ([ADR-0095]) reaching this untyped surface — refused until 0095 lands |
| `connector-birth-ungoverned` | 422 | amendment item 6's creating-write rule. A SEPARATE code from `egress-connector-ungoverned` (403), deliberately: that one refuses a CALL through a stored connector, this one refuses the SHAPE of a write, and one code cannot carry two statuses |
| `secret-not-utf8` | 503 | D4.5 forbids interpretation, so a value that cannot be spelled into a header or a JSON string is refused rather than sent mangled; D9's six `secret-*` rows assume a value that can be spelled |
| `egress-unavailable-in-worker` | 503 | D2.2 requires the worker-role refusal but names no code |
| `secret-too-short` | 403 | D7.1's scrub floor (below, fix round 2): a value under it cannot be redacted from a response without also redacting ordinary text of the same length, so the call is refused before it is spliced; D9's `secret-*` rows assume a value the scrub can protect |
| `mediated-egress-unavailable` | 404 | D8's "the feature does not exist on this host" — [`EgressError::UNAVAILABLE`], the code an embedder's route answers with when the surface returns `None`; D9 does not name a code for this because D8 states the BEHAVIOR (a 404, embedder-composed) without minting a `restact_code` for it |

The frozen draft's own reserved `quota` (429) is reused for a caller over one of D6's three egress
dimensions — a quota refusal is a quota refusal wherever it happens — rather than overloading
`egress-busy`, which means "every slot is full, retry now".

**Open question 3 is closed: the scrub granularity is 16 bytes, PLUS a resolve-time floor, a fixed
set of re-encodings, and a truncation-tail trim (fix rounds 2 and 3 — the review's own execution
found each answer before this one incomplete).** The draft asked whether the window constant was
right; the implementation adopts 16 bytes for one part of the mechanism. But a window-only scrub
protects nothing shorter than the window, nothing re-encoded before it comes back, and nothing a
truncation cut leaves as a short trailing fragment — each demonstrated live against an earlier round
(round 2: a 12-byte value echoed whole; a 20-byte value survived a JSON-escaping upstream because the
escape split its longest matched run to 11 bytes. Round 3: a 32-byte value cut at the response cap so
10 bytes of it survived the cut came back unredacted — neither the whole-value needle, which needs
all 32 bytes, nor a window, which needs 16 contiguous ones, matches a 10-byte fragment). Three more
pieces close it:

- **A resolve-time floor (`MIN_SECRET_LEN`, 8 bytes, `secret-too-short` above).** A value this short
  cannot be scrubbed at all without also redacting ordinary text of the same length — there is no
  window size that both catches every occurrence of an 8-byte secret and never catches an unrelated
  8-byte string. Below the floor, the call is refused before it is ever spliced or sent — the host
  does not choose between leaking it and over-redacting; it never sends it.
- **A fixed set of exact-match re-encodings**, learned per resolved value alongside the raw bytes:
  its JSON-string-escaped form (what an echoed JSON body carries), its percent-encoded form (upper
  and lower hex), and its base64 (standard + URL-safe, padded + unpadded). These are the
  re-encodings a caller-facing plane is plausible to carry the value in; a re-encoding outside this
  list (a cipher, a hash, a third-party transform an upstream applies) is NOT caught, and the
  structural guarantee — this host never formats a resolved value into a string itself — is what
  covers those, not this backstop.
- **A truncation-tail trim, applied ONLY to a body plane the read actually cut at the response
  cap** (corrected below, follow-up fix, below the second Amendment section — the initial
  implementation ran this over every scrubbed plane including untruncated response headers,
  which are never cut and so can never legitimately end in a fragment the cut left behind). After
  the exact-needle and window passes, if the SCRUBBED body's own trailing bytes equal a proper
  prefix (any length from 1 byte up to 15) of any learned form, that tail is cut too — checked
  against every resolved value and every one of its re-encodings, longest match wins, `truncated`
  stays reported exactly as the read itself set it. A tail that is not a prefix of anything
  learned is left byte-for-byte; this is a targeted trim, not "cut whatever the end happens to
  be."

A shorter window would begin redacting ordinary text; a longer one would miss exactly the split case
the fixture plants — that argument still holds for the >= 16-byte raw-fragment case the window
mechanism exists for. It was never an argument that 16 bytes was the only granularity a scrub needed.

**What is actually guaranteed, stated exactly (fix round 3, replacing an over-broad round-2 claim):**
redaction of a resolved value is guaranteed only for (1) the WHOLE value, in any of its listed
encodings, appearing as a standalone run; (2) any 16-byte-or-longer contiguous window of the RAW
value; and (3) a truncation tail — a 1-15 byte proper prefix of the value or one of its encodings
sitting at the very end of a response BODY the read actually truncated at the cap (never a
header value, which the read never truncates). Nothing else is claimed: a re-encoding outside the
listed set, a fragment that is not a prefix (e.g. the value's MIDDLE or its SUFFIX, surviving
somewhere other than the end of a truncated plane), or a value under the floor (which is refused
before it can ever appear) are each either impossible by construction or explicitly out of this
backstop's scope — covered, if at all, only by the structural guarantee that this host never formats
a resolved value into a string of its own.

**Residual, stated rather than discovered: D6's three quota dimensions are tallied in-process per
node.** `egress_calls`, `egress_bytes` and `egress_wall_ms` follow the `storage` dimension's posture
(ADR-0053), which is per-node even on the PostgreSQL backend. Cross-node egress accounting needs a
`quota_usage` schema migration. Corrected at fix round 2: an earlier draft of this residual claimed
the `QuotaStore` trait is ALREADY widened with default methods for that migration — false; `quota.rs`'s
trait carries no egress method today, matching the `storage` dimension's own precedent (also untouched,
also a stated follow-up, never implemented here). The migration will widen `QuotaStore` additively
when an operator needs cross-node egress accounting; nothing is widened yet. On an N-node cluster the
effective egress caps are therefore N× the configured value — the same documented over-count the
storage dimension carries.

**Residual: the positive TLS path has no local test.** D5.3's rejection cases ARE tested (a
certificate for another name, and a self-signed certificate for the right name, both refused against
an origin the test owns) — precisely because nothing in this host can add a trust root or disable
verification, which a source-level guard test also asserts. That same property is why a *successful*
TLS call to a test-owned origin cannot be written without weakening the guard, so the successful
transport path is exercised over plain `http` under the D5.5 acknowledgement instead.

## Amendment (2026-09-02) — two egress bugs found downstream by tabularasa's T24b.26 at pin `989f5d5`

Filed with the implementing fix, `adr-0094-egress-followups`. Both were caught by an embedder
(tabularasa) building a real consumer of this surface — a stateless MCP-over-HTTP proxy — against
the pinned rev, not by a test written against this ADR's own text.

**1 — D6's response-header allowlist gains a fifth name, `mcp-session-id`.** An embedder building
a stateless MCP-over-HTTP proxy (ADR-0094 was never asked to carry MCP session semantics — see
amendment item 5, above) needs to detect and refuse a session-bearing answer, because the host
holds no session state across mediated calls. Detecting that requires SEEING whether the upstream
tried to open a session, and D6's allowlist stripped `mcp-session-id` before `MediatedResponse`
was ever populated — the header the refusal needs was invisible to the caller that must refuse on
it. Adding it to the allowlist does not grant the host any session semantics of its own; it only
lets an embedder's own proxy observe the fact and act on it. D6 and amendment item 4 above are
both edited in place to the corrected 5-name list.

**2 — D7's truncation-tail trim is scoped to a truncated response body, never a header value.**
The trim exists to catch a secret fragment a body cut at the response cap can leave dangling at
its very end. The initial implementation ran the same trim over EVERY scrubbed plane — every
response header value too, truncated or not — so a header value that happened to end in bytes
that were also a proper prefix of some unrelated learned needle lost those bytes for no reason
connected to any actual cut: `Mcp-Session-Id: abc` (see fix 1) made every secret-derived needle
starting with `a` a candidate, and separately a `content-type: text/event-stream` value was
observed losing its trailing `m` this way. Header values are never truncated by this host's own
response read (D6 bounds the BODY read, not headers), so trimming them can only ever be a false
positive, never a case the trim is meant to catch. The fix passes the read's own `truncated` flag
through to the scrub call site and applies `trim_leaking_tail` only when scrubbing the body of a
response the read actually cut; every other plane (every header value, and `EgressError::detail`,
which is host-composed text, never a truncated read) keeps the exact-needle and window passes
unchanged but is never tail-trimmed. The bullet and the "what is actually guaranteed" paragraph
above are edited in place to state this scope.

Neither fix changes the exact-needle pass, the window pass, the re-encoding set, or the
`MIN_SECRET_LEN` floor — both are strictly narrower/wider in the direction of correctness (fix 1
widens what a caller may SEE; fix 2 narrows where a destructive trim may run), and both are
covered by RED-then-GREEN tests: a stub answering with `Mcp-Session-Id` (present in the returned
headers; an unlisted header like `x-powered-by` still stripped, negative control), an untruncated
body/header ending in a needle prefix (byte-identical after scrub), and the existing D7 fixture
suite (truncated-body trim cases) unchanged.
