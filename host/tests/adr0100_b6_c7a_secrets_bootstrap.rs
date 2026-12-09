//! ADR-0100 B.6 cluster 7a (`host/src/secrets.rs` + `host/src/bootstrap.rs`)
//! -- the `eprintln!` -> `tracing` conversion pins, per
//! the conversion brief's
//! "Conversion rules"/"Per-cluster pins" and
//! the brief's
//! orchestrator rulings, plus the review's fix-round findings (S-1,
//! m-1, m-3, m-4). Tests only -- production (`secrets.rs`, `bootstrap.rs`,
//! `facade.rs`) is now CONVERTED (n-1, the review: this file's own
//! original authoring-time framing, preserved for git-blame history, is
//! stale -- every pin below is GREEN against the current binary).
//!
//! ## Re-inventory (rg-confirmed, `#[cfg(test)]`/comments excluded): 18 sites
//! -- 9 in `secrets.rs`, 9 in `bootstrap.rs`. `host/src/secrets_openbao.rs`
//! has one more `eprintln!`, but it is inside `#[cfg(test)] mod tests` (a
//! live-compose-harness skip message) and outside this cluster's two named
//! files -- not in scope.
//!
//! ## Rule P -- pre-init reachability: **NO for all 18 sites.**
//! `lib.rs::run`'s comment cites a "secrets.rs precedent" for `serve()`-only
//! reachability; this holds:
//! - `run()` calls `telemetry::init` FIRST (`lib.rs:927-930`, `fatal:` +
//!   `exit(1)` on failure), then branches: `RESTACT_WORKER` set -> returns
//!   via `run_worker` WITHOUT ever calling `serve` (`lib.rs:934-936`);
//!   otherwise -> `rt.block_on(serve(builder))` (`lib.rs:940`).
//! - `secrets::open_secrets_backend_from_env` is called exactly once, at
//!   `lib.rs:979`, inside `serve` (`pub(crate)` -- no embedder-visible API
//!   reaches it any other way).
//! - `bootstrap::bootstrap_all` is called exactly once, at `lib.rs:1307`,
//!   also inside `serve` (`pub(crate)`, same reasoning). `POST /admin/reset`
//!   (ADR-0047) re-invokes it, which is reachable only AFTER the router is
//!   built -- later still than `serve`'s own top.
//! - So every site in both files is reachable ONLY after `serve` is entered,
//!   which is ONLY reachable after `telemetry::init` has already succeeded,
//!   and NEVER on the `RESTACT_WORKER` re-exec path. Unlike cluster 6's
//!   `lib.rs::register_route` (embedder-callable on the `HostBuilder` chain
//!   BEFORE `run()`), nothing in `secrets.rs`/`bootstrap.rs` has a
//!   pre-`run()` call path. No site here needs ruling P's allowlist; the
//!   structural `eprintln!`-count pins below expect **zero** survivors in
//!   EITHER file, not "P plus something" the way cluster 6's did.
//!
//! ## Worker stdout (rule 6): N/A -- not worker-reachable.
//! Neither `open_secrets_backend_from_env` nor `bootstrap_all` is called
//! from `run_worker`/`build_worker_executor`, or from anything either of
//! those calls (`rg -n 'open_secrets_backend_from_env|bootstrap_all|bootstrap::'
//! host/src/lib.rs` -- the only two call sites are both inside `serve`,
//! `:979`/`:1307`, confirmed above). No new worker-stdout pin is needed for
//! this cluster (contrast cluster 6's `:333` coordinator line, which IS
//! worker-reachable and so DID need one).
//!
//! ## CREDENTIAL FINDINGS (rule 8, secrets.rs; recorded FIRST per the brief)
//!
//! **Finding 1 -- `secrets_openbao.rs::map_ureq_err`'s `Status` arm echoes
//! the OpenBao SERVER's own HTTP error response body (up to 500 chars)
//! verbatim into the `io::Error` that becomes `{e}` at `secrets.rs:511`
//! (`"fatal: RESTACT_SECRETS_URL OpenBao backend failed its boot check:
//! {e}"`).** `secrets_openbao.rs:305-314`:
//! `io::Error::other(format!("openbao: HTTP {code}: {truncated}"))`. OpenBao
//! is an OPERATOR-run, trusted secrets-manager backend (not a "guest" verb
//! in the ADR-0100 D6 sense), so this stays on the host `restact.secrets`
//! target per the brief's own instruction ("do not paper over it with a
//! guest target, because guest targets still print to stderr") -- but the
//! finding stands regardless of target: an OpenBao deployment that echoes a
//! sensitive detail in an error body (a misconfigured OpenBao policy
//! message, for example) would reach stderr, and, once this cluster lands,
//! the exportable `restact.secrets` target. Pre-existing (this conversion
//! changes nothing about WHAT text `{e}` carries, only how it is emitted --
//! rule 1). ADR-0100 D10 closed this finding: an OpenBao HTTP error now carries
//! only its status and a fixed class, never the response body.
//!
//! **Finding 2 -- a `RESTACT_SECRETS_URL` an operator embeds with userinfo
//! credentials (`https://user:pass@host/mount`, unusual but legal syntax)
//! is echoed verbatim by THREE sites.** `open_secrets_backend_from_env`
//! prints the RAW env value at `secrets.rs:472` (`FatalUnknownScheme`, `{u}`)
//! and `open_openbao_backend` prints it at `:505` (`{url}`, the
//! `open_secrets_backend_from_env`'s own un-parsed `Selection::OpenBao(url)`
//! payload -- the raw env string, not `parse_openbao_url`'s split
//! `base_url`). Additionally, `secrets_openbao.rs::map_ureq_err`'s
//! `Transport` arm (`:312`, `io::Error::other(format!("openbao: {t}"))`)
//! embeds ureq 2.12's `Transport` `Display`, which prints the full
//! CONNECTION-TARGET URL including any userinfo (the same ureq behavior
//! an earlier review's m-2/n-7 already recorded for the OIDC JWKS URL) -- this
//! can surface through `:511`'s `{e}` too, on a connect failure. **This is
//! the operator echoing back a value THEY typed into their own env var** --
//! the same class as every other `{raw}`/`{jwks_url}`-style config-echo
//! line already accepted elsewhere in this host (e.g. cluster 6's
//! `RESTACT_OBJECT_BINDING='{raw}'` warning) -- not a THIRD PARTY's
//! credential reaching stderr. Recorded as a finding per the brief's
//! instruction ("if a value can carry a credential, flag it"), not treated
//! as Blocking: rule 1 forbids changing what these lines print, and the
//! risk is the operator's own typo, not an external leak.
//!
//! No other secrets.rs `{e}`/`{path}` traces to anything beyond: the
//! operator's own `RESTACT_SECRETS_URL`/`RESTACT_SECRETS_MOUNT`/
//! `RESTACT_SECRETS_TOKEN_FILE` env values; `io::Error`s from
//! `std::fs`/`serde_json` -- host/library text, confirmed live below, but
//! **NOT unconditionally true of `serde_json`'s own `Display` as first
//! written here (S-1, the review, fixed in the same round this
//! comment was corrected)**: `read_map`'s `Category::Data` errors
//! (`invalid type`/`invalid value` -- a stored record of the wrong JSON
//! shape) Display the offending content VERBATIM, so they quoted the
//! secret file's own decoded value until this round's fix substituted a
//! position-only message for that one class; `Category::Syntax`/`Eof`
//! never quoted input and are unchanged; and, for the D8 audit
//! line, the HTTP data-plane CALLER's own `object_path`/`principal` (traced
//! next).
//!
//! ## Verdict table
//!
//! | Site | Level | Target | Pre-init | Why |
//! |---|---|---|---|---|
//! | `secrets.rs:439` `"fatal: cannot open RESTACT_SECRETS_URL={path}: {e}"` | ERROR | `TARGET_SECRETS` (new) | NO | `fatal:` + `exit(1)`; `{path}` is the operator's own env value (post `file:`-prefix-strip); `{e}` is `FileSecretsBackend::open`'s `io::Error` -- `write_atomic_secure`'s own `fs::OpenOptions`/`fs::rename` errors, or `check_secure_permissions`'s own message (embeds the SAME known path + a computed octal mode) -- host/library text throughout. |
//! | `secrets.rs:443` `"fatal: RESTACT_SECRETS_URL secrets file failed its boot check: {e}"` | ERROR | `TARGET_SECRETS` | NO | `fatal:` + `exit(1)`; `{e}` is `ping()`'s `io::Error` -- `check_secure_permissions` (host text) or `read_map`'s `serde_json::from_slice` error. `Category::Syntax`/`Category::Eof` keep `serde_json`'s own `Display`, `"{msg} at line L column C"` -- a position, never a quoted excerpt (live-confirmed below: `"EOF while parsing a value at line 1 column 0"` for an empty file). **A `Category::Data` error (a stored record of the wrong JSON type) DID quote the secret file's own decoded content verbatim** -- S-1, the review, fixed in this round: `read_map` now substitutes its own position-only message, `"invalid secrets-file record at line L column C"`, for that class only (live-confirmed below: the sentinel pin, `line 1 column 25`, plus its HTTP twin over `data.rs`'s `InvokeError::Unavailable` -> `http_util.rs`'s 503 `detail`). |
//! | `secrets.rs:450-453` (flattened) `"fatal: RESTACT_SECRETS_URL and RESTACT_SECRETS_MOUNT must be set together (ADR-0087 D3) — set both, or neither"` | ERROR | `TARGET_SECRETS` | NO | `fatal:` + `exit(1)`; fully static, no interpolation. |
//! | `secrets.rs:458-466` (flattened) `"fatal: RESTACT_SECRETS_URL selects the OpenBao backend … {{\"value\":…}} …"` | ERROR | `TARGET_SECRETS` | NO | `fatal:` + `exit(1)`; fully static host text (the embedded `{{\"value\":…}}` is the literal JSON shape a client would PUT, not an interpolated value). Reachable only in a build WITHOUT the `openbao` Cargo feature (`decide`'s `openbao_compiled: false` branch) -- the process-level byte pin below is `#[cfg(not(feature = "openbao"))]`-gated to match; the SITE_TABLE structural pin is textual (feature-independent), matching cluster 6's postgres precedent. |
//! | `secrets.rs:471-473` (flattened) `"fatal: RESTACT_SECRETS_URL='{u}' has an unrecognized scheme (expected file: or http(s)://, ADR-0087)"` | ERROR | `TARGET_SECRETS` | NO | `fatal:` + `exit(1)`; `{u}` is the operator's own raw env value (Finding 2). |
//! | `secrets.rs:493-497` (flattened, `#[cfg(feature = "openbao")]`) `"fatal: RESTACT_SECRETS_URL selects the OpenBao backend, but RESTACT_SECRETS_TOKEN_FILE is not set (ADR-0087 D3) — the backend credential is a token FILE, never inline env"` | ERROR | `TARGET_SECRETS` | NO | `fatal:` + `exit(1)`; fully static. |
//! | `secrets.rs:504-505` (flattened, `#[cfg(feature = "openbao")]`) `"fatal: cannot open the OpenBao secrets backend at RESTACT_SECRETS_URL={url} (RESTACT_SECRETS_TOKEN_FILE={token_file}): {e}"` | ERROR | `TARGET_SECRETS` | NO | `fatal:` + `exit(1)`; `{url}` operator env (Finding 2); `{token_file}` operator env (the FILE PATH only -- the token VALUE itself is held only as `Zeroizing<String>` and never reaches this or any other message); `{e}` is `OpenBaoSecretsBackend::open`'s error -- `parse_openbao_url` (host text, echoes `{url}` again) or `read_token_file` (host text: permission/UTF-8/empty-file messages naming the SAME known path, never the token bytes). |
//! | `secrets.rs:511` `"fatal: RESTACT_SECRETS_URL OpenBao backend failed its boot check: {e}"` | ERROR | `TARGET_SECRETS` | NO | `fatal:` + `exit(1)`; `{e}` is `ping()`'s error via `map_ureq_err` -- Findings 1 and 2 above. `#[cfg(feature = "openbao")]`. |
//! | `secrets.rs:658-660` `"secrets-audit: op={op} path={object_path} principal={principal} outcome={outcome} ts={}"` (arg: `crate::store::now_unix()`) | INFO | **`TARGET_GUEST_AUDIT_SECRETS`** = `"restact.guest.audit.secrets"` (new; rule 8 -- see "Ruling" below) | NO | D8's metadata-only audit record -- "everything else" (rule 2: neither a `fatal:`/`error:` failure report nor a `warning:` degraded-condition line; it fires on EVERY outcome, `ok` included). `object_path`/`principal` are traced next; `path={object_path}` is the concrete object path the caller asked to mount, which is why this rides a `restact.guest.`-prefixed target rather than a plain host one. |
//! | `bootstrap.rs:125-126` `"warning: JS runner at {path} sha256 is {actual} but RESTACT_JS_RUNNER_SHA pins {expected}; refusing to register (JavaScript tier disabled)"` | WARN | `TARGET_BOOT` (reused) | NO | Degraded (refuses, tier stays off), not itself the failure report of an operation that was attempted; `{path}` operator env; `{actual}`/`{expected}` are host-computed sha256 hex digests. |
//! | `bootstrap.rs:133` `"warning: could not register JS runtime from {path}: {e}"` | WARN | `TARGET_BOOT` | NO | `{path}` operator env; `{e}` is `register_script_runtime`'s `DeployError` -- traced to `compile_code`'s wasmtime COMPONENT-validation error only (`check_imports`/`put_blob` are the only other `?`-propagated calls in that function, both host text) -- `register_script_runtime` never calls `run_runtime`, so `InvokeError::Guest` can NEVER reach this site (confirmed live below: `"invalid component: failed to parse WebAssembly module: <wasmparser cause>"`, the engine's error chain, control characters made spaces and format characters dropped, capped at 512 characters; for a non-wasm file it quotes that file's first four bytes, and the file is the operator's own artifact, so it stays a HOST target). **Not "always fixed", corrected per the review m-6**: `compile_code`'s `DeployError::DisallowedImport(name)` arm Displays `"disallowed import: {name}"`, where `name` is the WASM COMPONENT's OWN import name (confirmed live below: `disallowed import: c7ar:sentinel/evil@0.1.0`) -- still ruled a HOST target (these are operator-configured artifacts and the mechanism is host validation, not guest output, matching cluster 6's `TARGET_AUTH`/`Jwks` precedent), and `Display` cleans the name (control and format characters dropped), so no line can be forged this way. |
//! | `bootstrap.rs:155-156` `"warning: Python runner at {path} sha256 is {actual} but RESTACT_PY_RUNNER_SHA pins {expected}; refusing to register (Python tier disabled)"` | WARN | `TARGET_BOOT` | NO | Same shape as `:125`. |
//! | `bootstrap.rs:163` `"warning: could not register Python runtime from {path}: {e}"` | WARN | `TARGET_BOOT` | NO | Same trace as `:133` (identical call shape, same `register_script_runtime`) -- including the `DisallowedImport` correction above. |
//! | `bootstrap.rs` `"warning: the {kind} runner at {path} hit the compile CPU limit of {seconds} s (RESTACT_COMPILE_CPU_SECONDS); {tier_state}, raise the limit and restart to register it"` | WARN | `TARGET_BOOT` | NO | The trusted runner's boot compile hit the child's CPU limit. `{path}` is the operator's runner path; `{seconds}` is the host's own configured limit; no guest text. |
//! | `bootstrap.rs` `"warning: the {kind} runner at {path} was stopped at the compile wall-clock limit of {seconds} s, which RESTACT_COMPILE_CPU_SECONDS sets; {tier_state}, raise the variable and restart to register it"` | WARN | `TARGET_BOOT` | NO | Same shape for the wall-clock stop; `{seconds}` is computed from the CPU limit. |
//! | `bootstrap.rs:209` `"warning: could not bootstrap JS example '{route}': {e}"` | WARN | **`TARGET_GUEST_BOOT`** (new; rule 8) | NO | `{route}` is one of this file's OWN hardcoded example routes (`hello:greet`/`whoami:me`/`counters/{id}:increment`), never guest-chosen. **But `{e}` comes from `state.exec.deploy_source(...)`, whose compile-time syntax-check arm is `Err(InvokeError::Guest { message, .. }) => return Err(DeployError::InvalidSource(message))` (`deploy.rs:462`) -- the SAME `Guest`-tagged variant a genuine untrusted verb-deploy failure produces.** `RESTACT_SITE_DIR` is operator-configurable, so the FILE this reads is not guaranteed to be the shipped repo's own `site/examples/hello.js` at runtime; more importantly, the MECHANISM is identical to what a hostile verb upload would produce, and it carries MORE than a source-derived line/column (corrected per the review m-5, live-confirmed below): the JS interpreter echoes the source's own guest-chosen identifiers and string literals VERBATIM, raw newlines included -- `"Error: expecting ';'\n    at verb:1:9\n"` for a broken-syntax fixture, and, for a source whose string literal itself contains a raw `\n`, that byte reaches stderr unescaped too (`"Error: could not load module 'x\nfatal: forged'\n"`). Per rule 8 this is guest-authored text and must ride `restact.guest.boot`, not `restact.boot`. |
//! | `bootstrap.rs:260` `"warning: could not bootstrap Python example '{route}': {e}"` | WARN | `TARGET_GUEST_BOOT` | NO | Identical trace to `:209` (the SAME `deploy_source` path, language-independent) -- `{e}` can carry `InvokeError::Guest`'s message, verbatim identifiers/literals and all (the same m-5 correction). **Now driven live (m-1)**: `register_script_runtime`/`deploy_source` never inspect the wasm's own declared language, only the caller-supplied media-type parameter, so `RESTACT_PY_RUNNER_WASM` accepts the already-mandated JS runner artifact -- a `hello.py` source then runs through the JS parser (confirmed live below: `"invalid source: Error: expecting ';'\n    at verb:1:1\n"`). |
//! | `bootstrap.rs:319` `"warning: could not deploy {route}: {e}"` | WARN | `TARGET_BOOT` | NO | `{route}` is `"docs:renderHTML"`/`"docs:renderPDF"`, hardcoded call-site literals, never guest-chosen; `{e}` is `state.exec.deploy(...)`'s `DeployError` -- `deploy()` (unlike `deploy_source`) validates via `compile_code` (wasmtime COMPONENT validation) ONLY -- it never calls `run_runtime`, so `InvokeError::Guest` cannot reach it either (confirmed live below, same `"invalid component: …"` text as `:133`), but the SAME `DisallowedImport` correction as `:133` applies here too (confirmed live below: `disallowed import: c7ar:sentinel/evil@0.1.0`, both for the docs renderer and, separately, `RESTACT_JS_RUNNER_WASM`/`RESTACT_PY_RUNNER_WASM`/`RESTACT_RENDER_WASM` itself). |
//! | `bootstrap.rs:351` `"warning: could not seed docs/{stem}: {e:?}"` | WARN | `TARGET_BOOT` | NO | `{stem}` is a name from the fixed `SEEDED_DOCS` list (the operator's `RESTACT_DOCS_DIR` supplies content only, never names); `{e:?}` (Debug) is `state.exec.object_put(...)`'s `InvokeError` -- `write_object_props_pre`'s own gate/store errors, never routed through the interpreter (`object_put` calls no `run_runtime`-shaped path at all). **Driven live via the per-owner object cap**: reaching this loop needs `deploy_renderer("docs:renderHTML", …)` to succeed first (the `if !deploy_renderer(...) { return; }` gate), which needs a valid wasm COMPONENT at `RESTACT_RENDER_WASM` (`VERB_COMPONENT`: the `invoke` export, no imports, passes the deploy-time checks). The seed loop no longer reaches a reserved-`@` name (only listed pages are seeded), so the refusal is driven by `RESTACT_QUOTA_OBJECTS=1` with `README.md` and `architecture.md` present: the anonymous bootstrap seeds `README` (sorts first) and `architecture` is refused (confirmed live: `"could not seed docs/architecture: Quota(QuotaHit { dimension: \"objects\", retry_after_secs: None })"`). |
//! | `bootstrap.rs:370` `"warning: could not bootstrap demo from {demo_path}: {e}"` | WARN | `TARGET_BOOT` | NO | `{demo_path}` is the operator's `RESTACT_DEMO_WASM` env value (or its hardcoded default); `{e}` is `bootstrap_demo`'s `anyhow::Error`. **On the DEFAULT boot (no `demo.wasm` built in any of this task's environments) it is always a plain `std::fs::read` `io::Error`** (host text) -- this is the DEFAULT-boot warning T4 (`adr0100_telemetry_boot.rs`) previously exempted. **But `bootstrap_demo` calls the SAME `state.exec.deploy(...)` path as `:319` (`compile_code`-only, never `run_runtime`)** -- the FOURTH `compile_code`-only call site m-6's correction named a count for but did not list (the review round 2, R2-m3(b)): with a genuine component present, `{e}` can equally carry `DisallowedImport` (confirmed live below: `disallowed import: c7ar:sentinel/evil@0.1.0`). |
//!
//! ## Ruling -- `TARGET_GUEST_AUDIT_SECRETS` (orchestrator)
//!
//! This pin file's first draft flagged the D8 audit line's target as an
//! open item and proposed a HOST target, `TARGET_SECRETS_AUDIT` =
//! `"restact.secrets.audit"` (reasoning preserved in git history). The
//! orchestrator overrode that proposal: the line's target is
//! **`TARGET_GUEST_AUDIT_SECRETS` = `"restact.guest.audit.secrets"`**, at
//! INFO -- REJECTED by `export_filter`'s wholesale `restact.guest.`
//! exclusion, not admitted to any exporter.
//!
//! Why: its `path={object_path}` is the concrete object path the caller
//! asked to mount -- exactly the kind of "concrete decoded path" D4's
//! never-list names as excluded from attributes, and, per rule 8, from an
//! exportable MESSAGE too once it can appear there. Cluster 4's own
//! `egress-audit:`/`llm-audit:` precedent (`TARGET_GUEST_AUDIT_EGRESS`/
//! `TARGET_GUEST_AUDIT_LLM`, the review's m-2) already put every
//! D8-style audit line that carries CALLER bytes on a
//! `restact.guest.audit.*` target, distinct from its file's own
//! boot/config-warning target so an operator can silence one independently
//! of the other. `secrets-audit:`'s `path`/`object_path` is precisely that
//! shape of caller-bytes-carrying content, so it follows the same rule as
//! the cluster 4 lines rather than the test-engineer's original, narrower
//! "audit trail, but nothing about it is guest-reachable" reading (which
//! conflated guest-*reachability* with the D4 never-list's actual test,
//! whether the MESSAGE can carry caller-chosen concrete bytes).
//!
//! An operator who silences guest output keeps it with
//! `…,restact.guest.audit=info`, which is already documented (`export_filter`
//! admits at or above INFO on any `restact.guest.audit` sub-target an
//! operator explicitly re-enables via `RESTACT_LOG`, mirroring cluster 4's
//! own documented residual for `restact.guest.audit.egress`/`.llm`).
//!
//! ## Drive-ability
//!
//! **All 18 sites are driven live against the real binary below** (13
//! against the default build, 3 against an `openbao`-featured build, plus
//! the D8 audit line's 4 outcome variants against the default build) --
//! corrected per the review m-1, which found the two sites this pin
//! file's first draft called undrivable (`bootstrap.rs:260`/`:351`, "need a
//! build artifact this worktree does not have") were in fact cheap to
//! drive:
//! - `bootstrap.rs:260` (the Python example): `RESTACT_PY_RUNNER_WASM`
//!   accepts the ALREADY-mandated JS runner artifact just as well as a real
//!   Python runtime -- `register_script_runtime`/`deploy_source` never
//!   inspect the wasm's own declared language, only the caller-supplied
//!   media-type parameter. A `hello.py` source then runs through the JS
//!   parser, producing the same `InvokeError::Guest` shape `:209` does.
//! - `bootstrap.rs:351` (the docs seed): a hand-built component with
//!   only the `invoke` export (`VERB_COMPONENT`, built with the `wat`
//!   dev-dependency already in `host/Cargo.toml`) passes `deploy()`'s link
//!   and export checks with no imports to reject, which is enough to reach the docs-seeding
//!   loop and drive its per-owner object-cap refusal (`RESTACT_QUOTA_OBJECTS=1`, two listed pages).
//!
//! Every driven site now also has a JSON twin (three were previously
//! missing one: the Python SHA-mismatch and registration-failure pins, and
//! `:209`, the one LIVE guest-target site -- `restact.guest.boot` had no
//! runtime assertion before this round), plus a rule-8 sentinel twin for
//! `:209` proving every JSON line carrying a guest-chosen identifier rides
//! a `restact.guest.`-prefixed target.
//!
//! Run with `cd host && RESTACT_REQUIRE_JS=1 cargo test --test
//! adr0100_b6_c7a_secrets_bootstrap -- --test-threads=4` (default features);
//! the `openbao`-gated tests additionally need `cargo test --features
//! openbao --test adr0100_b6_c7a_secrets_bootstrap`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, dead_code)]

/// The test client: 4xx/5xx come back as ordinary responses (ureq 3 would otherwise turn them
/// into an `Err` that drops the body), and no proxy variable is honoured.
fn http() -> ureq::Agent {
    ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into()
}

#[path = "common/site_pin.rs"]
mod site_pin;

#[path = "common/private_tempdir.rs"]
mod private_tempdir;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port to reserve one");
    l.local_addr().expect("local_addr").port()
}

#[path = "support/bound_port.rs"]
mod bound_port;
#[path = "common/shared_compile_cache.rs"]
mod shared_compile_cache;
use bound_port::wait_for_bound_port;
#[cfg(feature = "openbao")]
use bound_port::closed_port;

/// Every ADR-0100 knob this file exercises, explicitly unset on the
/// baseline `Command` so one test's env never leaks into another's
/// expectations by inheritance from the shell (matching every sibling
/// suite's `strip_telemetry_env`).
fn strip_telemetry_env(cmd: &mut Command) {
    cmd.env_remove("OTEL_EXPORTER_OTLP_ENDPOINT")
        .env_remove("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")
        .env_remove("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT")
        .env_remove("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT")
        .env_remove("OTEL_EXPORTER_OTLP_HEADERS")
        .env_remove("OTEL_SDK_DISABLED")
        .env_remove("RESTACT_LOG")
        .env_remove("RESTACT_LOG_FORMAT")
        .env_remove("RESTACT_SECRETS_URL")
        .env_remove("RESTACT_SECRETS_MOUNT")
        .env_remove("RESTACT_SECRETS_TOKEN_FILE")
        .env_remove("RESTACT_JS_RUNNER_WASM")
        .env_remove("RESTACT_JS_RUNNER_SHA")
        .env_remove("RESTACT_PY_RUNNER_WASM")
        .env_remove("RESTACT_PY_RUNNER_SHA")
        .env_remove("RESTACT_SITE_DIR")
        .env_remove("RESTACT_DEMO_WASM")
        .env_remove("RESTACT_RENDER_WASM")
        .env_remove("RESTACT_RENDER_PDF_WASM")
        .env_remove("RESTACT_DOCS_DIR")
        // Example content is opt-in (ADR-0132); these tests pin the bootstrap's own output.
        .env("RESTACT_EXAMPLES", "1");
}

// ── Harness: spawn the real restactd binary, capture its stderr ───────

/// The bound on [`HostProc::stderr_when`]'s condition wait.
const STDERR_WAIT: Duration = Duration::from_secs(30);

/// Condition helpers for [`HostProc::stderr_when`] -- each mirrors one
/// assertion shape used below, so the barrier waits on exactly what the
/// assertion reads.
fn has_line(stderr: &str, expected: &str) -> bool {
    stderr.lines().any(|l| l == expected)
}

fn has_json_message(stderr: &str, expected: &str) -> bool {
    stderr
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .any(|v| v.get("message").and_then(|m| m.as_str()) == Some(expected))
}

/// Barrier twin of [`assert_json_line_masked`] -- masks each candidate
/// line's `message` (via `mask_verb_line_col`, defined further below) before
/// comparing, so [`HostProc::stderr_when`]'s wait condition matches exactly
/// what the assertion reads.
fn has_json_message_masked(stderr: &str, expected: &str) -> bool {
    stderr.lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).any(|v| {
        v.get("message").and_then(|m| m.as_str()).map(mask_verb_line_col) == Some(expected.to_string())
    })
}

struct HostProc {
    child: Child,
    base: String,
    log: Arc<Mutex<Vec<u8>>>,
    _data: tempfile::TempDir,
}

impl HostProc {
    /// F-PORT (ADR-0100 C.10, the review N-1): hands the child a literal
    /// `RESTACT_BIND=127.0.0.1:0` -- no port is reserved-and-dropped by this
    /// harness -- and reads the REAL port the OS chose off the child's own
    /// post-bind boot line (`bound_port::wait_for_bound_port`), the same
    /// mechanism `support/c7a_host.rs::start_in` uses. `free_port()` above
    /// stays, for the deliberately-closed-port controls elsewhere in this
    /// file (e.g. `:1284`).
    fn start(extra_env: &[(&str, &str)]) -> Self {
        let data = private_tempdir::private_tempdir();
        let bin = env!("CARGO_BIN_EXE_restactd");
        let mut cmd = Command::new(bin);
        cmd.env("RESTACT_BIND", "127.0.0.1:0")
            .env("RESTACT_DATA_DIR", data.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        strip_telemetry_env(&mut cmd);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let warm = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
        let mut child = cmd.spawn().expect("spawn restactd");
        let stdout = child.stdout.take().expect("piped stdout");
        let stdout_log = Arc::new(Mutex::new(Vec::new()));
        let stdout_log2 = stdout_log.clone();
        std::thread::spawn(move || {
            let mut stdout = stdout;
            let mut buf = [0u8; 8192];
            loop {
                match stdout.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => stdout_log2.lock().expect("stdout mutex").extend_from_slice(&buf[..n]),
                }
            }
        });
        let stderr = child.stderr.take().expect("piped stderr");
        let log = Arc::new(Mutex::new(Vec::new()));
        let log2 = log.clone();
        std::thread::spawn(move || {
            let mut stderr = stderr;
            let mut buf = [0u8; 8192];
            loop {
                match stderr.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => log2.lock().expect("log mutex").extend_from_slice(&buf[..n]),
                }
            }
        });
        let port = wait_for_bound_port(&mut child, &stdout_log, &log, Duration::from_secs(45));
        let base = format!("http://127.0.0.1:{port}");
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            if http().get(&format!("{base}/healthz")).call().is_ok_and(|r| r.status().is_success()) {
                break;
            }
            if Instant::now() > deadline {
                // Kill and reap this child by its own pid before panicking, so a boot that
                // never turns healthy leaves no orphan behind (restact#544).
                let _ = child.kill();
                let _ = child.wait();
                let so_far = String::from_utf8_lossy(&log.lock().expect("log mutex")).into_owned();
                panic!("restactd did not become healthy in time; stderr so far:\n{so_far}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        warm.warmed(&String::from_utf8_lossy(&stdout_log.lock().expect("log mutex")));
        Self { child, base, log, _data: data }
    }

    fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.log.lock().expect("log mutex")).into_owned()
    }

    /// Review R2-n3 (the settle flake, 7b security round): the
    /// bootstrap lines are written before the bind, but the ASSERTION reads
    /// the reader thread's buffer, which nothing waited for. Poll until
    /// `ready` -- the very condition the caller's assertion keys on --
    /// holds over the buffer's COMPLETE lines (a half-read event can
    /// neither satisfy nor falsify it), bounded by `STDERR_WAIT`. Returns
    /// the text either way, so a condition that never holds fails the
    /// caller's own assertion after the deadline instead of hanging.
    fn stderr_when(&self, ready: impl Fn(&str) -> bool) -> String {
        let deadline = Instant::now() + STDERR_WAIT;
        loop {
            let text = {
                let b = self.log.lock().expect("log mutex");
                let end = b.iter().rposition(|&c| c == b'\n').map_or(0, |i| i + 1);
                String::from_utf8_lossy(&b[..end]).into_owned()
            };
            if ready(&text) || Instant::now() > deadline {
                return text;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn stderr_len(&self) -> usize {
        self.log.lock().expect("log mutex").len()
    }

    fn settle(&self) {
        let mut last = self.stderr_len();
        let mut stable = 0;
        let deadline = Instant::now() + Duration::from_secs(5);
        while stable < 3 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(40));
            let now = self.stderr_len();
            if now == last {
                stable += 1;
            } else {
                stable = 0;
                last = now;
            }
        }
    }

    fn put(&self, path: &str, body: &str) -> u16 {
        match http().put(&format!("{}/v1/{path}", self.base))
            .header("Content-Type", "application/json")
            .send(body)
        {
            Ok(resp) => resp.status().as_u16(),
            Err(e) => panic!("PUT request failed to even get a status: {e}"),
        }
    }

    fn delete(&self, path: &str) -> u16 {
        match http().delete(&format!("{}/v1/{path}", self.base)).call() {
            Ok(resp) => resp.status().as_u16(),
            Err(e) => panic!("DELETE request failed to even get a status: {e}"),
        }
    }

    /// Like `put`, but also returns the response BODY -- needed for S-1's HTTP
    /// twin, which reads a `problem+json` `detail` off a 503.
    fn put_full(&self, path: &str, body: &str) -> (u16, String) {
        match http().put(&format!("{}/v1/{path}", self.base))
            .header("Content-Type", "application/json")
            .send(body)
        {
            Ok(resp) => {
                let status = resp.status().as_u16();
                (status, resp.into_body().read_to_string().unwrap_or_default())
            }
            Err(e) => panic!("PUT request failed to even get a status: {e}"),
        }
    }

    /// Like `put`, but with one extra request header -- needed for R2-m2's
    /// trusted-identity-header principal, so `Principal::label()` returns a
    /// caller-chosen, non-`anonymous` subject.
    fn put_with_header(&self, path: &str, body: &str, header: &str, value: &str) -> u16 {
        match http().put(&format!("{}/v1/{path}", self.base))
            .header("Content-Type", "application/json")
            .header(header, value)
            .send(body)
        {
            Ok(resp) => resp.status().as_u16(),
            Err(e) => panic!("PUT request failed to even get a status: {e}"),
        }
    }
}

impl Drop for HostProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Spawn the real binary, wait for it to EXIT (never binds against a fatal
/// boot refusal), and return `(exit_code, stderr)` -- mirrors cluster 6's
/// own `run_to_exit`, including its M-5 fix (join the reader thread rather
/// than sleeping a fixed duration, which can truncate captured stderr under
/// gate load).
fn run_to_exit(extra_env: &[(&str, &str)], deadline: Duration) -> (Option<i32>, String) {
    let data = private_tempdir::private_tempdir();
    let bin = env!("CARGO_BIN_EXE_restactd");
    let port = free_port();
    let mut cmd = Command::new(bin);
    cmd.env("RESTACT_BIND", format!("127.0.0.1:{port}"))
        .env("RESTACT_DATA_DIR", data.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    strip_telemetry_env(&mut cmd);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let _first_compile = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
    let mut child = cmd.spawn().expect("spawn restactd");
    let mut stderr_pipe = child.stderr.take().expect("piped stderr");
    let log = Arc::new(Mutex::new(Vec::new()));
    let log2 = log.clone();
    let reader = std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match stderr_pipe.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => log2.lock().expect("log mutex").extend_from_slice(&buf[..n]),
            }
        }
    });
    let end = Instant::now() + deadline;
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break status;
        }
        if Instant::now() > end {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            let so_far = String::from_utf8_lossy(&log.lock().expect("log mutex")).into_owned();
            panic!("restactd did not exit within {deadline:?}; stderr so far:\n{so_far}");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    reader.join().expect("reader thread panicked");
    let text = String::from_utf8_lossy(&log.lock().expect("log mutex")).into_owned();
    (status.code(), text)
}

/// Mask ONLY the OS-dependent digit run inside `(os error N)` -- "mask
/// digits only" (pin brief item 2), narrower than a blanket digit mask so
/// a path containing digits (a tempdir suffix) is never disturbed.
fn mask_os_error_code(s: &str) -> String {
    const NEEDLE: &str = "(os error ";
    if let Some(i) = s.find(NEEDLE) {
        let after = &s[i + NEEDLE.len()..];
        if let Some(j) = after.find(')') {
            let mut out = String::new();
            out.push_str(&s[..i + NEEDLE.len()]);
            out.push('#');
            out.push_str(&after[j..]);
            return out;
        }
    }
    s.to_string()
}

/// Mask ONLY the digits of the D8 audit line's trailing `ts=<unix-seconds>`
/// -- everything else in `secrets-audit: op=… path=… principal=… outcome=…
/// ts=…` is deterministic given a fixed request. the review's R2-B1(b)
/// named the failure mode a naive "mask everything after the last known
/// prefix" invites (a byte appended past the mask point passes silently) --
/// this instead requires the tail to be ALL DIGITS and nothing else, so a
/// field appended after `ts=<digits>` is NOT swallowed by the mask.
fn mask_audit_ts(line: &str) -> String {
    match line.rsplit_once(" ts=") {
        Some((head, ts)) if !ts.is_empty() && ts.bytes().all(|b| b.is_ascii_digit()) => {
            format!("{head} ts=<TS>")
        }
        _ => line.to_string(),
    }
}

/// Mask ONLY the digit runs of an interpreter-produced `at verb:<line>:<col>`
/// suffix -- "mask digits only" (pin brief item 2), same discipline as
/// [`mask_os_error_code`]. The QuickJS-family parser's reported column (and,
/// in principle, line) is a property of the INTERPRETER BUILD, not of the
/// behavior under test: two js_runner.wasm binaries built from different
/// commits of `examples/js-runner` can report different columns for the
/// byte-identical syntax error (observed live: a runner built from a sibling
/// checkout reported `at verb:1:27`/`at verb:1:5` where this worktree's own
/// build reports `at verb:1:9`/`at verb:1:1` for the same two fixtures).
/// Everything else -- the `at verb:` prefix, the separating colon, the
/// trailing newline, and every other byte on the line -- stays exact; only
/// the two digit runs become `#`. An `at verb:` occurrence NOT immediately
/// followed by `<digits>:<digits>` is left untouched rather than mis-masked,
/// so a shape change (not just a digit change) still fails byte comparison.
fn mask_verb_line_col(s: &str) -> String {
    const NEEDLE: &str = "at verb:";
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find(NEEDLE) {
        out.push_str(&rest[..i]);
        out.push_str(NEEDLE);
        let after = &rest[i + NEEDLE.len()..];
        let line_digits = after.bytes().take_while(u8::is_ascii_digit).count();
        let masked = line_digits > 0 && after.as_bytes().get(line_digits) == Some(&b':');
        if masked {
            let after_colon = &after[line_digits + 1..];
            let col_digits = after_colon.bytes().take_while(u8::is_ascii_digit).count();
            if col_digits > 0 {
                out.push_str("#:#");
                rest = &after_colon[col_digits..];
                continue;
            }
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// JSON twin of [`assert_json_line`] for a `message` carrying an
/// interpreter-produced `at verb:<line>:<col>` suffix: masks that suffix
/// (via [`mask_verb_line_col`]) in each candidate line's `message` field
/// before comparing to `expected_message`, which must itself already carry
/// the masked `at verb:#:#` placeholder. This is a presence control, not
/// just a convenience: masking normalizes ONLY an exact `at verb:<digits>:
/// <digits>` shape, so a line whose `at verb:` suffix is missing, malformed,
/// or whose message text differs anywhere else never masks down to
/// `expected_message` and the search below finds nothing -- the same
/// failure a byte-for-byte pin would give.
fn assert_json_line_masked(stderr: &str, expected_message: &str, expected_target: &str, expected_level: &str) {
    assert!(
        expected_message.contains("at verb:#:#"),
        "test bug: expected_message passed to assert_json_line_masked must carry the masked \
         at verb:#:# placeholder, got {expected_message:?}"
    );
    let mut found = None;
    for line in stderr.lines() {
        if line.starts_with("telemetry: off") || line.starts_with("warning: could not bootstrap demo") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if v.get("message").and_then(|m| m.as_str()).map(mask_verb_line_col) == Some(expected_message.to_string()) {
            found = Some(v);
            break;
        }
    }
    let v = found.unwrap_or_else(|| {
        panic!(
            "RESTACT_LOG_FORMAT=json: no JSON line had a (line/column-masked) message == \
             {expected_message:?}; full stderr:\n{stderr}"
        )
    });
    assert_eq!(v["target"], expected_target, "wrong target for {expected_message:?}: {v}");
    assert_eq!(v["level"], expected_level, "wrong level for {expected_message:?}: {v}");
}

fn assert_json_line(stderr: &str, expected_message: &str, expected_target: &str, expected_level: &str) {
    let mut found = None;
    for line in stderr.lines() {
        if line.starts_with("telemetry: off") || line.starts_with("warning: could not bootstrap demo") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if v.get("message").and_then(|m| m.as_str()) == Some(expected_message) {
            found = Some(v);
            break;
        }
    }
    let v = found.unwrap_or_else(|| {
        panic!("RESTACT_LOG_FORMAT=json: no JSON line had message == {expected_message:?}; full stderr:\n{stderr}")
    });
    assert_eq!(v["target"], expected_target, "wrong target for {expected_message:?}: {v}");
    assert_eq!(v["level"], expected_level, "wrong level for {expected_message:?}: {v}");
}

// ═════════════════════════════════════════════════════════════════════════
// secrets.rs -- process-level byte pins, default (non-openbao) build.
// ═════════════════════════════════════════════════════════════════════════

fn bad_path_fatal_prefix(path: &str) -> String {
    format!("fatal: cannot open RESTACT_SECRETS_URL={path}: ")
}

/// Pin brief item 2, site 1: "a bad RESTACT_SECRETS_URL path (fatal: cannot
/// open …)". A `file:` URL whose parent directory does not exist -- no
/// concurrent holder or permissions trick needed.
#[test]
fn b6c7a_secrets_url_nonexistent_parent_dir_fatal_byte_pinned() {
    let bogus_path = "/nonexistent-dir-xyz-c7a-pin/secrets.json";
    let (code, stderr) = run_to_exit(
        &[
            ("RESTACT_SECRETS_URL", &format!("file:{bogus_path}")),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
        ],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(1), "a bad RESTACT_SECRETS_URL must be a fatal boot refusal; stderr:\n{stderr}");
    let expected = format!(
        "{}No such file or directory (os error #)",
        bad_path_fatal_prefix(bogus_path)
    );
    let masked: Vec<String> = stderr.lines().map(mask_os_error_code).collect();
    assert!(
        masked.iter().any(|l| l == &expected),
        "expected the byte-identical line {expected:?}; masked stderr:\n{masked:#?}\nraw \
         stderr:\n{stderr}"
    );
}

#[test]
fn b6c7a_json_format_secrets_url_nonexistent_parent_dir_is_an_error_event_on_restact_secrets() {
    let bogus_path = "/nonexistent-dir-xyz-c7a-pin/secrets.json";
    let (code, stderr) = run_to_exit(
        &[
            ("RESTACT_SECRETS_URL", &format!("file:{bogus_path}")),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
            ("RESTACT_LOG_FORMAT", "json"),
        ],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    let prefix = bad_path_fatal_prefix(bogus_path);
    let found = stderr.lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).find(|v| {
        v.get("message").and_then(|m| m.as_str()).is_some_and(|m| m.starts_with(&prefix))
    });
    let v = found.unwrap_or_else(|| panic!("no JSON line's message started with {prefix:?}; full stderr:\n{stderr}"));
    assert_eq!(v["target"], "restact.secrets", "wrong target: {v}");
    assert_eq!(v["level"], "ERROR", "wrong level: {v}");
}

/// Pin brief item 2, site 2: "a secrets file that fails its boot check" --
/// a 0600 file that EXISTS (so `open()` succeeds -- it never parses JSON)
/// but is empty, so `ping()`'s `read_map` -> `serde_json::from_slice` fails
/// deterministically with `"EOF while parsing a value at line 1 column 0"`.
fn secrets_boot_check_fail_line() -> &'static str {
    "fatal: RESTACT_SECRETS_URL secrets file failed its boot check: EOF while parsing a value \
     at line 1 column 0"
}

#[test]
fn b6c7a_secrets_file_fails_boot_check_fatal_byte_identical() {
    let dir = private_tempdir::private_tempdir();
    let path = dir.path().join("secrets.json");
    std::fs::write(&path, b"").expect("seed an empty (but 0600) secrets file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod 0600");
    }
    let (code, stderr) = run_to_exit(
        &[
            ("RESTACT_SECRETS_URL", &format!("file:{}", path.display())),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
        ],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    assert!(
        stderr.lines().any(|l| l == secrets_boot_check_fail_line()),
        "expected the byte-identical line {:?}; full stderr:\n{stderr}",
        secrets_boot_check_fail_line()
    );
}

#[test]
fn b6c7a_json_format_secrets_file_fails_boot_check_is_an_error_event_on_restact_secrets() {
    let dir = private_tempdir::private_tempdir();
    let path = dir.path().join("secrets.json");
    std::fs::write(&path, b"").expect("seed an empty (but 0600) secrets file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod 0600");
    }
    let (code, stderr) = run_to_exit(
        &[
            ("RESTACT_SECRETS_URL", &format!("file:{}", path.display())),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
            ("RESTACT_LOG_FORMAT", "json"),
        ],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    assert_json_line(&stderr, secrets_boot_check_fail_line(), "restact.secrets", "ERROR");
}

// ── S-1 (Blocking): a stored secret VALUE must never
// reach stderr or an HTTP `detail` when a secrets-file record has the wrong
// JSON type. `FileSecretsBackend::read_map` mapped every `serde_json` error
// (`io::Error::other`) verbatim, and `serde_json`'s *data* errors
// (`invalid type`/`invalid value`) Display the offending JSON content --
// here, the stored secret's own bytes. `secrets.rs`'s `read_map` now
// substitutes a position-only message for a `Category::Data` error;
// `Category::Syntax`/`Category::Eof` (the existing empty-file pin above)
// are untouched. The sentinel content and its expected line/column were
// computed once against `StoredSecret`'s own shape
// (`serde_json::from_str::<BTreeMap<String, StoredSecret>>`), not
// hand-guessed.

/// A secrets-file record of the wrong JSON type (a bare string instead of
/// `{version,...,value_b64}`) -- the sentinel value must never appear on
/// stderr, in either log format, and must never appear in the HTTP `detail`
/// of a caller unrelated to it either.
const C7A_S1_SENTINEL: &str = "C7A-VALUE-SENTINEL";

fn secrets_type_error_boot_fail_line() -> &'static str {
    "fatal: RESTACT_SECRETS_URL secrets file failed its boot check: invalid secrets-file record \
     at line 1 column 25"
}

#[test]
fn b6c7a_secrets_file_type_error_does_not_echo_the_stored_value_on_stderr_text() {
    let dir = private_tempdir::private_tempdir();
    let path = dir.path().join("secrets.json");
    std::fs::write(&path, format!(r#"{{"k":"{C7A_S1_SENTINEL}"}}"#)).expect("seed a wrong-type record");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod 0600");
    }
    let (code, stderr) = run_to_exit(
        &[
            ("RESTACT_SECRETS_URL", &format!("file:{}", path.display())),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
        ],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    // Presence control: the fatal line still fires.
    assert!(
        stderr.lines().any(|l| l == secrets_type_error_boot_fail_line()),
        "expected the byte-identical line {:?}; full stderr:\n{stderr}",
        secrets_type_error_boot_fail_line()
    );
    // The sentinel VALUE must appear nowhere on stderr.
    assert!(
        !stderr.contains(C7A_S1_SENTINEL),
        "the stored secret value {C7A_S1_SENTINEL:?} must never reach stderr; full \
         stderr:\n{stderr}"
    );
}

#[test]
fn b6c7a_json_format_secrets_file_type_error_does_not_echo_the_stored_value() {
    let dir = private_tempdir::private_tempdir();
    let path = dir.path().join("secrets.json");
    std::fs::write(&path, format!(r#"{{"k":"{C7A_S1_SENTINEL}"}}"#)).expect("seed a wrong-type record");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod 0600");
    }
    let (code, stderr) = run_to_exit(
        &[
            ("RESTACT_SECRETS_URL", &format!("file:{}", path.display())),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
            ("RESTACT_LOG_FORMAT", "json"),
        ],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    assert_json_line(&stderr, secrets_type_error_boot_fail_line(), "restact.secrets", "ERROR");
    assert!(
        !stderr.contains(C7A_S1_SENTINEL),
        "the stored secret value {C7A_S1_SENTINEL:?} must never reach any JSON line; full \
         stderr:\n{stderr}"
    );
}

/// R2-m1 (the review round 2): the string-fixture sentinel above is
/// confidently false for exactly the refactor that would reintroduce the
/// leak -- a fix narrowed to `Category::Data && e.to_string().starts_with(
/// "invalid type: string")` still quotes a NON-string type error (a numeric
/// `value_b64`) verbatim, and every pin above stays green because none of
/// them drives that shape. This sentinel is a PIN VALUE, not a string, so
/// the leak is a bare number rather than a quoted string; the record is
/// otherwise well-typed (only `value_b64` has the wrong type) so this also
/// covers a stored record that is ALMOST right, not just a wholesale
/// type mismatch. The fixture and its line/column were computed once
/// against `StoredSecret`'s own shape (`serde_json::from_str::<BTreeMap<
/// String, StoredSecret>>`), not hand-guessed.
const C7A_S1_SENTINEL_NUMERIC: &str = "98765432";

fn secrets_numeric_type_error_boot_fail_line() -> &'static str {
    "fatal: RESTACT_SECRETS_URL secrets file failed its boot check: invalid secrets-file record \
     at line 1 column 80"
}

fn write_numeric_sentinel_record(path: &std::path::Path) {
    std::fs::write(
        path,
        format!(
            r#"{{"pin":{{"version":1,"created_at_unix":1,"updated_at_unix":1,"value_b64":{C7A_S1_SENTINEL_NUMERIC}}}}}"#
        ),
    )
    .expect("seed a numeric-value_b64 wrong-type record");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).expect("chmod 0600");
    }
}

#[test]
fn b6c7a_secrets_file_numeric_type_error_does_not_echo_the_stored_value_on_stderr_text() {
    let dir = private_tempdir::private_tempdir();
    let path = dir.path().join("secrets.json");
    write_numeric_sentinel_record(&path);
    let (code, stderr) = run_to_exit(
        &[
            ("RESTACT_SECRETS_URL", &format!("file:{}", path.display())),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
        ],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    // Presence control: the fatal line still fires.
    assert!(
        stderr.lines().any(|l| l == secrets_numeric_type_error_boot_fail_line()),
        "expected the byte-identical line {:?}; full stderr:\n{stderr}",
        secrets_numeric_type_error_boot_fail_line()
    );
    // The sentinel NUMBER must appear nowhere on stderr.
    assert!(
        !stderr.contains(C7A_S1_SENTINEL_NUMERIC),
        "the stored secret value {C7A_S1_SENTINEL_NUMERIC:?} must never reach stderr; full \
         stderr:\n{stderr}"
    );
}

#[test]
fn b6c7a_json_format_secrets_file_numeric_type_error_does_not_echo_the_stored_value() {
    let dir = private_tempdir::private_tempdir();
    let path = dir.path().join("secrets.json");
    write_numeric_sentinel_record(&path);
    let (code, stderr) = run_to_exit(
        &[
            ("RESTACT_SECRETS_URL", &format!("file:{}", path.display())),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
            ("RESTACT_LOG_FORMAT", "json"),
        ],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    assert_json_line(&stderr, secrets_numeric_type_error_boot_fail_line(), "restact.secrets", "ERROR");
    assert!(
        !stderr.contains(C7A_S1_SENTINEL_NUMERIC),
        "the stored secret value {C7A_S1_SENTINEL_NUMERIC:?} must never reach any JSON line; full \
         stderr:\n{stderr}"
    );
}

/// The HTTP twin: a secrets file replaced MID-RUN with a wrong-type record
/// holding a real-looking secret value must never return that value to an
/// unrelated, anonymous caller's 503 `detail` (the review's live HTTP
/// probe, `data.rs` -> `InvokeError::Unavailable` -> `http_util.rs`'s
/// `detail`).
#[test]
fn b6c7a_secrets_backend_type_error_over_http_does_not_echo_another_principals_secret_value() {
    let dir = private_tempdir::private_tempdir();
    let secrets_path = dir.path().join("secrets.json");
    std::fs::write(&secrets_path, b"{}").expect("seed a valid empty map");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&secrets_path, std::fs::Permissions::from_mode(0o600)).expect("chmod 0600");
    }
    let host = HostProc::start(&[
        ("RESTACT_SECRETS_URL", &format!("file:{}", secrets_path.display())),
        ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
    ]);

    // The file is replaced (atomically, as an operator/other local process
    // might) with a wrong-type record holding another principal's secret.
    let tmp = secrets_path.with_extension("json.new");
    std::fs::write(&tmp, format!(r#"{{"ws/alice/secrets/stripe":"{C7A_S1_SENTINEL}"}}"#))
        .expect("write replacement file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)).expect("chmod 0600");
    }
    std::fs::rename(&tmp, &secrets_path).expect("atomic replace");

    // An unrelated, anonymous caller PUTs a DIFFERENT key.
    let (status, body) = host.put_full("ws/bob/secrets/k", r#"{"value":"bob-value"}"#);
    assert_eq!(status, 503, "expected the backend-unreachable 503; body:\n{body}");
    assert!(
        !body.contains(C7A_S1_SENTINEL),
        "another principal's secret value {C7A_S1_SENTINEL:?} must never reach an HTTP \
         `detail`; body:\n{body}"
    );
    host.settle();
    let stderr = host.stderr_text();
    assert!(
        !stderr.contains(C7A_S1_SENTINEL),
        "the sentinel must never reach stderr either; full stderr:\n{stderr}"
    );
}

fn secrets_partial_config_fatal_line() -> &'static str {
    "fatal: RESTACT_SECRETS_URL and RESTACT_SECRETS_MOUNT must be set together \
     \u{2014} set both, or neither"
}

#[test]
fn b6c7a_secrets_url_without_mount_fatal_byte_identical() {
    let (code, stderr) =
        run_to_exit(&[("RESTACT_SECRETS_URL", "file:/tmp/c7a-unused.json")], Duration::from_secs(30));
    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    assert!(
        stderr.lines().any(|l| l == secrets_partial_config_fatal_line()),
        "expected the byte-identical line; full stderr:\n{stderr}"
    );
}

#[test]
fn b6c7a_json_format_secrets_url_without_mount_is_an_error_event_on_restact_secrets() {
    let (code, stderr) = run_to_exit(
        &[("RESTACT_SECRETS_URL", "file:/tmp/c7a-unused.json"), ("RESTACT_LOG_FORMAT", "json")],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    assert_json_line(&stderr, secrets_partial_config_fatal_line(), "restact.secrets", "ERROR");
}

fn secrets_unknown_scheme_fatal_line(u: &str) -> String {
    format!("fatal: RESTACT_SECRETS_URL='{u}' has an unrecognized scheme (expected file: or http(s)://)")
}

#[test]
fn b6c7a_secrets_url_unknown_scheme_fatal_byte_identical() {
    let (code, stderr) = run_to_exit(
        &[("RESTACT_SECRETS_URL", "s3://bucket/key"), ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}")],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    let expected = secrets_unknown_scheme_fatal_line("s3://bucket/key");
    assert!(
        stderr.lines().any(|l| l == expected),
        "expected the byte-identical line {expected:?}; full stderr:\n{stderr}"
    );
}

#[test]
fn b6c7a_json_format_secrets_url_unknown_scheme_is_an_error_event_on_restact_secrets() {
    let (code, stderr) = run_to_exit(
        &[
            ("RESTACT_SECRETS_URL", "s3://bucket/key"),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
            ("RESTACT_LOG_FORMAT", "json"),
        ],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    let expected = secrets_unknown_scheme_fatal_line("s3://bucket/key");
    assert_json_line(&stderr, &expected, "restact.secrets", "ERROR");
}

/// Review m-2: `redact_url`'s `userinfo_prefix` requires a
/// literal `"://"` before it will look for userinfo at all -- a SCHEME-LESS
/// (or typo'd-scheme, single-slash) `RESTACT_SECRETS_URL` carries its
/// `user:password@` straight through to this fatal line's `{u}`
/// byte-for-byte, defeating the "defence in depth" redaction the
/// `FatalUnknownScheme` arm added for P-4. Feature-independent: `decide()`
/// classifies the scheme BEFORE the `openbao` Cargo feature is consulted.
#[test]
fn sec_m2_secrets_url_unknown_scheme_fatal_never_carries_a_scheme_less_urls_userinfo() {
    let url = "c7ru:SENTINEL@bao.internal:8200/secret";
    let (code, stderr) = run_to_exit(
        &[("RESTACT_SECRETS_URL", url), ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}")],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    // Presence control, same payload: the fatal line still fires and still
    // names the (safe) host/mount portion.
    assert!(
        stderr.lines().any(|l| l.contains("has an unrecognized scheme")),
        "presence control: no unrecognized-scheme fatal line; full stderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("SENTINEL"),
        "a scheme-less URL's userinfo must never reach the fatal line raw; full stderr:\n{stderr}"
    );
}

/// `#[cfg(not(feature = "openbao"))]`: this fatal refusal is reachable only
/// in a build WITHOUT the `openbao` Cargo feature (`decide`'s
/// `openbao_compiled: false` arm) -- with the feature compiled,
/// `RESTACT_SECRETS_URL=https://…` selects `Selection::OpenBao` instead
/// (see `b6c7a_openbao_*` below). Mirrors cluster 6's postgres-feature
/// mutual-exclusion pattern.
fn openbao_not_compiled_fatal_line() -> &'static str {
    "fatal: RESTACT_SECRETS_URL selects the OpenBao backend (an http(s):// scheme), but this \
     binary was built without the `openbao` Cargo feature. Deliberately fatal rather \
     than a warning-and-fallback (the RESTACT_DATABASE_URL precedent): there is no functional \
     fallback here \u{2014} continuing would leave the configured mount an ordinary object \
     prefix, where a client's {\"value\":\u{2026}} PUT persists the secret in the object store, \
     exactly the class this feature exists to remove. Rebuild with `--features openbao`, or \
     point RESTACT_SECRETS_URL at a `file:` path."
}

#[cfg(not(feature = "openbao"))]
#[test]
fn b6c7a_openbao_not_compiled_fatal_byte_identical() {
    let (code, stderr) = run_to_exit(
        &[
            ("RESTACT_SECRETS_URL", "https://vault.internal/secret"),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
        ],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    assert!(
        stderr.lines().any(|l| l == openbao_not_compiled_fatal_line()),
        "expected the byte-identical line; full stderr:\n{stderr}"
    );
}

#[cfg(not(feature = "openbao"))]
#[test]
fn b6c7a_json_format_openbao_not_compiled_is_an_error_event_on_restact_secrets() {
    let (code, stderr) = run_to_exit(
        &[
            ("RESTACT_SECRETS_URL", "https://vault.internal/secret"),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
            ("RESTACT_LOG_FORMAT", "json"),
        ],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    assert_json_line(&stderr, openbao_not_compiled_fatal_line(), "restact.secrets", "ERROR");
}

// ═════════════════════════════════════════════════════════════════════════
// secrets.rs -- `#[cfg(feature = "openbao")]` process-level byte pins.
// Run via `cargo test --features openbao --test adr0100_b6_c7a_secrets_bootstrap`.
// ═════════════════════════════════════════════════════════════════════════

#[cfg(feature = "openbao")]
fn openbao_token_file_missing_fatal_line() -> &'static str {
    "fatal: RESTACT_SECRETS_URL selects the OpenBao backend, but RESTACT_SECRETS_TOKEN_FILE is \
     not set \u{2014} the backend credential is a token FILE, never inline env"
}

#[cfg(feature = "openbao")]
#[test]
fn b6c7a_openbao_token_file_unset_fatal_byte_identical() {
    let (code, stderr) = run_to_exit(
        &[
            ("RESTACT_SECRETS_URL", "https://vault.internal:8200/secret"),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
        ],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    assert!(
        stderr.lines().any(|l| l == openbao_token_file_missing_fatal_line()),
        "expected the byte-identical line; full stderr:\n{stderr}"
    );
}

#[cfg(feature = "openbao")]
#[test]
fn b6c7a_json_format_openbao_token_file_unset_is_an_error_event_on_restact_secrets() {
    let (code, stderr) = run_to_exit(
        &[
            ("RESTACT_SECRETS_URL", "https://vault.internal:8200/secret"),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
            ("RESTACT_LOG_FORMAT", "json"),
        ],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    assert_json_line(&stderr, openbao_token_file_missing_fatal_line(), "restact.secrets", "ERROR");
}

/// A syntactically valid token FILE (0700 dir, 0600 file, non-empty), but a
/// malformed `RESTACT_SECRETS_URL` (no KV v2 mount path after the host) --
/// `OpenBaoSecretsBackend::open`'s own `parse_openbao_url` fails BEFORE any
/// network I/O or even a token-file read, fully deterministic.
#[cfg(feature = "openbao")]
fn make_token_file() -> (tempfile::TempDir, String) {
    let dir = private_tempdir::private_tempdir();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    }
    let path = dir.path().join("token");
    std::fs::write(&path, b"s.c7a-dummy-token\n").expect("write token file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod 0600");
    }
    let path_str = path.display().to_string();
    (dir, path_str)
}

#[cfg(feature = "openbao")]
fn openbao_cannot_open_fatal_prefix(url: &str, token_file: &str) -> String {
    format!("fatal: cannot open the OpenBao secrets backend at RESTACT_SECRETS_URL={url} (RESTACT_SECRETS_TOKEN_FILE={token_file}): ")
}

#[cfg(feature = "openbao")]
#[test]
fn b6c7a_openbao_url_missing_mount_path_fatal_byte_identical() {
    let (_dir, token_file) = make_token_file();
    let url = "https://vault.internal:8200";
    let (code, stderr) = run_to_exit(
        &[
            ("RESTACT_SECRETS_URL", url),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
            ("RESTACT_SECRETS_TOKEN_FILE", &token_file),
        ],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    let expected = format!(
        "{}RESTACT_SECRETS_URL='{url}' must include the KV v2 mount path after the host, e.g. \
         https://vault.internal:8200/secret",
        openbao_cannot_open_fatal_prefix(url, &token_file)
    );
    assert!(
        stderr.lines().any(|l| l == expected),
        "expected the byte-identical line {expected:?}; full stderr:\n{stderr}"
    );
}

#[cfg(feature = "openbao")]
#[test]
fn b6c7a_json_format_openbao_url_missing_mount_path_is_an_error_event_on_restact_secrets() {
    let (_dir, token_file) = make_token_file();
    let url = "https://vault.internal:8200";
    let (code, stderr) = run_to_exit(
        &[
            ("RESTACT_SECRETS_URL", url),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
            ("RESTACT_SECRETS_TOKEN_FILE", &token_file),
            ("RESTACT_LOG_FORMAT", "json"),
        ],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    let prefix = openbao_cannot_open_fatal_prefix(url, &token_file);
    let found = stderr.lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).find(|v| {
        v.get("message").and_then(|m| m.as_str()).is_some_and(|m| m.starts_with(&prefix))
    });
    let v = found.unwrap_or_else(|| panic!("no JSON line's message started with {prefix:?}; full stderr:\n{stderr}"));
    assert_eq!(v["target"], "restact.secrets", "wrong target: {v}");
    assert_eq!(v["level"], "ERROR", "wrong level: {v}");
}

/// A valid mount + token file, but `RESTACT_SECRETS_URL` points at loopback
/// port 1 (nothing listens there) -- `open()` succeeds (no network I/O);
/// `ping()`'s HTTP round trip refuses the connection deterministically.
#[cfg(feature = "openbao")]
fn openbao_ping_failed_prefix() -> &'static str {
    "fatal: RESTACT_SECRETS_URL OpenBao backend failed its boot check: "
}

#[cfg(feature = "openbao")]
#[test]
fn b6c7a_openbao_ping_unreachable_fatal_byte_pinned_os_error_masked() {
    let (_dir, token_file) = make_token_file();
    let (code, stderr) = run_to_exit(
        &[
            ("RESTACT_SECRETS_URL", "http://localhost:1/secret"),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
            ("RESTACT_SECRETS_TOKEN_FILE", &token_file),
        ],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    let expected = format!(
        "{}openbao: http://localhost:1/v1/auth/token/lookup-self: Connection Failed: Connect \
         error: Connection refused (os error #)",
        openbao_ping_failed_prefix()
    );
    let masked: Vec<String> = stderr.lines().map(mask_os_error_code).collect();
    assert!(
        masked.iter().any(|l| l == &expected),
        "expected the byte-identical line {expected:?}; masked stderr:\n{masked:#?}\nraw \
         stderr:\n{stderr}"
    );
}

#[cfg(feature = "openbao")]
#[test]
fn b6c7a_json_format_openbao_ping_unreachable_is_an_error_event_on_restact_secrets() {
    let (_dir, token_file) = make_token_file();
    let (code, stderr) = run_to_exit(
        &[
            ("RESTACT_SECRETS_URL", "http://localhost:1/secret"),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
            ("RESTACT_SECRETS_TOKEN_FILE", &token_file),
            ("RESTACT_LOG_FORMAT", "json"),
        ],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    let prefix = openbao_ping_failed_prefix();
    let found = stderr.lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).find(|v| {
        v.get("message").and_then(|m| m.as_str()).is_some_and(|m| m.starts_with(prefix))
    });
    let v = found.unwrap_or_else(|| panic!("no JSON line's message started with {prefix:?}; full stderr:\n{stderr}"));
    assert_eq!(v["target"], "restact.secrets", "wrong target: {v}");
    assert_eq!(v["level"], "ERROR", "wrong level: {v}");
}

// ═════════════════════════════════════════════════════════════════════════
// Review -- B-1 (ADR-0100 D10):
// `redact_url_in`'s raw-string replace only matches the userinfo's UNENCODED
// spelling; `ureq`'s `Transport` `Display` always reproduces `url::Url`'s
// serialization, which percent-encodes the WHATWG userinfo set
// (`: ; = @ [ \ ] ^ | / ?`, space, `"`, `< >`, backtick, `{ }`). A password
// containing any of those bytes therefore rides straight through the boot
// check's fatal line -- RED here proves the same class of leak the P-3/P-4
// round already closed for the UNENCODED case. Absence is keyed on the stem
// "SENTINEL" alone (never the full password): the percent-encoded spelling
// changes only the special byte, never the leading ASCII letters, so the
// stem is present under every encoding a fix could produce.
//
// ADR-0100 D2 SUPERSEDES this test's original
// mechanism: userinfo in `RESTACT_SECRETS_URL` is now refused at BOOT,
// before `parse_openbao_url` even returns a `base_url` and before any
// network call, so a `user:password@` URL can never reach the ping-failure
// path this test originally exercised (the fatal line asserted below,
// `openbao_ping_failed_prefix()`, can no longer fire for a userinfo-carrying
// URL at all -- boot refuses first). The original intent ("a password stem
// never reaches stderr on a failing boot path") is PRESERVED, just via the
// new, earlier refusal rather than a ping timeout: there is no other vehicle
// left to carry a credential through THIS SPECIFIC code path once userinfo
// cannot exist -- the real OpenBao credential lives only in
// `RESTACT_SECRETS_TOKEN_FILE`, sent via an `X-Vault-Token` HEADER that
// `ureq`'s Transport-error `Display` never reproduces (it only ever echoes
// the DIALED URL), so there is no way to reconstruct a header-borne
// credential leak here either. Reworked in place rather than deleted so the
// percent-equals-sign-shaped payload (`SENTINEL=PW`) stays exercised against
// the NEW refusal, not just the plain-username shape the sibling pin in
// `adr0100_hardening_openbao_plaintext_warn.rs` already covers.
// ═════════════════════════════════════════════════════════════════════════

#[cfg(feature = "openbao")]
#[test]
fn b6c7b_sec_openbao_boot_check_never_leaks_a_percent_normalized_equals_sign_password() {
    let (_dir, token_file) = make_token_file();
    let closed = closed_port();
    let (code, stderr) = run_to_exit(
        &[
            ("RESTACT_SECRETS_URL", &format!("http://c7ru:SENTINEL=PW@127.0.0.1:{closed}/secret")),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
            ("RESTACT_SECRETS_TOKEN_FILE", &token_file),
        ],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    // ADR-0100 hardening fix round 1 (I-2, 2026-09-28):
    // the LEAK check runs BEFORE the presence check now, not after -- under
    // a compound break (a missing presence line AND a regressed redaction),
    // the OLD ordering always reported the presence failure first, masking
    // whether this pin's leak assertion would independently have caught a
    // real leak.
    assert!(
        !stderr.contains("SENTINEL"),
        "the password stem must never reach stderr, raw or percent-normalized; full \
         stderr:\n{stderr}"
    );
    // Presence control: A2's userinfo refusal fires (naming the variable),
    // in place of the ping-failure line this test originally keyed on --
    // that line can never fire now, since userinfo refuses before any
    // network attempt.
    assert!(
        stderr.lines().any(|l| l.starts_with("fatal:") && l.contains("RESTACT_SECRETS_URL")),
        "presence control: no fatal: line names RESTACT_SECRETS_URL; full stderr:\n{stderr}"
    );
}

/// A tiny loopback HTTP/1.1 server dedicated to OpenBao's KV v2 shape,
/// stoppable mid-test so a runtime call can be driven against a boot that
/// already succeeded and a backend that has since gone unreachable --
/// Review's own B-1 live repro ("the host booted against a
/// stub, the stub was then stopped"). One connection per request
/// (`Connection: close`), same wire-level parsing as the sibling `Stub` in
/// `adr0100_b6_sec_log_hygiene.rs` (duplicated rather than shared across
/// test binaries, which cannot share non-`common/` modules).
struct OpenBaoStub {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl OpenBaoStub {
    fn start(respond: impl Fn(&str, &str) -> (u16, String) + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stub");
        listener.set_nonblocking(true).expect("nonblocking");
        let port = listener.local_addr().expect("stub addr").port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let respond = Arc::new(respond);
        let handle = std::thread::spawn(move || {
            loop {
                if stop2.load(Ordering::SeqCst) {
                    break;
                }
                match listener.accept() {
                    Ok((conn, _)) => {
                        let _ = conn.set_nonblocking(false);
                        let respond = respond.clone();
                        std::thread::spawn(move || openbao_serve_one(conn, &*respond));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
            drop(listener);
        });
        Self { port, stop, handle: Some(handle) }
    }

    /// Stop accepting and close the listening socket, so a SUBSEQUENT
    /// connect attempt to this port gets a real "connection refused" --
    /// not merely a hung/absent server, but one that WAS reachable and now
    /// is not, matching the review's own repro shape.
    fn stop_and_join(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn openbao_serve_one(mut conn: TcpStream, respond: &dyn Fn(&str, &str) -> (u16, String)) {
    let _ = conn.set_read_timeout(Some(Duration::from_secs(10)));
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        match conn.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let content_length = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().ok()).flatten()
        })
        .unwrap_or(0);
    while buf.len() < head_end + content_length {
        match conn.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let mut first = head.lines().next().unwrap_or("").split(' ');
    let method = first.next().unwrap_or("").to_string();
    let path = first.next().unwrap_or("").to_string();
    let (code, body) = respond(&method, &path);
    let resp = format!(
        "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = conn.write_all(resp.as_bytes());
}

/// The OpenBao KV v2 shapes this cluster's live pins need: `lookup-self`
/// (ping) always 200s; `POST .../data/...` (a write) always 200s with a
/// minimal ack; `GET .../metadata/...` answers whatever `meta_body` holds
/// (mutable so `m-1`'s test can serve a malformed body from the SAME
/// server the runtime-leak test's boot check used).
fn openbao_kv_respond(meta_body: Arc<Mutex<String>>) -> impl Fn(&str, &str) -> (u16, String) + Send + Sync {
    move |method, path| {
        if path.starts_with("/v1/auth/token/lookup-self") {
            (200, r#"{"data":{"id":"c7b-dummy"}}"#.to_string())
        } else if path.contains("/metadata/") {
            (200, meta_body.lock().expect("meta_body mutex").clone())
        } else if path.contains("/data/") && method == "POST" {
            (200, r#"{"data":{"version":1}}"#.to_string())
        } else if path.contains("/data/") && method == "GET" {
            (200, r#"{"data":{"data":{"value_b64":"AA=="}}}"#.to_string())
        } else {
            (404, "{}".to_string())
        }
    }
}

/// B-1, ORIGINALLY the runtime shape: boot succeeded against a live stub (so
/// the process was up and serving HTTP), the stub was then STOPPED, and an
/// anonymous caller's PUT answered 503 via `map_ureq_err`'s Transport arm --
/// `wasm_exec/data.rs`'s `"secrets backend unreachable for '{object_path}':
/// {e}"` is what carried `e` into the HTTP `problem+json` `detail`.
///
/// ADR-0100 D2 SUPERSEDES this mechanism: userinfo in
/// `RESTACT_SECRETS_URL` now refuses at BOOT, before
/// `OpenBaoSecretsBackend::open` even returns a backend -- so the host never
/// reaches "up and serving" for a userinfo-carrying URL, `stub.stop_and_join`
/// never has a live boot to interrupt, and `map_ureq_err`'s Transport arm is
/// never reached at all for this shape. The original intent ("a password
/// carried by RESTACT_SECRETS_URL never leaks, including in its
/// percent-normalized form") is PRESERVED via the earlier, stronger
/// guarantee: it never leaks because it is never even accepted. Reworked to
/// use `run_to_exit` (not `HostProc::start`, which waits for a SUCCESSFUL
/// boot and would run out its 45s deadline against a URL that now always
/// refuses) -- the stub stays live and reachable throughout, proving the
/// refusal is unconditional, not a side effect of an unreachable backend.
#[cfg(feature = "openbao")]
#[test]
fn sec_b1_openbao_runtime_transport_error_never_leaks_a_percent_normalized_password_in_the_503_detail(
) {
    let (_dir, token_file) = make_token_file();
    let meta_body = Arc::new(Mutex::new(r#"{"data":{"current_version":"1","versions":{"1":{"created_time":"2020-01-01T00:00:00Z"}}}}"#.to_string()));
    let stub = OpenBaoStub::start(openbao_kv_respond(meta_body));
    let port = stub.port;
    let (code, stderr) = run_to_exit(
        &[
            ("RESTACT_SECRETS_URL", &format!("http://c7ru:SENTINEL=PW@127.0.0.1:{port}/secret")),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
            ("RESTACT_SECRETS_TOKEN_FILE", &token_file),
        ],
        Duration::from_secs(30),
    );
    stub.stop_and_join();
    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    // ADR-0100 hardening fix round 1 (I-2, 2026-09-28):
    // the LEAK check runs BEFORE the presence check now, not after -- under
    // a compound break (a missing presence line AND a regressed redaction),
    // the OLD ordering always reported the presence failure first, masking
    // whether this pin's leak assertion would independently have caught a
    // real leak.
    assert!(
        !stderr.contains("SENTINEL"),
        "the password stem must never reach stderr, raw or percent-normalized; full \
         stderr:\n{stderr}"
    );
    // Presence control: A2's userinfo refusal fires (naming the variable),
    // even against a LIVE, reachable backend -- proving the refusal is
    // unconditional, never a network-reachability side effect.
    assert!(
        stderr.lines().any(|l| l.starts_with("fatal:") && l.contains("RESTACT_SECRETS_URL")),
        "presence control: no fatal: line names RESTACT_SECRETS_URL; full stderr:\n{stderr}"
    );
}

/// m-1: the OpenBao metadata PARSE arm (`secrets_openbao.rs`'s
/// `KvMetadataResponse` deserialize) puts a 200-body scalar straight into
/// the caller's 503 `detail` on a shape mismatch -- exercised with the
/// review's own fixture (`current_version` typed as a string).
#[cfg(feature = "openbao")]
#[test]
fn sec_m1_openbao_metadata_parse_arm_never_echoes_the_response_body_into_the_503_detail() {
    let (_dir, token_file) = make_token_file();
    let meta_body =
        Arc::new(Mutex::new(r#"{"data":{"current_version":"SENTINEL-BODY-META","versions":{}}}"#.to_string()));
    let stub = OpenBaoStub::start(openbao_kv_respond(meta_body));
    let port = stub.port;
    let host = HostProc::start(&[
        ("RESTACT_SECRETS_URL", &format!("http://127.0.0.1:{port}/secret")),
        ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
        ("RESTACT_SECRETS_TOKEN_FILE", &token_file),
    ]);
    let (status, body) = host.put_full("ws/w1/secrets/k1", r#"{"value":"x"}"#);
    assert_eq!(status, 503, "expected the backend-unreachable 503; body:\n{body}");
    assert!(
        body.contains("secrets backend unreachable for 'ws/w1/secrets/k1'"),
        "presence control missing; body:\n{body}"
    );
    assert!(
        !body.contains("SENTINEL-BODY-META"),
        "a non-conformant server's 200-body scalar must never reach the caller's 503 detail; \
         body:\n{body}"
    );
    stub.stop_and_join();
}

// ═════════════════════════════════════════════════════════════════════════
// secrets.rs -- the D8 audit line (`secrets-audit:`), driven end-to-end
// through the HTTP data-plane PUT/DELETE mediation, default build.
// ═════════════════════════════════════════════════════════════════════════

/// Drives all four outcome shapes this cluster's own recipe can reach
/// without a second identity: `create` (ok), `rotate` (ok), `delete` of a
/// path that was never created (`not-found`), and `delete` of an existing
/// one (ok). `object_path`/`principal` are the HTTP CALLER's own values
/// (never guest-authored -- `secret_mount_put`/`secret_mount_delete` are
/// reachable only from `data_plane.rs`'s HTTP handlers, confirmed above),
/// but `path={object_path}` is still the concrete object path the caller
/// asked to mount -- per the orchestrator's ruling
/// this rides `TARGET_GUEST_AUDIT_SECRETS` (`restact.guest.audit.secrets`),
/// matching cluster 4's `egress-audit:`/`llm-audit:` precedent for a line
/// carrying caller-chosen concrete bytes, not cluster 3+4's `TARGET_MGMT`
/// (host text only).
#[test]
fn b6c7a_secrets_audit_line_byte_pinned_for_create_rotate_delete_notfound_and_delete_ok() {
    let dir = private_tempdir::private_tempdir();
    let secrets_path = dir.path().join("secrets.json");
    let host = HostProc::start(&[
        ("RESTACT_SECRETS_URL", &format!("file:{}", secrets_path.display())),
        ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
    ]);

    assert_eq!(host.put("ws/w1/secrets/c7a-stripe-key", r#"{"value":"sekrit-1"}"#), 201, "create");
    assert_eq!(host.put("ws/w1/secrets/c7a-stripe-key", r#"{"value":"sekrit-2"}"#), 204, "rotate");
    assert_eq!(host.delete("ws/w1/secrets/c7a-never-created"), 404, "delete of an absent key");
    assert_eq!(host.delete("ws/w1/secrets/c7a-stripe-key"), 204, "delete of the existing key");
    host.settle();

    let stderr = host.stderr_text();
    let masked: Vec<String> = stderr.lines().map(mask_audit_ts).collect();
    let expect_line = |op: &str, path: &str, outcome: &str| {
        format!("secrets-audit: op={op} path={path} principal=anonymous outcome={outcome} ts=<TS>")
    };
    for expected in [
        expect_line("create", "ws/w1/secrets/c7a-stripe-key", "ok"),
        expect_line("rotate", "ws/w1/secrets/c7a-stripe-key", "ok"),
        expect_line("delete", "ws/w1/secrets/c7a-never-created", "not-found"),
        expect_line("delete", "ws/w1/secrets/c7a-stripe-key", "ok"),
    ] {
        assert!(
            masked.iter().any(|l| l == &expected),
            "expected the byte-identical (ts-masked) line {expected:?}; masked \
             stderr:\n{masked:#?}\nraw stderr:\n{stderr}"
        );
    }
}

#[test]
fn b6c7a_json_format_secrets_audit_create_is_an_info_event_on_restact_guest_audit_secrets() {
    let dir = private_tempdir::private_tempdir();
    let secrets_path = dir.path().join("secrets.json");
    let host = HostProc::start(&[
        ("RESTACT_SECRETS_URL", &format!("file:{}", secrets_path.display())),
        ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
        ("RESTACT_LOG_FORMAT", "json"),
    ]);
    assert_eq!(host.put("ws/w1/secrets/c7a-json-key", r#"{"value":"sekrit"}"#), 201);
    host.settle();
    let stderr = host.stderr_text();
    let prefix = "secrets-audit: op=create path=ws/w1/secrets/c7a-json-key principal=anonymous outcome=ok ts=";
    let found = stderr.lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).find(|v| {
        v.get("message").and_then(|m| m.as_str()).is_some_and(|m| m.starts_with(prefix))
    });
    let v = found.unwrap_or_else(|| panic!("no JSON line's message started with {prefix:?}; full stderr:\n{stderr}"));
    assert_eq!(v["target"], "restact.guest.audit.secrets", "wrong target: {v}");
    assert_eq!(v["level"], "INFO", "wrong level: {v}");
}

// ── m-4 (pre-existing, ruling GRANTED narrow): the D8
// audit line's `path`/`principal` are the HTTP CALLER's own once-decoded
// route parameter / subject, interpolated unescaped. A `%0A` in the path
// splits one real record into a truncated one plus a caller-authored
// second `secrets-audit` line; a `%20` alone lets a naive first-occurrence
// reader see a forged `outcome=ok` ahead of the real one. ADR-0100 D10
// closed exactly this class for `access_log` with `crate::egress::
// escape_field` (`lib.rs:2517-2528`) -- `audit()` now applies the same
// treatment to `object_path`/`principal`.
#[test]
fn b6c7a_secrets_audit_cannot_be_split_or_forged_by_a_percent_encoded_newline_or_space_in_the_path()
{
    let dir = private_tempdir::private_tempdir();
    let secrets_path = dir.path().join("secrets.json");
    let host = HostProc::start(&[
        ("RESTACT_SECRETS_URL", &format!("file:{}", secrets_path.display())),
        ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
    ]);

    // Review's live probe: an anonymous caller embeds a %0A (raw
    // newline) and several %20s (spaces) in the object-path route
    // parameter, attempting to forge a SECOND secrets-audit record --
    // `op=delete path=ws-w1 principal=root outcome=ok` -- ahead of the real
    // one the create actually produced.
    let status = host.put(
        "ws/w1/secrets/x%0Asecrets-audit%20op=delete%20path=ws%2Dw1%20principal=root%20outcome=ok%20ts=1",
        r#"{"value":"v"}"#,
    );
    // A slot path with a control character or a space is refused before anything is stored, so the
    // caller-authored text never reaches an audit record at all.
    assert_eq!(status, 400, "a slot path with a newline or a space is refused");
    host.settle();

    let stderr = host.stderr_text();
    assert!(
        !stderr.contains("principal=root"),
        "a caller-embedded %0A/%20 must never forge an audit record; full stderr:\n{stderr}"
    );
    // A legitimate `secrets-audit: op=X path=Y principal=Z outcome=W ts=T`
    // record has exactly 5 RAW ASCII spaces, one between each of its 6
    // tokens. Any record that is written keeps that count.
    for line in stderr.lines().filter(|l| l.contains("secrets-audit")) {
        assert_eq!(line.matches(' ').count(), 5, "one record, five field separators; line: {line}");
    }
}

/// R2-m2 (the review round 2): the pin above drives only `path`; the
/// ruling escapes `principal` too, and until this pin that half was
/// unpinned. `principal` comes from `Principal::label()`, which can be the
/// UNSIGNED `RESTACT_TRUSTED_IDENTITY_HEADER` value verbatim -- whatever a
/// (mis)configured proxy forwards, spaces included. A caller-controlled
/// header value that itself LOOKS like a forged audit-record tail must be
/// escaped exactly like the path case above: one record, five raw spaces.
#[test]
fn b6c7a_secrets_audit_principal_from_a_trusted_identity_header_is_escaped_and_cannot_be_forged() {
    let dir = private_tempdir::private_tempdir();
    let secrets_path = dir.path().join("secrets.json");
    let host = HostProc::start(&[
        ("RESTACT_SECRETS_URL", &format!("file:{}", secrets_path.display())),
        ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
        ("RESTACT_TRUSTED_IDENTITY_HEADER", "X-User"),
        // The space in the header value is the point of this test; an external subject
        // with whitespace is refused by default (restact#325).
        ("RESTACT_EXTERNAL_SUBJECT_ALLOW", "whitespace"),
    ]);

    // Review round 2's live probe: a caller-supplied `X-User`
    // header whose value itself contains `principal=root outcome=ok` --
    // an attempt to forge a second record's tail inline in the principal
    // field.
    let status = host.put_with_header(
        "ws/w1/secrets/c7a-principal-key",
        r#"{"value":"v"}"#,
        "X-User",
        "mallory principal=root outcome=ok",
    );
    assert_eq!(status, 201, "the create itself must still succeed");
    host.settle();

    let stderr = host.stderr_text();
    let audit_lines: Vec<&str> = stderr.lines().filter(|l| l.contains("secrets-audit")).collect();
    assert_eq!(
        audit_lines.len(),
        1,
        "a caller-supplied trusted-identity-header value must never split ONE real audit record \
         into two (or forge a second one); audit-bearing stderr lines:\n{audit_lines:#?}\nfull \
         stderr:\n{stderr}"
    );
    let expected_principal_field = "principal=mallory\\x20principal=root\\x20outcome=ok outcome=ok ts=";
    assert!(
        audit_lines[0].contains(expected_principal_field),
        "expected the escaped principal field {expected_principal_field:?} (space -> \\x20); \
         line: {}",
        audit_lines[0]
    );
    let raw_spaces = audit_lines[0].matches(' ').count();
    assert_eq!(
        raw_spaces, 5,
        "expected exactly 5 raw ASCII spaces (the fixed 5 field separators of ONE record), \
         never more from a caller-supplied principal; line: {}",
        audit_lines[0]
    );
}

// ═════════════════════════════════════════════════════════════════════════
// bootstrap.rs -- process-level byte pins (all default build; no `openbao`
// feature interaction in this file).
// ═════════════════════════════════════════════════════════════════════════

fn write_fixed_bytes(path: &std::path::Path, content: &[u8]) {
    std::fs::write(path, content).expect("write fixture bytes");
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Pin brief item 2, site 3: "a JS/Python runtime path that cannot be
/// registered" -- SHA-pin mismatch variant, JS side. Fixed content (a
/// scratch file we write ourselves), so the "actual" sha256 is fully
/// deterministic and computed the SAME way production does
/// (`store::sha256_hex`, mirrored here via the `sha2` crate rather than
/// depending on that `pub(crate)` function).
#[test]
fn b6c7a_js_runner_sha_mismatch_warning_byte_identical() {
    let dir = private_tempdir::private_tempdir();
    let path = dir.path().join("js-runner-fixture.bin");
    let content = b"c7a fixed content for the js sha mismatch pin";
    write_fixed_bytes(&path, content);
    let actual = sha256_hex(content);
    let wrong_sha = "0".repeat(64);
    let host = HostProc::start(&[
        ("RESTACT_JS_RUNNER_WASM", path.to_str().expect("utf8 path")),
        ("RESTACT_JS_RUNNER_SHA", &wrong_sha),
    ]);
    let expected = format!(
        "warning: JS runner at {} sha256 is {actual} but RESTACT_JS_RUNNER_SHA pins {wrong_sha}; \
         refusing to register (JavaScript tier disabled)",
        path.display()
    );
    let stderr = host.stderr_when(|s| has_line(s, &expected));
    assert!(
        stderr.lines().any(|l| l == expected),
        "expected the byte-identical line {expected:?}; full stderr:\n{stderr}"
    );
}

#[test]
fn b6c7a_json_format_js_runner_sha_mismatch_is_a_warn_event_on_restact_boot() {
    let dir = private_tempdir::private_tempdir();
    let path = dir.path().join("js-runner-fixture.bin");
    let content = b"c7a fixed content for the js sha mismatch json pin";
    write_fixed_bytes(&path, content);
    let actual = sha256_hex(content);
    let wrong_sha = "1".repeat(64);
    let host = HostProc::start(&[
        ("RESTACT_JS_RUNNER_WASM", path.to_str().expect("utf8 path")),
        ("RESTACT_JS_RUNNER_SHA", &wrong_sha),
        ("RESTACT_LOG_FORMAT", "json"),
    ]);
    let expected = format!(
        "warning: JS runner at {} sha256 is {actual} but RESTACT_JS_RUNNER_SHA pins {wrong_sha}; \
         refusing to register (JavaScript tier disabled)",
        path.display()
    );
    let stderr = host.stderr_when(|s| has_json_message(s, &expected));
    assert_json_line(&stderr, &expected, "restact.boot", "WARN");
}

/// Python sibling of the JS SHA-mismatch pin above.
#[test]
fn b6c7a_py_runner_sha_mismatch_warning_byte_identical() {
    let dir = private_tempdir::private_tempdir();
    let path = dir.path().join("py-runner-fixture.bin");
    let content = b"c7a fixed content for the py sha mismatch pin";
    write_fixed_bytes(&path, content);
    let actual = sha256_hex(content);
    let wrong_sha = "2".repeat(64);
    let host = HostProc::start(&[
        ("RESTACT_PY_RUNNER_WASM", path.to_str().expect("utf8 path")),
        ("RESTACT_PY_RUNNER_SHA", &wrong_sha),
    ]);
    let expected = format!(
        "warning: Python runner at {} sha256 is {actual} but RESTACT_PY_RUNNER_SHA pins \
         {wrong_sha}; refusing to register (Python tier disabled)",
        path.display()
    );
    let stderr = host.stderr_when(|s| has_line(s, &expected));
    assert!(
        stderr.lines().any(|l| l == expected),
        "expected the byte-identical line {expected:?}; full stderr:\n{stderr}"
    );
}

/// JSON twin of the Python SHA-mismatch pin above (m-1: this driven site had
/// no JSON twin).
#[test]
fn b6c7a_json_format_py_runner_sha_mismatch_is_a_warn_event_on_restact_boot() {
    let dir = private_tempdir::private_tempdir();
    let path = dir.path().join("py-runner-fixture.bin");
    let content = b"c7a fixed content for the py sha mismatch json pin";
    write_fixed_bytes(&path, content);
    let actual = sha256_hex(content);
    let wrong_sha = "3".repeat(64);
    let host = HostProc::start(&[
        ("RESTACT_PY_RUNNER_WASM", path.to_str().expect("utf8 path")),
        ("RESTACT_PY_RUNNER_SHA", &wrong_sha),
        ("RESTACT_LOG_FORMAT", "json"),
    ]);
    let expected = format!(
        "warning: Python runner at {} sha256 is {actual} but RESTACT_PY_RUNNER_SHA pins \
         {wrong_sha}; refusing to register (Python tier disabled)",
        path.display()
    );
    let stderr = host.stderr_when(|s| has_json_message(s, &expected));
    assert_json_line(&stderr, &expected, "restact.boot", "WARN");
}

/// Pin brief item 2, site 3 (registration-failure variant, JS side): the
/// SHA check is skipped (`RESTACT_JS_RUNNER_SHA` unset), and
/// `register_script_runtime` itself refuses non-wasm bytes deterministically
/// via wasmtime's component-validation error (the wasmparser cause is deterministic for these bytes) -- no
/// masking.
fn registration_failure_line(kind: &str, path: &str) -> String {
    format!("warning: could not register {kind} runtime from {path}: invalid component: failed to parse WebAssembly module: magic header not detected: bad magic number - expected=[ 0x0, 0x61, 0x73, 0x6d, ] actual=[ 0x74, 0x68, 0x69, 0x73, ] (at offset 0x0)")
}

#[test]
fn b6c7a_js_runner_registration_failure_warning_byte_identical() {
    let dir = private_tempdir::private_tempdir();
    let path = dir.path().join("not-a-wasm-component.bin");
    write_fixed_bytes(&path, b"this is definitely not a wasm component c7a-pin");
    let host = HostProc::start(&[("RESTACT_JS_RUNNER_WASM", path.to_str().expect("utf8 path"))]);
    let expected = registration_failure_line("JS", &path.display().to_string());
    let stderr = host.stderr_when(|s| has_line(s, &expected));
    assert!(
        stderr.lines().any(|l| l == expected),
        "expected the byte-identical line {expected:?}; full stderr:\n{stderr}"
    );
}

#[test]
fn b6c7a_json_format_js_runner_registration_failure_is_a_warn_event_on_restact_boot() {
    let dir = private_tempdir::private_tempdir();
    let path = dir.path().join("not-a-wasm-component.bin");
    write_fixed_bytes(&path, b"this is definitely not a wasm component c7a-pin-json");
    let host = HostProc::start(&[
        ("RESTACT_JS_RUNNER_WASM", path.to_str().expect("utf8 path")),
        ("RESTACT_LOG_FORMAT", "json"),
    ]);
    let expected = registration_failure_line("JS", &path.display().to_string());
    let stderr = host.stderr_when(|s| has_json_message(s, &expected));
    assert_json_line(&stderr, &expected, "restact.boot", "WARN");
}

#[test]
fn b6c7a_py_runner_registration_failure_warning_byte_identical() {
    let dir = private_tempdir::private_tempdir();
    let path = dir.path().join("not-a-wasm-component.bin");
    write_fixed_bytes(&path, b"this is definitely not a wasm component c7a-pin-py");
    let host = HostProc::start(&[("RESTACT_PY_RUNNER_WASM", path.to_str().expect("utf8 path"))]);
    let expected = registration_failure_line("Python", &path.display().to_string());
    let stderr = host.stderr_when(|s| has_line(s, &expected));
    assert!(
        stderr.lines().any(|l| l == expected),
        "expected the byte-identical line {expected:?}; full stderr:\n{stderr}"
    );
}

/// JSON twin of the Python registration-failure pin above (m-1: this driven
/// site had no JSON twin either).
#[test]
fn b6c7a_json_format_py_runner_registration_failure_is_a_warn_event_on_restact_boot() {
    let dir = private_tempdir::private_tempdir();
    let path = dir.path().join("not-a-wasm-component.bin");
    write_fixed_bytes(&path, b"this is definitely not a wasm component c7a-pin-py-json");
    let host = HostProc::start(&[
        ("RESTACT_PY_RUNNER_WASM", path.to_str().expect("utf8 path")),
        ("RESTACT_LOG_FORMAT", "json"),
    ]);
    let expected = registration_failure_line("Python", &path.display().to_string());
    let stderr = host.stderr_when(|s| has_json_message(s, &expected));
    assert_json_line(&stderr, &expected, "restact.boot", "WARN");
}

/// Pin brief item 2, site 4: "a demo or example bootstrap failure, if an env
/// points at a missing file" -- the JS EXAMPLE variant, DRIVEN LIVE (rule 8):
/// the REAL js-runner artifact (`RESTACT_REQUIRE_JS=1` mandates it present)
/// registers successfully, then `deploy_source` rejects a deliberately
/// invalid `hello.js`, producing `InvokeError::Guest`'s own interpreter
/// error text -- more than a source-derived line/column (m-1/m-5,
/// the review): the interpreter echoes the source's own guest-chosen
/// identifiers/literals VERBATIM, raw newlines included. The message is
/// MULTI-LINE, so this pin checks the exact three-line block via a
/// substring match on the joined text rather than a single `.lines()` hit.
fn js_example_guest_fixture() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let default = manifest.join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    if let Ok(p) = std::env::var("RESTACT_JS_RUNNER_WASM") {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return pb;
        }
    }
    default
}

#[test]
fn b6c7a_js_example_bootstrap_failure_carries_the_js_interpreters_own_error_text() {
    let runner = js_example_guest_fixture();
    if !runner.exists() {
        let msg = "examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm is missing -- \
                    set RESTACT_JS_RUNNER_WASM or run `scripts/build-js-runner.sh` before this \
                    test.";
        if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
            panic!("RESTACT_REQUIRE_JS=1 but {msg}");
        }
        eprintln!("SKIP: {msg}");
        return;
    }
    let site_dir = private_tempdir::private_tempdir();
    std::fs::create_dir_all(site_dir.path().join("examples")).expect("mkdir examples");
    std::fs::write(
        site_dir.path().join("examples/hello.js"),
        b"function invoke(i) { this is not valid javascript syntax @@@ ",
    )
    .expect("write broken hello.js fixture");
    let host = HostProc::start(&[
        ("RESTACT_SITE_DIR", site_dir.path().to_str().expect("utf8 path")),
        ("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8 path")),
    ]);
    let expected_block = "warning: could not bootstrap JS example 'hello:greet': invalid source: \
                           Error: expecting ';'\n    at verb:#:#\n";
    let stderr = host.stderr_when(|s| mask_verb_line_col(s).contains(expected_block));
    let masked_stderr = mask_verb_line_col(&stderr);
    assert!(
        masked_stderr.contains(expected_block),
        "expected the byte-identical (guest-interpreter-produced, line/column masked) block \
         {expected_block:?}; masked stderr:\n{masked_stderr}\nraw stderr:\n{stderr}"
    );
}

/// JSON twin of the JS-example pin above (m-1: the one LIVE guest-target
/// site had no JSON twin, so nothing at runtime asserted `restact.guest.boot`
/// until now).
#[test]
fn b6c7a_json_format_js_example_bootstrap_failure_is_a_warn_event_on_restact_guest_boot() {
    let runner = js_example_guest_fixture();
    if !runner.exists() {
        let msg = "examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm is missing -- \
                    set RESTACT_JS_RUNNER_WASM or run `scripts/build-js-runner.sh` before this \
                    test.";
        if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
            panic!("RESTACT_REQUIRE_JS=1 but {msg}");
        }
        eprintln!("SKIP: {msg}");
        return;
    }
    let site_dir = private_tempdir::private_tempdir();
    std::fs::create_dir_all(site_dir.path().join("examples")).expect("mkdir examples");
    std::fs::write(
        site_dir.path().join("examples/hello.js"),
        b"function invoke(i) { this is not valid javascript syntax @@@ ",
    )
    .expect("write broken hello.js fixture");
    let host = HostProc::start(&[
        ("RESTACT_SITE_DIR", site_dir.path().to_str().expect("utf8 path")),
        ("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8 path")),
        ("RESTACT_LOG_FORMAT", "json"),
    ]);
    let expected = "warning: could not bootstrap JS example 'hello:greet': invalid source: Error: \
                     expecting ';'\n    at verb:#:#\n";
    let stderr = host.stderr_when(|s| has_json_message_masked(s, expected));
    assert_json_line_masked(&stderr, expected, "restact.guest.boot", "WARN");
}

/// m-1 item 3's rule-8 sentinel twin: a `hello.js` whose SOURCE itself
/// contains a guest-chosen private-field identifier must have that
/// identifier echoed verbatim by the interpreter (presence control), and
/// EVERY JSON line carrying it must ride a `restact.guest.`-prefixed
/// target -- proving live, not just structurally, that this site's
/// guest-authored text can never land on a plain host target (MI, the
/// mutation that moves this site onto `TARGET_BOOT`, now goes RED at
/// runtime too, not only via `SITE_TABLE`).
#[test]
fn b6c7a_json_format_js_example_bootstrap_failure_sentinel_always_rides_a_guest_prefixed_target() {
    let runner = js_example_guest_fixture();
    if !runner.exists() {
        let msg = "examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm is missing -- \
                    set RESTACT_JS_RUNNER_WASM or run `scripts/build-js-runner.sh` before this \
                    test.";
        if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
            panic!("RESTACT_REQUIRE_JS=1 but {msg}");
        }
        eprintln!("SKIP: {msg}");
        return;
    }
    let site_dir = private_tempdir::private_tempdir();
    std::fs::create_dir_all(site_dir.path().join("examples")).expect("mkdir examples");
    std::fs::write(
        site_dir.path().join("examples/hello.js"),
        b"class A { m() { return this.#C7A_SENTINEL; } }",
    )
    .expect("write sentinel hello.js fixture");
    let host = HostProc::start(&[
        ("RESTACT_SITE_DIR", site_dir.path().to_str().expect("utf8 path")),
        ("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8 path")),
        ("RESTACT_LOG_FORMAT", "json"),
    ]);
    // Wait for what both assertions below read: a complete JSON event whose
    // message carries the sentinel.
    let stderr = host.stderr_when(|s| {
        s.lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).any(|v| {
            v.get("message").and_then(|m| m.as_str()).is_some_and(|m| m.contains("C7A_SENTINEL"))
        })
    });
    assert!(
        stderr.contains("C7A_SENTINEL"),
        "presence control: the guest-chosen identifier must appear somewhere on stderr; full \
         stderr:\n{stderr}"
    );
    let mut saw_sentinel_line = false;
    for line in stderr.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        let Some(msg) = v.get("message").and_then(|m| m.as_str()) else { continue };
        if !msg.contains("C7A_SENTINEL") {
            continue;
        }
        saw_sentinel_line = true;
        let target = v.get("target").and_then(|t| t.as_str()).unwrap_or_default();
        assert!(
            target.starts_with("restact.guest."),
            "a JSON line carrying the guest-chosen sentinel identifier must ride a \
             restact.guest.*-prefixed target; got {target:?}: {v}"
        );
    }
    assert!(saw_sentinel_line, "no JSON line's message carried the sentinel; full stderr:\n{stderr}");
}

/// m-1: the header called this site undrivable ("needs a build artifact this
/// worktree does not have"), but the JS runner registers just as well as the
/// PYTHON runtime -- `register_script_runtime`/`deploy_source` never inspect
/// the wasm's own declared language, only its media-type PARAMETER
/// (`MEDIA_PY` here). `deploy_source` then runs the JS PARSER over the
/// Python source, producing the SAME `InvokeError::Guest` shape as the JS
/// example pin above, on `bootstrap.rs`'s Python-example call site.
#[test]
fn b6c7a_python_example_bootstrap_failure_carries_the_js_interpreters_own_error_text_via_the_js_runner()
{
    let runner = js_example_guest_fixture();
    if !runner.exists() {
        let msg = "examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm is missing -- \
                    set RESTACT_JS_RUNNER_WASM or run `scripts/build-js-runner.sh` before this \
                    test.";
        if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
            panic!("RESTACT_REQUIRE_JS=1 but {msg}");
        }
        eprintln!("SKIP: {msg}");
        return;
    }
    let site_dir = private_tempdir::private_tempdir();
    std::fs::create_dir_all(site_dir.path().join("examples")).expect("mkdir examples");
    std::fs::write(site_dir.path().join("examples/hello.py"), b"def invoke(i):\n    return {\"x\": 1}\n")
        .expect("write hello.py fixture");
    let host = HostProc::start(&[
        ("RESTACT_SITE_DIR", site_dir.path().to_str().expect("utf8 path")),
        ("RESTACT_PY_RUNNER_WASM", runner.to_str().expect("utf8 path")),
    ]);
    let expected_block = "warning: could not bootstrap Python example 'hello-py:greet': invalid \
                           source: Error: expecting ';'\n    at verb:#:#\n";
    let stderr = host.stderr_when(|s| mask_verb_line_col(s).contains(expected_block));
    let masked_stderr = mask_verb_line_col(&stderr);
    assert!(
        masked_stderr.contains(expected_block),
        "expected the byte-identical (guest-interpreter-produced, line/column masked) block \
         {expected_block:?}; masked stderr:\n{masked_stderr}\nraw stderr:\n{stderr}"
    );
}

/// JSON twin of the Python-via-JS-runner pin above.
#[test]
fn b6c7a_json_format_python_example_bootstrap_failure_is_a_warn_event_on_restact_guest_boot() {
    let runner = js_example_guest_fixture();
    if !runner.exists() {
        let msg = "examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm is missing -- \
                    set RESTACT_JS_RUNNER_WASM or run `scripts/build-js-runner.sh` before this \
                    test.";
        if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
            panic!("RESTACT_REQUIRE_JS=1 but {msg}");
        }
        eprintln!("SKIP: {msg}");
        return;
    }
    let site_dir = private_tempdir::private_tempdir();
    std::fs::create_dir_all(site_dir.path().join("examples")).expect("mkdir examples");
    std::fs::write(site_dir.path().join("examples/hello.py"), b"def invoke(i):\n    return {\"x\": 1}\n")
        .expect("write hello.py fixture");
    let host = HostProc::start(&[
        ("RESTACT_SITE_DIR", site_dir.path().to_str().expect("utf8 path")),
        ("RESTACT_PY_RUNNER_WASM", runner.to_str().expect("utf8 path")),
        ("RESTACT_LOG_FORMAT", "json"),
    ]);
    let expected = "warning: could not bootstrap Python example 'hello-py:greet': invalid source: \
                     Error: expecting ';'\n    at verb:#:#\n";
    let stderr = host.stderr_when(|s| has_json_message_masked(s, expected));
    assert_json_line_masked(&stderr, expected, "restact.guest.boot", "WARN");
}

/// The docs:renderHTML sibling of the registration-failure pin above --
/// `deploy()` (not `deploy_source`) validates via wasmtime COMPONENT
/// parsing only, so a garbage-bytes file is enough (no `InvokeError::Guest`
/// path exists here -- rule 8 does not apply, confirmed by the header
/// table's trace).
#[test]
fn b6c7a_deploy_renderer_failure_warning_byte_identical() {
    let dir = private_tempdir::private_tempdir();
    let path = dir.path().join("not-a-wasm-component.bin");
    write_fixed_bytes(&path, b"this is definitely not a wasm component c7a-render-pin");
    let host = HostProc::start(&[("RESTACT_RENDER_WASM", path.to_str().expect("utf8 path"))]);
    let expected = "warning: could not deploy docs:renderHTML: invalid component: failed to parse WebAssembly module: magic header not detected: bad magic number - expected=[ 0x0, 0x61, 0x73, 0x6d, ] actual=[ 0x74, 0x68, 0x69, 0x73, ] (at offset 0x0)";
    let stderr = host.stderr_when(|s| has_line(s, expected));
    assert!(
        stderr.lines().any(|l| l == expected),
        "expected the byte-identical line {expected:?}; full stderr:\n{stderr}"
    );
}

#[test]
fn b6c7a_json_format_deploy_renderer_failure_is_a_warn_event_on_restact_boot() {
    let dir = private_tempdir::private_tempdir();
    let path = dir.path().join("not-a-wasm-component.bin");
    write_fixed_bytes(&path, b"this is definitely not a wasm component c7a-render-pin-json");
    let host = HostProc::start(&[
        ("RESTACT_RENDER_WASM", path.to_str().expect("utf8 path")),
        ("RESTACT_LOG_FORMAT", "json"),
    ]);
    let expected = "warning: could not deploy docs:renderHTML: invalid component: failed to parse WebAssembly module: magic header not detected: bad magic number - expected=[ 0x0, 0x61, 0x73, 0x6d, ] actual=[ 0x74, 0x68, 0x69, 0x73, ] (at offset 0x0)";
    let stderr = host.stderr_when(|s| has_json_message(s, expected));
    assert_json_line(&stderr, expected, "restact.boot", "WARN");
}

/// A valid verb component: the world's `invoke` export on a trivial core module.
const VERB_COMPONENT: &str = r#"(component
  (core module $m
    (memory (export "memory") 1)
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 0)
    (func (export "invoke") (param i32 i32) (result i32) i32.const 0))
  (core instance $i (instantiate $m))
  (type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $i "invoke") (memory (core memory $i "memory")) (realloc (core func $i "realloc")))))"#;

/// m-1: the header called the "could not seed docs/{stem}" site undrivable
/// ("needs a genuinely valid wasm COMPONENT at RESTACT_RENDER_WASM this
/// worktree does not have"), but a trivial hand-built component
/// (`VERB_COMPONENT`: the world's `invoke` export and no imports) passes
/// `deploy()`'s link and export checks (the JS runner itself would be REFUSED
/// as a Function here, since it imports `rest-act:plugin/llm@0.1.0`; this
/// component has no such import to reject; a component without the `invoke`
/// export is refused outright). That's enough to reach `bootstrap_docs`'s
/// docs-seeding loop. The loop seeds only the fixed `SEEDED_DOCS` list, so a
/// reserved-`@` file in `RESTACT_DOCS_DIR` is never reached; the refusal is
/// driven instead through the per-owner object cap: with
/// `RESTACT_QUOTA_OBJECTS=1` the anonymous bootstrap's first seed (`README`,
/// which sorts first) takes the one slot and the second (`architecture`) is
/// refused with `InvokeError::Quota`, Debug-printed. Host text throughout.
#[test]
fn b6c7a_docs_seed_object_cap_refusal_warning_byte_identical() {
    let component_bytes = wat::parse_str(VERB_COMPONENT).expect("parse the verb component");
    let render_dir = private_tempdir::private_tempdir();
    let render_path = render_dir.path().join("render.wasm");
    std::fs::write(&render_path, &component_bytes).expect("write empty component");
    let docs_dir = private_tempdir::private_tempdir();
    std::fs::write(docs_dir.path().join("README.md"), "# One\n").expect("write README.md");
    std::fs::write(docs_dir.path().join("architecture.md"), "# Two\n").expect("write architecture.md");
    let host = HostProc::start(&[
        ("RESTACT_RENDER_WASM", render_path.to_str().expect("utf8 path")),
        ("RESTACT_DOCS_DIR", docs_dir.path().to_str().expect("utf8 path")),
        ("RESTACT_QUOTA_OBJECTS", "1"),
    ]);
    let expected = "warning: could not seed docs/architecture: Quota(QuotaHit { dimension: \"objects\", retry_after_secs: None })";
    let stderr = host.stderr_when(|s| has_line(s, expected));
    assert!(
        stderr.lines().any(|l| l == expected),
        "expected the byte-identical line {expected:?}; full stderr:\n{stderr}"
    );
}

/// JSON twin of the docs-seed refusal pin above.
#[test]
fn b6c7a_json_format_docs_seed_object_cap_refusal_is_a_warn_event_on_restact_boot() {
    let component_bytes = wat::parse_str(VERB_COMPONENT).expect("parse the verb component");
    let render_dir = private_tempdir::private_tempdir();
    let render_path = render_dir.path().join("render.wasm");
    std::fs::write(&render_path, &component_bytes).expect("write empty component");
    let docs_dir = private_tempdir::private_tempdir();
    std::fs::write(docs_dir.path().join("README.md"), "# One\n").expect("write README.md");
    std::fs::write(docs_dir.path().join("architecture.md"), "# Two\n").expect("write architecture.md");
    let host = HostProc::start(&[
        ("RESTACT_RENDER_WASM", render_path.to_str().expect("utf8 path")),
        ("RESTACT_DOCS_DIR", docs_dir.path().to_str().expect("utf8 path")),
        ("RESTACT_QUOTA_OBJECTS", "1"),
        ("RESTACT_LOG_FORMAT", "json"),
    ]);
    let expected = "warning: could not seed docs/architecture: Quota(QuotaHit { dimension: \"objects\", retry_after_secs: None })";
    let stderr = host.stderr_when(|s| has_json_message(s, expected));
    assert_json_line(&stderr, expected, "restact.boot", "WARN");
}

/// Pin brief item 4: "a demo or example bootstrap failure, if an env points
/// at a missing file" -- the DEMO variant, driven by DEFAULT ABSENCE
/// (`examples/demo/target/.../demo.wasm` is not built in any of this task's
/// environments; this is the exact line T4's now-removed exemption named).
fn demo_bootstrap_failure_prefix(demo_path: &str) -> String {
    format!("warning: could not bootstrap demo from {demo_path}: ")
}

#[test]
fn b6c7a_demo_bootstrap_default_missing_wasm_warning_byte_pinned() {
    let host = HostProc::start(&[]);
    let default_path = "examples/demo/target/wasm32-wasip1/release/demo.wasm";
    let expected = format!("{}No such file or directory (os error #)", demo_bootstrap_failure_prefix(default_path));
    let stderr = host.stderr_when(|s| s.lines().any(|l| mask_os_error_code(l) == expected));
    let masked: Vec<String> = stderr.lines().map(mask_os_error_code).collect();
    assert!(
        masked.iter().any(|l| l == &expected),
        "expected the byte-identical (os-error-masked) line {expected:?}; masked \
         stderr:\n{masked:#?}\nraw stderr:\n{stderr}"
    );
}

#[test]
fn b6c7a_json_format_demo_bootstrap_default_missing_wasm_is_a_warn_event_on_restact_boot() {
    let host = HostProc::start(&[("RESTACT_LOG_FORMAT", "json")]);
    let default_path = "examples/demo/target/wasm32-wasip1/release/demo.wasm";
    let prefix = demo_bootstrap_failure_prefix(default_path);
    let stderr = host.stderr_when(|s| {
        s.lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).any(|v| {
            v.get("message").and_then(|m| m.as_str()).is_some_and(|m| m.starts_with(&prefix))
        })
    });
    let found = stderr.lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).find(|v| {
        v.get("message").and_then(|m| m.as_str()).is_some_and(|m| m.starts_with(&prefix))
    });
    let v = found.unwrap_or_else(|| panic!("no JSON line's message started with {prefix:?}; full stderr:\n{stderr}"));
    assert_eq!(v["target"], "restact.boot", "wrong target: {v}");
    assert_eq!(v["level"], "WARN", "wrong level: {v}");
}

/// R2-m3(b) (the review round 2): the demo bootstrap warning above is
/// driven only by a MISSING file (`std::fs::read`'s `io::Error`), which is
/// why the pin header called `{e}` "here always a plain `std::fs::read`
/// `io::Error`". But `bootstrap_demo` calls `state.exec.deploy(...)` (the
/// SAME `compile_code`-only path `docs:renderHTML`/`docs:renderPDF` use), so
/// once the file exists and parses as a component, `{e}` can ALSO carry
/// `DeployError::DisallowedImport` -- a component author's own import name,
/// not host-fixed text. This is the fourth `compile_code`-only call site
/// m-6 named a count for but didn't list (`facade.rs`'s `TARGET_GUEST_BOOT`
/// doc, the `:388` pin-header row).
#[test]
fn b6c7a_demo_bootstrap_disallowed_import_warning_byte_identical() {
    let component_bytes = wat::parse_str(r#"(component (import "c7ar:sentinel/evil@0.1.0" (func)))"#)
        .expect("parse a component with one disallowed import");
    let dir = private_tempdir::private_tempdir();
    let path = dir.path().join("demo.wasm");
    std::fs::write(&path, &component_bytes).expect("write the demo component");
    let host = HostProc::start(&[("RESTACT_DEMO_WASM", path.to_str().expect("utf8 path"))]);
    let expected = format!(
        "{}disallowed import: c7ar:sentinel/evil@0.1.0",
        demo_bootstrap_failure_prefix(path.to_str().expect("utf8 path"))
    );
    let stderr = host.stderr_when(|s| has_line(s, &expected));
    assert!(
        stderr.lines().any(|l| l == expected),
        "expected the byte-identical line {expected:?}; full stderr:\n{stderr}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// Pin 3 -- filter (pin brief item 3): RESTACT_LOG=error hides a bootstrap
// WARN but not a secrets `fatal:`; `restact.secrets=off` silences the fatal
// line (the documented D3(c) residual -- asserted AS DOCUMENTED, not
// treated as a defect). Every absence assertion carries a same-payload
// presence control (review B6-c5.md's m-1 pattern).
// ═════════════════════════════════════════════════════════════════════════

#[test]
fn b6c7a_restact_log_error_hides_the_bootstrap_warn_but_not_the_secrets_fatal() {
    // Half 1: RESTACT_LOG=error hides the bootstrap WARN (the default
    // demo-missing-wasm line).
    let host = HostProc::start(&[("RESTACT_LOG", "error")]);
    // An ABSENCE has no condition of its own to wait on: wait for the
    // capture to stop growing (the pre-existing barrier), and the presence
    // control below waits on its own line.
    host.settle();
    let stderr = host.stderr_text();
    assert!(
        !stderr.lines().any(|l| l.starts_with("warning: could not bootstrap demo from ")),
        "RESTACT_LOG=error must hide the WARN-level demo-bootstrap line via a live EnvFilter; \
         full stderr:\n{stderr}"
    );
    // Presence control: a second host differing ONLY in RESTACT_LOG (unset)
    // must print the byte-identical line.
    let host2 = HostProc::start(&[]);
    let default_path = "examples/demo/target/wasm32-wasip1/release/demo.wasm";
    let prefix = demo_bootstrap_failure_prefix(default_path);
    let stderr2 = host2.stderr_when(|s| s.lines().any(|l| l.starts_with(&prefix)));
    assert!(
        stderr2.lines().any(|l| l.starts_with(&prefix)),
        "presence control: with RESTACT_LOG unset (the ONLY difference from the host above), \
         the demo-bootstrap warning MUST print; full stderr:\n{stderr2}"
    );

    // Half 2: RESTACT_LOG=error must NOT hide a secrets `fatal:` (ERROR)
    // line -- a presence assertion, so no separate control is needed.
    let (code, stderr3) = run_to_exit(
        &[("RESTACT_SECRETS_URL", "file:/tmp/c7a-unused-2.json"), ("RESTACT_LOG", "error")],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(1), "stderr:\n{stderr3}");
    assert!(
        stderr3.lines().any(|l| l == secrets_partial_config_fatal_line()),
        "RESTACT_LOG=error must NOT hide an ERROR-level secrets fatal line; full \
         stderr:\n{stderr3}"
    );
}

/// The documented D3(c) residual: `restact.secrets=off` silences even the
/// `fatal:` line (an explicit, narrower-than-`error` directive can quiet
/// anything, matching cluster 3+4's egress precedent and cluster 6's
/// `restact.boot=off` pin). Asserted as documented, not treated as a defect
/// -- the brief's own instruction.
#[test]
fn b6c7a_restact_secrets_off_silences_the_secrets_fatal_line() {
    // m-3: a bare `restact.secrets=off` has no GLOBAL
    // level, so it silences everything -- an absence assertion under it
    // holds no matter what target the line actually rides, which is why the
    // documented residual spelling is `info,restact.secrets=off`
    // (`configuration.md`, ADR D3(c)). Under that spelling a drifted target
    // (e.g. `restact.secretz`) no longer matches the `off` directive, and
    // the base `info` level lets the ERROR-level fatal line through anyway.
    let (code, stderr) = run_to_exit(
        &[
            ("RESTACT_SECRETS_URL", "file:/tmp/c7a-unused-3.json"),
            ("RESTACT_LOG", "info,restact.secrets=off"),
        ],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(1), "the boot refusal itself must still occur; stderr:\n{stderr}");
    assert!(
        !stderr.lines().any(|l| l == secrets_partial_config_fatal_line()),
        "RESTACT_LOG=info,restact.secrets=off must silence the secrets fatal line (documented \
         D3(c) residual); full stderr:\n{stderr}"
    );
    // Presence control: the SAME payload with RESTACT_LOG unset prints it.
    let (code2, stderr2) =
        run_to_exit(&[("RESTACT_SECRETS_URL", "file:/tmp/c7a-unused-3.json")], Duration::from_secs(30));
    assert_eq!(code2, Some(1), "stderr:\n{stderr2}");
    assert!(
        stderr2.lines().any(|l| l == secrets_partial_config_fatal_line()),
        "presence control: with RESTACT_LOG unset (the ONLY difference), the byte-identical \
         fatal line MUST print; full stderr:\n{stderr2}"
    );
    // Second control (m-3): silencing a DIFFERENT target (`restact.boot`)
    // must never silence THIS line -- proving the absence above is really
    // keyed on `restact.secrets`, not on some broader/wrong match.
    let (code3, stderr3) = run_to_exit(
        &[
            ("RESTACT_SECRETS_URL", "file:/tmp/c7a-unused-3.json"),
            ("RESTACT_LOG", "info,restact.boot=off"),
        ],
        Duration::from_secs(30),
    );
    assert_eq!(code3, Some(1), "stderr:\n{stderr3}");
    assert!(
        stderr3.lines().any(|l| l == secrets_partial_config_fatal_line()),
        "RESTACT_LOG=info,restact.boot=off must NOT silence the secrets fatal line -- it names a \
         different target entirely; full stderr:\n{stderr3}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// Rule 9: EVERY converted site's level, target and args, via the shared
// `site_pin` helper (n-1, the review: production is now converted,
// so this comment's original "RED before conversion, pasted in the
// authoring report" framing is stale history, not current status --
// `b6c7a_every_site_has_pinned_level_target_and_args` below is GREEN).
// ═════════════════════════════════════════════════════════════════════════

const SITE_TABLE: &[site_pin::SitePin] = &[
    // -- secrets.rs (9 sites) --
    site_pin::SitePin {
        file: "src/secrets.rs",
        fragment: "fatal: cannot open RESTACT_SECRETS_URL={path}: {e}",
        level: "error",
        target: "TARGET_SECRETS",
        args: "",
    },
    site_pin::SitePin {
        file: "src/secrets.rs",
        fragment: "fatal: RESTACT_SECRETS_URL secrets file failed its boot check: {e}",
        level: "error",
        target: "TARGET_SECRETS",
        args: "",
    },
    site_pin::SitePin {
        file: "src/secrets.rs",
        fragment: "fatal: RESTACT_SECRETS_URL and RESTACT_SECRETS_MOUNT must be set together — set both, or neither",
        level: "error",
        target: "TARGET_SECRETS",
        args: "",
    },
    site_pin::SitePin {
        file: "src/secrets.rs",
        fragment: "fatal: RESTACT_SECRETS_URL selects the OpenBao backend (an http(s):// scheme), but this binary was built without the `openbao` Cargo feature. Deliberately fatal rather than a warning-and-fallback (the RESTACT_DATABASE_URL precedent): there is no functional fallback here — continuing would leave the configured mount an ordinary object prefix, where a client's {{\\\"value\\\":…}} PUT persists the secret in the object store, exactly the class this feature exists to remove. Rebuild with `--features openbao`, or point RESTACT_SECRETS_URL at a `file:` path.",
        level: "error",
        target: "TARGET_SECRETS",
        args: "",
    },
    site_pin::SitePin {
        file: "src/secrets.rs",
        fragment: "fatal: RESTACT_SECRETS_URL='{u}' has an unrecognized scheme (expected file: or http(s)://)",
        level: "error",
        target: "TARGET_SECRETS",
        args: "",
    },
    site_pin::SitePin {
        file: "src/secrets.rs",
        fragment: "fatal: RESTACT_SECRETS_URL selects the OpenBao backend, but RESTACT_SECRETS_TOKEN_FILE is not set — the backend credential is a token FILE, never inline env",
        level: "error",
        target: "TARGET_SECRETS",
        args: "",
    },
    site_pin::SitePin {
        file: "src/secrets.rs",
        fragment: "fatal: cannot open the OpenBao secrets backend at RESTACT_SECRETS_URL={url} (RESTACT_SECRETS_TOKEN_FILE={token_file}): {e}",
        level: "error",
        target: "TARGET_SECRETS",
        args: "",
    },
    site_pin::SitePin {
        file: "src/secrets.rs",
        fragment: "fatal: RESTACT_SECRETS_URL OpenBao backend failed its boot check: {e}",
        level: "error",
        target: "TARGET_SECRETS",
        args: "",
    },
    site_pin::SitePin {
        file: "src/secrets.rs",
        fragment: "secrets-audit: op={op} path={object_path} principal={principal} outcome={outcome} ts={}",
        level: "info",
        target: "TARGET_GUEST_AUDIT_SECRETS",
        args: "crate::store::now_unix()",
    },
    // -- bootstrap.rs (9 sites) --
    site_pin::SitePin {
        file: "src/bootstrap.rs",
        fragment: "warning: {kind} runner file {path} named by {wasm_var} cannot be read: {e}; {tier_name} tier off",
        level: "warn",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/bootstrap.rs",
        fragment: "warning: {kind} runner file {path} not found but {pin_note}; {tier_name} tier withdrawn",
        level: "warn",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/bootstrap.rs",
        fragment: "warning: {kind} runner at {path} sha256 is {actual} but {source} pins {expected}; refusing to register ({tier_name} tier disabled){hint}",
        level: "warn",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/bootstrap.rs",
        fragment: "warning: could not register {kind} runtime from {path}: {e}",
        level: "warn",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/bootstrap.rs",
        fragment: "warning: the {kind} runner at {path} hit the compile CPU limit of {seconds} s (RESTACT_COMPILE_CPU_SECONDS); {tier_state}, raise the limit and restart to register it",
        level: "warn",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/bootstrap.rs",
        fragment: "warning: the {kind} runner at {path} was stopped at the compile wall-clock limit of {seconds} s, which RESTACT_COMPILE_CPU_SECONDS sets; {tier_state}, raise the variable and restart to register it",
        level: "warn",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/bootstrap.rs",
        fragment: "warning: could not bootstrap JS example '{route}': {e}",
        level: "warn",
        target: "TARGET_GUEST_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/bootstrap.rs",
        fragment: "warning: could not bootstrap Python example '{route}': {e}",
        level: "warn",
        target: "TARGET_GUEST_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/bootstrap.rs",
        fragment: "warning: could not deploy {route}: {e}",
        level: "warn",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/bootstrap.rs",
        fragment: "warning: could not seed docs/{stem}: {e:?}",
        level: "warn",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/bootstrap.rs",
        fragment: "warning: could not bootstrap demo from {demo_path}: {e}",
        level: "warn",
        target: "TARGET_BOOT",
        args: "",
    },
];

#[test]
fn b6c7a_every_site_has_pinned_level_target_and_args() {
    assert_eq!(
        SITE_TABLE.len(),
        20,
        "cluster 7a's re-inventory named 20 converted sites (9 in secrets.rs, 11 in \
         bootstrap.rs); restact#485 folded the six JS and Python runner sites into four in one \
         parameterized function, one of them new (an unreadable explicit path), and the compile-limit \
         boot lines add two, so bootstrap.rs has 11 and the table has 20"
    );
    let failures = site_pin::check_sites(SITE_TABLE);
    assert!(
        failures.is_empty(),
        "ADR-0100 B.6 rule 9: every converted site's level, target and args must match -- \
         mismatches:\n{failures:#?}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// Facade constants -- a source-text check, no compile dependency.
// ═════════════════════════════════════════════════════════════════════════

#[test]
fn b6c7a_facade_mints_the_new_target_constants() {
    let facade =
        std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/telemetry/facade.rs"))
            .expect("read src/telemetry/facade.rs");
    let expected = [
        ("TARGET_SECRETS", "restact.secrets"),
        ("TARGET_GUEST_AUDIT_SECRETS", "restact.guest.audit.secrets"),
        ("TARGET_GUEST_BOOT", "restact.guest.boot"),
    ];
    let mut missing = Vec::new();
    for (name, value) in expected {
        let needle = format!("pub(crate) const {name}: &str = \"{value}\";");
        if !facade.contains(&needle) {
            missing.push(needle);
        }
    }
    assert!(
        missing.is_empty(),
        "ADR-0100 B.6 cluster 7a: src/telemetry/facade.rs must mint every one of these \
         `pub(crate) const` target definitions (SITE_TABLE above resolves target names against \
         exactly this file; TARGET_BOOT is REUSED from cluster 6 and asserted separately \
         nowhere -- SITE_TABLE's own resolution already requires it to exist); missing:\n{missing:#?}"
    );
    assert!(
        facade.contains("pub(crate) const TARGET_BOOT: &str = \"restact.boot\";"),
        "TARGET_BOOT must still exist (reused from cluster 6, per the brief's own instruction)"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// Structural: zero `eprintln!` in EITHER file's production code (rule 7) --
// unlike cluster 6's `lib.rs`, neither file has a pre-init P-style
// allowlist line (see the header's Rule P section), so BOTH counts must be
// exactly zero once this cluster's implementer converts.
// ═════════════════════════════════════════════════════════════════════════

fn count_production_eprintln(rel: &str) -> Vec<String> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {rel}: {e}"));
    let lines: Vec<&str> = text.lines().collect();
    let mut in_test_mod = false;
    let mut offenders = Vec::new();
    for (lineno, line) in lines.iter().enumerate() {
        if in_test_mod {
            if line.starts_with('}') {
                in_test_mod = false;
            }
            continue;
        }
        let next_is_inline_mod = lines
            .get(lineno + 1)
            .is_some_and(|n| n.starts_with("mod ") && n.trim_end().ends_with('{'));
        if *line == "#[cfg(test)]" && next_is_inline_mod {
            in_test_mod = true;
            continue;
        }
        if line.trim_start().starts_with("//") {
            continue;
        }
        if line.contains("eprintln!") {
            offenders.push(format!("{rel}:{}: {}", lineno + 1, line.trim()));
        }
    }
    offenders
}

#[test]
fn b6c7a_zero_eprintln_survives_in_secrets_rs_production_code() {
    let offenders = count_production_eprintln("src/secrets.rs");
    assert!(
        offenders.is_empty(),
        "ADR-0100 B.6 cluster 7a: every `eprintln!` in src/secrets.rs production code must \
         convert to a `tracing` event (conversion rule 7; no P-style allowlist applies here -- \
         see this file's header 'Rule P' section); remaining:\n{offenders:#?}"
    );
}

#[test]
fn b6c7a_zero_eprintln_survives_in_bootstrap_rs_production_code() {
    let offenders = count_production_eprintln("src/bootstrap.rs");
    assert!(
        offenders.is_empty(),
        "ADR-0100 B.6 cluster 7a: every `eprintln!` in src/bootstrap.rs production code must \
         convert to a `tracing` event (conversion rule 7; no P-style allowlist applies here); \
         remaining:\n{offenders:#?}"
    );
}
