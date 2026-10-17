# Fact-check, round 1 (researcher, non-voting)

Date: 2026-10-17. Scope: the five fact-check flags in `r1-tally.md` §7 (lines 433-474), in the
order the brief gave them (1, 4, 5, 3, 2). Sources are the restact worktree at `c5aca4e`, stackumi
at `bf2dfdad`, one PostgreSQL 16 measurement run, and the PostgreSQL 16 docs where a plan needed
explaining. Paths without a repo prefix are relative to the restact worktree. `SP` below stands for
`/tmp/claude-1000/-home-chris-code-restact/996e25d7-ed0c-4562-8a1d-469065097941/scratchpad`. These
are scratch files, not repo files, and may be cleaned up.

This memo takes no position on the motions.

---

## Flag 1: the PostgreSQL plan for the descendant probe

**Settled fact.**
- **E4 does not hold for form (a).** E4's sentence (contested-points.md:56-57) says the bytewise
  forms "use the `object_attrs_path_pattern` index with literal values". For the `LIMIT 1` probe with
  no `ORDER BY`, that is false when the values are literal (or the plan is custom). PG 16 chose a
  whole-table Seq Scan for both 10,000-row prefixes I tried. It chose the pattern index for prefixes
  of 1,000 rows or fewer.
- **Generic plans and forms (c) and (d) do use the index.** The generic plan always used it. So did
  the `ORDER BY object_path USING ~<~` form (c) and the bounded K-walk (d), in every plan mode and
  every case.
- **Plain `ORDER BY object_path` (b) is a different query.** This is arch-r1-5's form. The pattern
  index never delivers its order. Any non-tiny prefix walks the whole primary key in every mode. Under
  a generic plan, even an empty prefix does.

### The schema that exists (repo)

- `host/src/pg/migrations/0001_init.sql:27-30`: `object_attrs (object_path text PRIMARY KEY, attrs
  jsonb NOT NULL)`.
- `host/src/pg/migrations/0003_query_indexes.sql:24-25`: `CREATE INDEX IF NOT EXISTS
  object_attrs_path_pattern ON object_attrs (object_path text_pattern_ops);`
- No other index on `object_attrs` exists in any migration (0001-0006). The other `CREATE INDEX`
  lines are on other tables:
  - `registrations` (0001:42), `operations` (0001:64; 0002:8, 13), `event_log` (0001:83),
    `idempotency` (0002:12), `subscription_fires` (0002:17);
  - `grants` (0005:17, 20; 0006:4).
- No `CREATE INDEX` or `CREATE STATISTICS` appears in `host/src` outside the `.sql` files (rg). In
  particular there is no expression index or extended statistics on `attrs->>'$owner'`.
- **The owner is stored as the `$owner` key inside `attrs`** (`host/src/wasm_exec/data.rs:2441`
  `current.contains_key("$owner")`). So the members' predicate `(attrs->>'$owner') IS DISTINCT FROM
  $3` matches the real layout.
- **Existing PgStore queries.**
  - `list_objects` uses `ORDER BY object_path` (`host/src/pg/store.rs:328`).
  - `query` uses `WHERE object_path LIKE $1` (`host/src/pg/store.rs:360`).

### Method

- **Container and database.** A throwaway `postgres:16` container (PG 16.15) on a non-5432 port,
  with the database in `en_US.utf8`. The container was removed afterwards and verified gone.
- **Schema and data.** The schema is exactly as in the migrations above. The data is the
  Engineer's: `SP/eng-r1/setup.sql`, then `probe.sql`'s two edits, then `VACUUM ANALYZE`.
  - 211,104 rows; the heap is 53 MB.
  - 200,000 filler rows `c<g%500>/<g>`, owned `u0`-`u49`.
  - `ws/`: 10,000 rows owned by `alice`, plus `ws/zzz` owned by `bob`, which is last in the heap.
  - `u/`: 1,000 rows, all `alice`. `t/`: 100 rows, all `alice`.
  - `c1/`: 400 rows, all owned by `u1`, so every one is foreign to alice.
  - `nx/`: no rows at all.
  - Setup script: `SP/fc-r1/setup.sql`.
- **The `wq/` case.** I added 10,000 `alice` rows under `wq/` with no foreign row, then ran
  `VACUUM ANALYZE` (table: 221,104 rows). This gives a large prefix with no match.
- **Plan modes.** Each query × plan mode × case ran in a fresh psql session:
  - literal SQL;
  - `PREPARE` + `EXECUTE` under `plan_cache_mode = force_custom_plan`;
  - the same under `force_generic_plan`;
  - the same under `auto`, after five discarded executions, so the measured runs are the 6th-10th.
  - All with `EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON)`, five repetitions.
  - Harness: `SP/fc-r1/measure.py`; raw results in `SP/fc-r1/full.jsonl`, `u.jsonl` and `wq.jsonl`.
- **Rows visited.** This is `Actual Rows + Rows Removed by Filter` on the scan node
  (`measure.py:115-120`). It was identical across all five repetitions in all 128 cells.
- **Timings are noisy.** The load average was about 5-6, and the same plan varied up to about 4×
  between runs (for example (a) `ws/` Seq Scan: 18-90 ms). Treat rows visited and buffers as the
  primary result, and milliseconds as indicative.
- **`synchronize_seqscans = off` in every session.** With the default `on`, a Seq Scan may start
  mid-table, where an earlier scan left off. In a trial with it on, the first run of (a) literal
  `ws/` visited 210,001 rows in 36.6 ms. The next two runs started near `ws/zzz` and visited 187
  rows in 0.07 ms (`SP/fc-r1/test-a-ws.jsonl`). PG docs: "a scan might start in the middle of the
  table and then 'wrap around' the end … The default is `on`."
  (https://www.postgresql.org/docs/16/runtime-config-compatible.html). Turning it off makes the
  visited counts deterministic. A no-match Seq Scan reads the whole table either way.

### Results

Each cell: scan, rows visited, ms min (median). `pattern idx` = Index Scan using
`object_attrs_path_pattern` with the range as `Index Cond`. `pkey walk` = Index Scan using
`object_attrs_pkey` with **no** `Index Cond`; the range is only a `Filter`. `[Ng/Nc]` =
`pg_prepared_statements` generic/custom counts after the run. `*` `wq/` was measured on the
221,104-row table.

| Query | Prefix | literal SQL | force_custom_plan | force_generic_plan | auto (6th+ exec) |
|---|---|---|---|---|---|
| (a) no ORDER BY | `ws/`: 10,000 own + 1 foreign (last) | **Seq Scan**, 210,001, 49 (66) | **Seq Scan**, 210,001, 18 (20) | pattern idx, 10,001, 2.41 (2.78) | pattern idx, 10,001, 2.32 (2.34) [5g/5c] |
| (a) no ORDER BY | `wq/`*: 10,000 own, no foreign | **Seq Scan**, 221,104, 18 (18) | **Seq Scan**, 221,104, 18 (20) | pattern idx, 10,000, 2.30 (2.39) | pattern idx, 10,000, 2.28 (2.34) [5g/5c] |
| (a) no ORDER BY | `u/`: 1,000 own, no foreign | pattern idx, 1,000, 0.24 (0.30) | pattern idx, 1,000, 0.23 (0.28) | pattern idx, 1,000, 0.24 (0.42) | pattern idx, 1,000, 0.25 (0.27) [5g/5c] |
| (a) no ORDER BY | `t/`: 100 own, no foreign | pattern idx, 100, 0.03 (0.04) | pattern idx, 100, 0.05 (0.07) | pattern idx, 100, 0.06 (0.07) | pattern idx, 100, 0.06 (0.06) [5g/5c] |
| (a) no ORDER BY | `nx/`: no rows at all | pattern idx, 0, 0.01 (0.01) | pattern idx, 0, 0.01 (0.02) | pattern idx, 0, 0.01 (0.02) | pattern idx, 0, 0.06 (0.07) [5g/5c] |
| (a) no ORDER BY | `c1/`: dense foreign | pattern idx, 1, 0.14 (0.14) | pattern idx, 1, 0.09 (0.15) | pattern idx, 1, 0.03 (0.03) | pattern idx, 1, 0.03 (0.04) [5g/5c] |
| (b) ORDER BY object_path | `ws/`: 10,000 own + 1 foreign (last) | **pkey walk**, 211,104, 70 (72) | **pkey walk**, 211,104, 71 (86) | **pkey walk**, 211,104, 73 (254) | **pkey walk**, 211,104, 70 (76) [0g/10c] |
| (b) ORDER BY object_path | `wq/`*: 10,000 own, no foreign | **pkey walk**, 221,104, 70 (74) | **pkey walk**, 221,104, 70 (71) | **pkey walk**, 221,104, 72 (73) | **pkey walk**, 221,104, 70 (73) [0g/10c] |
| (b) ORDER BY object_path | `u/`: 1,000 own, no foreign | **pkey walk**, 211,104, 68 (70) | **pkey walk**, 211,104, 71 (75) | **pkey walk**, 211,104, 72 (78) | **pkey walk**, 211,104, 68 (68) [0g/10c] |
| (b) ORDER BY object_path | `t/`: 100 own, no foreign | pattern idx + sort, 100, 0.17 (0.34) | pattern idx + sort, 100, 0.17 (0.23) | **pkey walk**, 211,104, 71 (73) | pattern idx + sort, 100, 0.04 (0.04) [0g/10c] |
| (b) ORDER BY object_path | `nx/`: no rows at all | pattern idx + sort, 0, 0.01 (0.01) | pattern idx + sort, 0, 0.01 (0.03) | **pkey walk**, 211,104, 70 (73) | pattern idx + sort, 0, 0.01 (0.02) [0g/10c] |
| (b) ORDER BY object_path | `c1/`: dense foreign | pattern idx + sort, 400, 0.27 (0.29) | pattern idx + sort, 400, 0.25 (0.32) | **pkey walk**, 4,801, 1.53 (1.61) | pattern idx + sort, 400, 1.18 (1.18) [0g/10c] |
| (c) ORDER BY … USING ~<~ | `ws/`: 10,000 own + 1 foreign (last) | pattern idx, 10,001, 5.07 (9.65) | pattern idx, 10,001, 5.56 (9.99) | pattern idx, 10,001, 2.27 (2.36) | pattern idx, 10,001, 2.33 (2.40) [5g/5c] |
| (c) ORDER BY … USING ~<~ | `wq/`*: 10,000 own, no foreign | pattern idx, 10,000, 9.02 (10) | pattern idx, 10,000, 8.23 (10) | pattern idx, 10,000, 2.30 (2.38) | pattern idx, 10,000, 2.34 (2.36) [5g/5c] |
| (c) ORDER BY … USING ~<~ | `u/`: 1,000 own, no foreign | pattern idx, 1,000, 0.23 (0.31) | pattern idx, 1,000, 0.22 (0.26) | pattern idx, 1,000, 0.26 (0.30) | pattern idx, 1,000, 0.25 (0.27) [5g/5c] |
| (c) ORDER BY … USING ~<~ | `t/`: 100 own, no foreign | pattern idx, 100, 0.04 (0.05) | pattern idx, 100, 0.05 (0.07) | pattern idx, 100, 0.07 (0.08) | pattern idx, 100, 0.05 (0.07) [5g/5c] |
| (c) ORDER BY … USING ~<~ | `nx/`: no rows at all | pattern idx, 0, 0.01 (0.03) | pattern idx, 0, 0.01 (0.01) | pattern idx, 0, 0.02 (0.02) | pattern idx, 0, 0.01 (0.01) [5g/5c] |
| (c) ORDER BY … USING ~<~ | `c1/`: dense foreign | pattern idx, 1, 0.02 (0.04) | pattern idx, 1, 0.02 (0.03) | pattern idx, 1, 0.02 (0.04) | pattern idx, 1, 0.04 (0.04) [5g/5c] |
| (d) bounded.sql, K=5000 | `ws/`: 10,000 own + 1 foreign (last) | pattern idx, 5,000, 3.47 (3.49) | pattern idx, 5,000, 3.55 (3.75) | pattern idx, 5,000, 3.48 (3.58) | pattern idx, 5,000, 3.50 (3.62) [5g/5c] |
| (d) bounded.sql, K=5000 | `wq/`*: 10,000 own, no foreign | pattern idx, 5,000, 3.31 (3.35) | pattern idx, 5,000, 3.27 (3.52) | pattern idx, 5,000, 3.44 (3.51) | pattern idx, 5,000, 3.58 (3.65) [5g/5c] |
| (d) bounded.sql, K=5000 | `u/`: 1,000 own, no foreign | pattern idx, 1,000, 0.67 (0.81) | pattern idx, 1,000, 0.69 (0.71) | pattern idx, 1,000, 0.78 (0.82) | pattern idx, 1,000, 0.74 (0.79) [5g/5c] |
| (d) bounded.sql, K=5000 | `t/`: 100 own, no foreign | pattern idx, 100, 0.09 (0.16) | pattern idx, 100, 0.09 (0.09) | pattern idx, 100, 0.08 (0.09) | pattern idx, 100, 0.09 (0.11) [5g/5c] |
| (d) bounded.sql, K=5000 | `nx/`: no rows at all | pattern idx, 0, 0.02 (0.03) | pattern idx, 0, 0.02 (0.02) | pattern idx, 0, 0.02 (0.02) | pattern idx, 0, 0.02 (0.03) [5g/5c] |
| (d) bounded.sql, K=5000 | `c1/`: dense foreign | pattern idx, 1, 0.03 (0.04) | pattern idx, 1, 0.03 (0.04) | pattern idx, 1, 0.03 (0.04) | pattern idx, 1, 0.02 (0.03) [5g/5c] |
| (d2) K-walk, plain ORDER BY | `ws/`: 10,000 own + 1 foreign (last) | **pkey walk**, 206,103, 69 (73) | **pkey walk**, 206,103, 69 (75) | **pkey walk**, 206,103, 69 (74) | **pkey walk**, 206,103, 69 (73) [0g/10c] |
| (d2) K-walk, plain ORDER BY | `t/`: 100 own, no foreign | pattern idx + sort, 100, 0.59 (0.70) | pattern idx + sort, 100, 0.57 (0.65) | **pkey walk**, 211,104, 70 (104) | pattern idx + sort, 100, 0.11 (0.14) [0g/10c] |
| (d2) K-walk, plain ORDER BY | `nx/`: no rows at all | pattern idx + sort, 0, 0.02 (0.02) | pattern idx + sort, 0, 0.02 (0.02) | **pkey walk**, 211,104, 69 (70) | pattern idx + sort, 0, 0.02 (0.03) [0g/10c] |
| (d2) K-walk, plain ORDER BY | `c1/`: dense foreign | pattern idx + sort, 400, 0.26 (0.28) | pattern idx + sort, 400, 0.28 (0.31) | **pkey walk**, 4,801, 1.45 (1.52) | pattern idx + sort, 400, 0.26 (0.29) [0g/10c] |

The queries are as in `measure.py:15-36`. Each uses `object_path ~>=~ $1 AND object_path ~<~ $2
AND (attrs->>'$owner') IS DISTINCT FROM $3`, with `$1 = <p>/`, `$2 = <p>0` and `$3 = 'alice'`.
- (a) ends `LIMIT 1`.
- (b) ends `ORDER BY object_path LIMIT 1`.
- (c) ends `ORDER BY object_path USING ~<~ LIMIT 1`.
- (d) is `SP/eng-r1/bounded.sql`'s statement verbatim with `$4 = 5000`.
- (d2) is (d) with its inner `ORDER BY object_path USING ~<~` replaced by plain `ORDER BY
  object_path`. I added it because arch-r1-5 orders by the plain form.

Buffers for the large cases:
- (a) `ws/` Seq Scan: 6,774. `wq/` Seq Scan: 7,455. Index plans: 364 / 395.
- (b) `ws/` pkey walk: about 201,500.

### Verbatim plans (`SP/fc-r1/quote.out`, from `quote.sql`)

(a), literal, `ws/`:

```
 Limit  (cost=0.00..1.06 rows=1 width=11) (actual time=22.357..22.358 rows=1 loops=1)
   Buffers: shared hit=6774
   ->  Seq Scan on object_attrs  (cost=0.00..11032.08 rows=10377 width=11) (actual time=22.356..22.356 rows=1 loops=1)
         Filter: ((object_path ~>=~ 'ws/'::text) AND (object_path ~<~ 'ws0'::text) AND ((attrs ->> '$owner'::text) IS DISTINCT FROM 'alice'::text))
         Rows Removed by Filter: 210000
```

(a), forced generic, `ws/`:

```
 Limit  (cost=0.42..4.21 rows=1 width=11) (actual time=2.381..2.381 rows=1 loops=1)
   ->  Index Scan using object_attrs_path_pattern on object_attrs  (cost=0.42..3974.82 rows=1050 width=11) (actual time=2.380..2.380 rows=1 loops=1)
         Index Cond: ((object_path ~>=~ $1) AND (object_path ~<~ $2))
         Filter: ((attrs ->> '$owner'::text) IS DISTINCT FROM $3)
         Rows Removed by Filter: 10000
```

(b), literal, `ws/`:

```
 Limit  (cost=0.42..3.98 rows=1 width=11) (actual time=73.273..73.274 rows=1 loops=1)
   Buffers: shared hit=201508
   ->  Index Scan using object_attrs_pkey on object_attrs  (cost=0.42..36961.77 rows=10377 width=11) (actual time=73.272..73.272 rows=1 loops=1)
         Filter: ((object_path ~>=~ 'ws/'::text) AND (object_path ~<~ 'ws0'::text) AND ((attrs ->> '$owner'::text) IS DISTINCT FROM 'alice'::text))
         Rows Removed by Filter: 211103
```

(b), forced generic, `nx/` (empty prefix):

```
   ->  Index Scan using object_attrs_pkey on object_attrs  (cost=0.42..36961.77 rows=1050 width=11) (actual time=73.710..73.710 rows=0 loops=1)
         Filter: ((object_path ~>=~ $1) AND (object_path ~<~ $2) AND ((attrs ->> '$owner'::text) IS DISTINCT FROM $3))
         Rows Removed by Filter: 211104
 Execution Time: 73.724 ms
```

(c), literal, `ws/`: `Index Scan using object_attrs_path_pattern … Index Cond: ((object_path ~>=~
'ws/'::text) AND (object_path ~<~ 'ws0'::text)) … Rows Removed by Filter: 10000 … Execution Time:
2.574 ms`.

Collation check, same database:
- `SELECT 'ws/zzz' > 'ws0'` is `t` (en_US), while `'ws/zzz' ~>~ 'ws0'` is `f` (bytewise).
- The last rows of the whole table under plain `ORDER BY object_path DESC` are `ws/zzz , ws/a010000 ,
  ws/a009999`.
- So in collation order the one foreign `ws/` row is the last row of the table.

### Why the planner does this (the plan numbers plus PG docs)

- **(a) custom/literal.** The planner estimates `rows=10377` rows matching all three conditions; the
  true number is 1. With `LIMIT 1` it charges only the fraction of the child's cost needed to reach
  the first expected match:
  - Seq Scan: 11032.08 / 10377 ≈ 1.06;
  - pattern index (the (c) plan's child, 0.42..24121.17): ≈ 2.74.
  - So the Seq Scan wins on estimate.
  - PG docs on `LIMIT` costing: "the Limit node is expected to stop after retrieving only a fifth of
    those rows, so its total cost is only a fifth as much"
    (https://www.postgresql.org/docs/16/using-explain.html).
  - The over-estimate comes from treating the path range and the owner as independent: "The planner
    normally assumes that multiple conditions are independent of each other, an assumption that does
    not hold when column values are correlated"
    (https://www.postgresql.org/docs/16/planner-stats.html §14.2.2).
  - That `IS DISTINCT FROM 'alice'` barely lowers the estimate is *inference*. It is consistent with
    the absence of any statistics on `attrs->>'$owner'` noted above.
- **(a) generic.** With unknown parameters the range estimate falls to `rows=1050`. The index's Limit
  cost (4.21) then beats a Seq Scan's (≈ 11032 / 1050 ≈ 10.5), so the index is kept.
- **(b).** `text_pattern_ops` compares "strictly character by character rather than according to the
  locale-specific collation rules". Ordinary `<`/`>` queries, and therefore collation `ORDER BY`,
  "cannot use the `xxx_pattern_ops` operator classes"
  (https://www.postgresql.org/docs/16/indexes-opclass.html).
  - The planner's choices for `ORDER BY object_path` are:
    - walk the default-collation pkey in order and filter; or
    - fetch the range through the pattern index and sort it.
  - With `LIMIT 1` and a large estimate, it walks the pkey. With a small custom estimate (`t/`,
    `nx/`, `c1/`), it sorts.
  - The generic estimate always walks the pkey, including for an empty prefix.
  - Because en_US sorts `ws/zzz` last, the `ws/` walk reaches it only after the entire table.
- **auto.** For (a), (c) and (d), `auto` switched to the generic plan at the 6th execution
  (`[5g/5c]`). For (b) and (d2) it stayed custom through all ten (`[0g/10c]`). PG docs: "the first
  five executions are done with custom plans … Subsequent executions use the generic plan if its
  cost is not so much higher than the average custom-plan cost"
  (https://www.postgresql.org/docs/16/sql-prepare.html).

### How this maps onto production (repo facts, then inference)

- restactd uses sqlx 0.9.0 (`host/Cargo.toml:226`; `Cargo.lock:3309-3310`). sqlx 0.9 defaults
  queries to named, persistent prepared statements (`sqlx-core-0.9.0/src/query.rs:511`
  `persistent: true`), cached per connection (`sqlx-postgres-0.9.0/src/options/mod.rs:95`
  `statement_cache_capacity: 100`). No `.persistent(` call exists anywhere in `host/` (rg: 0 hits).
- *Inference:* a probe issued through sqlx gets PG's `auto` behaviour per pooled connection. Its first
  five executions on each connection are custom plans, which means form (a) whole-table scans for
  large prefixes. After that it depends on the custom-plan costs averaged over whichever prefixes
  those five executions probed.

### The other claims in this flag

- **The Engineer's measurement reproduces.** Their literal (a) on `ws/` gave Seq Scan, 210,000
  filtered, 47.1 ms (engineer-r1:22). I got Seq Scan, 210,000 removed + 1 returned, 18-90 ms.
  Their generic (a) and their (c) rows also match mine (engineer-r1:23-27).
- **Memo A's own raw data already showed the literal `~>=~` trap; its prose reports it only for
  `LIKE`.**
  - In `SP/a1_plans.out`, the literal probe `… ~>=~ 'ws/' AND … ~<~ 'ws0' AND attrs->>'$owner' IS
    DISTINCT FROM 'alice' LIMIT 1` (from `SP/sql/a1_plans.sql:29-30`) is a `Seq Scan … Rows Removed
    by Filter: 202031` in all six en_US and ICU databases:
    - PG16: lines 75-78 (libc) and 178-181 (ICU);
    - PG17: lines 277-280 (libc) and 380-383 (ICU);
    - PG18: lines 484-487 (libc) and 583-586 (ICU).
  - It uses the pattern index in PG18 `t_c` and `t_builtin_cutf8`.
  - In that dataset `ws/` held about 2,018 own rows (the index cells show `Rows Removed by Filter:
    2018`). So the switch to a Seq Scan already happened at about 2,000 rows there, while my `u/`
    (1,000 rows) stayed on the index.
  - *Inference:* the switch point depends on the data and is not a fixed size.
- **Memo C:578 is not reproduced.** It says "the generic plan for a prepared statement chose a
  sequential scan". I could not reproduce that for the `~>=~ $1 AND ~<~ $2` form:
  - the generic plan kept the pattern index in every cell above;
  - memo A's generic run kept it in all its databases (research-memo-A:228).
  - Memo C's script is not in the scratchpad, so its exact statement cannot be checked. It may have
    been a different form, for example `LIKE $1`, whose generic plan does seq-scan (memo A:223,
    227).
- **Security's "equivalent" is false as measured.** Security calls eng-r1-1 (`USING ~<~`) and
  arch-r1-5 (plain `ORDER BY`) equivalent (security-r1:464-465). They return the same existence
  answer, but not the same plan:
  - (b) walks 211,104 rows where (c) walks 10,001 (`ws/`), and 211,104 where (c) walks 1,000
    (`u/`);
  - under a generic plan, (b) walks the whole table for an empty prefix.
  - The tally's unverified inference (r1-tally:446-447) is confirmed.
- **arch-r1-5's `$4`.** The prose says "Bound `$4` caps the visited rows" (architect-r1.md:385). The
  SQL on lines 383-385 has only `$1`-`$3` and `LIMIT 1`, with no `$4`.

---

## Flag 4: the reorder's squat window (stackumi `client/src/builderSetup.ts`, HEAD `bf2dfdad`)

**Settled fact.**
- **The checks already exist.** In the reordered flow the agent's anchor exists, agent-owned and
  unmarked, before the owner's finisher runs. The finisher already refuses a pre-planted sub-anchor
  owned by anyone else, for 7 of its 8 sub-anchor names. It already refuses a foreign child of the
  budget ledger.
- **That flow is already the tests' default state.** It already runs these checks. So the "new
  check" RA describes (restact-r1:28-31) exists today.
- **What is not guarded:**
  - `${anchor}/wakes-dropped`, which is unmarked by design;
  - a plant that lands between a create's GET and its PUT, for sub-anchors (only ledger children
    are re-checked);
  - any name under the anchor other than the 8 probed ones.

### The code

- **Paths.** `anchor = ${ws}/agents/${slug}`, `statePath = ${ws}/budget/state` and `ledgerPath =
  ${ws}/budget/ledger` (`:317-319`). The "ledger" is workspace-level and outside the agent's anchor.
- **The probed names** (`:268-269`):
  ```ts
  const MARKED = ["counters", "requests", "runs", "tasks", "consents", "outbox", "outbox-dropped"];
  const SUB_ANCHORS = ["counters", "wakes-dropped", ...MARKED.slice(1)];
  ```
- **The ownership check** (`:343-346`), applied to the state and the ledger (`:347-351`):
  ```ts
  const requireOwned = (pol: PolicyDoc, what: string): void => {
    if (pol.owner !== sub) throw new Refuse(`${what} was created by someone else`);
    if (pol.source !== "self") throw new Refuse(`${what} carries no policy of its own`);
  };
  ```
- **Every present sub-anchor except one** (`:353-361`):
  ```ts
  for (const name of SUB_ANCHORS) {
    const path = `${anchor}/${name}`;
    const pol = await probe(deps, path);
    if (pol === null) continue;
    present.add(path);
    // wakes-dropped is unmarked and policy-less on purpose (the plan's rule (c) note): nothing to check.
    if (name !== "wakes-dropped") requireOwned(pol, `The ${name} record`);
  }
  ```
- **The anchor** (`:363-380`). If the anchor is present and not yet self-governed, it must be owned
  by `agentSub`, or the finisher refuses ("Builder's record was created by someone else"). Then
  `promote = true`.
- **Budget-ledger children.** `checkLedgerChildren` (`:438-465`) lists every child of
  `ws/<id>/budget/ledger`. It refuses any child not owned by the owner or the steward, and fails
  closed at its caps. It runs at probe time unless the anchor is self-governed and a ledger already
  exists (`:387-389`). It runs again immediately before promotion (`:426-427`).
- **Creates are guarded** (`:261-266`):
  ```ts
  async function createGuarded(deps: FacetDeps, e: LedgerPlanEntry): Promise<void> {
    if ((await probe(deps, e.path)) !== null) {
      throw new Refuse(`${e.path} appeared while setting up`);
    }
    await putBody(deps, e.path, e.body);
  }
  ```
  The write loop (`:411-422`) skips paths found present at the probe and creates the rest through
  `createGuarded`. `if (!anchorPol) return { status: "waiting" };` is at `:423`, and the anchor PUT at
  `:428`.
- **The reordered state is the test default.** `world()` in `client/tests/builderSetup.test.ts:76-90`
  seeds the anchor present, `owner: AGENT`, `policy: null` ("The agent self-creates its anchor").
  - The test at `:484-493`, "a sub-anchor (counters) the agent created is refused even when the
    state is absent", seeds an agent-owned `${ANCHOR}/counters` and expects refusal.
  - `:495-500` does the same for an agent-forged ledger child.

### What remains unguarded (facts; severity not assessed)

1. **`wakes-dropped`.** A pre-planted `${anchor}/wakes-dropped` is added to `present` without a
   check (`:358-360`). It is then skipped by the write loop (`:419`), so it is never rewritten.
   - Stackumi records this as deliberate: `scripts/seed-agent-ledger.sh:115-117, 778-781` (it is
     unmarked because `ws/{id}:wakePrune` is unswitched; "under-reporting its own drops is self-harm
     with no authority gain").
   - The baseline test at `builderSetup.test.ts:808` uses a policy-less `wakes-dropped`.
2. **The GET-then-PUT window.** `createGuarded` is a GET then a PUT, and the file header says why:
   "No `If-None-Match` (the host ignores it on an existing object): a create is a GET then a PUT"
   (`:24`).
   - This matches the host. The data-plane write preconditions are only `IfMatch` and the verb-tier
     `Cas` (`host/src/wasm_exec/data.rs:2551-2563`). `If-None-Match` drives only GET's 304
     (`host/src/data_plane.rs:43, 179`).
   - So a sub-anchor planted after `createGuarded`'s GET and before its PUT is not caught by
     `createGuarded`.
   - The pre-promotion re-check (`:424-428`) covers budget-ledger children only, not the anchor's
     sub-anchors.
   - I did not trace what the host does with the owner's PUT over such a plant. That depends on the
     planted object's own `$policy`.
3. **Other names.** Nothing lists the anchor's children. A name outside the 8, or a grandchild such
   as `${anchor}/counters/x`, is never probed.

All three exist in today's code as it stands. They do not depend on the reorder.

**Against the members' statements:**
- **Engineer, Security and AI** (`requireOwned` refuses, except `wakes-dropped`): correct.
  - Security and AI cite `:343-377` for this. `requireOwned` is defined at `:343-346`, and the
    sub-anchor loop that applies it is at `:353-361`.
- **DX** (`createGuarded` refuses a pre-plant, dx-r1:40-41): correct for a plant made before the GET.
  - A plant made before the finisher's first probe is refused earlier, by `requireOwned`.
- **RA** ("costs stackumi a new check … refuse when a ledger child is not owner-owned"): the checks
  RA describes already exist. This holds whether "ledger child" means the anchor's sub-anchors
  (`:353-361`) or the children of `budget/ledger` (`:387-389`, `:426-427`).

---

## Flag 5: #370's parent/worker divergence under `RESTACT_ISOLATION=process`

**Settled fact.**
- **The parent authorizes nothing.** For an HTTP verb invocation, the parent makes no admit or refuse
  decision from its own resolution of the verb. Its policy check is observability-only: it records
  allow or deny on a span and returns nothing. Its quota gate is keyed by principal, not by verb.
- **The worker decides everything.** It re-resolves the route against its own registry. It then
  makes every enforcement decision from that resolution: existence, kind, execute policy, run-as
  owner, the delegation pause, and the fuel/memory/wall limits.
- **What parent and worker disagreement produces.** If they resolve different verbs, the worker's
  verb runs, under the worker's verb's policy, identity and limits. Several outputs then describe the
  parent's verb instead:
  - the response `Content-Type`, HTML CSP and presentation headers;
  - telemetry;
  - OPTIONS `Allow`;
  - discovery's call-graph kind.
  - On the MCP path, a kind mismatch yields a 405.

### Trace

- **HTTP dispatch** (`host/src/lib.rs`).
  - The `:verb` arm calls `invoke_op(&state, &route, VerbKind::Function, …)` for GET (`:3840`) and
    `invoke_action(…)` for POST (`:3868`). The required kind comes from the HTTP method, not from a
    resolution.
  - Accessor dispatch (`:3651-3662`) picks the first accessor name the parent's `resolve_kind`
    finds, then calls the same two functions (`:3675`, `:3683`).
- **`invoke_op` / `invoke_action`** (`host/src/invoke.rs`) call `st.exec.invoke(&route2,
  Some(required), &principal, input)` (`:120`, `:270-271`). Neither consults the parent's resolution
  before that call. Afterwards, `produced_response_with_read_set` does (`:546`).
- **`ProcessExecutor::invoke`** (`host/src/process_exec.rs:851-956`), parent side:
  - `let label = principal.label().to_string();` (`:858`).
  - `self.inner.verb_info(route)` (`:879`) feeds span and metric labels only (`:903-920`).
  - `self.inner.verb_policy(route)` (`:887-902`). The comment says "the SAME observability-only
    re-evaluation … real enforcement still runs inside the worker" (`:882-884`). The result goes only
    to `record_policy_allow` / `record_policy_deny`.
  - `self.inner.quota_exceeded(&label)` (`:925`) and `quota_debit(&label, consumed_fuel)` (`:950`)
    are keyed by the principal label.
  - `self.run_in_worker(route, required, principal, input)` (`:948-949`).
- **What reaches the worker.** `WireRequest` (`process_exec.rs:27-51`) carries the route, input,
  principal, required kind, scopes, roles, groups, claims and actor. It carries no resolution.
  `WireResponse` (`:118-142`) returns `ok`, output, status, code, detail, fuel, events and outcome,
  with no content type.
- **The worker** (`lib.rs` `run_worker` → `exec.invoke_metered(&req.root, required, …)`):
  - `invoke_metered` (`host/src/wasm_exec.rs:3283-3313`) runs `self.ctx.registry.resolve(object_path,
    verb)` (`:3291`).
  - Then `if dv.kind != req { return (Err(InvokeError::MethodMismatch(dv.kind)), 0); }`
    (`:3295-3299`), then `run_tree(&self.ctx, route, dv.limits.fuel, …)` (`:3300-3307`).
  - `invoke_core` re-resolves with `resolve_def_route` (`:2576-2579`), then:
    - checks `dv.policy.allows(Action::Execute, principal, …)` → 401/403 (`:2613-2620`);
    - applies `runs_as_owner`, including the ADR-0109 delegation `paused` refusal
      (`:2622-2672`);
    - applies the frame's fuel, memory and wall limits from its own `dv` (`:2723-2756`).
  - `MethodMismatch` maps to 405 `method-not-allowed` (`host/src/http_util.rs:73`).

### Decisions the brief asked about

| Decision | Made by the parent from its own resolution? | Re-made by the worker? |
|---|---|---|
| Run-as identity (`runs_as_owner`, delegation pause) | No | Yes, the only place (`wasm_exec.rs:2622-2672`) |
| Execute-policy check | Records a span only (`process_exec.rs:887-902`) | Yes, enforcing (`wasm_exec.rs:2613-2620`) |
| Binding mode | Not an invocation decision. `object_binding_gate` is management-plane only (`management.rs:298-343`), parent-only, at deploy | n/a |
| Accessor selection | Picks the accessor *name* via `resolve_kind(..).is_some()` (`lib.rs:3659-3662`); the kind comes from `accessor_for_method` | Worker resolves that route itself. stackumi runs with accessor dispatch off (`deploy/compose.yaml:52`) |
| Function vs action (HTTP) | No: from the method | Yes: `MethodMismatch` → 405 (`wasm_exec.rs:3295-3299`) |
| Function vs action (MCP facet) | Yes: `resolve_kind(&route)` picks the required kind (`mcp_facet.rs:490`) | Yes: a different kind → 405, the same kind → the worker's verb runs |
| Metering and budget | Quota gate and debit keyed by principal (`process_exec.rs:925, 950`). The debit amount is the worker's reported fuel | Fuel, memory and wall limits come from the worker's `dv` |
| Response `Content-Type`, CSP, presentation read-set headers | Yes: `override_ct.or_else(\|\| state.exec.resolve_produces(route))` (`invoke.rs:546`); CSP only if `text/html` (`:566-573`); read-set headers if the presentation type (`:574-591`). *Inference:* under isolation `override_ct` cannot come back, because `WireResponse` has no content-type field | No |
| Telemetry and metric labels, policy span | Yes (`process_exec.rs:879-920`) | The worker has its own spans |
| OPTIONS `Allow` | Yes: `resolve_kind` (`management.rs:1921`) | n/a |
| Discovery call-graph kind | Yes: `resolve_kind` (`discovery.rs:538`) | n/a |

### How the two resolutions come to differ (repo facts)

- **The defect is a tie in specificity.** `most_specific` takes `.max_by_key(|e| (specificity(&e.path),
  usize::from(!e.is_native)))` (`registry.rs:611`). `max_by_key` returns the last maximum, so a tie
  goes to the later `Vec` entry.
- **The two registries order their entries differently.**
  - `Registry::insert` removes the old entry and pushes the new one at the end (`registry.rs:205-215`).
    So in a running parent, the order is the deploy order since start.
  - A worker builds a fresh executor that loads from `store.deployments()`
    (`wasm_exec/lifecycle.rs:219, 226-227`). Every store sorts that list by route:
    `store.rs:1554-1560` (mem), `store.rs:2163-2169` (fs), `pg/store.rs:173` (`ORDER BY route`).
- **So the winners can split.** For a tie, the parent picks the most recently deployed tied pattern,
  and the worker picks the route-sorted last one.
- **ADR-0118's Context already states this** (`0118-…md:51-58`). It says it "has not been reproduced
  yet". I did not reproduce it either; this is code reading.

### The exact consequence when parent and worker resolve different verbs (V_p and V_w)

- **V_w runs.**
  - V_w's execute policy is checked against the real caller. A caller V_w's policy refuses gets
    401/403, whatever V_p's policy says.
  - V_w's `runs_as_owner` decides the identity. V_w's limits bound the run.
- **V_p's policy enforces nothing.** It is only recorded on a span, so the span can say "allow" for a
  request the worker then refuses, or the reverse.
- **The response headers describe V_p** (`invoke.rs:546-591`). An `text/html` V_p puts the HTML CSP
  on V_w's bytes. A non-HTML V_p serves V_w's HTML under V_p's type with `nosniff`.
- **Telemetry, metrics, OPTIONS `Allow` and discovery's call-graph kind describe V_p.**
- **Via MCP:** if V_p and V_w differ in kind, the worker returns 405. If they share a kind, V_w runs.
- **On the members' wording:**
  - Ar's "authorized in the parent against one verb" (architect-r1:93-94) does not match the code.
    Nothing in the parent authorizes.
  - Se's "observability-only" matches the code comment and behaviour.
  - Whether "which verb runs depends on deploy order versus sort order" counts as "an authorization
    bug" (RA, restact-r1:221-222) is a characterization, not a code fact. The code fact is narrower:
    the policy that gates is always that of the verb that runs.

---

## Flag 3: can a squatter take `ws/<name>` today?

**Settled fact.**
- **Yes.** Under stackumi's configuration, any authenticated, non-anonymous principal can create
  `ws/<name>` outright by putting a `$policy` in the creating write, and then owns it. That
  configuration is `RESTACT_GOVERNED_CREATION` defaulting to 1, `ws` unmarked, and accessor dispatch
  off.
- **The Engineer's sentence is false on its plain reading.** "Today the squatter cannot deny the
  name" fails because taking the name denies it.
- **The narrower reading is true.** Planting `ws/<name>/x` does not by itself deny `ws/<name>` today,
  because the creation gate looks only at ancestors. That second half of the sentence holds: a
  squatter can plant `ws/<name>/x` today.

### Evidence

- **stackumi's configuration.**
  - `deploy/compose.yaml:60` `RESTACT_GOVERNED_CREATION: ${RESTACT_GOVERNED_CREATION:-1}`;
    `:52` `RESTACT_ACCESSOR_DISPATCH: "off"`, so a data-plane PUT is not diverted to an accessor
    verb.
  - `scripts/seed-workspace.sh:58-77` gives `ws` an explicit unmarked `$policy {"read":["public"],
    "write":["owner"]}`: "`ws` itself STAYS UNMARKED (no `inherit:true`) … so every authenticated
    user [can create] a workspace — each `ws/{id}` root then self-anchors on ITS OWN creating write".
- **The gate**, `check_creation_gate` (`host/src/wasm_exec/data.rs:2431-2470`):
  - `:2441-2443`: if `$owner` is already present, this is not a creation, so the gate passes it to
    the ordinary write path.
  - `:2444-2453`, with no marked anchor:
    ```rust
    if self.governed_creation && !incoming_has_policy {
        return Err(InvokeError::Forbidden(format!(
            "creating '{object_path}' requires a governing anchor or a \
             '$policy' in the creating write"
        )));
    }
    return Ok(());
    ```
  - It is called from `object_put` with `incoming.contains_key("$policy")` (`:1317`).
  - `nearest_marked_anchor` skips unmarked ancestors (`data.rs:2180-2201`). An unmarked `ws`
    therefore governs nothing, and a creating write that carries `$policy` is admitted.
  - First-writer-owns then stamps `$owner`.
- **Unit tests pin it.**
  - `governed_creation_admits_self_anchoring_marked` (`data.rs:4335-4348`, bob creates `ws2`) and
    `…_unmarked` (`:4351-4366`).
  - `governed_creation_refuses_bare_ungoverned_create` (`:4312-4331`).
- **ADR-0085 records the design.**
  - `spec/decisions/0085-governed-creation-gate.md:46-50` (branch 2, "Self-anchoring … admitted").
  - `:177-179`: "Name-squatting is neither fixed nor worsened: a hostile principal can still
    pre-create `ws/notes` … and the victim's creation still fails closed (the ADR-0064 anchor-owner
    403)."
- **Other data-plane checks.** The PUT arm's other pre-checks before `object_put`
  (`host/src/data_plane.rs:206-330`) concern binary bodies and the ADR-0087 secrets mount. M3 refuses
  only anonymous mutation. None of them is keyed to `ws/<name>`.
- **Planting below a missing name works the same way.** The gate walks only ancestors, so a
  `$policy`-bearing PUT of `ws/<name>/x` is admitted the same way. Nothing in `check_creation_gate`
  inspects descendants. So under today's code, a later creation of `ws/<name>` by someone else
  succeeds over the plant.
- **The AI, Architect and Security cites match the code.** ai-r1:46-50, architect-r1:38-40 and
  security-r1:78-79 cite `data.rs:2443-2450` / `:2446`; the code is at 2444-2453.

---

## Flag 2: Security's counterexample under the current `specificity`

**Settled fact.**
- **Security's numbers are what the code computes.** P's `A/x/{id}/lit/lit` has |A|+3 literals and
  Q's `A/x/d/{id}/{id}` has |A|+2, so P outranks Q today.
- **Security's last sentence is incomplete.** It says "Owning A alone gives P only
  `A/{id}/{id}/lit/lit` (|A|+2)". But `A/{id}/d/lit/lit` is also anchored at A and also scores |A|+3.
  It outranks Q without P owning X.

### The code

- **Specificity is a literal count.**
  `fn specificity(pattern: &[Seg]) -> usize { pattern.iter().filter(|s| matches!(s, Seg::Lit(_))).count() }`
  (`host/src/registry.rs:593-595`).
- **Tie-break.** `most_specific` keeps the matching entries and takes `.max_by_key(|e|
  (specificity(&e.path), usize::from(!e.is_native)))` (`:601-611`). On equal keys, `max_by_key`
  returns the last.
- **Matching.** `pattern_matches` requires equal length and equal literals (`:578-584`).
- **Levels.** `resolve` walks levels deepest first, `for anc_len in (0..=concrete.len()).rev()`, and
  returns the first level with a match (`:220-234`). So patterns of different lengths are decided by
  depth, never by literal count.
- **The anchor rule.** A definition's anchor is its concrete prefix up to the first wildcard
  (`concrete_ancestor`, `:547-561`). The test at `:815-817` asserts that `a/{x}/b/{y}:v` anchors at
  `a`.
  - I found no rule rejecting literals after a wildcard (rg over `host/src`).
  - architect-r1:218-220 states the same: "Strict binding lets P deploy any pattern anchored at N,
    including literals after the first wildcard".

### Computed values

The concrete path is `A/x/d/l1/l2` (|A|+4 segments). All patterns below have |A|+4 segments and
match it.

| Pattern | Anchored at | `specificity` | vs Q today |
|---|---|---|---|
| Q: `A/x/d/{id}/{id}` | `A/x/d` | \|A\|+2 | n/a |
| P: `A/x/{id}/l1/l2` | `A/x` (needs X) | \|A\|+3 | P wins (strictly higher) |
| P: `A/{id}/{id}/l1/l2` | `A` | \|A\|+2 | tie: the later `Vec` entry wins |
| P: `A/{id}/d/l1/l2` | `A` | \|A\|+3 | P wins (strictly higher), without X |

- The highest count any pattern can reach here without being anchored at the concrete object itself
  is |A|+3 (one wildcard).
  - P reaches it with or without X.
  - Q can too, for example `A/x/d/{id}/l2`, anchored at `A/x/d`.
  - Such patterns tie, and the tie goes to `Vec` order (Flag 5).
- Under ADR-0118's D8 (`0118-…md:162-167`, the first literal-vs-wildcard difference from the left
  wins), Q's `A/x/d/{id}/{id}` beats both of P's |A|+3 patterns: at segment |A|+2 against
  `A/x/{id}/…`, and at segment |A|+1 against `A/{id}/d/…`.
- These are computed values, not a judgment of whose safety argument stands:
  - **Ar** (architect-r1:222-223): P's pattern "ranks the same whether it is anchored at N or at X"
    under literal count. This matches the computation above: P's best is |A|+3 either way.
  - **Se** (security-r1:92-95): owning X "gives P new wins". The wins exist, but P already has
    equal-rank wins from A alone.
- The doc comment at `registry.rs:588-592` ("A genuine tie at one level is impossible") is
  contradicted by row 3 of the table. ADR-0118:51-54 gives another example.

---

## Adjacent facts the board did not ask about

1. **Plain `ORDER BY object_path` walks the whole primary key.** Under a generic plan this happens for
   *every* prefix, including an empty one (73.7 ms, 211,104 rows, about 201,500 buffers here).
   Under custom plans it happens for any prefix of 1,000 rows or more. This bears on how the
   existing `PgStore::query` (`ORDER BY` over a `LIKE` range, `pg/store.rs:356-388`) behaves.
   Memo A A1.4 already reports a 200,009-row pkey walk for that shape.
2. **`synchronize_seqscans` (default `on`) changes how long a Seq Scan probe takes.** It depends on
   where a concurrent or previous scan left off: one trial went from 36.6 ms to 0.07 ms on the same
   query. A latency-based test or bench of form (a) is therefore unstable unless it pins the setting.
3. **Under `RESTACT_ISOLATION=process`, data-plane-triggered lifecycle hooks are resolved *and run*
   in the parent's in-process executor.** Hooks triggered by capability writes run in the worker
   (`host/src/wasm_exec.rs:531-543`). So for hooks the parent's own registry order decides which
   hook definition runs.
4. **The `registry.rs` comments that #370 contradicts.**
   - `:597-600` says picking by specificity "makes resolution deterministic even though the registry
     is rebuilt from the store's HashMap-ordered manifest". The stores now sort by route (Flag 5),
     and ties still fall to `Vec` order.
   - `:588-592` claims ties are impossible.
5. **PG's route ordering differs from the other stores.** `pg/store.rs:173` sorts `deployments` with
   `ORDER BY route` under the database collation (`0001_init.sql:17-20`, plain `text`). Mem and Fs
   sort bytewise (`store.rs:1558`, `:2168`). *Inference:* after a restart, a tie can resolve
   differently on the PostgreSQL backend than on Fs/Mem for the same deployment set.
6. **No create-if-absent precondition on the data plane.** `WritePrecondition` has only `IfMatch` and
   `Cas` (`data.rs:2551-2563`). stackumi's GET-then-PUT creates (Flag 4, residual 2) follow from
   this.
