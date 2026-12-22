//! Thin binary entry point for the stock `restactd` server.
//!
//! All host logic lives in the `restactd` library so it can be EMBEDDED
//! (ADR-0052 Phase 3): a downstream crate (e.g. an ActivityPub federation engine)
//! depends on `restactd`, builds a [`restactd::HostBuilder`] with its own
//! native verbs + custom routes, and calls [`restactd::run`]. This binary is
//! exactly that, with the stock extension set ([`restactd::run_default`]), behind the
//! argument parser in [`restactd::cli`].

fn main() -> anyhow::Result<std::process::ExitCode> {
    // First thing, before the CLI parses anything: a descriptor the supervisor handed this process must not reach
    // a worker, the compile child or the boot probe child (ADR-0177).
    #[cfg(unix)]
    if let Err(e) = restact_cwasm::inherited_fds::mark_inherited_fds_cloexec() {
        eprintln!("fatal: {e}");
        return Ok(std::process::ExitCode::from(1));
    }
    restactd::cli::main()
}
