# Research memo A: PostgreSQL semantics (ADR-0118 board)

Researcher (non-voting), 2026-10-17. Answers Section A of `research-questions.md` (A1–A5). This memo
takes no position on any motion.

## Method and environment

- **Throwaway servers.** Three containers on free loopback ports. I checked the ports with `ss -ltn`
  first, and they are removed after this memo:
  - `docker run -d --rm --name a1res-pg$v -e POSTGRES_PASSWORD=pw -p 127.0.0.1:554$v:5432 postgres:$v`
    for v = 16, 17, 18.
  - The versions were PostgreSQL 16.15, 17.11 and 18.6 (Debian `pgdg13` builds), with glibc 2.41
    and ICU 76 (`libicui18n.so.76`, ICU collversion `153.128`).
  - Each image's own default database is libc `en_US.utf8`.
- **One database per collation**, created from `template0`:

  ```sql
  CREATE DATABASE t_libc_en    TEMPLATE template0 LOCALE 'en_US.utf8';
  CREATE DATABASE t_c          TEMPLATE template0 LOCALE 'C';
  CREATE DATABASE t_libc_cutf8 TEMPLATE template0 LOCALE 'C.UTF-8';
  CREATE DATABASE t_icu_en     TEMPLATE template0 LOCALE_PROVIDER icu ICU_LOCALE 'en-US' LOCALE 'en_US.utf8';
  CREATE DATABASE t_icu_und    TEMPLATE template0 LOCALE_PROVIDER icu ICU_LOCALE 'und'   LOCALE 'en_US.utf8';
  -- 17 and 18 only:
  CREATE DATABASE t_builtin_cutf8 TEMPLATE template0 LOCALE_PROVIDER builtin BUILTIN_LOCALE 'C.UTF-8' LOCALE 'C.UTF-8';
  -- 18 only:
  CREATE DATABASE t_builtin_unicode_fast TEMPLATE template0 LOCALE_PROVIDER builtin BUILTIN_LOCALE 'PG_UNICODE_FAST' LOCALE 'C.UTF-8';
  ```

  That makes 18 databases: 5 on PG16, 6 on PG17 and 7 on PG18.
- **Schema.** The schema is restact's own: `object_attrs (object_path text PRIMARY KEY, attrs jsonb)`
  (`host/src/pg/migrations/0001_init.sql`), plus
  `object_attrs_path_pattern ON object_attrs (object_path text_pattern_ops)` (`0003_query_indexes.sql`).
  The owner is `attrs->>'$owner'`.
- **Dataset** (`a1_setup.sql`, Appendix 1), 202,031 rows in all:
  - 200,000 unrelated rows (`c<k>/<n>`, owners `u0`–`u49`);
  - 2,000 children `ws/<n>` owned by alice;
  - 18 edge-case descendants of `ws/` (`ws/{id} ws/} ws/-a ws/_a ws/.a ws/A ws/Z ws/a ws/z ws/~ ws/é ws/0 'ws/ ' ws/! ws/: ws/@ ws// ws/`);
  - 11 non-descendant siblings owned by bob (`ws ws0 ws-archive ws.x ws_y wsa WS/1 ws: 'ws 1' Ws/1 wś/1`);
  - the pair `my_ws/1` and `myXws/1` for the LIKE-escape check.
- **Ground truth for "descendant"** is bytewise: `substr(convert_to(object_path,'UTF8'),1,3) = '\x77732f'`.
  2,018 rows are true descendants of `ws/`.
- **Scripts.** Every script and command is in the appendices, so the run can be repeated. Outputs
  were captured to scratch files and excerpted here.
- **Limits.** All plan-choice results come from one synthetic dataset. Plan choice depends on cost
  estimates, so a different data shape can change which plan the planner picks. Correctness results
  (which rows a predicate matches) do not depend on the data shape.

---

## A1. Which prefix predicates are bytewise and served by a `text_pattern_ops` index in a non-C database? Do bound parameters under a generic plan keep the index?

> Which prefix predicates are bytewise AND served by a `text_pattern_ops` index in a non-C
> database: escaped `LIKE 'X/%'`; `~>=~`/`~<~`; `COLLATE "C"` range; `starts_with()`? Do bound
> parameters under a generic plan (sqlx prepared statements; `plan_cache_mode=auto` after 5
> executions) keep the index for `LIKE $1` and for `~>=~ $1`? This also affects the existing
> `query()`.

### A1.1 Answer table (literal values)

| Predicate | Bytewise (measured, all 18 DBs) | Served by `text_pattern_ops` index, literal value (16/17/18, `en_US` and ICU) |
|---|---|---|
| escaped `LIKE 'ws/%'` | yes: 0 missed, 0 false positives | **yes**: `Index Cond: (object_path ~>=~ 'ws/') AND (object_path ~<~ 'ws0')` plus a `Filter` recheck |
| `~>=~ 'ws/' AND ~<~ 'ws0'` | yes: 0 / 0 | **yes**: same `Index Cond`, no recheck |
| `COLLATE "C" >= 'ws/' AND < 'ws0'` | yes: 0 / 0 | **no**: full index-only scan of the pkey (libc) or of the pattern index (ICU, C, builtin) with a `Filter`, never an `Index Cond` |
| `starts_with(object_path,'ws/')` / `^@` | yes: 0 / 0 | **yes**: same `Index Cond` plus a `Filter` recheck |
| naive `>= 'ws/' AND < 'ws0'` (db collation), for contrast | **no** in `en_US`: 2,009 of 2,018 missed. ICU: 3 false positives | not applicable |

The naive-range row comes from `a1_correctness.out`. On every PG version, libc `en_US.utf8` gave
`naive >=/< | 2018 | 9 | 2009 | 1`, and both ICU `en-US` and ICU `und` gave
`naive >=/< | 2018 | 2018 | 0 | 3 | WS/1 | Ws/1 | wś/1`. The `C`, libc `C.UTF-8`, builtin
`C.UTF-8` and `PG_UNICODE_FAST` databases gave 0 missed and 0 false positives.

The escape check behaved the same in every DB:

```
 unescaped my_ws/% | my_ws/1, myXws/1
 escaped my\_ws/%  | my_ws/1
```

So the escaping in `like_prefix` (`host/src/pg/store.rs:74-84`) is load-bearing: `_` is a wildcard.

The plan excerpt below is from PG16 `t_libc_en` with `enable_seqscan=off`
(`a1_plans.sql`, Appendix 3). PG17 and PG18 printed the same plans.

```
--- [seqscan off] escaped LIKE
 Aggregate
   ->  Index Only Scan using object_attrs_path_pattern on object_attrs
         Index Cond: ((object_path ~>=~ 'ws/'::text) AND (object_path ~<~ 'ws0'::text))
         Filter: (object_path ~~ 'ws/%'::text)
--- [seqscan off] COLLATE "C" range
               ->  Parallel Index Only Scan using object_attrs_pkey on object_attrs
                     Filter: (((object_path)::text >= 'ws/'::text) AND ((object_path)::text < 'ws0'::text))
--- [seqscan off] starts_with()
   ->  Index Only Scan using object_attrs_path_pattern on object_attrs
         Index Cond: ((object_path ~>=~ 'ws/'::text) AND (object_path ~<~ 'ws0'::text))
         Filter: starts_with(object_path, 'ws/'::text)
```

**`COLLATE "C"` needs its own index.** After
`CREATE INDEX object_attrs_path_c ON object_attrs (object_path COLLATE "C")`, three predicates got
`Index Cond: ((object_path >= 'ws/') AND (object_path < 'ws0'))` on that index:

- the `COLLATE "C"` range;
- `starts_with(object_path COLLATE "C", …)`;
- `object_path COLLATE "C" LIKE 'ws/%'`.

This held on all three versions.

**The existing pkey does not serve a `COLLATE "C"` range, even in a `C` database** (PG18 `t_c`:
a full `Parallel Index Only Scan … Filter`). The pkey's collation is `default`, which is a different
collation OID from `"C"` even when both mean byte order. That fits §11.11: an index "cannot
accelerate queries that involve some other collation"
(https://www.postgresql.org/docs/16/indexes-collations.html).

### A1.2 Why: documentation and source

**Pattern opclasses (§11.10).** Source: PG16 §11.10 "Operator Classes and Operator Families",
https://www.postgresql.org/docs/16/indexes-opclass.html.

- `text_pattern_ops` values "are compared strictly character by character rather than according to
  the locale-specific collation rules".
- Queries with "ordinary `<`, `<=`, `>`, or `>=` comparisons … cannot use the `xxx_pattern_ops`
  operator classes".
- "If you do use the C locale, you do not need the `xxx_pattern_ops` operator classes, because an
  index with the default operator class is usable for pattern-matching queries in the C locale."
- The `COLLATE "C"` range uses the ordinary `<`/`>=` (text_ops family), which is why it cannot
  use the pattern index.

The comparison underneath `~<~` is `memcmp` over the shorter length, then a length tiebreak. That
is byte-lexicographic order, the same order as Rust's `str` `Ord`. Source: PG16
`src/backend/utils/adt/varlena.c:2846-2864` (`internal_text_pattern_compare`); PG18 `varlena.c:2907`.

**LIKE (§9.7.1).** Sources: PG16 §9.7 and §9.7.1,
https://www.postgresql.org/docs/16/functions-matching.html; PG18 §9.7.1,
https://www.postgresql.org/docs/18/functions-matching.html; PG18 release notes E.6.3.4,
https://www.postgresql.org/docs/release/18.0/.

- "An underscore (_) in pattern stands for (matches) any single character; a percent sign (%)
  matches any sequence of zero or more characters."
- "LIKE pattern matching always covers the entire string."
- "The default escape character is the backslash."
- The section points readers to "the starts-with operator ^@ and the corresponding starts_with()
  function".
- PG16 §9.7: "The pattern matching operators of all three kinds do not support nondeterministic
  collations."
- PG18 changes this: "Allow `LIKE` with nondeterministic collations (Peter Eisentraut)". So in PG18,
  LIKE under a nondeterministic collation is no longer bytewise. This matters only if a
  nondeterministic `COLLATE` is applied, and restact's column declares none (`0001_init.sql`).

**`starts_with()`**:

- It errors on nondeterministic collations and otherwise compares the leading bytes with `memcmp`
  (PG16 `varlena.c:1833-1870`, `text_starts_with`).
- Its planner support goes through the same prefix machinery as LIKE: `text_starts_with_support`
  calls `like_regex_support(rawreq, Pattern_Type_Prefix)` (PG16
  `src/backend/utils/adt/like_support.c:148`).
- The PG15 release note (E.20.3.1.2) says: "Allow the `^@` starts-with operator and the
  `starts_with()` function to use btree indexes if using the C collation"
  (https://www.postgresql.org/docs/release/15.0/).
- The measurements show they also use a `text_pattern_ops` index in a non-C database. That is
  consistent with the source quoted next, where the pattern-ops opfamily is not collation-aware.

**Planner rule for prefix index quals.** Source: `like_support.c`, `match_pattern_prefix`, at
https://raw.githubusercontent.com/postgres/postgres/REL_16_STABLE/src/backend/utils/adt/like_support.c
and REL_18_STABLE.

- PG16:265-271 and PG18:268-276 give up when the pattern is not a constant:
  ```c
  /*
   * Can't do anything with a non-constant or NULL pattern argument.
   */
  if (!IsA(rightop, Const) ||
      ((Const *) rightop)->constisnull)
      return NIL;
  ```
- PG16:315-320: for `TEXT_PATTERN_BTREE_FAM_OID` it uses `TextPatternLessOperator` and
  `TextPatternGreaterEqualOperator` with `collation_aware = false`.
- For the default text opfamily, a range is generated only if the *index* collation is C. PG16:431-438
  says: "Since we need a range constraint, it's only going to work reliably if the index is
  collation-insensitive or has "C" collation."

**Collation (§24.2 in PG16; §23.2 in PG17/18).** Sources:
https://www.postgresql.org/docs/16/collation.html, https://www.postgresql.org/docs/18/collation.html.

- `C`/`POSIX` "sort by byte values".
- `pg_c_utf8` and `pg_unicode_fast` sort "by Unicode code point values". For UTF-8, code-point
  order equals byte order.
- §24.2.2.4 / §23.2.2.4: "the deterministic flag only determines whether ties are to be broken
  using bytewise comparison."

### A1.3 Bound parameters and generic plans

**The plan-cache rule.**

- From `PREPARE` Notes, https://www.postgresql.org/docs/16/sql-prepare.html: "the first five
  executions are done with custom plans and the average estimated cost of those plans is
  calculated. Then a generic plan is created and its estimated cost is compared to the average
  custom-plan cost."
- The source is `plancache.c:1031-1077` (PG16 `choose_custom_plan`): `if (plansource->num_custom_plans < 5) return true; … if (plansource->generic_cost < avg_custom_cost) return false;`.
- From the protocol docs §55.2.3, https://www.postgresql.org/docs/16/protocol-flow.html: the same
  rule applies to protocol-level statements ("If the prepared statement … is executed repeatedly,
  the server might save the created plan and re-use it").

**What sqlx 0.9.0 does** (the version in `Cargo.lock`):

- Queries are `persistent` by default ("Default: `true`", `sqlx-core-0.9.0/src/query.rs:128-141`).
- A persistent statement gets a named `StatementId` (`sqlx-postgres-0.9.0/src/connection/executor.rs:30-36`).
- It is cached per connection in an LRU of 100 statements (`sqlx-postgres-0.9.0/src/options/mod.rs:95, 346-355`).
- `host/src` sets neither `persistent(false)` nor `statement_cache_capacity` (`rg` finds no hits).
- So every `PgStore` query is a named prepared statement per pooled connection, and is subject to
  the 5-then-compare rule.

**How I simulated it.** I used `PREPARE`/`EXECUTE`, which goes through the same `CachedPlanSource`
logic. Each statement was run 5 times, then `EXPLAIN ANALYZE EXECUTE` (the 6th execution), then
`pg_prepared_statements`, then `SET plan_cache_mode = force_generic_plan` (`a1_generic.sql`,
Appendix 4). The databases were `t_libc_en`, `t_icu_en` and `t_c` on each version.

**Results:**

| Statement | Generic plan (`force_generic_plan`) | What `auto` picked at the 6th execution |
|---|---|---|
| `count(*) … WHERE object_path LIKE $1` | **Parallel Seq Scan**, `Filter: (object_path ~~ $1)`, every DB and version | custom plan (`generic_plans=0 custom_plans=6`) in all 9 DBs, so the index was kept |
| `count(*) … WHERE object_path ~>=~ $1 AND object_path ~<~ $2` | **index kept**: `Index Cond: ((object_path ~>=~ $1) AND (object_path ~<~ $2))`, every DB and version | generic in 8 of 9 (index kept); custom on PG18 `t_libc_en`. Index used either way |
| `starts_with(object_path, $1)` / `object_path ^@ $1` (PG16, PG18 `t_libc_en`; `a1_generic2.sql`) | **Parallel Seq Scan**, `Filter: starts_with(object_path, $1)` | not run under `auto` |
| `query()` shape: `… WHERE object_path LIKE $1 ORDER BY object_path ASC, object_path ASC LIMIT $2` | `Index Scan using object_attrs_pkey`, `Filter: (object_path ~~ $1)`, **Rows Removed by Filter: 200,008–200,011** to return 51 rows, every DB and version | generic on PG16 `t_libc_en` (the same 200,009-row walk); custom elsewhere (see A1.4) |
| probe `… LIKE $1 AND attrs->>'$owner' IS DISTINCT FROM 'alice' LIMIT 1` | Seq Scan, `Rows Removed by Filter: 202031` | generic (1/5) in all 9 DBs, so a whole-table Seq Scan |
| probe `… ~>=~ $1 AND ~<~ $2 AND … LIMIT 1` | `Index Scan using object_attrs_path_pattern`, `Index Cond (… $1 … $2)`, `Rows Removed by Filter: 2018` | generic (1/5) in all 9 DBs, with the index kept |

**The unnamed statement.** This is what sqlx sends with `.persistent(false)`, and it is planned at
each Bind. psql's `\bind` exercises this path, and on PG16 and PG18 the 7th execution of
`… LIKE $1 \bind 'ws/%'` still produced a custom plan with literal values:
`Index Cond: ((object_path ~>=~ 'ws/'::text) AND (object_path ~<~ 'ws0'::text))` (`a1_generic2.out`).
This fits §55.2.3: "An unnamed prepared statement lasts only until the next Parse statement
specifying the unnamed statement".

**Answer to the question as posed.**

- **`LIKE $1`: no.** A generic plan cannot use the index, because `like_support.c` requires a Const
  pattern. Measured: Parallel Seq Scan. Under `auto` the server kept custom plans for the plain
  count shape on this data. But the LIMIT shapes (the probe, and `query()` on PG16 `en_US`) did
  switch to generic, and then they read the whole table or the whole pkey.
- **`~>=~ $1 AND ~<~ $2`: yes.** The generic plan keeps the `Index Cond` with parameters, because
  they are ordinary btree operators of the `text_pattern_ops` family, and an index qual may compare
  against a `Param`.
- **`starts_with($1)` / `^@ $1`: no** under a generic plan (same Const rule; measured Seq Scan).
- **Stickiness (inference from `plancache.c:1059-1077`).** Once `auto` picks the generic plan,
  `num_custom_plans` and `total_custom_cost` stop growing. The same comparison then gives the same
  answer, so the choice tends to persist for that statement on that connection. It can differ
  between pooled connections.

### A1.4 Effect on the existing `query()`

The `query()` shape is `pg/store.rs:343-420`, with the prefix bound as `$1 = like_prefix(prefix)`
at line 349. Even with **custom plans**, in 4 of the 5 non-C databases that stayed custom, the
planner chose a pkey walk with a `Filter`:

```
pg16 t_icu_en  [auto 6th, custom]  Index Scan using object_attrs_pkey | Filter: (object_path ~~ 'ws/%'::text) | Rows Removed by Filter: 200011
pg17 t_libc_en [auto 6th, custom]  Index Scan using object_attrs_pkey | Filter: (object_path ~~ 'ws/%'::text) | Rows Removed by Filter: 200009
pg17 t_icu_en  [auto 6th, custom]  Index Scan using object_attrs_pkey | Filter: (object_path ~~ 'ws/%'::text) | Rows Removed by Filter: 200011
pg18 t_icu_en  [auto 6th, custom]  Index Scan using object_attrs_pkey | Filter: (object_path ~~ 'ws/%'::text) | Buffers: shared hit=166084
pg18 t_libc_en [auto 6th, custom]  Sort (top-N) <- Index Scan using object_attrs_path_pattern, Index Cond (~>=~ 'ws/', ~<~ 'ws0') | Buffers: shared hit=399
pg16/17/18 t_c [auto 6th, custom]  Index Scan using object_attrs_pkey | Index Cond: ((object_path >= 'ws/') AND (object_path < 'ws0'))   (PG18: Buffers: shared hit=14)
```

`ORDER BY object_path` sorts in the database collation, so only the pkey can supply that order, and
the `text_pattern_ops` index cannot. The planner then bets that `LIMIT 51` will be satisfied early
in pkey order. In a non-C database the descendants are clustered at the end of collation order, so
the bet loses.

In a `C` database the pkey is byte-ordered and the custom plan gets a tight range. Forced generic
plans walked about 200k pkey entries in **every** database, including `C`
(`Rows Removed by Filter: 200008`).

This is one dataset and the plan choice is cost-dependent. The 200k walk is what was measured, not
a guaranteed worst case.

---

## A2. Default collations of managed offerings; ICU; does a `>=`/`<` prefix range fail open?

> What default collation do the common managed offerings ship: RDS, Cloud SQL, Azure Flexible
> Server, Supabase, Neon? Do any default to ICU? Under each, does a `>=`/`<` prefix range fail open?

"Fail open" here means a true descendant is outside the range, so a "does a foreign-owned row exist
under the prefix?" probe would miss it. Rows that fall inside the range without being descendants
are reported separately as false positives. For an existence probe they cause over-refusal. For a
listing scoped by the range they would be over-inclusion.

**Upstream default.** PostgreSQL's own `initdb` defaults to the `libc` provider and takes the locale
from its environment: "The default is `libc`"
(https://www.postgresql.org/docs/18/app-initdb.html, `--locale-provider`).

| Offering | Default collation, with source | Source type | Provider | Naive range fails open? |
|---|---|---|---|---|
| **Amazon RDS for PostgreSQL** | "By default, RDS for PostgreSQL uses the glibc collation", plus a frozen "independent default collation library … compatible with glibc 2.26-59.amzn2" (14.6/13.9/12.13/11.18/10.23 and later). https://docs.aws.amazon.com/AmazonRDS/latest/UserGuide/PostgreSQL-Collations.html (undated). Both Aurora and RDS "use the glibc `en_US.UTF-8` collation, but you can choose to use another available collation"; both "provide glibc and ICU as collation providers" (AWS Database Blog, Jonathan Katz, 2023-02-09, https://aws.amazon.com/blogs/database/manage-collation-changes-in-postgresql-on-amazon-aurora-and-amazon-rds/) | vendor only | libc (glibc 2.26 rules) | **Yes.** glibc 2.41 `en_US` in PG: 2,009 of 2,018 missed. glibc 2.26 (`amazonlinux:2`, `glibc-2.26-64.amzn2.0.6`, see below): 14 of 22 candidates missed |
| **Aurora PostgreSQL** | same blog: glibc `en_US.UTF-8` | vendor only | libc | **Yes**, same as RDS |
| **Google Cloud SQL** | "Collation: `en_US.UTF8`" when none is specified; it cannot be set from the console or gcloud, only via psql `CREATE DATABASE … LC_COLLATE` from `template0`. https://docs.cloud.google.com/sql/docs/postgres/create-manage-databases ("Last updated 2026-10-15 UTC"). The page does not mention ICU or glibc. Third-party tooling docs (Ansible `gcp_sql_database`, Config Connector) say Postgres accepts only `en_US.UTF8` at creation through the API | vendor docs; third-party agrees | not stated. `en_US.UTF8` is a libc locale name (inference) | **Yes, by analogy** with glibc `en_US`. Cloud SQL's glibc version: no source found |
| **Azure Database for PostgreSQL Flexible Server** | Microsoft Learn's `Get-AzPostgreSqlFlexibleServerDatabase` example shows `azure_maintenance`, `postgres`, `azure_sys` and a new DB all `UTF8 en_US.utf8` (https://learn.microsoft.com/en-us/powershell/module/az.postgresql/get-azpostgresqlflexibleserverdatabase, ms.date 2026-05-05). `az postgres flexible-server db create --collation` documents no default (ms.date 2026-09-01). `lc_messages`/`lc_time` are fixed read-only at `en_US.utf8` on PG 11–18 (https://learn.microsoft.com/en-us/azure/postgresql/server-parameters/param-client-connection-defaults-locale-formatting, ms.date 2026-07-10). Terraform/Pulumi provider docs default to `en_US.utf8` (third party) | vendor example output; no explicit "default is" sentence found | not stated. libc locale name (inference) | **Yes, by analogy** |
| **Supabase (hosted)** | "Postgres 17 is what we currently default to on the Supabase platform" (Supabase changelog, 2026-05-18, https://supabase.com/changelog/46080-self-hosted-supabase-upgrading-from-pg-15-to-17-breaking-change). Supabase's image build source initdb's **PG17** with `--locale-provider=icu --encoding=UTF-8 --icu-locale=en_US.UTF-8`, and **PG15** with libc under `LANG/LC_ALL=en_US.UTF-8` (`supabase/postgres` `ansible/tasks/setup-postgres.yml`, last changed in commit `9b0996e`, 2026-10-01; `Dockerfile-17:178` `ENV POSTGRES_INITDB_ARGS="--allow-group-access --locale-provider=icu --encoding=UTF-8 --icu-locale=en_US.UTF-8"`). PG rewrites that locale: `NOTICE: using standard form "en-US" for ICU locale "en_US.UTF-8"` (measured on PG17). **Conflicting older evidence:** supabase/cli#825 (2023-01-31) says "the Supabase cloud database is created with a locale of `C.UTF-8`". That predates PG17 | vendor source code and changelog. That the hosted platform runs exactly this playbook is inference | **ICU** (`en-US`) on PG17; libc on PG15 | **PG17/ICU: not on the measured set** (0 of 2,018 missed) but **3 false positives** (`WS/1`, `Ws/1`, `wś/1`). **PG15/libc `en_US`: yes** |
| **Neon** | "By default, Neon uses the `C.UTF-8` collation." (https://neon.com/docs/reference/compatibility, "Collation support"; undated). Neon also supports `icu` | vendor only | not stated (libc or builtin) | **No** on the measured set: libc `C.UTF-8` (glibc 2.41) and builtin `C.UTF-8` gave 0 missed and 0 false positives. Pre-2.35 glibc `C.UTF-8` (distro-patched) was not measured |

**Do any default to ICU?** Only Supabase's PG17 build, according to its own build source. AWS,
Google and Microsoft document a libc-named `en_US` default, and none of them documents ICU as the
default.

**glibc 2.26 check** (approximates RDS's frozen library; it was not run against RDS). The script is
`glibc226_range.sh`, Appendix 7. It runs `LC_ALL=en_US.UTF-8 sort` pairwise in `amazonlinux:2`
(`glibc-2.26-64.amzn2.0.6`):

```
LC_ALL=en_US.UTF-8  descendants=22  missed=14: ws/{id} ws/-a ws/_a ws/.a ws/A ws/Z ws/a ws/z ws/é ws/0 ws/1 ws/1999 ws/1/{id}:x ws/{id}/p:x
LC_ALL=en_US.UTF-8  false positives=0:
LC_ALL=C            descendants=22  missed=0:
```

`sort(1)` uses `strcoll`, as PG's libc provider does. PG additionally breaks ties bytewise, which
cannot affect these non-equal strings.

**ICU is not safe in general.** It passes only with its default "non-ignorable" punctuation. An ICU
locale with `alternate=shifted` makes punctuation ignorable and fails exactly like glibc. Measured
on PG16 with
`CREATE COLLATION en_shifted (provider = icu, locale = 'en-US-u-ka-shifted')`:
`truth 2018 | missed_under_ka_shifted 2009`. Why default ICU passes the probe on `X/`, as inference
from the measurements:

- `/` is punctuation and `0` is a digit, and punctuation sorts before digits at the primary level.
- So every `X/…` string falls below `X0`.
- Strings that differ from `X/` only at the secondary or tertiary level (case, accents) also fall
  in the range. That is where the false positives come from.

---

## A3. Does `ORDER BY` disagree with byte order? Would a PG node order `ws/1/{id}` and `ws/{id}/p` differently from `store.rs:1558`?

> Under those collations, does `ORDER BY` on text disagree with byte order for the characters that
> appear in paths and routes (`{ } - _ .`, uppercase, digits against letters)? Specifically: would
> a PG node order `ws/1/{id}` and `ws/{id}/p` differently from Rust's byte-order `sort_by`
> (`store.rs:1558`)?

**Single characters sorted alone** (PG16; ICU results identical on 16/17/18; script `a3_order.sql`
plus the follow-up in Appendix 5):

```
byte order (C):     - . / 0 1 9 : @ A Z _ a z { } ~ é
ICU en-US / und:    _ - : . { } @ / ~ 0 1 9 a A é z Z
glibc 2.41 en_US:   - . / : @ _ { } ~ 0 1 9 a A é z Z
```

In glibc, punctuation is ignored at the first level. A single-character list therefore does not
predict how strings containing punctuation compare. The pair table below is the reliable view.

**Pairs** (`a < b` under the DB collation versus `COLLATE "C"`):

| a | b | ICU en-US/und | libc en_US (glibc 2.41) | C, libc C.UTF-8, builtin C.UTF-8, PG_UNICODE_FAST |
|---|---|---|---|---|
| `ws/1/{id}:x` | `ws/{id}/p:x` | **DISAGREE** (`ws/{id}/p:x` sorts first) | agree | agree |
| `a-c`, `a_c`, `a.c` | `ab` | agree | **DISAGREE** | agree |
| `a{c` | `ab` | **DISAGREE** | agree | agree |
| `B`, `Z` | `a` | **DISAGREE** | **DISAGREE** | agree |
| `a1` | `aA`; `9` vs `A` | agree | agree | agree |
| `docs/{id}:x` | `docs/1:x` | **DISAGREE** | agree | agree |
| `ws/a-b` | `ws/a_b` | **DISAGREE** | agree | agree |
| `ws/1` | `ws/{id}` | **DISAGREE** | agree | agree |
| `ws/p` | `ws/{id}` | **DISAGREE** | **DISAGREE** | agree |
| `ws/P` | `ws/p` | **DISAGREE** | **DISAGREE** | agree |

Tallies (`a3_order.out`): ICU 9 of 14 pairs disagree, libc `en_US` 7 of 14, the byte-order
collations 0. The #370 pair is DISAGREE in all six ICU databases (16/17/18 × en-US/und) and
agrees in every other database.

Under glibc 2.26 (`amazonlinux:2`, `LC_ALL=en_US.UTF-8 sort`), the order was
`ws: < ws/ < ws0 < ws/1 < ws/1/{id}:x < ws/a < ws/-a < ws/A < ws/{id} < ws/{id}/p:x`. The #370 pair
agrees with byte order there, but `ws/a < ws/-a` and `ws0 < ws/1` do not.

**Answer to the specific question.**

- **The SQL itself: yes under ICU.** `PgStore::deployments` runs
  `SELECT record FROM deployments ORDER BY route` (`host/src/pg/store.rs:173`). On an ICU database
  (Supabase PG17's default per A2), it returns `ws/{id}/p:x` before `ws/1/{id}:x`. That is the
  reverse of `MemStore::deployments`' `v.sort_by(|a, b| a.route.cmp(&b.route))`
  (`host/src/store.rs:1554-1559`) and `FsStore::deployments` (`store.rs:2163-2169`). Under libc
  `en_US` (glibc 2.41 or 2.26), `C`, `C.UTF-8` and builtin, the order is the same as byte order.
  The comment at `pg/store.rs:171` ("matches FsStore/MemStore") is false under ICU.
- **The registry: no, by code reading** (not measured on a PG-backed executor).
  - Every rebuild path passes the store's list through `canonicalise_records`
    (`host/src/wasm_exec/lifecycle.rs:264-266`): process start and worker
    (`load_from_store`, `lifecycle.rs:226-235`), and `reload_all` (`lifecycle.rs:369-370`).
  - `canonicalise_records` regroups the records in a
    `std::collections::BTreeMap<String, Vec<DeploymentRecord>>` keyed by `canonical_route`, and
    iterates it in byte order before `index_one`.
  - So a PG node rebuilds its registry in the same byte order as Mem/Fs, whatever the DB collation.
    The SQL `ORDER BY` order does not reach the registry.
  - The live-versus-rebuild disagreement in A5 comes from insertion order, not from the PG collation.

---

## A4. Can an `(owner, path)` index answer "exists a row under the prefix with owner ≠ P" without walking P's rows?

> Can a PG 16–18 index on `(owner, path)` (skip scan in 18) answer "exists a row under the prefix
> with owner ≠ P" without walking P's rows?

**Setup** (`a4_setup.sql`, Appendix 6; DB `t_a4`, libc `en_US.utf8`, PG16/17/18):

- P = alice owns 100,000 rows `ws/a######`.
- 50 other owners own 200,000 rows elsewhere.
- Index: `CREATE INDEX object_attrs_owner_path ON object_attrs ((attrs->>'$owner'), object_path text_pattern_ops)`.
- Each probe ran with no foreign row under `ws/` (the worst case) and again with one foreign row
  (bob, `ws/zzz`).
- In Q1–Q3, `enable_seqscan` and `enable_bitmapscan` were off and the competing index was dropped
  inside a transaction, to show what each index can do.

**Results** (the "no foreign row" case unless noted):

| Query shape | PG16 / PG17 | PG18 |
|---|---|---|
| Q1: path-first index (`text_pattern_ops`), owner as `Filter` | `Rows Removed by Filter: 100000`, 1,220 buffers | same, `Index Searches: 1` |
| Q2: owner-first index, single `attrs->>'$owner' <> 'alice'` | `Index Cond` holds only the path range; the owner is a `Filter`. `Rows Removed by Filter: 100000`, 2,095 buffers | **skip scan used** (`Index Searches: 51`), but still `Rows Removed by Filter: 100000` (1,485 buffers): `<>` is not an index qual, so alice's rows are visited |
| Q3: owner-first index, split into `owner < 'alice'` UNION ALL `owner > 'alice'` UNION ALL `owner IS NULL`, each with the path range, LIMIT 1 | `Index Cond: ((owner > 'alice') AND (path ~>=~ 'ws/') AND (path ~<~ 'ws0'))`. P's rows are not touched, but the `> P` branch walks **every other owner's index entries** (768 buffers; 775 total) | `> P` branch `Index Searches: 51`; `< P` and `IS NULL` 1 each; **159 buffers total**. P's rows untouched; the work scales with the number of distinct owners, not rows |
| Q3 with one foreign row present | 7 buffers | 7 buffers |
| Q3 with both indexes and **default** planner settings | `> P` branch chose **Seq Scan**, `Rows Removed by Filter: 300000` (2,385 buffers) | same Seq Scan choice |
| Q4: PG16/17 emulation of skip scan, a recursive CTE "loose index scan" enumerating owners > P (`a4_cte.sql`) | 353 buffers; 50 owner probes (`loops=50`), no alice rows | not run |

**Answer:**

- **One `<>` predicate: no**, on any version. Even PG18's skip scan visits P's rows, because `<>`
  stays a filter.
- **Split into `< P`, `> P` and `IS NULL`: P's rows are avoided on all three versions.**
  - PG16/17 still walk all other owners' entries in the `> P` (and `< P`) branch, because the path
    range on the second column does not bound the scan. That is the PG16 §11.3 rule: constraints on
    columns to the right "do not reduce the portion of the index that has to be scanned"
    (https://www.postgresql.org/docs/16/indexes-multicolumn.html).
  - PG18's skip scan does one search per distinct owner. PG18 §11.3: "Skip scan works by generating
    a dynamic equality constraint internally, that matches every possible value in an index column
    … This approach is generally only taken when there are so few distinct `x` values that the
    planner expects the scan to skip over most of the index"
    (https://www.postgresql.org/docs/18/indexes-multicolumn.html). Release note: "Allow skip scans
    of btree indexes" (PG18 E.6.3.1.2).
  - A recursive-CTE loose scan gives PG16/17 similar per-owner behavior (Q4).
- **The planner does not choose these plans unprompted on this data.** With default settings it
  picked a Seq Scan for the `> P` branch on all three versions. It cannot see that owner and path
  are correlated: it expects many non-P rows under the prefix and a quick hit under `LIMIT 1`.
- **Owner cardinality matters.** With 51 owners skip scan pays. With many distinct owners (one per
  user, say), the docs say "the entire index will have to be scanned, so in most cases the planner
  will prefer a sequential table scan". Not measured beyond 51 owners.

---

## A5. Reproduce restact#370: both deploy orders, resolve `ws/1/p:x`

> Reproduce restact#370 with a cargo test in this worktree, as a scratch test you don't commit:
> deploy `ws/1/{id}:x` and `ws/{id}/p:x` in both orders, resolve `ws/1/p:x`, and report which wins
> in each order.

**How it was run.**

- I added a scratch test, `scratch_a5_issue370_same_level_tie`, to `mod tests` in
  `host/src/wasm_exec/deploy.rs` (diff in Appendix 8).
- Command: `CARGO_BUILD_JOBS=3 cargo test -p restactd --lib -- scratch_a5_issue370_same_level_tie`.
  The first build took 1m53s and the second 58s.
- I then reverted it with `git checkout -- host/src/wasm_exec/deploy.rs`. `git status` shows only
  the untracked board directory.
- The test uses `deploy(...)` with an empty `(component)`, then `resolve_defining_route("ws/1/p:x")`.
  That goes through `registry.resolve_def` (`host/src/wasm_exec/manage.rs:526`), which uses the same
  `most_specific` as dispatch's `registry.resolve`.

**Scenarios exercised, for each order:**

- **FsStore:** a live node; then a fresh executor on the same directory (restart, or a
  process-isolation worker's rebuild).
- **MemStore:**
  - a live node;
  - a second executor on the same store (rebuild);
  - a peer created before the deploys, converging by `reload_route` per route (the `pg_notify`
    path) and then by `reload_all` (listener reconnect);
  - finally, a redeploy of the first route on the live node.

**Output** (`a5b.log`, second run):

```
A5 A-then-B: peer_after_notify=Some("ws/{id}/p:x") peer_after_reload_all=Some("ws/{id}/p:x")
A5 A-then-B: fs_live=Some("ws/{id}/p:x") fs_rebuilt=Some("ws/{id}/p:x") mem_live=Some("ws/{id}/p:x") mem_rebuilt=Some("ws/{id}/p:x") mem_live_after_redeploy_of_first=Some("ws/1/{id}:x")
A5 B-then-A: peer_after_notify=Some("ws/1/{id}:x") peer_after_reload_all=Some("ws/{id}/p:x")
A5 B-then-A: fs_live=Some("ws/1/{id}:x") fs_rebuilt=Some("ws/{id}/p:x") mem_live=Some("ws/1/{id}:x") mem_rebuilt=Some("ws/{id}/p:x") mem_live_after_redeploy_of_first=Some("ws/{id}/p:x")
test wasm_exec::deploy::tests::scratch_a5_issue370_same_level_tie ... ok
```

| Situation | A then B (`ws/1/{id}` first) | B then A (`ws/{id}/p` first) |
|---|---|---|
| Live node that did the deploys (Fs and Mem) | `ws/{id}/p:x` | **`ws/1/{id}:x`** |
| Rebuilt node: restart, or a worker over the same store (Fs and Mem) | `ws/{id}/p:x` | `ws/{id}/p:x` |
| Peer after per-route notify (`reload_route`, in deploy order) | `ws/{id}/p:x` | **`ws/1/{id}:x`** |
| Peer after `reload_all` | `ws/{id}/p:x` | `ws/{id}/p:x` |
| Live node after redeploying the first route | **`ws/1/{id}:x`** | `ws/{id}/p:x` |

**Mechanism** (code reading; consistent with every row above):

- Both patterns have specificity 2, so the tie is real. `specificity` counts literal segments
  (`host/src/registry.rs:593-595`). The comment above it (`registry.rs:585-592`) says "A genuine
  tie at one level is impossible", which this test contradicts.
- `most_specific` uses `.max_by_key(|e| (specificity(&e.path), usize::from(!e.is_native)))`
  (`registry.rs:601-612`). Rust's `max_by_key` returns the **last** of equal maxima: "If several
  elements are equally maximum, the last element is returned"
  (rust-lang/rust 1.99.0 `library/core/src/iter/traits/iterator.rs:3294`).
  The comments on `most_specific` (`registry.rs:597-610`) say resolution is deterministic and
  "order-independent, since it depends only on the entries' properties, not insertion order". That
  holds across specificity levels and for native-versus-uploaded at one pattern, but not for this
  tie.
- `insert` does `retain` then `push` (`registry.rs:205-215`), so the most recent insert of a route
  moves to the end.
- **Live node: "last deployed wins".** A redeploy moves that route to the end, which is why the
  redeploy row flips the winner.
- **Rebuild and `reload_all`: "byte-order-last canonical route wins".** They insert in the
  `BTreeMap` order of `canonicalise_records` (A3). `ws/1/{id}:x` sorts below `ws/{id}/p:x` because
  `1` (0x31) < `{` (0x7B).
- **Generalization, inference not measured.** Because `{` is 0x7B, on a rebuild the pattern whose
  wildcard comes earlier wins against a literal that starts with any byte below 0x7B. That covers
  ASCII letters, digits and most punctuation. The result reverses for a literal starting with `|`,
  `}`, `~` or a non-ASCII character.
- **The two orders disagree in B then A.** The node that took the deploys serves `ws/1/{id}:x`,
  while every rebuilt view of the same store serves `ws/{id}/p:x`.
- **The PG backend was not run.** Its rebuild uses the same `canonicalise_records` path, so the
  rebuild result would be the same; that is inference.

---

## Adjacent facts the board did not ask about

1. **Process-isolation workers re-resolve.** This is code reading; the full chain was not run.
   - The parent sends a `WireRequest` carrying only the concrete `root` route
     (`host/src/process_exec.rs:29-30`).
   - The worker builds a fresh executor from the store (`host/src/lib.rs:2513-2529`) and calls
     `exec.invoke_metered(&req.root, …)` (`lib.rs:2584-2586`).
   - That resolves through the worker's own registry (`host/src/wasm_exec.rs:3291`).
   - In A5's B-then-A order, an in-process parent and its worker would therefore pick different
     verbs for the same request. Any parent-side check done on the parent's resolution would
     describe a different verb from the one the worker runs.
2. **`query()` reads about 200k pkey rows in non-C databases even with custom plans** (A1.4). It does
   so with generic plans everywhere, including `C`. This is a performance finding about existing
   code, independent of ADR-0118.
3. **PG page order is collation order, not byte order.** `PgStore::query` and `list_objects` use
   `ORDER BY object_path` and the keyset `object_path > $cursor` in the DB collation
   (`pg/store.rs:328, 371-388`). `MemStore` sorts with Rust `Ord` (`store.rs:719-720`). The
   doc-comment at `pg/store.rs:336-341` says "identical semantics to the in-memory `finish_query`".
   Under `en_US` or ICU the result order differs between backends. Pagination stays internally
   consistent, because sort and cursor use the same collation (inference).
4. **The `LIMIT 1` existence-probe trap.** With literal values and default settings, the probe
   `… LIKE 'ws/%' AND owner IS DISTINCT FROM 'alice' LIMIT 1` chose a whole-table Seq Scan
   (`Rows Removed by Filter: 202031`, 1,567 buffers) in most `en_US` and ICU cases. In the `C` and
   builtin databases it chose the pattern index.
   - The planner does not know that rows under a prefix share an owner.
   - As a generic plan, `LIKE $1` seq-scanned in every database, while `~>=~ $1 AND ~<~ $2` kept
     the index (A1.3).
5. **Existing indexes cannot serve `COLLATE "C"`.** A `COLLATE "C"` range or `starts_with(… COLLATE "C")`
   needs an index declared `(object_path COLLATE "C")`. Even in a `C` database the `default`-collation
   pkey does not serve it (A1.1).
6. **ICU false positives are over-inclusion for listings.** Under ICU, a naive range includes
   case- and accent-variants (`WS/1`, `Ws/1`, `wś/1`) that are not byte descendants. For a probe that
   means over-refusal; for anything that scopes a listing or a delete by such a range, it means
   over-inclusion.
7. **ICU with `ka-shifted` fails open like glibc** (2,009 of 2,018 missed). So "ICU is safe" holds
   only for the default ICU settings.
8. **AWS froze its glibc collation library.** The "independent default collation library" is
   compatible with glibc 2.26-59.amzn2. glibc 2.26's `en_US` order differs from glibc 2.41's: for
   example, `ws/0` falls outside `['ws/','ws0')` under 2.26 but inside it under 2.41, and `ws:` is a
   false positive only under 2.41. Collation-dependent results therefore vary by glibc version as
   well as by provider.
9. **PG18 allows LIKE with nondeterministic collations** (release notes E.6.3.4). Bytewise LIKE then
   depends on the column or expression collation being deterministic. Restact's column declares no
   collation (`0001_init.sql`).
10. **Supabase evidence conflicts.** A 2023 Supabase CLI issue (#825) says hosted projects used
    `C.UTF-8`. The current build source (2026-10-01) initdb's PG17 with ICU `en-US`. I could not
    reach a live Supabase project to read `pg_database.datlocprovider`. Running
    `SELECT datname, datlocprovider, datcollate, datlocale FROM pg_database;` on one would settle it.

---

## Appendices: exact SQL and commands

Scratch outputs (not committed) were written beside these scripts:

- `a1_correctness.out`, `a1_plans.out`, `a1_generic.out`, `a1_generic2.out`;
- `a3_order.out`, `a4.out`, `a4_cte.out`;
- `a2_glibc226.out`, `a5.log`, `a5b.log`.

Run loops:

```sh
# correctness (A1/A2), per version and per t_* database
docker exec -i a1res-pg$v psql -U postgres -d $db -X -q < a1_setup.sql
docker exec -i a1res-pg$v psql -U postgres -d $db -X    < a1_correctness.sql
# plans (A1): t_libc_en and t_icu_en on 16/17/18, plus t_c and t_builtin_cutf8 on 18
docker exec -i a1res-pg$v psql -U postgres -d $db -X < a1_plans.sql
# generic plans (A1): t_libc_en, t_icu_en, t_c on 16/17/18
docker exec -i a1res-pg$v psql -U postgres -d $db -X < a1_generic.sql
# A3: every t_* database
docker exec -i a1res-pg$v psql -U postgres -d $db -X < a3_order.sql
# A4: CREATE DATABASE t_a4 TEMPLATE template0 LOCALE 'en_US.utf8'; then a4_setup.sql, a4_probe.sql,
#     INSERT INTO object_attrs VALUES ('ws/zzz','{"$owner":"bob"}'); ANALYZE; a4_probe.sql again; a4_cte.sql (16/17)
```

ICU `ka-shifted` check (PG16, `t_icu_en`):

```sql
CREATE COLLATION IF NOT EXISTS en_shifted (provider = icu, locale = 'en-US-u-ka-shifted');
SELECT count(*) FILTER (WHERE substr(convert_to(object_path,'UTF8'),1,3) = '\x77732f'::bytea) AS truth,
       count(*) FILTER (WHERE substr(convert_to(object_path,'UTF8'),1,3) = '\x77732f'::bytea
                        AND NOT (object_path COLLATE en_shifted >= 'ws/' AND object_path COLLATE en_shifted < 'ws0')) AS missed_under_ka_shifted
FROM object_attrs;
--  truth | missed_under_ka_shifted
--   2018 |                    2009
```

Single characters sorted alone (A3; run on PG16 `t_libc_en`, `t_icu_und`, `t_c`):

```sql
WITH c(ch) AS (VALUES ('{'), ('}'), ('-'), ('_'), ('.'), ('/'), (':'), ('@'), ('~'), ('0'), ('1'), ('9'), ('A'), ('Z'), ('a'), ('z'), ('é'))
SELECT 'chars alone, db order: ' || string_agg(ch, ' ' ORDER BY ch) FROM c
UNION ALL SELECT 'chars alone, byte order: ' || string_agg(ch, ' ' ORDER BY ch COLLATE "C") FROM c;
```

Supabase-style ICU locale (PG17):

```sql
CREATE DATABASE t_supa TEMPLATE template0 LOCALE_PROVIDER icu ICU_LOCALE 'en_US.UTF-8' LOCALE 'en_US.utf8' ENCODING 'UTF8';
-- NOTICE:  using standard form "en-US" for ICU locale "en_US.UTF-8"
-- t_supa|i|en_US.utf8|en-US ; ORDER BY: ws/{id}/p:x < ws/1/{id}:x ; naive range caught 6 of 6 test descendants
```

### Appendix 1: `a1_setup.sql`

```sql
-- A1/A2/A3 setup: the restact schema (0001_init + 0003_query_indexes) plus data.
\set ON_ERROR_STOP 1
DROP TABLE IF EXISTS object_attrs;
CREATE TABLE object_attrs (object_path text PRIMARY KEY, attrs jsonb NOT NULL);
CREATE INDEX object_attrs_path_pattern ON object_attrs (object_path text_pattern_ops);
-- 200k rows in 100 unrelated collections
INSERT INTO object_attrs
  SELECT 'c' || (g % 100) || '/' || g, jsonb_build_object('$owner', 'u' || (g % 50))
  FROM generate_series(1, 200000) g;
-- 2000 ordinary descendants of ws/ owned by alice
INSERT INTO object_attrs
  SELECT 'ws/' || g, '{"$owner":"alice"}' FROM generate_series(1, 2000) g;
-- edge-case descendants of ws/ (every one IS under ws/)
INSERT INTO object_attrs VALUES
  ('ws/{id}', '{"$owner":"alice"}'), ('ws/}', '{"$owner":"alice"}'),
  ('ws/-a', '{"$owner":"alice"}'),   ('ws/_a', '{"$owner":"alice"}'),
  ('ws/.a', '{"$owner":"alice"}'),   ('ws/A', '{"$owner":"alice"}'),
  ('ws/Z', '{"$owner":"alice"}'),    ('ws/a', '{"$owner":"alice"}'),
  ('ws/z', '{"$owner":"alice"}'),    ('ws/~', '{"$owner":"alice"}'),
  ('ws/é', '{"$owner":"alice"}'),    ('ws/0', '{"$owner":"alice"}'),
  ('ws/ ', '{"$owner":"alice"}'),    ('ws/!', '{"$owner":"alice"}'),
  ('ws/:', '{"$owner":"alice"}'),    ('ws/@', '{"$owner":"alice"}'),
  ('ws//', '{"$owner":"alice"}'),    ('ws/', '{"$owner":"alice"}');
-- NOT descendants of ws/ (siblings that sort near it)
INSERT INTO object_attrs VALUES
  ('ws', '{"$owner":"bob"}'), ('ws0', '{"$owner":"bob"}'), ('ws-archive', '{"$owner":"bob"}'),
  ('ws.x', '{"$owner":"bob"}'), ('ws_y', '{"$owner":"bob"}'), ('wsa', '{"$owner":"bob"}'),
  ('WS/1', '{"$owner":"bob"}'), ('ws:', '{"$owner":"bob"}'), ('ws 1', '{"$owner":"bob"}'),
  ('Ws/1', '{"$owner":"bob"}'), ('wś/1', '{"$owner":"bob"}');
-- a prefix containing a LIKE metacharacter, for the escaping check
INSERT INTO object_attrs VALUES
  ('my_ws/1', '{"$owner":"alice"}'), ('myXws/1', '{"$owner":"bob"}');
ANALYZE object_attrs;
```

### Appendix 2: `a1_correctness.sql`

```sql
-- A1/A2: which prefix predicates return exactly the byte-prefix set for X = 'ws'.
-- Ground truth: the first 3 BYTES of the UTF-8 encoding equal 'ws/'.
\pset footer off
SELECT current_database() AS db,
       (SELECT datlocprovider FROM pg_database WHERE datname = current_database()) AS provider;
WITH t AS (
  SELECT object_path,
         substr(convert_to(object_path, 'UTF8'), 1, 3) = '\x77732f'::bytea AS truth,
         object_path LIKE 'ws/%'                                         AS p_like,
         (object_path ~>=~ 'ws/' AND object_path ~<~ 'ws0')              AS p_pattern_ops,
         (object_path COLLATE "C" >= 'ws/' AND object_path COLLATE "C" < 'ws0') AS p_collate_c,
         starts_with(object_path, 'ws/')                                 AS p_starts_with,
         (object_path >= 'ws/' AND object_path < 'ws0')                  AS p_naive_range
  FROM object_attrs)
SELECT 'like' AS predicate, count(*) FILTER (WHERE truth) AS truth_n,
       count(*) FILTER (WHERE p_like AND truth) AS hit, count(*) FILTER (WHERE truth AND NOT p_like) AS missed,
       count(*) FILTER (WHERE p_like AND NOT truth) AS false_pos,
       string_agg(object_path, ' | ' ORDER BY object_path COLLATE "C") FILTER (WHERE truth <> p_like) AS wrong_rows FROM t
UNION ALL
SELECT '~>=~/~<~', count(*) FILTER (WHERE truth), count(*) FILTER (WHERE p_pattern_ops AND truth),
       count(*) FILTER (WHERE truth AND NOT p_pattern_ops), count(*) FILTER (WHERE p_pattern_ops AND NOT truth),
       string_agg(object_path, ' | ' ORDER BY object_path COLLATE "C") FILTER (WHERE truth <> p_pattern_ops) FROM t
UNION ALL
SELECT 'COLLATE "C" range', count(*) FILTER (WHERE truth), count(*) FILTER (WHERE p_collate_c AND truth),
       count(*) FILTER (WHERE truth AND NOT p_collate_c), count(*) FILTER (WHERE p_collate_c AND NOT truth),
       string_agg(object_path, ' | ' ORDER BY object_path COLLATE "C") FILTER (WHERE truth <> p_collate_c) FROM t
UNION ALL
SELECT 'starts_with', count(*) FILTER (WHERE truth), count(*) FILTER (WHERE p_starts_with AND truth),
       count(*) FILTER (WHERE truth AND NOT p_starts_with), count(*) FILTER (WHERE p_starts_with AND NOT truth),
       string_agg(object_path, ' | ' ORDER BY object_path COLLATE "C") FILTER (WHERE truth <> p_starts_with) FROM t
UNION ALL
SELECT 'naive >=/< (db collation)', count(*) FILTER (WHERE truth), count(*) FILTER (WHERE p_naive_range AND truth),
       count(*) FILTER (WHERE truth AND NOT p_naive_range), count(*) FILTER (WHERE p_naive_range AND NOT truth),
       string_agg(object_path, ' | ' ORDER BY object_path COLLATE "C") FILTER (WHERE truth <> p_naive_range
         AND object_path !~ '^ws/[0-9]+$') FROM t;
-- How many of the 2000 numeric children the naive range misses (listed separately above as excluded)
SELECT 'naive range: numeric ws/<n> children missed' AS what,
       count(*) FILTER (WHERE NOT (object_path >= 'ws/' AND object_path < 'ws0')) AS missed_numeric
FROM object_attrs WHERE object_path ~ '^ws/[0-9]+$';
-- LIKE escaping: the unescaped pattern my_ws/% also matches myXws/1; the escaped one does not.
SELECT 'unescaped my_ws/%' AS pattern, string_agg(object_path, ', ' ORDER BY object_path) AS rows
  FROM object_attrs WHERE object_path LIKE 'my_ws/%'
UNION ALL
SELECT 'escaped my\_ws/%', string_agg(object_path, ', ' ORDER BY object_path)
  FROM object_attrs WHERE object_path LIKE 'my\_ws/%';
```

### Appendix 3: `a1_plans.sql`

```sql
-- A1: which prefix predicates can be served by object_attrs_path_pattern
-- (text_pattern_ops) with literal values. "Index Cond" = served as an index range;
-- "Filter" on an index scan = the index is only walked, not range-bounded.
\pset footer off
\pset tuples_only on
SELECT current_database();
SET enable_seqscan = off;   -- force the planner to show whether an index CAN bound the predicate
\echo '--- [seqscan off] escaped LIKE'
EXPLAIN (COSTS OFF) SELECT count(*) FROM object_attrs WHERE object_path LIKE 'ws/%';
\echo '--- [seqscan off] ~>=~ / ~<~'
EXPLAIN (COSTS OFF) SELECT count(*) FROM object_attrs WHERE object_path ~>=~ 'ws/' AND object_path ~<~ 'ws0';
\echo '--- [seqscan off] COLLATE "C" range'
EXPLAIN (COSTS OFF) SELECT count(*) FROM object_attrs WHERE object_path COLLATE "C" >= 'ws/' AND object_path COLLATE "C" < 'ws0';
\echo '--- [seqscan off] starts_with()'
EXPLAIN (COSTS OFF) SELECT count(*) FROM object_attrs WHERE starts_with(object_path, 'ws/');
\echo '--- [seqscan off] ^@'
EXPLAIN (COSTS OFF) SELECT count(*) FROM object_attrs WHERE object_path ^@ 'ws/';
RESET enable_seqscan;
\echo '--- [default] the same five, count(*)'
EXPLAIN (COSTS OFF) SELECT count(*) FROM object_attrs WHERE object_path LIKE 'ws/%';
EXPLAIN (COSTS OFF) SELECT count(*) FROM object_attrs WHERE object_path ~>=~ 'ws/' AND object_path ~<~ 'ws0';
EXPLAIN (COSTS OFF) SELECT count(*) FROM object_attrs WHERE object_path COLLATE "C" >= 'ws/' AND object_path COLLATE "C" < 'ws0';
EXPLAIN (COSTS OFF) SELECT count(*) FROM object_attrs WHERE starts_with(object_path, 'ws/');
EXPLAIN (COSTS OFF) SELECT count(*) FROM object_attrs WHERE object_path ^@ 'ws/';
\echo '--- [default] probe shape: exists a non-alice row under ws/ (there is none), LIKE'
EXPLAIN (ANALYZE, BUFFERS, COSTS OFF, TIMING OFF, SUMMARY OFF) SELECT 1 FROM object_attrs
  WHERE object_path LIKE 'ws/%' AND attrs->>'$owner' IS DISTINCT FROM 'alice' LIMIT 1;
\echo '--- [default] probe shape, ~>=~ / ~<~'
EXPLAIN (ANALYZE, BUFFERS, COSTS OFF, TIMING OFF, SUMMARY OFF) SELECT 1 FROM object_attrs
  WHERE object_path ~>=~ 'ws/' AND object_path ~<~ 'ws0' AND attrs->>'$owner' IS DISTINCT FROM 'alice' LIMIT 1;
\echo '--- with a dedicated (object_path COLLATE "C") btree'
CREATE INDEX object_attrs_path_c ON object_attrs (object_path COLLATE "C");
ANALYZE object_attrs;
SET enable_seqscan = off;
EXPLAIN (COSTS OFF) SELECT count(*) FROM object_attrs WHERE object_path COLLATE "C" >= 'ws/' AND object_path COLLATE "C" < 'ws0';
EXPLAIN (COSTS OFF) SELECT count(*) FROM object_attrs WHERE starts_with(object_path COLLATE "C", 'ws/');
EXPLAIN (COSTS OFF) SELECT count(*) FROM object_attrs WHERE object_path COLLATE "C" LIKE 'ws/%';
RESET enable_seqscan;
DROP INDEX object_attrs_path_c;
```

### Appendix 4: `a1_generic.sql`

```sql
-- A1 (second part): bound parameters under the plan cache, as sqlx uses them
-- (a named prepared statement, cached per connection, executed with Bind).
\pset footer off
\pset tuples_only on
SELECT current_database() || '  plan_cache_mode=' || current_setting('plan_cache_mode');
-- (a) LIKE $1, count shape
PREPARE p_like(text) AS SELECT count(*) FROM object_attrs WHERE object_path LIKE $1;
-- (b) ~>=~ $1 AND ~<~ $2, count shape
PREPARE p_pat(text, text) AS SELECT count(*) FROM object_attrs WHERE object_path ~>=~ $1 AND object_path ~<~ $2;
-- (c) the existing PgStore::query shape (pg/store.rs:353-389), no order_by/predicate/cursor
PREPARE p_query(text, bigint) AS SELECT object_path, attrs FROM object_attrs
  WHERE object_path LIKE $1 ORDER BY object_path ASC, object_path ASC LIMIT $2;
-- (d) a probe shape: LIMIT 1 existence check with an owner filter
PREPARE p_probe_like(text) AS SELECT 1 FROM object_attrs
  WHERE object_path LIKE $1 AND attrs->>'$owner' IS DISTINCT FROM 'alice' LIMIT 1;
PREPARE p_probe_pat(text, text) AS SELECT 1 FROM object_attrs
  WHERE object_path ~>=~ $1 AND object_path ~<~ $2 AND attrs->>'$owner' IS DISTINCT FROM 'alice' LIMIT 1;
-- five executions each (the plan cache builds custom plans for the first five)
\o /dev/null
EXECUTE p_like('ws/%'); EXECUTE p_like('ws/%'); EXECUTE p_like('ws/%'); EXECUTE p_like('ws/%'); EXECUTE p_like('ws/%');
EXECUTE p_pat('ws/', 'ws0'); EXECUTE p_pat('ws/', 'ws0'); EXECUTE p_pat('ws/', 'ws0'); EXECUTE p_pat('ws/', 'ws0'); EXECUTE p_pat('ws/', 'ws0');
EXECUTE p_query('ws/%', 51); EXECUTE p_query('ws/%', 51); EXECUTE p_query('ws/%', 51); EXECUTE p_query('ws/%', 51); EXECUTE p_query('ws/%', 51);
EXECUTE p_probe_like('ws/%'); EXECUTE p_probe_like('ws/%'); EXECUTE p_probe_like('ws/%'); EXECUTE p_probe_like('ws/%'); EXECUTE p_probe_like('ws/%');
EXECUTE p_probe_pat('ws/', 'ws0'); EXECUTE p_probe_pat('ws/', 'ws0'); EXECUTE p_probe_pat('ws/', 'ws0'); EXECUTE p_probe_pat('ws/', 'ws0'); EXECUTE p_probe_pat('ws/', 'ws0');
\o
\echo '=== 6th execution under plan_cache_mode=auto'
\echo '--- (a) LIKE $1'
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) EXECUTE p_like('ws/%');
\echo '--- (b) ~>=~ $1 AND ~<~ $2'
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) EXECUTE p_pat('ws/', 'ws0');
\echo '--- (c) PgStore::query shape'
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) EXECUTE p_query('ws/%', 51);
\echo '--- (d1) probe, LIKE $1'
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) EXECUTE p_probe_like('ws/%');
\echo '--- (d2) probe, ~>=~ $1 AND ~<~ $2'
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) EXECUTE p_probe_pat('ws/', 'ws0');
\echo '--- pg_prepared_statements after the 6th'
SELECT name || '  generic_plans=' || generic_plans || '  custom_plans=' || custom_plans
  FROM pg_prepared_statements ORDER BY name;
\echo '=== plan_cache_mode=force_generic_plan (what a generic plan looks like)'
SET plan_cache_mode = force_generic_plan;
\echo '--- (a) LIKE $1'
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) EXECUTE p_like('ws/%');
\echo '--- (b) ~>=~ $1 AND ~<~ $2'
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) EXECUTE p_pat('ws/', 'ws0');
\echo '--- (c) PgStore::query shape'
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) EXECUTE p_query('ws/%', 51);
\echo '--- (d1) probe, LIKE $1'
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) EXECUTE p_probe_like('ws/%');
\echo '--- (d2) probe, ~>=~ $1 AND ~<~ $2'
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) EXECUTE p_probe_pat('ws/', 'ws0');
RESET plan_cache_mode;
```

### Appendix 4b: `a1_generic2.sql`

```sql
-- A1 addendum: starts_with($1) / ^@ $1 as generic plans, and the UNNAMED extended-protocol
-- statement (psql \bind = Parse/Bind/Execute on the unnamed statement, as sqlx sends when
-- .persistent(false)), executed 7 times.
\pset footer off
\pset tuples_only on
SELECT current_database() || '  ' || current_setting('server_version');
SET plan_cache_mode = force_generic_plan;
PREPARE p_sw(text) AS SELECT count(*) FROM object_attrs WHERE starts_with(object_path, $1);
PREPARE p_caret(text) AS SELECT count(*) FROM object_attrs WHERE object_path ^@ $1;
\echo '--- generic: starts_with(object_path, $1)'
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) EXECUTE p_sw('ws/');
\echo '--- generic: object_path ^@ $1'
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) EXECUTE p_caret('ws/');
RESET plan_cache_mode;
\echo '--- unnamed statement via \bind, 7th execution: LIKE $1'
SELECT count(*) FROM object_attrs WHERE object_path LIKE $1 \bind 'ws/%' \g /dev/null
SELECT count(*) FROM object_attrs WHERE object_path LIKE $1 \bind 'ws/%' \g /dev/null
SELECT count(*) FROM object_attrs WHERE object_path LIKE $1 \bind 'ws/%' \g /dev/null
SELECT count(*) FROM object_attrs WHERE object_path LIKE $1 \bind 'ws/%' \g /dev/null
SELECT count(*) FROM object_attrs WHERE object_path LIKE $1 \bind 'ws/%' \g /dev/null
SELECT count(*) FROM object_attrs WHERE object_path LIKE $1 \bind 'ws/%' \g /dev/null
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) SELECT count(*) FROM object_attrs WHERE object_path LIKE $1 \bind 'ws/%' \g
```

### Appendix 5: `a3_order.sql`

```sql
-- A3: ORDER BY under the database collation versus byte order (COLLATE "C").
\pset footer off
SELECT current_database() AS db;
-- 1. The two #370 routes, as deployments.route would hold them.
SELECT string_agg(r, '  <  ' ORDER BY r) AS db_collation_order,
       string_agg(r, '  <  ' ORDER BY r COLLATE "C") AS byte_order
FROM (VALUES ('ws/1/{id}:x'), ('ws/{id}/p:x')) v(r);
-- 2. One character after a common prefix: rank of each under the db collation vs bytes.
WITH c(ch) AS (VALUES ('{'), ('}'), ('-'), ('_'), ('.'), ('/'), (':'), ('@'), ('~'),
                      ('0'), ('1'), ('9'), ('A'), ('Z'), ('a'), ('z'), ('é'))
SELECT string_agg(ch, ' ' ORDER BY 'p' || ch || 'q') AS db_collation_order,
       string_agg(ch, ' ' ORDER BY ('p' || ch || 'q') COLLATE "C") AS byte_order
FROM c;
-- 3. Pairs where punctuation-ignoring or case-folding would show up.
SELECT a, b, (a < b) AS db_lt, (a COLLATE "C" < b) AS byte_lt,
       CASE WHEN (a < b) = (a COLLATE "C" < b) THEN 'agree' ELSE 'DISAGREE' END AS verdict
FROM (VALUES ('ws/1/{id}:x', 'ws/{id}/p:x'),
             ('a-c', 'ab'), ('a_c', 'ab'), ('a.c', 'ab'), ('a{c', 'ab'),
             ('B', 'a'), ('Z', 'a'), ('a1', 'aA'), ('9', 'A'),
             ('docs/{id}:x', 'docs/1:x'), ('ws/a-b', 'ws/a_b'), ('ws/1', 'ws/{id}'),
             ('ws/p', 'ws/{id}'), ('ws/P', 'ws/p')) v(a, b);
```

### Appendix 6: `a4_setup.sql`

```sql
-- A4 setup: P = alice owns 100,000 rows under ws/; 50 other owners own 200,000 rows elsewhere.
\set ON_ERROR_STOP 1
DROP TABLE IF EXISTS object_attrs;
CREATE TABLE object_attrs (object_path text PRIMARY KEY, attrs jsonb NOT NULL);
CREATE INDEX object_attrs_path_pattern ON object_attrs (object_path text_pattern_ops);
INSERT INTO object_attrs
  SELECT 'c' || (g % 100) || '/' || g, jsonb_build_object('$owner', 'u' || (g % 50))
  FROM generate_series(1, 200000) g;
INSERT INTO object_attrs
  SELECT 'ws/a' || lpad(g::text, 6, '0'), '{"$owner":"alice"}' FROM generate_series(1, 100000) g;
-- the owner-first index the question asks about (owner lives in attrs->>'$owner')
CREATE INDEX object_attrs_owner_path ON object_attrs ((attrs->>'$owner'), object_path text_pattern_ops);
VACUUM ANALYZE object_attrs;
```

### Appendix 6b: `a4_probe.sql`

```sql
-- A4: "exists a row under ws/ whose owner is not alice (or is null)".
-- Run twice: once with no foreign row under ws/ (the common, worst case), once with
-- bob's single row ws/zzz present.
\pset footer off
\pset tuples_only on
SELECT current_setting('server_version') || '  foreign rows under ws/: ' ||
       (SELECT count(*) FROM object_attrs WHERE object_path ~>=~ 'ws/' AND object_path ~<~ 'ws0'
          AND attrs->>'$owner' IS DISTINCT FROM 'alice');
\echo '--- Q1 path-first index only (owner-first index dropped in this txn), owner as filter'
BEGIN;
DROP INDEX object_attrs_owner_path;
SET LOCAL enable_seqscan = off; SET LOCAL enable_bitmapscan = off;
EXPLAIN (ANALYZE, BUFFERS, COSTS OFF, TIMING OFF, SUMMARY OFF)
SELECT 1 FROM object_attrs
 WHERE object_path ~>=~ 'ws/' AND object_path ~<~ 'ws0'
   AND attrs->>'$owner' IS DISTINCT FROM 'alice' LIMIT 1;
ROLLBACK;
\echo '--- Q2 owner-first index only (path index dropped in this txn), single predicate owner <> alice'
BEGIN;
DROP INDEX object_attrs_path_pattern;
SET LOCAL enable_seqscan = off; SET LOCAL enable_bitmapscan = off;
EXPLAIN (ANALYZE, BUFFERS, COSTS OFF, TIMING OFF, SUMMARY OFF)
SELECT 1 FROM object_attrs
 WHERE object_path ~>=~ 'ws/' AND object_path ~<~ 'ws0'
   AND attrs->>'$owner' <> 'alice' LIMIT 1;
\echo '--- Q3 owner-first index only, split into owner < P, owner > P, owner IS NULL'
EXPLAIN (ANALYZE, BUFFERS, COSTS OFF, TIMING OFF, SUMMARY OFF)
SELECT 1 FROM (
  (SELECT 1 FROM object_attrs WHERE attrs->>'$owner' < 'alice'
     AND object_path ~>=~ 'ws/' AND object_path ~<~ 'ws0' LIMIT 1)
  UNION ALL
  (SELECT 1 FROM object_attrs WHERE attrs->>'$owner' > 'alice'
     AND object_path ~>=~ 'ws/' AND object_path ~<~ 'ws0' LIMIT 1)
  UNION ALL
  (SELECT 1 FROM object_attrs WHERE attrs->>'$owner' IS NULL
     AND object_path ~>=~ 'ws/' AND object_path ~<~ 'ws0' LIMIT 1)
) s LIMIT 1;
ROLLBACK;
\echo '--- Q3 again with both indexes present and default planner settings'
EXPLAIN (ANALYZE, BUFFERS, COSTS OFF, TIMING OFF, SUMMARY OFF)
SELECT 1 FROM (
  (SELECT 1 FROM object_attrs WHERE attrs->>'$owner' < 'alice'
     AND object_path ~>=~ 'ws/' AND object_path ~<~ 'ws0' LIMIT 1)
  UNION ALL
  (SELECT 1 FROM object_attrs WHERE attrs->>'$owner' > 'alice'
     AND object_path ~>=~ 'ws/' AND object_path ~<~ 'ws0' LIMIT 1)
  UNION ALL
  (SELECT 1 FROM object_attrs WHERE attrs->>'$owner' IS NULL
     AND object_path ~>=~ 'ws/' AND object_path ~<~ 'ws0' LIMIT 1)
) s LIMIT 1;
```

### Appendix 6c: `a4_cte.sql`

```sql
\pset footer off
\pset tuples_only on
DELETE FROM object_attrs WHERE object_path = 'ws/zzz';
SELECT current_setting('server_version') || '  foreign rows under ws/: ' ||
       (SELECT count(*) FROM object_attrs WHERE object_path ~>=~ 'ws/' AND object_path ~<~ 'ws0'
          AND attrs->>'$owner' IS DISTINCT FROM 'alice');
\echo '--- Q4 recursive-CTE loose index scan over owner > alice (owner-first index only)'
BEGIN;
DROP INDEX object_attrs_path_pattern;
SET LOCAL enable_seqscan = off; SET LOCAL enable_bitmapscan = off;
EXPLAIN (ANALYZE, BUFFERS, COSTS OFF, TIMING OFF, SUMMARY OFF)
WITH RECURSIVE o(owner) AS (
  (SELECT attrs->>'$owner' FROM object_attrs WHERE attrs->>'$owner' > 'alice' ORDER BY 1 LIMIT 1)
  UNION ALL
  SELECT (SELECT t.attrs->>'$owner' FROM object_attrs t WHERE t.attrs->>'$owner' > o.owner ORDER BY 1 LIMIT 1)
    FROM o WHERE o.owner IS NOT NULL
)
SELECT 1 FROM o WHERE o.owner IS NOT NULL AND EXISTS (
  SELECT 1 FROM object_attrs t WHERE t.attrs->>'$owner' = o.owner
     AND t.object_path ~>=~ 'ws/' AND t.object_path ~<~ 'ws0') LIMIT 1;
ROLLBACK;
```

### Appendix 7: `glibc226_range.sh`

Run as `docker run --rm -v <scratch>/glibc226_range.sh:/r.sh:ro amazonlinux:2 bash -c 'rpm -q glibc; bash /r.sh'`; `rpm -q glibc` printed `glibc-2.26-64.amzn2.0.6.x86_64`.

```sh
#!/bin/bash
# For each candidate path x: is 'ws/' <= x < 'ws0' under strcoll (sort -s with LC_ALL)?
lt() { # prints 1 if $1 sorts strictly before $2
  [ "$1" = "$2" ] && { echo 0; return; }
  first=$(printf '%s\n%s\n' "$1" "$2" | LC_ALL=$LOC sort | head -1)
  [ "$first" = "$1" ] && echo 1 || echo 0
}
desc=( 'ws/{id}' 'ws/}' 'ws/-a' 'ws/_a' 'ws/.a' 'ws/A' 'ws/Z' 'ws/a' 'ws/z' 'ws/~' 'ws/é' 'ws/0' 'ws/ ' 'ws/!' 'ws/:' 'ws/@' 'ws//' 'ws/' 'ws/1' 'ws/1999' 'ws/1/{id}:x' 'ws/{id}/p:x' )
sib=( 'ws' 'ws0' 'ws-archive' 'ws.x' 'ws_y' 'wsa' 'WS/1' 'ws:' 'ws 1' 'Ws/1' 'wś/1' )
for LOC in en_US.UTF-8 C; do
  miss=(); fp=()
  for x in "${desc[@]}"; do
    ge=$([ "$(lt "$x" 'ws/')" = 1 ] && echo 0 || echo 1); l=$(lt "$x" 'ws0')
    [ "$ge$l" = 11 ] || miss+=("$x")
  done
  for x in "${sib[@]}"; do
    ge=$([ "$(lt "$x" 'ws/')" = 1 ] && echo 0 || echo 1); l=$(lt "$x" 'ws0')
    [ "$ge$l" = 11 ] && fp+=("$x")
  done
  echo "LC_ALL=$LOC  descendants=${#desc[@]}  missed=${#miss[@]}: ${miss[*]}"
  echo "LC_ALL=$LOC  false positives=${#fp[@]}: ${fp[*]}"
done
```

### Appendix 8: `A5 scratch test diff (reverted, not committed)`

```diff
diff --git a/host/src/wasm_exec/deploy.rs b/host/src/wasm_exec/deploy.rs
index 6866793..6aab408 100644
--- a/host/src/wasm_exec/deploy.rs
+++ b/host/src/wasm_exec/deploy.rs
@@ -1083,4 +1083,59 @@ mod tests {
             "no llm import at all must never grant, regardless of kind"
         );
     }
+
+    /// SCRATCH (board researcher A5, restact#370) -- not for commit.
+    #[test]
+    fn scratch_a5_issue370_same_level_tie() {
+        let a = "ws/1/{id}:x";
+        let b = "ws/{id}/p:x";
+        for (label, order) in [("A-then-B", [a, b]), ("B-then-A", [b, a])] {
+            // FsStore: live node, then a fresh node over the same dir (restart /
+            // process-isolation worker rebuild).
+            let dir = tempfile::tempdir().expect("tempdir");
+            let store_a: Arc<dyn VerbStore> =
+                Arc::new(crate::store::FsStore::open(dir.path()).expect("open FsStore"));
+            let node_a = WasmtimeExecutor::new(store_a).expect("node A");
+            for r in order {
+                node_a
+                    .deploy(r, &wat::parse_str("(component)").unwrap(), opts(VerbKind::Action, false))
+                    .expect("deploy");
+            }
+            let live = node_a.resolve_defining_route("ws/1/p:x");
+            drop(node_a);
+            let store_b: Arc<dyn VerbStore> =
+                Arc::new(crate::store::FsStore::open(dir.path()).expect("reopen FsStore"));
+            let node_b = WasmtimeExecutor::new(store_b).expect("node B");
+            let rebuilt = node_b.resolve_defining_route("ws/1/p:x");
+            // MemStore: live node, then a second executor over the same store.
+            let mem: Arc<dyn VerbStore> = Arc::new(MemStore::new());
+            // A PEER node built BEFORE the deploys (empty registry), converging via
+            // per-route reload (the pg_notify path), then a full reload_all (the
+            // listener-reconnect path).
+            let peer = WasmtimeExecutor::new(mem.clone()).expect("peer node");
+            let m1 = WasmtimeExecutor::new(mem.clone()).expect("mem node 1");
+            for r in order {
+                m1.deploy(r, &wat::parse_str("(component)").unwrap(), opts(VerbKind::Action, false))
+                    .expect("deploy mem");
+            }
+            let mem_live = m1.resolve_defining_route("ws/1/p:x");
+            let m2 = WasmtimeExecutor::new(mem.clone()).expect("mem node 2");
+            let mem_rebuilt = m2.resolve_defining_route("ws/1/p:x");
+            for r in order {
+                peer.reload_route(r);
+            }
+            let peer_after_notify = peer.resolve_defining_route("ws/1/p:x");
+            peer.reload_all();
+            let peer_after_reload_all = peer.resolve_defining_route("ws/1/p:x");
+            eprintln!("A5 {label}: peer_after_notify={peer_after_notify:?} peer_after_reload_all={peer_after_reload_all:?}");
+            // Re-deploy the FIRST route on the live mem node (same code).
+            m1.deploy(order[0], &wat::parse_str("(component)").unwrap(), opts(VerbKind::Action, false))
+                .expect("redeploy");
+            let mem_after_redeploy = m1.resolve_defining_route("ws/1/p:x");
+            eprintln!(
+                "A5 {label}: fs_live={live:?} fs_rebuilt={rebuilt:?} mem_live={mem_live:?} \
+                 mem_rebuilt={mem_rebuilt:?} mem_live_after_redeploy_of_first={mem_after_redeploy:?}"
+            );
+        }
+    }
 }
```
