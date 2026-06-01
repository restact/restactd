# Deferred work

Items intentionally left for later, with *why* and *where they plug in*. Tracked here so they are
explicit, not silently dropped. (Cross-tenant process isolation — previously the top item — is being
implemented; see [ADR-0018](spec/decisions/0018-per-tenant-isolation.md) and
[ADR-0019](spec/decisions/0019-process-isolation-backend.md).)

## Security / production hardening

| Item | Why deferred | Where it plugs in |
|---|---|---|
| **RS256 + JWKS / OIDC discovery** | The auth *model* (bearer-JWT → principal → MOO policy → runs-as-caller) is implemented and enforced with **HS256 + a shared secret**, so CI exercises the whole path without an IdP. RS256 needs JWKS fetch + key caching + a real issuer to test against. | Additive, behind the existing `auth::authenticate()` seam — the key/algorithm, not the security logic. |
| **Cryptographic signing + transparency log** | Content-addressing + a provenance record (hash, uploader, source type, upload time) are done (tamper-evidence). Sigstore-style signing + a Rekor-style log need external infrastructure. | The content-addressed `Store` (ADR-0016): add a signature + transparency entry alongside each blob; verify before deploy. |
| **Canonical policy matchers** (`role:`/`group:`/`scope:`/`claim:`) | ADR-0007 explicitly says "define rich, implement a subset." The MOO subset (owner + per-action public/owner) is enforced and covers the flagship cases. | Behind the same `Policy::allows()` API in `host/src/policy.rs`. |
| **Vendored QuickJS C CVE watch** | The JS runner ([ADR-0024](spec/decisions/0024-js-scripting-embed-interpret.md)) is the untrusted-code TCB and embeds QuickJS **C** via `rquickjs-sys` (a recurring CVE surface). `cargo-audit`/RustSec advisories cover the Rust crates but **not** the bundled C, so a QuickJS CVE will not trip the `cargo-deny` job — it needs a periodic manual check of the QuickJS version `rquickjs-sys 0.12.0` vendors against upstream QuickJS / quickjs-ng security fixes, bumping the pin when one lands. The wasmtime sandbox + fuel/epoch/memory limits contain a QuickJS memory bug to the guest, so this is hardening, not an open hole. | `deny.toml` (advisories) + the CI audit job cover the Rust tree; add a calendar/issue reminder to diff the vendored QuickJS version on each `rquickjs` bump. The future `script` WIT import doesn't change this — QuickJS stays the interpreter. |

## Protocol features (optional in the draft)

| Item | Why deferred | Where it plugs in |
|---|---|---|
| **Events / triggers / scheduling** | A whole optional feature (server-initiated invocation: lifecycle hooks, subscriptions, schedules). The draft and [ADR-0014](spec/decisions/0014-events-triggers-scheduling.md) **reserve its wire format for a future profile**; a conformant server need not implement it. | New `event` capability interface (publish) + subscription/schedule resources; runs through the existing invocation path with the registrant's attenuated authority. |
| **`profile-interaction` example** | The flagship social-media demo depends on events/triggers (above). Its *authority mechanics* (owner code, visitor can't act as owner) are already proven by `scripts/auth-test.sh`. | Once events land, an `onEnter`/`onPoke` lifecycle hook + a visitor-facing verb. |
| **Non-`application/wasm` source languages** | **JavaScript is now IMPLEMENTED** ([ADR-0024](spec/decisions/0024-js-scripting-embed-interpret.md)): the host stores the uploaded script as the verb's source and **interprets** it through a shared embedded-QuickJS runner component (no per-upload compilation), so it runs in the same sandbox/limits with the same capabilities as a wasm verb; discovery advertises `source-languages` + `acceptedSourceLanguages`. **Server-side Rust (AOT) source compilation remains deferred** — unlike interpreting JS, it requires compiling untrusted source on the server, which needs a *sandboxed compiler* (container/microVM build step) before it is safe. | Rust/TinyGo/C: a sandboxed build step in the deploy pipeline producing a `rest-act:plugin@0.1.0` component ([source-languages registry](spec/registries/source-languages.md)); `415` if unsupported. A future refinement of the JS tier: replace the in-band script *frame* (passed through `invoke(payload)`) with a small **additive, separately-gated `script` WIT import** (same package, the way `object` was added), making the runner's source hand-off a first-class host call. |
| **Collections, JSON:API representation, active-property (accessor) dispatch** | Advertised-optional features (draft §Collections, §Representations, §Active Properties) not needed by the conformance core; the host advertises only what it implements. | New advertised `featureToken`s + handlers; accessors reuse composition + the verb-property model already built. |
| **Object-data capability: writes beyond `this`, listing** | The `object` interface ([ADR-0023](spec/decisions/0023-object-data-capability.md)) ships `get`/`set` on the bound object (`this`) **and `get-at`** (read an ancestor / other ACL-permitted path) — implemented, gated, tested. Arbitrary-path writes (`set-at`, the confused-deputy case), `list` (enumerate children/properties), and binary (non-UTF-8) property values are the next increments. | `set-at` needs cross-object write-policy intersection; `get-at` already uses `registry.resolve_property`. |
| **Full object-level policy for the data plane** | **First-writer-owns** is now implemented: the first data-plane writer is recorded as the object's owner (`$owner`, a host-managed reserved field), and an *undeclared* property is writable only by that owner — so undeclared object data is no longer world-writable under auth (transparent in anonymous-open mode). A full canonical *object* policy (transfer/grant ownership, public-write opt-in, owner read-gating) ties into the canonical policy model ([ADR-0007](spec/decisions/0007-authorization-policy-with-moo-profile.md)) and is the remaining increment. | Extend object data with a canonical policy alongside `$owner`. |
| **Object-data performance: large blobs + lock map** | Lazy shared-load (skip `@shared` when no shared prop) and a GET-function `ETag`/`304` are now implemented. Remaining: a per-property write still rewrites the whole object map (split large blob values into their own keys), and the `lock_for` map is unbounded (striped/LRU eviction). Acceptable at current scale. | Per-key store layout for large values; striped/LRU `lock_for`. |
| **Atomic-invocation / transactional data consistency** | The component data path is last-writer-wins per property, consistent with the host's advertised `conditional` level ([ADR-0013](spec/decisions/0013-consistency-and-transactions.md)); cross-tree atomicity is not provided. | A higher advertised consistency level + a per-tree write journal; out of scope for the in-process / per-key-lock model. |

## Tooling / ecosystem

| Item | Why deferred | Where it plugs in |
|---|---|---|
| **Reusable `restact-sdk` guest crate** | The Rust authoring pattern works today (the `cargo-component` examples are the reference). A reusable wrapper (a `Verb` trait + `log`/`compose` helpers + an `export_verb!` macro) hit a `wit-bindgen` 0.44 snag (`pub_export_macro` double-defines the world cabi macro) — a focused integration task, not shipped broken. | `sdk/rust/` using `wit-bindgen`'s reusable cross-crate export. |
| **Cloud `Executor` backends** (Cloudflare Workers/Platforms, Lambda, Cloud Run, Hyperlight microVM) | Deployment-specific; the in-process and OS-process backends cover the reference posture. | The `Executor` trait (`host/src/executors.rs`) — same seam the process-isolation backend uses. |
| **`wkg` OCI publish of the frozen WIT** | Needs registry credentials. | A release/CI step publishing `rest-act:plugin@0.1.0`. |

## Phases

- **Phase 5 — conformance suite**: black-box tests driving any compliant server; the host's ~84
  assertions + the discovery validator are the seed. Runs against any `Executor` backend.
- **Phase 6 — website / playground**.
