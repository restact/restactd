#!/usr/bin/env bash
# Self-test for classify-jobs.sh and classify-event.sh's gate outputs (restact#439): path lists ->
# expected otel / postgres / plugins_e2e / mcp (and wasm_runner, by tw/wev below). Run by `make ci-classify-test` and CI's `static` job.
# classify-jobs.sh checks HEAD content from the repo root, so the content-triggered cases name real
# repo files (the comments say which text they rely on); renaming one breaks this test loudly.
set -u
cd "$(dirname "$0")/../.." || exit 2
fail=0
KEYS="otel postgres plugins_e2e mcp"
# want: four true/false in KEYS order, then the paths (none = empty stdin)
check() {
  local want="$1"; shift
  local got
  if [ "$#" -eq 0 ]; then got="$(printf '' | scripts/ci/classify-jobs.sh 2>/dev/null)"; else got="$(printf '%s\n' "$@" | scripts/ci/classify-jobs.sh 2>/dev/null)"; fi
  local exp="" k i=0; read -r -a w <<<"$want"; set -- "${w[@]}"
  for k in $KEYS; do i=$((i+1)); exp="$exp$k=${!i} "; done
  local line="" v
  for k in $KEYS; do v="$(printf '%s\n' "$got" | sed -n "s/^$k=//p")"; line="$line$k=$v "; done
  if [ "$line" = "$exp" ]; then echo "ok   $exp<- $PATHS"; else echo "FAIL want '$exp' got '$line' <- $PATHS"; fail=1; fi
}
t() { PATHS="${*:2}"; check "$@"; }
F="false false false false"; T="true true true true"
# wasm_runner is its own key (the gate for the wasm-runner job): want true|false, then the paths.
tw() {
  local want="$1"; shift; PATHS="$*"
  local got
  if [ "$#" -eq 0 ]; then got="$(printf '' | scripts/ci/classify-jobs.sh 2>/dev/null | sed -n 's/^wasm_runner=//p')"
  else got="$(printf '%s\n' "$@" | scripts/ci/classify-jobs.sh 2>/dev/null | sed -n 's/^wasm_runner=//p')"; fi
  if [ "$got" = "$want" ]; then echo "ok   wasm_runner=$want <- $PATHS"; else echo "FAIL wasm_runner want '$want' got '$got' <- $PATHS"; fail=1; fi
}
# quickjs_asan is its own key too (the gate for the ASan leg of lint-test): true|false, then the paths.
tq() {
  local want="$1"; shift; PATHS="$*"
  local got
  if [ "$#" -eq 0 ]; then got="$(printf '' | scripts/ci/classify-jobs.sh 2>/dev/null | sed -n 's/^quickjs_asan=//p')"
  else got="$(printf '%s\n' "$@" | scripts/ci/classify-jobs.sh 2>/dev/null | sed -n 's/^quickjs_asan=//p')"; fi
  if [ "$got" = "$want" ]; then echo "ok   quickjs_asan=$want <- $PATHS"; else echo "FAIL quickjs_asan want '$want' got '$got' <- $PATHS"; fail=1; fi
}
[ -x scripts/ci/classify-jobs.sh ] || { echo "FAIL scripts/ci/classify-jobs.sh missing or not executable"; fail=1; }

# Nothing gated: docs, and host code with no feature text.
t "$F" docs/design/restact-brand-board.html README.md
t "$F" host/src/http_util.rs                      # no cfg(feature) text
t "$F" host/tests/common/mod.rs conformance/src/main.rs
# otel: HEAD content `feature = "otel"` (host/src/telemetry.rs), and the named paths.
t "true false false false" host/src/telemetry.rs
t "true false false false" host/src/telemetry/anything.rs
t "true false false false" host/tests/adr0100_c8_sampler.rs
t "true false false false" spec/decisions/0100-observability-tracing-otlp.md
# the otel job runs the openbao tests too
t "true false false false" host/src/secrets_openbao.rs
t "true false false false" host/tests/support/openbao_stub.rs
t "true false false false" host/tests/protocol_misc/public_text_425.rs
# postgres: HEAD content `feature = "postgres"` (host/src/events.rs, host/src/quota.rs) and the named paths.
t "false true false false" host/src/events.rs
t "false true false false" host/src/quota.rs
t "false true false false" host/src/pg/x.rs
t "false true false false" host/src/pg/migrations/0007_x.sql
t "false true false false" host/src/store.rs
t "false true false false" host/src/grants.rs host/src/tests/grants_exchange_tests.rs
t "false true false false" host/src/delegation.rs host/src/tests/delegation_edge_tests.rs
t "false true false false" host/src/tests/delegation_provenance_tests.rs   # prov_ filter
t "false true false false" host/src/tests/delegation_actor_tests.rs        # idactor_ filter
# boot.rs, server/serve.rs and worker.rs carry `feature = "postgres"` text; the other host modules are on a path rule.
for p in boot server/serve worker; do t "false true false false" "host/src/$p.rs"; done
for p in custom_routes demo edge_auth sse server/dispatch server/middleware server/router server/access_log; do t "false true false false" "host/src/$p.rs"; done
t "$F" host/src/server.rs                                              # mod declarations only
t "false false true false" host/src/cli/token.rs                       # restactd token mint: plugins-e2e mints its tokens with it
t "false true true true" host/src/provenance.rs                      # code under the prov_ tests; also read by the bridge/plugins (review I2)
t "false true false false" scripts/postgres-test.sh scripts/replay-floor-test.sh
for p in host/tests/admin_durable/data_dir_lock_508.rs host/src/seed.rs host/src/reown.rs host/src/datadir_lock.rs; do t "false true false false" "$p"; done   # the job runs the admin_durable target
# The postgres job runs these scripts and deploys these two verbs.
for p in scripts/schedule-test.sh scripts/query-test.sh scripts/lent-authority-test.sh scripts/refuse-subject-test.sh scripts/compile-ceiling-test.sh examples/obj-probe/src/lib.rs examples/demo/src/lib.rs; do t "false true false false" "$p"; done
# both: host/src/process_exec.rs and host/src/telemetry/facade.rs carry both feature texts.
t "true true false false" host/src/process_exec.rs
t "true true false false" host/src/telemetry/facade.rs
# js-runner feeds postgres, plugins-e2e and mcp.
t "false true true true" examples/js-runner/src/lib.rs
# plugins-e2e and mcp.
t "false false true false" plugins/restact-client/skills/x/SKILL.md
t "false false true false" .claude-plugin/marketplace.json
t "false false true false" restact-pins.env scripts/plugins-e2e.sh
t "false false true false" plugins/restact-client/mcp/restact-bootstrap.sh
t "false false true false" plugins/restact-client/mcp/restact-pins.env
t "false false true true"  cli/src/x.rs
t "false false true true"  cli/src/mcp/tools.rs
t "false false true true"  cli/scripts/mcp/m0-core.sh
t "false false true true"  cli/tests/mcp_listen_guard.rs
t "false false true true"  cli/src/host.rs
t "false false true true"  cli/src/main.rs
t "false false true true"  cli/build.rs
# Added triggers (review I2).
for p in host/tests/support/otlp_stub.rs host/tests/support/c7a_host.rs host/tests/support/c8_support.rs host/tests/support/c9_d5.rs host/tests/support/c9_host.rs; do t "true false false false" "$p"; done
t "false true false false" host/src/shared_state.rs
t "false true false false" examples/http-probe-gated/src/lib.rs   # the pg HTTP-frame cells install it
t "false true false false" examples/http-probe/src/ops.rs         # the gated probe includes it
for p in host/src/openapi_doc.rs host/src/discovery.rs; do t "false false true true" "$p"; done
t "false true true true" host/src/provenance.rs host/src/registrations.rs
# wasm_runner: only its own paths, not the rest of the common set.
for p in examples/wasm-runner/src/run.rs examples/wasm-runner/harness/tests/codes.rs wit/world.wit Makefile \
         scripts/build-wasm-runner.sh scripts/build-examples.sh rust-toolchain.toml \
         host/src/wasm_exec/lifecycle.rs host/src/wasm_exec/component_count.rs host/src/wasi_limits.rs examples/demo/src/lib.rs examples/word-count/src/lib.rs examples/netizen/src/lib.rs examples/http-probe/src/lib.rs examples/http-probe/src/ops.rs \
         .github/workflows/ci.yml; do tw true "$p"; done
for p in host/Cargo.toml Cargo.lock scripts/check-unsafe.sh scripts/release/package.sh .github/workflows/release.yml scripts/ci/classify-jobs.sh scripts/lib/test-host.sh Cargo.toml mise.toml \
         host/src/http_util.rs examples/js-runner/src/lib.rs docs/x/a.md; do tw false "$p"; done
# The wasm-runner job builds only demo, word-count, netizen and http-probe (Makefile), so the SDK conformance fixtures do not trigger it.
for p in examples/obj-probe-sdk/src/lib.rs examples/obj-probe-wscope-sdk/src/lib.rs examples/bytes-sdk/src/lib.rs examples/obj-probe-wscope-sdk/Cargo.toml; do tw false "$p"; done
# quickjs_asan: the vendored engine, its patches and the harness (examples/js-runner/quickjs/**) only; a heavy main push
# and a manual run run every gate. The runner's own sources are not compiled by the harness, so they do not trigger it.
for p in examples/js-runner/quickjs/rquickjs-sys/quickjs/quickjs.c examples/js-runner/quickjs/patches/0074-x.patch \
         examples/js-runner/quickjs/tests/memlimit/run.sh examples/js-runner/quickjs/tests/memlimit/memlimit-asan.c \
         examples/js-runner/quickjs/README.md; do tq true "$p"; done
for p in examples/js-runner/src/lib.rs examples/js-runner/Cargo.toml examples/js-runner/README.md docs/x/a.md README.md host/src/http_util.rs \
         host/src/store.rs cli/src/main.rs plugins/restact-client/skills/x/SKILL.md Cargo.lock scripts/ci/classify-jobs.sh \
         .github/workflows/nightly.yml examples/py-runner/src/lib.rs Makefile .github/workflows/ci.yml \
         examples/js-runner/quickjsx/x examples/js-runner/quickjs-other/x examples/js-runner/quickjs; do tq false "$p"; done   # siblings and the bare name are not the directory
tq true docs/x/a.md examples/js-runner/quickjs/patches/0075-y.patch   # one trigger among skippable paths
tq false docs/x/a.md examples/js-runner/src/lib.rs
tq true            # empty stdin
tq true ''         # a blank line
tq true '"docs/design/caf\303\251.md"'                     # git-quoted path: conservative
tw true            # empty stdin
tw true ''         # a blank line
# Common set: everything runs.
for p in .github/workflows/ci.yml scripts/ci/classify-jobs.sh scripts/lib/test-host.sh Makefile Cargo.toml Cargo.lock \
         host/Cargo.toml rust-toolchain.toml mise.toml .config/nextest.toml wit/world.wit wit/object.wit; do t "$T" "$p"; done
t "$T" docs/x/a.md Cargo.lock                     # one trigger among skippable paths
t "$T" '"docs/design/caf\303\251.md"'             # git-quoted path: conservative
t "$T" host/src/http_util.rs '"a\"b.rs"'
t "$T"                                            # empty stdin
t "$T" ''                                         # a blank line
# A deleted file has no HEAD content, so it counts by path only.
t "$F" host/src/does_not_exist_anywhere.rs
t "false true false false" host/src/pg/does_not_exist_anywhere.rs

# A file named `-` must not make grep read the path list (review C1): run in a scratch dir where it exists.
D0="$(mktemp -d "${TMPDIR:-/tmp}/test-classify-jobs.XXXXXX")"; echo x >"$D0/-"
got="$(cd "$D0" && printf '%s\n' - Cargo.lock | "$OLDPWD/scripts/ci/classify-jobs.sh" 2>/dev/null | grep -v '^wasm_runner=\|^quickjs_asan=' | tr '\n' ' ')"
if [ "$got" = "otel=true postgres=true plugins_e2e=true mcp=true " ]; then echo "ok   file named '-' then Cargo.lock"; else echo "FAIL file named '-': got '$got'"; fail=1; fi
rm -rf "$D0"

# classify-event.sh against a scratch repo: event / SHA / diff-failure / draft handling.
T0="$(mktemp -d "${TMPDIR:-/tmp}/test-classify-jobs.XXXXXX")"; trap 'rm -rf "$T0"' EXIT
here="$PWD"
( cd "$T0" && git init -q . && git config user.email t@t && git config user.name t \
  && mkdir -p docs/x host/src/pg && echo a >docs/x/a.md && echo r >host/src/lib.rs && echo l >Cargo.lock \
  && git add -A && git commit -qm base ) >/dev/null
base="$(git -C "$T0" rev-parse HEAD)"
( cd "$T0" && echo b >>docs/x/a.md && git commit -qam docs ) >/dev/null; docs="$(git -C "$T0" rev-parse HEAD)"
( cd "$T0" && echo b >>host/src/lib.rs && git commit -qam code ) >/dev/null; code="$(git -C "$T0" rev-parse HEAD)"
( cd "$T0" && echo b >>Cargo.lock && git commit -qam lock ) >/dev/null; lock="$(git -C "$T0" rev-parse HEAD)"
( cd "$T0" && echo b >host/src/pg/x.rs && git add -A && git commit -qm pg ) >/dev/null; pg="$(git -C "$T0" rev-parse HEAD)"
# A pull_request call without an explicit BASE_REF (6th argument) runs against base `main`, the case these rows exercise.
prmain() { ARGS=("$@"); if [ "${1:-}" = pull_request ] && [ "$#" -lt 6 ]; then while [ "${#ARGS[@]}" -lt 5 ]; do ARGS+=(""); done; ARGS+=(main); fi; }
ev() { # "heavy otel postgres plugins_e2e mcp" then classify-event args
  local want="$1"; shift
  prmain "$@"; set -- "${ARGS[@]}"
  local got; got="$(cd "$T0" && "$here/scripts/ci/classify-event.sh" "$@" 2>/dev/null)"
  local line="" k v; for k in heavy $KEYS; do v="$(printf '%s\n' "$got" | sed -n "s/^$k=//p")"; line="$line$k=$v "; done
  local a; read -r -a a <<<"$want"; local exp="" i=0; for k in heavy $KEYS; do exp="$exp$k=${a[$i]} "; i=$((i+1)); done
  if [ "$line" = "$exp" ]; then echo "ok   event $exp<- $*"; else echo "FAIL event want '$exp' got '$line' <- $*"; fail=1; fi
}
HT="true true true true true"; HF="false false false false false"
ev "$HT" push "$base" "$docs"
ev "$HT" workflow_dispatch "" ""
# The clean nightly (schedule) is heavy with every gate on whatever the paths, a docs-only tree and a main ref included.
ev "$HT" schedule "" ""
ev "$HT" schedule "$base" "$docs" "" refs/heads/main
ev "$HT" schedule "$base" "$code" "" refs/heads/main
ev "$HT" schedule 0000000000000000000000000000000000000000 "$docs" "" refs/heads/main
ev "$HT" pull_request "" ""
ev "$HT" pull_request deadbeefdeadbeef "$docs"          # failed diff
ev "$HF" pull_request "$base" "$docs"                   # docs-only: everything false
ev "true false false false false" pull_request "$base" "$code"   # lib.rs: no feature text in scratch repo
ev "true true true true true"  pull_request "$base" "$lock"      # Cargo.lock: common set
# $pg is the pg/x.rs commit, diffed against $lock so only that path changed.
ev "true false true false false" pull_request "$lock" "$pg"
# Change 3: the PR draft flag (4th argument).
ev "$HF" pull_request "$base" "$lock" true              # draft: all false whatever the paths
ev "$HF" pull_request "$base" "$code" true
ev "$HF" pull_request "" "" true                        # draft wins even over a missing SHA
ev "true true true true true"  pull_request "$base" "$lock" false
ev "true true true true true"  pull_request "$base" "$lock" ""
ev "true true true true true"  pull_request "$base" "$lock" bogus   # unexpected value is NOT draft
ev "true false false false false" pull_request "$base" "$code" false
ev "true false false false false" pull_request "$base" "$code" ""
ev "$HF" pull_request "$base" "$docs" false
ev "$HT" push "$base" "$lock" true                      # nonsense: push ignores draft
ev "$HT" workflow_dispatch "$base" "$lock" true
# restact#675: a push to refs/heads/main is classified over last-green..HEAD (5th argument = ref).
M=refs/heads/main; Z=0000000000000000000000000000000000000000
ev "$HF" push "$base" "$docs" "" "$M"                   # docs-only push to main: light, every gate false
ev "$HT" push "$base" "$code" "" "$M"                   # mixed docs+code: heavy, every gate true
ev "$HT" push "$Z" "$docs" "" "$M"                      # no base (zero sha)
ev "$HT" push "$Z${Z:0:24}" "$docs" "" "$M"                 # 64-zero form
ev "$HT" push "" "$docs" "" "$M"                        # empty before
ev "$HT" push deadbeefdeadbeef "$docs" "" "$M"          # base not fetchable
# Diverged history: a base that is not an ancestor of HEAD is heavy, even though the two-dot diff is docs-only.
( cd "$T0" && git checkout -q -b side "$base" && echo s >>docs/x/a.md && git commit -qam side && git checkout -q - ) >/dev/null
side="$(git -C "$T0" rev-parse side)"
ev "$HT" push "$side" "$docs" "" "$M"
# The zero case is a quiet heavy, not a failed diff.
for z in "$Z" "$Z${Z:0:24}"; do
  zwarn="$(cd "$T0" && "$here/scripts/ci/classify-event.sh" push "$z" "$docs" "" "$M" 2>&1 >/dev/null)"
  case "$zwarn" in *"::warning"*) echo "FAIL zero base warns: '$zwarn'"; fail=1 ;; *) echo "ok   zero base: a quiet heavy, no warning" ;; esac
done
ev "$HT" push "$base" "$docs" "" refs/heads/feature     # any other ref stays heavy
ev "$HT" push "$base" "$docs" "" ""
ev "$HT" workflow_dispatch "$base" "$docs" "" "$M"      # manual run stays heavy
ev "$HF" pull_request "$base" "$docs" "" "$M"           # PR path unchanged (ref ignored)
# classify-event.sh carries wasm_runner on every path (all true, all false for a draft, false on a light push).
wev() { local want="$1"; shift; prmain "$@"; set -- "${ARGS[@]}"; local got; got="$(cd "$T0" && "$here/scripts/ci/classify-event.sh" "$@" 2>/dev/null | sed -n 's/^wasm_runner=//p')"
  if [ "$got" = "$want" ]; then echo "ok   event wasm_runner=$want <- $*"; else echo "FAIL event wasm_runner want '$want' got '$got' <- $*"; fail=1; fi; }
# classify-event.sh carries quickjs_asan the same way: all true on a heavy push, a manual run and a failed diff, all false for a draft and a light push.
qev() { local want="$1"; shift; prmain "$@"; set -- "${ARGS[@]}"; local got; got="$(cd "$T0" && "$here/scripts/ci/classify-event.sh" "$@" 2>/dev/null | sed -n 's/^quickjs_asan=//p')"
  if [ "$got" = "$want" ]; then echo "ok   event quickjs_asan=$want <- $*"; else echo "FAIL event quickjs_asan want '$want' got '$got' <- $*"; fail=1; fi; }
qev true push "$base" "$code"; qev true workflow_dispatch "" ""; qev true pull_request "" ""; qev true pull_request deadbeefdeadbeef "$docs"
qev false pull_request "$base" "$docs"; qev false pull_request "$base" "$lock" true; qev false pull_request "$base" "$code"
qev false pull_request "$base" "$lock"; qev false push "$base" "$docs" "" "$M"
( cd "$T0" && mkdir -p examples/js-runner/quickjs/patches && echo p >examples/js-runner/quickjs/patches/0001-x.patch && git add -A && git commit -qm qjs ) >/dev/null
qjs="$(git -C "$T0" rev-parse HEAD)"
qev true pull_request "$lock" "$qjs"; qev true push "$lock" "$qjs" "" "$M"; qev false pull_request "$lock" "$qjs" true
qev true schedule "$base" "$docs" "" "$M"; wev true schedule "$base" "$docs" "" "$M"
wev true push "$base" "$code"; wev true workflow_dispatch "" ""; wev false pull_request "$base" "$docs"; wev false pull_request "$base" "$lock" true
wev false pull_request "$base" "$lock"; wev false pull_request "$base" "$code"; wev false push "$base" "$docs" "" "$M"
# A PR whose base is not exactly `main` keeps no skipped required job once retargeted to main, so it fails closed
# (heavy, every gate true); a draft stays light because ready_for_review starts a fresh run. Push ignores BASE_REF.
ev "$HF" pull_request "$base" "$docs" false "" main        # docs-only into main: unchanged
ev "$HT" pull_request "$base" "$docs" false "" feature/x   # the same diff into another base
ev "$HT" pull_request "$base" "$code" false "" feature/x   # lib.rs alone would gate every job off
ev "$HT" pull_request "$lock" "$pg" false "" feature/x     # pg-only path would gate otel/plugins/mcp off
ev "$HT" pull_request "$base" "$docs" "" "" feature/x
ev "$HT" pull_request "$base" "$docs" false "" ""          # empty BASE_REF fails closed
ev "$HT" pull_request "$base" "$docs" false "" mainline    # exactly main, not a prefix
ev "$HT" pull_request "$base" "$docs" false "" Main
ev "$HT" pull_request "$base" "$docs" false "" refs/heads/main
ev "$HF" pull_request "$base" "$docs" true "" feature/x    # draft into another base stays light
ev "$HF" pull_request "$base" "$code" true "" feature/x
ev "$HF" pull_request "$base" "$docs" true "" ""           # draft with no base ref stays light
ev "$HF" push "$base" "$docs" "" "$M" feature/x         # push ignores BASE_REF
ev "$HT" push "$base" "$code" "" "$M" feature/x
ev "$HT" workflow_dispatch "$base" "$docs" "" "$M" main
qev true pull_request "$base" "$docs" false "" feature/x
wev true pull_request "$base" "$docs" false "" feature/x

# `compile` gates the `gate` job alone: true whenever heavy is, and for a draft what the changed paths say.
cev() { local want="$1"; shift; prmain "$@"; set -- "${ARGS[@]}"
  local got; got="$(cd "$T0" && "$here/scripts/ci/classify-event.sh" "$@" 2>/dev/null)"
  local line; line="$(printf '%s\n' "$got" | grep -E '^(heavy|compile)=' | tr '\n' ' ')"
  local exp="heavy=${want% *} compile=${want#* } "
  if [ "$line" = "$exp" ]; then echo "ok   event $exp<- $*"; else echo "FAIL event want '$exp' got '$line' <- $*"; fail=1; fi; }
cev "false false" pull_request "$base" "$docs" true                  # docs-only draft
cev "false true"  pull_request "$base" "$code" true                  # code draft
cev "false true"  pull_request "$base" "$lock" true
cev "false false" pull_request "$base" "$docs" true "" feature/x     # stacked draft: the paths still decide
cev "false true"  pull_request "$base" "$code" true "" feature/x
cev "false false" pull_request "$code" "$side" true                  # merge-base diff: code that only the base gained does not count
cev "false true"  pull_request "" "" true                            # no diff on a draft => compile
cev "false true"  pull_request "$Z" "$docs" true
cev "false true"  pull_request deadbeefdeadbeef "$docs" true
cev "false false" pull_request "$base" "$docs"                       # docs-only ready PR
cev "true true"   pull_request "$base" "$code"
cev "true true"   pull_request "$base" "$docs" false "" feature/x
cev "true true"   pull_request deadbeefdeadbeef "$docs"
cev "false false" push "$base" "$docs" "" "$M"                       # light push
cev "true true"   push "$base" "$code" "" "$M"
cev "true true"   push "$Z" "$docs" "" "$M"
cev "true true"   push "$side" "$docs" "" "$M"
cev "true true"   push "$base" "$docs" "" refs/heads/feature
cev "true true"   workflow_dispatch "" ""
cev "true true"   schedule "" ""
exit "$fail"
