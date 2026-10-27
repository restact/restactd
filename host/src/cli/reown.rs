//! `restactd reown` (restact#392, ADR-0131): the offline door to ADR-0111's ownership move.
//!
//! The engine is [`crate::reown`], the same one `POST /admin/reown` runs. This module owns what
//! only the command has: the arguments, the store target and its checks, the data-directory lock
//! (or the PostgreSQL connection and its schema check), the confirmation prompt and the printing.
//! It builds no executor and no WebAssembly engine, runs no verb, fires no hook and publishes no
//! event.
//!
//! The order, each step before everything after it: the values (exit 2), the confirmation rule
//! (exit 2), the secrets mount (exit 2), the store target, the restore marker (exit 1), the store
//! root (exit 2), then the lock (a real move) or the connection, and the run.

use std::io::{IsTerminal, Write};
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

use super::checkpoint::{data_dir, fail, is_store_root, shown};
use super::healthcheck::Failure;
use crate::coordinator::{Coordinator, InProcessCoordinator};
use crate::datadir_lock::{acquire_offline, one_line, restore_marker_present, FlockProbe, OfflineRefusal};
use crate::egress::escape_field;
use crate::executors::ReownVerbOutcome;
use crate::reown::{self, Env, Item, MoveVerb, Progress, RecordMove, ReownRequest};
use crate::store::{FsStore, Store, FORMAT_FILE, STORE_FORMAT};
use crate::wasm_exec::DeployError;

/// The actor the audit line and the provenance stamp name (ADR-0131 D6).
const ACTOR: &str = "restactd:reown";

pub(super) struct Args {
    pub(super) from: String,
    pub(super) to: String,
    pub(super) path: String,
    pub(super) subtree: bool,
    pub(super) dry_run: bool,
    pub(super) yes: bool,
    pub(super) json: bool,
    pub(super) no_secrets: bool,
}

/// Every `restactd reown: ` line on stderr: a note, a refusal or a failure.
fn note(msg: &str) {
    eprintln!("restactd reown: {msg}");
}

/// One stdout line, flushed as it is written. A closed or full stdout is an error the run stops on
/// (exit 1), never a panic.
fn out_line(l: &str) -> Result<(), String> {
    let mut o = std::io::stdout().lock();
    writeln!(o, "{l}").and_then(|()| o.flush()).map_err(|e| format!("cannot write to stdout, so the run stopped: {e}"))
}

/// The verb mover without a registry: the record change through the engine, then the peers are
/// told on PostgreSQL (a no-op in process). The blob is dropped.
struct StoreVerbs<'a> {
    store: &'a dyn Store,
    coordinator: &'a dyn Coordinator,
}

impl MoveVerb for StoreVerbs<'_> {
    fn move_verb(&self, route: &str, from: &str, to: &str) -> Option<Result<ReownVerbOutcome, DeployError>> {
        match reown::reown_verb_record(self.store, route, from, to) {
            RecordMove::NotSelected => None,
            RecordMove::Refused(e) => Some(Err(e)),
            RecordMove::Uncertain(e) => {
                self.coordinator.notify_registry_change(route);
                Some(Err(e))
            }
            RecordMove::Moved { outcome, .. } => {
                self.coordinator.notify_registry_change(route);
                Some(Ok(outcome))
            }
        }
    }
}

/// ADR-0131 D5: the mount in effect. `None` means `--no-secrets` declared none.
fn secrets_mount(no_secrets: bool) -> Result<Option<String>, Failure> {
    let url = crate::env_opt("RESTACT_SECRETS_URL");
    let mount = crate::env_opt("RESTACT_SECRETS_MOUNT");
    if no_secrets {
        let set: Vec<&str> = [("RESTACT_SECRETS_URL", &url), ("RESTACT_SECRETS_MOUNT", &mount)]
            .iter()
            .filter(|(_, v)| v.is_some())
            .map(|(k, _)| *k)
            .collect();
        if !set.is_empty() {
            return Err(fail(
                2,
                format!("--no-secrets declares that the server runs without a secrets mount, but {} is set", set.join(" and ")),
            ));
        }
        note("--no-secrets declared that the server runs without a secrets mount; no secret slot is skipped");
        return Ok(None);
    }
    match crate::secrets::mount_pattern_for_command(url.as_deref(), mount.as_deref()) {
        Err(e) => Err(fail(2, e)),
        Ok(None) => Err(fail(
            2,
            "no secrets mount is configured; set RESTACT_SECRETS_URL and RESTACT_SECRETS_MOUNT as the server has them, or pass --no-secrets if the server runs without one",
        )),
        Ok(Some(m)) => {
            note(&format!("secrets mount in effect: {}", escape_field(&m)));
            Ok(Some(m))
        }
    }
}

/// The checks on a filesystem data directory (D3 steps 2 and 3).
fn check_fs_root(dir: &Path) -> Result<(), Failure> {
    let name = shown(dir);
    if restore_marker_present(dir) {
        return Err(fail(
            1,
            format!("{name} holds an interrupted restore (RESTORE-IN-PROGRESS.json); finish it with `restactd restore` before running reown"),
        ));
    }
    if !is_store_root(dir) {
        return Err(fail(2, format!("RESTACT_DATA_DIR {name} is not a store root: it is missing, empty or has no {FORMAT_FILE}")));
    }
    let stamp = std::fs::read_to_string(dir.join(FORMAT_FILE)).ok().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok());
    if stamp.as_ref().and_then(|v| v.get("format")).and_then(|f| f.as_str()) != Some(STORE_FORMAT) {
        return Err(fail(2, format!("RESTACT_DATA_DIR {name} holds a {FORMAT_FILE} that does not name {STORE_FORMAT}, the format this binary reads")));
    }
    // A server created these when it first opened the store; a dry run only reads (D3), and
    // opening the store would create them.
    for sub in ["blobs", "state"] {
        if !dir.join(sub).is_dir() {
            return Err(fail(2, format!("RESTACT_DATA_DIR {name} has no {sub}/ directory, so it is not a complete store; reown creates nothing")));
        }
    }
    Ok(())
}

/// What the store step hands the run: the backends, and whatever must outlive it.
struct Opened {
    store: Arc<dyn Store>,
    coordinator: Arc<dyn Coordinator>,
    _lock: Option<crate::datadir_lock::DataDirLock>,
}

fn open_store(dry_run: bool) -> Result<Opened, Failure> {
    if crate::env_opt("RESTACT_DATABASE_URL").is_some() {
        return open_pg();
    }
    let dir = data_dir("reown", false)?;
    check_fs_root(&dir)?;
    // A dry run only reads, so it takes no lock and runs beside a live server (D3).
    let lock = if dry_run {
        None
    } else {
        let lock = match acquire_offline(&dir, "reown", &FlockProbe) {
            Ok(l) => l,
            Err(e) => {
                let hint = match &e {
                    OfflineRefusal::Busy { holder: Some(h), .. } if h == "server" => {
                        "; the move can go through the running server with `restact admin reown`"
                    }
                    _ => "",
                };
                return Err(fail(e.exit_code() as u8, format!("{e}{hint}")));
            }
        };
        // A restore may have started between the first check and the lock.
        if restore_marker_present(&dir) {
            return Err(fail(1, format!("{} holds an interrupted restore; finish it with `restactd restore`", shown(&dir))));
        }
        Some(lock)
    };
    let store: Arc<dyn Store> = Arc::new(
        FsStore::open(&dir).map_err(|e| fail(1, format!("cannot open the store at {}: {}", shown(&dir), one_line(&e.to_string()))))?,
    );
    let coordinator: Arc<dyn Coordinator> = Arc::new(InProcessCoordinator::new(store.clone()));
    Ok(Opened { store, coordinator, _lock: lock })
}

#[cfg(feature = "postgres")]
fn open_pg() -> Result<Opened, Failure> {
    use crate::pg::ReownConnectError as E;
    let url = crate::env_opt("RESTACT_DATABASE_URL").unwrap_or_default();
    match crate::pg::connect_reown(&url) {
        Ok(b) => Ok(Opened { store: b.store, coordinator: b.coordinator, _lock: None }),
        Err(E::Config(m) | E::Schema(m)) => Err(fail(2, one_line(&m))),
        Err(E::Io(m)) => Err(fail(1, format!("cannot use the database: {}", one_line(&m)))),
    }
}

#[cfg(not(feature = "postgres"))]
fn open_pg() -> Result<Opened, Failure> {
    Err(fail(2, crate::NO_POSTGRES_MESSAGE))
}

/// Warnings the store and coordinator raise reach the operator on stderr, in the server's text
/// form; no exporter starts whatever `OTEL_*` says (D6).
fn install_stderr_log() {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    let _ = tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::new("warn"))
        .with(crate::telemetry::stderr_layer(false))
        .try_init();
}

fn confirmed(q: &str) -> bool {
    eprint!("Move {}? [y/N] ", q);
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).is_err() {
        return false;
    }
    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

fn item_line(i: &Item<'_>) -> String {
    match i {
        Item::Verb { route, outcome } => format!(
            "verb {} runs-as-cleared={} invoker-cleared={} paused={}",
            escape_field(route),
            outcome.runs_as_cleared,
            outcome.invoker_cleared,
            outcome.paused
        ),
        Item::Object { path } => format!("object {}", escape_field(path)),
    }
}

fn execute(args: &Args) -> Result<(), Failure> {
    let req = ReownRequest::new(&args.from, &args.to, &args.path, args.subtree, args.dry_run).map_err(|m| fail(2, m))?;
    let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    if !args.dry_run && !args.yes && !interactive {
        return Err(fail(
            2,
            format!(
                "refusing to move ownership from {} to {} without confirmation: pass --yes when stdin is not a terminal, or --dry-run to see the plan",
                escape_field(&args.from),
                escape_field(&args.to)
            ),
        ));
    }
    let mount = secrets_mount(args.no_secrets)?;
    let opened = open_store(args.dry_run)?;
    let verbs = StoreVerbs { store: opened.store.as_ref(), coordinator: opened.coordinator.as_ref() };
    let env = Env {
        store: opened.store.as_ref(),
        coordinator: opened.coordinator.as_ref(),
        verbs: &verbs,
        secrets_mount: mount.as_deref(),
        updated_by: ACTOR,
    };

    // A real move asks first, after selecting (the lock is held through the prompt).
    if !args.dry_run && !args.yes {
        let probe = ReownRequest::new(&args.from, &args.to, &args.path, args.subtree, true).map_err(|m| fail(2, m))?;
        let mut sel = Progress::default();
        reown::run(&env, &probe, &mut sel, &mut |_| Ok(())).map_err(|e| fail(1, e))?;
        if sel.verbs.len() as u64 + sel.objects > 0 {
            let q = format!(
                "{} verbs and {} objects that {} owns under {} to {}",
                sel.verbs.len(),
                sel.objects,
                escape_field(&args.from),
                escape_field(&args.path),
                escape_field(&args.to)
            );
            if !confirmed(&q) {
                return Err(fail(2, "not confirmed; nothing was moved"));
            }
        }
    }

    let mut prog = Progress::default();
    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let json = args.json;
        reown::run(&env, &req, &mut prog, &mut |i| {
            if json {
                Ok(())
            } else {
                out_line(&item_line(&i))
            }
        })
    }));
    let failure = match ran {
        Ok(Ok(())) => None,
        Ok(Err(e)) => Some(e),
        Err(_) => Some("the reown engine panicked".to_string()),
    };
    if !args.dry_run {
        tracing::warn!(target: crate::telemetry::facade::TARGET_MGMT, "{}", prog.audit_message(ACTOR, &req, failure.is_some()));
    }
    if let Some(e) = failure {
        return Err(fail(1, e));
    }
    if prog.verbs.is_empty() && prog.objects == 0 && prog.secret_slots == 0 {
        note(&format!(
            "nothing matched: no verb or object under {} is owned by {}",
            escape_field(&args.path),
            escape_field(&args.from)
        ));
    }
    if args.json {
        let body = prog.body(&req);
        out_line(&body.to_string()).map_err(|e| fail(1, e))?;
    } else {
        let l = format!(
            "done from={} to={} path={} subtree={} dry-run={} verbs={} objects={} secret-slots-skipped={}",
            escape_field(&args.from),
            escape_field(&args.to),
            escape_field(&args.path),
            args.subtree,
            args.dry_run,
            prog.verbs.len(),
            prog.objects,
            prog.secret_slots
        );
        out_line(&l).map_err(|e| fail(1, e))?;
    }
    Ok(())
}

pub(super) fn run(args: Args) -> ExitCode {
    install_stderr_log();
    match execute(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(f) => {
            let msg = one_line(&f.msg);
            note(&msg);
            ExitCode::from(f.code)
        }
    }
}
