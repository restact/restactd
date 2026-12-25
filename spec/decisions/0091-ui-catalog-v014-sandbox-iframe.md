---
status: accepted
summary: >-
  UI catalog v0.14 mints sandboxIframe, the one code-bearing node: an iframe under exactly sandbox="allow-scripts" (opaque origin, no other token) whose payload is a same-origin stored blob and whose only credential is the ADR-0092 sub-token, handed over by ready-gated postMessage. It confines origin and read scope but not network egress. Facetless, no discovery token.
---
# ADR-0091 — UI catalog v0.14: the `sandboxIframe` node (the single code-bearing exception)

## Context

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
  exfiltration/tracking-pixel closure is preserved for this node's fields (not for the
  running frame's own network access — see the security analysis). The only thing an
  author may point at is a payload the host already stores and serves same-origin.
- A payload reference that is missing or fails path validation renders the node **inert** (an
  inert placeholder, the unknown-type disposition) — never a fetch, never a repaired reference.
- Because the frame has an opaque origin, the fetched payload runs with **no ambient
  authority**: no cookies, no `localStorage`, no access to the embedder. It has *only* whatever
  credential the embedder chooses to hand it (D3).

**D3 — credential handoff is `postMessage`-only, ready-gated, and carries exactly two members.**
The frame receives data-fetch authority **only** via a `postMessage` from the embedder, under
this normative contract:

- The embedder MUST NOT post anything to the frame until the frame first posts a `ready`
  message.
- On `ready`, the embedder validates the message's **source identity**
  (`event.source === frame.contentWindow`) — the origin string is `"null"` for an opaque frame,
  so **source identity, not origin string, is the guard**.
- The embedder then posts **exactly** the ephemeral, path-scoped, read-only credential
  [ADR-0092] mints and `baseUrl` ([below](#the-v021-handoff-carries-the-base-url)) — and **nothing else**. It MUST NOT post the embedder's primary bearer, any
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

## Security analysis: what the envelope bounds, and what it does not

`sandboxIframe` lets a *registered* presentation node run author code. The registry-phishing
residual (a hostile authenticated principal can register its own public-read node, surfacing an
attacker-labelled tile in every rail — persistent phishing, not XSS) is **bounded, not escalated**
by the envelope:

- **No DOM/script reach into the embedder.** Opaque origin + no `allow-same-origin` means a
  hostile payload cannot read the embedder's DOM, bearer, cookies, or `localStorage`.
- **Read scope is confined.** The frame's only credential is a sub-token that is ⊆ the *embedding
  principal's* read rights, confined to one subtree, read-only, short-lived. It reads nothing
  beyond what the human viewing it could already read in that subtree.
- **Network egress is NOT confined.** D1's envelope constrains origin, forms, popups,
  top-navigation and plugins; no `sandbox` token restricts `fetch`/`XMLHttpRequest`/`WebSocket`,
  and a real-browser check showed a frame's `fetch` to an external origin succeeds. A `blob:` URL
  carries no HTTP response headers, so a CSP applied when *serving* the stored payload never
  reaches the frame; a `blob:` or `srcdoc` document instead inherits, and genuinely enforces, the
  **embedder's** CSP. That makes `connect-src` confinement possible, but with the wrong policy
  (the embedder's shell CSP is strict for the shell's own zero-inline-code posture, and loosening
  it to admit a payload's inline script would weaken the shell). A frame can therefore **transmit
  what its sub-token reads to the payload's author**, who may hold strictly less authority than
  the embedding principal: a read capability converted into an exfiltration capability, a
  confused-deputy shape. The exfiltration/tracking closure of the external-link rule applies to
  the node's *fields*, not to the running frame.
- **The sub-token is reusable until `exp`** (no `jti`), so a payload that exfiltrates it gets a
  scoped read window of up to the 900 s maximum lifetime.
- **Residual class otherwise unchanged.** What a hostile `sandboxIframe` can do beyond the above —
  display attacker-chosen content in a contained frame — is the same phishing class, not a worse
  one. The registry-phishing residual stays open with its trigger intact ("the moment untrusted
  principals become a supported audience"); the sandbox containment is why the new node does not
  make it worse as to XSS.

The open direction is a payload-delivery mechanism that carries **its own** response-header CSP
(permissive toward its own inline code, restrictive on `connect-src`) instead of a header-less
`blob:`/`srcdoc` document inheriting the embedder's; it would revisit D2's `blob:` preference
(restact#195). D1–D5 stand unchanged meanwhile.

## Consequences

- Catalog v0.14, 40 node types. The catalog gains its first and only code-bearing node, under a
  fixed normative envelope; every other node keeps the text rule absolutely.
- Clients that do not implement it degrade safely (inert placeholder — strictly safer than
  rendering).
- The node is inert without the companion sub-token feature ([ADR-0092]) — the two asks are
  coupled by design; this node itself mints **no feature token** (catalog nodes don't mint
  tokens; the unknown-type inert placeholder is the versioning mechanism, the unchanged
  v0.10–v0.13 posture).
- The registry-phishing residual is bounded, not escalated, as to DOM reach and read scope; network
  egress from the frame is an open residual (security analysis above).
- Docs-only: no WIT, no OpenAPI, no host code, no js-runner change.
- **Open for a future version (not v1):** node-level facets; multiple payload references; a
  `postMessage` *return* channel (the frame writing back through the host — read-only
  sub-tokens already forbid writes; a return channel is a separate, larger design).

## Alternatives considered

- **A same-origin `viewEmbed`-style iframe (no sandbox, or `allow-same-origin`)** — rejected
  outright: author code with the embedder's origin can read the bearer, `localStorage`, and
  shell DOM. The entire point is the opaque origin; this alternative is the hole this node is
  defined to be the opposite of.
- **A client-local node (no registry entry)** — a client-specific node other REST:ACT clients
  render as the inert unknown placeholder (safe, but non-portable). Not preferred, because the
  security envelope belongs in the shared standard so every client contains it identically.
- **No iframe at all (ship only `chartView`)** — leaves the genuinely-inexpressible
  visualization class permanently unserved; the deliberate sequencing (chartView first) was to
  make this node deliberate, not to drop it.
- **Author code as a WASM verb rendered server-side** — doesn't solve interactive client-side
  viz (D3/WebGL run in the browser); a server-rendered chart is `chartView`'s territory. A
  different problem.

## The v0.21 handoff carries the base URL

D3's credential handoff posts two members: the sub-token and `baseUrl`, the
server's base URL as an absolute URL with no trailing `/` (for example `https://shop.example/restact`, or
`https://shop.example` for a server with the empty prefix). The embedder posts the base URL it is itself
configured with for that server, never one taken from the view document, the payload or the frame. It is not
a secret and grants nothing; the frame already learns the origin from the message. The frame forms its data
URLs by joining an object path to `baseUrl` as text, as the core draft's Base URL section directs, because
stored bytes read the same wherever the server is mounted and a payload cannot embed the base URL. A payload
written before v0.21 ignores `baseUrl` and keeps working on a server with the empty prefix. A v0.14 to v0.20
client posts `{token}` alone, so a payload that needs `baseUrl` works there only on a server with the empty
prefix. The optional Content Security Policy for the frame names the origin or base URL that `baseUrl`
carries. The standard text is `registries/ui-catalog-nodes.md` (the `sandboxIframe` entry) in restact/restact.
The node's sandbox token set, the opaque origin and the facetless posture are unchanged.

[ADR-0090]: 0090-ui-catalog-v013-chart-view.md
[ADR-0092]: 0092-path-scoped-sub-tokens.md
