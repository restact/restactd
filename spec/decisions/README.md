# Architecture Decision Records

Short records of significant, hard-to-reverse decisions, in
[MADR](https://adr.github.io/madr/)-ish form. Status is one of `proposed`, `accepted`,
`superseded by ADR-NNNN`.

| ADR | Title | Status |
|---|---|---|
| [0001](0001-url-verb-convention.md) | Encode verbs with the AIP-136 colon separator | accepted |
| [0002](0002-rust-wasmtime-reference-impl.md) | Rust + Wasmtime for the reference implementation | accepted |
| [0003](0003-untrusted-upload-trust-model.md) | Assume untrusted end-user uploads from day one | accepted |
| [0004](0004-spike-first-sequencing.md) | Sequence spike → spec → implementation | accepted |
| [0005](0005-objects-verbs-inheritance.md) | Objects, verbs, and the path tree (inheritance) | accepted |
| [0006](0006-verbs-are-objects-with-properties.md) | Verbs are addressable objects with properties | accepted |
| [0007](0007-authorization-policy-with-moo-profile.md) | Authorization: canonical policy with a MOO-style profile | accepted |
| [0008](0008-execution-identity-runs-as-caller.md) | Execution identity: runs-as-caller (v1) | accepted |
| [0009](0009-layered-capability-interfaces.md) | Layered capability interfaces | accepted |
| [0010](0010-language-agnostic-via-mime.md) | Language-agnostic verbs via MIME types | accepted |
| [0011](0011-alignment-google-aip-jsonapi.md) | Align with Google AIP; RFC 9457 errors; optional JSON:API | accepted |
| [0012](0012-active-properties-accessor-verbs.md) | Active properties via accessor verbs (optional) | accepted |
| [0013](0013-consistency-and-transactions.md) | Consistency is an advertised level, not a mandate | accepted (revised) |
| [0014](0014-events-triggers-scheduling.md) | Events, triggers, and scheduling (server-initiated, optional) | accepted |
| [0015](0015-conformance-minimal-core.md) | Conformance: a minimal core + advertised optional features | accepted |
| [0016](0016-persistence-content-addressed-store.md) | Persistence via a content-addressed store behind a `Store` trait | accepted |
| [0017](0017-auth-depth-reference-host.md) | Authentication & authorization depth for the reference host | accepted |
| [0018](0018-per-tenant-isolation.md) | Per-tenant isolation strategy | accepted |
| [0019](0019-process-isolation-backend.md) | Process-isolation Executor backend | accepted |
| [0020](0020-declared-data-properties.md) | Declared data properties (shared / final / ACL) | accepted |
| [0021](0021-query-string-function-input.md) | Query-string function input (`?input=`) | accepted |
| [0022](0022-review-hardening-decisions.md) | Security & robustness hardening from the first full review | accepted |
| [0023](0023-object-data-capability.md) | Object-data access capability (the gated `object` interface: `get`/`set`/`get-at`) | accepted |
| [0024](0024-js-scripting-embed-interpret.md) | JavaScript scripting tier: embed-and-interpret (shared QuickJS runner); retire AssemblyScript + the core-module byte ABI | accepted |
| [0025](0025-python-scripting-tier-monty.md) | Python scripting tier: a second embed-and-interpret runner (monty) | accepted |
| [0026](0026-frontend-agnostic-identity-seam.md) | Frontend-agnostic identity seam (trusted forwarded identity) | accepted |
| [0027](0027-caller-identity-capability.md) | Caller-identity capability (the ambient `identity` interface: `subject`/`roles`/`scopes`/`claim`; addendum adds `groups`, feature `caller-groups`) | accepted |
| [0028](0028-object-collection-listing.md) | Object collection listing (`GET /v1`, feature `object-listing`; `objects.json` index) | accepted |
| [0029](0029-resolution-most-specific-match.md) | Verb resolution within a level: most-specific match (literal beats wildcard) | accepted |
| [0030](0030-object-binding-modes.md) | Server-configurable object-binding modes (`implicit`/`auto-create`/`strict`); `DELETE /v1/<obj>` + cascade | accepted |
| [0031](0031-object-policy-inheritance-accessors.md) | Object-level `$policy`, per-property value inheritance, accessor-verb dispatch (`:get`/`:update`/`:create`/`:delete`) | accepted |
| [0032](0032-canonical-verb-policy-matchers.md) | Canonical verb-policy matchers (`role:`/`group:`/`scope:`/`claim:`, OR-lists) + `Principal.groups`/`group:` matcher | accepted |
| [0033](0033-object-capability-shape-and-set-at.md) | Object-data capability increment: `set-at` (cross-object write) + `shape`/`shape-at` (properties/children/verbs introspection) | accepted |
| [0034](0034-object-ownership-transfer-and-raw-policy.md) | Object ownership transfer (`$owner`, owner-only) + raw `$policy` read (`?meta=policy&raw=1`) | accepted |
| [0035](0035-lifecycle-hooks-on-crud.md) | Lifecycle hooks on the data plane (`onCreate`/`onChange`/`onDelete`; feature `lifecycle-hooks`, ADR-0014 MVP slice) — mechanics reconciled into ADR-0039 (registrant authority, depth-cap, auto-publish) | accepted |
| [0036](0036-rust-guest-sdk.md) | Reusable Rust guest SDK (`restact-sdk`: `Verb` trait + `log`/`compose` + `export_verb!`; feature-gated worlds; module-wrapped `pub_export_macro`) | accepted |
| [0037](0037-set-list-accessors.md) | The `:set` (PATCH, partial/property write) + `:list` (GET, collection enumeration) accessors complete ADR-0031's dispatch set (feature `set-list-accessors`) | accepted |
| [0038](0038-object-collection-query.md) | Object collection query: `filter=`/`read_mask=` on `GET /v1` (feature `object-query`; renumbered from 0029 on merge) | accepted |
| [0039](0039-lifecycle-hooks-and-events.md) | Lifecycle hooks (general `onCreate`/`onChange`/`onDelete`, registrant authority, depth-capped, auto-publish) + the gated `event.publish` capability + SSE (features `lifecycle-hooks`/`event-subscriptions`; renumbered from 0030; supersedes 0035's authority model; domain hooks like enter/leave/look stay in the demo) | accepted |
| [0040](0040-property-value-inheritance.md) | Property-value inheritance via a declared `default` — folded into ADR-0031's `inherit` superset (renumbered from 0031) | superseded |
| [0041](0041-cors-for-browser-clients.md) | Env-gated CORS (`RESTACT_CORS_ALLOW_ORIGIN`) for browser clients on another origin — off by default, no credentials | accepted |
| [0042](0042-per-instance-prop-matcher.md) | Per-instance `prop:<name>` subject matcher in property ACLs + object `$policy` ("the subject this object's `<name>` value names") — feature `prop-matchers` | accepted |
| [0043](0043-compose-call-patterns.md) | `*:<verbName>` compose-call patterns — dynamic dispatch targets in the declared call graph (actions only, deny-by-default preserved) — feature `compose-patterns` | accepted |
| [0044](0044-runs-as-owner.md) | Runs-as-owner verbs (`?runs_as=owner`): setuid-style callee opt-in to execute with the owner's (subject-only) authority; execute policy + billing stay the real caller's — feature `runs-as-owner` | accepted |
| [0045](0045-schedules-and-subscriptions.md) | Schedules + topic subscriptions as registered resources (`/v1/schedules`, `/v1/subscriptions` — the ADR-0014 remainder): interval/topic → target action, fired through the Executor seam under registrant authority — features `schedules`, `verb-subscriptions` | accepted |
| [0046](0046-atomic-invocation-consistency.md) | The `atomic-invocation` consistency level, opt-in via `RESTACT_CONSISTENCY`: one invocation's WHOLE write set (bound + foreign `set-at`, now buffered) commits together under sorted per-key locks — discard-on-trap/refusal is all-or-nothing | accepted |
| [0047](0047-admin-clean-reset.md) | Operator clean-reset (`POST /admin/reset`): opt-in via `RESTACT_ADMIN_RESET=<matcher-list>`, wipes all tenant state + re-runs the idempotent bootstrap ≡ restart over a fresh data dir; event `seq` survives for SSE cursor continuity — feature `admin-reset` | accepted |
| [0048](0048-durable-checkpoints-and-host-events.md) | Durable checkpoints + host lifecycle events (`POST /admin/checkpoint`, `@host/…`; feature `admin-checkpoint`) | accepted |
| [0049](0049-operations-listing.md) | Async-operation listing (`GET /operations`; feature `operations-listing`) | accepted |
| [0050](0050-postgres-active-active-backend.md) | Optional PostgreSQL backend for active-active horizontal scaling (`RESTACT_DATABASE_URL`, `postgres` feature) | accepted |
| [0051](0051-host-capability-tier-broker.md) | Host capability tier: a brokered, gated provider model (the `capability` interface) for external/effectful abilities — HTTP/secrets/LLM/email via MCP + built-in providers, deployer-gated scoped grants; feature `host-capabilities` | proposed |
| [0052](0052-native-verbs-and-embedding-api.md) | Native (host-implemented) verbs + the host embedding API (the extension SDK): the platform exposes its own functionality as composable, run-as-caller verbs (the inbound complement to ADR-0051's outbound providers); protocol-invisible, frozen WIT untouched. Native verbs + `NativeCtx` + `HostBuilder` (`register_native_verb` + `register_route`) shipped (parent+worker, isolation parity); the `lib.rs` crate extraction shipped too (`host` is the `restact_host` library + a thin binary, `restact_host::run(builder)`); the identity-adapter hook stays deferred | accepted |
| [0053](0053-data-plane-enablers-query-negotiation-binary.md) | Data-plane enablers for the customizable-platform substrate: the cross-backend ordered Store **query primitive** (`order_by`/prefix/keyset cursor; backs `GET /v1` + the native `query`) + striped bounded lock map; **`Accept`-based representation negotiation** for native verbs; and **binary/blob object values** (`$blob` content-addressed media, data-plane PUT/GET, `RESTACT_MAX_BLOB_BYTES`, feature `binary-values`) | accepted |
| [0054](0054-discovery-advertised-openapi.md) | Discovery-advertised OpenAPI: an optional `service.openapi` uri-reference + the `openapi-document` feature token, and the reference host serves a generated OpenAPI 3.1 document at `/openapi.json` (one path per deployed verb, built from the shared `service_config_json` + `verb_descriptor_redacted` so it never drifts from — or reveals more than — unauthenticated discovery; permissive per-verb input schemas stay a tracked gap) | accepted |
| [0055](0055-operator-supplied-openapi-base.md) | Operator-supplied OpenAPI base document (`RESTACT_OPENAPI_SPEC`): the host MERGES an operator-authored base with the ADR-0054 generated parts on every `/openapi.json` request — `x-restact` + each verb's descriptor always stay live, a documented-and-deployed verb keeps the operator's own operation object, and the base is the ONLY source of data-plane documentation (no automated inference); a bad file is fatal at startup | accepted |
| [0056](0056-presentation-verbs.md) | Presentation verbs: server-authored, untrusted-safe UI via a host-owned **component catalog** — a `kind=function` verb with `produces=application/vnd.restact.ui+json` returns a declarative UI document a trusted generic client renders (catalog = trust boundary; no new `VerbKind`; frozen WIT untouched); discovery adds feature `presentation-verbs` + descriptor `role: "view"`; reference client `demo/tabularasa` | accepted |
| [0057](0057-presentation-verbs-normative.md) | Presentation verbs promoted to **normative** (RFC-2119 client conformance requirements); node vocabulary split into the additive-only **UI Catalog Node Types registry** (`registries/ui-catalog-nodes.md`, 18 provisional nodes, Specification Required, field contracts from a two-implementation divergence audit); tabularasa client = conformance reference, demo `app.js` = minimal example; IANA adds the registry + `application/vnd.restact.ui+json` + feature `presentation-verbs` | accepted |
| [0058](0058-ui-catalog-v0.2.md) | UI catalog v0.2: seven new provisional nodes (`tabs`, `accordion`, `progress`, `meter`, `image`, `upload`, `slideshow`) + typed form inputs with advisory constraints, `action`/`form.submit` `confirm`, client-side `table` sort/pagination/row links (normative comparison rule), `page.refresh` polling (≥5s clamp); two new registry-wide rules (**path rule** — scheme-free same-origin object paths, and **advisory-validation** — server MUST validate, no author regex); `upload` = first feature-gated node (`binary-values`, now IANA-seeded); `wizard` cut (only no-precedent item), `image.link` added (`card.link` contract); docs-only — no WIT/host change | accepted |
| [0059](0059-ui-catalog-v0.3-subscribe.md) | UI catalog v0.3: `page.subscribe` — an optional `string[]` of object paths used strictly as an SSE invalidation signal (gated on `event-subscriptions`, path-rule-validated before any stream opens, re-invoke-only — names/payloads never interpreted or rendered; MAY cap, MUST honor the first valid entry; page-scoped; independent of `refresh`, which becomes the time-based fallback); anchor-topic authoring pattern for collection views; the I-D pins auto-published system event names to the lifecycle hook names (`onCreate`/`onChange`/`onDelete`; auto-publish stays MAY); driven by tabularasa ADR-0006; docs-only — no WIT/host change | accepted |
| [0061](0061-atomic-conditional-writes-and-cas.md) | Atomic conditional writes + a verb-tier per-property compare-and-swap: the data-plane `If-Match` check moves INSIDE the object write lock so a single-resource check-and-write is one atomic CAS (feature `atomic-conditional`; two racing conditional writers → exactly one `204` + one `412`, all backends + isolation), and an additive `object.set-at-if`/`obj.setAtIf` per-property CAS (write iff the current value equals an expected value, `none` = create-if-absent; always a synchronous commit; feature `object-cas`) gives verbs a lost-update-free read-modify-write retry loop over JSON-encoded collection state; spec amends §Consistency (best-effort stays for servers without the token), frozen `world.wit` untouched | accepted |

0001–0004 were decided at planning time (2026-05-28). 0005–0011 capture the expanded
"user-built environments" design (LambdaMOO/Second-Life-grade), decided 2026-05-29; they are
additive (0001's GET-invokes-a-function still stands — 0006 extends addressing rather than
reversing it). The system-field prefix is `$` (ADR-0011, confirmed). 0016–0019 record Phase 4
reference-host decisions (persistence, auth depth, isolation, the process-isolation backend).
