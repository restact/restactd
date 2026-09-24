# ADR-0104 — Verb-tier outbound calls: `rest-act:plugin/outbound`, the connector's `verbAccess` opt-in, and the sink (feature `outbound-connector`)

- Status: proposed
- Date: 2026-09-23
- Amends: [ADR-0094](0094-mediated-outbound-call.md) (D1 gains a host-read member; D5.4's redirect
  refusal exempts `304`), [ADR-0095](0095-typed-connectors-llm.md) (D1's contract: an operation's type
  may be declared by the connector's owner, as data on the connector; D1's framework gains its second
  member; D2's "typed ⇒ `kind`" rule gains its one exception), [ADR-0044](0044-runs-as-owner.md) (dual
  admission for this interface only), [ADR-0045](0045-schedules-and-subscriptions.md) (a firing carries
  a host-minted origin)
- Env flags: `RESTACT_EGRESS_SINK_PREFIX` (new; unset ⇒ this feature does not exist)
- Feature token: `outbound-connector` (new; Specification Required registry addition)
- Capability-interfaces registry: `rest-act:plugin/outbound` added (provisional with the implementing change)

## Context

This is an incoming ask from the downstream consumer behind ADR-0087/0093/0094/0095. Its owner ruled on
2026-09-23: "that should be an option on the connector to let a scheduled or button-triggered verb make a
governed call through a connector", and, on the scope: "explicitly creating the connector and allowing
verb access is affirmative" — a verb may do whatever the connector allows, and the connector's own
host, method and path limits are the bound. The consumer had just run a live-data demo against a real
public API (a national weather service) through the embedder surface of ADR-0094. Every refusal held
live:
- off-allowlist host, path outside `pathPrefixes`, traversal targets;
- address literals, a DNS name resolving to loopback;
- anonymous callers, principals without a read grant, connectors not born governed;
- the per-principal quota.

But the app needed an **external feeder process**, because a verb has no outbound path. ADR-0094 D2 gives
verbs no WIT method and native verbs no `NativeCtx` access, and ADR-0095's only typed interface is
`llm`. The host's scheduler (ADR-0045) can already run an action on a timer. The missing piece is the
operation.

ADR-0095 D1 requires a typed interface that names the operation, never raw HTTP, and calls that "a
contract, not a deferral". This ADR amends that contract **on the record**: an operation's type may be
declared **by the connector's owner, as data on the connector** — which methods, on which paths, with
which body types, carrying which identification and credential headers — and the verb fills in only
what that declaration leaves open. What D1 forbids outright, a request whose method, path, headers and
body are all guest-chosen, stays forbidden: the verb never chooses a header name, a method the owner did
not list, or a path outside that method's prefixes. What is given up is D1's aim that the host know what
an operation *means*. For `llm` that knowledge served metering; here, metering is ADR-0094 D6's calls,
bytes and wall time, which need none.

The consumer also has an agent that builds apps. Its owner ruled that the agent must be able to write
the code that uses a connector, with the person's approval of the connector as the guardrail. So this
ADR does not tie the calling code's author to the connector's owner. The owner names the permitted
authors (D1 `authors`), and a connector serves verbs only when its owner also owns the scope it lives in
(D1 `scope-owner`), so a grantee who can write in that scope cannot mint a verb-usable connector.

## Decision

### D1 — The connector's `verbAccess` member: the opt-in

A connector (ADR-0094 D1) whose `kind` is absent or `"http"` MAY carry one more host-read member,
**`verbAccess`**, JSON-encoded (string values, per the draft's string-value rule). **Absent ⇒ no verb may
call through the connector** (`outbound-not-admitted`, rule `verb-access-off`); the embedder surface of
ADR-0094 is unaffected either way.

| Sub-member | Required | Meaning |
|---|---|---|
| `verbs` | yes, non-empty | JSON array of **deployed route patterns** (the host-minted definition route a frame resolved against — e.g. `ws/weather/feeds/nws:refresh`, or `ws/{id}:refresh` for a templated definition). Matched byte-for-byte against the calling frame's own route pattern; no normalization. |
| `authors` | yes, non-empty | JSON array in the `$policy` list grammar (ADR-0031), naming whose deployed code may call. Evaluated against the calling verb's **deployed owner** as a subject-only principal (the ADR-0045 `registrant_principal` synthesis); `owner` means the connector's `$owner`. A matcher that admits every principal (`public`, or an equivalent) refuses the record: authorship is named. |
| `triggers` | yes, non-empty | JSON array, a subset of `["schedule", "request"]` (D3). Any other value refuses the record. |
| `methods` | yes, non-empty | JSON object: an ADR-0094 D2 method name (`GET`, `HEAD`, `POST`, `PUT`, `PATCH`, `DELETE`) → a non-empty JSON array of path prefixes that method may reach, each equal to or under a `pathPrefixes` entry, compared segment by segment. |
| `contentTypes` | iff `methods` lists `POST`, `PUT` or `PATCH` | JSON array of media types (`type/subtype`, lowercase, no parameters, no wildcard) a request body may carry. |
| `sinks` | yes (may be `[]`) | JSON array of object paths, each on or under an instance of `RESTACT_EGRESS_SINK_PREFIX` (D6). `[]` ⇒ the verb may call but may commit no write after a response. |
| `minIntervalSeconds` | yes | Decimal string, integer ≥ `"10"` (the ADR-0045 schedule floor's default). The per-connector admission floor (D5). |
| `callsPerTree` | no | Decimal string, integer `"1"`–`"8"`; default `"8"`. The per-tree cap for this connector (D5). |
| `headers` | no | JSON object, lowercase header name → literal value, sent on every call through this interface. **Identification only** (e.g. `user-agent`, `accept`): this record is readable by every principal the connector's `read` admits, so it MUST NOT carry a credential — credentials ride `secretRefs`/`splice` (ADR-0094 D4). Refused: a host-owned name (`host`, `content-length`, `transfer-encoding`, `connection`, `upgrade`), `authorization`, `proxy-authorization`, `cookie`, `content-type`, a typed-field name (`if-none-match`, `if-modified-since`, `if-match`, `if-unmodified-since`, `idempotency-key`), a name colliding with a `splice.headers` entry, a value that is not printable ASCII or exceeds 1024 bytes, and the byte sequence `${secret:` anywhere. |

A connector carrying `verbAccess` MUST also carry `pathPrefixes` (non-empty). `splice.headers` stays the
credential slot exactly as ADR-0094 D4 defines it; `splice.headers` MUST NOT name `content-type` or a
typed-field name. `splice.body` slots are permitted only when `methods` lists a body-carrying method, and
apply only to a request that carries a body. Any violation — a malformed sub-member, an unknown
sub-member, a missing requirement — is refused whole with the rule named (`egress-connector-invalid`),
never partially honored.

**Who may set it.** Nobody new: ADR-0094 D1 rule 3 (as amended, literal `["owner"]` `write`/`delete`)
already makes every host-read member owner-only, and amendment 6's creating-write rule refuses an
ungoverned birth under the connector prefix. `verbAccess` is read at call time, never cached; removing
it, or removing a route from `verbs`, takes effect at the next call.

**The scope owner.** A connector serves verbs only when its `$owner` equals the `$owner` of its **scope
root**: the object at the connector's path truncated after the last segment that matched a placeholder
of `RESTACT_EGRESS_CONNECTOR_PREFIX` (for the pattern `ws/{ws}/connectors` and the connector
`ws/a/connectors/nws`, the object `ws/a`). A pattern with no placeholder has no scope root, and the rule
is vacuous. A connector whose own path does not literally match `RESTACT_EGRESS_CONNECTOR_PREFIX`'s
non-placeholder segments at their positions has no scope root either, and refuses the same way. An
absent scope root refuses. The refusal is `outbound-not-admitted`, rule `scope-owner`. A
deployment that lets many principals write under one scope can therefore leave the choice of which
connectors verbs may use to that scope's owner alone, with no new policy verb. The embedder surface of
ADR-0094 is not affected.

### D2 — The interface: `rest-act:plugin/outbound`, one operation

`request` performs one bounded, synchronous request through a connector, in the shape the connector's
owner declared, and returns a typed result. Illustrative WIT — the implementing change owns the exact
text and the `wasm-tools` validation:

    package rest-act:plugin@0.1.0;

    /// Typed connector call, shaped by the connector's `verbAccess` (ADR-0104 D1). GATED like
    /// `compose`/`object`/`event`/`llm`; EFFECTFUL BY CONSTRUCTION for every method (D2.2) —
    /// a `function` frame may not call it.
    interface outbound {
        use types.{invocation-error};

        enum method { get, head, post, put, patch, delete }

        record call-request {
            /// Object path of an `http` connector carrying `verbAccess` (D1).
            connector: string,
            method: method,
            /// Path plus optional query, beginning with `/`; under one of the method's prefixes.
            target: string,
            /// UTF-8 text; POST/PUT/PATCH only; `content-type` required with it.
            body: option<string>,
            content-type: option<string>,
            if-none-match: option<string>,
            if-modified-since: option<string>,
            if-match: option<string>,
            if-unmodified-since: option<string>,
            idempotency-key: option<string>,
        }
        record call-metering { wall-ms: u64, request-bytes: u64, response-bytes: u64 }
        record call-response {
            status: u16,                    // upstream 2xx/304/4xx/5xx are responses, never errors
            body: string,                   // UTF-8 text, bounded, scrubbed (ADR-0094 D6/D7); "" for HEAD
            truncated: bool,
            content-type: option<string>,
            cache-control: option<string>,
            expires: option<string>,
            last-modified: option<string>,
            etag: option<string>,
            date: option<string>,
            age: option<string>,
            retry-after: option<string>,
            location: option<string>,       // a `201`'s only; data, never followed
            metering: call-metering,
        }
        request: func(req: call-request) -> result<call-response, invocation-error>;
    }

    world plugin-object-outbound { include plugin-object; import outbound; }
    /// The reference host binds the superset.
    world plugin-object-compose-event-llm-outbound { include plugin-object-compose-event-llm; import outbound; }

1. **Typed by the owner's declaration.**
   - The method must be a key of `verbAccess.methods` (`outbound-not-admitted`, rule `method`).
   - `target` is ≤ 2048 bytes, passes ADR-0094's request-target rules unchanged, and must fall under one
     of that method's prefixes (rule `path`).
   - A `body` is admitted only with `POST`, `PUT` or `PATCH` (`outbound-body-not-allowed`), with a
     `content-type` listed in `contentTypes` (`outbound-content-type-refused`), within the connector's
     `limits.maxRequestBytes` (ADR-0094 D6's own refusal). The body is caller data: it is never
     scanned for placeholders except to refuse `${secret:` (`placeholder-in-caller-data`), and
     `splice.body` slots are filled into it exactly as ADR-0094 D4 fills a caller's body
     (`splice-body-not-json`, `splice-slot-conflict`).
   - The caller chooses no header name. The typed fields are sent under their fixed names; each value
     is printable ASCII, ≤ 256 bytes, with no CR/LF, and refused with `placeholder-in-caller-data` if
     it contains `${secret:`.
   - The response header fields are exactly those named above; nothing else is returned.
2. **Effectful by construction, for every method.** Every call debits quota, is non-deterministic, and
   leaves a request with a counterparty, and a presentation verb that could call would make every
   viewer's poll an outbound request. There is no purity split by method. `function` frames receive
   `forbidden-side-effect`; deploy refuses a `function` granted it (D8). The connector's `purity` member
   cannot widen it (ADR-0095 D4.2).
3. **No retry.** One request, one response (ADR-0094 D2). The host never retries, for any method. A
   transport failure after the request may have left (`egress-send-failed`, a timeout) is
   outcome-unknown for every method but `GET` and `HEAD`; the verb must treat it so. `idempotency-key`
   is sent verbatim; the host neither generates nor de-duplicates it. An upstream effect that happened
   stands if the frame later fails or its writes are refused (ADR-0095 D4.3).
4. **The js-runner binding** (illustrative, the `llm.complete` idiom): `outbound.request({connector,
   method, target, body, contentType, ifNoneMatch, ifModifiedSince, ifMatch, ifUnmodifiedSince,
   idempotencyKey})` → `{status, body, truncated, contentType, cacheControl, expires, lastModified,
   etag, date, age, retryAfter, location, metering: {wallMs, requestBytes, responseBytes}}`; a refusal
   throws with `.message` carrying the stable code prefix exactly as `llm.complete` does. The `body` is
   opaque untrusted data to the verb and to everything downstream.
5. **`304` is a response.** For this interface and for ADR-0094's surface alike, D5.4 is amended: a
   `304 Not Modified` names no destination and is returned as a response; every other `3xx` remains
   `egress-redirect-refused`.
6. **Non-text bodies** are refused (`outbound-body-not-text`), never returned mangled.

### D3 — Admission: which frames, from which origins

A `request` is admitted only when **all** hold, checked in this order (pinned, and unit-testable as one
pure precedence predicate, the `llm_refusal` idiom):

1. not in an isolation worker (D7) — else `typed-call-unavailable-under-isolation`;
2. the frame is an `action` — else `forbidden-side-effect`;
3. the frame's effective capability set includes `outbound` (granted at deploy, attenuated down the tree
   like `llm`) — else `forbidden`;
4. the feature exists (D8) — else `outbound-unavailable`;
5. the frame is the tree **root** — else `outbound-not-admitted`, rule `not-root`;
6. the tree's attempt count, incremented on every attempt, is ≤ 8 (host ceiling) — else
   `outbound-calls-exceeded`;
7. the tree has called through no **other** connector — else `outbound-not-admitted`, rule
   `second-connector`;
8. the principal checks of D4;
9. the connector's own-policy checks of ADR-0094 D1/D3, unchanged and still absent-indistinguishable;
10. `verbAccess` present and valid (D1) — else `outbound-not-admitted` rule `verb-access-off`, or
    `egress-connector-invalid`;
11. the scope owner (D1) — else `outbound-not-admitted`, rule `scope-owner`;
12. the frame's route pattern is in `verbs` **and** the calling verb's deployed owner is admitted by
    `authors` — else `outbound-not-admitted`, rule `verb-not-listed` / `verb-author`;
13. the tree's **origin** is in `triggers` — else `outbound-not-admitted`, rule `trigger`;
14. the method, path, body and content type of D2.1 — else `outbound-not-admitted` rule `method` /
    `path`, `outbound-body-not-allowed`, or `outbound-content-type-refused`;
15. the D5 rate rules;
16. ADR-0094's remaining refusals (allowlist, blocked addresses, bounds, quota, in-flight, splice, send).

Steps 9 → 10–15 are ordered so that a principal who cannot read the connector learns nothing about its
`verbAccess`.

**Origin is host-minted.** Every invocation tree carries an `origin`, set once where the host starts it
and threaded unchanged beside the invoker (ADR-0084), never derived from caller data:
`request` (the host's own verb-invocation edge, and the MCP facet of ADR-0093); `schedule` (a firing of
ADR-0045's sweep); `subscription`; `hook` (a lifecycle hook); `embedder` (an invocation an embedder route
starts through the embedding API, which names its principal). Only `request` and `schedule` can ever
appear in `triggers`. The other three are refused always — a publish, a write, or an embedder-named
principal must never become an outbound trigger.

### D4 — Authority: dual admission; the real caller pays

The principal checks (D3 step 8) refuse an anonymous or sub-token (ADR-0092) **frame principal or
invoker** (`egress-denied`). The use-grant of ADR-0094 D3 — `read` in the connector's own explicit
policy, and `read` on each spliced secret reference — is evaluated for the frame's principal **and, when
it differs, for the invoker as well**; both must be admitted (`egress-denied`, rule `real-caller` when
only the invoker is refused). Under `runs_as=owner` this means an elevated verb's `execute` list can never
widen who may cause a call: the connector's own `read` list names the real callers it admits. ADR-0044
rule 4 is unchanged: every ADR-0094 D6 quota dimension is debited to the invoker — the direct caller, or a
schedule's registrant — never to the switched owner. The audit record names both.

### D5 — Rate: the tree cap, the connector floor, and the upstream's own `Retry-After`

- **Per tree:** at most `callsPerTree` attempts through the connector (default and ceiling 8; the D3
  step 6 ceiling is checked before the connector is read, the connector's own value at step 15), and one
  connector (D3 step 7). A hook fired by the tree's writes is a new tree and — having origin `hook` —
  can never call.
- **Per connector, the admission floor:** the first admitted `request` of a tree through connector `C`
  is refused (`outbound-too-soon`, 429, carrying the seconds to wait) if fewer than `minIntervalSeconds`
  have elapsed since the previous tree's admission through `C`; otherwise it claims the slot, and later
  calls in the same tree proceed. The floor spans all principals, both origins and every method.
- **Upstream `Retry-After`:** a `429` or `503` carrying `Retry-After` (delta-seconds or HTTP-date,
  capped at 24 h) blocks `C` until then, by the same refusal.
- **Metering boundary:** refusals at D3 steps 1–7 and 10–15 are not metered; refusals at steps 8, 9 and
  16 are metered exactly as ADR-0094 D6 meters the same refusals on its own surface.
- The floor and the block are held in process memory, per node. A restart forgets them (at most one extra
  tree per connector), and an N-node cluster admits up to N× — the residual ADR-0094's quota dimensions
  already carry.
- **Wall time:** each call's timeout is the minimum of the connector's `limits.timeoutMs`,
  `RESTACT_EGRESS_MAX_WALL_MS`, and the calling frame's remaining wall-clock budget. No fuel is consumed
  while the call waits; its wall time is debited to `egress_wall_ms`.

### D6 — The sink: where external bytes may land

`RESTACT_EGRESS_SINK_PREFIX` declares, in the `RESTACT_EGRESS_CONNECTOR_PREFIX` pattern grammar, the
places external bytes may land; every `verbAccess.sinks` entry must be on or under an instance of it
(else `egress-connector-invalid`). Once a `request` in a tree has **returned a response** — any status,
for any method — every object write and every `event.publish` that takes effect in **any** frame of that
tree — including writes a frame buffered before the call and writes of callees composed after it — MUST
target a path equal to or under one of that connector's `sinks`; otherwise the frame's write set is
refused whole (`outbound-write-outside-sink`) and the frame fails. A call refused before any response
arms nothing. The upstream call already happened: it stays metered and audited, and its effect upstream
stands (ADR-0095 D4.3's external-effect rule). The host stamps no provenance member on sink writes; the
**place** is the provenance, and an embedder that tracks the taint of content read by an agent keys on
it (ADR-0095 amendment 5 puts provenance on the embedder's side).

### D7 — Execution locus

Server process only (ADR-0094 D2.2, ADR-0095 D7). Under `RESTACT_ISOLATION=process` the call is refused
in the worker, before any policy read, limiter admission, or I/O. The bidirectional worker channel of
ADR-0095 D7's trigger row lifts this refusal together with the other two, when it lands.

### D8 — Discovery, deploy grant, descriptor

- **Token `outbound-connector`**, advertised iff the host links `outbound` **and** mediated egress is
  configured (ADR-0094 D8) **and** `RESTACT_EGRESS_SINK_PREFIX` is set. Interlock, in the D8 posture:
  - `RESTACT_EGRESS_SINK_PREFIX` unset ⇒ this feature does not exist, and the host is byte-identical
    to one built without this ADR;
  - `RESTACT_EGRESS_SINK_PREFIX` set while `RESTACT_EGRESS_ALLOW` is unset ⇒ fatal boot error naming
    both.
- **Deploy grant, opt-in:** a verb is granted `outbound` only when its deployment says so
  (`?outbound=grant` on the reference host's `POST /v1/modules`; a wasm component additionally imports it).
  A `function` deployment asking for it is refused (400). The default is not granted — the opposite of
  `llm` — because the descriptor's interface list is the only truthful per-verb signal a client or an
  agent harness has that a verb can reach a connector.
- **Descriptor:** a granted verb lists `rest-act:plugin/outbound` in `interfaces` and reports
  `networkAccess: "outbound"`. Clients MUST key on the interface, not on `networkAccess`, which other
  typed interfaces also set.

### D9 — Audit and codes

Every call and every refusal emits the ADR-0094 D9 record, plus: `surface: verb`, the frame's route
pattern, the calling verb's deployed owner, the method, the origin, and the invoker's subject beside the
frame principal. Never a body (its size only); never a typed field's relationship to content. New codes,
each registered in the host's one code→status table:

| `restact_code` | HTTP | Meaning |
|---|---|---|
| `outbound-unavailable` | 404 | the feature does not exist on this host (D8) |
| `outbound-not-admitted` | 403 | D3's code-and-origin admission refused; the rule is named (`verb-access-off`, `scope-owner`, `verb-not-listed`, `verb-author`, `trigger`, `not-root`, `second-connector`, `method`, `path`) |
| `outbound-body-not-allowed` | 400 | a body on `GET`, `HEAD` or `DELETE` (D2.1) |
| `outbound-content-type-refused` | 415 | a body whose content type `contentTypes` does not list, or a body with none (D2.1) |
| `outbound-too-soon` | 429 | the connector's floor or an upstream `Retry-After` block (D5); carries the seconds to wait |
| `outbound-calls-exceeded` | 429 | the per-tree cap (D5) |
| `outbound-write-outside-sink` | 403 | D6 |
| `outbound-body-not-text` | 502 | D2.6 |

Every ADR-0094 D9 code and ADR-0095 D8's `forbidden-side-effect`, `forbidden` and
`typed-call-unavailable-under-isolation` apply unchanged. Every refusal is an `invocation-error`, never a
trap.

## What is NOT asked

- **No caller-chosen header name**, and no method or path the connector's owner did not declare; no
  streaming; no binary or multipart body (UTF-8 text only); no redirects (other than a `304` being a
  response); no connection reuse the verb can observe.
- **No host retry**, for any method (D2.3).
- **No source confinement.** A body-carrying connector lets the calling code send what its frame can
  read to the declared destination; the bound is the owner's declaration, the operator allowlist, the
  size limits and the audit. Confining what such a tree may read first is a possible later addition.
- **No budget plane requirement.** A cost-bearing API that needs a durable spend ceiling gets an optional
  `budget` member later, reusing ADR-0095 D6 at tier 0/1, additively.
- **No subscription, hook, or embedder origin**, now or by configuration.
- **No native-verb access** (ADR-0094 D2.2 unchanged) and no call from an isolation worker (D7).
- **No agent concept in the host.** Whether an agent may cause a call is the connector's `read` list;
  whether it may write the code that calls is the connector's `authors` list; both are the connector
  owner's.
- **No delegated connector creation.** Only the scope root's owner can create a verb-usable connector
  (D1).
- **No host-stamped provenance** (D6).
- **No cross-node floor.**

## Alternatives considered

- **Verb access to the untyped surface** (verb-chosen method/headers/body) — rejected: guest-chosen
  header names collide with credential slots; no owner table bounds the method or path; no typed cache
  semantics.
- **A GET-only `get` operation** — rejected by the consumer's owner: the bound belongs on
  the connector. It remains expressible — a connector whose `methods` lists only `GET`.
- **A named interface per write shape** (a `webhook.post` with its own ADR, the example in ADR-0095 D1) —
  keeps D1's contract whole, but every new API shape waits on a standards change. The method table gives
  the owner the same per-operation control as data.
- **A new connector `kind`** — rejected: kinds are exclusive (the connector would leave the embedder
  surface), and typed kinds forbid `splice`, so no credentialed API could ever be reached from a verb.
- **The calling code's owner must be the connector's owner** (the first draft's rule) — rejected: it
  forbids an embedder's agent from writing the code. `authors` keeps "a redeploy by someone the owner did
  not name disables the route"; `scope-owner` keeps "only the scope's owner decides".
- **Forbid the call in elevated frames** — the runner-up; simpler, but a principal granted connector use
  could then never trigger a call that writes the owner's objects. Dual admission keeps least privilege
  at the cost of one more policy evaluation.
- **Require the verb's `execute` ⊆ the connector's `read`** — rejected: matcher-set inclusion is not
  decidable by inspection (ADR-0094 amendment 3).
- **Require a budget root** — rejected for v1: ledger growth for high-frequency calls, and a floor plus
  tree cap plus quota bound a feed without it.
- **No sink; leave provenance to convention** — rejected: a verb writing external bytes into objects its
  invoker owns makes them indistinguishable from the invoker's own content.
- **Subscription/hook origins** — rejected: every writer or publisher would become an outbound trigger.
- **Host retries for idempotent methods** — rejected: hidden retries multiply load on the upstream and
  blur the tree cap; the verb decides, with `idempotency-key` for safety.
- **Widen ADR-0094 D6's header allowlist globally** — rejected: typed fields on this interface only.

## Consequences if accepted

- **Implementation surface:**
  - the WIT file and worlds, and the js-runner binding plus a runner rebuild;
  - a new `host/src/outbound.rs` that validates `verbAccess` (the method table, content types, the
    typed-field names) and admission, checks the scope owner (one extra object read per call), and
    reuses `egress::send`, splice, scrub and audit — no second HTTP path;
  - the `origin` threaded from every tree start (HTTP edge, MCP facet, schedule sweep, subscription
    delivery, `fire_hook`, embedding-API invocations);
  - the D6 check on the write/publish commit path;
  - the per-connector floor and `Retry-After` block;
  - the deploy grant with its function refusal, the descriptor, and the conditional discovery push;
  - the D5.4 `304` exemption;
  - the sink-prefix boot interlock;
  - the registry rows, the `featureToken` enum entry in `openapi/x-restact-extension.schema.json` and
    its two vendored `plugins/` copies, and the index row.
- **Test surface, delivered with the implementation:** the D3 order as one pure predicate plus
  call-site tests (the `llm_refusal` precedent); a real-subprocess worker refusal; origin minted at every
  tree start (the embedder origin in particular); dual admission with a positive control; `authors` and
  the scope owner, each with a positive control; the method table (a listed method on an unlisted
  prefix, an unlisted method); a body on each non-body method, an unlisted content type, `${secret:` in
  a body and in each typed field, a body slot filled; the idempotency key arriving verbatim; exactly one
  harness hit per call (no retry) on a transport failure; the floor and `Retry-After` (with a
  controllable clock); D6 against a buffered-before write, a composed-after callee, a publish, and a
  `POST`'s response; `304` with and without a validator; the D7 adversarial fixture replayed through
  `request`; byte-identity with the sink prefix unset.
- **Consumer end:** the embedder keys agent-harness taint on the sink prefix; how its harness lets an
  agent author or trigger such verbs is its own recorded decision.
- **Residuals:** the request — its line, its typed fields and, on a body-carrying connector, its body —
  is a channel to an owner-declared, operator-allowlisted destination (the line audited verbatim, a
  body by size); code the owner named in `authors` runs with its caller's authority; the per-node
  floor; content copied out of a sink by later, non-fetching code is outside D6.

## Consequences if declined

Live data in a REST/ACT app keeps needing a process outside the verb plane holding a bearer and a loop,
which is the shape ADR-0045 was written to retire for timers.

## Open questions for the upstream maintainer

1. The per-tree ceiling (8), the target cap (2048 bytes) and the typed-field cap (256 bytes) are
   working figures; the implementing change owns the numbers, as ADR-0095 D3's were.
2. The downstream consumer asks, as a separate amendment, that `llm.complete` adopt D4's dual admission
   too (it would close that consumer's lint residual shapes structurally).
3. Whether `llm`'s timeout should also clamp to the frame's remaining wall budget (D5's last bullet).
4. Whether the scope-owner rule should also be offered to the embedder surface as an opt-in (not asked
   here).
