//! Command line for the stock `restactd` binary (restact#478).
//!
//! Server settings come only from `RESTACT_*` environment variables, never argv, so the
//! process-isolation worker (re-exec'd with no arguments) sees the same configuration as its
//! parent. argv carries one-shot flags only. clap never prints or exits by itself: the
//! rendering is explicit here so the ADR-0100 print allowlist can see every site.

use clap::{Parser, Subcommand};

mod audit;
mod checkpoint;
mod duration;
mod healthcheck;
mod identity_key;
mod reown;
mod restore;
mod subject;
mod token;

/// The build line printed by `--version` and as the first stdout line of a serving host.
#[doc(hidden)]
pub const VERSION_LINE: &str = concat!("restactd ", env!("RESTACTD_BUILD_INFO"));

const BUILD_INFO: &str = env!("RESTACTD_BUILD_INFO");

/// The version alone: the release version, or `dev`.
pub(crate) fn version() -> &'static str {
    BUILD_INFO.split(' ').next().unwrap_or_default()
}

fn build_part(prefix: &str) -> Option<&'static str> {
    BUILD_INFO.split(' ').find_map(|t| t.strip_prefix(prefix))
}

/// The build information as one boot event (ADR-0124 D2). The `target=` part is the field `triple`,
/// because `target` names an event's log target. An unstamped build has no runner hashes, so no fields for them.
pub(crate) fn log_build_info() {
    tracing::info!(
        target: crate::telemetry::facade::TARGET_BOOT,
        version = version(),
        commit = build_part("commit="),
        triple = build_part("target="),
        profile = build_part("profile="),
        features = build_part("features="),
        js_runner = build_part("js-runner="),
        py_runner = build_part("py-runner="),
        "build: {BUILD_INFO}"
    );
}

/// restactd serves the REST:ACT API.
#[derive(Parser)]
#[command(
    name = "restactd",
    bin_name = "restactd",
    version = env!("RESTACTD_BUILD_INFO"),
    about = "restactd serves the REST:ACT API.",
    override_usage = "restactd [OPTIONS] [COMMAND]",
    help_template = "{about}\n\n{usage-heading} {usage}\n\nWith no arguments, restactd starts the server. Server settings come only\nfrom RESTACT_* environment variables; see docs/configuration.md. The\ncommands below read the same variables and do not start a server.\n\n{all-args}"
)]
#[command(disable_version_flag = true)]
struct Cli {
    /// Print the version and build information
    #[arg(short = 'V', long, action = clap::ArgAction::Version)]
    version: (),
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Probe the running host's /healthz (or /readyz) on the RESTACT_PROBE_BIND address when set, else RESTACT_BIND
    ///
    /// Silent and exit 0 on a 200; exit 1 with one line on stderr otherwise; exit 2 when
    /// RESTACT_BIND or an option is unusable. An unspecified bind address is probed on loopback; any
    /// other address is probed as given.
    Healthcheck {
        /// Probe /readyz instead of /healthz
        #[arg(long)]
        ready: bool,
        /// Give up after this long: a whole number and s, m, h or d (default 3s)
        #[arg(long, value_name = "D", allow_hyphen_values = true)]
        timeout: Option<String>,
    },
    /// Write a verified snapshot of the filesystem store
    ///
    /// With the data directory free the command copies the store itself. With a server running it
    /// asks that server (POST /admin/checkpoint on the loopback form of RESTACT_BIND), so
    /// RESTACT_ADMIN_CHECKPOINT and, under auth, a bearer apply. The snapshot path is printed alone
    /// on stdout. Exit codes: 0 done; 1 failed; 2 usage or configuration; 3 not available
    /// (PostgreSQL, no endpoint, no file locks); 4 the server refused the bearer; 5 transport: a
    /// server holds the directory but nothing answers, or --timeout passed before it replied (the
    /// server still finishes the snapshot and announces it on @host/checkpoint); 6 busy: another
    /// restactd command holds the directory, a server that is not yet or no longer serving does,
    /// or the server answered 409 because a reset or another checkpoint is running.
    Checkpoint {
        /// Write the snapshot to DIR, which must not exist (default: the checkpoint directory)
        #[arg(long, value_name = "DIR")]
        out: Option<std::path::PathBuf>,
        /// Read one bearer token line from stdin for the live request
        #[arg(long)]
        token_stdin: bool,
        /// Bound the live request: a whole number and s, m, h or d (default 15m)
        #[arg(long, value_name = "D", allow_hyphen_values = true)]
        timeout: Option<String>,
        /// Print {"snapshot": PATH, "mode": "live"|"offline", "durationMs": N}
        #[arg(long)]
        json: bool,
    },
    /// Replace a stopped host's store with a snapshot
    ///
    /// The snapshot is verified before anything is replaced. The previous artifacts are moved to
    /// pre-restore-TIME in the data directory, whose path is printed alone on stdout; restoring
    /// from that path undoes the restore. Exit 6 while a server or another command holds the
    /// directory.
    Restore {
        /// The snapshot directory to restore
        #[arg(long, value_name = "DIR")]
        from: std::path::PathBuf,
        /// Print {"restored": PATH, "previous": PATH}
        #[arg(long)]
        json: bool,
    },
    /// Move the verbs and objects one subject owns, under a path, to another subject
    ///
    /// The offline door to POST /admin/reown, through the same engine, needing no
    /// server and no bearer. On a filesystem store a real move holds the data directory (exit 6
    /// while a server or another command holds it); a dry run reads without the lock. On
    /// PostgreSQL it runs beside live servers as one more node and notifies them. It reads
    /// RESTACT_DATA_DIR or RESTACT_DATABASE_URL, never an authentication setting. Secrets never
    /// move: the done line counts those the subject owns under the path. Stdout has one line per
    /// item and a done line. Exit codes: 0 done (including a dry run and a run that matched nothing); 1 could not
    /// complete; 2 usage or configuration; 3 the filesystem cannot lock; 6 busy.
    Reown {
        /// The subject that owns what moves
        #[arg(long, value_name = "SUBJECT")]
        from: String,
        /// The subject that owns it afterwards
        #[arg(long, value_name = "SUBJECT")]
        to: String,
        /// The object path to move, and the verbs anchored at it
        #[arg(long, value_name = "PATH")]
        path: String,
        /// Include everything under the path
        #[arg(long)]
        subtree: bool,
        /// Report what would move and change nothing
        #[arg(long)]
        dry_run: bool,
        /// Do not ask first (required off a terminal)
        #[arg(long)]
        yes: bool,
        /// Print the HTTP 200 body on one line instead of item lines
        #[arg(long)]
        json: bool,
    },
    /// Refuse a subject on this host, allow it again, or list who is refused
    Subject {
        #[command(subcommand)]
        command: SubjectCmd,
    },
    /// Audits
    Audit {
        #[command(subcommand)]
        command: AuditCmd,
    },
    /// Identity key commands
    IdentityKey {
        #[command(subcommand)]
        command: IdentityKeyCmd,
    },
    /// Token commands
    Token {
        #[command(subcommand)]
        command: TokenCmd,
    },
}

#[derive(Subcommand)]
enum SubjectCmd {
    /// Refuse a subject, whatever credential or stored grant names it
    ///
    /// Stores the name with the time and an optional note, and prints how many schedules, subscriptions, lifecycle
    /// hooks and runs_as=owner verbs it owns. Each server applies the change when it next reads the list. It needs
    /// the store and no running server: it reads RESTACT_DATA_DIR or RESTACT_DATABASE_URL as the server does, and on
    /// a filesystem store runs as the system user that owns the store. Exit codes, for every subject command: 0 done;
    /// 1 the store or database failed, or the list is damaged; 2 a bad name, a full list, an in-memory host, a
    /// directory that is not a store root, a database without the table, or another system user; 6 busy, another
    /// `restactd subject` command held the list.
    Refuse {
        /// The subject, compared byte by byte; write `--` before one that starts with `-`
        name: String,
        /// One line of at most 500 characters; replaces the stored note
        #[arg(long, value_name = "TEXT", allow_hyphen_values = true)]
        note: Option<String>,
    },
    /// Take a subject off the list
    Allow {
        /// The subject, as it was refused
        name: String,
    },
    /// Print one line per refused subject: the name, the time and the note, tab-separated
    List,
}

#[derive(Subcommand)]
enum AuditCmd {
    /// List what the ancestor-claim guard would leave in place in the store
    ///
    /// Read-only: it opens the store without a lock and starts no listener, so it runs beside a
    /// live server. It reads RESTACT_DATA_DIR (or RESTACT_DATABASE_URL on a PostgreSQL build) and
    /// RESTACT_ADMIN_REOWN. It prints ancestry-audit: lines on stdout (claimed ancestors,
    /// same-level pattern pairs whose winner changed, orphan definitions) and ends with a done
    /// line. Exit codes: 0 no findings; 3 findings; 1 the audit could not complete, including a
    /// data directory that holds an interrupted restore; 2 usage, or a data directory that is not
    /// a store root.
    Ancestry,
}

#[derive(Subcommand)]
enum IdentityKeyCmd {
    /// Create the store's identity key, the secret behind pairwise caller identities
    ///
    /// Run it with the server stopped: a filesystem store takes the data directory lock, and on
    /// PostgreSQL stop every node first. It never prints the key. Exit codes: 0 created or replaced;
    /// 1 refused, a key id is recorded but the key is gone (restore it, or pass --replace); 2 usage,
    /// or an in-memory host; 3 a key is already present and nothing changed; 6 busy, a server holds
    /// the data directory.
    Create {
        /// Write a new key whatever is there; every identifier verbs have stored changes
        #[arg(long)]
        replace: bool,
    },
    /// Switch the identity mode the store's data is read under, pairwise or real
    ///
    /// A host whose RESTACT_IDENTITY_DISCLOSE_REAL disagrees with the recorded mode refuses to start;
    /// this changes the record. Every identifier verbs read changes with it. Run it with the server
    /// stopped: a filesystem store takes the data directory lock, and on PostgreSQL stop every node
    /// first. It never prints the key. Exit codes: 0 switched; 1 refused, pairwise needs a key (run
    /// `identity-key create` first); 2 usage, or an in-memory host; 3 the store is already that mode
    /// and nothing changed; 6 busy, a server holds the data directory.
    Mode {
        /// pairwise gives verbs per-owner identifiers (needs a key); real gives them the real identity
        #[arg(value_enum)]
        mode: ModeArg,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum ModeArg {
    Pairwise,
    Real,
}

#[derive(Subcommand)]
enum TokenCmd {
    /// Print an HS256 bearer token signed with RESTACT_JWT_SECRET
    ///
    /// The secret comes from the environment, never from an argument. The token is printed
    /// alone on stdout.
    Mint {
        /// The token's subject
        #[arg(long, value_name = "S")]
        sub: Option<String>,
        /// A role to grant; repeatable
        #[arg(long = "role", value_name = "R")]
        roles: Vec<String>,
        /// A group to put the subject in; repeatable
        #[arg(long = "group", value_name = "G")]
        groups: Vec<String>,
        /// A scope to grant; repeatable
        #[arg(long = "scope", value_name = "S")]
        scopes: Vec<String>,
        /// An extra claim, K=V, readable as claim:K=V in a policy; repeatable
        #[arg(long = "claim", value_name = "K=V")]
        claims: Vec<String>,
        /// Token lifetime: a whole number and s, m, h or d; default 1h, longest 30d or RESTACT_JWT_MAX_TTL_SECS if shorter (default 7d)
        #[arg(long, value_name = "D", allow_hyphen_values = true)]
        ttl: Option<String>,
        /// Print {"token": ..., "expiresAt": UNIX_SECONDS} instead of the bare token
        #[arg(long)]
        json: bool,
    },
}

/// The address to probe: `RESTACT_PROBE_BIND` when it names one, else `RESTACT_BIND`. The probe
/// listener sits outside the connection cap, so a full main listener cannot fail the check.
fn healthcheck_target() -> (&'static str, String) {
    match std::env::var("RESTACT_PROBE_BIND") {
        Ok(v) if !v.trim().is_empty() && v.trim() != "off" => ("RESTACT_PROBE_BIND", v.trim().to_string()),
        _ => ("RESTACT_BIND", crate::bind_setting()),
    }
}

/// Run `healthcheck`. Prints only on failure.
fn run_healthcheck(ready: bool, timeout: Option<String>) -> std::process::ExitCode {
    let result = match timeout.as_deref().map(|t| duration::parse("--timeout", t)).transpose() {
        Ok(t) => {
            let (var, bind) = healthcheck_target();
            healthcheck::run(var, &bind, ready, t.unwrap_or(std::time::Duration::from_secs(3)))
        }
        Err(msg) => Err(healthcheck::Failure { code: 2, msg }),
    };
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(f) => {
            let msg = f.msg;
            eprintln!("restactd healthcheck: {msg}");
            std::process::ExitCode::from(f.code)
        }
    }
}

/// Run `checkpoint`: the snapshot path (or the JSON object) alone on stdout, a refusal as one
/// stderr line.
fn run_checkpoint(args: checkpoint::Args, json: bool) -> std::process::ExitCode {
    match checkpoint::run(args) {
        Ok(d) if json => {
            let checkpoint_json = serde_json::json!({
                "snapshot": d.snapshot.display().to_string(),
                "mode": d.mode,
                "durationMs": d.duration_ms as u64,
            });
            println!("{checkpoint_json}");
            std::process::ExitCode::SUCCESS
        }
        Ok(d) => {
            let snapshot = d.snapshot.display().to_string();
            println!("{snapshot}");
            std::process::ExitCode::SUCCESS
        }
        Err(f) => {
            let msg = crate::datadir_lock::one_line(&f.msg);
            eprintln!("restactd checkpoint: {msg}");
            std::process::ExitCode::from(f.code)
        }
    }
}

/// Run `restore`: the previous state's path (or the JSON object) alone on stdout.
fn run_restore(args: restore::Args, json: bool) -> std::process::ExitCode {
    match restore::run(args) {
        Ok(d) if json => {
            let restore_json = serde_json::json!({
                "restored": d.from.display().to_string(),
                "previous": d.previous.display().to_string(),
            });
            println!("{restore_json}");
            std::process::ExitCode::SUCCESS
        }
        Ok(d) => {
            let previous = d.previous.display().to_string();
            println!("{previous}");
            std::process::ExitCode::SUCCESS
        }
        Err(f) => {
            let msg = crate::datadir_lock::one_line(&f.msg);
            eprintln!("restactd restore: {msg}");
            std::process::ExitCode::from(f.code)
        }
    }
}

/// Run `audit ancestry`: the lines on stdout, a refusal as one stderr line.
fn run_audit_ancestry() -> std::process::ExitCode {
    match audit::run() {
        Ok(d) => std::process::ExitCode::from(if d.findings { 3 } else { 0 }),
        Err(f) => {
            let msg = crate::datadir_lock::one_line(&f.msg);
            eprintln!("restactd audit: {msg}");
            std::process::ExitCode::from(f.code)
        }
    }
}

/// The one stderr line every `identity-key` subcommand ends with; it never carries key bytes.
fn identity_key_exit(code: u8, msg: &str) -> std::process::ExitCode {
    eprintln!("restactd identity-key: {msg}");
    std::process::ExitCode::from(code)
}

/// Run `identity-key create`: one stderr line, never the key.
fn run_identity_key_create(replace: bool) -> std::process::ExitCode {
    let (code, msg) = match identity_key::run(replace) {
        Ok(identity_key::Done::Created) => (0, "created the identity key".to_string()),
        Ok(identity_key::Done::Replaced) => {
            (0, "replaced the identity key; every identifier verbs have stored has changed".to_string())
        }
        Ok(identity_key::Done::Present) => (3, "an identity key is already present; nothing changed".to_string()),
        Err(f) => (f.code, crate::datadir_lock::one_line(&f.msg)),
    };
    identity_key_exit(code, &msg)
}

/// Run `identity-key mode`: one stderr line, never the key.
fn run_identity_key_mode(mode: ModeArg) -> std::process::ExitCode {
    let mode = match mode {
        ModeArg::Pairwise => crate::identity::IdentityMode::Pairwise,
        ModeArg::Real => crate::identity::IdentityMode::Real,
    };
    let name = mode.as_str();
    let (code, msg) = match identity_key::run_mode(mode) {
        Ok(identity_key::ModeDone::Switched) => {
            let setting = match mode {
                crate::identity::IdentityMode::Real => "RESTACT_IDENTITY_DISCLOSE_REAL=1",
                crate::identity::IdentityMode::Pairwise => "RESTACT_IDENTITY_DISCLOSE_REAL unset or 0",
            };
            (0, format!("switched the identity mode to {name}; every identifier verbs read has changed. Start the server with {setting}"))
        }
        Ok(identity_key::ModeDone::Already) => (3, format!("the identity mode is already {name}; nothing changed")),
        Err(f) => (f.code, crate::datadir_lock::one_line(&f.msg)),
    };
    identity_key_exit(code, &msg)
}

/// Run `token mint`: the token (or the JSON object) alone on stdout, a refusal as one stderr line.
fn run_token_mint(args: token::MintArgs, json: bool) -> std::process::ExitCode {
    match token::mint(args) {
        Ok(m) if json => {
            let json = serde_json::json!({ "token": m.token, "expiresAt": m.expires_at });
            println!("{json}");
            std::process::ExitCode::SUCCESS
        }
        Ok(m) => {
            let token = m.token;
            println!("{token}");
            std::process::ExitCode::SUCCESS
        }
        Err(msg) => {
            eprintln!("restactd token mint: {msg}");
            std::process::ExitCode::from(2)
        }
    }
}

/// Parse argv, then serve with the stock extension set. Help and version print on stdout and
/// exit 0; a usage error prints on stderr and exits 2. Nothing is read or started before the
/// parse succeeds. The `healthcheck`, `token`, `checkpoint`, `restore`, `reown`, `subject` and `audit` subcommands run to completion without starting
/// a server or starting its telemetry; the ones that open a store log to stderr only. clap stops at the first help or version flag, so `--version extra` prints the
/// version and exits 0 rather than reporting `extra` as a usage error.
#[doc(hidden)]
pub fn main() -> anyhow::Result<std::process::ExitCode> {
    match Cli::try_parse_from(std::env::args_os()) {
        Ok(Cli { command: None, .. }) => Ok(match crate::run_default() {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(e) => e.into(),
        }),
        Ok(Cli { command: Some(Cmd::Healthcheck { ready, timeout }), .. }) => Ok(run_healthcheck(ready, timeout)),
        Ok(Cli { command: Some(Cmd::Checkpoint { out, token_stdin, timeout, json }), .. }) => {
            reown::install_record_log();
            Ok(run_checkpoint(checkpoint::Args { out, token_stdin, timeout }, json))
        }
        Ok(Cli { command: Some(Cmd::Restore { from, json }), .. }) => {
            reown::install_record_log();
            Ok(run_restore(restore::Args { from }, json))
        }
        Ok(Cli { command: Some(Cmd::Reown { from, to, path, subtree, dry_run, yes, json }), .. }) => {
            Ok(reown::run(reown::Args { from, to, path, subtree, dry_run, yes, json }))
        }
        Ok(Cli { command: Some(Cmd::Subject { command }), .. }) => {
            reown::install_record_log();
            Ok(subject::run(command))
        }
        Ok(Cli { command: Some(Cmd::Audit { command: AuditCmd::Ancestry }), .. }) => Ok(run_audit_ancestry()),
        Ok(Cli { command: Some(Cmd::IdentityKey { command: IdentityKeyCmd::Create { replace } }), .. }) => {
            reown::install_record_log();
            Ok(run_identity_key_create(replace))
        }
        Ok(Cli { command: Some(Cmd::IdentityKey { command: IdentityKeyCmd::Mode { mode } }), .. }) => {
            reown::install_record_log();
            Ok(run_identity_key_mode(mode))
        }
        Ok(Cli {
            command: Some(Cmd::Token { command: TokenCmd::Mint { sub, roles, groups, scopes, claims, ttl, json } }),
            ..
        }) => Ok(run_token_mint(token::MintArgs { sub, roles, groups, scopes, claims, ttl }, json)),
        Err(e) => {
            if e.use_stderr() {
                eprint!("{}", e.render());
            } else {
                print!("{}", e.render());
            }
            Ok(std::process::ExitCode::from(u8::try_from(e.exit_code()).unwrap_or(2)))
        }
    }
}
