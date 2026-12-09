# Scripts

Developer, build, and black-box test scripts. Run them from the **repository root**
(e.g. `./scripts/spike-smoke.sh`). Most start their own copy of the host on `:8080`.

### One port knob: `RESTACT_TEST_PORT`

Every suite (and `cli/scripts/mcp/m*.sh`) binds its host to `127.0.0.1:$RESTACT_TEST_PORT` (default
`8080`, so CI is unchanged) and curls the same port. Where something else owns `:8080` (e.g. the
k3d load balancer on the dev box), pick a free port: `RESTACT_TEST_PORT=9181 ./scripts/spike-smoke.sh`
(`RESTACT_CONFORMANCE_PORT` remains an alias for `conformance-test.sh`; seed/demo scripts default
their target URL to the same port). The shared helper is [`lib/test-host.sh`](lib/test-host.sh):

- `test_host_kill_port [port [comm-glob [signal]]]` stops **only** a `restactd*` process (command basename)
  listening on that port; anything else is reported and left alone. Suites never kill by binary
  path (it takes out every host on the machine, other sessions' included). A host under
  `RESTACT_ISOLATION=process` is non-dumpable, so lsof cannot see it: a suite kills the pid it
  started, and `test_host_adopt PID [port]` records it so this function stops it too. A hidden host
  with no registered pid is reported and left alone, never guessed at from its parentage.
  `test_host_kill_locked` stops one through `$RESTACT_DATA_DIR/locks/data-dir.lock`, only when
  `/proc/locks` shows the recorded pid holding that file's flock; that is what `make kill` falls back
  to; it prints a `note:` for every path that returns without signalling. The port is read with `ss`, else
  `/proc/net/tcp{,6}` (lsof cannot see a non-dumpable listener, and the CI runner image has no `ss`), and the
  lock's `/proc/locks` key comes from `findmnt`, else a flock probe beside the lock file.
  `test_host_lock_held PID LOCK [ROWS]` takes a rows file for synthetic `/proc/locks` input in a suite.
  `scripts/ci/lanes.sh` runs each entry in its own process group and, when the entry ends, kills
  any `restactd` left in that group.
- `test_host_preflight` exits **2** at once, naming the holder, when the port is held by something
  that is not a restactd, instead of the suite waiting out its healthz timeout against it.
- On macOS the helper defaults `RESTACT_WORKER_CONFINEMENT=off` (there is no Landlock; the isolation default `required` would refuse to start). An explicit value wins. The rule lives in `scripts/lib/confinement-default.sh`, which a script that must not source the whole helper (the release smoke) sources alone; `make check-confinement-default` fails a script that sets `RESTACT_ISOLATION=process` without one of the two.
- `postgres-test.sh` starts its throwaway PostgreSQL on host port `RESTACT_PG_TEST_PORT` (default 5433) when `RESTACT_DATABASE_URL` is unset.
- `postgres-test.sh` empties the database `RESTACT_DATABASE_URL` names between phases, so point it only at a disposable one.
- Secondary ports: `postgres-test.sh` node B = `RESTACT_TEST_PORT+1` (override `RESTACT_TEST_PORT_B`);
  `cli/scripts/mcp/m4-transport.sh` host 2 = `RESTACT_TEST_PORT+1` (override `RESTACT_TEST_PORT_2`);
  `spike-smoke.sh`'s delegation host = `RESTACT_TEST_PORT+1` (override `RESTACT_SPIKE_DELEG_PORT`);
  `egress-test.sh` (OS-chosen),
  `checkpoint-test.sh` (8085), `reset-test.sh` (`RESTACT_TEST_PORT`, default 8085) and the `m9*`/`m10` suites keep their dedicated ports.
- Per-run files (host log, capture files, the origin stub) live in one private directory from
  [`lib/run-dir.sh`](lib/run-dir.sh): `run_dir_init <suite>` makes `$RUN_DIR`, and the suite's EXIT trap
  calls `run_dir_finish "$rc"` after the host stops. It is removed on success and kept, with its path printed,
  on failure, an interrupt or a timeout. `make check-suite-run-dirs` rejects a fixed `/tmp` path.
- [`lib/mono.sh`](lib/mono.sh): `mono_ms` and `mono_s`, a monotonic clock for elapsed-time assertions (a wall-clock step must not change a measured interval); `test-host.sh` sources it, and `make check-wallclock-elapsed` (in `make ci-static`) lints against `$SECONDS`, `date +%s` and `time.time()` bounds. On Linux it reads `/proc/uptime` with no exec. Time a single curl call with its own `-w '%{time_total}'` instead.
- `make kill` is port-scoped the same way: it uses the port of `RESTACT_BIND` (default 8080), so a host started on another port needs `make kill RESTACT_BIND=127.0.0.1:<port>`. For an isolating host, which lsof cannot see, also pass `RESTACT_DATA_DIR`: the pid comes from the directory's lock, and is signalled only when the port is still bound and the process is a restactd.
- `cli/scripts/mcp/m4-transport.sh` also needs `HTTP_PORT` (18080) free, and `m12-listen.sh` needs `HTTP_PORT` (18081); each reaps a stale `restact mcp` bridge there.

## Setup & build

| Script | What it does |
|---|---|
| `bootstrap.sh` | Idempotent dev setup: installs the Rust toolchain + `wasm32-wasip2` target, `cargo-component`, and the RFC tooling. Run once. |
| `build-examples.sh` | Builds the Rust example verbs (`render-html`, `obj-probe`, `word-count`, `summarize`) to WASI 0.2 components with `cargo-component` → `examples/<name>/target/wasm32-wasip1/release/*.wasm` (gitignored). The host's `bootstrap_docs`/`bootstrap_demo` read these paths. |
| `build-js-runner.sh` | Builds the trusted **QuickJS runner** component (`examples/js-runner/`) for the server-side JavaScript tier ([ADR-0024](../spec/decisions/0024-js-scripting-embed-interpret.md)) → `examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm`. The host stores a `text/javascript` verb's source and *interprets* it through this one shared runner (no per-upload compilation). Kept separate from `build-examples.sh` because the `rquickjs` build fetches a WASI SDK + compiles QuickJS from C. Needs `cargo-component`; set `RESTACT_JS_RUNNER_WASM` to override the bootstrap path. |
| `seed-docs.sh` | Seeds a **running** host over the REST API (the dogfooding path; ADR-0023): `PUT`s each of the listed docs pages (`SEEDED_DOCS` in host/src/bootstrap.rs) as object data at `/v1/docs/<name>` and uploads the markdown renderer on `docs:renderHTML` (`produces=text/html`). Builds `render-html` first if needed. |

## Tests (black-box, exit non-zero on failure)

| Script | Covers |
|---|---|
| `js-runner-repro-test.sh` | Builds the JS runner from two checkout paths (different lengths, one reached through a symlink) with hostile host `CFLAGS` set, and fails unless the sha256 sums match (`make js-runner-repro`; `KEEP=1` keeps the copies). Needs `cargo-component` and network for the WASI SDK. |
| `spike-smoke.sh` | The security spine end-to-end (~77 assertions): invocation, limits, routing/taxonomy, the upload allow-list, composition, auth, idempotency, async ops, discovery/OPTIONS, and the declared data-properties. |
| `conformance-test.sh` | The full black-box [conformance suite](../conformance/) (47 checks) run against **both** the in-process and process-isolation backends. |
| `cli-test.sh` | The `restact` command line ([#486](https://github.com/restact/restactd/issues/486)): contexts, discover, exit codes, `--version`, and a hostile-server fixture (no redirect, no ambient proxy for `http://`, escapes and line injection cleaned, body capped, trickled body cut, credentials checked on the open handle), both backends. Uses `RESTACT_TEST_PORT` and the three ports after it (default run: pick a free base such as 9300). |
| `auth-test.sh` | Authentication + authorization: HS256 bearer tokens, MOO `public`/`owner` policy, runs-as-caller ([ADR-0017](../spec/decisions/0017-auth-depth-reference-host.md)). |
| `persistence-test.sh` | Durable content-addressed store: an uploaded verb + its module survive a host restart ([ADR-0016](../spec/decisions/0016-persistence-content-addressed-store.md)). |
| `quota-test.sh` | Per-tenant invocation/compute quotas, fail-closed ([ADR-0016](../spec/decisions/0016-persistence-content-addressed-store.md)). |
| `isolation-test.sh` | The per-request process-isolation backend (`RESTACT_ISOLATION=process`, [ADR-0019](../spec/decisions/0019-process-isolation-backend.md)). |
| `bench-invoke.sh` | Informational benchmark of latency, cold start and memory per language tier (`oha`). **Not** pass/fail. |

The conformance suite is the executable definition of "compliant"; the others target the reference
host specifically. Extend `spike-smoke.sh` (fast, local) and the conformance suite whenever observable
behavior changes — both must stay green on both executor backends.
