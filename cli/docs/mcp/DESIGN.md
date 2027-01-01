# `restact mcp` design notes

A REST:ACT host already **is** an agent tool-server — its discovery document lists callable
verbs, its verb kinds already distinguish side-effect-free reads from mutating actions, and its
capability model already confines what a caller (or a caller's own freshly-deployed code) may do.
restact-mcp adds no authority beyond what is configured (a token, a file root): it is a **pure HTTP client** that translates MCP's
discovery/invocation surface onto the standard's own discovery/invocation surface, embedding
nothing and granting nothing. Its whole authority is the bearer token it forwards and, when configured, its file root — runs-as-caller
end to end, from the first `tools/list` to the verb an agent forges and calls a moment later.

This file records the decisions behind that translation, grouped by the milestone that added them.
The milestone numbers are the section headers inside the black-box suites in `cli/scripts/mcp/` (`m0-core.sh`,
`m4-transport.sh`, `m7-data-blobs.sh`, `m9-admin-reg.sh`, `m10-auth-delegation.sh`, `m14-http-verbs.sh`; each file's `MCP_SECTIONS` lists them), and the code comments cite sections the same way (`DESIGN.md M5, D6`).

## M0 — bridge core

### The mapping

| MCP surface | ← REST:ACT surface |
|---|---|
| `tools/list` | the `/.well-known/restact` discovery document (verbs, kinds, limits, declared capabilities) |
| `tools/call` | `GET /act/<obj>:<fn>` (pure function) / `POST /act/<obj>:<action>` |
| `resources/list` / `resources/read` | the object data plane, `GET /act` / `GET /act/<obj>` |
| `deploy_verb` / `delete_verb` (built-in tools) | `POST /act/modules` (new route) / `PUT /act/<obj>:<verb>/code` (redeploy an existing route) / `DELETE /act/<obj>:<verb>/code` |
| RFC 9457 problem response | an MCP tool error (`isError: true`), never a protocol-level error |

`tools/list` is the whole bridge in miniature: one GET against a document the host already
publishes for humans and other clients, reshaped into MCP's tool array. Nothing about restact-mcp is
REST:ACT-host-specific beyond the URL it's pointed at — the same binary bridges the reference host
or any other conformant server, because discovery is uniform across implementations.

### Tool-name encoding

A REST:ACT route is `<obj>:<verb>` and `<obj>` may itself contain `/` (an object addressed by a
path, e.g. `moo/room/1002:look`). MCP tool names are constrained to `^[a-zA-Z0-9_-]{1,128}$`, which
admits neither `:` nor `/`. The bridge encodes, one-way:

- `:` → `__` (double underscore — visually distinct from a route's own `/`-to-`_` substitution)
- `/` → `_`
- any other disallowed character → `-`

So `moo/room/1002:look` becomes `moo_room_1002__look`. The encoding is **one-way by design**: the
bridge's in-memory catalog maps encoded name → original route, and every `tools/call` looks the
name up in that catalog rather than attempting to decode it. Decoding `_` back into either `/` or a
literal underscore is ambiguous in general (a route may legitimately contain `_`), so the catalog —
built fresh from the same discovery document every tool name was encoded from — is the only source
of truth for the reverse mapping.

Two encodings can collide (`a/b:c` and `a_b:c` both encode to `a_b__c`). A name's route must not
depend on which other routes exist or how they sort, because a co-tenant who deploys a colliding
route could otherwise take over a name an agent already calls and receive the agent's bearer and
arguments. So a route keeps its plain encoded name only when no other route in the catalog, and no
built-in tool, encodes to it and it does not already end in `_` plus 16 lowercase hex characters (so it
cannot pose as another route's suffixed name). Otherwise **every** such route is listed as
`<encoded>_<h>`, where `<h>` is the first 16 hex characters of SHA-256 over the route string (in
multi-host mode, over the host name, a newline and the route), and the bridge logs a warning to
stderr naming the route and the name it was given. The suffix is a function of the route alone, so
it never moves when other routes come and go. If two routes still end up with the same final name,
neither is listed and the bridge warns naming both: no route wins by sort order. A name whose route
no longer holds it is an unknown tool. When the name is the plain encoding of a route that is now
listed under a hashed name, a `tools/call` naming it also sends `notifications/tools/list_changed`
(at most once a second) so the client re-lists; any other unknown name sends nothing. The final name
is kept within 128 characters by trimming the encoded part, never the hash. `deploy_verb` and
`delete_verb` announce the name `tools/list` shows, by the same rule. Host names can make
prefixed names ambiguous (host `a` with route `b--x:y` and host `a--b` with route `x:y`), and forge
may then announce a name that is not listed; that fails as an unknown tool and never reaches another route.

Names longer than 128 characters (deep object paths, long verb names) are truncated to leave room
for `_` and the same 16-hex SHA-256 value, keeping the
name under the MCP limit while making silent truncation collisions astronomically unlikely. **M4
update:** in multi-host mode a `<name>--` prefix is added on top of this (see the M4 section
below); the truncation budget accounts for the prefix length in both modes now, so the *final*
name — prefix included — never exceeds 128, closing what was an M0-era residual (a long route's
truncate-plus-hash-suffix name could itself have overflowed 128 once a prefix was added on top).

### Catalog refresh policy

The bridge re-fetches `/.well-known/restact` on **every** `tools/list` call. The host is the
authoritative source of what verbs exist; the document is cheap to fetch (no pagination, typically
sub-kilobyte-to-low-kilobyte JSON); and a bridge that caches risks serving a stale tool list right
after a deploy. There is deliberately no periodic background refresh timer — the bridge only talks
to the host in response to an MCP request, staying a faithful pass-through rather than an
independent poller.

The bridge keeps no catalog between requests. The host lists verbs per caller (a listing shows only
what the caller may read or invoke), so every `tools/list`, `tools/call` (`call_function` and `call_action` included) fetches
discovery with that request's own bearer and builds its catalog from it; a catalog kept across
requests would show one caller's private tools to another. A tool that is not in the caller's
discovery is an unknown tool. After a successful `deploy_verb`/`delete_verb` (M2 — see below), the
bridge fires `notifications/tools/list_changed`, so a forged verb is visible without the client
needing to guess to re-list.

### Permissive input schemas

REST:ACT verb descriptors carry `kind`, `capabilities`, `callGraph`, and similar metadata, but
**no** declared shape for the input payload — see SPEC-GAPS.md (a). MCP's `tools/list` requires an
`inputSchema` per tool, so every bridged tool advertises the maximally permissive
`{"type":"object","additionalProperties":true}`. To make up for the lost parameter guidance, the
bridge packs everything discovery *does* know — the verb's description, kind (function/action),
route, and declared `produces` media type — into the tool's `description` field, so an agent
without schema-level validation at least has prose to work from.

### Degrade, don't fail

restact-mcp mirrors `conformance`'s small-core-plus-advertised-features model: an
optional feature the host doesn't advertise in discovery is treated as **absent**, not as an error.
Concretely, this means the bridge never assumes a capability token, a consistency level, or a verb
property is present just because one application built on REST:ACT happens to rely on it — it
reads the discovery document's own feature list and degrades the corresponding MCP-facing behavior
silently when a token is missing, the same posture the conformance runner enforces on hosts.

### Errors: problems become tool errors, not protocol errors

An RFC 9457 `application/problem+json` response from the host (403 forbidden-side-effect, 404
unknown route, 429 metered-out, …) becomes an MCP **tool** error: `CallToolResult` with
`isError: true` and the problem document carried verbatim as structured content. The bridge itself
stays healthy — an agent's forged verb tripping a metering limit, or a caller lacking a capability,
is exactly the kind of refusal the protocol is supposed to produce, and MCP already has a channel
for "the tool failed" that doesn't tear down the session. A request whose URL is over 65,534 bytes (the
server address counts) is never sent, and a tool answers it with the tool error `request too long`, since
the caller can shorten it; a resource request keeps a protocol error with the same message. A genuine transport failure (the host
unreachable, a malformed response) is different in kind — that becomes an MCP internal
error, because it isn't the host telling the agent no, it's the bridge failing to ask.

The same holds for the discovery fetch a tool call makes first. An HTTP answer from discovery (any
status) inside a tool call is a tool error, never a protocol error: `list_objects` with a prefix,
any tool given request options, `host_features`, the admin, registration and blob tools,
`deploy_verb`, `call_function`, `call_action` and a discovered-verb tool alike. A problem body comes back as the
problem; anything else as the usual `HTTP <status>` problem line. The client core reports the answer
as the typed `host::DiscoveryHttpFailure` (status, content type, size-capped body, and a redirect's `Location` resolved and without userinfo,
query or fragment) and the bridge decides by that type, never by message text. A failure with no HTTP answer (connection refused, DNS,
TLS) stays the protocol error "discovery failed: ...", as does a failed `tools/list`; so does a
discovery document that is too large (`host::DiscoveryTooLarge`). The client core reads a
non-success body to at most 64 KiB (128 KiB for a verb call or an object read, whose problem may carry `restact_failure`) and a discovery document to at most 8 MiB, stopping at the cap
without reading the rest of the stream; a 2xx answer stops at the caller's cap: `RESTACT_MCP_MAX_BLOB_BYTES` on the inline
paths (`get_object`, `resources/read`, `call_function`, `call_action`, a discovered verb's tool), 25 MiB
elsewhere, and code and blob fetches at their own limit. A request deadline overrun is a
tool error on every tool (it names `RESTACT_MCP_REQUEST_TIMEOUT_SECS`), since the host is slow
rather than the bridge broken.

### Request-flow trace

The ordinary path — an agent calls a plain function tool:

```
agent:  tools/call {"name": "docs__wordCount", "arguments": {"path": "notes/1"}}
bridge: catalog lookup docs__wordCount -> route "docs:wordCount"
bridge: GET /act/docs:wordCount   body {"path": "notes/1"}
host:   200 OK   {"count": 412}
bridge: CallToolResult { content: [text "412"], structuredContent: {"count": 412} }
```

The refusal path — the same shape, but the host says no:

```
agent:  tools/call {"name": "docs__redact", "arguments": {"path": "notes/1"}}
bridge: catalog lookup docs__redact -> route "docs:redact"
bridge: POST /act/docs:redact   body {"path": "notes/1"}
host:   403 application/problem+json
        {"type": "...", "title": "Forbidden", "restact_code": "forbidden-side-effect", ...}
bridge: CallToolResult { isError: true, structuredContent: <problem document, verbatim> }
```

A failed verb's `restact_failure` member (ADR-0214) stays in `structuredContent` as sent. The text
line, and a failed `resources/read`'s message, add it indented and labelled as the verb's runtime
text, bounded and cleaned of control characters, because the verb's author writes it.

Both traces are the same request/response shape from MCP's point of view — the difference is
entirely in the HTTP status the host returned, which is exactly the point: the bridge doesn't
special-case failure, it forwards it.

### Recorded residuals

- **GET-with-body for function invocation.** Pure functions are invoked with `GET` carrying a JSON
  body, which some intermediaries (proxies, certain HTTP clients) drop. A `?input=`-encoded query
  fallback (the discovery-advertised `query-input` feature exists for exactly this) is deferred
  until a real remote deployment actually needs it — every environment restact-mcp has been run
  against so far preserves GET bodies end to end.
- **Async actions surfaced as synchronous successes.** A `202 Accepted` (an action accepted for
  async processing) is currently returned to the agent as an ordinary successful tool result
  carrying the operation resource (`{"name":"operations/<id>","done":false}`) as text — there's no
  MCP progress-notification mapping yet. An agent that wants to poll calls `get_operation` with
  that name, which works but isn't ergonomic. Deferred to a milestone that actually exercises an async verb.
- **A contested tool name can change when a colliding route is removed** (see Tool-name encoding
  above). A name never moves onto a different route while both routes exist, so a co-tenant's
  later route cannot take over a name; it can only make the plain name disappear. But
  whenever the agent's own route stops being listed for this caller (deleted, hidden by policy, or
  redeployed verify-gated), a sole remaining colliding route holds the plain name.
  Accepted, since REST:ACT routes (not MCP tool names) are the identifier space meant to be
  stable across a verb's lifetime; a caller that must not depend on a tool name uses `call_function`
  or `call_action` with the raw route.
- **Discovery parsing is all-or-nothing per host, per verb entry.** `cli/src/discovery.rs`'s `VerbKind` is a
  closed two-variant enum (`function`/`action`); a malformed verb entry, or a future third `kind`
  value a newer host might introduce, fails that whole host's `serde_json::from_slice` — and
  therefore that host's entire `tools/list` — rather than skipping just the one unparseable verb and
  degrading gracefully the way an unadvertised *feature* token does elsewhere in this file. This is
  a residual, not a "degrade, don't fail" violation by design: unlike a feature token (an explicit,
  advertised yes/no the bridge checks before acting), a verb descriptor's `kind` has no "unknown,
  treat as absent" reading — the bridge has no safe default action to bridge an unrecognized kind to.
  Recorded here rather than fixed, since fixing it (per-verb try-parse-and-skip, logging the skipped
  route) is a real parser change, not a one-line adjustment.

## M1 — objects as resources

### The mapping

| MCP surface | ← REST:ACT surface |
|---|---|
| `resources/list` | `GET /act` (feature `object-listing`) — one entry per client-addressable object with stored data the caller may read |
| `resources/read` | `GET /act/<obj>` (feature `data-plane`), query string passed through verbatim |

### The URI is the object's real URL

A resource's `uri` is exactly `{RESTACT_MCP_HOST_URL}/act/{path}` — the same URL a caller would `curl`
directly, not an opaque or bridge-invented identifier. Only what a URL path cannot carry raw is
percent-encoded, once, with the set the server's own MCP endpoint uses (`/` and `:` stay as they
are), so a listed URI reads back the object it names. Three consequences fall out of this for free:

- **Self-describing.** An agent (or a human reading a transcript) can tell what a resource is and
  which host it came from just by looking at the URI, with no bridge-side lookup table.
- **Multi-host-safe by construction.** Now that M4 adds multiple hosts, two hosts' objects never
  collide in URI space the way two hosts' verb routes could collide in tool-name space (see M0's
  contested-name suffixes) — the host's own origin disambiguates them. This is also why
  `resources/list`'s M1-era "first host only" implementation detail (a single-host reality at the
  time — there was no second host to aggregate) was a non-issue to leave alone until M4, rather
  than an actual residual: M4's aggregation change (see below) needed no URI-space rework, only a
  fan-out loop, precisely because URIs were already absolute per-host from day one.
- **Query pass-through falls out naturally.** A `?meta=policy` (or any other) query string is just
  part of the URL, so `resources/read` forwards it to the host unchanged rather than needing a
  bespoke parameter channel for `$`-field reads.

### Feature gating: `object-listing` / `data-plane`

Same "degrade, don't fail" posture as M0 (see above): the bridge reads the host's own discovery
feature list rather than assuming either capability exists.

- `object-listing` absent → `resources/list` degrades to an empty list, not an error. A host that
  only implements the small core (function-as-a-service, no object data plane at all — the draft
  explicitly allows a server to omit it, see [the draft](https://github.com/restact/restact/blob/main/draft-byrd-restact-protocol-00.md)
  around the object-collection-listing section) is still a valid bridge target; it just exposes no
  resources.
- `data-plane` absent → `resources/read` fails with a clear error naming the missing feature,
  rather than a generic 404 — the caller asked for something the host never advertised, which is a
  different kind of failure from "that particular object doesn't exist."

**A spec-reading correction, recorded here because the M1 planning draft got the token wrong:** the
plan draft referred to this feature as `object-data-access`. The protocol draft defines that exact
token, but for a different thing — it's the **verb-side "world" capability tier** a deployed verb's
`object` interface grant is scoped to (`draft-byrd-restact-protocol-00.md` §"world" tier / object
capability, and the reference host's discovery document lists it under `defaultCapabilities.world`
plus the service `features` array, distinct from the HTTP object-collection-listing feature). The
token this section's `GET /act/<obj>` (bare-object data plane) is actually gated on is **`data-plane`**
(ADR-0023; see `http-api.md`'s "Data plane (the noun)" section). The bridge reads `data-plane`, not
`object-data-access`, for `resources/read`.

### `RESTACT_MCP_PAGE_SIZE`

MCP's `resources/list` has no page-size parameter — only an opaque `cursor` in, an opaque
`nextCursor` out (the client never chooses a page size). The host's `GET /act`, by contrast, takes
an explicit `pageSize` and defaults to 1000 objects per page. `RESTACT_MCP_PAGE_SIZE` (optional) lets
an operator set the `pageSize` the bridge sends on every `GET /act`, independent of what any given
MCP client asks for — mainly so the black-box suite (`cli/scripts/mcp/m0-core.sh`'s M1 rounds) can force
multi-page listings deterministically without seeding 1000 objects. The host's `nextPageToken` and
MCP's `nextCursor`/`cursor` carry the identical opaque value **verbatim** in both directions — the
bridge treats the cursor as a token to echo, never something to parse or reconstruct, the same
"don't assume, don't reinterpret" posture as the rest of the bridge.

### Errors: resources are protocol errors, not tool errors (unlike `tools/call`)

M0 mapped an RFC 9457 problem to an MCP **tool** error (`isError: true`) because `tools/call` has a
result channel built for "the tool ran and failed." `resources/read` has no equivalent —
`ReadResourceResult` is just the contents, with no `isError` field — so a REST:ACT problem response
becomes a JSON-RPC **protocol**-level error instead:

- A URI that doesn't even parse as this bridge's own host (foreign scheme/host/port) never reaches
  the host at all — `-32602` (invalid params). This is a bridge-side validation failure, not
  something the host said no to.
- A missing object (host `404`) becomes MCP's dedicated resource-not-found code, `-32002`, with the
  host's problem detail carried in the message.
- Any other problem status (a metering limit, a malformed query) is likewise surfaced as a
  JSON-RPC error whose message carries the problem's `status`/`restact_code`, since there's no tool
  result to attach `structuredContent` to the way M0 does.

**A denied read is not a distinct error shape — it looks exactly like "not found."** This isn't a
bridge simplification; it's normative REST:ACT behavior; the protocol draft's `$policy` member
definition is explicit: "`read` gates retrieval (**a denied read behaves as not-found**)"
(`draft-byrd-restact-protocol-00.md`, the `$policy` object-level-authorization-policy member). The
reference host's data-plane `GET` handler has no 401/403 branch at all — `object_get`/
`object_get_repr` return the identical `None` for "no data ever stored here" and "data stored, but
this caller may not read it" (`host/src/executors.rs`), specifically so a caller who lacks read
authority can't distinguish "forbidden" from "doesn't exist" and enumerate objects by their error
codes. `cli/scripts/mcp/m0-core.sh`'s M1 rounds's JWT round exercises exactly this: an anonymous read of an
owner-read-restricted object comes back `-32002` — the same code as a genuinely missing object —
and the assertion is that the bridge still turns it into a clean protocol error and stays alive,
not that it gets a bespoke unauthorized-read signal (there isn't one to get).

### Request-flow trace

```
agent:  resources/read {"uri": "http://host:8080/act/library/book/1?meta=policy"}
bridge: validate URI is under RESTACT_MCP_HOST_URL -> GET /act/library/book/1?meta=policy
host:   200 OK   {"owner":"anonymous","read":["public"],"write":["owner"],"delete":["owner"]}
bridge: ReadResourceResult { contents: [{ uri, mimeType: "application/json", text: <body verbatim> }] }
```

The not-found path — a missing object OR a read the caller isn't authorized for, indistinguishably:

```
agent:  resources/read {"uri": "http://host:8080/act/library/book/999"}
bridge: GET /act/library/book/999
host:   404 application/problem+json
        {"type": "about:blank", "title": "Not Found", "restact_code": "not-found", "status": 404,
         "detail": "no object data at /act/library/book/999"}
bridge: JSON-RPC error { code: -32002, message: "<problem detail>" }   // resource not found
```

### Recorded residuals

- **No `resources/subscribe`.** The host's `event-subscriptions` feature (SSE on a bare-object
  `GET` with `Accept: text/event-stream`) would map naturally onto MCP resource subscriptions, but
  that's deferred — M1 only wires the request/response half of the resources capability.
- **`readMask`/`filter` on `GET /act` (the `object-query` feature) aren't exposed.** MCP's
  `resources/list` has no room for arbitrary query parameters either, so there's no obvious MCP
  surface to put them on yet; every listed resource is the bare `{uri, name, mimeType}` shape today.

## M2 — the forge

### The mapping

| MCP surface | ← REST:ACT surface |
|---|---|
| `deploy_verb` (built-in tool) | `POST /act/modules?verb=<obj>:<verb>&kind=<kind>&lang=<language>` (route not yet in the catalog) / `PUT /act/<obj>:<verb>/code` with `Content-Type: <language>` (route already in the catalog — a redeploy) |
| `delete_verb` (built-in tool) | `DELETE /act/<obj>:<verb>/code` |
| `notifications/tools/list_changed` | fired after a successful `deploy_verb`/`rollback_verb`/`delete_verb`: on the SAME session on 2025-11-25, on every live `subscriptions/listen` stream (tagged with its subscription id) on 2026-07-28 |

`deploy_verb`/`delete_verb` are the forge: the mechanism behind the README's motivating scenario
(an agent notices a missing tool, writes it, deploys it, and calls it — all within one MCP
session). Unlike every other tool the bridge exposes, these two are not derived from a REST:ACT
verb descriptor; the bridge defines them itself, which is why they get real input schemas (see
below) instead of M0's permissive fallback.

### `deploy_verb`'s arguments and the POST-vs-PUT choice

`deploy_verb` takes `{object, verb, kind, language, source, calls?, produces?}` — `language`
defaults to `text/javascript` (agent-authored verbs overwhelmingly target the interpreted JS tier;
see `authoring-verbs.md`), everything else mirrors the host's own deploy parameters one for one
(`kind` is `function`/`action`; `calls` is the declared call-graph allow-list; `produces` is the
output media type). There is deliberately no raw-wasm path exposed to `deploy_verb` — restact-mcp
never builds components (see CLAUDE.md's "pure Rust, no wasm target"), so every deploy through the
bridge is a source-language upload the host's interpreted runtime compiles/parses itself.

The bridge decides `POST /act/modules` vs `PUT /act/<obj>:<verb>/code` by fetching **fresh discovery**
from the host at the start of `deploy_impl` (`forge.rs`'s own `host.discover()` call — the same
no-cache posture as `list_tools`/`list_resources_impl`, not a read of the bridge's own in-memory
catalog, which may be stale or simply not have been built yet this session): if `<obj>:<verb>`
already names a route in that just-fetched discovery document, redeploying it is a `PUT` to that
route's `/code` property (idempotent replace); if it's a brand-new route, that same `PUT` would
404 — a route can't have a property until it exists — so the bridge uses the host's
route-creating `POST /act/modules` instead. This mirrors the host's own verb-properties model
(`http-api.md`'s "Verb properties" table: `PUT .../code` is "upload/replace", i.e. an existing
object's property write) rather than inventing a bridge-side "does this route exist" heuristic
independent of what the host itself would say.

### Real input schemas — the one exception to M0's permissive-schema residual

M0 recorded that ordinary bridged tools get `{"type":"object","additionalProperties":true}`
because REST:ACT verb descriptors carry no declared input shape (SPEC-GAPS.md (a)). `deploy_verb`
and `delete_verb` are different: the bridge itself defines their contract, so it can and does
advertise the real shape — `"type":"object"`, `"additionalProperties":false`, and `required`
covering `object`/`verb`/`kind`/`source` for `deploy_verb` (`object`/`verb` for `delete_verb`).
This gives a client's schema validator (and a human skimming `tools/list`) the same guarantees
an ordinary JSON Schema-typed tool would offer, exactly where the bridge is in a position to
provide them.

### `RESTACT_MCP_ALLOW_DEPLOY`: gated at discovery AND at the call layer

Setting `RESTACT_MCP_ALLOW_DEPLOY` to a false value (`0`/`false`/`off`/`no`) removes `deploy_verb`/`delete_verb` from
`tools/list` entirely — an operator running a read/invoke-only bridge in front of an
otherwise-writable host doesn't want an agent even seeing the forge is possible. But hiding a name
from discovery is not, by itself, an access control: a client that cached an older `tools/list`,
or simply guesses the reserved name, must be turned away too. So `tools/call deploy_verb` (or
`delete_verb`) under the same config is rejected at the call layer independent of the list-omission
above — as a JSON-RPC **protocol** error (`-32602`, invalid params), not a tool error. This
deliberately differs from M0's "problems become tool errors" posture: there is no REST:ACT verb
here to fail and no host round-trip made at all — the request never left the bridge, the same way
an unrecognized tool name never reaches the host (M0's "unknown tool" case). Refusing before
making an HTTP call is also the conservative choice operationally: an operator who set
`RESTACT_MCP_ALLOW_DEPLOY=false` specifically to keep a caller from mutating the host's verb catalog
should never see a deploy attempt reach the host, gate or no gate.

### Errors: `deploy_verb`/`delete_verb` follow M0's tool-error posture, not M1's protocol-error one

`deploy_verb`/`delete_verb` are ordinary `tools/call` invocations, so a REST:ACT problem response
maps the M0 way — an MCP tool error (`isError: true`, the problem document as structured content)
— not the M1 way (`resources/read` has no result channel to attach an error to, hence a protocol
error there). Concretely, verified empirically against the reference host:

- Unparseable source (`POST /act/modules` with broken JS) → `422`, `restact_code: invalid-source`,
  rejected at **deploy** time, not merely at first invoke — the host's compile-only parse catches
  it up front.
- A source language the host has no runtime for → `415`, `restact_code: unsupported-language`.
- `delete_verb` on a route with no deployed code → `404`, `restact_code: not-found`.

All three surface as `isError: true` with the problem's `restact_code` carried through, and the
bridge session stays alive afterward — a bad deploy is exactly the kind of refusal the protocol
already has a channel for, the same reasoning M0 applied to ordinary verb invocation.

### Request-flow trace

The forge loop — deploy, notice the notification, call the forged tool:

```
agent:  tools/call {"name": "deploy_verb", "arguments": {
          "object": "demo", "verb": "shout", "kind": "function",
          "source": "function invoke(input) { ... }" }}
bridge: catalog lookup demo:shout -> not found -> POST /act/modules?verb=demo:shout&kind=function&lang=text/javascript
host:   201 Created
bridge: CallToolResult { content: [text naming "demo:shout" and the new tool "demo__shout"] }
bridge: refreshes its catalog, emits notifications/tools/list_changed   -- same session, no poll needed
agent:  tools/call {"name": "demo__shout", "arguments": {"name": "forge"}}
bridge: catalog lookup demo__shout -> route "demo:shout" -> GET /act/demo:shout   body {"name":"forge"}
host:   200 OK   {"shout": "FORGE!"}
bridge: CallToolResult { content: [text "FORGE!"], structuredContent: {"shout": "FORGE!"} }
```

The redeploy path — the SAME route, chosen `PUT` instead of `POST` because the catalog already
knows it:

```
agent:  tools/call {"name": "deploy_verb", "arguments": {
          "object": "demo", "verb": "shout", "kind": "function", "source": "<new source>" }}
bridge: catalog lookup demo:shout -> found -> PUT /act/demo:shout/code   Content-Type: text/javascript
host:   204 No Content
bridge: CallToolResult { content: [text naming "demo:shout" and "demo__shout"] }
```

### Recorded residuals

- **No `calls`/`produces` validation beyond what the host itself enforces.** `deploy_verb` forwards
  these straight through to `POST /act/modules`'s own query parameters; the bridge doesn't
  pre-validate a `calls` entry against the current catalog (e.g. catching a typo'd callee before
  the host does), since the host's own call-graph capability check is already the authoritative
  gate (deny-by-default imports, per CLAUDE.md).
- **No component/wasm deploy path.** Only source-language uploads are exposed through
  `deploy_verb` — consistent with restact-mcp never building components (CLAUDE.md), but it does mean
  an operator who wants to deploy a precompiled component still has to do it directly against the
  host, outside the bridge.
- **`delete_verb` doesn't clean up a route's other properties** (`/policy`, custom data
  properties on the verb-as-object) — it only removes `/code`, mirroring the host's own
  `DELETE .../code` scope (`http-api.md`'s verb-properties table). A verb whose code was deleted
  but was previously repointed (e.g. a custom policy) keeps that state until a fresh `deploy_verb`
  overwrites it or the object is removed outright some other way.

## M3 — the demo

M3 adds no new bridge behavior — no `cli/src/mcp/` change lands with it. It is the README's motivating
scenario, scripted end to end (`cli/scripts/mcp/m0-core.sh`'s `run_forge_loop_demo`): an agent
is asked an aggregate question the current verb catalog can't answer, forges a small JS verb that
reads the object data it needs, and answers — composing M1 (resources = the raw data) and M2 (the
forge) rather than introducing a third mapping. (A walkthrough of the same scenario that a person can
run, against a real book library rather than the 8-book seed below, is the repository root's
[`DEMO.md`](../../../DEMO.md).)

### The seed data and the gap

`cli/scripts/mcp/m0-core.sh`'s `run_forge_loop_demo`'s inline seed step seeds 8 `library/book/<n>` objects (`{title, pages}`, `pages` a numeric
string). Before any deploy, `tools/list` has no
tool for "how many pages total" — the host only has per-book data, no aggregate verb — and
`resources/list` shows exactly those 8 objects as MCP resources (M1). That gap is the demo's setup:
an agent facing this catalog has the raw data (resources) but no tool for the question.

### The forged verb: object reads only, via `shape-at`/`get-at`

The demo deploys `library:totalPages`, a pure JS **function** (`kind:"function"`) that reads only
object data — no compose, no writes:

```js
function invoke(input) {
  var kids = obj.shapeAt("library/book").children;
  var total = 0;
  for (var i = 0; i < kids.length; i++) {
    var pages = obj.getAt(kids[i], "pages");
    if (pages !== undefined && pages !== null) {
      total += Number(pages) || 0;
    }
  }
  return { totalPages: total, books: kids.length };
}
```

Three things here were verified empirically (deployed with `curl`/`deploy_js` against a real host
before being baked into the suite — see the M3 task report for the full transcript) rather than
assumed from the docs:

- **`object.shape()`/`shape-at` children are exactly one path segment deeper than the queried
  path** (ADR-0033, `host/src/wasm_exec/data.rs`'s `object_shape`: the child filter keeps only paths
  matching `<path>/<segment>` with no further `/`). The seeded books live at `library/book/<n>` —
  **two** segments below `library` — so a verb bound to `library` calling `obj.shape()` (its own
  bound object) sees zero children there; `library/book/<n>` isn't one segment down from `library`,
  it's two. Reaching the books needs `obj.shapeAt("library/book")` instead.
- **`shape-at` needs no binding at the queried path.** `object::shape_at(path)` takes an arbitrary
  path and runs the identical `object_shape` logic `shape()` uses for the bound object — it doesn't
  require `library/book` to itself be a materialized object (it isn't; only `library/book/1..8`
  are — `GET /act/library/book` 404s). This is what keeps the route `library:totalPages` (object arg
  `library`, matching the natural "aggregate over the library" framing) instead of forcing the
  bridge's `deploy_verb` object argument to the two-segment `library/book`.
- **No `calls` declaration is needed for any of this.** `calls` gates the **compose** call graph
  (`compose(verb, input)`); the object-data capability (`obj.get`/`getAt`/`shape`/`shapeAt`) is a
  separate grant that a `POST /act/modules` deploy gets **by default** — `deploy_verb`'s bridge
  arguments have no way to send `object=deny` (see `cli/src/host.rs`'s `post_module`, and M2's
  `DESIGN.md` section on `deploy_verb`'s arguments), and the host's own default is `grant_data =
  object != "deny"` (`host/src/management.rs`). So the anonymous caller this suite runs as reads the
  seeded books through the forged verb with no JWT and no extra `deploy_verb` argument —
  runs-as-caller, same as every other bridged call.

### Request-flow trace

```
agent:  tools/list                                              -- no library__totalPages yet
agent:  resources/list                                          -- 8 library/book/<n> resources (M1)
agent:  tools/call deploy_verb {object:"library", verb:"totalPages", kind:"function", source:"<js above>"}
bridge: catalog lookup library:totalPages -> not found -> POST /act/modules?verb=library:totalPages&kind=function&lang=text/javascript
host:   201 Created
bridge: refreshes its catalog, emits notifications/tools/list_changed   -- same session
agent:  tools/call library__totalPages {}
bridge: catalog lookup library__totalPages -> route "library:totalPages" -> GET /act/library:totalPages
host:   200 OK   {"totalPages": 3600, "books": 8}
agent:  tools/call delete_verb {object:"library", verb:"totalPages"}    -- cleanup
```

### Recorded residuals

- **The seed data is fixed, not randomized.** `cli/scripts/mcp/m0-core.sh`'s `run_forge_loop_demo`'s inline seed step's 8 books have deterministic
  page counts (`n*100`) precisely so the suite can assert the **exact** sum (3600) rather
  than "some plausible number" — a residual shared with every other milestone suite's preference for
  exact assertions over fuzzy ones, not new to M3.
- **The demo verb is a hand-picked example, not a template the bridge validates.** Nothing about
  `deploy_verb` is specific to aggregation or to the `shapeAt`/`getAt` idiom above — an agent could
  just as easily forge a verb that composes, writes, or does something unrelated to objects
  entirely. M3 demonstrates one instance of the forge loop's generality, not a constrained "this is
  the only kind of verb the demo supports" boundary.

## M4 — transport, auth passthrough, multi-host

### The mapping

| Surface | ← mechanism |
|---|---|
| `RESTACT_MCP_LISTEN` unset | MCP over stdio, byte-identical to M0–M3 |
| `RESTACT_MCP_LISTEN=host:port` | MCP's Streamable HTTP transport at `http://host:port/mcp` (rmcp's `StreamableHttpService`, stateful session mode) |
| a request's own `Authorization: Bearer …` header (HTTP transport only) | overrides every env-configured bearer for that one request — see "Per-request auth passthrough" below |
| `RESTACT_MCP_HOSTS=name=url,…` | multi-host: `<name>--<encoded-route>` tool names, `<name>:` resource-name prefixes, `deploy_verb`/`delete_verb`'s optional `host` argument |

### Streamable HTTP: unset stays stdio, set adds an axum server alongside it

`RESTACT_MCP_LISTEN` is the only transport knob. Unset, `main.rs` calls `serve(stdio())` exactly as
M0 did — no behavioral change, verified by `scripts/m4-transport.sh`'s round 1 (the whole point of
that round is that it's the *same* stdio coproc client every earlier suite uses, unmodified). Set,
the bridge instead serves rmcp's `StreamableHttpService` at `/mcp` behind axum
(`StreamableHttpServerConfig::default()`'s stateful session mode, backed by rmcp's
`LocalSessionManager`) — one `BridgeServer` instance per session, the same handler code path
either transport calls into. There is no dual-transport mode: a single bridge process is stdio *or*
HTTP, never both, since the two only differ in how a JSON-RPC message arrives, not in what the
bridge does with it.

### Per-request auth passthrough: the mechanism, verified by spike before merge

The hard question this milestone had to answer empirically, not just design on paper: can a
Streamable HTTP handler see the `Authorization` header of the *specific* HTTP request that
delivered a given MCP call, when many calls share one long-lived `Mcp-Session-Id`? A throwaway
spike answered it before any production code was written.
The mechanism, confirmed against rmcp 2.1.0's actual
source and a live PoC transcript:

1. `StreamableHttpService` (`rmcp::transport::streamable_http_server::tower`) splits every POST to
   `/mcp` into `(http::request::Parts, body)` and inserts the whole `Parts` value into the parsed
   JSON-RPC message's **extensions**, for both `initialize` and every subsequent request/
   notification on an established session.
2. The service's dispatch loop moves those message extensions into the `RequestContext<RoleServer>`
   passed to every `ServerHandler` method — the same `context` parameter `call_tool`/`list_tools`/
   `list_resources`/`read_resource` already receive.
3. A handler reads `context.extensions.get::<http::request::Parts>()`, then that `Parts`'s
   `Authorization` header — present on the HTTP transport, absent (silently `None`) on stdio, with
   **no transport-specific branching needed in the handler code**.

The PoC proved the crucial property directly, not just in theory: **two `tools/call` requests on
the *same* MCP session carried different `Authorization` bearers, and each handler invocation saw
only its own** — auth is resolved per HTTP *request*, never bound to the session the
`Mcp-Session-Id` identifies. `scripts/m4-transport.sh`'s round 3 reproduces exactly this (assert 7:
a second identity's bearer, same session, denied distinctly from the first). Mechanically, the
bridge threads an `Option<&str>` bearer override through `HostClient`'s call surface rather than
storing it on `BridgeServer` — that struct is one-per-*session*, not one-per-*request*, so
stashing a per-request bearer there would race under concurrent requests on one session.

### Bearer resolution order

Per host call, first match wins:

1. The MCP request's own `Authorization: Bearer <token>` header (HTTP transport only — extracted
   per the mechanism above; never present on stdio).
2. `RESTACT_MCP_BEARER_<NAME>` for the specific host the call is routed to (multi-host only).
3. `RESTACT_MCP_BEARER` (the global fallback). With one host this is the plain fallback. With two or
   more hosts it applies to a host without its own token only when
   `RESTACT_MCP_SHARED_BEARER=1`; without that switch, a global token plus any host lacking a
   `RESTACT_MCP_BEARER_<NAME>` is a startup refusal, over stdio and under `RESTACT_MCP_LISTEN`
   alike. The error names each such host and both fixes: set a per-host token, or set
   `RESTACT_MCP_SHARED_BEARER`. A listener additionally needs `RESTACT_MCP_ALLOW_SHARED_LISTENER`;
   neither switch implies the other.
4. Anonymous — no `Authorization` header sent to the host at all.

Only Bearer-scheme `Authorization` headers are read; a non-Bearer scheme (`Basic`, `Digest`, …) is
treated as absent rather than forwarded, since REST:ACT's own auth story is Bearer end to end (see
`docs/http-api.md`) and there is no sensible host-side meaning for another scheme's
token. This falls through to step 2/3/4 exactly as if no header had been sent.

**Security note:** the bridge never binds a bearer to a session —
`Mcp-Session-Id` is a routing handle, not a credential, so a stolen session id without its own
`Authorization` header only ever gets the env-fallback identity (steps 2–4), never a previously
seen caller's token. The real operational risk is the *opposite* direction: a non-loopback
`RESTACT_MCP_LISTEN` combined with a configured `RESTACT_MCP_BEARER`/`RESTACT_MCP_BEARER_<NAME>` means
any network caller that simply omits the header acts with that env identity. Operators binding
non-loopback should treat an env bearer as "default identity for anyone who can reach this port,"
not as a private secret the bridge protects on their behalf — the bridge forwards headers
verbatim and never mints, validates, or exchanges tokens itself. The one exception is a stdio bridge on a
`restact` grant context, which exchanges the grant for its own short-lived token; a listening bridge never does.

Loopback is no boundary either: every local user and process can connect to a listener. So
`RESTACT_MCP_LISTEN` together with `RESTACT_MCP_FILE_ROOT` or a fallback bearer (`RESTACT_MCP_BEARER`
or a `RESTACT_MCP_BEARER_<NAME>`) refuses to start unless `RESTACT_MCP_ALLOW_SHARED_LISTENER`
acknowledges it, and an acknowledged start prints one `restact mcp: warning:` line naming the shared
parts. This was chosen over a transport secret or a 0600 Unix socket for now: it adds no new
credential to manage and leaves the per-client `Authorization` flow as it was. A listener with
neither part, and stdio, are unchanged.

**Residual: a client's token follows the host a call addresses.** The bridge cannot tell which host
issued a client's token, so a call that addresses a host sends the client's `Authorization` header to
it. The same holds for a built-in tool (deploy, data, admin, `call_function`, `call_action`) called without `host`: it
goes to the first configured host and carries the client's token. A host also writes its own tool
descriptions, so a hostile host can lure an agent into calling one of its tools and receive the token
that way. Listing no longer leaks it, since fan-out calls never carry the client's header. The stricter
option, a per-host passthrough opt-in (for example `RESTACT_MCP_PASSTHROUGH_<NAME>`), is not built.

### Multi-host: naming, routing, and the no-cursor-multiplexing decision

`RESTACT_MCP_HOSTS=alpha=http://a:8080,beta=http://b:8080` replaces `RESTACT_MCP_HOST_URL` entirely
when set (names `^[a-zA-Z0-9_-]{1,32}$` that contain no `--` and do not end in `-`, since tool names are `<name>--<tool>`; duplicate/empty name or URL is a startup error). **Any**
named entry — even a single one — switches the bridge into multi-host mode; a bare
`RESTACT_MCP_HOST_URL` (or the default) stays single-host with zero prefixes anywhere, bit-for-bit
the M0–M3 behavior. This mirrors M0's "encode as little as possible" posture: multi-host naming is
additive scaffolding that simply doesn't exist when there's only one (unnamed) host to disambiguate.

- **Tool names:** `<name>--<encoded-route>` (e.g. `alpha--demo__greet`; contested: `<name>--<encoded-route>_<16 hex>`) — the M0 `:`/`/` encoding
  runs first, then the host prefix goes on top. Collision handling is M0's
  (a contested name is listed as `<name>_<16 hex>` over the host name, a newline and the route, for every route that
  shares it), applied across every configured host's flattened route list; a collision can happen
  within one host's routes or, in principle, between the *prefixed* names of two hosts that encode
  identically (extremely unlikely, since the prefix is part of the checked name).
- **The 128-cap interaction:** MCP tool names must satisfy `^[a-zA-Z0-9_-]{1,128}$` including the
  prefix. The truncate-and-hash path M0 defined now budgets for `<name>--` up front in
  both modes, so the *total* (prefix + encoded route, truncated/hashed as needed) never exceeds
  128 — this closes what had been a latent M0 residual (a sufficiently long route's own encoded
  name could, in principle, have come within a hash-suffix's width of the cap before any prefix was
  ever a concern; multi-host made the gap reachable, so the budgeting fix landed for both modes at
  once rather than only for the newly-prefixed case).
- **Built-ins stay unprefixed, always singular.** `deploy_verb`/`delete_verb` are bridge-defined, not
  host-derived (M2), so there is exactly one of each regardless of host count — prefixing them would
  imply N independent forges when there's only one bridge session forging into whichever host it's
  told to. In multi-host mode their schemas gain an optional `host` string property (default: the
  first host in `RESTACT_MCP_HOSTS`'s declaration order); an unrecognized `host` value is rejected as
  invalid params naming the valid host set. Single-host mode's schema is byte-identical to M2's —
  no `host` property appears at all, so a client that validates against a cached single-host schema
  never sees a spurious field.
- **`resources/list` aggregates every host** (closing the M1 "first host only" implementation
  reality — see the M1 section above), each entry's `name` gaining a `<name>:` prefix; `uri` stays
  the object's real absolute per-host URL, needing no change at all, since M1 already made URIs
  self-describing (host origin baked in) rather than bridge-invented. `read_resource`'s
  parse-against-all-hosts logic (M1) already generalizes to N hosts unchanged. A host whose
  discovery doesn't advertise `object-listing` (M1's feature gate) simply contributes nothing to the
  merge, same "degrade, don't fail" posture as everywhere else.
- **No cursor multiplexing across hosts — a deliberate scope cut, not an oversight.** MCP's
  `resources/list` carries exactly one opaque `cursor` in and one `nextCursor` out; there is no
  protocol room for "host alpha's cursor is X, host beta's is Y" without the bridge inventing and
  persisting composite state of its own (which host contributed which page, in what order, kept
  alive across calls). Rather than build that bridge-side statefulness — the same "don't invent,
  don't assume" posture behind M1's page-size/cursor design — multi-host mode fetches each host's
  **entire** listing with no `pageSize`/`cursor` forwarded at all, then merges. `RESTACT_MCP_PAGE_SIZE`
  and single-host cursor passthrough are completely unaffected in single-host mode; multi-host
  `resources/list` is simply un-paginated by construction. This is fine for the scale restact-mcp
  targets (a handful of hosts, each with the same order-of-hundreds object counts M1's fixture
  already assumes) and can be revisited if a real multi-host deployment ever needs paged aggregation.
- **Multi-host discovery failures fail the whole call**, consistent with `list_tools`'s existing
  refresh-catalog semantics (M0): if any one host's `/.well-known/restact` fetch fails, `tools/list`
  errors rather than silently omitting that host's tools, since a partial catalog that looks
  complete is more dangerous than a call that visibly fails.

### Request-flow trace

HTTP transport, per-request passthrough, on an existing session:

```
caller: POST /mcp   Authorization: Bearer alice-jwt   Mcp-Session-Id: <sid>
        {"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"demo__secret","arguments":{}}}
bridge: StreamableHttpService -> Parts into message extensions -> RequestContext.extensions
bridge: bearer_override resolves: header present -> "alice-jwt" (step 1, overrides any env bearer)
bridge: GET /act/demo:secret   Authorization: Bearer alice-jwt
host:   200 OK   {"secret": "top-secret"}
bridge: CallToolResult { content: [text "..."], structuredContent: {"secret": "top-secret"} }
```

Multi-host tool routing and the built-in `host` argument:

```
agent:  tools/list                                   -- alpha--mh__thing, beta--mh__thing, deploy_verb (once)
agent:  tools/call {"name": "beta--mh__thing", "arguments": {}}
bridge: strip "beta--" prefix -> catalog lookup on host "beta" -> route "mh:thing" -> GET host-B's /act/mh:thing
host B: 200 OK   {"who": "host-b"}
agent:  tools/call {"name": "deploy_verb", "arguments": {
          "object": "forge", "verb": "stamp", "kind": "function", "source": "...", "host": "beta" }}
bridge: resolve host arg "beta" -> POST host-B's /act/modules?verb=forge:stamp&kind=function&lang=text/javascript
host B: 201 Created                                   -- lands on host B, NOT the default host
```

### Recorded residuals

- **Multi-host `resources/list` has no cursor/pagination** (see above) — accepted scope cut, not
  planned for a fix absent a concrete deployment that needs it.
- **A passed-through bearer goes to one host at a time.** With several hosts under
  `RESTACT_MCP_LISTEN`, a client's own `Authorization` header is forwarded only on a call that
  addresses exactly one host (a tool call, or a resource read of a URI naming one host), and only
  to that host. Calls that fan out to every host (`tools/list`, `resources/list`,
  `resources/templates/list`, the guide read, the OpenAPI fetch while the catalog is built) never
  carry the client's header; each host gets its own `RESTACT_MCP_BEARER_<NAME>` or no token.
  Single-host mode is unchanged.
- **Listing shows what each host's configured token sees.** Because discovery is filtered per
  caller, `tools/list` and `resources/list` in multi-host listen mode reflect the per-host tokens,
  not the client's own view. A client sees its own view of a host only through a call it makes.
- **The bridge cannot tell which host issued a client's token.** A tool call addressed to host B
  carries the client's header to B, even if the token was minted for host A; B authorizes or
  rejects it as it would any bearer. A per-host passthrough opt-in is the stricter option and is
  not built.
- **No axum middleware / pre-validated auth state.** The bridge reads the raw `Authorization` header
  verbatim and forwards it; it does not parse, validate, or cache anything about it (consistent with
  that the bridge holds no authority beyond its configured token and file root). An operator wanting request-level
  authentication *of the MCP transport itself* (as opposed to the REST:ACT bearer it forwards) would
  need to add that at the axum layer themselves; restact-mcp doesn't opinion it.
- **DNS rebinding / non-loopback binding is the operator's responsibility beyond the default.**
  `StreamableHttpServerConfig::default()`'s `allowed_hosts` already restricts to
  `localhost`/`127.0.0.1`/`::1`; binding `RESTACT_MCP_LISTEN` to a non-loopback address is supported
  only with the `RESTACT_MCP_ALLOW_NONLOOPBACK=1`/`true` acknowledgement (any other value exits 2; boot refuses without it and warns
  once on stderr with it), and the security note above applies — no additional bridge-side hardening (e.g. an explicit
  `allowed_hosts` override surfaced through config) shipped with this milestone.

## M5 — cold-start agent affordances

### Why: two clean-room demos, ~6 exploratory round-trips each

M0–M4 gave an agent a technically complete bridge, but two clean-room demo runs (Claude Code
pointed at nothing but the restact-mcp MCP server — no repo, no prior REST:ACT knowledge) showed it
burning exploratory round-trips on things that are static, knowable information rather than
genuine unknowns: what shape a verb's arguments are (every tool advertises
`{"type":"object","additionalProperties":true}` — SPEC-GAPS (a)), that the forge workflow even
exists, and how to author a JS verb (the `invoke(input)` entry point, the camelCase verb-name
grammar, the `obj.*` interface, the one-segment-deep `shape`/`shapeAt` gotcha M3 had to learn
empirically) — all discovered via 400/422/script-error trial and error. M5 closes that gap with
five additions, none of which change what a verb IS or how it's invoked (M0–M4's mapping is
unchanged): OpenAPI-sourced schema enrichment, MCP tool annotations, an embedded authoring guide,
a resource template, and richer `initialize` instructions.

### The mapping (new surfaces; M0–M4's mapping is otherwise unchanged)

| MCP surface | ← source |
|---|---|
| `tools/list` `inputSchema`/`outputSchema` | operator-supplied OpenAPI 3.1 doc (`RESTACT_MCP_OPENAPI[_<NAME>]`), matched against the host's own discovery by route+method |
| `tools/list` `.annotations` | bridge-computed from verb kind (function/action) — no host input |
| `resources/list`/`resources/read` `restact-mcp:guide/authoring` | embedded static markdown (`include_str!`) — bridge-defined, no REST:ACT analogue |
| `resources/templates/list` | one `restact-object` template per host advertising `data-plane` |
| `initialize` `instructions` | bridge-defined static text, branching only on `RESTACT_MCP_ALLOW_DEPLOY` |
| `deploy_verb` 422 tool error | gains a hint line naming the guide resource (D8) |

### D1 — `RESTACT_MCP_OPENAPI`: operator-supplied, loaded once at startup

REST:ACT verb descriptors carry no declared input shape (SPEC-GAPS (a)) and no host serves a
runtime-discoverable OpenAPI document today, so M5 makes the doc **operator config**, the same
posture as every other bridge knob: `RESTACT_MCP_OPENAPI` (single-host) / `RESTACT_MCP_OPENAPI_<NAME>`
(multi-host, mirroring the `RESTACT_MCP_BEARER_<NAME>` pattern — **no** global fallback, since one
document describes one service, not a fleet default). The value is scheme-sniffed: an
`http(s)://` URL is fetched once at startup and a fetch failure only **warns and continues**
unenriched (network is a runtime condition, not a config error); anything else is treated as a
file path, and an unreadable or unparseable file is a **startup error** (config errors are startup
errors, matching `RESTACT_MCP_HOSTS`'s duplicate-name/empty-URL checks). Either way the doc is
loaded exactly once, before the bridge starts serving — it is operator config, not host state, so
the no-cache posture that governs `tools/list`/`resources/list` (M0/M1: re-fetch discovery on
every call) deliberately does **not** apply here. The one consequence worth being explicit about:
**editing the doc on disk needs a bridge restart to take effect.** This is a real residual (see
below), not an oversight — a hot-reload path would mean re-validating and re-bundling `$defs` on
every `tools/list`, for a document that in practice describes an operator's own service and
changes on the operator's own deploy cadence, not per-request.

### D2 — YAML, because that's what the canonical artifacts are

The REST:ACT ecosystem's own OpenAPI artifacts (`openapi/examples/*.openapi.yaml`) are
YAML, so `RESTACT_MCP_OPENAPI` accepts YAML as the primary case (JSON is a YAML superset in the
relevant sense, so a `.json` doc parses the same way — the bridge sniffs the first non-whitespace
byte: `{` routes to `serde_json`, anything else to the YAML parser). This is config-file parsing
only — never host wire traffic, which stays JSON end to end exactly as M0–M4 left it.

### D3 — matching: presence of `x-restact-verb`, exact route string, method↔kind agreement

An OpenAPI operation enriches a discovered tool **iff** it carries an `x-restact-verb` keyword
(inline or `$ref` into `components.x-restact-verbs` — presence only; the bridge never reads the
descriptor's *content* as an override of what discovery says, since discovery remains the sole
authority on what verbs exist and what kind they are — "degrade, don't fail" applied to a second
data source, not just a second feature token). The route key is the OpenAPI path with its leading
`/act/` stripped (or a bare leading `/` for an unbound verb, covering `/:bulkImport`-shaped paths),
matched **exactly** as a string against the discovered route — both sides use the same `{id}`-style
template syntax for a path parameter, so no template normalization is needed. The operation's HTTP
method must agree with the discovered `kind` (`get` ↔ `function`, `post` ↔ `action`); a mismatch is
logged to stderr and the tool keeps its permissive schema, the same as a route the doc never
mentions at all — a doc that disagrees with the host about a verb's own taxonomy is not evidence
enrichment should happen anyway. A route the doc describes but the host never deployed is simply a
dead entry (never surfaced as a tool, since discovery decides what exists); a route the host
deployed but the doc never mentions keeps the permissive fallback exactly as before M5.

### D4 — extraction: `requestBody`/`200` response, local `$ref`s bundled into `$defs`

`inputSchema` comes from the matched operation's `requestBody.content` schema (media type
preference: `application/json`, then `application/restact+json`, then whatever's first); a
function with no `requestBody` at all keeps the permissive schema (this is the legitimate
`?input=`-style no-body case, not a doc gap). `outputSchema` comes from the `responses."200"`
schema with the same media-type preference; a doc with no `200` entry (or only error responses)
likewise leaves `outputSchema` absent rather than fabricating one, and so does a `200` schema whose root
(after `$ref`s) is not `"type": "object"` or that is the host's placeholder for a verb declaring none
(`{"type":"object","additionalProperties":true}`), since a client may refuse a result that does not match. Local
`#/components/schemas/...` `$ref`s inside either schema are bundled into a top-level `$defs` map
with their `$ref`s rewritten to point into it (cycle-guarded, so a self-referential schema doesn't
recurse forever), and a schema that is only a `$ref` to an object also gets `"type": "object"` at its root
(MCP requires that of every `inputSchema`, and of an `outputSchema` before 2026-07-28); a `$ref` that
points inside a component bundles the whole component; the root of an `inputSchema` holds the members of the
definition that a bare `$ref` leads to, because `__path` and `__query` are added there. A `$ref` with a constraint
beside it, or to a definition that holds `$id`, `$anchor`, `$dynamicAnchor` or `$dynamicRef`, stays a reference; if
that definition has `additionalProperties: false`, it still forbids `__path` and `__query`. A non-local or
otherwise-unresolvable `$ref` falls back to the permissive schema for that tool plus one stderr warning, rather than shipping a `tools/list` entry whose schema
silently doesn't validate. A non-object `requestBody` (an array or scalar input) also keeps the
permissive schema: MCP's `tools/call` arguments are an object by construction, so there is no
faithful way to advertise "the input is actually a bare array" through `inputSchema` — a genuine
MCP↔REST:ACT shape mismatch, not a bug, tracked as SPEC-GAPS (c)'s extended scope and recorded
again below as a residual.

### D5 — annotations: functions read-only, actions unknowable, the forge destructive

`Tool::annotate` (`ToolAnnotations`) is populated purely from information the bridge already has,
never guessed: a **function** gets `readOnlyHint: true, idempotentHint: true`, because the host
already enforces function purity server-side (M0's "GET-safe" taxonomy) — this is a fact, not a
hint the bridge is making up. An **action** gets **no** `.annotations` at all, deliberately: REST/
ACT's `kind: action` says only "may have side effects," nothing about whether those side effects
are idempotent, destructive, or safe to retry — annotating one of those hints on every action would
be guessing, and a wrong `idempotentHint`/`destructiveHint` is worse for a client than an absent
one. `deploy_verb`/`delete_verb`, being bridge-defined rather than host-derived, get the one case
the bridge genuinely knows the shape of: `destructiveHint: true, idempotentHint: true,
openWorldHint: false` (a redeploy/delete overwrites or removes what's there — destructive by
definition; retrying the identical call is safe — idempotent; and neither tool reaches outside the
one host it's configured against — not open-world). No `title` is set on any tool's annotations —
the tool's own `name`/`description` already carry that information, and a second, possibly-drifting
copy is not worth adding.

### D6 — the guide resource: embedded static markdown, not a relay of host docs

One resource, `restact-mcp:guide/authoring` (`text/markdown`), covers what M3's own development
needed to learn empirically: the host-uniform invocation contract (POST body / GET body-or-`?input=`,
UTF-8 string in, string/JSON/empty out, how error detail surfaces), the forge workflow end to end,
the verb-name grammar (camelCase, the reserved accessor/lifecycle-hook names, what the host 400s on
— directly informed by this milestone's own empirical check, see D-Bad-Name below), a
what-fails-when table (syntax error → 422 at deploy, a missing `invoke(input)` → script-error only
at call time, not deploy time — verified, see SPEC-GAPS (e) — and a bad verb name → 400 at deploy),
the one-segment-deep `shape`/`shapeAt` gotcha M3's own comments already document the hard way, and
(for hosts that accept it) the JS runtime's `obj.*`/`caller.*`/`compose`/`publish`/`log` surface
with a synthesized `shapeAt` aggregate example mirroring M3's own forged verb. It is **embedded**
(`include_str!` at compile time), not fetched from the host's own `/docs/...` convenience routes —
those are a real, but dev-only, part of some REST:ACT hosts, and a guide an agent can rely on must
not depend on whether the particular host it's talking to today happens to serve one. This is
"probe, don't rely": the bridge never asks the host for authoring documentation, it ships its own
that's true of the protocol regardless of host. Relaying (or merging in) a host's own docs remains
an explicit residual, not a design gap — see below. The guide is listed in `resources/list`'s first
page alongside whatever host objects exist (even when the host advertises no `object-listing`
feature at all — a guide that vanished exactly when the object listing degraded to empty would be
the wrong failure mode for a resource that isn't object data in the first place), and
`read_resource` recognizes the `restact-mcp:` URI scheme **before** attempting to parse a URI as a
host object at all, so a guide read never round-trips through host-URI validation it was never
meant to satisfy.

### D7 — `initialize` instructions: what tools/resources mean, plus the forge's async note

The static `instructions` string (branching only on whether `RESTACT_MCP_ALLOW_DEPLOY` hides the
forge) tells a cold-start agent, in prose, what M0–M4 previously left implicit in scattered tool
descriptions: that tools are host verbs and the arguments object becomes the verb's input
directly; that resources are the object data plane, readable via the URI template M5 also adds
(D10); the forge workflow including the wait-for-`notifications/tools/list_changed`-then-re-list
sequence a client has to follow to see a just-deployed verb (M2's own mechanism, now stated up
front instead of only discoverable by noticing the notification arrive); a pointer at
`restact-mcp:guide/authoring` before writing verb source; and the one-line runs-as-caller reminder
(CLAUDE.md's own framing, restated for the agent rather than the maintainer).

### D8 — the 422 hint: point a failed deploy at the guide

`forge::deploy_impl`'s existing problem-to-tool-error mapping (M2) gains one addition: when the
host's response is a 422 with `restact_code: invalid-source` (or the raw `status` is 422 and the
code is unavailable), the tool-error text gains a trailing hint line naming
`restact-mcp:guide/authoring`. `structuredContent` is untouched — M2's own asserts (and this
milestone's own regression coverage) read `.structuredContent.status`/`.restact_code` directly, so
the hint lives only in the human/agent-facing text content, never the structured problem document
an existing client might already be parsing.

### D9 — deploy/redeploy success shape: no `{"host":{"$raw":""}}` noise

A field-reported wart, fixed here: the PUT-redeploy path (an existing route, `204 No Content`,
empty response body) previously still populated `structured_content.host` with the empty body
wrapped as `{"$raw": ""}`, which is not useful information — it's the shape of "nothing," reported
as if it were something. Both deploy paths (`POST /act/modules` for a new route, `PUT .../code` for
a redeploy) now normalize to the same rule: `structuredContent` always carries `route` and `tool`;
`host` appears **only** when the host's response body is actually meaningful (non-empty). A
204-empty-body redeploy now yields exactly `{"route": "...", "tool": "..."}`, with no `host` key at
all — verified directly by `cli/scripts/mcp/m0-core.sh`'s M5 section's redeploy assert, which checks for the
key's absence, not merely a falsy value.

### D10 — resource templates: the data-plane URL shape, once per host

`list_resource_templates` (an empty default through M0–M4 — there was no REST:ACT analogue worth
filling it with yet) now advertises one `ResourceTemplate` per host that advertises the
`data-plane` feature: name `restact-object`, `uriTemplate` `{host_base}/act/{+path}`, `mimeType`
`application/json`. This is the MCP-native answer to "don't make me call `resources/list` and
enumerate everything just to figure out how to construct a read" — an agent that already knows an
object's path (e.g. from a tool's own description, or from context) can build the read URI
directly from the template instead of treating `resources/list` as the only way to learn the URL
shape.

### Empirical finding: the host's own 400 on an invalid verb name

Verified directly against the reference host while writing this milestone's black-box suite (curl,
not inference from the spec text): `POST /act/modules?verb=demo:Bad-Name&kind=function&lang=...`
(a non-camelCase verb name — capital letter, a hyphen) is rejected with `400`, `restact_code:
invalid-input`, `detail: "verb name 'Bad-Name' is not a valid identifier (camelCase:
[a-z][a-zA-Z0-9]*)"`, `restact_verb: ":Bad-Name"` — a distinct problem shape from the broken-source
`422 invalid-source` case M2 already covers. The bridge does no verb-name pre-validation of its own
(an explicit non-goal — the host is authoritative on what names it accepts, and duplicating that
rule bridge-side risks the two drifting), so this surfaces through the same M0-established
problem-to-tool-error path as any other host refusal; `cli/scripts/mcp/m0-core.sh`'s M5 section pins this exact
`400`/`invalid-input` shape as its own assert, separate from the 422 case.

### Request-flow trace: an enriched `tools/list`, then the guide

```
operator: RESTACT_MCP_OPENAPI=./service.openapi.yaml   -- loaded once at startup, before serving
agent:    tools/list
bridge:   discover() -> route "demo:greet" (kind function) exists
bridge:   SchemaIndex.lookup("demo:greet", function) -> Some(RouteSchemas{input, output})
bridge:   Tool { name: "demo__greet",
                 inputSchema: <requestBody schema, $defs bundled>,
                 outputSchema: <200 response schema>,
                 annotations: { readOnlyHint: true, idempotentHint: true } }
agent:    resources/read {"uri": "restact-mcp:guide/authoring"}
bridge:   dispatches on the restact-mcp: scheme before any host-URI parsing
bridge:   ReadResourceResult { contents: [{ mimeType: "text/markdown", text: <embedded guide> }] }
```

The regression path — the same route, no `RESTACT_MCP_OPENAPI` set:

```
agent:  tools/list
bridge: SchemaIndex is None (no doc configured) -> permissive_schema() for every tool, as M0–M4
bridge: Tool { name: "demo__greet", inputSchema: {"type":"object","additionalProperties":true} }
                                    -- no outputSchema, no readOnlyHint/idempotentHint difference
                                       beyond what D5 always applies
```

### Recorded residuals

- **Restart-to-reload.** `RESTACT_MCP_OPENAPI` is loaded once at startup (D1); editing the file (or
  the content behind a URL) takes effect only after the bridge process restarts. Consistent with
  treating the doc as operator config rather than host state, but a real operational cost compared
  to discovery's own always-fresh re-fetch — accepted for this milestone, revisit if a live-reload
  use case actually shows up.
- **Array/scalar-input verbs stay permissive.** A `requestBody` schema that isn't a JSON object
  (an array or a bare scalar) can't be faithfully expressed as MCP `tools/call` arguments (which
  are an object by construction), so such a verb keeps the permissive fallback rather than a
  half-faithful translation — a genuine MCP↔REST:ACT shape mismatch (SPEC-GAPS (c)), not a parser
  limitation to fix later.
- **`outputSchema` can drift from live behavior.** The bridge trusts the operator-supplied doc's
  `200` response schema; nothing re-validates a verb's actual output against it at call time (doing
  so would mean the bridge itself becoming a schema validator/enforcer on host responses, a much
  bigger scope change). A doc that's gone stale relative to a redeployed verb's real output is an
  operator-config problem, the same category as a stale `RESTACT_MCP_HOSTS` entry pointing at the
  wrong URL — not something the bridge detects on its own.
- **Relaying a host's own served docs remains an option, not a feature.** Some REST:ACT hosts
  serve human-readable authoring docs at dev-only routes; M5 deliberately does not fetch, merge, or
  link to them from the embedded guide, since a guide an agent can rely on must hold up against a
  host that serves nothing at that route. A future milestone could add an opt-in "also surface this
  host's own docs" affordance without touching the embedded guide's own always-available baseline.
- **In-verb root tree-walking is impossible on a sparse tree, and that's not fixable bridge-side**
  (M5-R2 field-run finding — see the addendum below). `shapeAt("")`/`shapeAt("library")`
  legitimately return nothing when a host only ever stores data at `library/book/1..n`: only
  objects one segment BELOW an already-known path ever appear in that path's own shape listing.
  Nothing in the bridge's own mapping can change this — `shape`/`shape-at` are host capabilities
  the bridge only relays — so the fix is documentation (the guide's new "Finding your data"
  section) and workflow ordering (`initialize`'s numbered instructions), not code.

### M5-R2 field-run addendum

A second clean-room field run (Claude Code, cold, against nothing but the restact-mcp MCP server)
surfaced three confirmed problems M5 itself didn't catch, all fixed in one follow-up:

1. **The authoring guide's own aggregate example was wrong**, and cost the field agent a real
   deploy-call-redeploy round trip. `cli/src/mcp/guide/authoring-js.md`'s `shapeAt` aggregate example
   concatenated the parent path onto each child (``${parent}/${child}``) as though `shapeAt`'s
   `children` were bare segment names — they are FULL object paths. Confirmed against the
   reference host's own source, `host/src/wasm_exec/data.rs`'s `object_shape`
   (~line 830): `children` is built by filtering `self.object_paths()` (every FULL path already in
   the store) by `strip_prefix(&prefix)`, then collecting the surviving `p` — the untruncated
   original path — never the stripped suffix. The working demo verb
   (`cli/scripts/mcp/m0-core.sh`'s `run_forge_loop_demo`'s `TOTAL_PAGES_JS`) already used children directly and correctly; the
   guide's own worked example simply disagreed with the guide's own working demo. Fixed: the
   example now passes each child straight to `getAt`, renamed its property to `pages` to match the
   demo domain, and the gotchas bullet states the "full object paths" reading explicitly, citing
   the host source read above. Tracked normatively as SPEC-GAPS (i) (the draft itself doesn't say
   which reading is correct).
2. **The operator-supplied OpenAPI doc was invisible to agents.** M5's `RESTACT_MCP_OPENAPI` already
   consumes the doc for `tools/list` schema enrichment, but never exposed the doc itself — the
   field agent spent five round-trips brute-forcing object paths by hand while the doc that would
   have named them sat unread in bridge config. Fixed: `openapi::LoadedDoc` (replacing the bare
   `SchemaIndex` `load` used to return) now retains the doc's raw text and sniffed format alongside
   the derived schema index; `bridge.rs` serves it back as `restact-mcp:spec/openapi` (single-host)
   or `restact-mcp:spec/openapi/<name>` (multi-host, one per host with a configured doc) — listed in
   `resources/list` beside the guide, read back verbatim with the right `mimeType`
   (`application/yaml`/`application/json`, matching the doc's own sniffed format, never a fixed
   choice).
3. **Nothing told an agent to learn the data landscape BEFORE writing a verb.** `initialize`'s
   instructions (D7) named the guide and the forge notification, but had no explicit ordering —
   an agent could (and did) start writing verb source before ever listing resources or reading the
   spec doc. Fixed: the instructions now open with a short numbered workflow — (1) list resources
   and read `restact-mcp:spec/openapi` when present, (2) read `restact-mcp:guide/authoring` before
   writing source, (3) deploy/wait-for-`tools/list_changed`/re-list/call (still gated on
   `allow_deploy`, exactly as D7's own forge paragraph always was). The guide's own new "Finding
   your data" section (`cli/src/mcp/guide/authoring-core.md`) spells out WHY the ordering matters: some
   path segments are intermediate (no stored data of their own, invisible to any shape listing),
   so a verb cannot discover the landscape by walking the tree from the root — it has to be told
   from outside, before deploy.

None of this changes the bridge's core mapping (M0–M4 are untouched, M5's OpenAPI-enrichment/
annotations/template/guide surfaces are untouched beyond the two fixes above) — it is a field-fix
track: expose config that already existed, correct a documentation bug, and add workflow ordering
to instructions the bridge was already emitting.

## M6 — discovery-advertised OpenAPI resolution

### Why: SPEC-GAPS (c), resolved upstream

M5's `RESTACT_MCP_OPENAPI[_<NAME>]` (D1 above) closed the schema-enrichment gap the only way it
could at the time: an operator-supplied document, loaded once at bridge startup. SPEC-GAPS (c)
recorded the residual this left — every operator running restact-mcp against a host that already has
a perfectly good OpenAPI document still had to separately tell the bridge where it was. The
REST:ACT host now closes that gap upstream: ADR-0054 adds an optional `service.openapi` discovery
advert (a URI reference resolved against the discovery document's own URL) plus a generated,
registry-derived document served at `GET /openapi.json` unconditionally. M6 is the bridge-side
consumer of that advert: `openapi::resolve` (`cli/src/mcp/openapi.rs`) replaces the M5 startup-only `load`
call with a per-host resolution CHAIN, so a bridge with no `RESTACT_MCP_OPENAPI` configured at all
now gets real enrichment anyway, sourced straight from whatever the host itself is willing to
advertise or serve at the conventional path.

### The mapping (new surfaces; M0–M5's mapping is otherwise unchanged)

| MCP surface | ← source |
|---|---|
| `tools/list` `inputSchema`/`outputSchema` | (unchanged shape) now ALSO sourced from a host's discovery-advertised `service.openapi` or a conventional `<base>/openapi.json`/`.yaml` probe, when no `RESTACT_MCP_OPENAPI[_<NAME>]` is configured |
| `restact-mcp:spec/openapi[/name]` (M5-R2) | now backed by whichever document the chain resolved (env, advertised, or probed), not only an operator-supplied one |

### D11 — the resolution chain: env > discovery-advertised > conventional probe > none

`openapi::resolve` tries, in order, falling through on failure: (1) `RESTACT_MCP_OPENAPI[_<NAME>]`,
UNCHANGED from M5 (D1) — a bad file is a startup error, a bad URL warns and degrades, and either
way this is the WHOLE chain (an operator who configured something explicit gets exactly that, not
a silent override from elsewhere); (2) the host's discovery-advertised `service.openapi`, joined
against the discovery document's own URL (`{base}/.well-known/restact` — ADR-0054, so a relative
`/openapi.json` survives a reverse proxy the same way it does for the host itself) and fetched —
a fetch failure warns and falls through, but the field simply being ABSENT (a host that doesn't
advertise one) is not a failure and warrants no warning; (3) a conventional probe of
`<base>/openapi.json` then `<base>/openapi.yaml` — genuinely speculative (most hosts this bridge
will ever point at are NOT REST:ACT reference hosts and won't have either), so a miss here is
completely silent; (4) nothing found, the pre-M5 fully-permissive fallback. The chosen source is
logged to stderr (`restact mcp: host '<name>' OpenAPI document source: ...`) exactly once per
resolution, mirroring M0's existing "log the interesting thing, not every request" posture.

### D12 — lazy re-resolution: a host that comes up late still gets enriched

A host that's down at bridge startup, or simply hasn't published its document yet, must not
saddle the WHOLE bridge with a permanently-permissive schema for its own lifetime — so
`bridge.rs`'s `refresh_catalog` (already re-run on every `tools/list`, M0's no-cache posture)
reruns just the discovery-advertised/probe half of the chain (`openapi::resolve_from_discovery`)
for any host that has no env override configured and whose document is still unresolved, reusing
the `DiscoveryDoc` `refresh_catalog` already fetched for the catalog itself rather than fetching
discovery twice. The moment a host comes up (or starts advertising/serving a document it didn't
before), the very next `tools/list` a client makes resolves and caches it — no bridge restart. Once
resolved, a host's document is never re-fetched or re-validated for the rest of that
`BridgeServer`'s lifetime, the same "resolve once" posture D1 already established for an
operator-supplied document — `docs` moved from a plain `Vec` to an `RwLock<Vec<...>>` purely to
let this ONE transition (`None` → `Some`) happen at runtime; there is no other mutation path. A
host WITH an env override never gets this retry: env is an explicit, one-time operator decision
(D11), not a hint to keep probing around.

Under Streamable HTTP (M4), this caching is scoped to one MCP SESSION, not the whole bridge
process: `transport.rs`'s per-session `BridgeServer` factory clones the `docs` vector it
captured once at `serve()`'s own call time, so a brand new session starts from that same original
snapshot again, not from whatever a previous session's `refresh_catalog` may have lazily resolved.
This is consistent with how the tool catalog itself already behaves under this transport (no
cross-session caching of anything) rather than a new inconsistency M6 introduces.

### Empirical note: what the reference host's own document adds

The reference host's generated `GET /openapi.json` (ADR-0054, `host/src/openapi_doc.rs`)
gives a verb that declares no schema a permissive placeholder for its request and response. The verb may
return any value, so the bridge takes no `outputSchema` from the placeholder, and the tool looks the same as with no
document. A verb's declared schema comes from discovery (D29). What the advertised document adds is what an operator
wrote in the host's base document (`RESTACT_OPENAPI_SPEC`, ADR-0055); `cli/scripts/mcp/m0-core.sh`'s M6 section
starts its hosts with one.

### Request-flow trace: a bridge with no RESTACT_MCP_OPENAPI, against a host that comes up late

```
bridge start: RESTACT_MCP_HOST_URL=http://host:8080, no RESTACT_MCP_OPENAPI      -- host is DOWN
main.rs:      openapi::resolve("default", None, &client)
              -> host.discover() fails (connection refused) -> Ok(None), degrade, don't error
bridge:       serves stdio fine; docs[0] = None, openapi_env_configured[0] = false

agent:  tools/list                                    -- host still down
bridge: refresh_catalog -> host.discover() fails -> the WHOLE call errors (unchanged since M0;
        discovery is mandatory to build the catalog at all, independent of OpenAPI enrichment)

                                                       -- host comes up, a verb gets deployed
agent:  tools/list                                    -- SAME bridge session, no restart
bridge: refresh_catalog -> host.discover() succeeds this time
bridge: docs[0] is still None, no env override -> resolve_from_discovery(...)
bridge:   -> service.openapi = "/openapi.json" advertised -> fetched -> Some(doc)
bridge: docs[0] = Some(doc); this AND every future refresh_catalog call reuses it, never re-fetches
bridge: Tool { name: "demo__greet", outputSchema: <what the document describes>, ... }
```

### Recorded residuals

- **Session-scoped caching under Streamable HTTP (D12).** A long-lived bridge process serving many
  short Streamable HTTP sessions re-runs the discovery-advertised/probe attempt once per NEW
  session until a host resolves, not once globally for the process's whole lifetime. Consistent
  with the tool catalog's own existing no-cross-session-caching behavior, not a new gap M6
  introduces, but worth being explicit about if a future milestone wants genuinely
  process-lifetime caching independent of transport.
- **A bare reference host's document adds no schema (see the note above).** A verb that declares none keeps the
  permissive `inputSchema` and has no `outputSchema`, unless `RESTACT_MCP_OPENAPI` or the host's base document
  describes it.
- **A malformed `service.openapi` advert degrades exactly like a fetch failure.** `openapi.rs`'s
  `join_against_discovery_url` returning `None` (an unparseable URI reference) and a genuine fetch
  failure both warn to stderr and fall through to conventional probing — the two cases aren't
  distinguished in the log line, since both leave the bridge in the identical "try the next step"
  state and a human reading stderr doesn't need finer detail to act on it.
- **The host's document is per caller.** The host lists a verb only to a caller who may read or
  invoke it (ADR-0139), and its `/openapi.json` follows the same rule, so the shared per-host
  document (fetched with no bearer, kept in `docs`) is the anonymous view: safe to share, and
  missing every verb a caller alone can see. When a request has a bearer, the host has no operator
  override, and the advertised URL resolves under the base URL (same origin, and a path equal to or under its prefix),
  `openapi::fetch_for_caller` fetches that URL with the caller's bearer for this request only.
  The result is never written to `docs`. `refresh_catalog_for` does this on every catalog build
  of the target host for `tools/list` and for a dynamic tool call, so a call sees the same
  `outputSchema` `tools/list` advertised; `call_function` and `call_action` shape their result
  without a schema and skip the fetch. The fetch uses `RESTACT_MCP_REQUEST_TIMEOUT_SECS` (30 s when unset). A cross-origin or out-of-prefix advertised URL, the conventional probe and any
  `RESTACT_MCP_OPENAPI[_<NAME>]` value stay bearer-free: the bearer goes only to the host it
  belongs to. A failed per-caller fetch logs one stderr line per host (not per call) and falls back
  to the shared document; it never fails the call. There is no per-bearer cache: the fetch costs one request
  per catalog build, and a cache keyed by a bearer hash with `If-None-Match` revalidation is a
  later optimization.

## M7 — data-plane built-in tools + spec-first server instructions

### Why: demo feedback — agents curl the data plane and never read the spec

A field run of the bundled MCP bridge surfaced a gap M5/M5-R2/M6 didn't close: the bridge exposed
the object data plane only as MCP *resources* (`resources/list`/`resources/read`, M1), never as
*tools*. An agent whose task needed to read or write object data had no `tools/call` path to do it
— so agents fell back to shelling out to `curl` against the host directly, bypassing the bridge
(and its bearer-forwarding, runs-as-caller posture) entirely. Separately, even though M5-R2/M6 had
already wired a `restact-mcp:spec/openapi` resource and mentioned it in `initialize`'s instructions,
agents still weren't reading it before acting — the instructions named it as step 1 of a workflow
that was really about the AUTHORING guide, not about learning the data landscape first. M7 closes
both gaps together: four new built-in tools bridging the data plane, and a rewritten,
unambiguously spec-first instruction recipe.

### The mapping (new surfaces; M0–M6's mapping is otherwise unchanged)

| MCP surface | ← REST:ACT surface |
|---|---|
| `list_objects` (built-in tool) | `GET /act` (ACL-filtered listing; `prefix`/`pageSize`/`pageToken`) |
| `get_object` (built-in tool) | `GET /act/<path>` |
| `put_object` (built-in tool) | `PUT /act/<path>` (upsert-merge; optional `If-Match`, `If-None-Match: *`, `Idempotency-Key`) |
| `delete_object` (built-in tool) | `DELETE /act/<path>` (optional `If-Match`, `Idempotency-Key`) |

### D13 — four tools, not one generic "data" tool

An earlier sketch considered one `object` tool taking an `op` enum (`list`/`get`/`put`/`delete`).
Rejected: MCP's per-tool annotations (`readOnlyHint`/`destructiveHint`/...) are a PER-TOOL property,
not a per-argument one — a single tool covering both a safe read and a destructive delete could
only ever advertise the annotations of its most dangerous branch (or none at all), losing exactly
the "read-only" signal `list_objects`/`get_object` should give a client that decides whether to ask
for confirmation before a call. Four separate tools, each following `deploy_verb`/`delete_verb`'s
own established shape (a real `additionalProperties: false` input schema, not the permissive
fallback every discovered verb gets), let each carry its own honest annotation set — see D14.

### D14 — annotations: reads are read-only+idempotent, `put_object` is idempotent-only, `delete_object` is destructive

Mirrors M5-A's own pinned annotation policy (`describe`'s function-verb annotations, and the forge
tools' `forge_tool_annotations`): `list_objects`/`get_object` get `readOnlyHint`+`idempotentHint`
(both true — a REST:ACT `GET` is safe and repeatable); `put_object` gets `idempotentHint` only (an
upsert-MERGE converges to the same end state no matter how many times the same call is repeated,
but it does mutate, so it's not read-only); `delete_object` gets `destructiveHint`+`idempotentHint`
(deleting an already-deleted object is a no-op end state, but the ACT of deleting is destructive).
All four also get `openWorldHint: false`, same as the forge tools: they only ever act on this
bridge's configured host(s), never anywhere else.

### D15 — the write gate: `RESTACT_MCP_ALLOW_DATA_WRITES`, independent of `RESTACT_MCP_ALLOW_DEPLOY`

`put_object`/`delete_object` are gated the exact same two-layer way `deploy_verb`/`delete_verb`
already are (`config.rs`'s `allow_deploy` is the template `allow_data_writes` follows verbatim):
layer one, `tools::build_catalog` omits them from `tools/list` entirely when the flag is off; layer
two, `bridge::call_builtin_data_tool_impl` refuses the call even if a client cached an older tool
list from before the flag was turned off. `list_objects`/`get_object` are never gated — they're
reads, and hiding a read behind a WRITE-sounding flag name would be confusing. The new flag is
independent of `RESTACT_MCP_ALLOW_DEPLOY`: an operator running a read-only demo bridge might still
want agents free to write object data (or vice versa — deploy allowed, but the operator doesn't
want agents mutating seeded data directly), so the two knobs don't imply each other either way.

They overlap in one place. Under strict object binding the host deletes an object's verbs with the object, so with
`RESTACT_MCP_ALLOW_DEPLOY` off `delete_object` asks the host to remove none (ADR-0219, restactd#2336). The bridge cannot
check for verbs itself: discovery hides verbs from a caller, and one can be deployed between a check and the delete.
So `bridge::keep_verbs_on_delete` reads discovery for every such call, with the caller's bearer and from the addressed
host, and picks one of three:

| Discovery | Sent |
|---|---|
| advertises `delete-refuse-cascade` | `DELETE ...?_cascade=refuse` |
| no token, `objectBinding` `implicit` or absent | a plain `DELETE`, which removes no verb |
| no token, any other mode, or unreadable | nothing: a tool error |

The tool has no argument for the parameter, and with deploys on the delete is plain and discovery is not read for it.

A data write (`put_object`, `delete_object`, `put_blob`) treats any 2xx as success, because an object's accessor verb may
serve it and answer in plain text or HTML. When that body is not empty and not JSON, the result carries one more text
block naming the content type and saying that an accessor verb, or something in between such as a proxy, may have
answered. The bridge cannot tell the two apart, so the note reports no error and advises no retry. It repeats nothing
else from the answer.

Of the content type, only the media type without its parameters is shown, because the server's text is not to be
trusted: it must be two RFC 9110 tokens of at most 100 characters in all, and anything else is called unreadable. The
note and the "body that is not JSON" errors of D31 both do this.

### D16 — `list_objects`'s `prefix`: head server-side, tail bridge-side (SPEC-GAPS j)

`GET /act` originally had no `prefix` parameter, so `list_objects` applied its `prefix` argument
bridge-side over the page the host returned: a pure narrowing of an already-ACL-filtered result, with
no client-side ACL logic, but a small `pageSize` could return an empty page while matches remained.
The host now takes `prefix` (feature `object-listing-prefix`; the prefix must be empty or end in `/`;
ADR-0028 L10). When the host advertises the token, the bridge splits the prefix at its last
`/` (`tools::split_prefix`), sends the head as `prefix`, and matches only the tail bridge-side
(`tools::filter_objects_by_prefix`). With no token, or no `/` in the prefix, the whole prefix is
matched bridge-side as before; the rows are the same either way. The bridge fetches discovery for a
`list_objects` call only when a head, `filter` or `read_mask` is present. The bad-prefix refusal
(`route::data_path`) runs first and is unchanged.

### D17 — the spec-first recipe: instructions become a numbered "read this, then that" workflow

`get_info`'s `instructions` (D7/M5-R2) already named the spec resource and the guide, but as two
items in an unordered "learn things" preamble rather than an explicit sequence a cold-start agent
could follow literally. M7 rewrites it as a numbered recipe: (1) read `restact-mcp:spec/openapi`
FIRST, when the bridge has one — it documents the service and, when the operator supplied a base
document (ADR-0055), every data collection's field schema; (2) read/write object data with
whichever of `list_objects`/`get_object`/`put_object`/`delete_object` are actually available (the
wording itself is conditional on `allow_data_writes`, exactly like the forge step already was
conditional on `allow_deploy` — naming a tool that `tools/list` won't advertise would be as
misleading as naming a notification nothing can ever send, M5-R2's own established reasoning);
(3) invoke domain logic through the discovered verb tools; (4) read the authoring guide before
writing a verb; (5), only when `allow_deploy`, forge one with `deploy_verb`. Kept static (not
host-derived) and concise — a client reads this once at `initialize`, well before
any discovery call has happened, so it can't depend on what a specific host's catalog turns out to
contain.

### Request-flow trace: a cold-start agent, spec-first

```
agent:  initialize
bridge: instructions: "1) read restact-mcp:spec/openapi FIRST ... 2) read and write object data
        with list_objects/get_object/put_object/delete_object ... 3) invoke domain logic ...
        4) read the guide ... 5) forge with deploy_verb ..."

agent:  resources/read restact-mcp:spec/openapi         -- learns library/book's field schema
agent:  tools/call list_objects {prefix: "library/book"}
bridge: GET /act?pageSize=...  -> host returns a page -> bridge narrows to the "library/book" prefix
agent:  tools/call get_object {path: "library/book/1"}
bridge: GET /act/library/book/1 -> host's stored properties, shaped as structuredContent
agent:  tools/call put_object {path: "library/book/1", value: {pages: "412"}}
bridge: PUT /act/library/book/1 (JSON body) -> 204 -> success result naming the path
```

### Recorded residuals

- **A prefix tail is still matched bridge-side (D16).** Past the last `/` the bridge filters one host
  page at a time, so a narrow `pageSize` can return a short or empty page that still carries a `nextPageToken` (keep paging); end the prefix with `/` for full pages.
- **No feature-gating on `data-plane`/`object-listing`.** Unlike `list_resources_impl` (M1), the
  four data-plane tools don't check `doc.service.has_feature(...)` before calling — they're always
  in the catalog (subject only to the write gate) and simply let the host's own response (including
  a 404/501 from a host that doesn't implement the data plane at all) flow through the same
  problem→tool-error mapping every other built-in already uses. This matches `deploy_verb`/
  `delete_verb`'s own existing posture (neither checks for a "management" feature either) rather
  than introducing a new, asymmetric gating rule just for these four.

## M8 — static generic invocation: `call_function` and `call_action`

### Why: a live field failure the bridge could not see

A field run (a Claude Agent SDK session connected to restact-mcp against a blank
host) deployed seven verbs through `deploy_verb`, then needed to invoke
its own freshly deployed verbs for self-verification — and could not find any way to do so through
its MCP tools. It flailed (scratch "test" deploys, `ListMcpResources`) and fell back to code
review.

The bridge's own post-deploy machinery was working exactly as designed the whole time, which is
what makes this milestone's diagnosis worth recording:

- after every successful `deploy_verb`/`delete_verb`, `bridge::call_tool` refreshes the catalog
  and fires `notifications/tools/list_changed` on the same session (M2);
- registration of dynamic verb tools is UNCONDITIONAL — no allowlist, no kind restriction, and
  neither `RESTACT_MCP_ALLOW_DEPLOY` nor `RESTACT_MCP_ALLOW_DATA_WRITES` ever gates a discovered
  verb's tool out of the catalog;
- even a *stale* catalog self-heals: `call_tool` on an unknown name refreshes once and retries
  before failing (M0's refresh policy).

The operative failure was therefore entirely CLIENT-side: the SDK client snapshots `tools/list`
at connect time, does not re-list on `tools/list_changed` (the notification is advisory — MCP
clients MAY ignore it), and rejects a call to any tool name absent from its cached list *before
the request ever reaches the bridge* — so the bridge's own refresh-and-retry never got a chance
to run. Nothing the bridge emits can fix a client that never asks again. The defense has to be a
tool that is ALREADY in the list the client cached at connect time: static, always-present
generic invokers.

### The mapping (new surface; M0–M7's mapping is otherwise unchanged)

| MCP surface | ← REST:ACT surface |
|---|---|
| `call_function` (built-in tool) | `GET /act/<route>`, for a route that resolves to a `function` |
| `call_action` (built-in tool) | `POST /act/<route>`, for a route that resolves to an `action` |

Both use the invocation surface the route's own dynamic tool uses (`HostClient::invoke`).

### D18 — arguments: the RAW route, exactly as discovery spells it

`call_function` takes `{route, input?, query?}` and `call_action` `{route, input?, idempotency_key?, query?}` (`query`
with `verb-http-query`; plus the shared multi-host `host?` — see D21). Every built-in tool refuses an argument its schema does not list with `-32602`, sending nothing, so `call_function` refuses an `idempotency_key`. The one exception is `random_string` on a tool whose schema lists no property, a filler parameter that a client may show a model there: it is ignored. The check reads the schema built with every gate and feature on, so an option the host lacks still gets the refusal that names the feature. A discovered verb's own tool is not checked: its arguments are the verb's. The host's `/mcp` facet answers the same call with a `400` `invalid-input` tool error instead; the bridge keeps the protocol error it gives for every other bad argument. `route` is
the verb's address exactly as the discovery document advertises it (`tasks:addTask`,
`task/3:detailView`, `:bulkImport`) — NOT the M0-encoded MCP tool name. Two reasons: the route is
the identifier space REST:ACT itself declares stable (M0's own contested-name residual says encoded
tool names are not), and it's the string every other surface hands the agent verbatim —
`deploy_verb`'s success result (`structuredContent.route`), the OpenAPI spec resource's paths,
the authoring guide. Requiring the encoded name here would re-import the one-way-encoding
problem (`_` is ambiguous) this tool exists to route around. `input` is an optional JSON object
sent as the request body — the same body shape the dynamic tool's own `arguments` become, so the
verb cannot tell which surface called it.

### D19 — kind resolution: the caller's own discovery, then the host's word — never guess

The method is derived from the verb's kind. Resolution (`bridge::call_verb_tool_impl`, one body for both tools): one
discovery fetch of the target host with the caller's bearer (a route forged seconds ago, by this
session or any other channel entirely, resolves without a session restart), then
`Catalog::resolve_route_kind`. A route the listing carries has its kind there.

A route whose kind is not the called tool's is a tool error naming the other tool, decided as soon
as the kind is known and before the foreign-action decision, so the verb is never invoked.

A route the listing omits says nothing about whether the verb is deployed: the host lists a verb
only to a caller who may read or invoke it (ADR-0139), and a client must not infer from absence
that none is deployed. The bridge then sends `OPTIONS /act/<route>` WITHOUT a credential. An
`Allow` with `GET` is a function and with `POST` an action, and the call goes out with the
caller's bearer, so a caller who may not invoke the verb gets the host's own 401 or 403 as a tool
error. Only an `OPTIONS` 404 is reported as not deployed. Any other answer (405, 501, or no usable
`Allow`, as from a host that does not offer the probe) is a neutral refusal: the route is not
listed for this caller, it may not exist, or the caller may not be allowed to read or invoke it,
and nothing was sent. Deliberately NEVER a blind HTTP call with a guessed method: "try GET, then
POST on 405" would both invent protocol behavior the bridge exists to relay and turn a typo into a
potentially side-effecting POST. `deploy_verb` and the verb admin tools use the same probe to
treat an unlisted route as existing when `OPTIONS` says so, so a write grantee who cannot see a
verb still redeploys it and reads its facets under the host's own checks.

Whether a route "exists" for a deploy is decided exactly, because `OPTIONS` answers for any route
that resolves (an ancestor or a wildcard definition answers for a child route), not only for one
registered there. A route listed exactly is existing; one a listed definition covers (a template,
or an ancestor, as the host's resolution walks) is a create, as before; only an uncovered, unlisted
route is probed. The residual: an ancestor the caller cannot see still sends a child deploy to
`PUT :code`, and the host decides. The host's exact 412 on a create-only `POST` stays the backstop.

The second residual: an exact verb the caller cannot see, under a covering definition the caller
can (say a hidden `ws/m1:rowCreate` override beside a visible `ws/{id}:rowCreate`), is still treated
as a create, because the probe cannot tell the two cases apart. On a host with
`verb-conditional-requests` the create-only `POST` gets a 412 and nothing is overwritten. On a
filtering host without it, a writer's plain `POST` could replace that verb.

### D20 — ungated by design: invocation is not a write knob

`call_function` and `call_action` are present regardless of `RESTACT_MCP_ALLOW_DEPLOY` and `RESTACT_MCP_ALLOW_DATA_WRITES`
(and dispatchable at the call layer regardless too — there is no gate to enforce in layer two).
They grant nothing the dynamic verb tools don't already grant: invocation under the caller's own
forwarded bearer, with the host's execute policy deciding every call — and no existing knob has
ever gated the dynamic tools. Gating them on either write flag would also break their reason to
exist: a read-only bridge (`ALLOW_DEPLOY=false`) pointed at a host whose verbs change underneath
it is EXACTLY the deployment where a cached tool list goes stale.

### D21 — everything else mirrors the established built-ins

Multi-host addressing is `deploy_verb`'s convention verbatim: an optional `host` property
(enum-constrained, defaults to the first configured host) that only exists in multi-host mode,
resolved by the same `resolve_host` with the same invalid-params-naming-valid-hosts refusal.
Bearer propagation is the same `with_bearer` threading every host call gets. Success and problem
shaping are identical to the dynamic tools (apart from D29's declared-object-outputSchema check) — the success path now shares one helper
(`tools::json_success_result`, the renamed M7 `data_read_result`) with `call_tool`'s dynamic arm
and the data-plane reads, and a REST:ACT problem becomes the same `isError: true` tool error with
the problem document as structured content (status included), per M0's posture. Annotations:
`call_function` is `readOnlyHint: true`; `call_action` carries none, mirroring the discovered-action
posture (D5), since the bridge cannot know whether an action is destructive. Two tools rather than
one, so each carries the hints of its kind (D13's argument).

Affordances updated alongside: `initialize`'s instructions (step 3, plus the forge step) teach
when to reach for `call_function` and `call_action` (any verb missing from a possibly-cached tool list; a
just-deployed verb when the client never re-lists), and `deploy_verb`'s success text now hands
the agent both call paths — the dynamic tool name AND an immediate recipe, for the tool of the verb's kind, naming
the route — so the exact session shape that failed in the field gets its next step from the
deploy result itself.

### Request-flow trace: the field failure, replayed with the fix

```
agent:  tools/call {"name":"deploy_verb","arguments":{"object":"expenses","verb":"addExpense","kind":"action","source":"..."}}
bridge: 201 Created -> "Deployed 'expenses:addExpense' ... callable as MCP tool
        'expenses__addExpense' once tools/list_changed has been picked up — or immediately via
        the call_action tool with route 'expenses:addExpense' ..."
bridge: refreshes catalog, emits notifications/tools/list_changed   -- client ignores it (cached list)
agent:  tools/call {"name":"call_action","arguments":{"route":"expenses:addExpense","input":{"amount":"12.50"}}}
bridge: catalog lookup expenses:addExpense -> kind action -> POST /act/expenses:addExpense
host:   200 OK   {"id":"3"}
bridge: CallToolResult { content: [text], structuredContent: {"id":"3"} }   -- same shape as the dynamic tool
```

### Recorded residuals

- **The route string must match discovery exactly.** `call_function` and `call_action` do no fuzzy matching, no
  encoded-name acceptance, no `{id}`-template instantiation help — a caller invoking an
  entity-bound verb passes the concrete route (`task/3:detailView`), and a typo'd route is an
  unknown-route refusal (with one wasted re-discovery), not a correction. Deliberate: the
  catalog, built from discovery, is the only source of truth for the reverse mapping (M0), and
  guessing is exactly what D19 rules out.
- **The unknown-route path costs one `OPTIONS`.** A call fetches only the target host's
  discovery (the host named by the call's `host` argument, or a dynamic tool's `<host>--` prefix), so
  another host being down or slow cannot fail it; a route the listing omits adds the one
  unauthenticated probe. `tools/list` still fetches every host and fails if one is unreachable.
- **One route can be listed with two kinds.** A native default and an uploaded verb that shadows it
  can sit under the same route, and two equally specific wildcard templates can match one concrete
  route, each with a different kind. `restact::route::resolve_route_kind` returns
  `RouteKind::Conflict` for that, not the first entry listed. The bridge refuses a `call_function` or
  `call_action` call with a tool error ("ambiguous route kind") that names both entries and sends nothing, rather
  than guess a method. `SchemaIndex` (M5) keys on `(route, kind)` for the same reason.

## M9 — admin plumbing: opt-in flags, request options, `host_features`, compact output

M9 gives agents admin actions as tools, so an agent in Claude Code or inside an application never
reaches for a bearer token in a shell. D22 is the plumbing every M9 tool hangs on; D23-D28 are the
tools themselves. A tool that is declared but has no body in a build answers a call with a "declared
but not implemented" tool error, never a silent no-op.

### D22 — a flag matrix, enforced at listing AND at call time, and request options that never drop silently

**Decision.** Three new opt-in gates, all **default closed** (only a true spelling, `1`/`true`/`on`/`yes` in any case,
opens a flag; a value that is neither a true nor a false spelling exits 2) — the opposite of `RESTACT_MCP_ALLOW_DEPLOY`/`RESTACT_MCP_ALLOW_DATA_WRITES`, which stay
default open with their M2/M7 meaning:

| Tool or argument | Gate |
|---|---|
| `get_verb`, `verb_history`, `get_policy`, `get_provenance`, `get_access`, `get_verb_access`, `host_features`, `list_registrations`, `get_operation` | none (reads) |
| `deploy_verb` (base args, limits, description, withholds, `if_match`), `delete_verb`, `rollback_verb` | `ALLOW_DEPLOY` |
| `deploy_verb` `runs_as`/`invoker`/`exec` and `verify: "none"`, `set_verb_policy`, `set_verb_props` | `ALLOW_VERB_ADMIN` |
| `create_schedule`, `create_subscription`, `delete_registration` | `ALLOW_REGISTRATIONS` + the host's feature; a foreign stateful target is also refused under `refuse` and `read-only` (D34) |
| a stateful action another principal owns (or not provably the caller's) | `FOREIGN_ACTIONS` (default `read-only`, D34) |
| `deploy_verb`, `delete_verb`, `rollback_verb`, `set_verb_policy`, `set_verb_props`, `create_schedule`, `create_subscription`, `delete_registration` | refused while `WRITE_SCOPE` is set (D35) |
| `put_blob` | `ALLOW_DATA_WRITES` + `FILE_ROOT` |
| `get_blob` | `FILE_ROOT` |
| `get_blob` `overwrite: true` | `ALLOW_DATA_WRITES` + `FILE_ROOT` |

With a gate closed the tool is absent from `tools/list`, a gated argument is absent from the schema,
and a call that names either anyway is `invalid_params`. The refusal is checked at call time too
(`admin_tools::refusal`, `admin_tools::check_deploy_args`, `admin_tools::check_get_blob_args`; `overwrite: false` stays accepted): a client that cached an older list, or
guessed a name, gets the same answer. The registration tools additionally need the host's own
feature (`schedules`, `event-subscriptions`) in discovery, so a flag cannot list a tool the host
cannot serve. `RESTACT_MCP_FILE_ROOT` is carried as a path in `Config` but only its presence reaches
the catalog; the tasks that read files own the path confinement.

**Request options.** `if_match` (sent as `If-Match`) is offered ONLY where the host enforces it, and
which token says so depends on the plane. Data plane (`put_object`, `delete_object`): `conditional-requests`.
Verb plane (`delete_verb`, `rollback_verb`, `set_verb_policy`, `set_verb_props`): `verb-conditional-requests`
(ADR-0108 D8-D12; `rollback_verb` compares against the current head, not the rollback target). `deploy_verb`'s
plain redeploy (`PUT :code`) takes either token, against the code tag. An options redeploy goes through
`POST /act/modules`, which honours `If-Match` under `verb-conditional-deployment`, against the deployment tag
(ADR-0108 D15). `deploy_verb` learns after its discovery fetch which route the call takes, and refuses
`if_match` on a create, on a route whose token is not advertised, and beside `exec` on an options redeploy (the
tag does not cover the policy `exec` sets). `deploy_verb` also takes `if_none_match: "*"`
(create-only, `verb-conditional-requests`): it always goes through `POST /act/modules`, even for a route
discovery lists, so the host's 412 is the authority; combining it with `if_match` is refused. `put_object`
takes `if_none_match: "*"` too, under `conditional-requests` (the token that covers create-only on the data
plane), with the same refusal beside `if_match`; `delete_object` does not take it. The schema
lists a parameter only when some host advertises its token, and the call is checked against the chosen host.
The value to send is `get_verb`'s `etags.code`/`etags.policy`/`etags.props` (only returned under `verb-conditional-requests`; a facet whose read carried no ETag is absent) or `etags.deployment`, the `deploymentTag` of `meta` (only under `verb-conditional-deployment`, and only for a verb defined at that route: the host never matches an inherited verb's tag there). The option is never accepted and then sent unenforced (`SPEC-GAPS.md` (k), shipped). `idempotency_key`
(sent as `Idempotency-Key`) is on `call_action`, `put_object` and `delete_object`; the host honours it for an
object write only when an accessor action (`:update` for a `PUT`, `:delete` for a `DELETE`) serves it and the
caller is authenticated, and ignores it on a plain write. The verb management tools do not take it. `filter`/`read_mask` are on
`list_objects`. Each is checked against a FRESH discovery fetch, made only when the option is given:
`filter`/`read_mask` need `object-query`. An option whose
feature the host does not advertise is a **tool error naming the feature and the request is not
sent** — a conditional write that silently became unconditional would be worse than no option.
The argument is not gated on a feature token: a host that ignores the key simply does not deduplicate. Options ride every
request a call issues except discovery, so a task that makes several requests per call (D23's
redeploy) applies them to each. A discovered verb's own tool takes no `idempotency_key`: its
arguments ARE the verb's input body, and a reserved key would collide with a verb's field; use
`call_action`.

**Timeout.** `RESTACT_MCP_REQUEST_TIMEOUT_SECS` (positive integer; `0` or garbage is a startup error)
replaces the 30 s whole-request deadline for host requests only; the OpenAPI fetch keeps its fixed
bound. An overrun is a **tool** error that says it timed out (`host::RequestTimedOut`, lifted from
`reqwest`'s `is_timeout`), not an opaque protocol error, because the host may still be working and
an agent must tell "slow" from "broken".

**Compact output.** `tools::json_success_result` emits exactly one `TextContent` holding the minified
body, plus the same value as `structuredContent` (MCP's backwards-compatibility SHOULD for structured output; which values a client gets depends on the negotiated revision, D29). The
pretty-printed copy was deleted: an agent paid for every duplicated byte. M0-M8's suites assert on
`structuredContent`, so none needed a text-shape edit.

**`host_features`.** Always listed (a read). Returns `{features, serviceConfig}` from a fresh
discovery fetch; `serviceConfig` is the host's own `service` object (unknown keys preserved through
`ServiceInfo`'s flattened `extra`). This replaces the plugin's "cannot read the discovery document"
limit.

**Why not.** A single `ALLOW_ADMIN` switch was rejected: setting a verb's `runs_as` or policy is a
different hazard from registering a schedule or reading files, and an operator should open one
without the others. Default-open for the new flags was rejected: these tools change who a verb runs
as and what the host does on its own clock, so an upgrade must never grant them.

### D23 — `deploy_verb` options on a new verb, a refused options redeploy, `created`, the D12 echo

**Decision.** `deploy_verb` takes every option the web UI's deploy panel does, **for a new verb**.
Ungated (under `ALLOW_DEPLOY`): `fuel`, `mem_mb`, `wall_ms`, `description`, the withholds `compose`
and `object_data`, each a closed enum of `"deny"` only, and the grants `event`, `llm` and `webhook`,
each `"allow"` or `"deny"` and withheld when a new verb omits it. Under
`ALLOW_VERB_ADMIN`: `runs_as` (`"owner"` only), `invoker` (bool; `false` is omitted, the host takes
only `invoker=1`), `exec` (`"public"|"owner"`). A value outside its set is `invalid_params` at parse
time, because the host reads an unknown value as unset and a swallowed "grant" would be
confidently false.

**The withhold for object data is `object_data`, not `object`.** The host's query parameter is
`object=deny`, but `object` is already this tool's route-object argument; one JSON key cannot be
both. The bridge maps `object_data` to the host's `object`.

**Two paths, told apart by discovery.**
1. New route: `POST /act/modules` with exactly the given parameters; `created: true`. Nothing is
   read first.
2. Existing route, no declaration named: a bare `PUT :code`; `created: false`, or `true` when the host answers
   `201` (the route was only inherited, so the call defined the caller's own verb over it). The call advice then
   follows the `kind` in the host's answer, and no `llm` warning applies: such a definition runs as its caller
   and holds no `llm`. A `204` leaves policy and
   declarations untouched. `language` defaults to the verb's own `sourceMediaType` from discovery
   (`text/javascript` only when none is recorded); a create defaults to `text/javascript`. The
   schema carries no `language` default, so an explicit choice is detectable.

**An options redeploy of an existing route: refused without `verb-private-default`, one request with
it.** Naming any of `calls`, `produces`, `runs_as`, `invoker`, `exec`, a limit, `description` or
a withhold on a verb that already exists replaces it through `POST /act/modules`.
*Without the token* it is a tool error that names them and sends nothing: that host builds a fresh default policy
(read and execute public) and applies it before any caller could put the prior policy back, and the bridge
cannot make that atomic. A first implementation (declaration-preserving, restoring the policy afterwards) was
proven by execution to expose an owner-only elevated verb to other principals during the window, and to leave
it exposed when the restore failed.
*With the token* ADR-0108 D2/D3 remove the problem rather than manage it: an owner replacement keeps the policy,
and `exec` replaces `execute` alone. The bridge therefore sends ONE `POST /act/modules` after reading the
descriptor (`GET :meta`; unreadable is a refusal, never a lossy replace), and reads, writes and restores no
policy, so there is no policy window and no restore to fail. Under `verb-conditional-deployment` the POST carries
`If-Match`: the caller's `if_match`, else the `deploymentTag` of the `meta` just read, so a deploy that landed in
between is never undone. A `412` says the verb changed and that `get_verb` should be read again; the bridge does
not retry. No tag is sent with `exec`, and without the token or the tag the POST replaces whatever is there.
Over an inherited verb (`meta` answers with the ancestor's `route`) the deploy is a create: it carries
`If-None-Match: *` instead of a tag where the host advertises `verb-conditional-requests`, with `exec` too, unless the
caller gave `if_match`. It answers `created: true`, and a `412` says that somebody else defined the verb in between.
The new definition takes over no authority: `runs_as=owner`, `invoker`, `calls` and a `verify` gate apply only when this
deploy names them (saving a `calls` edge vouches for the owner of the verb it reaches, ADR-0197), and a warning in the result lists those of the inherited verb that it did not name. Every other declaration is re-declared from the upload
(D3), so the bridge rebuilds them from the descriptor and overrides only what the caller named: calls (an
explicit empty list clears them), produces, description, runs_as, invoker (`false` drops it) and the three
limits. One `produces` is not carried: exactly `application/json` on a JavaScript or Python verb whose new code is a script too. It is the type
the host gives a script that declares none, discovery shows both alike, and sending it back would declare it, so a
component that later replaced the script would keep answering JSON. An author who did declare it gets the same
answers while the verb is a script, but the host no longer stores the declaration, and the tool's description says
so (`SPEC-GAPS.md` (n)). In `http_produces` only that exact value is left out with it; the same type with parameters was
declared and is carried. A withhold is carried only when the descriptor shows one the owner could have set: a grant the verb
lacks (compose, object, event) stays withheld so a redeploy never widens, but a FUNCTION is never granted `llm`,
so its missing `llm` is the host's default and is NOT carried. A function-to-action change would otherwise
acquire an `llm=deny` nobody chose. The descriptor cannot tell an explicit withhold from a runner that never
declared the capability, so a withhold of the second kind is carried too: harmless today, and it stays denied if
a later runner declares it. A redeploy with only `source` still works on any host and keeps everything.

**Exposure on a NEW verb (closed on a `verb-private-default` host).** On a host without that token
a verb created with options, including `runs_as=owner`, is public between its create and any
policy write; the web UI's deploy path has the same window on such a host. A host advertising the
token closes it in its upload path (born owner-only, ADR-0108), not in this bridge.

**`if_match` and create-only.** `if_match` applies to a redeploy of an existing route: the code tag on a
source-only one, the deployment tag on an options one (D22). It is refused on a new route, which the bridge
creates with `If-None-Match: *` (`SPEC-GAPS.md` (k)). A create (a route absent from discovery) sends
`If-None-Match: *` whenever the host advertises `verb-conditional-requests`, so the discovery check and the
POST are atomic (a verb another caller made in between is a 412, not a replacement). A `POST /act/modules`
answered 404/405/501 is reported as a refusal that says the host does not offer the reference deployment
profile (`verb-reference-deployment`, ADR-0108 D13) and not to retry.

**Host warnings.** `deploy_verb`, `set_verb_policy` and `set_verb_props` pass on a `Restact-Warning`
header from the host. Each known member (`accessor-read-boundary`, `property-overlap`) becomes a model-visible
text block beginning `Warning:`, and its code is appended to the structured `warnings` array beside any D12 text. The
header is advisory and never changes the result's success. The parser keeps only members it knows, from
fixed vocabularies, and rebuilds the text itself, so nothing the host wrote reaches the model.

**D12 echo.** When the resulting verb runs as its owner AND is granted `llm`, the result carries
`warnings: ["..."]` (also a model-visible text block): an elevated verb that can use `llm` makes its
`execute` policy the spend policy of every connector it names (upstream ADR-0095 B4). Non-blocking. The
criterion is structural, because scanning the source for the identifier `llm` misses an owner action
that never names it and over-warns on strings: a create is granted `llm` when it is an action
deployed with `llm: "allow"` (the host withholds `llm`, `event` and `webhook` unless the deployment
names them, upstream ADR-0205), and an options redeploy when it says `allow`, or says nothing and the
descriptor shows the grant, which the host keeps; a
source-only redeploy reads the grant off the verb's descriptor interfaces, and an unreadable capability
list counts as granted (over-warning beats a silent miss). The runs-as comes from the argument (create)
or discovery's `runsAs` (source-only redeploy). The bridge never withholds `llm` from an elevated
create on its own: that would change what a create grants, not what the echo says.

**Route aliases.** The host keys verbs by a normalized route (empty object segments dropped, every
`{...}` segment one wildcard, discovery printing it `{id}`), so `demo/`, `/demo` and
`things/{wsid}` name the verbs `demo:..` and `things/{id}:..`. The bridge compares canonical forms
(`forge::canonical_route`, a copy of the host's rules: the bridge does not depend on `restactd`)
and addresses the verb by the route discovery names. A raw string compare let an alias reach the
create path, whose `POST /act/modules` replaces the verb with its policy reset to public.

**Known residual: without `verb-conditional-requests`, the check and the POST are not atomic.** The
bridge reads discovery, then POSTs a create. On such a host `POST /act/modules` has no create-only
precondition, so a verb created by another caller in between is replaced (policy reset, declarations
lost), and no bridge-side fix exists. A host that advertises the token closes the race, because the
bridge then sends `If-None-Match: *` on the create (above); an unadvertised optional feature is never
sent. The born-private upload path alone closes the exposure but not the overwrite.

### D24 — one safe route/URL builder, and the facet refusal

**Defect class.** A route or object path is text the model supplies, and raw interpolation into
`/act/<route>/code` let a literal route address a DIFFERENT verb: `a%2Fb`, `a\b`, `a?b`, `a#b`
and `demo/../demo` all collapse to another path in the URL layer (dot segments collapse even when
percent-encoded; `?` and `#` end the path). Live runs through the bridge overwrote and deleted the
wrong verb. A verb name carrying `/`, `?` or `#` (`pol/policy`) addresses a facet, not a verb.

**Rule: refuse, never encode.** The host's canonical form has none of these characters, so there
is nothing a consumer needs to encode. (The host does store and address
verbs whose segments hold a space, `@`, `+`, `'`, `!`, `$`, `&`, non-ASCII or a literal `%`, each
reachable by a per-segment percent-encoded URL. The refusal is a recorded NARROWING, kept because no
consumer needs those characters and it is the smaller trusted surface; the routes known applications
use, and the web UI's `ROUTE_RE`, are inside the whitelist. Dot segments, and a verb containing `/`, `?` or `#`,
must stay refused whatever is widened: no encoding reaches them.) `cli/src/route.rs` is the one builder (`cli/src/mcp/route.rs` wraps it in MCP errors):

- `check_route(route)`: the last `:` splits the verb (as the host does); each object segment is
  `[A-Za-z0-9._~{}-]` and never `.` or `..`; the verb is `[A-Za-z0-9_-]+`.
- `verb_route(object, verb)` (every `object` + `verb` tool) validates and drops empty object
  segments; `invoke_route(route)` (`call_function`, `call_action`) does the same and refuses a `/code`, `/policy`,
  `/props`, `/meta`, `/history` or `/rollback` suffix naming the dedicated tools.
- `HostClient::verb_url` in `cli/src/host.rs` is the only function that turns a verb route into a URL
  and re-runs `check_route`, so a call site that forgot its own check still cannot reach the wire.
- Who uses it: `deploy_verb` (a CREATE as much as a redeploy: the route rides in the POST query but
  a route that cannot be addressed afterwards is never created), `delete_verb`, `call_function`,
  `call_action`, `get_verb`, `verb_history`, `rollback_verb`, `set_verb_policy`, `set_verb_props`, and a
  templated dynamic verb's substituted `__path`.
- Existing routes resolve through `forge::canonical_route` to the route discovery names, so
  `demo/`, `/demo` and `things/{wsid}` are the verbs `demo:..` and `things/{id}:..`. A route
  discovery does not list is `invalid_params` and only the discovery fetch is sent.

**Facet refusal (F2.6).** `get_object`, `put_object`, `delete_object`, `get_policy` and
`list_objects`'s `prefix` refuse (`invalid_params`, nothing sent) a path containing `?`, `#` or
`:`, raw or percent-encoded (`%3A`, `%3F`, `%23`), naming the dedicated tools and `get_policy` for
`?meta=policy`; and a path with `%`, `\`, a control character or a `.`/`..` segment. The host
splits a `/act/` path on its LAST `:` and everything after is a verb facet (a `:` in the object part
is a 501), so no object with one is addressable over HTTP (a verb can still store one). The refusal covers the `prefix` although it is filtered
bridge-side, so one rule holds on every path-shaped argument.

**Admin tools.**

| Tool | Host call | Gate |
|---|---|---|
| `get_verb {object, verb, source?}` | `GET :meta`, `GET :policy`, `GET :props` (only with `data-properties`), with `source: true` `GET :code` | read |
| `verb_history {object, verb}` | `GET :history` (newest first, unreordered) | read |
| `get_verb_access {object, verb}` | `GET :access` | read, needs `verb-access-read` |
| `rollback_verb {object, verb, sha256, sourceSha256?, sourceMediaType?}` | `POST :rollback` | `ALLOW_DEPLOY` |
| `set_verb_policy {object, verb, policy}` | `PUT :policy` | `ALLOW_VERB_ADMIN` |
| `set_verb_props {object, verb, dataProperties[]}` | `PUT :props` | `ALLOW_VERB_ADMIN` |
| `get_policy {path, raw?}` | `GET /act/<path>?meta=policy[&raw=1]` | read, needs `object-policy-read` |

- **`get_verb` source is TEXT**, read from the raw reply (a source that parses as JSON is still a
  string) and bounded by `RESTACT_MCP_MAX_SOURCE_BYTES` (positive integer, default 262144, inclusive,
  counts bytes). Over the bound is a tool error naming the knob, never a truncation, and the read is
  abandoned at the bound so a huge source is not held whole. A non-UTF-8 body is a tool error.
- **`get_verb` returns `props`** (the data properties with `default`/`acl`, which `:meta` never carries) from `GET :props`, read only when the host advertises `data-properties`; otherwise the feature is absent and nothing is said. Unlike policy, where only 401/403 is soft, any non-2xx on props becomes `propsUnreadable` ("HTTP n", or "no status"), so a verb stays readable when its properties are not. A `meta` member already named `policy` or `props` wins; the facet read then lands under `policyFacet`/`propsFacet`. The other members the bridge adds (`reachable`, `policyUnreadable`, `propsUnreadable`, `source`, `etags`) replace a `meta` member of the same name.
- **`get_verb` also returns the policy** (`:meta` carries none). On 401/403 the answer keeps the
  meta (and source) and says the policy was "not readable"; any other policy failure is a tool
  error.
- **`rollback_verb`** sends `sourceSha256`/`sourceMediaType` when given and omits them otherwise.
  For a source verb the history `sha256` is the shared runner hash, so the full triple from
  `verb_history` is needed to name one source version.
- **`set_verb_policy` merges per key**: only the keys named are sent, an absent one keeps
  its value on the host (`invokerVia: []` clears that list). A non-object policy is `invalid_params`. An `owner` key (any case) is
  refused with a tool error: a verb's owner is fixed on the host (ownership never changes hands, so there is
  no ownership transfer) and the web UI has none, so channel parity holds by omission.
- **`set_verb_props`** takes an ARRAY of declarations and sends it as the host's `{"dataProperties": [...]}` body (a bare array is a 400 there). A declaration's `maxBytes` (feature `property-max-bytes`) goes through as given.
- **`if_match`** on `set_verb_policy`, `set_verb_props`, `rollback_verb` and `delete_verb` needs
  `verb-conditional-requests`. A host without it ignores `If-Match` on those routes, so there the
  option is refused at call time (D22) and left out of the schema.
- `rollback_verb` notifies `tools/list_changed` and refreshes the catalog: a rollback keeps the
  verb's route and kind but swaps its version, and with it the tool's schema. The other admin
  tools do not notify.

**`set_verb_policy` keys are closed.** The bridge refuses (`invalid_params`, nothing sent) any key but
`read`, `execute`, `write` and `invokerVia`, exactly so spelled, as the host does with `400`. It hints
`execute` for `exec` and `invokerVia` for `invoker_via`, refuses an empty policy, and the schema carries
`additionalProperties: false` and `minProperties: 1`. `owner` stays one case of the same refusal, with its no-transfer wording.

**Data-plane last step.** The URL parser trims leading and trailing whitespace from the whole URL,
so `ws/a ` reached `ws/a`. `data_path` refuses it and `cli/src/host.rs` re-checks (`route::check_data_url`)
on `read_object`, `put_object` and `delete_object`. A refused route at `verb_url` is a typed
`UnsafeRoute` that `host_failure` turns into a tool error, never a JSON-RPC internal error.

**Accepted narrowing.** The whitelist is stricter than the host for object segments: a segment
with a character outside `[A-Za-z0-9._~{}-]` (a space, `@`, `+`, non-ASCII) is refused by the verb
tools even where the host could store it. Widening it is a one-line change to `route::segment_ok`
once an operator needs a character, with a test that the URL layer addresses it unchanged.

### D26 — blobs: a file root that is checked on the whole path

`put_blob {path, file, content_type}` uploads a file as an object's binary value
(`PUT /act/<path>`, raw bytes, exact `Content-Type`); `get_blob {path, file, overwrite?, inline?}`
saves one (`GET /act/<path>`) and returns `{bytes, contentType, etag}`. Both need
`RESTACT_MCP_FILE_ROOT` and the host's `binary-values` (listed only then, and checked against a
discovery fetch at call time); `put_blob` also needs `RESTACT_MCP_ALLOW_DATA_WRITES`. Neither takes
`if_match`.

**The resolver (`cli/src/mcp/blobs.rs`) answers on the whole path, never a prefix** (validators that checked
only the prefix shipped twice before). The shape is refused first: an absolute path (even one
inside the root), ANY `..` (so `a/../../x` and `../root/a` alike), a NUL, a trailing `/`, no named
component (`""`, `.`). Then the disk is consulted:

- **Read.** Canonicalise the whole path; the real path must sit inside the canonical root and be a
  regular file. A symlink that stays inside the root is accepted, one that leaves is not. The file
  is opened `O_NOFOLLOW` (`libc::O_NOFOLLOW`, the per-target value) and its length is taken from
  the open handle, so a final component swapped for a link after the check is an error. A
  swapped *directory* is not: if a directory component becomes a symlink between the check and the
  open, the source read of `put_blob` can be redirected outside the root (the window is
  `canonicalize` to `open`), so those bytes could be uploaded. Same residual and same deferred fix
  as the write path below.
- **Write.** Stricter: no directory in the parent chain may be a symlink, the parent must exist
  (never created), and the target may never be a symlink (live, dangling, or pointing inside the
  root: a write never travels through a link), a directory or any non-regular file. An existing
  file needs `overwrite: true`, which also needs `RESTACT_MCP_ALLOW_DATA_WRITES`: with it off,
  `get_blob` stays listed and writes new files, `tools/list` omits `overwrite`, and `overwrite: true`
  is `invalid_params` at call time (`check_get_blob_args`). A replaced file is written 0600; its
  original mode (an exec bit) is not carried over.
- **Landing.** The bytes go to a temp file in the target's directory (`O_EXCL|O_NOFOLLOW`, mode
  0600), the parent is re-verified, then the temp file is renamed into place (`overwrite`) or
  hard-linked (no `overwrite`, so a file that appeared since the check is never replaced). An
  interrupted download leaves no partial file under the real name. A 404/413 writes nothing.
- **Residual, stated.** std has no `openat`, so a parent directory swapped for a symlink between
  the check and the temp-file create is not excluded by the open itself; the re-verification
  before the rename narrows it to two syscalls. Closing it needs a directory-fd walk (a dependency)
  and the root is the operator's own directory, so this is recorded rather than built.

**Content types.** `put_blob` refuses, before any request, a JSON-family `content_type`
(`application/json`, `text/json`, any `+json`; case-insensitive, parameters ignored) and an empty
file: the host stores a body as a binary value only when it is non-empty and not JSON-family
(`host/src/data_plane.rs`), and otherwise merges it into the object's properties (or answers a
misleading 400). The refusal names `application/octet-stream` and `put_object`.

**Bounds.** `RESTACT_MCP_MAX_BLOB_BYTES` (default 25 MiB) caps what `put_blob` sends (the length is
checked on the open handle BEFORE the bytes are allocated, and `take` guards a file that grows) and
what `get_blob` saves (a declared `Content-Length` over the cap is refused before the body is read,
and the read is abandoned the moment it passes the cap; `cli/src/host.rs`'s `BlobTooLarge`). The
same cap bounds a 2xx body returned inline by `get_object`, `resources/read` and a verb's tool
(`HostCall::with_max_body`, `BodyTooLarge`): the read stops at the cap and the refusal names the
variable (and, for an object read, `get_blob`). `inline: true` returns `base64` (standard alphabet,
padded) and writes nothing, for at most 64 KiB; `file` stays required by the schema and is ignored.
The host's own 413 on an upload is a tool error carrying the problem.

**Object path.** Every blob path goes through `route::check_blob_path`: all of `data_path`'s rules
(facet characters, `%`, `\`, control characters, dot segments, edge whitespace) plus interior
whitespace and any non-ASCII character, because the URL layer would percent-encode them into a
spelling the caller never checked. `cli/src/host.rs` re-runs it, so a call site that forgot cannot reach the
wire. This is a recorded narrowing like D24's.

**Black box.** The reference host advertises `binary-values` unconditionally (ADR-0053), so the
"not advertised" direction is unit-tested against a mock host only; `cli/scripts/mcp/m7-data-blobs.sh` covers the
rest against the real host.

### D27 — registrations and operations: named collections, the registration token

Five tools: `create_schedule {target, intervalSeconds}` (`POST /act/schedules`),
`create_subscription {topic, target, event?}` (`POST /act/subscriptions`), `list_registrations`
(`GET /act/schedules` and/or `/act/subscriptions`, returning `{schedules?, subscriptions?}`),
`delete_registration {id, kind}` (`DELETE /act/{schedules|subscriptions}/<id>`) and
`get_operation {name}` (`GET /operations/<id>`, `name` being exactly `operations/<id>`). The three writes need
`RESTACT_MCP_ALLOW_REGISTRATIONS` (an `invalid_params` at call time without it); the two reads need
only the host feature. Bodies live in `registrations.rs`; `cli/src/host.rs`'s `registry_request` is the one
transport call, and every path is a fixed prefix plus a checked piece, so a refusal sends nothing
(at most the discovery fetch).

**Gates are the host's registration tokens, not the SSE token.** `create_schedule` needs
`schedules`; `create_subscription` needs `verb-subscriptions`. `event-subscriptions` is the SSE
stream token and does not stand in for it (a host can serve the stream and refuse registrations).
`delete_registration` and `list_registrations` need either token; `list_registrations` asks for
exactly the kinds advertised and leaves the other key out; `get_operation` needs
`async-operations`. The feature gate is re-checked at call time against a fresh discovery.

**`delete_registration` takes `kind`, and refuses a call without it.** The collection is chosen by
`kind` (`"schedule"` or `"subscription"`), never inferred from the id. The spec documents no id
format for either registration, so reading the host's current `sch-`/`sub-` spelling would rely on
a host quirk. The schema lists both `id` and `kind` as required (and `kind` is an enum), and the call is
`invalid_params` naming `kind` without it; the 404 for a
wrong collection is the host's own tool error. The token that gates the call follows `kind`.

**Checks.** `target` is a plain action route (`<object>:<verb>`, no facet, no climb, no query)
through the same checker `call_action` uses; `topic` is a plain object path through `data_path`
(`@host/checkpoint` is allowed); `intervalSeconds` is a positive whole number (the host enforces its
own floor); `event` is omitted when absent and refused when present but empty or not a string. An
`id` is one segment of letters, digits and `-_.~`. A host 4xx/5xx is a tool error carrying the
problem (`status` included), never a protocol error.

### D28 — provenance reads, delegation stamps and the bound refusal (ADR-0109, M10)

`get_provenance {path}` issues `GET /act/<path>?meta=provenance` and returns the host's
`{created, updated}` body verbatim (each `{subject, at}`; either stamp also carries `actor` when a
delegated session wrote it). It is a READ tool: no flag, no write gate. It is listed when some host advertises
`object-provenance` (the host always does; the tool is never tied to `delegated-tokens`) and is
re-checked against a fresh discovery at call time, where the refusal names the token and sends
nothing. The path goes through `route::data_path` like every object path (D24), and the body lives
beside `get_policy` in `verb_admin.rs`, dispatched through `call_admin_tool_impl` like the other
feature-gated reads. A caller who may not read the object gets the host's own refusal, which for a
`$policy` object is the 404 `get_object` gets: the bridge adds nothing, so existence is never
revealed.

`get_access {path}` (ADR-0201) issues `GET /act/<path>?meta=access` and returns the host's `{read, write, delete, manage}` body
verbatim (unknown members pass through). It is a READ tool with no flag, listed when some host advertises
`object-access-read` and re-checked against a fresh discovery at call time, where the refusal names the token and
sends nothing. The path, the refusals and the 404/403/503 mapping are `get_provenance`'s, in the same
`verb_admin.rs` arm shape. The answer is advisory: a declared member's ACL, a precondition, a quota or an accessor
verb can still refuse the call it allows. A GET, so the foreign-actions rule (D34) does not apply.

`get_verb_access {object, verb}` (ADR-0201) issues `GET /act/<object>:<verb>/access` and returns the host's `{route, kind,
runsAs, invoker, read, execute}` body verbatim. It is a READ tool with no flag, listed when some host advertises
`verb-access-read` and re-checked at call time like `get_access`. The route goes through `route::verb_route` and is sent
as written, without a lookup in discovery: a concrete path under a listed template must reach the host, whose answer
names the template. `execute: true` is advisory, and a webhook-signed verb also needs a valid signature.

`get_verb` and `verb_history` pass the host's `boundVia` (a top-level member of `meta`) and `deployedVia` (per history
entry) through verbatim; the bridge neither reads nor reshapes them. Only the tool descriptions
changed, so a model knows to look for them.

A `403` whose `restact_code` is `delegation-bound` becomes a tool error that says a delegation
refused the call and that the host's detail says which one, with that detail appended (the line
notes it when the host sent none) and its problem JSON still the `structuredContent`. It sits in `Problem::into_tool_error`, the one
place every tool's host refusal passes, so the object and verb writes all get it. Any other 403, or
another code, keeps the generic rendering. The wording is deliberately neutral, neither "you may not"
nor "ask the user": a delegation refused the call, and which one (a read-only grant, a paused stamp
whose owner re-saving it ends the pause) is the host's detail to give.

The host honours a verb-returned `delegation-bound` only when it really refused somewhere in that
invocation tree, and then in its own words, so a verb that merely throws the code in
a tree with no real refusal is a plain `422`. The honest limit: a sibling frame in a tree that did
receive a real refusal can still re-throw the code, and it then carries the host's fixed sentence
(never the verb's text, and no route).

### D29 — verb-declared schemas: descriptor first, a wrapper for non-object input (ADR-0137 D8)

A verb's own `inputSchema`/`outputSchema` (feature `verb-schemas`) is read from the discovery
descriptor, which `tools/list` re-fetches every time, so it covers a verb deployed after the bridge
started (the forge loop). Precedence is **per half**: the descriptor's schema, else the OpenAPI
chain, else permissive. A declared half never consults the OpenAPI chain, even when it yields no
MCP schema.

- **Input.** A root whose `type` is exactly `"object"` is the tool's `inputSchema` verbatim (plus
  the `__path` merge on a templated route and `__query` on an HTTP verb). When one of those is added and
  the root has a `$ref`, the members of its definition move to the root first (the code D4 uses), since a
  definition with `additionalProperties: false` would refuse the bridge's argument. A reference that a copy
  would change stays, with one stderr line: a constraint beside it, a cycle, a reference to the root anywhere
  in the schema, one that leads outside `$defs`, a definition that is not an object schema, or one that holds an identifier
  such as `$id`, in data too. The tool then never
  accepts more than the verb declares, and a closed definition still refuses the argument. Anything else (`true`/`false`, another type, a `type`
  array, no `type`) is wrapped as `{"type":"object","properties":{"input":S'},"required":["input"],
  "additionalProperties":false}`, because MCP tool arguments are always an object. `S'` is `S` with
  every `$ref` of the form `#...` prefixed by `/properties/input`. The host's profile (no `$id`, no
  anchors, refs resolving to subschema positions) makes that mechanical; the bridge visits only
  schema positions (same keyword table as the host), so `const`/`enum`/`default` data is untouched.
- **Dispatch.** `CatalogEntry.wrapped_input` marks a wrapped tool. The body is `arguments.input`
  (after `__path` is removed); a missing `input`, or any other key, is `invalid_params` naming it.
  Arguments are never dropped silently. The generic `call_function` and `call_action` tools are unchanged.
- **Output.** An object-rooted `outputSchema` becomes the tool's `outputSchema`; any other declared
  one gives none (wrapping would change the result shape clients read). An HTTP verb is the exception:
  its declared output becomes the schema of the `body` member of the result envelope (D32).
- **`deploy_verb`.** Takes `input_schema`/`output_schema` (any JSON Schema value; the host
  validates). They count as options (D23): on an existing route they force an options redeploy,
  which needs `verb-private-default`. A host without `verb-schemas` is refused with a tool error
  naming the token, nothing sent (D22). An options redeploy carries the descriptor's schemas
  over as compact JSON; a given argument overrides its half.

Schemas are advisory (the host does not enforce them) and the bridge does not validate bodies. A
non-object JSON body (string, array, number, boolean, `null`) is `structuredContent` for a client that negotiated
MCP 2026-07-28 or later, which admits any JSON value there (SEP-2106). An older revision admits an object only, so
rmcp drops the member before it answers such a client. The single text block holds the body on every revision. A tool that advertises the verb's DECLARED `outputSchema`
(`CatalogEntry.declared_output_schema`) is checked at call time: a body
that is not an object (string, array, empty, or not JSON) is a tool
error (`isError`) saying the declared outputSchema expects an object, with the body text (UTF-8) or its byte count and Content-Type kept for
debugging, because the schema has an object root and strict clients reject any other result, on 2026-07-28 too. An object body passes through unvalidated.
An OpenAPI-derived `outputSchema` does not trigger the check: the document is the operator's, and it can be out of date.
`deploy_verb` takes `null` for `input_schema`/`output_schema` to declare none (nothing is sent for
that half and the descriptor's is not carried over). A root `$schema` is stripped from a wrapped
input schema (2020-12 allows it only at a resource root).
Known limit: merging `__path` into an object-rooted recursive schema (`$ref: "#"`) on a templated
route makes the nested nodes require `__path` too.

### D30 — a bearer-carrying request follows no redirect

`HostClient` holds two clients. The one every data, verb, admin and blob request uses follows no
redirect, because a verb can choose a `3xx` and its `Location`, and following would replay the
bearer and, on 307/308, the body. The other keeps the https-to-http refusal and the hop cap for
a discovery request that carries no bearer. A discovery request that does carry one, the route
probe and the caller's OpenAPI fetch use the no-redirect client; a discovery `3xx` is then a
failure naming the status and the target, without userinfo, query or fragment, with the "configure the https URL" advice when an
`http` target points at `https`. A `302`/`303` from
`call_function`, `call_action` or a verb tool of a plain verb renders as a success (`structuredContent` `{status, location,
contentType}`, one `HTTP <status>` line, a `get_object` hint for a same-origin `/act/` target, no
`resource_link`); any other `3xx` is a tool error naming the status and the target, without userinfo, query or
fragment. The hint is
given only for a `Location` on the host's own origin under `<base path>/act/` that `get_object`
accepts.

An HTTP verb's redirect is the envelope of D32 instead. A plain verb's tool keeps the object
`outputSchema` it declared or the OpenAPI document gave, which its redirect success does not match.

### D31 — results by media type (ADR-0153, #1171)

A successful verb or object body is returned byte-exact by its Content-Type, the rule the host's own
`/mcp` facet applies (ADR-0153), shared by every call site that returns a host body: a discovered verb's
tool, `call_function`, `call_action`, `get_object` (`_meta.etag` kept) and `resources/read` (`tools::body_result`,
`resources::body_to_read_result`). Let the essence be the media type before `;`, lowercased.

- JSON (`application/json`, `text/json`, `*+json`) that parses with no repeated member name at any depth (ADR-0153 D1):
  one text block holding the body exactly as received plus `structuredContent` (the parsed value): any value for a
  2026-07-28 client, an object only for an older one (D29). A repeated name, or unparseable UTF-8, falls to text, so the text and `structuredContent` never
  disagree.
- Text (`text/*`, XML, YAML, TOML, SQL, GraphQL, newline-delimited JSON, JavaScript, form-urlencoded) that is
  UTF-8: one text block, body unchanged, no `structuredContent`.
- Everything else, and non-UTF-8 text: base64 of the exact bytes as an `image` block (`image/*`), an `audio`
  block (`audio/*`), or an embedded `resource` blob carrying the Content-Type verbatim and the request's URL.
- An absent or `application/octet-stream` type is never JSON, even when the body parses: UTF-8 is text, and anything
  else a blob typed `application/octet-stream`; see SPEC-GAPS (l).
- `resources/read` returns JSON and text as text contents carrying the declared Content-Type verbatim (none for an
  absent or octet-stream type), and anything else as blob contents.

No `{"$raw":...}` wrapper appears in a success result. Problem bodies, and the admin, registration and forge
tools that read the host's own JSON endpoints, keep their shapes. A `2xx` from one of those endpoints
(the object listing behind `list_objects` and `resources/list` included) whose body is not JSON is an
error naming the method, path and content type; a write whose answer is not needed may answer an empty
body.

### D32 — HTTP verbs: the result envelope, whose error it is, deploy parameters (ADR-0161 Channel reach)

A verb whose discovery entry carries `httpVerb` answers a status, headers and a body, so the bridge
renders it differently from a plain verb, which keeps D8 and D31 unchanged.

- **Envelope.** The tool's `outputSchema` is `{status: integer, location?: string, body?: S}` with
  `status` required; `S` is the verb's declared output schema of any root type (its `$ref`s moved under
  `/properties/body`), or any value. `structuredContent` is that envelope on every answer the verb itself gave, success or error, including a non-object body refused by the rule below. `status` is the status
  the bridge received, never read from the body. `body` is the parsed JSON, or the text of a text body;
  a binary body stays in its content block and has no `body`. A `204`, and a `201` or `202` without a
  body, are `{status: N}` and succeed.
- **Text.** The first block reads "the verb answered NNN", then "; Location: <value>", marked
  "(cross-origin; not followed)" when the `Location` is on another origin, then the body as D31 renders
  it. A same-origin `/act/` `Location` adds the `get_object` hint of D30. The status, `Location` and
  content type also ride in `_meta["restact/http-response"]` for apps, never as the only carrier.
- **Redirects.** A `302` from a function and a `303` from an action, when the verb's `redirects` grants
  them, are successes and never followed. Any other `3xx` is a tool error naming the status and the stripped target, as D30 describes for a plain verb.
- **Whose error it is.** An answer opens "the verb answered NNN" and is an error carrying the same
  envelope only when the entry has `httpVerb`, the status is one of 400, 403, 404, 409, 410, 415 or 422,
  and the content type is in `httpVerb.produces`. Anything else keeps the host's "HTTP NNN" problem: a
  bare 400 from the HTTP stack, a proxy's 502, a problem document. The command line decides the same
  way, from `restact::http_verb`; the bridge keeps no second copy.
- **Declared object output.** ADR-0137 D8's rule holds for `body`: a declared object output and a body
  that is not an object is a tool error. It keeps the envelope's `status` and `Location` (the verb
  answered, and may have written) and leaves out `body`, so the result still validates.
- **Error bodies.** The verb's error body is read up to 64 KiB; a longer one is cut and the result says
  so (`(truncated at 64 KiB)`, `_meta["restact/http-response"].truncated`).
- **`deploy_verb`.** `http`, `request_headers`, `http_produces`, `redirects` and `request_query` are sent to
  `POST /act/modules` as the host names them, and refused with a message naming `verb-http-handler`, with
  nothing sent, when the host does not advertise it. They count as options (D23). An options redeploy
  carries all five over from the descriptor's `httpVerb`; a named argument overrides its own, an empty
  list clears one, and `http: false` is the only way to drop the declaration (a verb with a `verify` gate keeps it) and sends none of
  the five. `runs_as` takes `owner` or `caller`, behind `RESTACT_MCP_ALLOW_VERB_ADMIN`. The host's `warnings` array and `Restact-Warning` members and the bridge's own warnings are
  merged (strings only, one line each, bounded), as text blocks and in `structuredContent.warnings`.
  A redeploy sends only the part of `httpVerb.produces` after the verb's own `produces` type, which
  discovery lists first.
- **`__query` (ADR-0207).** An HTTP verb's tool on a host advertising `verb-http-query` takes a reserved `__query` object argument, and
  `call_function` and `call_action` a `query` object; all become the call's query pairs, checked against `httpVerb.requestQuery` when discovery lists the
  route and left to the host for an unlisted one (only `access_token`, `input` and `_` names are refused locally). `__query` is checked against the
  verb's declaration on every verb tool (a plain verb's tool refuses it; a `*`-only verb's takes it), except that a verb whose own input schema names `__query` and whose tool offers none
  keeps it as its own input, in the body, with a listing warning.
- **Header ceiling.** A tool whose declared request-header names are not all within the host's
  `service.httpVerbs.requestHeaders` is listed with "always 501 on this host" in its description. A host
  that advertises no ceiling gets no annotation.

### D33 — Verify-gated verbs: reachable only by a signed delivery (ADR-0161 D22, Channel reach)

A verb whose discovery entry carries `httpVerb.verify` (the scheme only; the secret's name never
appears) is called by a sender that signs its requests, never by a tool call, so the bridge treats
discovery as the one source for "gated" and keeps no list of its own.

- **No tool, no recipe.** The verb is left out of `tools/list` and the catalog. `call_function` and `call_action` refuse
  it as a tool error containing "signed deliveries only", before any request to the route.
  `get_verb` and the deploy result carry `reachable: "signed deliveries only"` in `structuredContent`
  and the text, and the deploy text gives no `call_function` or `call_action` recipe or tool name; its `structuredContent`
  has no `tool` either (the exception to D9). A deploy decides from the host's answer (the `http.verify`
  of the `201` body), and from what was asked only when the body carries no `http`. A code or options
  redeploy of a gated verb reports it the same way; a deploy that clears the gate does not. Every
  success answer shows a gate's scheme only: `host.http.verify` in a deploy answer is cut to `{scheme}`.
  A refused secret check can name the secret, and only its owner reaches that check.
- **Parameters.** `verify` and `verify_secret` are strings, refused naming `webhook-verification`
  (nothing sent) when the host does not advertise it, and count as options (D23). An options redeploy
  sends neither, so the host keeps the gate; the secret's name is not in discovery to carry over.
  Naming a scheme on a **create** also sends `exec=public` and `llm=deny` unless given: the host
  refuses a signed receiver that is not public to execute or that holds `llm`. A webhook sender calls
  anonymously (D22) and the signature check is its authentication. This is the one place a call
  without `RESTACT_MCP_ALLOW_VERB_ADMIN` sets `execute`; a redeploy never sends either default, so an
  existing verb is not widened (a verb that is not yet public gets the host's refusal, and a verb admin
  answers it with an explicit `exec`).
- **Gates.** `verify: "none"` removes the signature check, so it needs
  `RESTACT_MCP_ALLOW_VERB_ADMIN` at call time like `runs_as`; a scheme and a secret's name do not.
  The host's own refusals (a short key, a missing secret, clearing `verify` on a verb that runs as its
  owner without `runs_as`) come back as tool errors carrying the host's detail, like any other refusal.
  Clearing the gate never carries the descriptor's `runs_as=owner` over, so that last rule can fire.
  Re-keying an owner-run gated verb (a new `verify_secret`) needs no verb admin: it does not widen
  `execute`, and a code redeploy under `RESTACT_MCP_ALLOW_DEPLOY` already runs the deployer's code as the
  owner.

## `subscriptions/listen` (MCP 2026-07-28)

A 2026-07-28 request is stateless, so `tools/list_changed` is delivered only on a stream the client
opens with `subscriptions/listen`. The bridge accepts it with the requested filter intersected with
`{toolsListChanged: true}` (no prompts, no resource changes, no per-resource updates) and
acknowledges it. A stream granted nothing tools-related, including every stream once the slots are
full, ends at once with the final result and takes no slot. So does a stream granted tools that
loses the race for the last slot to another listen in the same instant.

A stream granted `toolsListChanged` takes one of 256 slots (`cli/src/mcp/listen.rs`). The slots are
one pool for the whole process, across all callers; a slot is freed when the client cancels or the
stream ends. `deploy_verb`, `rollback_verb` and `delete_verb` bump a generation counter (a
synchronous `tokio::sync::watch`), and each stream's own task wakes and writes the tagged
notification to its stream, bounded by a 5 second send timeout. A stream that is closed, failed or
stalled past the timeout ends and frees its slot, so a client that stops reading cannot delay a
deploy for anyone. A stream does not receive a change made before it subscribed. A 2025-11-25
session keeps the plain `Peer` notification. Over Streamable HTTP each 2026-07-28 request gets a
fresh server, so the state is one `Arc` shared by every server of the process: a deploy on one POST
reaches the stream another POST holds open. The notification carries no data, so sharing it across
callers discloses only the timing of a tool-list change, which discovery already exposes; each
client re-lists under its own bearer.

### D35 — a configured write scope: `RESTACT_MCP_WRITE_SCOPE` (ADR-0203, ADR-0187, ADR-0190)

**Decision.** An operator can bound every write the model makes through the bridge, even through a verb another principal owns and
the caller may invoke. The variable is the wire value of the `Restact-Write-Scope` field (`none`, or 1 to 16 quoted object paths),
parsed at startup by the client core's `parse_write_scope_wire`, which reuses the `restact call --write-scope` member rules. Any error exits 2
naming the variable. The bridge sends one canonical form (members joined by `, `).

- **One table.** `cli/src/mcp/write_scope.rs` classes each built-in tool `Send`, `Plain`, `Refuse` or `Local`, and the resource methods (`resources/list` is `Plain`; a read is `Send` unless the normalised, decoded route is provably `<obj>:<verb>/<property>`), which the handlers read from the table. A resource uri with a dot segment, backslash, control character or bad escape is refused up front, with or without the variable. In multi-host mode `resources/list` leaves out a host without the feature, while a read addressed to it is refused; a discovered verb's tool is `Send`.
  A test fails for a reserved tool name with no class. The host takes the field only on `/act` object and invocation routes and answers
  `400` elsewhere (ADR-0187), which is why a safe read elsewhere goes without it and an unsafe request there is refused.
- **Two guards.** `BridgeServer::with_write_scope` sets the scope as the default of every `HostClient`; the client core then refuses, before
  sending, a request that carries no scope and is not marked a plain read, and a plain read that is not a `GET` or `HEAD`. A `Refuse` tool is
  stopped by the call-time gate before any request, and a class mistake cannot put an unbounded write on the wire.
- **Fail closed on a host without the feature.** The gate reads fresh discovery and refuses every call (but `host_features`) addressed
  to a host that lacks `invocation-write-scope`, naming the variable and the feature.
- **Composition with ADR-0190.** The narrower wins: a call ADR-0190 sends with `none` stays `none`, one it refuses stays refused, a configured
  `none` is `none` everywhere, and an object write that ADR-0190 bounds to its own path goes with that path when it lies inside a configured
  member and with the configured scope when it does not.
- **Echo.** The warning of D34 compares the echo with whatever scope the call sent, as parsed scopes with paths compared exactly, and every `Send` result (data, blob and `?meta` tools, scoped resource reads) carries it, not only an invocation. The D34 note on a `403` is added only when ADR-0190 alone chose `none`.
- **What outlives a request.** The scope binds one call tree. A respond-async call keeps its scope (D7); a schedule, a subscription or a hook does
  not (D11), so those requests are `Refuse` rather than sent and trusted. The reason that holds for every `Refuse` tool is that the host takes no scope on the route and would change state outside it; the schedule and hook consequences are named only on the tools they are true of.

### D34 — another principal's stateful actions: `RESTACT_MCP_FOREIGN_ACTIONS` (ADR-0190, restactd#1844)

**Decision.** The bridge runs a caller's own actions as they are and gates every other stateful action. `RESTACT_MCP_FOREIGN_ACTIONS`
is `refuse`, `read-only` (the default) or `allow`, parsed strictly; an error names the variable, never the value. It lives in
`cli/src/mcp/foreign.rs`, and the two layers are D22's: `tools/list` hides or marks (advisory), and the call-time check decides
from the discovery fetched for that call with the call's own bearer.

- **Gated** are actions with a bearer that are stateful (an interface outside `host`, `identity`, `request`, `response`, or no
  `capabilities`) and not provably the caller's. Functions, inert actions and anonymous calls are never gated.
- **Provably the caller's** is the discovery entry's `ownedByCaller` being JSON `true` (feature `verb-owned-by-caller`) and the
  action not composing. No marker (or an unadvertised token), a percent-encoded route, a route with an empty object segment, a duplicate or tied entry, or no entry at all is foreign.
- **`refuse`** refuses the call and hides the tool. **`read-only`** sends the call with `Restact-Write-Scope: none` when the host
  advertises `invocation-write-scope`, listing the tool with a note; without the token it refuses and hides. A foreign
  `runs_as=owner` action is refused locally. On a host with the token `put_object` and `delete_object` are always scoped to their own
  target path and the paths under it (a data request names no verb); without it they are refused only when a listed foreign
  accessor resolves, and under `refuse` a listed foreign accessor is refused even then. Registrations of a foreign target are refused.
- The write-scope echo is checked: a missing echo adds a warning, a 403 under a scope adds a note.
- The marker names are the draft's (restact/restact#241) and are two constants. The shadow race and an inherited
  verb's false positive wait for the host's pin (#390); an inherited accessor with no token is not refused.
