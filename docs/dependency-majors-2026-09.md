# Dependency major-release audit — 2026-09-15

A record of **every direct dependency, in every manifest, that has a newer major (or
semver-incompatible 0.x) release available**, what was done about it, and what the new major would
buy REST/ACT if it were taken. Written during the 2026-09 dependency-currency pass
(`chore/deps-2026-09`), which took every semver-compatible update across all ten lockfiles and moved
the toolchain to `stable` = **1.98.1**.

**Rebased 2026-09-15** onto `main` at `dcec88f5`, after the five dependency PRs that were in
flight while this audit ran had all landed (#122 rustls 0.23.45 + the cargo-minor-patch group, #116
rmcp, #113 getrandom, #114 sha2 + hmac, #125 sqlx). Six rows below changed as a result and are marked
**resolved on main**; the root `Cargo.lock` was re-resolved from main's and the currency pass re-run
on top, with the 24 h cooldown re-checked against everything published in the intervening day.

This is a point-in-time audit, not a living document. Re-run it rather than editing it.

## How the list was produced

`cargo update --breaking` is still nightly-only on 1.98, so the enumeration is the intersection of
two independent methods, which agreed exactly:

1. `cargo update --verbose`'s `Unchanged <crate> vX (available: vY)` lines — every package in a
   lockfile whose newest release falls outside the current requirement. This covers transitive
   packages too, but only for the ten workspaces that have a committed `Cargo.lock`.
2. `cargo outdated --root-deps-only` in all sixteen manifests, including the five `examples/*`
   components that carry **no** lockfile (`identity-probe`, `lifecycle-hook`, `obj-probe`,
   `render-html`, `render-pdf`) and are therefore invisible to method 1.

Classes, as used in the table:

- **(a) mechanical** — taken; builds and tests pass with no source change, or a change confined to
  the manifest.
- **(b) code change** — taken, with contained source changes and tests.
- **(c) HOLD** — not taken. Every hold states its reason.

## The table

| Crate | Manifest(s) | From → To | Class | What changed in the app / why held |
|---|---|---|---|---|
| **tower-http** | `host` | 0.6.11 → 0.7.1 | **(a)** | Manifest bump only. The single tower-http item this host constructs is `cors::CorsLayer` (`host/src/lib.rs`'s `cors_layer`), whose API is unchanged; 0.7's breaking changes are all in `compression`/`trace`/`follow-redirect`/`fs`, none of them enabled. Still requires tower 0.5 / http 1 / http-body 1, so axum 0.8 stays compatible; MSRV 1.65 is far under the 1.85 floor. One observable change: `CorsLayer` now **derives** `Vary` from the configuration instead of always sending the three preflight names, so this host (varies on `origin`, fixed method + header lists) now emits `Vary: origin` alone — a correct narrowing, and unrelated to the `Vary: Authorization` the data and invocation planes insert themselves. No test pinned the old three-name string. |
| **pulldown-cmark** | `examples/render-html`, `examples/render-pdf` | 0.12.2 → 0.13.4 | **(a)** | Manifest bump only, in both components. 0.13 adds `Tag`/`TagEnd::{Superscript,Subscript}` and `LinkType::WikiLink` to enums that are *not* `#[non_exhaustive]`, but both components' event walks end in catch-all arms (`other => other` in render-html, `_ => {}` in render-pdf), and the new syntax is gated behind `Options` bits neither sets — so no new event can reach either. Renderer signatures, the feature set and the dependency set are all unchanged. Taken for three parser robustness fixes on an **untrusted-input** path, where in a wasm component a panic is a trap: an out-of-bounds access in `process_mask` (#990), a wikilink panic (#1004), and a `TightParagraph` panic (#1096). |
| **ureq** | `host`, `conformance` | 2.12.1 → 3.4.2 | **(c) HOLD** | Not the "one JWKS fetch" it looks like. ureq is load-bearing at **five** sites: `host/src/oidc.rs` (the auth-TCB JWKS fetch), `host/src/egress.rs` and `host/src/llm.rs` (the SSRF-guarded outbound connector path), `host/src/secrets_openbao.rs`, and `conformance/src/client.rs`. ureq 3 is a ground-up rewrite on `http` 1.x that **removes the `ureq::Error::{Status,Transport}` / `ureq::ErrorKind` enum** that `egress.rs`'s `upstream_reason()` pattern-matches in order to strip URLs out of upstream failure messages — an information-leak guard on an SSRF path, which would have to be re-derived against a different error type where a new variant's `Display` could reintroduce the leak. It also changes redirect defaults (limit 5 → 10, and exhausting it now errors) on paths that deliberately disable redirects, and moves body-size capping and timeouts to new surfaces. That is an ADR with adversarial tests, not a currency sweep. **There is no security urgency:** the TLS posture is byte-for-byte the same story (rustls 0.23 + ring via the `rustls`/`_ring` features + the compiled-in `webpki-roots` Mozilla bundle, no OpenSSL, platform verifier still opt-in), and the `tls` feature is simply renamed `rustls` and is now a *default*. MSRV 1.85 = the workspace floor, so the bump is not blocked by the toolchain. |
| **reqwest** | `mcp` | 0.12.28 → 0.13.5 | **(c) HOLD** | **The only genuinely security-relevant default shift in this audit.** 0.13's `rustls` feature (there is no `rustls-tls` any more) unconditionally pulls `rustls-platform-verifier` — certificate verification moves from the compiled-in `webpki-roots` bundle to the **OS trust store**, with no feature to opt out; `webpki-roots` is gone from the dependency list entirely. The default crypto provider also changes **ring → aws-lc-rs**. Both are defensible-to-better (an internal CA in the OS store just works; system revocation settings are respected), but they are posture decisions for the bridge that carries a caller's bearer token, and they have an operational tail: slim container bases ship no root CAs, so a bridge that worked on 0.12 fails at runtime on 0.13 until `ca-certificates` is installed. Wants an ADR that also decides whether the bridge should keep the host's crypto provider (`rustls-no-provider` + an explicit `CryptoProvider::install_default()` with ring) so the workspace has one implementation. The capped `bytes_stream()` read of a hostile OpenAPI document needs no change; `json`/`stream` are still the right feature names; `query`/`form` became non-default features and may need adding. **Cost of holding:** reqwest 0.12 requires `tower-http ^0.6`, so with the host on 0.7 the graph now carries two tower-http majors until this lands. |
| **wit-bindgen** | `sdk/rust` | 0.44.0 → 0.62.0 | **(c) HOLD** | The 0.44 pin is load-bearing per [ADR-0036](../spec/decisions/0036-rust-guest-sdk.md), and the reason it exists **still holds at 0.62**: the `pub_export_macro` double-emit (a `#[macro_export] macro_rules!` plus a sibling `pub use` of the same name, colliding at the crate root) was verified by diffing `wit-bindgen-rust` 0.44.0 against 0.62.0 — the emission sites (`src/lib.rs`, `src/interface.rs`) are byte-identical, so the bug was never fixed in any of the 18 intervening releases and the module-wrapped `generate!` workaround is still required. Two further reasons to hold: `default-features = false, features = ["macros"]` means something materially different at 0.62, where default features grew to include **live** `std` and `bitflags` gates (WIT `flags` types generate against a re-exported `bitflags`), so the current line would likely fail to build; and `wit-bindgen-rt` — which all seven non-SDK example components depend on directly — no longer exists as a separate crate, having been absorbed into `wit-bindgen/src/rt/`. Whether any of the 18 releases perturbs the frozen `rest-act:plugin@0.1.0` ABI cannot be settled from release notes (the repo has no changelog); it needs a build-and-diff of the emitted component. Note `wit-bindgen-rt` itself is **already current** at 0.44.0 — that is the newest published version of that crate. |
| **rquickjs** | `examples/js-runner` | 0.12.2 → 0.13.0 | **resolved — the TCB task ran** | Done as its own reviewed TCB change (branch `deps/rquickjs-0.13`), not by a currency sweep — see the `examples/js-runner/Cargo.toml` header for why the pin is exact and the feature set trimmed (`rust-alloc`/`allocator` silently no-op `Runtime::set_memory_limit`). |
| **wasmtime**, **wasmtime-wasi** | `host` | 48.0.2 → 49.0.0-rc.1 | **(c) HOLD** | **There is no stable 49** — `49.0.0-rc.1` (2026-09-05) is the only 49 on crates.io; stable is expected 2026-09-20 on Wasmtime's monthly calendar. Two reasons to stay past that date: **48 is an LTS** (every release that is a multiple of 12; 24 months of security backports) whereas 49 gets **2 months**, and for a capability-sandboxed component host "security fixes are backported" is the point of the pin; and 49 raises its required rustc to **1.96**, which would force the workspace floor from 1.85 up 11 minors. The 49.0.0 notes list no `Fixed` section and no advisories. Two `Changed` entries do reach this host and would need re-baselining whenever it is taken: fuel for bulk operations is now consumed *after* the operation (a failed large `memory.grow` no longer traps on fuel), and `Config::operator_cost` now applies to constant expressions and the synthesized `start` call (no effect at the default cost of 1, which is what this host uses). Nothing in 49 touches the pooling allocator or epoch interruption. Revisit at 60, the next LTS, unless a named capability becomes load-bearing. |
| **getrandom** | `host` | 0.2.17 → 0.4.3 | **resolved on main** | Was in flight as its own PR while this audit ran; **landed on main as #113** (`411d5ac`, which also pinned the async-op suffix randomness) and arrived here with the rebase. Not this branch's work. |
| **sha2** | `host` | 0.10.9 → 0.11.0 | **resolved on main** | **Landed on main as #114** (`9e43fc6`, with the digest 0.11 adaptation); arrived here with the rebase. |
| **hmac** | `host` | 0.12.1 → 0.13.0 | **resolved on main** | **Landed on main as #114**, the same commit as sha2. |
| **sqlx** | `host` | 0.8.6 → 0.9.0 | **resolved on main** | **Landed on main as #125** (`17c90cb`, the `SqlSafeStr` adaptation); arrived here with the rebase. |
| **rmcp** | `mcp` | =2.1.0 → =3.1.4 | **resolved on main** | **Landed on main as #116** (`c09c52f`), which took `mcp/`'s exact pin from `=2.1.0` to `=3.1.4` to match the host's, plus `ee800b1` removing the now-wrong "different major version than `mcp/`'s own" comment from `host/Cargo.toml`. The workspace now carries **one** rmcp. |
| **rmcp** | `host` | 3.1.4 → 3.3.0 *(semver-compatible)* | **(c) HOLD — now enforced by the manifest** | Before the rebase this was a deliberate manual pin-back: `cargo update` took the host's `^3.1` to 3.3.0, and [ADR-0093](../spec/decisions/0093-remote-mcp-facet.md) plus the manifest comment both name 3.1.4. Since #116 landed, `mcp/`'s `=3.1.4` holds the whole workspace at 3.1.4 on its own — Cargo resolves one version per major — so the hold is now structural rather than hand-maintained. |
| **rustls** | `host` (dev-dep) | 0.23.40 → 0.23.45 *(semver-compatible)* | **resolved on main** | During the audit 0.23.45 was 14 h old, inside the 24 h cooldown, so it was pinned back to 0.23.44 and `cargo deny check` reported **RUSTSEC-2026-0285** on this branch. **#122 has since landed 0.23.45 on main** (`ec286d3`), the rebase took it, the manual 0.23.44 pin-back was dropped, and the advisory is cleared — `cargo deny check` is now fully clean on every manifest. |
| **zlib-rs** | transitive (via `flate2`) | 0.6.7 → 0.6.8 | **(c) HOLD — cooldown** | The only live cooldown pin-back after the rebase. 0.6.8 was published **51 minutes** before the re-run, so the lock is held at 0.6.7 (2026-08-03). *(The pre-rebase cooldown pin-backs have all dissolved on their own: **quinn** 0.11.12 and **quinn-proto** 0.11.18 were <24 h old during the first pass and pinned back to 0.11.11 / 0.11.17, but are now past 24 h and taken at latest.)* |

### Transitive majors taken automatically

`cargo update` moves a transitive package across a major when a parent's requirement permits it.
Six did so here. None is a direct dependency of any manifest in this repo, and none reaches
REST/ACT's own compiled code:

| Crate | From → To | Pulled by | Note |
|---|---|---|---|
| shlex | 1.3.0 → 2.0.1 | `cc` (build-dep) | 2.0 removed the nul-byte-unsafe `join`/`quote` (RUSTSEC-2024-0006) and an unsound `DerefMut`. Internal to `cc`'s flag parsing. |
| syn | 2.0.117 → 3.0.5 *(added alongside 2.0.119)* | ~33 proc-macro crates | A large syntax-tree revision that only bites crates authoring proc macros; nothing here depends on `syn` directly, and none of our dependencies exposes `syn` types in a public API. Both majors coexist until every proc-macro dependency migrates — the cost is cold-build time, not correctness. |
| serde_derive_internals | 0.29.1 → 0.30.0 | `schemars_derive` | Single consumer, entirely internal to its attribute parsing; bumped because `schemars_derive` moved to syn 3. |
| zstd-sys | 2.0.16 → 2.1.0 | `zstd` ← `zstd-safe` ← `wasmtime-internal-cache` | Bundled zstd C stays 1.5.7 and the pre-generated bindings are byte-identical. Two metadata changes: `bindgen` left the default features (a build-time improvement — no libclang), and the declared licence changed `MIT/Apache-2.0` → **BSD-3-Clause**. BSD-3-Clause is already in `deny.toml`'s allowlist, so the licence gate is unaffected. |
| redox_syscall | 0.8.1 → 0.9.4 | `tempfile` (Redox only) | Not a target this project builds for. |
| zeroize_derive | 1.4.3 → 1.5.0 | `zeroize` | Derive-macro crate; `zeroize` itself moved 1.8.2 → 1.9.0 within its major. |

## Product-improvement opportunities

Concrete capabilities the newer majors add that REST/ACT could use. Numbered so DEFERRED.md rows can
cite them. Ordered roughly by value to the host.

**O1 — `tower-http`: total-transfer body deadlines (`DeadlineBody`, `RequestBodyDeadlineLayer`,
`ResponseBodyDeadlineLayer`).** *Available now — 0.7.1 is on this branch.* The host today bounds
total client-visible request time with its own axum middleware (`RESTACT_REQUEST_TIMEOUT_MS`, with a
deliberate exemption for SSE subscribe) and caps in-flight requests with
`tower::limit::GlobalConcurrencyLimitLayer`. Neither bounds a **body transfer**. tower-http draws the
distinction explicitly: `TimeoutBody` resets its deadline on every frame, so a client trickling one
byte at a time never trips an idle timeout, while `DeadlineBody` caps the total transfer. A
slowloris-style verb upload is exactly that shape. Additive — keep the existing layer, add a body
deadline.

**O2 — `tower-http`: `CsrfLayer`, stateless cross-origin protection.** A port of Go 1.25's
mechanism: `Sec-Fetch-Site` plus an `Origin` allow-list with an `Origin`/`Host` fallback, and **no
per-request token state** — nothing to store, nothing to replicate across nodes. The host already
maintains a CORS origin allow-list (`RESTACT_CORS_ALLOW_ORIGIN` → `cors_layer`) and could reuse it to
reject cross-origin *state-changing* requests, which CORS itself does not do: CORS governs whether a
browser reveals a response to script, not whether the request executes. Worth an ADR on interaction
with the existing sub-token `null` origin path (`sub_tokens::null_origin_allowed`).

**O3 — `ureq` 3: structural hardening of the auth-TCB JWKS fetch.** Four items, each replacing
something currently hand-rolled or absent: `https_only(true)` makes it structurally impossible for an
operator-supplied `RESTACT_OIDC_JWKS_URL` with an `http://` scheme to be honoured (today that needs a
hand-written scheme check); `max_response_header_size` (64 KiB default) bounds header size, which
ureq 2 does not expose at all; nine per-phase timeouts (`timeout_recv_response`, `timeout_recv_body`,
`timeout_connect` now covering the TLS handshake, …) catch an IdP that trickles headers without
having to make a global timeout aggressive enough to break slow-but-honest ones; and
`max_redirects(0)` with `max_redirects_will_error()` makes "a JWKS fetch follows no redirects, and
errors if asked to" both expressible and the default. `middleware()` additionally gives the TCB fetch
a clean insertion point for audit logging, and `BodyBuilder` lets the OIDC unit tests construct
response bodies without standing up a fixture server. Gated on the ureq hold above.

**At this bump, re-derive `jwks_url_is_secure` (`host/src/lib.rs`).** Its premise is ureq-2-specific:
ureq 2 always parses the target with the `url` crate and dials `url::Url::host()`; ureq 3 makes `url`
optional and dials `http::Uri`'s host instead (`ureq-3.4.2/src/unversioned/transport/connect.rs:92`)
— a different parser, with its own authority-splitting rules this function does not consult. Do not
assume the two agree; re-run the same differential check (F1, `review-F1.md`) against whatever
`http::Uri` accepts before trusting the function unchanged.

**O4 — `ureq` 3: per-request `TlsConfig`.** Per-call trust anchors, e.g. pinning an internal IdP's CA
without changing the process-wide root store. Not expressible in ureq 2's feature-flag model.

**O5 — `reqwest` 0.13: `ClientBuilder::read_timeout`.** A per-read-operation bound, which is exactly
the right shape for the bridge's capped `bytes_stream()` read of a possibly-hostile OpenAPI
document. A total deadline forces a choice between "generous enough for a large legitimate document"
and "tight enough to stop a trickler"; a per-read timeout does not. Directly strengthens an existing
hostile-input path. Gated on the reqwest hold.

**O6 — `reqwest` 0.13: `ClientBuilder::unix_socket(path)`.** Lets the verbsmith bridge reach a
co-located host over a Unix socket instead of loopback TCP, removing a listening port from the attack
surface and making filesystem permissions the access control. For a bridge whose job is talking to
one local host this is a genuine reduction. Also `ClientBuilder::retry` (a first-party retry policy,
easy to get subtly wrong by hand — retrying non-idempotent verbs, no jitter) and `tls_certs_merge()`
(add an internal CA *alongside* the platform store rather than replacing it, which 0.12's feature
model could not express).

**O7 — `wit-bindgen`: generate bindings in `build.rs` and sidestep the `pub_export_macro` bug
entirely.** 0.62 makes `RustWasm` public and adds
`RustWasm::generate_to_out_dir(world) -> Result<PathBuf>`, which writes the bindings to `OUT_DIR` and
emits `cargo:rerun-if-changed=wit/`. Because the proc macro is not involved, the double-emit that
ADR-0036 works around by wrapping `generate!` in a module cannot arise — the SDK would control where
generated items land directly. This is the most interesting single item in the audit for
`sdk/rust`, and it is the thing that would make the 0.44 pin releasable rather than permanent.
Needs `[build-dependencies] wit-bindgen-rust`.

**O8 — `wit-bindgen`: async, streams and futures for verbs.** Substantially rebuilt across
0.45–0.62: an adapter implementing `futures::Stream`, inter-task wakeups, generated futures made
`Send`, bounded read/write lengths, and the `'static` constraint dropped from `block_on`. For a verb
SDK this is the difference between "a verb is one synchronous `invoke`" and "a verb can stream a
response body or await a host capability without blocking a worker" — which would reach the
protocol's streaming story, so spec-side thinking, not just an SDK bump.

**O9 — `wit-bindgen`: targeted attribute injection and type merging.** `additional_type_attributes` /
`additional_member_attributes` put `#[derive(Serialize)]` or `#[non_exhaustive]` on *selected*
generated types, removing the need to shadow a generated type with a hand-written mirror.
`merge_structurally_equal_types` collapses structurally identical types to one definition with
aliases, "which avoids clone when converting between types that are structurally equal, which is
useful when import and export the same interface" — directly applicable to an SDK whose six
feature-gated worlds share type shapes. Also `map_type` (generate `HashMap`/`BTreeMap` for WIT
`map`) and custom Rust types for `list` (e.g. `Bytes` instead of `Vec<u8>`).

**O10 — `pulldown-cmark` 0.13: wikilinks as the object-reference syntax.** *Available now — 0.13.4
is on this branch, opt-in and therefore inert until enabled.* `Options::ENABLE_WIKILINKS` plus
`LinkType::WikiLink { has_pothole }` gives `[[Page]]` / `[[Page|label]]`, with the piped/unpiped
distinction exposed to the renderer. For a server whose documents live in a tree of named objects
that is the natural authoring syntax for "link to another object by name": the render verb resolves
the target against the object store, and `has_pothole` says whether the author supplied display
text. Upstream ships an `examples/normalize-wikilink.rs` showing the resolution callback. Opt-in, so
it cannot change existing content. `ENABLE_SUPERSCRIPT`/`ENABLE_SUBSCRIPT` similarly allow footnote
markers and chemical/mathematical notation without inline HTML, which `render-html` has to escape
anyway.

**O11 — `wasmtime` 49: `Component::same`.** Cheap identity comparison of two `Component` handles, for
a host that caches compiled components and wants to assert cache identity without re-hashing bytes.
Minor, and not on its own a reason to leave the 48 LTS.

**O12 — repo hygiene, found during the audit, not a dependency bump.** Two things:
(i) `host/Cargo.toml` enables `tower-http`'s **`timeout`** feature, but nothing constructs a
tower-http timeout — `host/src/lib.rs` deliberately uses its own axum middleware instead ("A custom
timeout instead of tower_http's blanket one, so a long-lived SSE subscribe … is EXEMPT"), and the
concurrency cap comes from `tower::limit`. The feature and the comment above it both claim a use that
does not exist; the feature can be dropped once someone confirms it against O1 (which *would* use
tower-http's body layers). (ii) CI has **no `actions/setup-node` step** — `node --test
site/play.test.mjs` and `scripts/oidc-test.sh` run on whatever node the `arc-restact` runner image
ships, so the `mise.toml` added by this pass pins local dev only and cannot by itself keep local and
CI in step.

**O13 — five committed `bindings.rs` files have drifted from the canonical `wit/`.** Found
incidentally: building the example components (`scripts/build-examples.sh`) regenerates
`examples/{identity-probe,lifecycle-hook,obj-probe,render-html,render-pdf}/src/bindings.rs`, and the
result differs from what is committed — 468 insertions, 82 deletions across the five. The delta is
real content, not a producer string: updated WIT doc comments (e.g. `set-at-if`'s refusal under the
`atomic-invocation` consistency level) and roughly 66 lines of added generated code, i.e. interface
methods that exist in `wit/` but are invisible in the committed bindings. **This predates the 2026-09
audit and is unrelated to it** — three of the five components do not depend on any crate this pass
touched, and the bindings are generated from `wit/`, not from any dependency. The regenerated files
were therefore **reverted** rather than committed here: resyncing generated code for protocol
interfaces this pass did not audit would smuggle a semantic change past a dependency review. Note
that **no guard catches this** — `make plugins-check` runs `git diff --exit-code` over `plugins/`
only, and no CI step asserts the bindings are in sync, so the drift is silent. Resyncing them is its
own task: regenerate, read the delta against `wit/`, and add a drift guard so it cannot recur.

## What was NOT done, deliberately

- **`cargo fmt`.** This codebase is intentionally not rustfmt-formatted — `.github/workflows/ci.yml`
  says so at the top and runs no `cargo fmt --check` step; clippy is the enforced style gate. Under
  rustfmt 1.98.1 a `cargo fmt --all --check` reports **1,091 diff sites across 49 files**, which is
  the documented expectation ("default rustfmt would rewrite ~every function in every file"), not a
  regression. Reformatting remains a separate deliberate decision.
- **The REST/ACT standard.** No change to `spec/`, `openapi/` or `wit/`. Nothing in this pass was
  spec-visible; had a bump forced a spec change it would have been held.
- **Host security behaviour.** The one bump with an observable HTTP-surface effect is tower-http's
  narrowed CORS `Vary`, described in the table.
