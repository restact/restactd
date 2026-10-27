//! `restactd audit ancestry` (restact#392, ADR-0118 D11, ADR-0124): the read-only ancestry audit.
//!
//! The command opens the store the way an isolation worker does (`build_worker_executor`:
//! `FsStore::open` or `pg::connect_worker`, which migrate nothing), takes no data-directory lock
//! and starts no listener, so it runs beside a live server. Before it opens a filesystem store it
//! checks the directory, so it never creates or stamps one. The result is the printable lines and
//! whether any finding counts, or a [`Failure`] for the caller to print.

use std::path::Path;

use super::checkpoint::{fail, is_store_root, shown};
use super::healthcheck::Failure;
use crate::datadir_lock::restore_marker_present;
use crate::store::{FORMAT_FILE, STORE_FORMAT};

/// A finished audit.
pub(super) struct Done {
    pub(super) lines: Vec<String>,
    pub(super) findings: bool,
    /// Lines for stderr: a refused `RESTACT_ADMIN_REOWN`.
    pub(super) warnings: Vec<String>,
}

/// The checks on a filesystem data directory, in ADR-0124 D1's order: the restore marker (exit 1),
/// then a store root this binary reads (exit 2).
fn check_fs_root(dir: &Path) -> Result<(), Failure> {
    let name = shown(dir);
    if restore_marker_present(dir) {
        return Err(fail(
            1,
            format!("{name} holds an interrupted restore (RESTORE-IN-PROGRESS.json); finish it with `restactd restore` before auditing"),
        ));
    }
    if !is_store_root(dir) {
        return Err(fail(2, format!("RESTACT_DATA_DIR {name} is not a store root: it is missing, empty or has no {FORMAT_FILE}")));
    }
    let stamp = std::fs::read_to_string(dir.join(FORMAT_FILE))
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok());
    if stamp.as_ref().and_then(|v| v.get("format")).and_then(|f| f.as_str()) != Some(STORE_FORMAT) {
        return Err(fail(2, format!("RESTACT_DATA_DIR {name} holds a {FORMAT_FILE} that does not name {STORE_FORMAT}, the format this binary reads")));
    }
    Ok(())
}

pub(super) fn run() -> Result<Done, Failure> {
    if crate::env_opt("RESTACT_DATABASE_URL").is_some() {
        if !cfg!(feature = "postgres") {
            return Err(fail(2, crate::NO_POSTGRES_MESSAGE));
        }
    } else {
        let Some(dir) = crate::env_opt("RESTACT_DATA_DIR") else {
            return Err(fail(2, "RESTACT_DATA_DIR is not set: an in-memory host has no store to audit"));
        };
        check_fs_root(Path::new(&dir))?;
    }
    let mut warnings = Vec::new();
    // The operator matchers, as the server reads them; a refused value leaves the exemption off.
    let raw = crate::env_opt("RESTACT_ADMIN_REOWN");
    let operators = match crate::policy::parse_reown_matchers(raw.as_deref(), true) {
        Ok(subs) => subs,
        Err(reason) => {
            if raw.as_deref().is_some_and(|r| !r.trim().is_empty()) {
                warnings.push(format!("warning: RESTACT_ADMIN_REOWN refused: {reason}; no owner is marked exempt"));
            }
            Vec::new()
        }
    };
    let exec = crate::build_worker_executor(None, None).map_err(|e| fail(1, format!("cannot open the store: {e}")))?;
    // Natives are part of the precedence audit (ADR-0118 D8).
    crate::configure_host().apply(&exec);
    let report = crate::ancestry_audit::audit(exec.store().as_ref(), exec.registry(), &operators)
        .map_err(|e| fail(1, format!("the audit could not read the store: {e}")))?;
    Ok(Done { findings: report.has_findings(), lines: report.lines(), warnings })
}
