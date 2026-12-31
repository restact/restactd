//! ADR-0100 B.6 cluster 6 (`host/src/lib.rs`'s boot/auth/lifecycle
//! diagnostics) -- the `eprintln!` -> `tracing` conversion pins, per
//! the conversion brief's
//! "Per-cluster pins"/"Conversion rules" and
//! the brief's
//! orchestrator rulings (P/S/Levels/Targets). Tests only -- the production
//! conversion (`lib.rs`, `facade.rs`) landed at 27cb9b4 and is APPROVED;
//! this fix round (test-only, per that review's B-1/B-2/
//! m-1..m-5) does not touch it.
//!
//! (n-5, the review: every `lib.rs:NNNN` citation in this header is
//! from a7808b2/27cb9b4's own line numbers and drifts by a few lines with
//! any later comment-only edit -- `SITE_TABLE` below is the byte-exact
//! source of truth, matched by message-literal fragment, never by line
//! number.)
//!
//! ## Re-inventory (rg-confirmed, `#[cfg(test)]`/comments excluded): 19 sites
//!
//! ## PRE-INIT-REACHABLE FINDINGS -- listed FIRST per the brief's own
//! instruction ("record ... for me to rule on"; these two rows are NOT
//! pinned as converted, ruling P):
//!
//! | Site | Pre-init reachable | Path |
//! |---|---|---|
//! | `lib.rs:612` `"restact: register_route ignored -- invalid HTTP method {method:?}"` | **YES** | `HostBuilder::register_route` executes its body IMMEDIATELY when an embedder calls it while building the `HostBuilder` value -- e.g. a downstream embedder's `main.rs` build function chains `.register_route(...)` calls BEFORE ever calling `restactd::run(builder)`. `run()` is the ONLY place `telemetry::init` is called (`lib.rs:916`). So an embedder that passes an unparseable HTTP method string to `.register_route` before calling `run` hits this `eprintln!` with NO subscriber installed -- converting it to a `tracing` event would SILENTLY LOSE the diagnostic (a regression from today's always-printed `eprintln!`), exactly the failure mode ruling P warns about. |
//! | `lib.rs:620` `"restact: register_route ignored -- unsupported method {parsed} (use GET/POST/PUT/PATCH/DELETE/HEAD/OPTIONS)"` | **YES** | Same call site (`HostBuilder::register_route`), the sibling branch (`axum::routing::MethodFilter::try_from` fails). Identical pre-init reachability argument as `:612`. |
//!
//! **Recommendation applied by this pin file, and BORNE OUT by the landed
//! conversion:** both sites extend ruling P's own rationale --
//! "the pre-subscriber boot path ... stays `eprintln!` by design" --
//! because they are reachable BEFORE `run()`/`telemetry::init` for exactly
//! the same structural reason as the P line itself (`lib.rs:917`), not
//! merely a case of "init itself reporting failure". The structural
//! eprintln!-count pin below (`b6c6_eprintln_allowlist_is_exactly_p_and_
//! register_route`) therefore expects THREE surviving `eprintln!` lines --
//! `:917` (P) plus `:612`/`:620` -- not the brief's literal "the only
//! `eprintln!` ... is the one allowlisted P line" (which this file's
//! header table shows is not achievable without the regression rule P
//! itself exists to prevent). If a FUTURE ruling differs (e.g. an
//! embedder-facing API change makes `register_route` lazy, or the
//! subscriber is installed even earlier), this pin file's structural test
//! needs a matching edit in the SAME change as that ruling.
//!
//! ## Verdict table -- every other site (17 sites, matching `SITE_TABLE`'s
//! own length below -- corrected from a stale "16 sites" here, M-4 nit,
//! the review: ADR-0100 F-2 split the original
//! single `warning: cannot open RESTACT_DATA_DIR=...` conversion site into a
//! fatal PAIR, adding one `tracing::` call site -- see
//! `b6c6_every_site_has_pinned_level_target_and_args`'s own assertion
//! message for the arithmetic; the P line, `:917`, stays `eprintln!` by
//! design and is not itself converted or pinned here beyond the structural
//! allowlist)
//!
//! Level rulings applied: a `fatal:`-prefixed line that `exit`s is ERROR; an
//! `error:`-prefixed line that reports a failed operation (even one that
//! does not `exit`, e.g. the two OIDC config refusals) is ERROR per the
//! general "a line reporting a failure ... is error" rule
//! (conversion brief rule 2); `warning:`/`auth: WARNING` lines are
//! WARN; `shutdown signal received ...` is an INFO lifecycle notice; the
//! `coordinator: cross-process advisory locks ...` line reports a
//! successful, non-degraded outcome ("everything else") so it is INFO;
//! `{LOG_READYZ} store_unreachable` has no existing pins anywhere in the
//! tree (`rg -n 'LOG_READYZ|restact.readyz' host/tests` -- no hits), so its
//! level is WARN per the ruling's own default; `auth: OIDC rejected token:
//! {e}` reports a per-request 401 (a routine, non-paging, degraded/handled
//! outcome, not a host malfunction) so it is WARN, matching the "warning:"
//! family's semantics rather than the boot `fatal:`/`error:` family's.
//!
//! | Site | Level | Target | Why |
//! |---|---|---|---|
//! | `lib.rs:257` `"fatal: cannot connect to RESTACT_DATABASE_URL: {e}"` | ERROR | `TARGET_BOOT` | `fatal:` + `exit(1)`; `{e}` is `sqlx`'s own connection-error Display (host/library text -- no caller/guest bytes ever reach `open_backends`, which runs only from `serve` (post-init, parent-only: `run_worker` returns before `serve` is ever called, `lib.rs:923-925`)). `#[cfg(feature = "postgres")]`-gated in production, but the site_pin structural check is TEXTUAL (reads the file as text, feature-flag-independent), so it is pinned unconditionally; the PROCESS-LEVEL byte pin below is feature-gated (`#[cfg(feature = "postgres")]`) since the branch is only compiled with that feature. |
//! | `lib.rs:319` `"fatal: RESTACT_DATABASE_URL is set but this binary was built without the \`postgres\` feature; use the \`restactd-full\` download or the \`-full\` image, or build with \`--features postgres\`, or unset RESTACT_DATABASE_URL"` | ERROR | `TARGET_BOOT` | `fatal:` + `exit(1)` (restact#477): an operator who set `RESTACT_DATABASE_URL` asked for the shared store, so a binary that cannot open it refuses rather than falling back. Fully static host text. `#[cfg(not(feature = "postgres"))]`-gated; this is the branch a DEFAULT build compiles, so the process-level byte pin below drives THIS site when the postgres feature is absent. |
//! | `lib.rs:281-286` (ADR-0100 F-2) `"fatal: cannot open RESTACT_DATA_DIR={dir}: {e}"` + a static second line | ERROR (was WARN) | `TARGET_BOOT` | No longer a degraded fallback -- `fatal:` + `exit(1)`, the SAME shape as the lock-establishment fatal pair below: an operator who set `RESTACT_DATA_DIR` asked for durability, so `FsStore::open` failing for ANY reason (unwritable dir, corrupt `format.json`, corrupt `deployments.json`/`registrations.json`) now refuses to boot rather than silently/loudly falling back to an ephemeral `MemStore`. `{dir}` is the OPERATOR's own `RESTACT_DATA_DIR` env value, `{e}` is `FsStore::open`'s own `io::Result` error (host/library text -- for a corrupt manifest, position-only per ADR-0100 F-2's `read_manifest_or_refuse`, never the record's own content). Pin brief item 2's named "RESTACT_DATA_DIR unwritable dir" process-level byte pin, now `b6c6_data_dir_unwritable_fatal_byte_pinned_os_error_masked_exits_nonzero`; the corrupt-manifest case adds `b6c6_data_dir_corrupt_deployments_manifest_fatal_exits_nonzero_no_echo_no_overwrite`. |
//! | `lib.rs:333-336` `"coordinator: cross-process advisory locks at {dir}/store/locks (process isolation over a filesystem store; ADR-0072)"` | INFO | `TARGET_BOOT` | Reports a SUCCESSFUL outcome (locks established) -- "everything else" (rule 2); `{dir}` is the operator's `RESTACT_DATA_DIR`. **Worker-reachable**: `select_fs_coordinator` (which this line lives inside) is called from BOTH `open_backends` (parent, `serve`, post-init) AND `build_worker_executor` (`lib.rs:2105`, called from `run_worker` -- the `RESTACT_WORKER` re-exec path, ALSO post-init since `run()` calls `telemetry::init` before branching to `run_worker` at `:923-924`). Since the writer is `.with_writer(std::io::stderr)` (unconditionally, matching every other converted site in this tree), this is NOT a worker-stdout violation -- but per pin brief item 7 ("no new pin is needed UNLESS a site is reachable from `run_worker`" -- this one is), a new pin IS added: `b6c6_coordinator_locks_worker_reachable_never_leaks_to_parent_stdout` below drives an actual worker spawn and asserts the parent's own stdout stays clean. |
//! | `lib.rs:340` `"fatal: cannot establish cross-process object-write locks: {e}"` | ERROR | `TARGET_BOOT` | `fatal:` + `exit(1)`; `{e}` is `FileLockCoordinator::open_server`'s own `io::Error`, host/library text. Same worker-reachability note as `:333` (same enclosing function). **Fix round 1 (B-2): this branch IS cheaply drivable and now IS driven live** -- no concurrent holder or permissions trick is needed; a plain regular FILE (not a directory) already sitting at the `locks` subdirectory's own path makes `fs::create_dir_all` fail with `File exists`, which `b6c6_lock_establishment_fatal_pair_byte_pinned_and_exits_nonzero` below drives via `RESTACT_ISOLATION=process` alone. |
//! | `lib.rs:341-349` (the long `RESTACT_ISOLATION=process ...` explanation, a SECOND `eprintln!` call immediately after `:340`) | ERROR | `TARGET_BOOT` | Same call site/failure as `:340` (the "fatal line, then refuse" precedent the review's m-1 names for `secrets.rs`) but a DISTINCT `eprintln!` call -> a DISTINCT `tracing::error!` event (rule 1 is per-literal, and c34's own `management.rs`/`:663`-style precedent never merges two separate `eprintln!` calls into one event). No interpolation; fully static host text (mentions `$policy`/`RESTACT_ISOLATION` by name, never a caller/guest value). |
//! | `lib.rs` `"fatal: cross-process object-write locks need their stripe seed: {e}"` + a static second line | ERROR | `TARGET_BOOT` | `fatal:` + `exit(1)` for a missing or invalid `locks/stripe.key` (ADR-0072); `{e}` is the coordinator's own seed error, host/library text. The second line gives the seed's remedy; driven by `b6c6_stripe_seed_fatal_pair_gives_the_seed_remedy_and_exits_nonzero`. |
//! | `lib.rs:951-956` `"fatal: RESTACT_GOVERNED_CREATION=1 requires RESTACT_POLICY_INHERITANCE=1 (ADR-0085) -- without it every create would be judged \"ungoverned\" and, since verbs can never write $policy, every verb-driven create would refuse; set RESTACT_POLICY_INHERITANCE=1 or unset RESTACT_GOVERNED_CREATION"` | ERROR | `TARGET_BOOT` | `fatal:` + `exit(1)`; fully static (no interpolation at all -- the format string has no `{}`). Reachable ONLY from `serve` (parent-only, post-init, per its own doc comment: "never on the `RESTACT_WORKER` re-exec path"). This is the ERROR-level line this pin file drives for the filter-pair test (pin item 4): cheap, deterministic, needs no postgres feature. |
//! | `lib.rs:1054-1057` `"fatal: RESTACT_ISOLATION=process needs a durable store: set RESTACT_DATA_DIR or RESTACT_DATABASE_URL, or unset RESTACT_ISOLATION to run in-process"` | ERROR | `TARGET_BOOT` | `fatal:` + `exit(1)`; fully static. Pinned black-box in `boot_refusals_568_555.rs`. |
//! | `lib.rs:1110-1114` `"auth: WARNING -- RESTACT_TRUSTED_IDENTITY_HEADER is consulted BEFORE OIDC and wins; the unsigned trusted header overrides the verified OIDC token. Only safe if the host is reachable solely via the proxy that sets/strips that header."` | WARN | `TARGET_BOOT` | `auth: WARNING` per the Levels ruling; fully static; an auth/OIDC CONFIGURATION warning evaluated once at boot (the "auth/OIDC configuration warnings" bucket the Targets ruling names for `restact.boot`), distinct from the PER-REQUEST `:2322` site below. Pin brief item 2's named "trusted-header-plus-OIDC" process-level byte pin -- driven below (a syntactically valid but never-fetched OIDC config, so no live JWKS network call is needed). |
//! | `lib.rs:1135-1138` `"warning: RESTACT_OBJECT_BINDING='{raw}' is not recognized (expected implicit\|strict); using implicit"` | WARN | `TARGET_BOOT` | Degraded fallback (falls back to `implicit`), not a failure; `{raw}` is the operator's own `RESTACT_OBJECT_BINDING` env value. Pin brief item 2's named "object-binding warning" process-level byte pin. |
//! | `lib.rs:1419` `"{} store_unreachable err={e}"` (args: `telemetry::facade::LOG_READYZ`) | WARN | `LOG_READYZ` (existing facade constant, REUSED per the Targets ruling's own worked example -- `"restact.readyz"`; no existing pin anywhere names a level for it, so WARN is this ruling's own default) | Per-request (`GET /readyz`), reachable only after `build_router`/`serve` (post-init); `{e}` is `Store::ping`'s own error (host/library text -- `sqlx`/filesystem I/O, never guest-influenced). Not driven live here (needs the durable store to fail AFTER a successful boot, which is not cheap to fault-inject without a live postgres or a mid-life permissions trick on an already-open FS store); pinned structurally only. |
//! | (restact#415) `build_oidc_config` now returns `Err`; `serve` emits ONE `"fatal: {e}"` ERROR on `TARGET_BOOT` and exits 1 for a non-https JWKS URL, an invalid `RESTACT_OIDC_JWT_HEADER` or a partial OIDC set. The former `error:`/`warning:` sites (OIDC left off) are gone; the `b6c6_oidc_*` tests below pin the refusal lines and exit code. |
//! | `lib.rs:2072` `"shutdown signal received; draining in-flight requests"` | INFO | `TARGET_LIFECYCLE` (new) | A lifecycle notice per the Levels ruling; fully static; reachable only via `shutdown_signal()`, awaited by `axum::serve(...).with_graceful_shutdown(...)` inside `serve` (parent-only, post-init). Pin brief item 2's named "shutdown notice" process-level byte pin -- driven via a real `kill -TERM <pid>` below, never `pkill`. |
//! | `lib.rs:2322` `"auth: OIDC rejected token: {e}"` | WARN | `TARGET_AUTH` (new) | Per-request 401 (routine, handled, non-paging) rather than a host malfunction, so WARN rather than ERROR, matching the "warning:"-family semantics. Rule 8 trace for `{e}` (`oidc::OidcError`'s `Display`, `oidc.rs:129-142`; the review round 1 check 3 and m-2): `Malformed`/`MissingKid` never reach this line (the `is_benign_fallthrough` guard filters them out). `UnknownKid`/`MissingSubject` are fixed strings. `Jwks(m)` wraps ureq/io/serde_json text about the OPERATOR's JWKS URL (userinfo included) and the JWKS SERVER's response; `UnsupportedKey(m)` Debug-prints JWK parameters from that server; `Verify(m)`/`Time(m)` wrap `jsonwebtoken`'s `Error`, whose `Display` prints fixed tags, claim NAMES (never values), or codec descriptions. The one caller-chosen content is base64's rendering of a single bad byte and its offset (and `Invalid input length: N`): numbers, plus for a bad last symbol that one base64url character, never other caller text; jsonwebtoken verifies the signature before parsing the payload, so a caller's `kid`/`iss`/`aud`/`sub` bytes are never echoed (driven live in review round 1). Ruling: `{e}` is operator/IdP/library text plus at most a caller-chosen number, so this site stays on the host-only `TARGET_AUTH`, not `restact.guest.auth`. The IdP-side exposure (an `oct` JWK's `k`, JWKS-URL userinfo) is a pre-existing item recorded for stage C. **Fix round 1 (m-1): this site IS cheaply drivable and now IS driven live** -- constructing a rejected-but-not-benign-fallthrough OIDC token needs no live JWKS SERVER, only a config naming an UNREACHABLE one: this file's own trusted-header fixture URL, `http://localhost:1/jwks` (nothing listening on loopback port 1), plus one bearer request whose header/payload carry a `c6-SENTINEL-*` marker in `kid`/`iss`/`aud`/`sub`, drives `OidcError::Jwks` and lets `b6c6_oidc_rejected_token_never_echoes_the_callers_kid_iss_aud_sub_sentinel` below assert the sentinel never reaches stderr -- the one executed rule-8 guard for this site's `Jwks` path (a rule-8 regression, e.g. riding the caller's `kid` onto `{e}`, previously passed every pin in this file). The `export_filter_rejects_a_restact_guest_auth_target_but_admits_its_cluster_6_host_sibling` probe in `spans_tests.rs` separately re-confirms the general `restact.guest.` exclusion for the counterfactual target this trace rules OUT. |
//!
//! ## Worker stdout (pin brief item 7)
//!
//! `run_worker`/`build_worker_executor` themselves contain NO `eprintln!`
//! call (confirmed: `rg -n 'eprintln!' lib.rs` shows no hit inside either
//! function's body, `lib.rs:2091-2201`). But `build_worker_executor` CALLS
//! `select_fs_coordinator` (`:2105`), whose body -- `:333`/`:340`/`:341` --
//! IS therefore reachable from the `RESTACT_WORKER` re-exec path, so this is
//! NOT the "confirm zero reachability, no new pin needed" case the brief's
//! Pin 7 describes for a cluster with no worker-reachable sites. The writer
//! is unconditionally `std::io::stderr` (matching every prior cluster), so
//! there is no PRODUCTION defect, but rule 6/7 demands the pin, not just the
//! claim -- `b6c6_coordinator_locks_worker_reachable_never_leaks_to_parent_
//! stdout` below drives a real worker spawn (one invocation under
//! `RESTACT_ISOLATION=process`) and asserts the parent's OWN stdout carries
//! none of this diagnostic's text, while stderr carries it TWICE (once at
//! parent boot via `open_backends`, once more per worker spawn via
//! `build_worker_executor` -- proving the worker path was genuinely
//! exercised, not merely that the parent's own boot-time emission was
//! captured).
//!
//! ## Drive-ability
//!
//! **Fix round 1 (B-2/m-1) corrects this section: the
//! ORIGINAL pin round's "nine sites need a live fixture / fault / lock race"
//! claim was wrong for seven of them, each drivable with one env line (or,
//! for the lock pair, one env line plus a pre-seeded regular file).** Six
//! sites were already driven end-to-end against the REAL binary from the
//! first pin round: the RESTACT_DATA_DIR unwritable-dir warning (`:281`),
//! the object-binding warning (`:1135`), the trusted-header-plus-OIDC auth
//! WARNING (`:1110`), the RESTACT_DATABASE_URL fatal-or-fallback pair
//! (`:257`/`:264`, feature-gated), the shutdown notice (`:2072`, via a real
//! SIGTERM), and the RESTACT_GOVERNED_CREATION fatal interlock (`:951`,
//! reused as this file's ERROR-level filter-pair fixture). The coordinator
//! INFO line (`:333`) is driven separately for the worker-stdout pin above.
//! This fix round adds SIX more, closing the D3 (i) gap B-2 named (a fatal
//! refusal that exits with no reason on stderr previously passed every pin
//! here -- M5 proved this live): the cross-process lock-establishment fatal
//! PAIR (`:346`/`:350`; `RESTACT_ISOLATION=process` plus a regular FILE,
//! not a directory, already at the `locks` subdirectory's own path --
//! `b6c6_lock_establishment_fatal_pair_byte_pinned_and_exits_nonzero`), the
//! plaintext-JWKS-URL refusal (`:1997`;
//! `b6c6_oidc_jwks_url_not_https_error_byte_identical`), the invalid
//! `RESTACT_OIDC_JWT_HEADER` refusal (`:2008`;
//! `b6c6_oidc_jwt_header_invalid_error_byte_identical`), the
//! partially-configured-OIDC warning (`:2025`;
//! `b6c6_oidc_partially_configured_warning_byte_identical`), the
//! and the per-request OIDC-token-rejection warning (`:2336`; m-1's
//! `b6c6_oidc_rejected_token_never_echoes_the_callers_kid_iss_aud_sub_
//! sentinel` -- the file's own trusted-header fixture URL,
//! `http://localhost:1/jwks`, is unreachable on loopback, so no live JWKS
//! SERVER is needed to drive `OidcError::Jwks`). **Exactly ONE site remains
//! genuinely undriven and pinned STRUCTURALLY only** (message text +
//! level/target/args via `SITE_TABLE`): the readiness-probe unreachable
//! warning (`LOG_READYZ`, `:1432`), which needs the durable store to fail
//! AFTER a successful boot -- a live postgres backend or a mid-life
//! permissions fault on an already-open FS store, genuinely out of this
//! cluster's cheap-to-drive scope (the same class of undriven site every
//! prior cluster's own pin file names).
//!
//! Review B6-c34.md's B-1/B-2/R2-B1 lessons are applied FROM THE START:
//! `SITE_TABLE` pins the WHOLE message literal (never a fragment shorter
//! than it -- `site_pin::locate_and_extract`'s R2-B1(a) edge assertion
//! already enforces this), every process-level byte pin uses FULL-LINE
//! equality (masking ONLY the genuinely OS/environment-dependent digit runs
//! inside an `(os error N)` code -- the RESTACT_DATA_DIR pin, this fix
//! round's lock-establishment pin, and its OIDC-JWKS-unreachable sentinel
//! pin -- via the shared `mask_os_error_code` helper, and NOTHING else --
//! every other driven line is fully deterministic, including every
//! `{}`-interpolated value, so it needs no masking at all), and every
//! absence assertion (the filter-pair tests) carries a same-payload
//! presence control (a second host differing ONLY in `RESTACT_LOG`, review
//! B6-c5.md's m-1 pattern).
//!
//! Run with `cd host && RESTACT_REQUIRE_JS=1 cargo test --test
//! adr0100_b6_c6_lib_boot -- --test-threads=4` (no js-runner is required for
//! any test in this file -- none of these sites need a deployed verb except
//! the worker-stdout pin, which drives a trivial `text/javascript` action
//! through the SAME js-runner artifact every sibling cluster's own harness
//! uses).

/// The test client: 4xx/5xx come back as ordinary responses (ureq 3 would otherwise turn them
/// into an `Err` that drops the body), and no proxy variable is honoured.
fn http() -> ureq::Agent {
    ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into()
}

use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::site_pin;

use crate::private_tempdir;

use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// m-1: `.encode(...)` needs the `Engine` trait in scope --
// matches this crate's own test convention (e.g.
// `adr0100_guestlog_accesslog.rs`).
use base64::Engine as _;

use crate::bound_port;
use crate::shared_compile_cache;
use bound_port::wait_for_bound_port;

/// Every ADR-0100 knob this file exercises, explicitly unset on the
/// baseline `Command` so one test's env never leaks into another's
/// expectations by inheritance from the shell (same rationale as every
/// sibling suite's `strip_telemetry_env`).
fn strip_telemetry_env(cmd: &mut Command) {
    cmd.env_remove("OTEL_EXPORTER_OTLP_ENDPOINT")
        .env_remove("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")
        .env_remove("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT")
        .env_remove("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT")
        .env_remove("OTEL_EXPORTER_OTLP_HEADERS")
        .env_remove("OTEL_SDK_DISABLED")
        .env_remove("RESTACT_LOG")
        .env_remove("RESTACT_LOG_FORMAT")
        .env_remove("RESTACT_ACCESS_LOG")
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_ISOLATION")
        .env_remove("RESTACT_GOVERNED_CREATION")
        .env_remove("RESTACT_POLICY_INHERITANCE")
        .env_remove("RESTACT_OBJECT_BINDING")
        .env_remove("RESTACT_TRUSTED_IDENTITY_HEADER")
        .env_remove("RESTACT_OIDC_ISSUER")
        .env_remove("RESTACT_OIDC_JWKS_URL")
        .env_remove("RESTACT_OIDC_AUDIENCE")
        .env_remove("RESTACT_OIDC_JWT_HEADER")
        .env_remove("RESTACT_JWT_SECRET")
        .env_remove("RESTACT_PG_CONNECT_ATTEMPTS")
        .env_remove("RESTACT_PG_ACQUIRE_TIMEOUT_MS");
}

// ── Harness: spawn the real restactd binary, capture its stderr/stdout ─

struct HostProc {
    child: KillOnDrop,
    base: String,
    log: Arc<Mutex<Vec<u8>>>,
    _data: tempfile::TempDir,
}

impl HostProc {
    /// Start the real `restactd` binary with a fresh data dir on its own
    /// ephemeral port, and wait for `/healthz` -- mirrors every sibling
    /// cluster's own `HostProc::start`. `extra_env` entries are applied
    /// AFTER the default `RESTACT_DATA_DIR`, so a caller can override it
    /// (e.g. to point at a pre-made unwritable directory).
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
        let mut child = cmd.spawn_owned().expect("spawn restactd");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let stdout_log = Arc::new(Mutex::new(Vec::new()));
        let stdout_log2 = stdout_log.clone();
        std::thread::spawn(move || {
            let mut stdout = stdout;
            let mut buf = [0u8; 8192];
            loop {
                match stdout.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => stdout_log2.lock().expect("log mutex").extend_from_slice(&buf[..n]),
                }
            }
        });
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
        // I-4: read the OS-chosen port off the boot line instead of
        // reserve-and-dropping one before spawn.
        let port = wait_for_bound_port(&mut child, &stdout_log, &log, Duration::from_secs(30));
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

    /// Like [`Self::start`], but does NOT set a default `RESTACT_DATA_DIR`
    /// at all -- B-2's `:1063` `RESTACT_ISOLATION=process`
    /// -without-`RESTACT_DATA_DIR` warning needs the var to be GENUINELY
    /// absent, not merely absent-from-`extra_env` (which [`Self::start`]
    /// would still default). Explicitly `env_remove`s it after
    /// `strip_telemetry_env` too, so no ambient `RESTACT_DATA_DIR` in the
    /// invoking shell can leak through either. The `tempfile::TempDir` this
    /// still creates is never referenced by the spawned host at all (kept
    /// only so `Self`'s shape matches `start`'s, and so this process's own
    /// `TempDir` guard still cleans up after itself the same way).
    fn start_without_data_dir(extra_env: &[(&str, &str)]) -> Self {
        let data = private_tempdir::private_tempdir();
        let bin = env!("CARGO_BIN_EXE_restactd");
        let mut cmd = Command::new(bin);
        cmd.env("RESTACT_BIND", "127.0.0.1:0")
            .env_remove("RESTACT_DATA_DIR")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        strip_telemetry_env(&mut cmd);
        cmd.env_remove("RESTACT_DATA_DIR");
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let warm = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
        let mut child = cmd.spawn_owned().expect("spawn restactd");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let stdout_log = Arc::new(Mutex::new(Vec::new()));
        let stdout_log2 = stdout_log.clone();
        std::thread::spawn(move || {
            let mut stdout = stdout;
            let mut buf = [0u8; 8192];
            loop {
                match stdout.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => stdout_log2.lock().expect("log mutex").extend_from_slice(&buf[..n]),
                }
            }
        });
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
        // I-4: read the OS-chosen port off the boot line instead of
        // reserve-and-dropping one before spawn.
        let port = wait_for_bound_port(&mut child, &stdout_log, &log, Duration::from_secs(30));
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

    fn stderr_len(&self) -> usize {
        self.log.lock().expect("log mutex").len()
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Poll until the captured buffer stops growing, instead of guessing a
    /// fixed sleep (identical rationale to every sibling suite's `settle`).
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
}

impl Drop for HostProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Spawn the real binary, wait for it to EXIT (never binds a listener a
/// fatal boot refusal is checked against), and return `(exit_code, stderr)`
/// -- mirrors `adr0100_b6_c34_mgmt_invoke_egress_llm.rs`'s own
/// `run_to_exit`, including M-5's fix (join the reader thread rather than
/// sleeping a fixed 50ms, which can truncate the captured stderr under gate
/// load).
fn run_to_exit(extra_env: &[(&str, &str)], deadline: Duration) -> (Option<i32>, String) {
    let data = private_tempdir::private_tempdir();
    let bin = env!("CARGO_BIN_EXE_restactd");
    // `:0` is a syntactically valid RESTACT_BIND that is never actually
    // bound on this pre-bind-refusal path (this function's own doc comment
    // above) — no reserve-and-drop needed (hardening fix round 1, I-4).
    let mut cmd = Command::new(bin);
    cmd.env("RESTACT_BIND", "127.0.0.1:0")
        .env("RESTACT_DATA_DIR", data.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    strip_telemetry_env(&mut cmd);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let _first_compile = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
    let mut child = cmd.spawn_owned().expect("spawn restactd");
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

/// Mask ONLY the OS-dependent digit run inside `(os error N)` -- everything
/// else in the RESTACT_DATA_DIR-unwritable line (including the tempdir
/// PATH, which the test already knows exactly) stays byte-identical. A
/// blanket digit-mask would also strip digits from the tempdir path itself
/// (`tempfile` suffixes are alphanumeric), so this is deliberately
/// NARROWER than a whole-line digit mask -- "mask digits only" (pin brief
/// item 2) is satisfied without inventing a mismatch the test doesn't need.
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

// ═════════════════════════════════════════════════════════════════════════
// Pin 1 -- byte-identical stderr (the pre-conversion `eprintln!` printed
// this text; the converted `tracing` event, landed at 27cb9b4, keeps it
// identical -- check 1 of the review proved byte identity for every
// converted site via `rustc` itself). Pin brief item 2's five named process-
// level byte pins, plus the governed-creation fatal line reused for the
// filter-pair tests (Pin 3 below).
// ═════════════════════════════════════════════════════════════════════════

/// ADR-0100 F-2: an operator who set
/// `RESTACT_DATA_DIR` asked for durability -- a silent (or warning-only)
/// fallback to an ephemeral `MemStore` loses every write at the next
/// restart, which is data loss disguised as a working server. `FsStore::open`
/// failing for ANY reason (an unwritable dir, a corrupt `format.json`, or a
/// corrupt `deployments.json`/`registrations.json`) is now a FATAL boot
/// refusal -- `open_backends` no longer falls back to `MemStore` -- mirroring
/// the already-fatal bad-`RESTACT_DATABASE_URL` path (`std::process::exit(1)`).
/// This SUPERSEDES the old `b6c6_data_dir_unwritable_warning_byte_pinned_
/// os_error_masked` pin (WARN + continue-in-memory); the two lines below are a
/// fatal pair, the SAME shape as `b6c6_lock_establishment_fatal_pair_byte_
/// pinned_and_exits_nonzero`'s two `tracing::error!` calls.
fn data_dir_open_fatal_first_line(dir: &str, detail: &str) -> String {
    format!("fatal: cannot open RESTACT_DATA_DIR={dir}: {detail}")
}

/// The data-dir-open fatal pair's SECOND line -- fully static (no masking
/// needed), a distinct `tracing::error!` call immediately after the first.
fn data_dir_open_fatal_second_line() -> &'static str {
    "       RESTACT_DATA_DIR asks for a durable store; falling back to an ephemeral \
     in-memory store would silently lose every write at the next restart. Refusing to \
     start rather than run without the durability that was configured; fix the \
     directory's permissions -- a corrupt manifest's own remediation is in the line \
     above -- then restart."
}

/// Pin brief item 2, site 1 (SUPERSEDED, F-2): "an unwritable
/// RESTACT_DATA_DIR" (`lib.rs:281`) is now a fatal boot refusal, not a
/// warning-and-continue.
fn b6c6_data_dir_unwritable_fatal_byte_pinned_os_error_masked_exits_nonzero() {
    let parent = private_tempdir::private_tempdir();
    let locked = parent.path().join("locked");
    std::fs::create_dir(&locked).expect("create locked dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).expect("chmod 0 the locked dir");
    }
    let locked_str = locked.display().to_string();
    let (code, stderr) = run_to_exit(&[("RESTACT_DATA_DIR", locked_str.as_str())], Duration::from_secs(15));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700))
            .expect("restore permissions so the tempdir guard can clean up");
    }

    assert_eq!(
        code,
        Some(1),
        "an unwritable RESTACT_DATA_DIR must be a fatal boot refusal, not a warn-and-continue; \
         stderr:\n{stderr}"
    );
    let masked: Vec<String> = stderr.lines().map(mask_os_error_code).collect();
    let expected_first = data_dir_open_fatal_first_line(&locked_str, "Permission denied (os error #)");
    let expected_second = data_dir_open_fatal_second_line();
    let first_idx = masked
        .iter()
        .position(|l| *l == expected_first)
        .unwrap_or_else(|| panic!("expected line {expected_first:?}; masked stderr:\n{masked:#?}\nraw:\n{stderr}"));
    let second_idx = masked.iter().position(|l| l == expected_second).unwrap_or_else(|| {
        panic!(
            "expected the byte-identical second line {expected_second:?}; masked \
             stderr:\n{masked:#?}\nraw:\n{stderr}"
        )
    });
    assert!(first_idx < second_idx, "the two fatal lines must appear in EMISSION order; masked stderr:\n{masked:#?}");
}

/// ADR-0100 F-2, case 1: a PRESENT-but-corrupt `deployments.json` is also a
/// fatal boot refusal. The line names the manifest's own path and the
/// serde error's category/line/column (never the stored bytes -- a
/// deployer's own route/policy/subject strings live in this file), and the
/// corrupt file is left byte-for-byte untouched (no overwrite on refusal).
fn b6c6_data_dir_corrupt_deployments_manifest_fatal_exits_nonzero_no_echo_no_overwrite() {
    const SENTINEL: &str = "SENTINEL-BOOT-FATAL-CORRUPT-4d21";
    let data = private_tempdir::private_tempdir();
    std::fs::create_dir_all(data.path().join("store")).expect("mkdir store");
    let manifest_path = data.path().join("store").join("deployments.json");
    let corrupt = format!(
        r#"[{{"route":"z:z","kind":"action","sha256":"z","fuel":"{SENTINEL}","memory_bytes":1,"wall_clock_ms":1}}]"#
    )
    .into_bytes();
    std::fs::write(&manifest_path, &corrupt).expect("seed a corrupt deployments.json");
    let data_dir = data.path().display().to_string();

    let (code, stderr) = run_to_exit(&[("RESTACT_DATA_DIR", data_dir.as_str())], Duration::from_secs(15));

    assert_eq!(code, Some(1), "a corrupt-but-present deployments.json must be a fatal boot refusal; stderr:\n{stderr}");
    let manifest_path_str = manifest_path.display().to_string();
    let expected_prefix = format!("fatal: cannot open RESTACT_DATA_DIR={data_dir}: ");
    let line = stderr
        .lines()
        .find(|l| l.starts_with(&expected_prefix))
        .unwrap_or_else(|| panic!("expected a line starting with {expected_prefix:?}; full stderr:\n{stderr}"));
    assert!(
        line.contains(&manifest_path_str)
            && line.contains("is corrupt (")
            && line.contains("error at line")
            && line.contains("column"),
        "the fatal line must name the manifest's path, the serde error's category, and its \
         line/column; got: {line:?}"
    );
    assert!(
        !stderr.contains(SENTINEL),
        "the fatal line must never echo the manifest's own stored bytes; full stderr:\n{stderr}"
    );
    let after = std::fs::read(&manifest_path).expect("read manifest after refused boot");
    assert_eq!(after, corrupt, "a refused boot must leave the corrupt manifest byte-for-byte untouched");
}

/// M-3: the corrupt-deployments-manifest fatal pair's JSON
/// twin, mirroring `b6c6_json_format_lock_establishment_fatal_pair_are_
/// error_events_on_restact_boot`'s own shape immediately above the lock
/// pair's plaintext pin -- the first line's `{e}` is dynamic (carries this
/// test's own tempdir path), so it is matched by PREFIX against the parsed
/// JSON `message` field rather than `assert_json_line`'s exact-equality
/// helper; the second (fully static) line uses that helper directly.
fn b6c6_json_format_data_dir_corrupt_deployments_manifest_fatal_is_an_error_event_on_restact_boot() {
    let data = private_tempdir::private_tempdir();
    std::fs::create_dir_all(data.path().join("store")).expect("mkdir store");
    let manifest_path = data.path().join("store").join("deployments.json");
    std::fs::write(&manifest_path, b"not json at all").expect("seed a corrupt deployments.json");
    let data_dir = data.path().display().to_string();

    let (code, stderr) = run_to_exit(
        &[("RESTACT_DATA_DIR", data_dir.as_str()), ("RESTACT_LOG_FORMAT", "json")],
        Duration::from_secs(15),
    );
    assert_eq!(code, Some(1), "stderr:\n{stderr}");

    let expected_prefix = format!("fatal: cannot open RESTACT_DATA_DIR={data_dir}: ");
    let first = stderr
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|v| v.get("message").and_then(|m| m.as_str()).is_some_and(|m| m.starts_with(&expected_prefix)))
        .unwrap_or_else(|| panic!("no JSON line's message started with {expected_prefix:?}; full stderr:\n{stderr}"));
    assert_eq!(first["target"], "restact.boot", "wrong target for the data-dir-open line: {first}");
    assert_eq!(first["level"], "ERROR", "wrong level for the data-dir-open line: {first}");
    assert_json_line(&stderr, data_dir_open_fatal_second_line(), "restact.boot", "ERROR");
}

/// An unknown kind is malformed like any other field; the fatal line names the log target, and only that
/// target's line names the record (ADR-0100 D10).
fn b6c6_data_dir_unknown_verb_kind_fatal_names_the_record_on_the_guest_log_only() {
    const ROUTE: &str = "zzkindboot:go";
    const VALUE: &str = "zzactoin";
    let data = private_tempdir::private_tempdir();
    std::fs::create_dir_all(data.path().join("store")).expect("mkdir store");
    let manifest_path = data.path().join("store").join("deployments.json");
    let bad =
        format!(r#"[{{"route":"{ROUTE}","kind":"{VALUE}","sha256":"z","fuel":1,"memory_bytes":1,"wall_clock_ms":1}}]"#)
            .into_bytes();
    std::fs::write(&manifest_path, &bad).expect("seed deployments.json");
    let data_dir = data.path().display().to_string();

    let (code, stderr) = run_to_exit(
        &[
            ("RESTACT_DATA_DIR", data_dir.as_str()),
            ("RESTACT_LOG_FORMAT", "json"),
            ("RESTACT_IDENTITY_DISCLOSE_REAL", "1"),
        ],
        Duration::from_secs(15),
    );

    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    let lines: Vec<serde_json::Value> = stderr.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    let fatal = lines
        .iter()
        .find(|v| v["message"].as_str().is_some_and(|m| m.starts_with("fatal: cannot open RESTACT_DATA_DIR=")))
        .unwrap_or_else(|| panic!("no fatal data-dir line; full stderr:\n{stderr}"));
    assert!(fatal.to_string().contains("restact.guest.wasm"), "the error names the log target: {fatal}");
    let naming: Vec<&str> = stderr.lines().filter(|l| l.contains(ROUTE) || l.contains(VALUE)).collect();
    assert_eq!(naming.len(), 1, "one line names the record; full stderr:\n{stderr}");
    let line: serde_json::Value = serde_json::from_str(naming[0]).expect("a JSON log line");
    assert_eq!(line["target"], "restact.guest.wasm", "{line}");
    assert!(naming[0].contains(&format!("route '{ROUTE}', field kind, value '{VALUE}'")), "{line}");
    assert_eq!(std::fs::read(&manifest_path).expect("read manifest"), bad, "the refused boot changed the manifest");
}

/// M-3: `registrations.json` has the identical bug/fix as
/// `deployments.json` (same whole-file-manifest shape, `store.rs`'s
/// `read_manifest_or_refuse`), but no boot-level pin existed for it before
/// this fix -- only the deployments-manifest case above did. Mirrors it
/// one-for-one, seeding `registrations.json` instead.
fn b6c6_data_dir_corrupt_registrations_manifest_fatal_exits_nonzero_no_echo_no_overwrite() {
    const SENTINEL: &str = "SENTINEL-BOOT-FATAL-CORRUPT-REGS-7f13";
    let data = private_tempdir::private_tempdir();
    std::fs::create_dir_all(data.path().join("store")).expect("mkdir store");
    let regs_path = data.path().join("store").join("registrations.json");
    let corrupt = format!(
        r#"[{{"id":"z","kind":"schedule","owner":"anonymous","target":"z:z","interval_seconds":"{SENTINEL}","created_at_unix":0,"last_fired_unix":0}}]"#
    )
    .into_bytes();
    std::fs::write(&regs_path, &corrupt).expect("seed a corrupt registrations.json");
    let data_dir = data.path().display().to_string();

    let (code, stderr) = run_to_exit(&[("RESTACT_DATA_DIR", data_dir.as_str())], Duration::from_secs(15));

    assert_eq!(
        code,
        Some(1),
        "a corrupt-but-present registrations.json must be a fatal boot refusal; stderr:\n{stderr}"
    );
    let regs_path_str = regs_path.display().to_string();
    let expected_prefix = format!("fatal: cannot open RESTACT_DATA_DIR={data_dir}: ");
    let line = stderr
        .lines()
        .find(|l| l.starts_with(&expected_prefix))
        .unwrap_or_else(|| panic!("expected a line starting with {expected_prefix:?}; full stderr:\n{stderr}"));
    assert!(
        line.contains(&regs_path_str)
            && line.contains("is corrupt (")
            && line.contains("error at line")
            && line.contains("column"),
        "the fatal line must name the manifest's path, the serde error's category, and its \
         line/column; got: {line:?}"
    );
    assert!(
        !stderr.contains(SENTINEL),
        "the fatal line must never echo the manifest's own stored bytes; full stderr:\n{stderr}"
    );
    let after = std::fs::read(&regs_path).expect("read manifest after refused boot");
    assert_eq!(after, corrupt, "a refused boot must leave the corrupt manifest byte-for-byte untouched");
}

/// M-3: a corrupt (unparseable) `format.json` is ALSO an
/// `FsStore::open` failure (`store.rs::open`'s stamp-parse branch) and so
/// hits the SAME fatal wrapper as a corrupt manifest -- no separate boot pin
/// existed for it before this fix, only the unit-level
/// `fsstore_refuses_foreign_format`-style (a case of `fsstore_refuses_foreign_format_cases`) store.rs coverage.
fn b6c6_data_dir_corrupt_format_json_fatal_exits_nonzero() {
    let data = private_tempdir::private_tempdir();
    std::fs::create_dir_all(data.path().join("store")).expect("mkdir store");
    std::fs::write(data.path().join("store").join("format.json"), b"not json at all")
        .expect("seed an unparseable format.json");
    let data_dir = data.path().display().to_string();

    let (code, stderr) = run_to_exit(&[("RESTACT_DATA_DIR", data_dir.as_str())], Duration::from_secs(15));

    assert_eq!(code, Some(1), "an unparseable format.json must be a fatal boot refusal; stderr:\n{stderr}");
    let expected_prefix = format!("fatal: cannot open RESTACT_DATA_DIR={data_dir}: ");
    let line = stderr
        .lines()
        .find(|l| l.starts_with(&expected_prefix))
        .unwrap_or_else(|| panic!("expected a line starting with {expected_prefix:?}; full stderr:\n{stderr}"));
    assert!(
        line.contains("unparseable format.json"),
        "the fatal line must name the format.json parse failure; got: {line:?}"
    );
}

/// ADR-0100 F-2, case 3 (no-change guard): an UNSET `RESTACT_DATA_DIR` keeps
/// its existing meaning -- boot succeeds, in-memory, no fatal refusal. This
/// is the one case this ruling does NOT touch (`open_backends`'s `None`
/// branch is untouched by the fix).
fn b6c6_unset_data_dir_still_boots_in_memory_no_fatal() {
    let host = HostProc::start_without_data_dir(&[]);
    let stderr = host.stderr_text();
    assert!(
        !stderr.lines().any(|l| l.starts_with("fatal:")),
        "an unset RESTACT_DATA_DIR must never hit a fatal boot refusal; full stderr:\n{stderr}"
    );
}

/// Pin brief item 2, site 2: "the object-binding warning (bad
/// RESTACT_OBJECT_BINDING)" (`lib.rs:1135`). Fully deterministic -- no
/// masking needed.
fn b6c6_object_binding_bad_value_warning_byte_identical() {
    let host = HostProc::start(&[("RESTACT_OBJECT_BINDING", "bogus")]);
    let stderr = host.stderr_text();
    let expected = "warning: RESTACT_OBJECT_BINDING='bogus' is not recognized (expected \
                     implicit|strict); using implicit";
    assert!(
        stderr.lines().any(|l| l == expected),
        "expected the byte-identical line {expected:?}; full stderr:\n{stderr}"
    );
}

/// Pin brief item 2, site 3: "the trusted-header-plus-OIDC `auth: WARNING`"
/// (`lib.rs:1110`) -- a syntactically valid but never-network-fetched OIDC
/// config (the JWKS is only fetched lazily, at first VERIFY, never at boot),
/// so this is cheap and deterministic, no live JWKS server needed. Fully
/// static text -- no masking needed.
fn b6c6_trusted_header_plus_oidc_auth_warning_byte_identical() {
    let host = HostProc::start(&[
        ("RESTACT_TRUSTED_IDENTITY_HEADER", "X-Test-Subject"),
        ("RESTACT_OIDC_ISSUER", "https://issuer.example.test"),
        ("RESTACT_OIDC_JWKS_URL", "http://localhost:1/jwks"),
        ("RESTACT_OIDC_AUDIENCE", "test-aud"),
    ]);
    let stderr = host.stderr_text();
    let expected = "auth: WARNING \u{2014} RESTACT_TRUSTED_IDENTITY_HEADER is consulted BEFORE \
                     OIDC and wins; the unsigned trusted header overrides the verified OIDC \
                     token. Only safe if the host is reachable solely via the proxy that \
                     sets/strips that header.";
    assert!(
        stderr.lines().any(|l| l == expected),
        "expected the byte-identical line {expected:?}; full stderr:\n{stderr}"
    );
}

/// The postgres-feature `RESTACT_DATABASE_URL`-bogus fatal line, full-line
/// (B-1): deterministic and digit-free under
/// `RESTACT_PG_CONNECT_ATTEMPTS=1` + `RESTACT_PG_ACQUIRE_TIMEOUT_MS=300`
/// (measured: `rc=1 elapsed=0.3s`; sqlx's own `PoolTimedOut` Display).
#[cfg(feature = "postgres")]
fn database_url_bogus_fatal_line() -> &'static str {
    "fatal: cannot connect to RESTACT_DATABASE_URL: pool timed out while waiting for an open connection"
}

/// Pin brief item 2, site 4: "fatal: cannot connect to RESTACT_DATABASE_URL
/// (a bogus URL; this is a no-Postgres box, so an unreachable URL is fine,
/// but check that the build has the postgres feature or skip with a named
/// reason)" -- `#[cfg(feature = "postgres")]` gates test COMPILATION (not a
/// runtime skip) to the SAME feature `open_backends`'s own postgres branch
/// (`lib.rs:236`) is gated on, so exactly one of this test and its
/// `#[cfg(not(feature = "postgres"))]` sibling below compiles and runs for
/// any given `cargo test` invocation -- a named reason, not a silent skip.
/// `127.0.0.1:1` is loopback with nothing listening, so the OS refuses the
/// TCP connect immediately (no live postgres needed, no hang).
///
/// B-1: the DEFAULT connect-pool retry (5 attempts, 10s
/// acquire timeout each, exponential backoff) makes this take ~57s against
/// `127.0.0.1:1` -- past `run_to_exit`'s own 30s deadline, so the test
/// PANICS rather than observing the fatal line (`run_to_exit`'s own
/// "did not exit within 30s"), and CI's `postgres` job (`.github/workflows/
/// ci.yml`, the `postgres` job's DB-free step, which names `database_url_bogus`) goes red on it. Setting
/// `RESTACT_PG_CONNECT_ATTEMPTS=1`/`RESTACT_PG_ACQUIRE_TIMEOUT_MS=300`
/// (`pg/mod.rs`'s own tunables) makes the failure fast and deterministic.
/// Layer 2: `build_and_locate_host_binary` (`process_exec.rs`, this crate's
/// own `#[cfg(test)]` worker-spawn helper, run by the `--lib` suite) used to
/// run `cargo build --bin restactd` with NO `--features`, which -- in a
/// single `cargo test --features postgres --lib --test
/// adr0100_b6_c6_lib_boot` invocation -- relinks `target/debug/restactd`
/// as a NON-postgres binary (the SAME path `CARGO_BIN_EXE_restactd`
/// resolves to for this integration test) before this test spawns it,
/// producing the `built without the \`postgres\` feature` warning instead of
/// the fatal line. Fixed by making that helper forward the crate's own
/// active features (`process_exec.rs`'s `build_and_locate_host_binary`).
#[cfg(feature = "postgres")]
fn b6c6_database_url_bogus_fatal_with_postgres_feature() {
    let (code, stderr) = run_to_exit(
        &[
            ("RESTACT_DATABASE_URL", "postgres://baduser:badpass@127.0.0.1:1/nosuchdb"),
            ("RESTACT_PG_CONNECT_ATTEMPTS", "1"),
            ("RESTACT_PG_ACQUIRE_TIMEOUT_MS", "300"),
        ],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(1), "a bad RESTACT_DATABASE_URL must be a fatal boot refusal; stderr:\n{stderr}");
    assert!(
        stderr.lines().any(|l| l == database_url_bogus_fatal_line()),
        "expected the byte-identical line {:?} (a relinked non-postgres binary would print the \
         `built without the \\`postgres\\` feature` warning instead -- see \
         `build_and_locate_host_binary`'s feature-forwarding fix, the review B-1 layer 2); \
         full stderr:\n{stderr}",
        database_url_bogus_fatal_line()
    );
}

/// The postgres-feature fatal line's JSON twin (B-1, the review's fix
/// item 3).
#[cfg(feature = "postgres")]
fn b6c6_json_format_database_url_bogus_fatal_is_an_error_event_on_restact_boot_with_postgres_feature() {
    let (code, stderr) = run_to_exit(
        &[
            ("RESTACT_DATABASE_URL", "postgres://baduser:badpass@127.0.0.1:1/nosuchdb"),
            ("RESTACT_PG_CONNECT_ATTEMPTS", "1"),
            ("RESTACT_PG_ACQUIRE_TIMEOUT_MS", "300"),
            ("RESTACT_LOG_FORMAT", "json"),
        ],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    assert_json_line(&stderr, database_url_bogus_fatal_line(), "restact.boot", "ERROR");
}

/// The `#[cfg(not(feature = "postgres"))]` sibling of the test above --
/// exactly ONE of these two compiles for any given `cargo test` invocation.
/// Without the `postgres` feature, `open_backends` refuses (restact#477): an
/// operator who set `RESTACT_DATABASE_URL` asked for the shared store, and a
/// silent fallback would run N isolated nodes. Fatal, exit 1.
#[cfg(not(feature = "postgres"))]
#[test]
fn b6c6_database_url_set_without_postgres_feature_fatal_byte_identical() {
    let (code, stderr) = run_to_exit(
        &[("RESTACT_DATABASE_URL", "postgres://baduser:badpass@127.0.0.1:1/nosuchdb")],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(1), "a non-postgres build given RESTACT_DATABASE_URL must refuse boot; stderr:\n{stderr}");
    let expected = "fatal: RESTACT_DATABASE_URL is set but this binary was built without the `postgres` feature; use the `restactd-full` download or the `-full` image, or build with `--features postgres`, or unset RESTACT_DATABASE_URL";
    assert!(
        stderr.lines().any(|l| l == expected),
        "expected the byte-identical line {expected:?}; full stderr:\n{stderr}"
    );
}

/// Pin brief item 2, site 5: "the shutdown notice (send SIGTERM to the
/// host's PID; never pkill)" (`lib.rs:2072`) -- `kill -TERM <pid>`, the
/// house idiom (CLAUDE.md "Key constraints" #3): kill by PID, never by
/// binary-path pattern.
fn b6c6_shutdown_signal_notice_byte_identical_on_real_sigterm() {
    let host = HostProc::start(&[]);
    let pid = host.pid();
    let status = Command::new("kill").arg("-TERM").arg(pid.to_string()).status().expect("run `kill -TERM <pid>`");
    assert!(status.success(), "`kill -TERM {pid}` itself must succeed");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let stderr = host.stderr_text();
        if stderr.lines().any(|l| l == "shutdown signal received; draining in-flight requests") {
            break;
        }
        if Instant::now() > deadline {
            panic!(
                "expected the byte-identical shutdown line within 10s after SIGTERM; stderr so \
                 far:\n{stderr}"
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The ERROR-level fixture this file's filter-pair tests (Pin 3 below)
/// reuse: `lib.rs:951`'s `RESTACT_GOVERNED_CREATION=1` interlock. Cheap,
/// deterministic, needs no postgres feature, and is fully static text (no
/// masking needed).
fn governed_creation_fatal_line() -> &'static str {
    "fatal: RESTACT_GOVERNED_CREATION=1 requires RESTACT_POLICY_INHERITANCE=1 \u{2014} \
     without it every create would be judged \"ungoverned\" and, since verbs can never write \
     $policy, every verb-driven create would refuse; set RESTACT_POLICY_INHERITANCE=1 or unset \
     RESTACT_GOVERNED_CREATION"
}

fn b6c6_governed_creation_fatal_byte_identical_and_exits_nonzero() {
    let (code, stderr) = run_to_exit(&[("RESTACT_GOVERNED_CREATION", "1")], Duration::from_secs(30));
    assert_eq!(code, Some(1), "the interlock must be a fatal boot refusal; stderr:\n{stderr}");
    assert!(
        stderr.lines().any(|l| l == governed_creation_fatal_line()),
        "expected the byte-identical fatal line; full stderr:\n{stderr}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// B-2: process-level pins for D3 `fatal:`/`error:`/
// `warning:` grammars the first pin round called "needs a live fixture / a
// mid-life fault / a concurrent-holder lock race" -- seven of nine were
// false: each is drivable with one env line (the lock pair needs one env
// line PLUS a pre-seeded regular file). Before this round, a fatal refusal
// that exits with NO reason on stderr (M5: `exit(1)` moved ahead of both
// `tracing::error!` calls in the lock-failure arm) passed all 16 structural
// pins, since those read SOURCE TEXT and never observe emission, order, or
// exit code.
// ═════════════════════════════════════════════════════════════════════════

/// The lock-establishment fatal pair's first line (`:346`), masked only at
/// the OS-dependent errno -- `data_dir` is the caller's own known path, so
/// nothing else needs masking.
fn lock_establishment_fatal_first_line(data_dir: &str) -> String {
    format!(
        "fatal: cannot establish cross-process object-write locks: cannot create the \
         cross-process lock directory {data_dir}/locks: File exists (os error #)"
    )
}

/// The lock-establishment fatal pair's SECOND line (`:350`) -- a distinct
/// `tracing::error!` call immediately after the first, fully static (no
/// masking needed).
fn lock_establishment_fatal_second_line() -> &'static str {
    "       RESTACT_ISOLATION=process runs each verb in a separate process, so object-write \
     atomicity — including the advertised `atomic-conditional` / `object-cas` guarantees and \
     the integrity of `$policy`, which degrades OPEN when its state file is torn — depends on \
     these locks. Refusing to start rather than corrupt object state; unset RESTACT_ISOLATION, \
     or use RESTACT_DATABASE_URL, to run without them."
}

/// B-2 fix item 1: drives `select_fs_coordinator`'s lock-ESTABLISHMENT
/// failure (`:346`/`:350`) with NO concurrent holder and NO permissions
/// trick -- a plain regular FILE (not a directory) already sitting at the
/// `locks` subdirectory's own path makes the data-directory lock's own
/// `locks` creation fail with `File exists`, which boot routes to this same fatal pair. Asserts exit 1, BOTH lines
/// present, and the first BEFORE the second (event-then-exit order) --
/// proves M5 (the review's mutation moving `exit(1)` ahead of both
/// `tracing::error!` calls, so the refusal exits with NO reason on stderr)
/// RED: with that mutation neither line is ever emitted, so the
/// `.position(...)` lookups below panic outright.
fn b6c6_lock_establishment_fatal_pair_byte_pinned_and_exits_nonzero() {
    let data = private_tempdir::private_tempdir();
    std::fs::write(data.path().join("locks"), b"not a directory").expect("seed a regular `locks` file");
    let data_dir = data.path().display().to_string();
    let (code, stderr) = run_to_exit(
        &[("RESTACT_ISOLATION", "process"), ("RESTACT_DATA_DIR", data_dir.as_str())],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(1), "the lock-establishment failure must be a fatal boot refusal; stderr:\n{stderr}");
    let masked: Vec<String> = stderr.lines().map(mask_os_error_code).collect();
    let expected_first = lock_establishment_fatal_first_line(&data_dir);
    let expected_second = lock_establishment_fatal_second_line();
    let first_idx = masked.iter().position(|l| *l == expected_first).unwrap_or_else(|| {
        panic!(
            "expected line {expected_first:?} (a mutation that exits before emitting it -- M5 \
             -- would panic exactly here); masked stderr:\n{masked:#?}\nraw stderr:\n{stderr}"
        )
    });
    let second_idx = masked.iter().position(|l| l == expected_second).unwrap_or_else(|| {
        panic!(
            "expected the byte-identical second line {expected_second:?}; masked \
             stderr:\n{masked:#?}\nraw stderr:\n{stderr}"
        )
    });
    assert!(
        first_idx < second_idx,
        "the two fatal lines must appear in EMISSION order (event-then-exit, not merely \
         somewhere in stderr); masked stderr:\n{masked:#?}"
    );
}

/// A short `locks/stripe.key` under process isolation is a fatal pair whose second line gives
/// the seed's own remedy, not the isolation or PostgreSQL one.
fn b6c6_stripe_seed_fatal_pair_gives_the_seed_remedy_and_exits_nonzero() {
    let data = private_tempdir::private_tempdir();
    std::fs::create_dir_all(data.path().join("store/locks")).expect("locks dir");
    std::fs::write(data.path().join("store/locks/stripe.key"), b"short").expect("seed a short stripe.key");
    let data_dir = data.path().display().to_string();
    let (code, stderr) = run_to_exit(
        &[("RESTACT_ISOLATION", "process"), ("RESTACT_DATA_DIR", data_dir.as_str())],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    let first = format!(
        "fatal: cross-process object-write locks need their stripe seed: cannot load the lock-stripe seed {data_dir}/store/locks/stripe.key:"
    );
    let second = "       The lock-stripe seed must be a 32-byte regular file owned by the server's user with an owner-only mode; a worker never creates it. Fix its mode or owner, or delete it while no restactd process on the data directory is running, and the next boot creates a new one.";
    let lines: Vec<&str> = stderr.lines().collect();
    let a =
        lines.iter().position(|l| l.starts_with(&first)).unwrap_or_else(|| panic!("no first line; stderr:\n{stderr}"));
    let b = lines.iter().position(|l| *l == second).unwrap_or_else(|| panic!("no second line; stderr:\n{stderr}"));
    assert!(a < b, "emission order; stderr:\n{stderr}");
    assert!(!stderr.contains("unset RESTACT_ISOLATION"), "wrong remedy; stderr:\n{stderr}");
}

/// B-2 fix item 1's JSON twin: both lines, `ERROR`/`restact.boot`.
fn b6c6_json_format_lock_establishment_fatal_pair_are_error_events_on_restact_boot() {
    let data = private_tempdir::private_tempdir();
    std::fs::write(data.path().join("locks"), b"not a directory").expect("seed a regular `locks` file");
    let data_dir = data.path().display().to_string();
    let (code, stderr) = run_to_exit(
        &[("RESTACT_ISOLATION", "process"), ("RESTACT_DATA_DIR", data_dir.as_str()), ("RESTACT_LOG_FORMAT", "json")],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    // The first line's message carries the OS-dependent errno, so it cannot
    // be matched by `assert_json_line`'s exact-message equality; find it by
    // prefix instead.
    let expected_prefix = format!(
        "fatal: cannot establish cross-process object-write locks: cannot create the \
         cross-process lock directory {data_dir}/locks: File exists (os error "
    );
    let first = stderr
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|v| v.get("message").and_then(|m| m.as_str()).is_some_and(|m| m.starts_with(&expected_prefix)))
        .unwrap_or_else(|| panic!("no JSON line's message started with {expected_prefix:?}; full stderr:\n{stderr}"));
    assert_eq!(first["target"], "restact.boot", "wrong target for the lock-establishment line: {first}");
    assert_eq!(first["level"], "ERROR", "wrong level for the lock-establishment line: {first}");
    assert_json_line(&stderr, lock_establishment_fatal_second_line(), "restact.boot", "ERROR");
}

/// restact#415: the OIDC misconfigurations are fatal boot refusals (they were
/// `error:`/`warning:` lines with OIDC left off). One `fatal: {e}` event on
/// `restact.boot` at ERROR, exit 1. A plaintext non-loopback JWKS URL needs no
/// live JWKS server: the refusal fires before any fetch.
fn assert_oidc_refusal(extra: &[(&str, &str)], expected: &str) {
    let (code, stderr) = run_to_exit(extra, Duration::from_secs(30));
    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    assert!(
        stderr.lines().any(|l| l == expected),
        "expected the byte-identical line {expected:?}; full stderr:\n{stderr}"
    );
}

fn oidc_jwks_url_not_https_error_line() -> &'static str {
    "fatal: OIDC configuration: RESTACT_OIDC_JWKS_URL must be https:// (or http://localhost for dev/test): a \
     plaintext JWKS fetch is MITM-able and would substitute the crypto trust root \
     (got 'http://idp.example.test/jwks')"
}

fn b6c6_oidc_jwks_url_not_https_error_byte_identical() {
    assert_oidc_refusal(
        &[
            ("RESTACT_OIDC_ISSUER", "https://issuer.example.test"),
            ("RESTACT_OIDC_AUDIENCE", "test-aud"),
            ("RESTACT_OIDC_JWKS_URL", "http://idp.example.test/jwks"),
        ],
        oidc_jwks_url_not_https_error_line(),
    );
}

/// The one JSON twin for the OIDC refusal: an ERROR event on `restact.boot`.
fn b6c6_json_format_oidc_jwks_url_not_https_error_is_an_error_event_on_restact_boot() {
    let (code, stderr) = run_to_exit(
        &[
            ("RESTACT_OIDC_ISSUER", "https://issuer.example.test"),
            ("RESTACT_OIDC_AUDIENCE", "test-aud"),
            ("RESTACT_OIDC_JWKS_URL", "http://idp.example.test/jwks"),
            ("RESTACT_LOG_FORMAT", "json"),
        ],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    assert_json_line(&stderr, oidc_jwks_url_not_https_error_line(), "restact.boot", "ERROR");
}

/// The invalid-`RESTACT_OIDC_JWT_HEADER` refusal: a valid trio (an
/// explicit-loopback JWKS URL, since the https check runs first) plus a header
/// value that is not a legal HTTP header name.
fn b6c6_oidc_jwt_header_invalid_error_byte_identical() {
    assert_oidc_refusal(
        &[
            ("RESTACT_OIDC_ISSUER", "https://issuer.example.test"),
            ("RESTACT_OIDC_AUDIENCE", "test-aud"),
            ("RESTACT_OIDC_JWKS_URL", "http://localhost:1/jwks"),
            ("RESTACT_OIDC_JWT_HEADER", "bad header"),
        ],
        "fatal: OIDC configuration: RESTACT_OIDC_JWT_HEADER 'bad header' is not a valid HTTP header name",
    );
}

/// The partially-configured-OIDC refusal: only `RESTACT_OIDC_ISSUER` set.
fn b6c6_oidc_partially_configured_warning_byte_identical() {
    assert_oidc_refusal(
        &[("RESTACT_OIDC_ISSUER", "https://issuer.example.test")],
        "fatal: OIDC configuration: need RESTACT_OIDC_ISSUER + RESTACT_OIDC_JWKS_URL + \
         RESTACT_OIDC_AUDIENCE, missing RESTACT_OIDC_JWKS_URL, RESTACT_OIDC_AUDIENCE",
    );
}

// ═════════════════════════════════════════════════════════════════════════
// m-1: the executed rule-8 guard for the `Jwks` path of `:2336`'s
// `auth: OIDC rejected token: {e}` line. The pin file's own header table
// previously called this site "needs a live JWKS fixture, out of this
// cluster's cheap-to-drive scope" -- false: an UNREACHABLE JWKS config (this
// file's own trusted-header fixture URL, `http://localhost:1/jwks`, nothing
// listening on loopback port 1) drives `OidcError::Jwks` with no live server
// at all. Proves M8 (the review's mutation riding the caller's `kid` onto
// `{e}`) RED.
// ═════════════════════════════════════════════════════════════════════════

/// Build a JWT whose header `kid` and payload `iss`/`aud`/`sub` all carry
/// the `c6-SENTINEL-*` marker (review's own Check 3/m-1 recipe) and send it
/// as a bearer token against `host`'s `GET /act`, returning the response
/// status. The signature segment is left empty -- `decode_header` (the only
/// thing this path reaches before the JWKS-unreachable rejection) never
/// looks at it, matching this crate's own `oidc.rs` test convention.
fn send_sentinel_oidc_bearer(host: &HostProc) -> u16 {
    let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","kid":"c6-SENTINEL-KID"}"#);
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(r#"{"iss":"c6-SENTINEL-ISS","aud":"c6-SENTINEL-AUD","sub":"c6-SENTINEL-SUB"}"#);
    let token = format!("{header}.{payload}.");
    match http().get(&format!("{}/act", host.base)).header("Authorization", &format!("Bearer {token}")).call() {
        Ok(resp) => resp.status().as_u16(),
        Err(e) => panic!("request failed to even get a status: {e}"),
    }
}

fn oidc_rejected_jwks_unavailable_line() -> &'static str {
    "auth: OIDC rejected token: jwks unavailable: fetch: http://localhost:1/jwks: Connection \
     Failed: Connect error: Connection refused (os error #)"
}

fn b6c6_oidc_rejected_token_never_echoes_the_callers_kid_iss_aud_sub_sentinel() {
    let host = HostProc::start(&[
        ("RESTACT_OIDC_ISSUER", "https://issuer.example.test"),
        ("RESTACT_OIDC_AUDIENCE", "test-aud"),
        ("RESTACT_OIDC_JWKS_URL", "http://localhost:1/jwks"),
    ]);
    let status = send_sentinel_oidc_bearer(&host);
    assert_eq!(status, 401, "an OIDC token whose JWKS is unreachable must 401");
    host.settle();
    let stderr = host.stderr_text();
    assert!(
        !stderr.contains("c6-SENTINEL"),
        "rule 8: the caller's kid/iss/aud/sub sentinel must NEVER reach stderr; full \
         stderr:\n{stderr}"
    );
    let masked: Vec<String> = stderr.lines().map(mask_os_error_code).collect();
    let expected = oidc_rejected_jwks_unavailable_line();
    let count = masked.iter().filter(|l| l.as_str() == expected).count();
    assert_eq!(
        count, 1,
        "expected exactly one line equal to {expected:?}; masked stderr:\n{masked:#?}\nraw \
         stderr:\n{stderr}"
    );
}

/// m-1's JSON twin (review's fix: "a JSON twin at WARN / restact.auth").
fn b6c6_json_format_oidc_rejected_token_sentinel_never_echoed_is_a_warn_event_on_restact_auth() {
    let host = HostProc::start(&[
        ("RESTACT_OIDC_ISSUER", "https://issuer.example.test"),
        ("RESTACT_OIDC_AUDIENCE", "test-aud"),
        ("RESTACT_OIDC_JWKS_URL", "http://localhost:1/jwks"),
        ("RESTACT_LOG_FORMAT", "json"),
    ]);
    let status = send_sentinel_oidc_bearer(&host);
    assert_eq!(status, 401);
    host.settle();
    let stderr = host.stderr_text();
    assert!(
        !stderr.contains("c6-SENTINEL"),
        "rule 8 (JSON mode): the sentinel must never reach stderr; full stderr:\n{stderr}"
    );
    let expected_prefix = "auth: OIDC rejected token: jwks unavailable: fetch: \
                            http://localhost:1/jwks: Connection Failed: Connect error: \
                            Connection refused (os error ";
    let found = stderr
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|v| v.get("message").and_then(|m| m.as_str()).is_some_and(|m| m.starts_with(expected_prefix)));
    let v = found
        .unwrap_or_else(|| panic!("no JSON line's message started with {expected_prefix:?}; full stderr:\n{stderr}"));
    assert_eq!(v["target"], "restact.auth", "wrong target: {v}");
    assert_eq!(v["level"], "WARN", "wrong level: {v}");
}

// ═════════════════════════════════════════════════════════════════════════
// Pin brief item 7 / rule 6 (worker stdout is sacred): `lib.rs:333`'s
// coordinator INFO line is reachable from BOTH the parent (`open_backends`)
// and the `RESTACT_WORKER` re-exec path (`build_worker_executor`, called
// from `run_worker`) -- see this file's header "Worker stdout" section.
// ═════════════════════════════════════════════════════════════════════════

struct PipedHostProc {
    child: KillOnDrop,
    base: String,
    stdout_buf: Arc<Mutex<Vec<u8>>>,
    stderr_buf: Arc<Mutex<Vec<u8>>>,
    _data: tempfile::TempDir,
}

impl PipedHostProc {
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
        let mut child = cmd.spawn_owned().expect("spawn restactd");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let stdout_buf = Arc::new(Mutex::new(Vec::new()));
        let stderr_buf = Arc::new(Mutex::new(Vec::new()));
        for (mut pipe, buf) in [
            (Box::new(stdout) as Box<dyn Read + Send>, stdout_buf.clone()),
            (Box::new(stderr) as Box<dyn Read + Send>, stderr_buf.clone()),
        ] {
            std::thread::spawn(move || {
                let mut b = [0u8; 8192];
                loop {
                    match pipe.read(&mut b) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.lock().expect("log mutex").extend_from_slice(&b[..n]),
                    }
                }
            });
        }
        // I-4: read the OS-chosen port off the boot line instead of
        // reserve-and-dropping one before spawn.
        let port = wait_for_bound_port(&mut child, &stdout_buf, &stderr_buf, Duration::from_secs(30));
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
                let so_far = String::from_utf8_lossy(&stderr_buf.lock().expect("log mutex")).into_owned();
                panic!("restactd did not become healthy in time; stderr so far:\n{so_far}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        warm.warmed(&String::from_utf8_lossy(&stdout_buf.lock().expect("log mutex")));
        Self { child, base, stdout_buf, stderr_buf, _data: data }
    }

    fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout_buf.lock().expect("log mutex")).into_owned()
    }

    fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr_buf.lock().expect("log mutex")).into_owned()
    }

    fn settle(&self) {
        let mut last = self.stderr_buf.lock().expect("log mutex").len();
        let mut stable = 0;
        let deadline = Instant::now() + Duration::from_secs(5);
        while stable < 3 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(40));
            let now = self.stderr_buf.lock().expect("log mutex").len();
            if now == last {
                stable += 1;
            } else {
                stable = 0;
                last = now;
            }
        }
    }

    fn deploy_js(&self, route: &str, kind: &str, src: &str) -> u16 {
        let url = format!("{}/act/modules", self.base);
        let req = http()
            .post(&url)
            .header("Content-Type", "text/javascript")
            .query("verb", route)
            .query("kind", kind)
            .query("lang", "text/javascript")
            // restact#342: not a timing test; the 2 s default 504s on a loaded runner.
            .query("wall_ms", "30000");
        status_of(req.send(src))
    }

    fn post_route_body(&self, route: &str, body: &str) -> (u16, String) {
        let url = format!("{}/act/{route}", self.base);
        match http().post(&url).send(body) {
            Ok(resp) => {
                let status = resp.status().as_u16();
                let text = resp.into_body().read_to_string().unwrap_or_default();
                (status, text)
            }
            Err(e) => panic!("request failed to even get a status: {e}"),
        }
    }
}

fn status_of(r: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> u16 {
    match r {
        Ok(resp) => resp.status().as_u16(),
        Err(e) => panic!("request failed to even get a status: {e}"),
    }
}

impl Drop for PipedHostProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Drives ONE real worker spawn (`RESTACT_ISOLATION=process` + a real
/// `RESTACT_DATA_DIR`, so `wants_cross_process_locks` is true for BOTH the
/// parent's own boot -- which fires `:333` immediately in `open_backends`
/// -- and the worker `build_worker_executor` spawns per invocation) and
/// asserts (a) the parent's OWN stdout never carries the diagnostic text
/// (rule 6), and (b) stderr carries it exactly TWICE -- once from the
/// parent's boot, once more from the ONE worker spawn this test's single
/// invocation triggers -- which is live proof the worker path was actually
/// exercised, not merely that the parent's own boot-time emission was
/// captured.
fn b6c6_coordinator_locks_worker_reachable_never_leaks_to_parent_stdout() {
    let runner_path = {
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let default = manifest.join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
        if let Ok(p) = std::env::var("RESTACT_JS_RUNNER_WASM") {
            let pb = PathBuf::from(p);
            if pb.exists() {
                Some(pb)
            } else {
                None
            }
        } else if default.exists() {
            Some(default)
        } else {
            None
        }
    };
    let Some(runner) = runner_path else {
        let msg = "examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm is missing -- \
                    set RESTACT_JS_RUNNER_WASM or run `scripts/build-js-runner.sh` before this \
                    test.";
        if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
            panic!("RESTACT_REQUIRE_JS=1 but {msg}");
        }
        eprintln!("SKIP: {msg}");
        return;
    };

    let host = PipedHostProc::start(&[
        ("RESTACT_ISOLATION", "process"),
        ("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8 path")),
    ]);
    assert_eq!(
        host.deploy_js("c6worker:go", "action", r#"function invoke(i){ return "ok"; }"#),
        201,
        "deploy of the trivial fixture verb should succeed"
    );
    let (status, body) = host.post_route_body("c6worker:go", "");
    assert_eq!(status, 200, "the invocation (which spawns an isolation worker) should succeed");
    assert_eq!(body, "ok", "the invocation's response must be intact, not corrupted");
    host.settle();

    let stdout = host.stdout_text();
    assert!(
        !stdout.contains("coordinator: cross-process advisory locks"),
        "worker stdout is sacred (rule 6): the coordinator diagnostic must NEVER reach the \
         parent's own stdout, whether emitted by the parent or by a worker; captured \
         stdout:\n{stdout:?}"
    );

    let stderr = host.stderr_text();
    let occurrences = stderr.matches("coordinator: cross-process advisory locks at").count();
    assert_eq!(
        occurrences, 2,
        "expected exactly two occurrences -- one from the parent's own boot (open_backends), \
         one more from the ONE worker this test's single invocation spawns \
         (build_worker_executor) -- proving the worker path was genuinely exercised; got \
         {occurrences}; full stderr:\n{stderr}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// Pin 2 -- RESTACT_LOG_FORMAT=json: each driven line's level, target, and
// `message` equal the text-mode line (pin brief item 3). One representative
// line per level this cluster mints (WARN/ERROR/INFO) plus both new
// targets (TARGET_BOOT, TARGET_LIFECYCLE) -- TARGET_AUTH's own site
// (`:2322`) is not driven live (see the header table), so it is not
// JSON-pinned here either, only structurally via SITE_TABLE.
// ═════════════════════════════════════════════════════════════════════════

fn assert_json_line(stderr: &str, expected_message: &str, expected_target: &str, expected_level: &str) {
    let mut found = None;
    for line in stderr.lines() {
        if line.starts_with("telemetry: off") {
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

fn b6c6_json_format_object_binding_warning_is_a_warn_event_on_restact_boot() {
    let host = HostProc::start(&[("RESTACT_OBJECT_BINDING", "bogus"), ("RESTACT_LOG_FORMAT", "json")]);
    let stderr = host.stderr_text();
    assert_json_line(
        &stderr,
        "warning: RESTACT_OBJECT_BINDING='bogus' is not recognized (expected \
         implicit|strict); using implicit",
        "restact.boot",
        "WARN",
    );
}

fn b6c6_json_format_trusted_header_oidc_warning_is_a_warn_event_on_restact_boot() {
    let host = HostProc::start(&[
        ("RESTACT_TRUSTED_IDENTITY_HEADER", "X-Test-Subject"),
        ("RESTACT_OIDC_ISSUER", "https://issuer.example.test"),
        ("RESTACT_OIDC_JWKS_URL", "http://localhost:1/jwks"),
        ("RESTACT_OIDC_AUDIENCE", "test-aud"),
        ("RESTACT_LOG_FORMAT", "json"),
    ]);
    let stderr = host.stderr_text();
    assert_json_line(
        &stderr,
        "auth: WARNING \u{2014} RESTACT_TRUSTED_IDENTITY_HEADER is consulted BEFORE OIDC and \
         wins; the unsigned trusted header overrides the verified OIDC token. Only safe if the \
         host is reachable solely via the proxy that sets/strips that header.",
        "restact.boot",
        "WARN",
    );
}

fn b6c6_json_format_governed_creation_fatal_is_an_error_event_on_restact_boot() {
    let (code, stderr) =
        run_to_exit(&[("RESTACT_GOVERNED_CREATION", "1"), ("RESTACT_LOG_FORMAT", "json")], Duration::from_secs(30));
    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    assert_json_line(&stderr, governed_creation_fatal_line(), "restact.boot", "ERROR");
}

fn b6c6_json_format_shutdown_notice_is_an_info_event_on_restact_lifecycle() {
    let host = HostProc::start(&[("RESTACT_LOG_FORMAT", "json")]);
    let pid = host.pid();
    let status = Command::new("kill").arg("-TERM").arg(pid.to_string()).status().expect("kill -TERM");
    assert!(status.success());
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let stderr = host.stderr_text();
        if stderr.lines().any(|l| {
            serde_json::from_str::<serde_json::Value>(l)
                .ok()
                .and_then(|v| v.get("message").and_then(|m| m.as_str()).map(str::to_owned))
                == Some("shutdown signal received; draining in-flight requests".to_string())
        }) {
            assert_json_line(
                &stderr,
                "shutdown signal received; draining in-flight requests",
                "restact.lifecycle",
                "INFO",
            );
            return;
        }
        if Instant::now() > deadline {
            panic!("expected the shutdown JSON line within 10s after SIGTERM; stderr so far:\n{stderr}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

// ═════════════════════════════════════════════════════════════════════════
// Pin 3 -- filter: RESTACT_LOG=error hides a WARN boot line but not a
// `fatal:` ERROR line (pin brief item 4, first half); a `restact.boot=off`
// spelling hides the boot warnings (second half). Every absence assertion
// carries a SAME-PAYLOAD presence control -- a second host differing from
// the first ONLY in RESTACT_LOG (review B6-c5.md's m-1 pattern) -- so a
// mutation that stops the line being emitted for an unrelated reason (the
// env knob never read, the warning branch never taken) cannot leave the
// absence assertion vacuously green.
// ═════════════════════════════════════════════════════════════════════════

fn b6c6_restact_log_error_hides_the_warn_object_binding_line_but_not_the_governed_creation_fatal() {
    // Half 1: RESTACT_LOG=error hides the WARN object-binding line.
    let host = HostProc::start(&[("RESTACT_OBJECT_BINDING", "bogus"), ("RESTACT_LOG", "error")]);
    let stderr = host.stderr_text();
    assert!(
        !stderr.lines().any(|l| l.starts_with("warning: RESTACT_OBJECT_BINDING='bogus'")),
        "RESTACT_LOG=error must hide the WARN-level object-binding line via a live EnvFilter; \
         full stderr:\n{stderr}"
    );
    // Presence control: a second host, differing ONLY in RESTACT_LOG (unset), must print the
    // byte-identical line -- proving the absence above is the filter's doing.
    let host2 = HostProc::start(&[("RESTACT_OBJECT_BINDING", "bogus")]);
    let stderr2 = host2.stderr_text();
    assert!(
        stderr2.lines().any(|l| {
            l == "warning: RESTACT_OBJECT_BINDING='bogus' is not recognized (expected \
                  implicit|strict); using implicit"
        }),
        "presence control: with RESTACT_LOG unset (the ONLY difference from the host above), \
         the byte-identical object-binding warning MUST print; full stderr:\n{stderr2}"
    );

    // Half 2: RESTACT_LOG=error must NOT hide a `fatal:` ERROR-level line -- this is a presence
    // assertion, so it needs no separate control (there is no vacuous-pass risk in asserting a
    // line IS present).
    let (code, stderr3) =
        run_to_exit(&[("RESTACT_GOVERNED_CREATION", "1"), ("RESTACT_LOG", "error")], Duration::from_secs(30));
    assert_eq!(code, Some(1), "stderr:\n{stderr3}");
    assert!(
        stderr3.lines().any(|l| l == governed_creation_fatal_line()),
        "RESTACT_LOG=error must NOT hide an ERROR-level fatal line; full stderr:\n{stderr3}"
    );
}

fn b6c6_restact_boot_off_hides_the_boot_warnings() {
    let host = HostProc::start(&[("RESTACT_OBJECT_BINDING", "bogus"), ("RESTACT_LOG", "restact.boot=off")]);
    let stderr = host.stderr_text();
    assert!(
        !stderr.lines().any(|l| l.starts_with("warning: RESTACT_OBJECT_BINDING='bogus'")),
        "RESTACT_LOG=restact.boot=off must hide the object-binding warning; full stderr:\n{stderr}"
    );
    let host2 = HostProc::start(&[("RESTACT_OBJECT_BINDING", "bogus")]);
    let stderr2 = host2.stderr_text();
    assert!(
        stderr2.lines().any(|l| {
            l == "warning: RESTACT_OBJECT_BINDING='bogus' is not recognized (expected \
                  implicit|strict); using implicit"
        }),
        "presence control: with RESTACT_LOG unset (the ONLY difference from the host above), \
         the byte-identical object-binding warning MUST print; full stderr:\n{stderr2}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// Rule 9 of the conversion brief: EVERY converted site's level, target and
// args, via the shared `site_pin` helper. Before the conversion landed,
// every fragment below lived inside a plain `eprintln!(...)` call rather
// than a `tracing::<level>!(target: ..., ...)` one, so `locate_and_extract`
// could not find an enclosing `tracing::` call at all and this went RED for
// exactly that reason; at HEAD (27cb9b4) every site has been converted, so
// this is green.
// ═════════════════════════════════════════════════════════════════════════

const SITE_TABLE: &[site_pin::SitePin] = &[
    site_pin::SitePin {
        file: "src/boot.rs",
        fragment: "fatal: cannot connect to RESTACT_DATABASE_URL: {e}",
        level: "error",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/boot.rs",
        // The text is `boot.rs`'s `NO_POSTGRES_MESSAGE`, shared with `restactd checkpoint` and `restore`
        // (restact#522); the byte-identical line is still pinned at process level above.
        fragment: "fatal: {NO_POSTGRES_MESSAGE}",
        level: "error",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/boot.rs",
        fragment: "fatal: cannot open RESTACT_DATA_DIR={dir}: {e}",
        level: "error",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/boot.rs",
        fragment: "       RESTACT_DATA_DIR asks for a durable store; falling back to an ephemeral in-memory store would silently lose every write at the next restart. Refusing to start rather than run without the durability that was configured; fix the directory's permissions -- a corrupt manifest's own remediation is in the line above -- then restart.",
        level: "error",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/boot.rs",
        fragment: "coordinator: cross-process advisory locks at {dir}/store/locks (process isolation over a filesystem store)",
        level: "info",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/boot.rs",
        fragment: "fatal: cannot establish cross-process object-write locks: {e}",
        level: "error",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/boot.rs",
        fragment: "       RESTACT_ISOLATION=process runs each verb in a separate process, so object-write atomicity — including the advertised `atomic-conditional` / `object-cas` guarantees and the integrity of `$policy`, which degrades OPEN when its state file is torn — depends on these locks. Refusing to start rather than corrupt object state; unset RESTACT_ISOLATION, or use RESTACT_DATABASE_URL, to run without them.",
        level: "error",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/boot.rs",
        fragment: "fatal: cross-process object-write locks need their stripe seed: {e}",
        level: "error",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/boot.rs",
        fragment: "       The lock-stripe seed must be a 32-byte regular file owned by the server's user with an owner-only mode; a worker never creates it. Fix its mode or owner, or delete it while no restactd process on the data directory is running, and the next boot creates a new one.",
        level: "error",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/boot.rs",
        fragment: "fatal: RESTACT_GOVERNED_CREATION=1 requires RESTACT_POLICY_INHERITANCE=1 — without it every create would be judged \"ungoverned\" and, since verbs can never write $policy, every verb-driven create would refuse; set RESTACT_POLICY_INHERITANCE=1 or unset RESTACT_GOVERNED_CREATION",
        level: "error",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/server/serve.rs",
        fragment: "fatal: RESTACT_ISOLATION=process needs a durable store: set RESTACT_DATA_DIR or RESTACT_DATABASE_URL, or unset RESTACT_ISOLATION to run in-process",
        level: "error",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/server/serve.rs",
        fragment: "auth: WARNING — RESTACT_TRUSTED_IDENTITY_HEADER is consulted BEFORE OIDC and wins; the unsigned trusted header overrides the verified OIDC token. Only safe if the host is reachable solely via the proxy that sets/strips that header.",
        level: "warn",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/server/serve.rs",
        fragment: "warning: RESTACT_OBJECT_BINDING='{raw}' is not recognized (expected implicit|strict); using implicit",
        level: "warn",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/server/serve.rs",
        fragment: "warning: RESTACT_OBJECT_BINDING='{raw}' is not recognized (expected implicit|strict); using strict (the default for an authenticated host)",
        level: "warn",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/server/router.rs",
        // Reuses the pre-existing `LOG_READYZ` facade constant (Targets
        // ruling's own worked example) -- both AS the target AND still
        // interpolated positionally inside the message (rule 1: byte
        // identity), so the trailing arg stays.
        fragment: "{} store_unreachable err={e}",
        level: "warn",
        target: "LOG_READYZ",
        args: "telemetry::facade::LOG_READYZ",
    },
    site_pin::SitePin {
        file: "src/server/serve.rs",
        fragment: "shutdown signal received; draining in-flight requests",
        level: "info",
        target: "TARGET_LIFECYCLE",
        args: "",
    },
    site_pin::SitePin {
        file: "src/server/serve.rs",
        fragment: "second shutdown signal received; closing the connections still open",
        level: "info",
        target: "TARGET_LIFECYCLE",
        args: "",
    },
    site_pin::SitePin {
        file: "src/server/serve.rs",
        fragment: "{waiting} accepted asynchronous operation(s) waiting to start at the stop; the host can need {wait_secs} s or more to run or settle them, and a host killed sooner can lose them",
        level: "warn",
        target: "TARGET_LIFECYCLE",
        args: "",
    },
    site_pin::SitePin {
        file: "src/server/serve.rs",
        fragment: "{unstarted} accepted asynchronous operation(s) had not started at the stop and will not run; the host settles each as failed and releases its Idempotency-Key",
        level: "warn",
        target: "TARGET_LIFECYCLE",
        args: "",
    },
    site_pin::SitePin {
        file: "src/server/serve.rs",
        fragment: "{queued} schedule or subscription firing(s) claimed and waiting for their turn at the stop; a stop does not wait for them, and one that has not started when the host exits is lost",
        level: "warn",
        target: "TARGET_LIFECYCLE",
        args: "",
    },
    site_pin::SitePin {
        file: "src/server/serve.rs",
        fragment: "{lost} claimed schedule or subscription firing(s) had not started at the exit and will not run",
        level: "warn",
        target: "TARGET_LIFECYCLE",
        args: "",
    },
    site_pin::SitePin {
        file: "src/server/serve.rs",
        fragment: "warning: RESTACT_OBJECT_BINDING=implicit on a host with authentication configured: any caller can bind verbs, reserved accessors, lifecycle hooks and property declarations on objects it does not own; unset it to use the default strict. Under implicit binding the ancestor-creation guard does not check verb definitions",
        level: "warn",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/server/serve.rs",
        fragment: "fatal: OIDC configuration: {e}",
        level: "error",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/edge_auth.rs",
        fragment: "auth: OIDC rejected token: {e}",
        level: "warn",
        target: "TARGET_AUTH",
        args: "",
    },
];

fn b6c6_every_site_has_pinned_level_target_and_args() {
    assert_eq!(
        SITE_TABLE.len(),
        24,
        "(The lost firings' two lines added two, 22 to 24.) (The unstarted operations' two lines added two, 20 to 22.) (The second shutdown signal's line added one, 19 to 20.) (The stripe-seed fatal pair added two, 17 to 19.) (restact#415: the three OIDC error/warning sites became one `fatal: OIDC configuration: \
         {{e}}` refusal, so 19 became 17.) The \
         pin file's own header table names 16 converted sites for cluster 6 (19 raw \
         `eprintln!` occurrences minus the P allowlist line minus the two pre-init-reachable \
         register_route findings), PLUS ONE (17), PLUS TWO (19: restact#282, ADR-0113's authenticated-host unrecognized-binding warning and its explicit-implicit warning): ADR-0100's F-2 amendment (2026-09-24) split the \
         single `warning: cannot open RESTACT_DATA_DIR=...` line into a fatal PAIR (mirroring \
         the lock-establishment fatal pair already in this table), adding one new `tracing::` \
         call site"
    );
    let failures = site_pin::check_sites(SITE_TABLE);
    assert!(
        failures.is_empty(),
        "ADR-0100 B.6 rule 9: every converted site's level, target and args must match -- \
         mismatches:\n{failures:#?}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// Facade constants -- a source-text check, no compile dependency. Needed
// `facade.rs` to mint all three (now does, at HEAD). `LOG_READYZ` already
// exists (pre-dates B.6) and is not re-asserted here.
// ═════════════════════════════════════════════════════════════════════════

fn b6c6_facade_mints_the_new_target_constants() {
    let facade = std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/telemetry/facade.rs"))
        .expect("read src/telemetry/facade.rs");
    let expected =
        [("TARGET_BOOT", "restact.boot"), ("TARGET_LIFECYCLE", "restact.lifecycle"), ("TARGET_AUTH", "restact.auth")];
    let mut missing = Vec::new();
    for (name, value) in expected {
        let needle = format!("pub(crate) const {name}: &str = \"{value}\";");
        if !facade.contains(&needle) {
            missing.push(needle);
        }
    }
    assert!(
        missing.is_empty(),
        "ADR-0100 B.6 cluster 6: src/telemetry/facade.rs must mint every one of these \
         `pub(crate) const` target definitions (SITE_TABLE above resolves target names against \
         exactly this file); missing:\n{missing:#?}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// Structural: the eprintln! allowlist. See this file's header
// "PRE-INIT-REACHABLE FINDINGS" section for why this expects THREE
// surviving lines (the P allowlist plus the two pre-init-reachable
// `register_route` sites), not the brief's literal "only the one
// allowlisted P line" -- excludes `#[cfg(test)] mod tests { ... }` blocks
// and comment-only lines merely mentioning the word `eprintln!`, same
// recognition rule every sibling cluster's own structural pin uses.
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
        let next_is_inline_mod = lines.get(lineno + 1).is_some_and(|n| crate::site_pin::opens_inline_mod(n));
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

fn b6c6_eprintln_allowlist_is_exactly_p_and_register_route() {
    let offenders = count_production_eprintln("src/lib.rs");
    let allowlisted_substrings = [
        "fatal: telemetry initialization failed: {e}",
        "restact: register_route ignored — invalid HTTP method {method:?}",
        "restact: register_route ignored — unsupported method {parsed}",
    ];
    let unexpected: Vec<&String> =
        offenders.iter().filter(|line| !allowlisted_substrings.iter().any(|a| line.contains(a))).collect();
    assert!(
        unexpected.is_empty(),
        "ADR-0100 B.6 cluster 6: every `eprintln!` in src/lib.rs production code EXCEPT the P \
         allowlist line (`run`'s own pre-subscriber telemetry-init failure) and the two \
         pre-init-reachable `register_route` findings (the invalid-method and unsupported-method \
         arms -- see this file's header table; ruled to stay `eprintln!` because they run before `telemetry::init`) must convert \
         to a `tracing` event (conversion rule 7); unexpected remaining eprintln! \
         sites:\n{unexpected:#?}"
    );
    // n-1: the checks above only assert TOTAL count == 3
    // and that every surviving line matches SOME allowlisted substring --
    // contrived but real: converting `:622` (the first register_route arm)
    // while ALSO adding a second, unrelated P-style line would still pass
    // (3 lines total, each still matching SOME allowlisted substring), even
    // though one substring now matches twice and another zero times. A
    // per-substring occurrence count makes this exact.
    let mut counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for sub in allowlisted_substrings {
        counts.insert(sub, 0);
    }
    for line in &offenders {
        for sub in allowlisted_substrings {
            if line.contains(sub) {
                *counts.get_mut(sub).expect("every substring key was inserted above") += 1;
            }
        }
    }
    for sub in allowlisted_substrings {
        assert_eq!(
            counts[sub], 1,
            "expected the allowlisted substring {sub:?} to match EXACTLY ONE surviving \
             eprintln! line, not {} (n-1); offenders:\n{offenders:#?}",
            counts[sub]
        );
    }
    assert_eq!(
        offenders.len(),
        3,
        "expected EXACTLY three surviving `eprintln!` lines (P + the two register_route \
         findings) once this cluster's other 16 sites are converted; found {}:\n{offenders:#?}",
        offenders.len()
    );
}

#[test]
fn adr0100_b6_c6_lib_boot_batch_01() {
    batch!(
        b6c6_data_dir_unwritable_fatal_byte_pinned_os_error_masked_exits_nonzero,
        b6c6_data_dir_corrupt_deployments_manifest_fatal_exits_nonzero_no_echo_no_overwrite,
        b6c6_json_format_data_dir_corrupt_deployments_manifest_fatal_is_an_error_event_on_restact_boot,
        b6c6_data_dir_corrupt_registrations_manifest_fatal_exits_nonzero_no_echo_no_overwrite,
    );
}

#[test]
fn adr0100_b6_c6_lib_boot_unknown_verb_kind() {
    batch!(b6c6_data_dir_unknown_verb_kind_fatal_names_the_record_on_the_guest_log_only,);
}

#[test]
fn adr0100_b6_c6_lib_boot_batch_02() {
    batch!(
        b6c6_data_dir_corrupt_format_json_fatal_exits_nonzero,
        b6c6_unset_data_dir_still_boots_in_memory_no_fatal,
        b6c6_object_binding_bad_value_warning_byte_identical,
        b6c6_trusted_header_plus_oidc_auth_warning_byte_identical,
    );
}

#[test]
fn adr0100_b6_c6_lib_boot_batch_03() {
    batch!(
        b6c6_shutdown_signal_notice_byte_identical_on_real_sigterm,
        b6c6_governed_creation_fatal_byte_identical_and_exits_nonzero,
        b6c6_lock_establishment_fatal_pair_byte_pinned_and_exits_nonzero,
        b6c6_stripe_seed_fatal_pair_gives_the_seed_remedy_and_exits_nonzero,
    );
}

#[test]
fn adr0100_b6_c6_lib_boot_batch_04() {
    batch!(
        b6c6_json_format_lock_establishment_fatal_pair_are_error_events_on_restact_boot,
        b6c6_oidc_jwks_url_not_https_error_byte_identical,
        b6c6_json_format_oidc_jwks_url_not_https_error_is_an_error_event_on_restact_boot,
        b6c6_oidc_jwt_header_invalid_error_byte_identical,
    );
}

#[test]
fn adr0100_b6_c6_lib_boot_batch_05() {
    batch!(
        b6c6_oidc_partially_configured_warning_byte_identical,
        b6c6_oidc_rejected_token_never_echoes_the_callers_kid_iss_aud_sub_sentinel,
        b6c6_json_format_oidc_rejected_token_sentinel_never_echoed_is_a_warn_event_on_restact_auth,
        b6c6_coordinator_locks_worker_reachable_never_leaks_to_parent_stdout,
    );
}

#[test]
fn adr0100_b6_c6_lib_boot_batch_06() {
    batch!(
        b6c6_json_format_object_binding_warning_is_a_warn_event_on_restact_boot,
        b6c6_json_format_trusted_header_oidc_warning_is_a_warn_event_on_restact_boot,
        b6c6_json_format_governed_creation_fatal_is_an_error_event_on_restact_boot,
        b6c6_json_format_shutdown_notice_is_an_info_event_on_restact_lifecycle,
    );
}

#[test]
fn adr0100_b6_c6_lib_boot_batch_07() {
    batch!(
        b6c6_restact_log_error_hides_the_warn_object_binding_line_but_not_the_governed_creation_fatal,
        b6c6_restact_boot_off_hides_the_boot_warnings,
        b6c6_every_site_has_pinned_level_target_and_args,
        b6c6_facade_mints_the_new_target_constants,
    );
}

#[test]
fn adr0100_b6_c6_lib_boot_batch_08() {
    batch!(b6c6_eprintln_allowlist_is_exactly_p_and_register_route,);
}

#[cfg(feature = "postgres")]
#[test]
fn b6c6_database_url_bogus_batch_09() {
    batch!(
        b6c6_database_url_bogus_fatal_with_postgres_feature,
        b6c6_json_format_database_url_bogus_fatal_is_an_error_event_on_restact_boot_with_postgres_feature,
    );
}
