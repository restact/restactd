---
status: accepted
summary: >-
  The v0.2 UI catalog batch adds tabs, accordion, progress, meter, image, upload and slideshow nodes, typed form inputs, confirm, table sort and pagination, and page refresh. Two registry-wide rules govern it: object paths are scheme-free same-origin relative paths, and declared validation is advisory only. upload is the first feature-gated node (binary-values). wizard is cut.
---
# ADR-0058 — UI catalog v0.2: typed inputs, structure, feedback, and media nodes

## Context

The UI Catalog Node Types registry ([ADR-0114](0114-presentation-verbs-normative.md)) launched
with 18 provisional node types (13 at v0, 5 at v0.1), enough for CRUD-shaped applications.
Designing beyond-CRUD applications (a task board, an expense ledger, an event-booking flow, a
helpdesk, a photo library) surfaced consistent gaps: no typed form inputs (select/date/number/
checkbox/…), no client-side structure (tabbed or disclosure layouts), no quantitative feedback
(progress, thresholds), no media (images, upload, slideshows), no destructive-action confirm, no
client-side table sort or pagination, and no auto-refresh for time-sensitive views.

A prior-art review of six untrusted-UI-vocabulary systems grounded the batch: every proposed item
except two has precedent; `meter` and the client-side table sort are deliberate beyond-parity
extensions, and a `wizard` node was the only no-precedent item (every surveyed system composes or
host-owns multi-step flows). The review reaffirmed the catalog's regex ban (two surveyed systems
ship unmitigated author-supplied regex validation) and found the image posture (relative object
paths only, no external URLs, no `data:` URIs) stricter than every surveyed system.

## Decision

Register the **v0.2 batch** in [`../registries/ui-catalog-nodes.md`](https://github.com/stackumi/restact-specs/blob/main/registries/ui-catalog-nodes.md),
all entries Since v0.2, Status provisional, under the additive-only rule:

1. **Seven new node types:** `tabs`, `accordion` (client-side structure; switching/toggling never
   fetches), `progress`, `meter` (feedback; `meter` with absolute `warnAt`/`dangerAt` thresholds,
   never color-alone), `image` (data-plane bytes; whitelisted/clamped declarative `rotate`/`crop`/
   `filters` so no author value ever reaches a style property; optional `link` — see below),
   `upload` (single-file `PUT` to the data plane, then a registering verb invocation), and
   `slideshow` (entries reuse the `image` field contract including the edit fields, so stored
   edits render consistently everywhere).
2. **New optional fields on existing nodes:** `form.fields[]` gains `type` (a strict 9-value
   whitelist mapped to native input controls), `options`, `suggestions`, and the advisory
   constraints `required`/`min`/`max`/`step`/`minLength`/`maxLength`, plus normative
   submit-encoding pins (checkbox `"true"`/omitted; select verbatim); `action` and `form.submit`
   gain `confirm` (two-step inline confirm, never `window.confirm`); `table` gains `sortable`,
   `pageSize`, `rowLinks` and a normative, environment-independent comparison rule (numeric-aware,
   then case-folded UTF-16 code-unit order — locale collation would let two conforming clients
   disagree); `page` gains `refresh` (client-side polling, normative ≥ 5 s clamp, paused while
   hidden — the deliberately coarse stand-in for [ADR-0039](0039-lifecycle-hooks-and-events.md)
   SSE re-invalidation).
3. **Two new registry-wide rules:** the **path rule** (object paths are scheme-free, traversal-free
   relative paths matching a closed grammar, resolved only against the same-origin data plane,
   validated before any fetch — external URLs and `data:` URIs are unrepresentable) and the
   **advisory-validation rule** (declared constraints and confirm prompts are advisory UX, never a
   security control; the server MUST validate; there is no author-supplied regex anywhere in the
   catalog). The route rule's enumeration extends to the new route-bearing fields
   (`image.link.view`, `upload.then.verb`, `table.rowLinks` entries).
4. **`upload` is the catalog's first discovery-feature-gated node:** it requires the
   `binary-values` feature ([ADR-0053](0053-data-plane-enablers-query-negotiation-binary.md));
   when absent the node renders inert with a visible notice. The gating pattern is documented in
   [`../presentation-verbs.md`](https://github.com/stackumi/restact-specs/blob/main/presentation-verbs.md) §5, and `binary-values` is added to the
   Internet-Draft's feature-tokens registry seed.
5. **`wizard` is cut.** It was the batch's only no-precedent item, had a single exercising screen,
   the heaviest renderer obligations (a client step state machine, per-step advisory validation,
   focus management), and the worst old-client degradation (an entire registration flow collapsing
   into one inert placeholder). Its exerciser is buildable today as a single form with
   `submit.confirm`. If a flow primitive is ever needed,
   the drafted contract (step fields = `form.fields[]` by reference; one submit with a union
   payload) is the starting point.
6. **`image.link` is included** : a verbatim reuse of the `card.link` contract —
   route rule, validated before any fetch, pointer + keyboard activation, inert degradation on an
   invalid route — with the `alt` text as the accessible name of the activation target. Two
   exercising screens; the alternative (composing image + text link) leaves the picture itself a
   dead tap target on image-dense surfaces.
7. **YAGNI cuts:** field `type: "url"` (no exercising screen in any brief; trivially additive
   later — the enum ships with 9 values) and `upload.then.extra` (the photo app designs around it
   with register-then-organize; a future app needing upload-time context can add it as a clean
   additive field mirroring `form.submit.extra`).

This change is **docs-only**: the registry, `presentation-verbs.md`, and the Internet-Draft's
IANA seed list. No WIT, no OpenAPI, no host code — the data-plane behaviors `image`/`upload` rely
on shipped with ADR-0053.

## Consequences

- **The renderer's trust boundary widens in two measured ways:** three more route-bearing fields
  under the existing route rule, and a second validated-reference class (object paths) with a
  deliberately stricter grammar. Conforming clients now validate two fetch classes before any
  request; nothing else about the security model changes, and no author-supplied string reaches
  markup, styles, or a regex engine anywhere in the batch.
- **Old clients degrade per the existing rules:** the seven new types render as inert
  placeholders; the new fields on existing nodes are ignored (a form still submits — the server's
  422 flow is the backstop; a confirm-less action still invokes, which is safe because confirm is
  advisory by rule). One authoring caveat is documented in the registry: content inside `tabs` is
  invisible to pre-v0.2 clients.
- **Additive-only means these 7 entries and 15 fields are permanent.** The wizard cut is the
  cautious side of that permanence — a no-precedent node could never be removed, only abandoned.
- **The catalog now has a discovery-coupled node.** `upload` is the precedent for feature-gated
  vocabulary; the inert-with-notice pattern is the documented degradation for capability absence,
  distinct from the unknown-type placeholder for vocabulary absence.
- **Three behavior choices are pinned to their simplest deterministic option**, each normative in the registry: (a) activating a `table` sort
  resets a paginated view to the first page (sort operates on the full set, so the prior page index
  is meaningless afterward); (b) an `image` whose `src` is missing/invalid or whose fetch fails
  still renders its `caption` below the alt-text placeholder (the caption does not depend on the
  bytes, so nothing is gained by suppressing it); (c) `slideshow` navigation wraps in both
  directions (past-last → first, before-first → last), matching how autoplay already advances. Each
  is the least-surprising, fully-deterministic reading; alternatives (freeze the page index, drop
  the caption, clamp at the ends) were rejected as either surprising or under-specified.
- A `catalogVersion` field in discovery remains out of scope (unchanged from ADR-0114).
