# Scripts

Developer, build, and black-box test scripts. Run them from the **repository root**
(e.g. `./scripts/spike-smoke.sh`). Most start their own copy of the host on `:8080`, so stop any
running instance first (`pkill -f target/debug/restact-host`).

> **Toolchain note:** this machine has a broken `~/.cargo/bin/rustup` shim. The scripts work around it
> by putting the real toolchain bin on `PATH`; if you run `cargo` by hand, prefix with
> `PATH="$(dirname "$(rustup which cargo)"):$PATH"` or use `rustup run stable cargo …`.

## Setup & build

| Script | What it does |
|---|---|
| `bootstrap.sh` | Idempotent dev setup: installs the Rust toolchain + `wasm32-wasip2` target, `cargo-component`, and the RFC tooling. Run once. |
| `build-as-examples.sh` | Compiles the AssemblyScript example verbs (`site/examples/*.ts`) to core wasm with `npx assemblyscript` → `examples/as-build/` (gitignored). Same sources the playground compiles in-browser and the host bootstraps. Needs Node. |
| `render-draft.sh` | Renders the Internet-Draft (`spec/…-00.md` → `.xml` → `.txt` + `.html`) via `kramdown-rfc` and `xml2rfc`. Output is gitignored. |

## Tests (black-box, exit non-zero on failure)

| Script | Covers |
|---|---|
| `spike-smoke.sh` | The security spine end-to-end (~77 assertions): invocation, limits, routing/taxonomy, the upload allow-list, composition, auth, idempotency, async ops, discovery/OPTIONS, and the declared data-properties. |
| `conformance-test.sh` | The full black-box [conformance suite](../conformance/) (47 checks) run against **both** the in-process and process-isolation backends. |
| `auth-test.sh` | Authentication + authorization: HS256 bearer tokens, MOO `public`/`owner` policy, runs-as-caller ([ADR-0017](../spec/decisions/0017-auth-depth-reference-host.md)). |
| `persistence-test.sh` | Durable content-addressed store: an uploaded verb + its module survive a host restart ([ADR-0016](../spec/decisions/0016-persistence-content-addressed-store.md)). |
| `quota-test.sh` | Per-tenant invocation/compute quotas, fail-closed ([ADR-0016](../spec/decisions/0016-persistence-content-addressed-store.md)). |
| `isolation-test.sh` | The per-request process-isolation backend (`RESTACT_ISOLATION=process`, [ADR-0019](../spec/decisions/0019-process-isolation-backend.md)). |
| `bench-invoke.sh` | Informational micro-benchmark of the invocation hot path (ApacheBench). **Not** pass/fail. |

The conformance suite is the executable definition of "compliant"; the others target the reference
host specifically. Extend `spike-smoke.sh` (fast, local) and the conformance suite whenever observable
behavior changes — both must stay green on both executor backends.
