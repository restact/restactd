//! `restactd audit ancestry` (restact#392, ADR-0118 D11, ADR-0124): the read-only ancestry audit.
//!
//! The command opens the store the way an isolation worker does (`FsStore::open` or
//! `pg::connect_worker`, which migrate nothing) but through `build_audit_executor`: the in-process
//! coordinator whatever isolation the environment names, an in-memory page-token key, and no
//! directory created. It takes no data-directory lock and starts no listener, so it runs beside a
//! live server. A filesystem root is checked first, and a root missing `blobs/` or `state/` is
//! exit 2: the audit creates nothing. The server's own environment decides what the audit lists
//! (ADR-0118 D2's guard) and what bootstrap wrote, so it is run with that environment and
//! working directory. Lines go to stdout as they are produced; the result is whether any finding
//! counts, or a [`Failure`] for the caller to print.

use std::path::Path;

use super::checkpoint::fail;
use super::healthcheck::Failure;

/// A finished audit: whether any finding counts. The lines were written as they were produced.
pub(super) struct Done {
    pub(super) findings: bool,
}

/// Run the audit, writing its lines to stdout as they are produced. Every refusal comes before
/// the first line; warnings go to stderr first.
pub(super) fn run() -> Result<Done, Failure> {
    if crate::env_opt("RESTACT_DATABASE_URL").is_some() {
        if !cfg!(feature = "postgres") {
            return Err(fail(2, crate::NO_POSTGRES_MESSAGE));
        }
    } else {
        let Some(dir) = crate::env_opt("RESTACT_DATA_DIR") else {
            return Err(fail(2, "RESTACT_DATA_DIR is not set: an in-memory host has no store to audit"));
        };
        super::checkpoint::check_offline_root(Path::new(&dir), "auditing", "the audit")?;
    }
    // ADR-0118 D2's switch, from this process's own environment through the server's own parsing.
    super::reown::install_stderr_log();
    if crate::governed_creation_refused() {
        return Err(fail(2, "the server would refuse this environment"));
    }
    let (auth_configured, guard, binding) =
        crate::audit_guard_env().map_err(|e| fail(2, format!("the server would refuse this environment: {e}")))?;
    // The operator matchers, as the server reads them; a refused value leaves the exemption off.
    let raw = crate::env_opt("RESTACT_ADMIN_REOWN");
    let operators = match crate::policy::parse_reown_matchers(raw.as_deref(), auth_configured) {
        Ok(subs) => subs,
        Err(reason) => {
            if raw.as_deref().is_some_and(|r| !r.trim().is_empty()) {
                eprintln!("restactd audit: warning: RESTACT_ADMIN_REOWN refused: {reason}; no owner is marked exempt");
            }
            Vec::new()
        }
    };
    let exec = crate::build_audit_executor().map_err(|e| {
        // A store this binary does not recognise (a database never migrated) is a usage error,
        // like a directory that is not a store root.
        match e.downcast_ref::<std::io::Error>() {
            Some(io)
                if io.kind() == std::io::ErrorKind::InvalidInput
                    && crate::env_opt("RESTACT_DATABASE_URL").is_some() =>
            {
                fail(2, format!("RESTACT_DATABASE_URL is refused: {io}"))
            }
            Some(io)
                if io.kind() == std::io::ErrorKind::InvalidData && crate::env_opt("RESTACT_DATABASE_URL").is_some() =>
            {
                fail(2, format!("RESTACT_DATABASE_URL is not a restact database: {io}"))
            }
            _ => fail(1, format!("cannot open the store: {e}")),
        }
    })?;
    // An audit over an empty registry would report declarations as absent, so a failed deployment list ends it.
    if exec.restore_refusal().is_some() {
        return Err(fail(1, "the audit could not read the store: the deployments could not be listed".to_string()));
    }
    // Natives are part of the precedence audit (ADR-0118 D8).
    crate::configure_host().apply(&exec);
    // What this host's startup seeding would write: the plan the server makes from the same variable, never applied
    // (ADR-0193 D7). A plan error is the one the server would refuse to boot on.
    // A malformed rule variable is a configuration error (2), unlike a plan the server would refuse (1).
    crate::management::parse_max_route_bytes(std::env::var_os("RESTACT_MAX_ROUTE_BYTES").as_deref())
        .map_err(|e| fail(2, e))?;
    let seeds = crate::seed::seeds_from_env(binding).map_err(|e| fail(1, e))?;
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());
    let summary =
        crate::ancestry_audit::audit(exec.store().as_ref(), exec.registry(), &operators, guard, &seeds, &mut out)
            .map_err(|e| fail(1, format!("the audit could not read the store: {e}")))?;
    std::io::Write::flush(&mut out).map_err(|e| fail(1, format!("cannot write the audit: {e}")))?;
    Ok(Done { findings: summary.has_findings() })
}
