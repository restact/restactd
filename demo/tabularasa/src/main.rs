//! tabularasa — a *generic* REST:ACT client that demonstrates **presentation verbs**
//! (ADR-0056). It embeds the REST:ACT host (`restact_host`) as a library and serves a
//! no-build single-page app at `/app` that knows **nothing** about the book library it
//! ends up showing: it discovers *view verbs* from `GET /.well-known/restact` and renders
//! whatever `application/vnd.restact.ui+json` documents they return, against a fixed
//! component catalog it implements (the trust boundary).
//!
//! The book data and its presentation/data verbs are seeded over the ordinary HTTP surface
//! (`scripts/seed-library.sh`), so the whole demo is standard REST:ACT — the binary itself
//! only mounts the SPA. Deploy a new view verb (or add a field to one) with a single
//! `POST /v1/modules` and the client shows it with no client change
//! (`scripts/tabularasa-demo.sh`).

mod ui;

use restact_host::HostBuilder;

/// Build the host extension set. Called UNCONDITIONALLY from `main` so the registrations are
/// identical in the parent server and in every isolation worker — the host rebuilds the
/// builder per process (ADR-0052). tabularasa adds only the SPA routes; the app talks to the
/// stock `/v1` data + verb planes for everything else.
fn build_host_builder() -> HostBuilder {
    HostBuilder::new()
        .register_route("GET", "/app", ui::handler())
        .register_route("GET", "/app/{*rest}", ui::handler())
}

fn main() -> anyhow::Result<()> {
    // Under process isolation every verb invocation re-execs this binary as a worker
    // (ADR-0019/0052); print the banner for the SERVER process only.
    if std::env::var_os("RESTACT_WORKER").is_none() {
        eprintln!(
            "tabularasa — REST:ACT presentation-verbs demo. Open http://127.0.0.1:8080/app \
             (seed first: scripts/seed-library.sh)."
        );
    }
    restact_host::run(build_host_builder())
}
