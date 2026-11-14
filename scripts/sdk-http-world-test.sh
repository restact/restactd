#!/usr/bin/env bash
# World selection for restact-sdk's `http` feature (ADR-0161 D24): six feature combinations, three
# worlds. Each row is one `cargo test --features ... --test http_world` run, so a wrong mapping
# fails the row that names it, and a row that selects no test fails rather than passing empty.
set -u
cd "$(dirname "$0")/.."
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

fail=0
row() { # row <features> <test name>
  local out rc
  out="$(cargo test --manifest-path sdk/rust/Cargo.toml --features "$1" --test http_world 2>&1)"; rc=$?
  if [ "$rc" = 0 ] && grep -q "test $2 ... ok" <<<"$out"; then
    echo "PASS $1 -> $2"
  else
    echo "FAIL $1 (expected test $2 to run and pass)"; echo "$out" | grep -E 'error|FAILED|panicked|left|right' | head -8; fail=1
  fi
}
row http http_alone_is_plugin_http_handler
row http,object http_object_is_plugin_object_http_handler
row http,compose http_compose_is_the_compose_event_http_world
row http,event http_event_is_the_compose_event_http_world
row http,object,compose http_object_compose_is_the_compose_event_http_world
row http,compose,event http_compose_event_is_the_compose_event_http_world
exit "$fail"
