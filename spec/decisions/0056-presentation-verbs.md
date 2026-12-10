---
status: accepted
summary: >-
  A presentation (view) verb is a kind=function verb deployed with produces=application/vnd.restact.ui+json that returns a UI document, a JSON tree drawn from a closed component catalog the trusted client renders (the trust boundary). Hosts advertise the presentation-verbs token and role view on the descriptor. No new VerbKind.
---
# ADR-0056 — Presentation verbs: server-authored, untrusted-safe UI via a host-owned component catalog (`application/vnd.restact.ui+json`)

Amended 2026-12-09 for restact/restact#279: the view rule compares `produces` by type and subtype and needs `kind=function` ([amendment](#amendment-2026-12-09-restactrestact279-the-view-rule-compares-by-type-and-subtype-and-only-a-function-is-a-view)).

## Context

REST:ACT makes an application's **functionality** mutable by an untrusted client or agent: upload a
sandboxed verb and a new function (`GET /v1/library:booksBySeries`) exists over HTTP — capability-
confined, fuel-metered, run-as-caller ([ADR-0003](0003-untrusted-upload-trust-model.md),
[ADR-0008](0008-execution-identity-runs-as-caller.md), [ADR-0023](0023-object-data-capability.md)).
It has had **no** answer for the **presentation layer**. A verb can rewrite the *data* a client
shows (a `noteView`-style content lens transforms a post's text), but it cannot add a field to the
UI, add a navigation view, or reshape a collection into a new layout. The client owns rendering with
hard-coded conventions; changing presentation means editing and redeploying the client.

A survey of prior art (MCP Apps, server-driven UI such as Airbnb Ghost Platform, Shopify and Lyft
Canvas, A2UI, Adaptive Cards, hypermedia, sandboxed-UI plugins) found **no single existing
standard** that covers "*untrusted* user-extensible presentation for a *fixed, multi-client* server."
Every server-driven-UI system trusts its UI authors; every untrusted-plugin system (Figma, VS Code
webviews, Shopify Remote DOM) ships a client SDK the plugin links against. REST:ACT's gap is
precisely the intersection: an untrusted uploaded verb must be able to shape a client's presentation
without the client trusting the verb.

The insight is that REST:ACT already supplies the hard half — sandboxing, metering, run-as-caller —
so the presentation half needs only two additions: a **declarative UI media type** a verb returns,
and a **host/client-owned component catalog** the client renders it against. The catalog is the trust
boundary: an untrusted verb composes from a fixed vocabulary of components; it never emits markup or
code, so a trusted, generic client can render any verb's output safely.

## Decision

Introduce **presentation verbs** (informally, *view verbs*) as a **convention on top of the existing
mechanics**, not a new protocol primitive. A presentation verb is:

1. a **`kind=function`** verb (GET-safe, cacheable, side-effect-free — [ADR-0001](0001-url-verb-convention.md)),
2. deployed with **`?produces=application/vnd.restact.ui+json`**,
3. that reads the bound object's data via the gated `object` capability
   ([ADR-0023](0023-object-data-capability.md)) — exactly like `render-html`
   ([examples/render-html](../../examples/render-html)) — and returns a **UI document**: a JSON tree
   of nodes drawn only from the **component catalog** below.

### Why no new `VerbKind`

The `kind` axis (`function`/`action`) is about HTTP method + purity; the *representation* axis is
entirely `produces`. A view is a pure `function` that happens to produce a UI document, exactly as
`render-html` is a pure function that produces `text/html`. Adding a third `VerbKind::View` would
touch every `match` on kind (deploy validation, method mapping, call-graph purity, persisted records,
the discovery/OpenAPI schema) for zero semantic gain. Keep the two axes orthogonal. The machine-
readable "this is a view" signal is a **descriptor `role`** (below), mirroring how accessor and
lifecycle-hook verbs are tagged ([ADR-0031](0031-object-policy-inheritance-accessors.md),
[ADR-0039](0039-lifecycle-hooks-and-events.md)) — a far cheaper marker than a kind.

### The media type and component catalog

`application/vnd.restact.ui+json` carries a **UI document**: `{ "type": "page", ... }` at the root,
a tree of nodes each with a `type` from a fixed catalog. String fields are plain text; there is
**no raw-HTML or script node**, so the vocabulary is closed by construction. The normative
catalog and node shapes live in [`spec/presentation-verbs.md`](https://github.com/restact/restact/blob/main/presentation-verbs.md) and
[`spec/registries/ui-catalog-nodes.md`](https://github.com/restact/restact/blob/main/registries/ui-catalog-nodes.md) ([ADR-0114](0114-presentation-verbs-normative.md)).

The catalog is the **trust boundary**. The catalog is enforced by the
**trusted client renderer**: it maps each node `type` to DOM/native widgets, **escaping every string**
and **scheme-checking every URL**, and renders an **unknown node type as an inert placeholder** —
never as markup. Thus an untrusted verb, even a malicious one, can only compose from the catalog; it
cannot inject markup, script, or navigation the client did not sanction. This is the same posture as
`render-html`'s output-escaping, but stronger: the verb never produces markup at all, so the client
does not have to sanitize an HTML string — it interprets a typed tree.

### Host advertising (light, additive; frozen WIT untouched)

`wit/world.wit` is **unchanged** — a view verb imports only `object` (+ `log`), already-frozen
interfaces. The host adds, additively:

- a **`presentation-verbs`** token in `service.features` (discovery), announcing that the deployment
  endorses the UI-document + catalog contract; and
- a **`role: "view"`** field on a verb descriptor whose `produces == "application/vnd.restact.ui+json"`
  and whose name is not a reserved accessor/lifecycle name (`host/src/discovery.rs`,
  `verb_descriptor_json_inner`). The x-restact schema admits `role: "view"` on the application-verb
  branch.

A client discovers views by reading the discovery document: any verb with `role == "view"` (or,
equivalently, `produces == application/vnd.restact.ui+json`) whose route has no `{id}` template is a
top-level view; a templated one (`library/book/{id}:detailView`) is a per-object representation. The
client therefore has **no hard-coded knowledge of the application** — it builds its navigation and
render targets from discovery, so deploying a new view verb makes a new view appear with **no client
change**. This is the observable payoff: an agent changes both functionality (a new function/action)
and presentation (a new view, or a new field in a view) purely by `POST /v1/modules`.

### Representation negotiation

`Accept`-based negotiation of the response `Content-Type` is today exposed only to **native** verbs
([ADR-0053](0053-data-plane-enablers-query-negotiation-binary.md), `host/src/request.rs`); an uploaded
verb is locked to its deploy-time `produces`. A presentation verb therefore commits to
`application/vnd.restact.ui+json` at deploy. Serving both a UI document and, say, `text/html` from one
object uses **two verb names** (`:detailView` and `:renderHTML`), or a bare-object accessor
([ADR-0031](0031-object-policy-inheritance-accessors.md)) named `:get` producing the UI type. A gated
`request` WIT interface that would let an *uploaded* view negotiate on `Accept` is out of scope.

## Consequences

- **The trust boundary is the catalog, enforced in the trusted client.** Security review of a view reduces to reviewing the client's renderer (finite, host-owned), not each uploaded verb.
- **Normativity.** The catalog and media type are normative and registered ([ADR-0114](0114-presentation-verbs-normative.md)); the hosts need no protocol change beyond stamping `produces` and `nosniff`. The two discovery additions are optional advertising, and a client can fall back to the `produces` media type alone.
- **Multi-client reach is bounded by catalog awareness.** A REST:ACT-native, catalog-aware client renders any view. A *fixed* third-party client (a stock Mastodon app) has no extension point, cannot be structurally reshaped, and is out of scope; views target catalog-aware clients.
- **Out of scope here:** a gated `request` WIT interface so an *uploaded* view can negotiate representation (#231). Targeted live view invalidation is [ADR-0083](0083-targeted-live-view-invalidation.md).

## Amendment (2026-12-09, restact/restact#279): the view rule compares by type and subtype, and only a function is a view

The Presentation draft now states the rule this ADR left to an exact string match. `produces` (and, on a host with HTTP
verbs, each `http_produces` entry) is the UI type when its type and subtype are `application/vnd.restact.ui+json`,
compared case-insensitively and ignoring parameters (RFC 9110, Section 8.3.1). Discovery tags `role: "view"` only on a
`kind=function` verb whose name is not reserved and whose `produces` is the UI type so compared. A deploy, through
`POST /v1/modules` or a seed manifest, refuses an action that declares the UI type with `400` `invalid-input`
naming the parameter, so an action is never a view. A client that keys on `produces` instead of `role` compares it
the same way and treats no non-function as a view.
