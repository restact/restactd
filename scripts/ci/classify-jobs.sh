#!/usr/bin/env bash
# classify-jobs.sh — which gated CI jobs and suite entries a pull request needs (restact#439).
#
# stdin : changed paths, one per line, repo-relative (e.g. `git diff --name-only --no-renames`).
#         Run from the repo root of the checked-out tree (the PR merge ref in CI): a changed file's CONTENT is checked.
# stdout: otel=, postgres=, plugins_e2e=, mcp=, wasm_runner=, quickjs_asan=, js_sweep= (each true|false; CI appends them to $GITHUB_OUTPUT).
#
# Each is `true` when a changed path is on that job's trigger set. An empty list, a blank line or a
# git-quoted path is all `true`: a mistake here must cost minutes, never a silently skipped gate.
# classify-event.sh prints all `true` for push / manual runs and all `false` for a draft PR; the
# jobs (otel, postgres, wasm-runner) and scripts/ci/lanes.sh (the mcp and plugins_e2e entries of the suites-lanes job) test
# `!= 'false'`, so an unset output also runs. A deleted file has no HEAD content and
# counts by path only.
#
# Trigger sets. Evidence from an rg sweep at origin/main bb52966 (2026-10-19):
#   common   .github/workflows/**, scripts/ci/**, scripts/lib/**, Makefile, Cargo.toml, Cargo.lock,
#            host/Cargo.toml, rust-toolchain.toml, mise.toml, .config/** (nextest), wit/**: the toolchain, the build and
#            the CI plumbing every one of these jobs runs through. Triggers all four.
#   otel     HEAD content `feature = "otel"` (host/src/telemetry.rs, telemetry/facade.rs,
#            process_exec.rs, delegation_stamp_tests.rs, every host/tests/adr0100_*), plus
#            host/src/telemetry*, host/tests/adr0100_* and spec/decisions/0100-* (which
#            adr0100_c9_table.rs parses).
#   postgres HEAD content `feature = "postgres"` (events.rs, quota.rs, registrations.rs, lib.rs,
#            executors.rs, http_tests.rs, ...), host/src/pg/** (incl. migrations), store.rs,
#            grants*, delegation* (all delegation_*_tests; the prov_/idactor_ filters live in
#            delegation_provenance_tests.rs and delegation_actor_tests.rs, their backends() helper
#            in grants_tests.rs), provenance.rs (code under the prov_ tests), postgres-test.sh, replay-floor-test.sh,
#            and examples/js-runner/** (the job builds and deploys it).
#   plugins_e2e  plugins/**, .claude-plugin/**, cli/** (the client and its `restact mcp` bridge), scripts/plugins-e2e.sh,
#            examples/js-runner/** (plugins/restact-client/mcp/** is under plugins/**).
#   otel also: host/tests/support/{otlp_stub,c7a_host,c8_support,c9_d5,c9_host}.rs (only otel tests use them).
#   postgres also: host/src/shared_state.rs (the ADR-0050 cross-node seam).
#   postgres also: examples/http-probe-gated/** and examples/http-probe/src/ops.rs (the pg HTTP-frame cells install the gated probe, which includes it).
#   postgres also: host/src/server/*, custom_routes, demo, edge_auth and sse.rs (they carry no `feature = "postgres"` text, so the content match does not reach them).
#   plugins_e2e also: host/src/cli/token.rs (`restactd token mint`, which the suite mints its tokens with).
#   mcp and plugins_e2e also: host/src/{openapi_doc,discovery,registrations,provenance}.rs (the
#            discovery/OpenAPI/registration surface the bridge and plugin scripts read).
#   mcp      cli/**, examples/js-runner/** (scripts/lib/** is already in the common set).
#   wasm_runner  the wasm-runner job (the pair's tests): examples/wasm-runner/**, wit/**, rust-toolchain.toml,
#            scripts/build-wasm-runner.sh, scripts/build-examples.sh, Makefile and .github/workflows/ci.yml; the host files the harness parses or builds (host/src/wasm_exec/lifecycle.rs,
#            host/src/wasm_exec/component_count.rs, host/src/wasi_limits.rs); and its four fixture verbs (examples/demo, word-count, netizen, http-probe). Unlike the otel,
#            postgres, plugins_e2e and mcp jobs above, the rest of the common set does not trigger it. The host's Wasmtime pin is not a trigger: the
#            lockstep in scripts/release/wasm-runner-test.sh (the `static` job's release-static) holds it.
#   quickjs_asan  the ASan and UBSan leg of lint-test (`make quickjs-memlimit-asan`) and the js-builtin-sweep job (`make js-builtin-sweep`): examples/js-runner/quickjs/** only (the vendored engine, its patches
#            and the harness). The runner's own sources are not compiled by the harness, so examples/js-runner/src does not trigger it, and neither
#            does the common set; a heavy main push and a manual run run every gate, and nightly.yml runs the leg every night.
#   js_sweep the js-builtin-sweep job: its figures move with everything the runner is built from or the harness runs on, so examples/js-runner/** (the
#            vendored engine, the interrupt handler in src, Cargo.toml, Cargo.lock, build.rs), scripts/build-js-runner.sh, the harness files
#            (host/tests/js_runner_builtin_sweep*, host/tests/js_runner_support/**), the workspace Cargo.lock (Wasmtime), rust-toolchain.toml, the Makefile
#            (the target) and .github/workflows/ci.yml (the job). The rest of the common set does not trigger it. A heavy main push, a manual run and the
#            ci.yml nightly run it.
# Accepted gaps, covered by the main-push run (no content match on `telemetry::`, no `invoke.rs`:
# ~30 core host files use the facade, so that would trigger otel on nearly every host PR):
#   - facade callers that only otel-only pins assert on (e.g. a metric label added in llm.rs);
#   - invoke.rs's use of shared_state (postgres).
set -u

otel=false; postgres=false; plugins=false; mcp=false; wasm=false; qjs=false; sweep=false
core() { otel=true; postgres=true; plugins=true; mcp=true; }
all() { core; wasm=true; qjs=true; sweep=true; }

seen=0
while IFS= read -r p || [ -n "$p" ]; do
  seen=1
  case "$p" in examples/js-runner/quickjs/*) qjs=true ;; esac
  case "$p" in examples/js-runner/*|scripts/build-js-runner.sh|host/tests/js_runner_builtin_sweep*|host/tests/js_runner_support/*|Cargo.lock|rust-toolchain.toml|Makefile|.github/workflows/ci.yml) sweep=true ;; esac
  case "$p" in
    ''|\"*) all; continue ;;                               # blank or git-quoted: conservative
    .github/workflows/*|scripts/ci/*|scripts/lib/*|Makefile|Cargo.toml|Cargo.lock|host/Cargo.toml|rust-toolchain.toml|mise.toml|.config/*|wit/*)
      core
      case "$p" in Makefile|rust-toolchain.toml|wit/*|.github/workflows/ci.yml) wasm=true ;; esac
      continue ;;
    examples/http-probe/src/ops.rs) wasm=true; postgres=true ;;   # the gated probe includes it, and the pg HTTP-frame cells install that
    examples/wasm-runner/*|examples/demo/*|examples/word-count/*|examples/netizen/*|examples/http-probe/*|scripts/build-wasm-runner.sh|scripts/build-examples.sh|host/src/wasm_exec/lifecycle.rs|host/src/wasm_exec/component_count.rs|host/src/wasi_limits.rs) wasm=true ;;
    host/src/telemetry*|host/tests/adr0100_*|spec/decisions/0100-*) otel=true ;;
    host/tests/support/otlp_stub.rs|host/tests/support/c7a_host.rs|host/tests/support/c8_support.rs|host/tests/support/c9_d5.rs|host/tests/support/c9_host.rs) otel=true ;;
    host/src/openapi_doc.rs|host/src/discovery.rs|host/src/registrations.rs) plugins=true; mcp=true ;;
    host/src/provenance.rs) plugins=true; mcp=true; postgres=true ;;
    host/src/cli/token.rs) plugins=true ;;
    host/src/shared_state.rs) postgres=true ;;
    host/src/pg/*|host/src/store.rs|host/src/grants*|host/src/delegation*|host/src/tests/grants*|host/src/tests/delegation*|scripts/postgres-test.sh|scripts/replay-floor-test.sh) postgres=true ;;
    host/src/server/*|host/src/custom_routes.rs|host/src/demo.rs|host/src/edge_auth.rs|host/src/sse.rs) postgres=true ;;
    examples/http-probe-gated/*) postgres=true ;;                  # the pg HTTP-frame cells install it
    examples/js-runner/*) postgres=true; plugins=true; mcp=true ;;
    plugins/*|.claude-plugin/*|scripts/plugins-e2e.sh) plugins=true ;;
    cli/*) plugins=true; mcp=true ;;
  esac
  if [ -f "$p" ]; then
    # `--` and </dev/null: a path named `-` must not make grep read the loop's stdin.
    grep -qIF -e 'feature = "otel"' -- "$p" </dev/null 2>/dev/null && otel=true
    grep -qIF -e 'feature = "postgres"' -- "$p" </dev/null 2>/dev/null && postgres=true
  fi
done
[ "$seen" -eq 1 ] || all
echo "otel=$otel"; echo "postgres=$postgres"; echo "plugins_e2e=$plugins"; echo "mcp=$mcp"; echo "wasm_runner=$wasm"; echo "quickjs_asan=$qjs"; echo "js_sweep=$sweep"
exit 0
