# ADR-0091 — UI catalog v0.14: the `sandboxIframe` node (the single code-bearing exception)

- Status: proposed
- Date: 2026-08-12

## Context

This is an incoming ask from the downstream consumer (`cognitivegears/tabularasa`, its M20
sandbox-iframe milestone), whose owner approved this text on 2026-08-12.

The catalog's central safety property is that **verb output is data, never code**: the text rule
("every string field ... MUST reach the DOM only as text content — there is no raw-HTML path for
verb-supplied strings"), the external-link rule ("external URLs and `data:` URIs are
unrepresentable by design — this closes exfiltration and tracking-pixel vectors"), and the
unknown-type rule (inert placeholder, never skipped-and-interpreted). Every node through v0.13 —
including `chartView`, which builds SVG from validated numbers and text nodes only — lives inside
this rule. There is deliberately no node that emits author-controlled executable content. That is
the right default and stays the default.

But some visualizations cannot be expressed as data. A D3/WebGL/canvas interactive that an agent
authors is, irreducibly, *code that runs*. No vocabulary of typed nodes can express it without
becoming a general-purpose programming surface. `chartView` (v0.13, [ADR-0090]) deliberately
absorbed the expressible cases (bar/line/area/scatter) at zero trust-boundary cost precisely so
this node would be needed only for the genuinely inexpressible residue. That residue needs a
**new trust-boundary class**: a single, tightly-bounded node that runs author code in a container
from which it can reach nothing — not a relaxation of the text rule, but a surgical exception
under a normative security envelope.

This node is inert without its companion: the ephemeral, path-scoped, read-only sub-token of
[ADR-0092] (feature `path-scoped-tokens`) is the **only** credential an embedder may hand the
frame. The two asks ship together by design — the token exists to feed the iframe, and the iframe
refuses to exist without a token to feed it.

## Decision

**D1 — `sandboxIframe` renders as an `<iframe>` under a fixed, normative `sandbox` attribute.**
The client MUST render it as an iframe with **exactly** this sandbox token set and no other:

```
sandbox="allow-scripts"
```

- **`allow-same-origin` MUST NOT be present.** Its absence forces an **opaque origin**: the
  framed document cannot reach the embedder's origin, cannot read the embedder's
  `localStorage`/cookies, cannot access `window.parent`'s DOM, and its own same-origin APIs
  resolve to a unique opaque origin. This is the containment. It is not optional and not
  togglable.
- **No other sandbox token** (`allow-forms`, `allow-popups`, `allow-top-navigation`,
  `allow-modals`, `allow-pointer-lock`, `allow-downloads`,
  `allow-popups-to-escape-sandbox`, `allow-storage-access-by-user-activation`, …) may be added.
  `allow-scripts` alone. Any addition is a separately-justified future amendment, never a v1
  default.
- The iframe MUST also carry `referrerpolicy="no-referrer"` and MUST NOT carry `allow`
  (Permissions-Policy delegation) for any feature.

**D2 — the payload comes from the same-origin host, never an author URL.** The node's payload —
the HTML/JS document the iframe runs — is delivered as **bytes served by the same-origin host**
(a stored blob the client fetches and wraps as the iframe's document via `srcdoc` or a `blob:`
URL it constructs locally; either mechanism is conformant, since both yield an opaque origin
under D1 — the reference client SHOULD prefer `blob:`, which avoids `srcdoc` HTML-escaping
pitfalls on larger payloads), addressed by a **path field validated by the path rule before any
fetch**.

- The node carries **no author-supplied `src` URL.** `src` to any external origin, `data:` URIs,
  and `http(s)` author URLs are **unrepresentable** — the external-link rule's
  exfiltration/tracking-pixel closure is preserved verbatim for this node. The only thing an
  author may point at is a payload the host already stores and serves same-origin.
- A payload reference that is missing or fails path validation renders the node **inert** (an
  inert placeholder, the unknown-type disposition) — never a fetch, never a repaired reference.
- Because the frame has an opaque origin, the fetched payload runs with **no ambient
  authority**: no cookies, no `localStorage`, no access to the embedder. It has *only* whatever
  credential the embedder chooses to hand it (D3).

**D3 — credential handoff is `postMessage`-only, ready-gated, and carries exactly one thing.**
The frame receives data-fetch authority **only** via a `postMessage` from the embedder, under
this normative contract:

- The embedder MUST NOT post anything to the frame until the frame first posts a `ready`
  message.
- On `ready`, the embedder validates the message's **source identity**
  (`event.source === frame.contentWindow`) — the origin string is `"null"` for an opaque frame,
  so **source identity, not origin string, is the guard**.
- The embedder then posts **exactly** the ephemeral, path-scoped, read-only credential
  [ADR-0092] mints — and **nothing else**. It MUST NOT post the embedder's primary bearer, any
  shell state, `localStorage` contents, or DOM references.
- The frame fetches its scoped data cross-origin (`Origin: null`) using that credential.
  Everything the credential can reach is, by construction (the sub-token's attenuation), ⊆ what
  the embedding principal could already read, confined to one subtree, read-only, and
  short-lived.
- This node is renderable **only** where the client can obtain such a credential (the
  `path-scoped-tokens` feature is advertised and a mint succeeds). Absent it, the node renders
  inert (D2's disposition). There is **no** posture where the frame runs on the primary bearer.

**D4 — the exception is exactly this node and no wider.** Every other node keeps the text rule
and the external-link rule absolutely. Nothing in this ADR permits any other node to emit
markup, load a remote URL, or run code. The framed payload never enters the *embedding*
document's DOM as markup — it becomes a separate opaque-origin document — so the embedder-side
"no raw-HTML path" implementation posture is mechanically unchanged; what this ADR licenses is
the isolated document, not an injection path. The unknown-type rule is unchanged: a client that
does not implement `sandboxIframe` renders it inert (text-only placeholder), which is the safe
degradation — an opaque frame that never renders is strictly safer than one that does.

**D5 — facetless at registration; authored by verbs/agents only; no client config form.**
`sandboxIframe` mints **no facets** in v1 — no node-level `edit`, `move`, or `remove` (it joins
neither carrier set; the `diffView` facetless-at-registration posture). An embedding
application's own block machinery may place or remove the surface it embeds this node in at the
app plane; that is outside the registry's facet contracts. There is **no** client-side editor or
config form for it — a config form would put a new untrusted-input interpreter on the DOM side
of the trust boundary. A future amendment may mint facets on their own merits.

## The registry-phishing residual (downstream ADR-0017 concern C3) — explicit treatment

`sandboxIframe` lets a *registered* presentation node run author code. The obvious fear is that
this **escalates** the downstream registry-phishing residual (tabularasa's ADR-0017 C3: a
hostile authenticated principal can register its own public-read node, surfacing an
attacker-labelled tile in every rail — persistent phishing, not XSS) from phishing into XSS or
data theft. This ADR states, and the downstream adversarial suite proves, that the sandbox
envelope **bounds** the escalation rather than widening it:

- **No DOM/script reach into the embedder.** Opaque origin + no `allow-same-origin` means a
  hostile payload cannot read the embedder's DOM, bearer, cookies, or `localStorage`. It is not
  XSS against the host application.
- **No data reach beyond an already-readable subtree.** The frame's only credential is a
  sub-token that is ⊆ the *embedding principal's* read rights, confined to one subtree,
  read-only, short-lived. A hostile payload can read only what the human viewing it could
  already read in that subtree — it steals nothing new.
- **No egress / no external load.** No author `src`, no `data:`, no external fetch surface
  beyond the same-origin host under the scoped credential. The exfiltration/tracking closure
  holds.
- **Residual class unchanged.** What a hostile `sandboxIframe` *can* do — display
  attacker-chosen content in a contained frame — is the **same phishing class** as C3, not a
  worse one. Therefore C3 stays **open with its existing trigger intact** ("the moment untrusted
  principals become a supported audience"); this ADR does **not** close it, and explicitly
  records that the sandbox containment is *why* the new node does not make it worse. A
  deployment whose principals are all operator-configured (the current downstream bound) is
  exactly as exposed to phishing as before, and no more exposed to XSS or theft.

## Consequences

- Catalog v0.14, 40 node types. The catalog gains its first and only code-bearing node, under a
  fixed normative envelope; every other node keeps the text rule absolutely.
- Clients that do not implement it degrade safely (inert placeholder — strictly safer than
  rendering).
- The node is inert without the companion sub-token feature ([ADR-0092]) — the two asks are
  coupled by design; this node itself mints **no feature token** (catalog nodes don't mint
  tokens; the unknown-type inert placeholder is the versioning mechanism, the unchanged
  v0.10–v0.13 posture).
- The registry-phishing residual is bounded, not escalated, and stays open with its trigger
  intact.
- Docs-only: no WIT, no OpenAPI, no host code, no js-runner change.
- **Open for a future version (not v1):** node-level facets; multiple payload references; a
  `postMessage` *return* channel (the frame writing back through the host — read-only
  sub-tokens already forbid writes; a return channel is a separate, larger design).

## Alternatives considered

- **A same-origin `viewEmbed`-style iframe (no sandbox, or `allow-same-origin`)** — rejected
  outright: author code with the embedder's origin can read the bearer, `localStorage`, and
  shell DOM. The entire point is the opaque origin; this alternative is the hole this node is
  defined to be the opposite of.
- **A consumer-local node (no registry entry)** — the recorded fallback if this ADR is
  declined: a client-specific node other REST/ACT clients render as the inert unknown
  placeholder (safe, but non-portable). Not preferred, because the security envelope is exactly
  the kind of thing that belongs in the shared standard so every client contains it identically.
- **No iframe at all (ship only `chartView`)** — leaves the genuinely-inexpressible
  visualization class permanently unserved; the deliberate sequencing (chartView first) was to
  make this node deliberate, not to drop it.
- **Author code as a WASM verb rendered server-side** — doesn't solve interactive client-side
  viz (D3/WebGL run in the browser); a server-rendered chart is `chartView`'s territory. A
  different problem.

[ADR-0090]: 0090-ui-catalog-v013-chart-view.md
[ADR-0092]: 0092-path-scoped-sub-tokens.md

## Amendment (2026-08-28) — security-analysis correction: the egress/exfiltration closure claim is false

A manual, real-browser check by a downstream consumer
(`cognitivegears/tabularasa`, T4.7, 2026-08-28, real Chromium — see that repo's
`docs/notes/ws3-video-live-check-2026-08-28.md`, findings 3–5b) disproves one claim in "The
registry-phishing residual" section above. **This is a correction to analysis text, not to any
decision.** D1–D5 are unaffected and the sandbox envelope they define is unchanged; nothing below
narrows or reverses anything this ADR decided.

**The false claim, verbatim:**

> - **No egress / no external load.** No author `src`, no `data:`, no external fetch surface
>   beyond the same-origin host under the scoped credential. The exfiltration/tracking closure
>   holds.

**Disproof.** From inside a live `sandboxIframe` frame's own JS context, `fetch('https://
example.com/', {mode:'no-cors'})` **fulfilled** — the request left the machine and was answered.
The frame has unrestricted outbound network access. Two facts explain why, verified against the
reference client's own source rather than inferred from the symptom:

1. **The payload is delivered as a `blob:` URL** (D2's own preference, and what the reference
   client actually ships) — `URL.createObjectURL`, not a same-origin HTTP response. **A `blob:`
   URL carries no HTTP response headers.** Any `Content-Security-Policy` the host applies when
   *serving* the stored payload object governs a response the frame never loads from — it cannot
   reach the frame by that path. `srcdoc` does not help either: it inherits the creator's
   document identically, for the same reason given in point 2 of the constructive finding below.
2. **The D1 sandbox envelope constrains origin, forms, popups, top-navigation, and plugins — not
   network egress.** `sandbox="allow-scripts"` alone, exactly as D1 requires, does not restrict
   `fetch`/`XMLHttpRequest`/`WebSocket` to any origin, and **no `allow-*` sandbox token exists
   that would.** D1 was never a network control and this correction does not ask it to become
   one.

**The same section's "steals nothing new" bullet is corrected alongside it, in the same
direction.** That bullet is true of read *scope* and false of data *flow*. A hostile payload
indeed reads nothing beyond what the sub-token's attenuation already permits (D3's containment on
*what* the frame may read is unchanged and holds — see below). But with unconfined egress it can
**transmit** what it read to the payload's author, who may hold strictly less authority than the
viewing/embedding principal. That is not "nothing new": it converts a legitimate, scoped **read**
capability into an **exfiltration** capability, and the beneficiary is a party outside the
principal whose authority the sub-token was attenuated from — a confused-deputy shape, not a
no-op. The residual-class claim right below it ("displays attacker-chosen content in a contained
frame, the same phishing class as C3") is a distinct claim from these two bullets and is
**unaffected** — it was never about network reach.

**What is unchanged and still holds — stated precisely so this correction is not
over-read.** D1's origin containment and D3's read confinement are genuine and were not the
subject of the disproof: the frame has an **opaque origin** (no `allow-same-origin`, so it cannot
reach the embedder's origin, DOM, cookies, or `localStorage`), and its only credential is the
ephemeral, path-scoped, read-only sub-token of [ADR-0092], confined to one subtree and ⊆ the
embedding principal's own read rights. What the frame may **read** is exactly as bounded as D3
says. Only the claim that nothing it reads can **leave** the sandbox is false.

**The constructive half — this is fixable, and the mechanism that makes it fixable is now
proven, not assumed.** The same downstream check ran a second experiment: with a proxy CSP
permitting `frame-src blob:` while keeping `connect-src 'self'` and `script-src`/`style-src
'self'`, the frame's own inline `<script>`/`<style>` were blocked by CSP violations attributed to
the **frame's own blob document** — i.e., **a `blob:` document inherits and genuinely enforces
the CSP of the document that created it**, even though the frame itself is opaque-origin and
sandboxed. This proves an enforcement point for `connect-src` exists at the frame; it does not by
itself close the hole, because inheriting the *embedder's* policy is the wrong policy — the
embedder's shell CSP is correctly strict for the shell's own zero-inline-code posture, and
loosening it to admit a payload's normal inline script/style would weaken the shell to
accommodate untrusted content, exactly backwards. The indicated direction — not decided by this
amendment, and not decided by the downstream check either — is a payload-delivery mechanism that
carries **its own** response headers (permissive toward its own inline code, restrictive on
`connect-src`) rather than a header-less `blob:`/`srcdoc` document that inherits whatever the
embedder happens to have. That is a live revisit of D2's blob-over-`srcdoc` preference and of "no
egress" as a designed property versus an assumed one, tracked by the downstream consumer in its
own `docs/spec-changes.md` and `DEFERRED.md` (design sketch:
`docs/notes/sandbox-payload-egress-design-2026-08-28.md`). No accepted decision above this
amendment is edited — this section is additive, per the standing ADR-amendment convention (see
e.g. ADR-0089's and ADR-0092's own dated amendments).

Downstream consumers track this host as a pinned dependency and record their own rev-bump
rationale and mitigation status in their own repos (e.g. `cognitivegears/tabularasa`'s
`docs/host-changes.md` and `docs/spec-changes.md`).
