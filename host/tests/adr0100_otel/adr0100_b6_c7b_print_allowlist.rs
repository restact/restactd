//! ADR-0100 B.6 cluster 7b (part B) -- the GLOBAL structural pin: no
//! `eprintln!`/`eprint!`/`dbg!` (and no direct `std::io::stderr` handle) in
//! ANY `host/src/**/*.rs` production region unless it is on the named
//! stderr allowlist below, and no `println!`/`print!` (and no direct
//! `std::io::stdout` handle) unless it is on the SEPARATE, named D3 stdout
//! residual allowlist. Per the cluster 7b pins brief (B) and conversion rule 7
//! (conversion brief): once cluster 7b lands, every stderr
//! diagnostic this crate prints is a `tracing` event except the handful
//! that CANNOT be (the pre-subscriber boot path), and the stdout residual
//! (ADR-0100 D3, recorded at close-out) is enumerated here so it can never
//! grow silently.
//!
//! This is its own test file (not a section of
//! `adr0100_b6_c7b_final_sites.rs`) because it polices the WHOLE crate, not
//! cluster 7b's sites: it outlives the cluster, and a future cluster or
//! feature that adds a print anywhere under `host/src` must meet it here.
//!
//! ## What counts as a production region
//!
//! Every `.rs` file under `host/src`, walked recursively, EXCEPT a file
//! declared out-of-line behind `#[cfg(test)]` (`#[cfg(test)] mod
//! test_capture;` in `telemetry.rs` -> `telemetry/test_capture.rs`, or
//! `#[cfg(test)] mod http_tests;` / `#[cfg(test)] mod spans_tests;` in
//! `lib.rs`) -- resolved from the DECLARATION, never from the file's own
//! name (m-3, the review: a production file merely NAMED `*_tests.rs`
//! but declared as an ordinary `mod foo_tests;` with no `#[cfg(test)]`
//! attribute is scanned like any other production file -- the prior name-based
//! exclusion missed exactly that shape, attack A18). An unresolvable
//! declaration panics rather than silently counting or skipping anything.
//!
//! ## Named blind spots (m-3, not closed here)
//!
//! The scanner still cannot see: a raw fd write (`libc::write(2, …)` or
//! equivalent), a literal `/dev/stderr`/`/dev/stdout` path open, an
//! `include!`-spliced print, or a `#[path = "…"]` attribute pointing a
//! module at a file outside its normal directory (which could point a
//! declared-production module at print-bearing code the walker never
//! visits under `host/src` in path order, or vice versa smuggle a
//! `#[cfg(test)]` file's on-disk name past the by-name conventions this
//! file no longer relies on). In this crate `#[path]` appears only inside
//! test modules, and none of the others is used; they are named here so a
//! future author who reaches for one knows the pin will not catch it.
//!
//! Two spellings are LOUD false REDs, not silent slips, and so are safe
//! (n-9): `#[cfg(all(test))] mod …` (the attribute-equality check in
//! [`find_test_items`] only recognizes the exact `#[cfg(test)]` spelling, so
//! this reads as ordinary production code and any print inside it is
//! counted) and a file whose OWN first line is `#![cfg(test)]` declared as a
//! plain (non-`#[cfg(test)]`) `mod` (the inner attribute means the whole
//! file compiles test-only, but this scanner only recognizes `#[cfg(test)]`
//! at the DECLARATION site, so it scans the file's prints as production
//! too). Both fail loud, in the safe direction, never silently.
//!
//! Inside a production file, a `#[cfg(test)]`-attributed `mod … { … }`,
//! `fn … { … }` or `impl … { … }` item is skipped **by brace depth** -- the
//! scan finds the item's own matching close brace in a comment- and
//! literal-blanked copy of the source, so production code BELOW an inline
//! test module (`lib.rs` has three inline test modules with production
//! functions between them, e.g. `handle_act_inner` after
//! `event_to_sse_frame_tests`) is still scanned. It never stops at the
//! first marker and never relies on a column-0 `}` (the c1-c7a
//! `count_production_eprintln` convention, which the review n-7
//! showed misses `#[cfg(test)] pub(crate) mod conformance`). Comments
//! (line, doc, nested block) and string/char/byte/raw-string literals are
//! blanked before any match, so an `eprintln!` spelled inside a comment or
//! an assertion message is never counted.
//!
//! A `#[cfg(test)]` attribute on anything else (a struct field, a `use`, a
//! statement) is NOT skipped -- such an item can hold no print, and if one
//! ever did it would be counted (a loud RED, never a silent pass).
//!
//! ## Allowlist matching
//!
//! Each allowlist entry is (file, fragment, one-line reason) -- never a line
//! number. Every entry must match EXACTLY ONE site (n-1:
//! "some allowlisted substring" is not enough), so a stale entry fails, and
//! a second site sharing an entry's fragment fails too.
//!
//! The two lists match differently (m-5, the review: the STDOUT list
//! was tight on the literal but blind to the argument list -- a site could
//! gain an unreviewed new argument, including a leaked secret, and stay
//! GREEN, attack A25):
//! - **STDERR_ALLOWLIST**: the fragment is a SUBSTRING of the site's own raw
//!   source text (the macro call, or a bare handle's source line).
//! - **STDOUT_RESIDUAL_D3**: the fragment is matched by TOKEN-NORMALIZED
//!   EQUALITY (layout and trailing commas ignored, literals kept byte for byte) against the site's whole raw source text -- literal plus every
//!   argument, so a call spelled with the same literal but a changed,
//!   dropped or added argument list is a new, unlisted offender rather than
//!   a silent match.
//!
//! ## The stderr allowlist (ruled P sites, plus the formatter's own writer)
//!
//! - `lib.rs` `run`'s `"fatal: telemetry initialization failed: {e}"` -- the
//!   cluster-6 rule-P site: `telemetry::init` itself failed, so there is no
//!   subscriber to carry an event.
//! - `lib.rs` `register_route`'s two `"restact: register_route ignored — …"`
//!   warnings -- cluster-6 rule-P sites: `HostBuilder::register_route` runs on
//!   the embedder's builder chain, BEFORE `run()` calls `telemetry::init`.
//! - `telemetry.rs` `init`'s `eprintln!("{line}")` -- ADR-0100 D3's one
//!   unconditional `telemetry:` boot line (an `off (…)` cell, or with `otel`
//!   the `otlp …` exporter cell — one site either way; C.7a), printed raw by
//!   design so `RESTACT_LOG`/`RESTACT_LOG_FORMAT` never hide or wrap it.
//! - `telemetry.rs` `.with_writer(std::io::stderr)` -- the subscriber's own
//!   output sink (every converted event reaches stderr through this one
//!   handle; rule 6 requires it to be stderr and never stdout).
//!
//! **Cluster 7b's own re-inventory (`adr0100_b6_c7b_final_sites.rs`'s
//! header) found NO pre-init-reachable site, so it PROPOSES no addition to
//! this list.** This pin's stderr test was RED before cluster 7b's
//! conversion landed, naming exactly the 14 cluster-7b sites (n-6,
//! the review: stale in the present tense at the implementation
//! commit); it is GREEN now that they are `tracing` events.
//!
//! ## The stdout D3 residual allowlist
//!
//! 30 `println!` sites plus the worker's response writer, enumerated in
//! [`STDOUT_RESIDUAL_D3`] below. Per the brief they stay `println!` (ADR-0100
//! D3 residual, recorded at close-out) and are NOT converted. GREEN today.
//!
//! Run with `cd host && cargo test --test adr0100_otel -- adr0100_b6_c7b_print_allowlist::`.

use crate::private_tempdir;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

// ═════════════════════════════════════════════════════════════════════════
// The two named allowlists.
// ═════════════════════════════════════════════════════════════════════════

/// (file relative to `host/`, raw-source fragment of the site's own call,
/// reason).
type Entry = (&'static str, &'static str, &'static str);

const STDERR_ALLOWLIST: &[Entry] = &[
    ("src/cli.rs", r#"eprint!("{}", e.render())"#, "clap usage error, before any subscriber exists"),
    ("src/cli.rs", r#"eprintln!("restactd healthcheck: {msg}")"#, "healthcheck failure line (restact#505), a one-shot subcommand with no subscriber"),
    ("src/cli.rs", r#"eprintln!("restactd token mint: {msg}")"#, "token mint refusal line (restact#505), a one-shot subcommand with no subscriber"),
    ("src/cli.rs", r#"eprintln!("restactd checkpoint: {msg}")"#, "checkpoint failure line (restact#522), a one-shot subcommand with no subscriber"),
    ("src/cli.rs", r#"eprintln!("restactd restore: {msg}")"#, "restore failure line (restact#522), a one-shot subcommand with no subscriber"),
    ("src/cli/audit.rs", r#"eprintln!("restactd audit: warning: RESTACT_ADMIN_REOWN refused: {reason}; no owner is marked exempt")"#, "audit ancestry warning line (restact#392), a one-shot subcommand with no subscriber"),
    ("src/cli.rs", r#"eprintln!("restactd identity-key: {msg}")"#, "identity-key create and mode result and refusal line (ADR-0173 D3), never key bytes, a one-shot subcommand with no subscriber"),
    ("src/cli.rs", r#"eprintln!("restactd audit: {msg}")"#, "audit ancestry failure line (restact#392), a one-shot subcommand with no subscriber"),
    ("src/cli/subject.rs", r#"eprintln!("restactd subject: {msg}")"#, "subject note, warning and failure lines (ADR-0225 D1), a one-shot subcommand with no subscriber"),
    ("src/cli/reown.rs", r#"eprintln!("restactd reown: {msg}")"#, "reown failure, declined-prompt, skipped-secrets and nothing-matched lines (restact#392, ADR-0131 D7), a one-shot subcommand with no subscriber"),
    ("src/cli/reown.rs", r#"eprint!("Move {}"#, "reown confirmation prompt on a terminal (restact#392, ADR-0131 D1)"),
    ("src/cli/reown.rs", "std::io::stderr().is_terminal()", "reown asks only when stdin and stderr are both terminals (restact#392, ADR-0131 D1)"),
    (
        "src/lib.rs",
        r#"eprintln!("fatal: telemetry initialization failed: {e}")"#,
        "rule P (cluster 6): telemetry::init itself failed, so no subscriber exists to carry an event",
    ),
    (
        "src/lib.rs",
        r#"eprintln!("restact: register_route ignored — invalid HTTP method {method:?}")"#,
        "rule P (cluster 6): HostBuilder::register_route runs on the embedder's chain before run() calls telemetry::init",
    ),
    (
        "src/lib.rs",
        r#"eprintln!("restact: register_route ignored — unsupported method {parsed} (use GET/POST/PUT/PATCH/DELETE/HEAD/OPTIONS)")"#,
        "rule P (cluster 6): the sibling register_route arm, same pre-init reachability",
    ),
    (
        "src/telemetry.rs",
        r#"eprintln!("{line}")"#,
        "ADR-0100 D3: the one unconditional `telemetry:` boot line, raw by design (never RESTACT_LOG-filtered or JSON-wrapped)",
    ),
    ("src/compile_child.rs", r#"eprintln!("compile child panicked: {info}")"#, "the compile child is a re-exec entry with no subscriber; stderr is its only diagnostic channel (ADR-0164 D1)"),
    ("src/compile_child.rs", r#"eprintln!("compile used an uncounted mapping: {line}")"#, "the compile child's diagnostic for a mapping the memory ceiling did not count (ADR-0164 D2)"),
    ("src/compile_child.rs", r#"eprintln!("{e}")"#, "the compile child's refusal when its required Landlock domain cannot apply; it has no subscriber (ADR-0177)"),
    ("src/compile_child.rs", r#"eprintln!("compile child could not read its memory map: {e}")"#, "the compile child's refusal when its memory map is unreadable before the ceiling can be counted (ADR-0164 D2)"),
    ("src/confine.rs", r#"eprintln!("{e}")"#, "the confinement boot probe child is a re-exec entry with no subscriber; stderr is its only diagnostic channel (ADR-0177)"),
    ("src/worker.rs", r#"eprintln!("restactd worker: the artifact channel failed; exiting")"#, "a worker whose query exchange broke ends before the guest can see an error and write; stderr is its diagnostic channel and stdout stays frames (ADR-0180 D4)"),
    ("src/worker.rs", r#"eprintln!("{msg}")"#, "a worker refusing to run unconfined or orphaned must say so on stderr whatever RESTACT_LOG filters, and stdout stays the response's (ADR-0177)"),
    ("src/worker.rs", r#"eprintln!("{P} threads="#, "debug-builds-only worker self-description for the confinement tests, stderr (ADR-0177)"),
    ("src/worker.rs", r#""{P} oom_score_adj="#, "debug-builds-only worker self-description for the confinement tests, stderr (ADR-0177)"),
    ("src/worker.rs", r#"eprintln!("{P} seccomp="#, "debug-builds-only worker self-description for the confinement tests, stderr (ADR-0177)"),
    ("src/worker.rs", r#"eprintln!("{P} fds="#, "debug-builds-only worker self-description for the confinement tests, stderr (ADR-0177)"),
    ("src/worker.rs", r#"eprintln!("{P} new_process="#, "debug-builds-only worker self-description for the confinement tests, stderr (ADR-0177)"),
    ("src/worker.rs", r#"eprintln!("{P} exec="#, "debug-builds-only worker self-description for the confinement tests, stderr (ADR-0177)"),
    ("src/worker.rs", r#"eprintln!("{P} read {path}: "#, "debug-builds-only worker self-description for the confinement tests, stderr (ADR-0177)"),
    ("src/worker.rs", r#"eprintln!("{who} confinement probe: fds={}", open_fds())"#, "debug-builds-only descriptor line a compile or probe child prints first, for the inherited-descriptor tests (ADR-0177)"),
    ("src/confine.rs", r#"eprintln!("{l}")"#, "debug-builds-only: the server passes on the boot probe child's descriptor line from the stderr it drains (ADR-0177)"),
    ("src/main.rs", r#"eprintln!("fatal: {e}")"#, "rule P: the binary cannot mark inherited descriptors close-on-exec, before the CLI or any subscriber exists (ADR-0119 D7)"),
    (
        "src/telemetry.rs",
        ".with_writer(std::io::stderr)",
        "the subscriber's own sink: every converted event reaches stderr through this handle (rule 6: never stdout)",
    ),
];

/// ADR-0100 D3's stdout residual: boot/config summary lines on the SERVER
/// process's stdout, plus the worker's single response writer. These stay
/// `println!` per the brief ("an ADR D3 residual, recorded at close-out");
/// none is reachable on the `RESTACT_WORKER` path except the response
/// writer itself (rule 6: that path's stdout carries ONLY the response).
const STDOUT_RESIDUAL_D3: &[Entry] = &[
    // -- confine.rs (1): the boot probe child's own pipe, not the worker's response path --
    ("src/confine.rs", "let mut out = std::io::stdout();", "the confinement boot probe child's one report line, on its own pipe (ADR-0177)"),
    // -- bootstrap.rs (4): script runner boot lines, serve() only --
    // Install layout and runner lookup (restact#485, release design 5.5). The `registered … runtime`
    // sites are gone; one site per boot-line shape replaces them. The fragments below are the
    // T1 expectation: T2 may adapt the exact call text to its code (keeping one site per shape and
    // the line formats the black-box test `install_layout_boot.rs` pins), but not add sites.
    ("src/server/serve.rs", r#"println!("layout: installed (share {})", share.display())"#, "D3 residual: install layout posture (installed)"),
    ("src/server/serve.rs", r#"println!("layout: checkout (cwd {})", cwd.display())"#, "D3 residual: install layout posture (checkout)"),
    ("src/bootstrap.rs", r#"println!("{}: {} sha256 {}… (pin: {})", tier.label(), path, &actual[..12], source)"#, "D3 residual: script runner registered, pinned"),
    ("src/bootstrap.rs", r#"println!("{}: {} sha256 {}…", tier.label(), path, &actual[..12])"#, "D3 residual: script runner registered, no pin"),
    ("src/bootstrap.rs", r#"println!("{}: off ({})", tier.label(), reason)"#, "D3 residual: script runner off, with the reason"),
    ("src/bootstrap.rs", r#"println!("{}: stored runner kept ({})", tier.label(), reason)"#, "D3 residual: script runner not registered from a file, the stored runner still serves the tier"),
    // The one summary line per seed directory: routes and counts, never a reason (ADR-0193 D12).
    ("src/seed.rs", r#"println!("seed: {}: verbs {}; objects {}; skipped {}; failed {}", field(&dir_text), verbs, summary.objects, summary.skipped, summary.failed)"#, "D3 residual: seed summary, one per directory"),
    // -- checkpoint.rs (1) --
    ("src/checkpoint.rs", r#"println!("interval checkpoints: every {secs}s")"#, "D3 residual: interval-checkpoint posture"),
    // -- egress.rs (1) --
    (
        "src/egress.rs",
        r#"println!(
                "mediated egress: on for {} destination(s), connectors under '{}'{}",
                config.allow.len(),
                config.connector_prefix,
                if config.allow_loopback {
                    ", loopback acknowledged"
                } else {
                    ""
                }
            )"#,
        "D3 residual: egress posture",
    ),
    // -- secrets.rs (2) --
    ("src/secrets.rs", r#"println!("secrets: file backend at {path}")"#, "D3 residual: secrets backend posture (file)"),
    ("src/secrets.rs", r#"println!("secrets: openbao backend at {url}")"#, "D3 residual: secrets backend posture (openbao; ADR-0100 D10/P-4, 2026-09-24: `url` is now the userinfo-redacted form, shadowed just above this call — no longer the raw URL the review R2-n4 flagged)"),
    // -- lib.rs (20 println! + the worker response writer) --
    ("src/boot.rs", r#"println!("store: postgresql (durable, active-active capable)")"#, "D3 residual: store posture (pg)"),
    ("src/boot.rs", r#"println!("store: filesystem (durable) at {dir}")"#, "D3 residual: store posture (fs)"),
    ("src/boot.rs", r#"println!("store: in-memory (ephemeral); set RESTACT_DATA_DIR to persist")"#, "D3 residual: store posture (mem)"),
    (
        "src/server/serve.rs",
        r#"println!(
            "ancestor-creation guard: on ({} binding{}); operator exemption: {exemption}",
            object_binding.as_str(),
            if object_binding.is_coupled() { "" } else { ", objects only" },
        )"#,
        "D3 residual: ancestor-creation guard posture (on)",
    ),
    ("src/server/serve.rs", r#"println!("ancestor-creation guard: off (no authentication configured)")"#, "D3 residual: ancestor-creation guard posture (no auth)"),
    ("src/server/serve.rs", r#"println!("objects: a new object is readable by its owner only; $policy.read shares it, and inherit [\"read\"] on a folder shares what is below it")"#, "D3 residual: read default posture"),
    (
        "src/server/serve.rs",
        r#"println!(
            "isolation: per-request worker process{}",
            if pg_active { ", postgresql-backed" } else { "" }
        )"#,
        "D3 residual: isolation posture",
    ),
    (
        "src/server/serve.rs",
        r#"println!(
        "auth: {}",
        if jwt_secret.is_some() {
            "HS256 bearer tokens"
        } else {
            "anonymous-only (set RESTACT_JWT_SECRET)"
        }
    )"#,
        "D3 residual: auth posture",
    ),
    (
        "src/server/serve.rs",
        r#"println!(
            "auth: trusted identity header '{h}' enabled (Phase 1, no signature — \
             only safe behind a trusted proxy that sets/strips it)"
        )"#,
        "D3 residual: trusted-header auth notice",
    ),
    (
        "src/server/serve.rs",
        r#"println!(
            "auth: OIDC/JWKS verification enabled (issuer '{}', aud '{}', header '{}', jwks '{}', roles claim '{}', groups claim '{}')",
            crate::telemetry::redact_url(&cfg.issuer),
            cfg.audience,
            cfg.header,
            crate::telemetry::redact_url(&cfg.jwks_url),
            cfg.roles_claim.as_ref().map_or("roles", oidc::ClaimName::as_str),
            cfg.groups_claim.as_ref().map_or("groups", oidc::ClaimName::as_str)
        )"#,
        "D3 residual: OIDC auth posture (ADR-0100 D10/B-1, 2026-09-24: `issuer` and `jwks` are now redact_url()'d at the call site -- this banner printed a userinfo-bearing JWKS URL and issuer verbatim on every successful OIDC boot until this fix, the review B-1)",
    ),
    (
        "src/server/serve.rs",
        r#"println!(
        "mcp facet: {}",
        if mcp_enabled { "on at /mcp" } else { "off (set RESTACT_MCP=1 to enable)" }
    )"#,
        "D3 residual: MCP facet posture",
    ),
    ("src/server/serve.rs", r#"println!("object binding: {}", object_binding.as_str())"#, "D3 residual: object-binding posture"),
    (
        "src/server/serve.rs",
        r#"println!(
        "accessor dispatch: {}",
        if accessor_dispatch { "on" } else { "off" }
    )"#,
        "D3 residual: accessor-dispatch posture",
    ),
    (
        "src/server/serve.rs",
        r#"println!(
        "lifecycle hooks: {}",
        if lifecycle_hooks { "on" } else { "off" }
    )"#,
        "D3 residual: lifecycle-hooks posture",
    ),
    (
        "src/server/serve.rs",
        r#"println!(
            "admin reset: on for [{}] (POST /admin/reset)",
            policy::render_subjects(subs).join(", ")
        )"#,
        "D3 residual: admin-reset posture (on)",
    ),
    ("src/server/serve.rs", r#"println!("admin reset: off (RESTACT_ADMIN_RESET unset or refused)")"#, "D3 residual: admin-reset posture (off)"),
    (
        "src/server/serve.rs",
        r#"println!(
                    "admin reown: on for [{}] (POST /admin/reown; X-Restact-Operator-Exempt for direct creates and accessor writes)",
                    policy::render_subjects(&subs).join(", ")
                )"#,
        "D3 residual: admin-reown posture (on)",
    ),
    ("src/server/serve.rs", r#"println!("admin reown: off (RESTACT_ADMIN_REOWN unset or refused)")"#, "D3 residual: admin-reown posture (off)"),
    (
        "src/server/serve.rs",
        r#"println!(
            "admin checkpoint: on for [{}] → {} (POST /admin/checkpoint)",
            policy::render_subjects(subs).join(", "),
            checkpoint_dir.display()
        )"#,
        "D3 residual: admin-checkpoint posture (on)",
    ),
    ("src/server/serve.rs", r#"println!("admin checkpoint: off (RESTACT_ADMIN_CHECKPOINT unset)")"#, "D3 residual: admin-checkpoint posture (off)"),
    ("src/server/serve.rs", r#"println!("openapi: merging operator base spec from {path}")"#, "D3 residual: openapi base-spec merge notice"),
    ("src/server/serve.rs", r#"println!("schedules: on (RESTACT_DISABLE_SCHEDULES=1 to disable)")"#, "D3 residual: schedules posture (on)"),
    ("src/server/serve.rs", r#"println!("schedules: off (RESTACT_DISABLE_SCHEDULES)")"#, "D3 residual: schedules posture (off)"),
    ("src/server/serve.rs", r#"println!("REST:ACT host on http://{bound_addr}")"#, "D3 residual: the bind banner"),
    ("src/lib.rs", r#"println!("{}", crate::cli::VERSION_LINE)"#, "D3 residual: the build line, first stdout line of a serving host"),
    ("src/cli.rs", r#"print!("{}", e.render())"#, "clap help and version output"),
    ("src/cli.rs", r#"println!("{token}")"#, "token mint output: the token alone on stdout (restact#505)"),
    ("src/cli.rs", r#"println!("{json}")"#, "token mint --json output (restact#505)"),
    ("src/cli/audit.rs", "let stdout = std::io::stdout();", "audit ancestry findings and done line, streamed and escaped (restact#392)"),
    ("src/cli.rs", r#"println!("{snapshot}")"#, "checkpoint output: the snapshot path alone on stdout (restact#522)"),
    ("src/cli.rs", r#"println!("{checkpoint_json}")"#, "checkpoint --json output (restact#522)"),
    ("src/cli.rs", r#"println!("{previous}")"#, "restore output: the previous state's path alone on stdout (restact#522)"),
    ("src/cli.rs", r#"println!("{restore_json}")"#, "restore --json output (restact#522)"),
    ("src/cli/reown.rs", "let mut o = std::io::stdout().lock();", "reown item, done and --json lines through one writer that reports a write error instead of panicking (restact#392, ADR-0131 D7)"),
    ("src/server/serve.rs", r#"println!("shutdown complete")"#, "D3 residual: the shutdown banner"),
    ("src/compile_child.rs", "let mut out = std::io::stdout().lock();", "rule 6 for the compile child: the panic hook's memory refusal frame, the one reply it may write"),
    ("src/compile_child.rs", "let mut out = std::io::stdout();", "rule 6 for the compile child: the compile reply writer, stdout carries the frame and nothing else (ADR-0164 D1)"),
    ("src/compile_child.rs", "let mut reply = std::io::stdout().lock();", "rule 6 for the compile child: the probe reply writer (ADR-0164 D2)"),
    ("src/frames.rs", "STDIO_CHANNEL.get_or_init(|| AskChannel::new(io::stdin(), io::stdout(), answer_cap))", "rule 6: the worker's framed channel owns stdout, and every frame it writes (a query or the reply) goes through one lock (ADR-0180 D4)"),
    ("src/frames.rs", "None => write_frame(&mut io::stdout(), FrameType::Reply, payload),", "rule 6: the worker's reply when no query channel is open -- the ONLY other stdout the RESTACT_WORKER path may ever write (ADR-0180 D4)"),
];

// ═════════════════════════════════════════════════════════════════════════
// The scanner: blank comments + literals, find `#[cfg(test)]` items by
// brace depth, then find every print site in what is left.
// ═════════════════════════════════════════════════════════════════════════

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Family {
    /// `eprintln!`, `eprint!`, `dbg!`, or a `…::stderr` handle.
    Stderr,
    /// `println!`, `print!`, or a `…::stdout` handle.
    Stdout,
}

#[derive(Clone, Debug)]
struct PrintSite {
    file: String,
    line: usize,
    family: Family,
    /// The RAW source text of the site: the macro call from its name
    /// through its closing delimiter, or (for a bare handle) the handle's
    /// whole source line.
    text: String,
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Return a copy of `src` with every comment and every string / char /
/// byte / raw-string literal replaced byte-for-byte by spaces (newlines
/// kept), so byte offsets are identical to `src` and no text inside a
/// comment or literal can ever look like code (`"}"`, `'{'`, a
/// `// eprintln!(…)` remark, an `eprintln!` inside an assertion message).
fn blank_comments_and_literals(src: &str) -> String {
    let b = src.as_bytes();
    let mut out = b.to_vec();
    let blank = |out: &mut Vec<u8>, from: usize, to: usize| {
        for byte in out.iter_mut().take(to).skip(from) {
            if *byte != b'\n' {
                *byte = b' ';
            }
        }
    };
    let n = b.len();
    let mut i = 0;
    while i < n {
        let c = b[i];
        // Line comment (incl. `///`, `//!`).
        if c == b'/' && i + 1 < n && b[i + 1] == b'/' {
            let mut j = i;
            while j < n && b[j] != b'\n' {
                j += 1;
            }
            blank(&mut out, i, j);
            i = j;
            continue;
        }
        // Block comment, nested.
        if c == b'/' && i + 1 < n && b[i + 1] == b'*' {
            let mut depth = 0usize;
            let mut j = i;
            while j < n {
                if b[j] == b'/' && j + 1 < n && b[j + 1] == b'*' {
                    depth += 1;
                    j += 2;
                } else if b[j] == b'*' && j + 1 < n && b[j + 1] == b'/' {
                    depth -= 1;
                    j += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    j += 1;
                }
            }
            blank(&mut out, i, j);
            i = j;
            continue;
        }
        let prev_is_ident = i > 0 && is_ident_byte(b[i - 1]);
        // Raw string: `r"…"`, `r#"…"#`, `br#…`, `cr#…` (NOT a raw identifier
        // `r#type`, whose hashes are followed by an ident char, not `"`).
        {
            let mut k = i;
            let prefix_ok = if !prev_is_ident && (c == b'b' || c == b'c') && i + 1 < n && b[i + 1] == b'r' {
                k = i + 1;
                true
            } else {
                c == b'r' && !prev_is_ident
            };
            if prefix_ok {
                let mut h = k + 1;
                while h < n && b[h] == b'#' {
                    h += 1;
                }
                if h < n && b[h] == b'"' {
                    let hashes = h - (k + 1);
                    let mut j = h + 1;
                    loop {
                        assert!(j < n, "unterminated raw string starting at byte {i}");
                        if b[j] == b'"' && (0..hashes).all(|t| j + 1 + t < n && b[j + 1 + t] == b'#') {
                            j += 1 + hashes;
                            break;
                        }
                        j += 1;
                    }
                    blank(&mut out, i, j);
                    i = j;
                    continue;
                }
            }
        }
        // Normal / byte / C string.
        if c == b'"' {
            let mut j = i + 1;
            while j < n {
                if b[j] == b'\\' {
                    j += 2;
                    continue;
                }
                if b[j] == b'"' {
                    j += 1;
                    break;
                }
                j += 1;
            }
            blank(&mut out, i, j);
            i = j;
            continue;
        }
        // Char / byte-char literal vs. lifetime/label.
        if c == b'\'' {
            if i + 1 < n && b[i + 1] == b'\\' {
                // Escaped char literal (`'\''`, `'\\'`, `'\u{…}'`): the byte
                // after the backslash is always content, so start past it.
                let mut j = i + 3;
                while j < n && b[j] != b'\'' {
                    j += 1;
                }
                blank(&mut out, i, j + 1);
                i = j + 1;
                continue;
            }
            // One (possibly multi-byte UTF-8) char, then a closing quote?
            if i + 1 < n {
                let rest = &src[i + 1..];
                if let Some(ch) = rest.chars().next() {
                    let after = i + 1 + ch.len_utf8();
                    if after < n && b[after] == b'\'' {
                        blank(&mut out, i, after + 1);
                        i = after + 1;
                        continue;
                    }
                }
            }
            // A lifetime or loop label: leave it.
            i += 1;
            continue;
        }
        i += 1;
    }
    String::from_utf8(out).expect("blanking only ever writes ASCII spaces over whole chars")
}

/// Index of the `close` byte matching the `open` byte at `start` in the
/// BLANKED text (so literals/comments can never unbalance it).
fn matching_close(code: &[u8], start: usize, open: u8, close: u8) -> usize {
    assert_eq!(code[start], open, "matching_close must start on the opening delimiter");
    let mut depth = 0i64;
    for (j, &byte) in code.iter().enumerate().skip(start) {
        if byte == open {
            depth += 1;
        } else if byte == close {
            depth -= 1;
            if depth == 0 {
                return j;
            }
        }
    }
    panic!("unbalanced {} starting at byte {start}", open as char);
}

fn skip_ws(code: &[u8], mut i: usize) -> usize {
    while i < code.len() && code[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

/// Walk `i` BACKWARD over whitespace (a blanked comment reads as spaces, so
/// this also walks back over one, m-3 item 1: `std::io::/*c*/stderr()`).
fn skip_ws_back(code: &[u8], mut i: usize) -> usize {
    while i > 0 && code[i - 1].is_ascii_whitespace() {
        i -= 1;
    }
    i
}

fn read_ident(code: &[u8], i: usize) -> (String, usize) {
    let mut j = i;
    while j < code.len() && is_ident_byte(code[j]) {
        j += 1;
    }
    (String::from_utf8_lossy(&code[i..j]).into_owned(), j)
}

/// Result of scanning one file's `#[cfg(test)]` items.
struct TestItems {
    /// Byte ranges (`start..end`, `end` exclusive) of every inline
    /// `#[cfg(test)]` `mod`/`fn`/`impl` item, attribute included.
    regions: Vec<(usize, usize)>,
    /// Names of out-of-line `#[cfg(test)] mod NAME;` declarations.
    out_of_line_mods: Vec<String>,
}

fn find_test_items(code: &str) -> TestItems {
    let b = code.as_bytes();
    let mut regions = Vec::new();
    let mut out_of_line_mods = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'#' || i + 1 >= b.len() || b[i + 1] != b'[' {
            i += 1;
            continue;
        }
        let attr_start = i;
        let attr_end = matching_close(b, i + 1, b'[', b']');
        let attr: String = code[attr_start..=attr_end].chars().filter(|c| !c.is_whitespace()).collect();
        if attr != "#[cfg(test)]" {
            i = attr_end + 1;
            continue;
        }
        // Skip further attributes and whitespace.
        let mut j = skip_ws(b, attr_end + 1);
        while j + 1 < b.len() && b[j] == b'#' && b[j + 1] == b'[' {
            j = skip_ws(b, matching_close(b, j + 1, b'[', b']') + 1);
        }
        // Visibility.
        let (word, after) = read_ident(b, j);
        if word == "pub" {
            j = skip_ws(b, after);
            if j < b.len() && b[j] == b'(' {
                j = skip_ws(b, matching_close(b, j, b'(', b')') + 1);
            }
        }
        // Qualifiers, then the item keyword.
        let kw = loop {
            let (w, after) = read_ident(b, j);
            match w.as_str() {
                "const" | "async" | "unsafe" | "extern" | "default" => {
                    j = skip_ws(b, after);
                }
                _ => {
                    j = after;
                    break w;
                }
            }
        };
        match kw.as_str() {
            "mod" => {
                let k = skip_ws(b, j);
                let (name, after) = read_ident(b, k);
                let k = skip_ws(b, after);
                if b[k] == b'{' {
                    let end = matching_close(b, k, b'{', b'}');
                    regions.push((attr_start, end + 1));
                    i = end + 1;
                    continue;
                }
                assert_eq!(b[k], b';', "`#[cfg(test)] mod {name}` is neither inline nor `;`");
                out_of_line_mods.push(name);
            }
            "fn" | "impl" => {
                // The item body is the first `{` at paren/bracket depth 0.
                let mut k = j;
                let mut depth = 0i64;
                while k < b.len() {
                    match b[k] {
                        b'(' | b'[' => depth += 1,
                        b')' | b']' => depth -= 1,
                        b'{' if depth == 0 => break,
                        b';' if depth == 0 => break,
                        _ => {}
                    }
                    k += 1;
                }
                if k < b.len() && b[k] == b'{' {
                    let end = matching_close(b, k, b'{', b'}');
                    regions.push((attr_start, end + 1));
                    i = end + 1;
                    continue;
                }
            }
            _ => {}
        }
        i = attr_end + 1;
    }
    TestItems { regions, out_of_line_mods }
}

/// Every print site in `src`'s production region. `file` is only a label.
fn scan_source(file: &str, src: &str) -> (Vec<PrintSite>, Vec<String>) {
    let code = blank_comments_and_literals(src);
    let items = find_test_items(&code);
    let b = code.as_bytes();
    let in_test = |pos: usize| items.regions.iter().any(|&(s, e)| s <= pos && pos < e);
    let line_of = |pos: usize| src[..pos].bytes().filter(|&x| x == b'\n').count() + 1;
    let mut sites = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if !is_ident_byte(b[i]) || (i > 0 && is_ident_byte(b[i - 1])) {
            i += 1;
            continue;
        }
        let (word, after) = read_ident(b, i);
        let start = i;
        i = after;
        if in_test(start) {
            continue;
        }
        let macro_family = match word.as_str() {
            "eprintln" | "eprint" | "dbg" => Some(Family::Stderr),
            "println" | "print" => Some(Family::Stdout),
            _ => None,
        };
        // Whole-line text for a bare handle or a rename statement (neither is
        // delimiter-bounded the way a macro call is).
        let whole_line = |start: usize| {
            let ls = src[..start].rfind('\n').map_or(0, |p| p + 1);
            let le = src[start..].find('\n').map_or(src.len(), |p| start + p);
            src[ls..le].trim().to_string()
        };
        if let Some(family) = macro_family {
            let k = skip_ws(b, after);
            if k < b.len() && b[k] == b'!' && b.get(k + 1) != Some(&b'=') {
                let open = skip_ws(b, k + 1);
                let (o, c) = match b.get(open) {
                    Some(b'(') => (b'(', b')'),
                    Some(b'[') => (b'[', b']'),
                    Some(b'{') => (b'{', b'}'),
                    other => panic!("{file}: `{word}!` not followed by a delimiter ({other:?})"),
                };
                let end = matching_close(b, open, o, c);
                sites.push(PrintSite {
                    file: file.to_string(),
                    line: line_of(start),
                    family,
                    text: src[start..=end].to_string(),
                });
            } else {
                // m-3 item 3 (closes A02): `std::eprintln`/`std::println`/etc
                // with NO `!` following, itself preceded by `::`, is a `use …
                // as` rename (`use std::eprintln as c7b_say;`) that would let
                // production code invoke the macro under an unknown alias.
                // The alias call itself (`c7b_say!(...)`) is unrecognizable by
                // name, so this flags the rename statement, which is the one
                // place the real macro name is still visible.
                let before = skip_ws_back(b, start);
                if before >= 2 && &b[before - 2..before] == b"::" {
                    sites.push(PrintSite {
                        file: file.to_string(),
                        line: line_of(start),
                        family,
                        text: whole_line(start),
                    });
                }
            }
            continue;
        }
        let handle_family = match word.as_str() {
            "stderr" => Some(Family::Stderr),
            "stdout" => Some(Family::Stdout),
            _ => None,
        };
        if let Some(family) = handle_family {
            // m-3 item 1 (closes A09, A10): walk back over whitespace --
            // a blanked comment reads as whitespace too -- before testing for
            // `::`, so `std::io:: stderr()` and `std::io::/*c*/stderr()` are
            // still recognized as the qualified handle.
            let before = skip_ws_back(b, start);
            let double_colon_before = before >= 2 && &b[before - 2..before] == b"::";
            // m-3 item 2 (closes A07, A08, A27): a BARE `stderr`/`stdout`
            // call reachable via `use std::io::{stderr}` or `use std::io::*`
            // (no `::` immediately before it) is flagged too, as long as it
            // is CALLED (`(` follows) and is not itself a field read or a
            // builder argument (`.stderr(Stdio::…)`, `output.stderr`) --
            // both of those are excluded by requiring no `.` immediately
            // before the identifier.
            let dot_before = before >= 1 && b[before - 1] == b'.';
            let after_ws = skip_ws(b, after);
            let paren_after = after_ws < b.len() && b[after_ws] == b'(';
            if double_colon_before || (!dot_before && paren_after) {
                sites.push(PrintSite { file: file.to_string(), line: line_of(start), family, text: whole_line(start) });
            }
        }
    }
    (sites, items.out_of_line_mods)
}

fn host_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn walk_rs(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("read_dir {}: {e}", dir.display()))
        .map(|e| e.expect("dir entry").path())
        .collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            walk_rs(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// The directory an out-of-line `mod NAME;` declared in `decl_file` lives
/// in: `lib.rs`/`main.rs`/`mod.rs` declare children beside themselves;
/// any other `foo.rs` declares them under `foo/`.
fn child_module_file(decl_file: &Path, name: &str) -> PathBuf {
    let parent = decl_file.parent().expect("file has a parent");
    let stem = decl_file.file_stem().and_then(|s| s.to_str()).expect("utf8 stem");
    let dir = if matches!(stem, "lib" | "main" | "mod") { parent.to_path_buf() } else { parent.join(stem) };
    let flat = dir.join(format!("{name}.rs"));
    if flat.exists() {
        return flat;
    }
    let nested = dir.join(name).join("mod.rs");
    assert!(
        nested.exists(),
        "`#[cfg(test)] mod {name};` in {} resolves to neither {} nor {} -- refusing to guess \
         which file is test-only",
        decl_file.display(),
        flat.display(),
        nested.display()
    );
    nested
}

/// Every production print site under `host/src`, plus the set of files
/// excluded as test-only (for the self-checks below).
/// `src_dir` is walked for `.rs` files; `base` is stripped as the prefix for
/// each file's label (normally `src_dir`'s parent, so labels read
/// `src/foo.rs`). A file is excluded ONLY by a `#[cfg(test)] mod NAME;`
/// DECLARATION resolving to it -- NEVER by its own name (m-3, the review:
/// the prior name-based `*_tests.rs` shortcut missed a production file
/// merely NAMED that way but declared as an ordinary `mod foo_tests;`,
/// attack A18; `production_print_sites_in`'s own test below proves it).
fn production_print_sites_in(src_dir: &Path, base: &Path) -> (Vec<PrintSite>, BTreeSet<PathBuf>) {
    let mut files = Vec::new();
    walk_rs(src_dir, &mut files);
    let mut excluded: BTreeSet<PathBuf> = BTreeSet::new();
    let mut scanned = Vec::new();
    for f in &files {
        let src = std::fs::read_to_string(f).unwrap_or_else(|e| panic!("read {}: {e}", f.display()));
        let rel = f.strip_prefix(base).expect("under base").to_string_lossy().into_owned();
        let (sites, test_mods) = scan_source(&rel, &src);
        for m in test_mods {
            excluded.insert(child_module_file(f, &m));
        }
        scanned.push((f.clone(), sites));
    }
    let sites = scanned.into_iter().filter(|(f, _)| !excluded.contains(f)).flat_map(|(_, s)| s).collect();
    (sites, excluded)
}

fn production_print_sites() -> (Vec<PrintSite>, BTreeSet<PathBuf>) {
    production_print_sites_in(&host_dir().join("src"), &host_dir())
}

/// Reduce a call's source text to its tokens, so rustfmt's layout never matters to an equality
/// check: outside a string or char literal, whitespace is dropped (kept as one space only
/// between two identifier characters) and a trailing comma before a closing delimiter is
/// dropped. Inside a literal every byte is kept, so a changed message, a changed argument or
/// changed spacing inside the message is still a difference.
fn normalize_ws(s: &str) -> String {
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    let mut pending_space = false;
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_whitespace() {
            pending_space = true;
            i += 1;
            continue;
        }
        // A trailing comma directly before `)`, `]` or `}` is layout (rustfmt adds and removes it).
        if matches!(c, b')' | b']' | b'}') && out.last() == Some(&b',') {
            out.pop();
        }
        if pending_space && out.last().is_some_and(|&p| is_ident_byte(p)) && is_ident_byte(c) {
            out.push(b' ');
        }
        pending_space = false;
        // A string literal, or a char literal holding a quote or an escape, is copied verbatim.
        let lit_end = match c {
            b'"' => {
                let mut j = i + 1;
                while j < b.len() && b[j] != b'"' {
                    j += if b[j] == b'\\' { 2 } else { 1 };
                }
                Some((j + 1).min(b.len()))
            }
            b'\'' if b.get(i + 1) == Some(&b'\\') => {
                // Skip the escaped byte (so `'\''` ends at its closing quote), then scan to it.
                let mut j = i + 3;
                while j < b.len() && b[j] != b'\'' {
                    j += 1;
                }
                Some((j + 1).min(b.len()))
            }
            b'\'' if b.get(i + 2) == Some(&b'\'') => Some(i + 3),
            _ => None,
        };
        let end = lit_end.unwrap_or(i + 1);
        out.extend_from_slice(&b[i..end]);
        i = end;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Sites of `family` not matched by any `allow` entry, plus every entry
/// that does not match EXACTLY one site of that family.
///
/// (m-5) The two lists match differently. STDERR_ALLOWLIST
/// matches a fragment as a SUBSTRING of the site's raw text (some stderr
/// entries are deliberately partial: a bare handle reference, or a
/// `\`-continued literal's first line). STDOUT_RESIDUAL_D3 matches by
/// TOKEN-NORMALIZED EQUALITY (layout and trailing commas ignored) against the site's WHOLE call text, literal
/// plus every argument, so a call that keeps its literal but gains, drops or
/// changes an argument (attack A25: a secret env var appended as a second
/// argument) is a new, unlisted offender rather than a silent match.
fn check_family(sites: &[PrintSite], family: Family, allow: &[Entry]) -> (Vec<String>, Vec<String>) {
    let fam: Vec<&PrintSite> = sites.iter().filter(|s| s.family == family).collect();
    let matches = |e: &Entry, s: &PrintSite| {
        s.file == e.0
            && if family == Family::Stdout { normalize_ws(&s.text) == normalize_ws(e.1) } else { s.text.contains(e.1) }
    };
    let offenders = fam
        .iter()
        .filter(|s| !allow.iter().any(|e| matches(e, s)))
        .map(|s| format!("{}:{}: {}", s.file, s.line, s.text.split_whitespace().collect::<Vec<_>>().join(" ")))
        .collect();
    let bad_entries = allow
        .iter()
        .filter_map(|e| {
            let hits = fam.iter().filter(|s| matches(e, s)).count();
            (hits != 1).then(|| format!("{} {:?} matched {hits} site(s), expected exactly 1", e.0, e.1))
        })
        .collect();
    (offenders, bad_entries)
}

// ═════════════════════════════════════════════════════════════════════════
// The pins.
// ═════════════════════════════════════════════════════════════════════════

/// RED today, naming exactly cluster 7b's 14 unconverted sites; GREEN once
/// they are `tracing` events.
fn b6c7b_no_stderr_print_outside_the_named_allowlist_anywhere_in_host_src() {
    let (sites, _) = production_print_sites();
    let (offenders, _) = check_family(&sites, Family::Stderr, STDERR_ALLOWLIST);
    assert!(
        offenders.is_empty(),
        "ADR-0100 B.6 rule 7 (global): every stderr print in host/src production code must be a \
         `tracing` event unless it is on STDERR_ALLOWLIST (rule-P pre-init sites and the \
         subscriber's own writer). {} offender(s):\n{}",
        offenders.len(),
        offenders.join("\n")
    );
}

/// Every stderr allowlist entry still names exactly one live site -- a
/// stale entry, or a second site sharing an entry's fragment, is RED.
fn b6c7b_every_stderr_allowlist_entry_matches_exactly_one_site() {
    let (sites, _) = production_print_sites();
    let (_, bad) = check_family(&sites, Family::Stderr, STDERR_ALLOWLIST);
    assert!(bad.is_empty(), "stale or ambiguous STDERR_ALLOWLIST entries:\n{}", bad.join("\n"));
}

/// The D3 stdout residual cannot grow silently: any stdout print not on
/// STDOUT_RESIDUAL_D3 is RED. GREEN today.
fn b6c7b_no_stdout_print_outside_the_d3_residual_allowlist() {
    let (sites, _) = production_print_sites();
    let (offenders, _) = check_family(&sites, Family::Stdout, STDOUT_RESIDUAL_D3);
    assert!(
        offenders.is_empty(),
        "ADR-0100 D3 stdout residual: a new stdout print in host/src production code must be \
         added to STDOUT_RESIDUAL_D3 with a reason (and be justified against rule 6 -- worker \
         stdout is sacred), or be a `tracing` event instead. {} offender(s):\n{}",
        offenders.len(),
        offenders.join("\n")
    );
}

fn b6c7b_every_stdout_residual_entry_matches_exactly_one_site() {
    let (sites, _) = production_print_sites();
    let (_, bad) = check_family(&sites, Family::Stdout, STDOUT_RESIDUAL_D3);
    assert!(bad.is_empty(), "stale or ambiguous STDOUT_RESIDUAL_D3 entries:\n{}", bad.join("\n"));
    assert_eq!(STDOUT_RESIDUAL_D3.len(), 52, "the D3 residual is 35 println! sites + the build line + clap output + the two token mint outputs + the four checkpoint and restore outputs + the audit output + the reown output writer + the worker's two frame writers + the three compile child reply writers + the confinement probe child's report line");
}

// ── Scanner self-checks against the REAL tree ─────────────────────────────

/// The scanner excludes the test-only files by declaration, and still scans
/// production code BELOW an inline test module (never stopping at the first
/// marker). `sse.rs` keeps `event_to_sse_frame_tests` above `sse_subscribe`.
fn b6c7b_scanner_real_tree_excludes_test_files_and_scans_past_inline_test_modules() {
    let (_, excluded) = production_print_sites();
    let src = host_dir().join("src");
    for f in ["tests/http_tests.rs", "tests/spans_tests.rs", "telemetry/test_capture.rs"] {
        assert!(excluded.contains(&src.join(f)), "{f} must be excluded as test-only; excluded = {excluded:#?}");
    }
    assert!(!excluded.contains(&src.join("lib.rs")), "lib.rs is production");
    assert!(!excluded.contains(&src.join("sse.rs")), "sse.rs is production");

    let sse = std::fs::read_to_string(src.join("sse.rs")).expect("read sse.rs");
    let code = blank_comments_and_literals(&sse);
    let items = find_test_items(&code);
    let first_test_mod = sse.find("mod event_to_sse_frame_tests {").expect("sse.rs's first inline test mod");
    let prod_fn = sse.find("fn sse_subscribe(").expect("an sse.rs production fn");
    assert!(prod_fn > first_test_mod, "fixture premise: sse_subscribe sits BELOW the first inline test mod");
    let in_test = |pos: usize| items.regions.iter().any(|&(s, e)| s <= pos && pos < e);
    assert!(in_test(first_test_mod), "event_to_sse_frame_tests must be recognized as a test region");
    assert!(!in_test(prod_fn), "sse_subscribe (production, below a test mod) must NOT be skipped");
    let second = sse.find("mod sse_exemption_tests {").expect("sse.rs's second inline test mod");
    assert!(in_test(second), "sse_exemption_tests (the SECOND inline test mod) must be recognized too");
    let mw = std::fs::read_to_string(src.join("server/middleware.rs")).expect("read server/middleware.rs");
    let mw_items = find_test_items(&blank_comments_and_literals(&mw));
    let cors = mw.find("mod cors_tests {").expect("server/middleware.rs's cors_tests");
    assert!(
        mw_items.regions.iter().any(|&(s, e)| s <= cors && cors < e),
        "cors_tests must be recognized as a test region"
    );

    // secrets.rs's `#[cfg(test)] pub(crate) mod conformance {` (the review
    // n-7: the column-0 convention missed it).
    let secrets = std::fs::read_to_string(src.join("secrets.rs")).expect("read secrets.rs");
    let items = find_test_items(&blank_comments_and_literals(&secrets));
    let conf = secrets.find("pub(crate) mod conformance {").expect("secrets.rs conformance mod");
    assert!(
        items.regions.iter().any(|&(s, e)| s <= conf && conf < e),
        "`#[cfg(test)] pub(crate) mod conformance` must be recognized as a test region"
    );
}

// ── Scanner self-checks against synthetic sources ─────────────────────────

fn scan(src: &str) -> Vec<(usize, Family)> {
    scan_source("synthetic.rs", src).0.into_iter().map(|s| (s.line, s.family)).collect()
}

fn b6c7b_scanner_skips_inline_test_modules_by_brace_depth_and_keeps_code_below_them() {
    let src = "fn a() {}\n\
               #[cfg(test)]\n\
               mod tests {\n\
                   fn t() { eprintln!(\"in test\"); let s = \"}\"; let c = '}'; }\n\
                   mod nested { fn u() { println!(\"nested test\"); } }\n\
               }\n\
               fn prod() { eprintln!(\"prod\"); }\n\
               #[cfg(test)]\n\
               #[allow(dead_code)]\n\
               pub(crate) mod conformance { fn v() { eprintln!(\"x\"); } }\n\
               fn prod2() { println!(\"prod2\"); }\n";
    assert_eq!(scan(src), vec![(7, Family::Stderr), (11, Family::Stdout)]);
}

fn b6c7b_scanner_ignores_comments_and_literals_and_sees_every_macro_spelling() {
    let src = "// eprintln!(\"comment\")\n\
               /* outer /* nested eprintln!(\"x\") */ still comment println!() */\n\
               /// doc eprintln!(\"doc\")\n\
               fn f<'a>(x: &'a str) {\n\
                   let _ = \"eprintln!(\\\"in a string\\\")\";\n\
                   let _ = r#\"println!(\"raw\") \"# still raw\"#;\n\
                   let _ = b'{'; let _q = '\\''; let _r = '\"'; let _s = '\\\\';\n\
                   eprint!(\"a\");\n\
                   std::eprintln!(\"b\");\n\
                   dbg!(x);\n\
                   print!(\"c\");\n\
                   let _w = std::io::stderr();\n\
                   let _o = std::io::stdout();\n\
               }\n";
    assert_eq!(
        scan(src),
        vec![
            (8, Family::Stderr),
            (9, Family::Stderr),
            (10, Family::Stderr),
            (11, Family::Stdout),
            (12, Family::Stderr),
            (13, Family::Stdout),
        ]
    );
}

fn b6c7b_scanner_skips_cfg_test_fns_and_impls_but_not_other_cfg_test_items() {
    let src = "struct S {\n\
                   #[cfg(test)]\n\
                   calls: usize,\n\
               }\n\
               impl S {\n\
                   #[cfg(test)]\n\
                   pub(crate) fn for_test() -> Self { eprintln!(\"t\"); S {} }\n\
                   fn prod(&self) { eprintln!(\"p\"); }\n\
               }\n\
               #[cfg(test)]\n\
               impl Default for S { fn default() -> Self { println!(\"t\"); S {} } }\n\
               #[cfg(not(test))]\n\
               fn not_test() { eprintln!(\"counted\"); }\n";
    assert_eq!(scan(src), vec![(8, Family::Stderr), (13, Family::Stderr)]);
}

// ── m-3: self-tests for each new scanner rule ──────────

fn b6c7b_scanner_walks_back_over_whitespace_and_a_blanked_comment_before_double_colon() {
    // m-3 item 1: closes A09 (a space after `::`) and A10 (a comment between
    // `::` and the handle, which the comment blanker turns into whitespace).
    let src = "fn f() {\n\
                   let _a = std::io:: stderr();\n\
                   let _b = std::io::/*c*/stdout();\n\
               }\n";
    assert_eq!(scan(src), vec![(2, Family::Stderr), (3, Family::Stdout)]);
}

fn b6c7b_scanner_flags_a_bare_imported_handle_call_but_not_a_dotted_builder_or_field_read() {
    // m-3 item 2: closes A07/A08 (`use std::io::{stderr}` / `use
    // std::io::*;` then a bare `stderr()` call) and A27 (the same shape for
    // `stdout`). A dotted builder call (`.stderr(Stdio::inherit())`) and a
    // field read (`output.stderr`) must both stay clean.
    let src = "use std::io::{Write, stderr};\n\
               fn f() {\n\
                   stderr().write_all(b\"x\").ok();\n\
                   std::process::Command::new(\"x\").stderr(Stdio::inherit());\n\
                   let _f = output.stderr;\n\
               }\n";
    assert_eq!(scan(src), vec![(3, Family::Stderr)]);
}

fn b6c7b_scanner_flags_a_use_as_rename_of_a_print_macro_with_no_bang_following() {
    // m-3 item 3: closes A02. `use std::eprintln as c7b_say;` is flagged at
    // the rename statement itself -- the alias's own later invocation
    // (`c7b_say!(...)`) is unrecognizable by name and stays a documented
    // blind spot (see the header's "Named blind spots").
    let src = "use std::eprintln as c7b_say;\n\
               fn f() { c7b_say!(\"x\"); }\n";
    assert_eq!(scan(src), vec![(1, Family::Stderr)]);
}

fn b6c7b_production_print_sites_scans_a_tests_rs_named_file_not_declared_under_cfg_test() {
    // m-3 item 4 / attack A18: a production file whose NAME ends in
    // `_tests.rs` but is declared as an ORDINARY `mod plain_tests;` (no
    // `#[cfg(test)]`) must be scanned like any other production file, never
    // excluded by name alone.
    let dir = private_tempdir::private_tempdir();
    let root = dir.path();
    std::fs::write(root.join("lib.rs"), "mod plain_tests;\n").expect("write lib.rs");
    std::fs::write(root.join("plain_tests.rs"), "pub fn f() { eprintln!(\"leak\"); }\n").expect("write plain_tests.rs");
    let (sites, excluded) = production_print_sites_in(root, root);
    assert!(
        !excluded.contains(&root.join("plain_tests.rs")),
        "a `_tests.rs`-named file declared WITHOUT #[cfg(test)] must not be excluded by name alone"
    );
    assert_eq!(
        sites.iter().filter(|s| s.file == "plain_tests.rs").count(),
        1,
        "the production print inside it must be scanned: {sites:#?}"
    );
}

// ── m-4: self-tests for BOTH halves of the matcher ─────

fn b6c7b_check_family_flags_a_duplicated_allowlisted_fragment_shared_by_two_sites() {
    // m-4 / attack A24, masked by mutation N1 (`hits != 1` -> `hits == 0`):
    // an allowlist entry that now matches TWO sites (a duplicated
    // allowlisted eprintln!) must be reported as a bad entry, not silently
    // accepted.
    let allow: &[Entry] = &[("a.rs", r#"eprintln!("dup")"#, "test entry")];
    let sites = vec![
        PrintSite {
            file: "a.rs".to_string(),
            line: 1,
            family: Family::Stderr,
            text: r#"eprintln!("dup")"#.to_string(),
        },
        PrintSite {
            file: "a.rs".to_string(),
            line: 2,
            family: Family::Stderr,
            text: r#"eprintln!("dup")"#.to_string(),
        },
    ];
    let (offenders, bad) = check_family(&sites, Family::Stderr, allow);
    assert!(offenders.is_empty(), "both sites match the allowlist fragment, so neither is an offender: {offenders:?}");
    assert_eq!(bad.len(), 1, "the duplicated entry must be flagged as matching more than one site: {bad:?}");
    assert!(bad[0].contains("matched 2 site(s)"), "{bad:?}");
}

fn b6c7b_check_family_requires_the_entrys_own_file_not_just_a_matching_fragment() {
    // m-4 / mutation N6 (drops the file check from `matches`): a site whose
    // TEXT matches an entry's fragment but whose FILE differs must be an
    // offender (no entry covers it), and the entry itself must be reported
    // as matching zero sites -- never silently satisfied by a site in a
    // different file.
    let allow: &[Entry] = &[("a.rs", r#"eprintln!("shared")"#, "test entry")];
    let sites = vec![PrintSite {
        file: "b.rs".to_string(),
        line: 1,
        family: Family::Stderr,
        text: r#"eprintln!("shared")"#.to_string(),
    }];
    let (offenders, bad) = check_family(&sites, Family::Stderr, allow);
    assert_eq!(offenders.len(), 1, "the b.rs site is not covered by any allowlist entry naming a.rs: {offenders:?}");
    assert_eq!(bad.len(), 1, "the a.rs entry matched zero sites (b.rs is the wrong file): {bad:?}");
    assert!(bad[0].contains("matched 0 site(s)"), "{bad:?}");
}

// ── m-5: the stdout residual pins the whole call ───────

fn b6c7b_stdout_allowlist_matches_the_whole_call_so_a_new_argument_is_not_silently_accepted() {
    // m-5 / attack A25: appending a secret env var as a second argument to
    // an otherwise-allowlisted println! literal must be a new, unlisted
    // offender -- the entry only covers the call it was written against.
    let allow: &[Entry] = &[("a.rs", r#"println!("object binding: {}", posture)"#, "test entry")];
    let unchanged = PrintSite {
        file: "a.rs".to_string(),
        line: 1,
        family: Family::Stdout,
        text: r#"println!("object binding: {}", posture)"#.to_string(),
    };
    let (offenders, bad) = check_family(std::slice::from_ref(&unchanged), Family::Stdout, allow);
    assert!(offenders.is_empty() && bad.is_empty(), "the unchanged call must still match: {offenders:?} {bad:?}");

    let leaked = PrintSite {
        file: "a.rs".to_string(),
        line: 2,
        family: Family::Stdout,
        text: r#"println!("object binding: {}", posture, std::env::var("SENTINEL").unwrap_or_default())"#.to_string(),
    };
    let (offenders2, _) = check_family(&[leaked], Family::Stdout, allow);
    assert_eq!(
        offenders2.len(),
        1,
        "a call with a new argument must be an offender, not silently matched: {offenders2:?}"
    );
}

#[test]
fn b6c7b_stdout_allowlist_ignores_rustfmt_layout_but_not_the_message_or_arguments() {
    // A quote char literal must not open a string: the text after it is still compared.
    assert_ne!(normalize_ws(r#"println!("{}", '\'')"#), normalize_ws(r#"println!("{}", '\'' , x)"#));
    assert_eq!(normalize_ws("println!(\"{}\", '\\'' )"), normalize_ws("println!(\"{}\",'\\'',)"));
    // A space and a tab char literal right after an escaped quote stay distinct.
    assert_ne!(normalize_ws("println!(\"{}{}\", ('\\'',' '))"), normalize_ws("println!(\"{}{}\", ('\\'','\t'))"));
    let entry =
        "println!(\n            \"accessor dispatch: {}\",\n            if on { \"on\" } else { \"off\" }\n        )";
    let formatted = r#"println!("accessor dispatch: {}", if on { "on" } else { "off" })"#;
    assert_eq!(normalize_ws(entry), normalize_ws(formatted), "layout alone must not matter");
    for changed in [
        r#"println!("accessor dispatch: {}", if on { "on" } else { "off" }, secret)"#,
        r#"println!("accessor  dispatch: {}", if on { "on" } else { "off" })"#,
        r#"println!("accessor dispatch: {}", if on { "on" } else { "of f" })"#,
        r#"println!("accessor dispatch: {}", if on { "on" } else { "off" }) ; x"#,
        r#"println!("accessor dispatch: {}", ifon { "on" } else { "off" })"#,
    ] {
        assert_ne!(normalize_ws(entry), normalize_ws(changed), "a real change must still differ: {changed}");
    }
}

/// restact#478: clap must never print by itself (its `.exit()`, `.print()`, `parse()` and
/// `get_matches` write from inside clap, where this scanner cannot see them). `cli.rs` renders
/// explicitly. Fails while `host/src/cli.rs` does not exist.
fn cli_478_cli_rs_never_lets_clap_print_or_exit() {
    let path = host_dir().join("src").join("cli.rs");
    let src =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("host/src/cli.rs must exist (restact#478): {e}"));
    // The try_ forms return the error instead of printing or exiting; drop them before matching.
    let code = blank_comments_and_literals(&src)
        .replace("try_parse_from(", "")
        .replace("try_get_matches_from(", "")
        .replace("try_get_matches(", "")
        .replace("try_update_from(", "");
    for banned in [
        ".exit()",
        ".print()",
        "::parse()",
        "get_matches(",
        "parse_from(",
        "get_matches_from(",
        "update_from(",
        "print_help(",
        "print_long_help(",
        "get_matches_mut(",
    ] {
        assert!(!code.contains(banned), "host/src/cli.rs must not contain {banned}");
    }
}

#[test]
fn adr0100_b6_c7b_print_allowlist_batch_01() {
    batch!(
        b6c7b_no_stderr_print_outside_the_named_allowlist_anywhere_in_host_src,
        b6c7b_every_stderr_allowlist_entry_matches_exactly_one_site,
        b6c7b_no_stdout_print_outside_the_d3_residual_allowlist,
        b6c7b_every_stdout_residual_entry_matches_exactly_one_site,
    );
}

#[test]
fn adr0100_b6_c7b_print_allowlist_batch_02() {
    batch!(
        b6c7b_scanner_real_tree_excludes_test_files_and_scans_past_inline_test_modules,
        b6c7b_scanner_skips_inline_test_modules_by_brace_depth_and_keeps_code_below_them,
        b6c7b_scanner_ignores_comments_and_literals_and_sees_every_macro_spelling,
        b6c7b_scanner_skips_cfg_test_fns_and_impls_but_not_other_cfg_test_items,
    );
}

#[test]
fn adr0100_b6_c7b_print_allowlist_batch_03() {
    batch!(
        b6c7b_scanner_walks_back_over_whitespace_and_a_blanked_comment_before_double_colon,
        b6c7b_scanner_flags_a_bare_imported_handle_call_but_not_a_dotted_builder_or_field_read,
        b6c7b_scanner_flags_a_use_as_rename_of_a_print_macro_with_no_bang_following,
        b6c7b_production_print_sites_scans_a_tests_rs_named_file_not_declared_under_cfg_test,
    );
}

#[test]
fn adr0100_b6_c7b_print_allowlist_batch_04() {
    batch!(
        b6c7b_check_family_flags_a_duplicated_allowlisted_fragment_shared_by_two_sites,
        b6c7b_check_family_requires_the_entrys_own_file_not_just_a_matching_fragment,
        b6c7b_stdout_allowlist_matches_the_whole_call_so_a_new_argument_is_not_silently_accepted,
        cli_478_cli_rs_never_lets_clap_print_or_exit,
    );
}
