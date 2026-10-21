//! Thin binary entry point for the stock `restactd` server.
//!
//! All host logic lives in the `restactd` library so it can be EMBEDDED
//! (ADR-0052 Phase 3): a downstream crate (e.g. an ActivityPub federation engine)
//! depends on `restactd`, builds a [`restactd::HostBuilder`] with its own
//! native verbs + custom routes, and calls [`restactd::run`]. This binary is
//! exactly that, with the stock extension set ([`restactd::run_default`]), behind the
//! argument parser in [`restactd::cli`].

fn main() -> anyhow::Result<std::process::ExitCode> {
    restactd::cli::main()
}
