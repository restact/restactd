# #1393 T-B1 tests, red (test-engineer)

Run: `RESTACT_BUILD_COMMIT=0000000 cargo test -p restactd --lib loaded_cache_tests` and
`cargo test -p restactd --test loaded_components_boot_1393`.

## Stub (production, `#[cfg(test)]`)
`WasmtimeExecutor::new_with_loaded_bound(store, cache, bound)` in `host/src/wasm_exec/lifecycle.rs`: delegates to
`new_with_compile_cache` and ignores `bound`. Implementer: make it build the cache with `bound`. Also
`mod loaded_cache_tests;` in `host/src/wasm_exec.rs`.

## Cells (`host/src/wasm_exec/loaded_cache_tests.rs`; not `host/src/tests/`, because `ExecCtx::pre_cache` is private)
All reads of the cache go through `mod probe`; its bodies are written over today's map (ghost/weak/charge/pin return
0/false). When `pre_cache` becomes `PreCache`, rewrite the probe bodies (`contains`, `is_ghost`, `ghost_count`,
`weak_count`, `retained_bytes` = unpinned only, `pinned_bytes`, `is_pinned`, `get`); the cells stay.

| Cell | Asserts | Red line |
|---|---|---|
| `w2_eviction_frees_the_pre_and_a_held_copy_is_reused` | bound fitting one example: b's deploy evicts a; unheld pre `Weak` dies, weak map empty, ghost; held pre recorded in weak map, a call reuses the same `Arc`, disk stats unchanged | `b's insert evicts a under a bound that fits one` |
| `w6_deleting_the_only_route...` | entry charged `component_charge`; delete drops entry + charge, leaves ghost; redeploy warms (no ghost), next call opens nothing | `an entry is charged its component charge` |
| `w6_a_sha_on_two_routes_stays...` | one of two routes deleted keeps the entry; the last drops with ghost | `the last route's removal drops it with a ghost` |
| `w6_a_code_replace_and_a_rollback...` | replace drops old sha (ghost), rollback drops the sha it leaves | `a replace drops the old sha` |
| `w6_a_reload_that_removes_a_route...`, `w6_a_held_refresh...` | two executors on one `MemStore`; peer removes the route; `reload_route` / `refresh_held` drops with ghost | `a resync that removes the route drops the sha with a ghost` |
| `w7_a_reset_leaves_no_unpinned_entry_and_no_ghost` | after evict-then-reset: no entry, retained 0, no ghost | `the setup leaves a ghost` |
| `u2_the_js_runner...`, `u2_the_python_runner...` | registration pins (pinned bytes > 0, not in retained), reset keeps the pin, byte-distinct re-registration unpins old sha (ghost), withdraw unpins (ghost, pinned bytes 0) | not provable here: the runners are not built, so they skip; `RESTACT_REQUIRE_JS=1` / `_PY=1` panics. Run once with the runners built before handing off. |
| `host/tests/loaded_components_boot_1393.rs` (B1) | `abc`, empty, `0`, `-1`, `+1`, `1.5`, `off`, `1e9`, overflow, `1000`, floor-1 each exit 1 with a `fatal: RESTACT_LOADED_COMPONENTS_MAX_BYTES` line; below-floor lines name 134217728 | `RESTACT_LOADED_COMPONENTS_MAX_BYTES="abc" must refuse boot, not serve` |

## Not done / for later
- W6's PostgreSQL leg (X4): not written; its cross-node "reload, not first use" half needs T-B2's ring turn. The
  `reload_route` / `refresh_held` cells above are store-generic and can be pointed at PG by the implementer.
- B1 is a Rust binary-boot test, not in `scripts/compile-ceiling-test.sh`.
- Ambiguity: design says W7 "retained bytes equal the pinned bytes", but `PreCache::retained_bytes` excludes pins; the cells use `retained == 0` plus pinned preserved.
- Ambiguity: "records a revive" has no observable on `PreCache`, so W2 asserts the weak map count and `ptr_eq`.
- `host/tests/src_layout_842.rs` not run; the new lib file is reached by its `mod`.
