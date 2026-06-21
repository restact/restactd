//! Thin binary entry point for the stock `restact-host` server.
//!
//! All host logic lives in the `restact_host` library so it can be EMBEDDED
//! (ADR-0052 Phase 3): a downstream crate (e.g. an ActivityPub federation engine)
//! depends on `restact-host`, builds a [`restact_host::HostBuilder`] with its own
//! native verbs + custom routes, and calls [`restact_host::run`]. This binary is
//! exactly that, with the stock extension set ([`restact_host::run_default`]).

fn main() -> anyhow::Result<()> {
    restact_host::run_default()
}
