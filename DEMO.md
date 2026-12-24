# The forge loop, live

This is the human-runnable version of what the forge-loop demo section (`run_forge_loop_demo`) of `cli/scripts/mcp/m0-core.sh` asserts over MCP: an agent
is asked an aggregate question no tool answers, forges a small verb that reads the data it
needs, and answers — all inside one Claude Code session, talking to this repo's own host over
its own generated OpenAPI document. Every non-interactive command below is one that was actually
run against a live host while writing this file; nothing here is aspirational.

## Prerequisites

Build the host and the MCP bridge:

```sh
cargo build -p restactd -p restact
```

The host needs its JS runner wasm on `RESTACT_JS_RUNNER_WASM` so `text/javascript` verbs can
deploy (the agent's forged verb is one of these). Build it once — skip this step if
`examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm` already exists:

```sh
bash scripts/build-js-runner.sh   # one-time; needs cargo-component + wasm32-wasip2, network
```

Start the host on a scratch data dir, pointed at the sample OpenAPI base document for the library
(`openapi/examples/library.openapi.yaml`, ADR-0055 — see below):

```sh
RESTACT_SEED_DIRS=examples \
RESTACT_DATA_DIR=$(mktemp -d) \
RESTACT_JS_RUNNER_WASM=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm \
RESTACT_OPENAPI_SPEC=openapi/examples/library.openapi.yaml \
  target/debug/restactd &
```

Wait for it to answer, then seed the library (160 real books by 35 authors across 20 series,
plus the derived author/series objects — 215 records total; idempotent, safe to re-run):

```sh
curl -fsS http://127.0.0.1:8080/healthz
bash scripts/seed-demo.sh
```

## The advertised OpenAPI

This host generates and serves its own OpenAPI 3.1 document of its
LIVE surface, and advertises where to find it (ADR-0054):

```sh
curl -fsS http://127.0.0.1:8080/.well-known/restact | jq .service.openapi
# -> "/openapi.json"

curl -fsS http://127.0.0.1:8080/openapi.json | jq '.info."x-restact"'
# -> the x-restact extension block: version, features, defaultCapabilities,
#    acceptedSourceLanguages, objectBinding, ...
```

The host was also started with `RESTACT_OPENAPI_SPEC=openapi/examples/library.openapi.yaml` (ADR-0055):
an operator-authored BASE document describing the seeded book/author/series data plane with real field
schemas — something the generator has no way to produce on its own, since it only ever knows about
deployed verbs (the example verbs below are there because the host started with `RESTACT_SEED_DIRS` naming their bundles). `/openapi.json` merges that base with the live generated parts on every request:

```sh
curl -fsS http://127.0.0.1:8080/openapi.json | jq '.paths | keys'
# -> [
#      "/act",
#      "/act/counters/{id}:increment",
#      "/act/demo:other",
#      "/act/demo:run",
#      "/act/docs:renderHTML",
#      "/act/docs:renderPDF",
#      "/act/hello:greet",
#      "/act/library/author/{id}",     <- from the base document
#      "/act/library/book/{id}",       <- from the base document
#      "/act/library/series/{id}",     <- from the base document
#      "/act/whoami:me"
#    ]
```

The `library/*` collections come from the base file; every other path is a live deployed verb route,
generated exactly as ADR-0054 describes. `info."x-restact"` above is still ALWAYS the live service
config — never the base file's own claim — so the two can't drift apart. The base deliberately does
NOT document any aggregate verb: the forge loop below only works if the agent has to notice that gap
and forge the answer itself.

The bridge's `openapi::resolve` chain (env override → discovery-advertised `service.openapi` →
conventional `<base>/openapi.json`/`.yaml` probe → none) means no `RESTACT_MCP_OPENAPI` wiring is
needed here at all — a bridge pointed at this host with no configuration discovers this exact
document on its own and enriches `tools/list` schemas from it wherever it describes a route.

## Install the plugin

No `v*` release of `restact` exists yet on this checkout, so the bootstrap script's
pinned-release download path has nothing to fetch, and its `cargo install --git` fallback would
build from the default branch rather than this one. Point the bootstrap straight at the binary
you just built — the same short-circuit `scripts/plugins-e2e.sh` uses — **before** launching
Claude Code:

```sh
# run this INSIDE the restact checkout — the value must be the ABSOLUTE path to
# the binary built above, and it must hold even if you launch Claude Code from
# some other directory:
export RESTACT_MCP_BOOTSTRAP_BIN="$(pwd)/target/debug/restact"
ls -l "$RESTACT_MCP_BOOTSTRAP_BIN"   # sanity: must exist and be executable
```

If the variable points at a path that doesn't exist (the classic mistake: exporting
`$PWD/...` from a different directory), the MCP server fails to start and Claude Code
reports `MCP error -32000: Connection closed` / "Failed to reconnect" — the real
diagnostic (`RESTACT_MCP_BOOTSTRAP_BIN=... is not an executable file`, plus a hint) is in
the MCP log under `~/.cache/claude-cli-nodejs/<project>/mcp-logs-plugin-restact-client-restact/`.

Then, in Claude Code:

1. `/plugin marketplace add <path-to-this-checkout>`
2. Install the `restact-client` plugin.
3. Approve the `restact` MCP server when prompted (project-scoped MCP servers require one-time
   approval).
4. `/mcp` — confirm the `restact` server is connected and lists its tools.

## The forge loop

Ask something the host's current verb catalog cannot answer in one call, e.g.:

> How many pages is the Dune series in total?

or:

> Which author has the most pages in the library?

Watch for four observable beats:

1. **No matching tool.** The agent lists tools and finds nothing named for this — the catalog
   only has per-book/author/series resources and CRUD-shaped verbs, no aggregate.
2. **The agent forges a verb.** It writes a small JavaScript **function** verb — reads only
   (`obj.get`/`obj.getAt`/`obj.shapeAt`, no other capability, since a function may not have
   side effects) — and deploys it via `deploy_verb`, e.g. as `library:totalSeriesPages` or
   `library:mostPagesAuthor`.
3. **The palette hot-reloads.** The bridge fires `notifications/tools/list_changed` on the same
   session; the new tool appears without the agent re-asking.
4. **One call answers.** A single `tools/call` returns the answer directly — no chatty
   per-book round-trips.

**If the palette doesn't hot-reload** (a client that doesn't act on `list_changed` promptly): run
`/mcp` and reconnect the `restact` server, then retry the call. This is a known client-side
fallback, not a bridge gap — the bridge emitted the notification either way.

## Scripted equivalent

Everything above, asserted end to end with no human in the loop, is the `run_forge_loop_demo` section of `cli/scripts/mcp/m0-core.sh` — a
black-box section with its own small inlined seed, deliberately independent of the
book corpus above. The suite has no single-section switch, so this runs all of `m0-core.sh`:

```sh
bash cli/scripts/mcp/m0-core.sh
```

## Cleanup

```sh
kill %1   # the backgrounded restactd started above
```
