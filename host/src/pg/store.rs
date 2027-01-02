//! `PgStore`: the `Store` trait over PostgreSQL (ADR-0050).
//!
//! Every method bridges to the dedicated runtime via `PgBackend::block`. Records
//! are stored as `jsonb` of their existing serde forms, so a `DeploymentRecord` /
//! `RegistrationRecord` round-trips identically to the FsStore manifests (the
//! backward-compat the serde derives provide is preserved). Result ordering matches
//! the other stores (`ORDER BY` the key) so the rebuilt registry is deterministic.

use crate::store::AttrsExt;
use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::{Arc, LazyLock};

use crate::store::{
    deadline_check, loaded_row_size, nameable, page_from_sorted, prefix_upper_bound, sha256_hex, sort_value, Attrs,
    Cursor, DeclaredName, DeploymentRecord, GrantActor, GrantRecord, LeftOut, PageKey, Probe, Query, QueryRow,
    RegistrationRecord, Store, StoredDeclarations, UnknownKind, Want, ORDER_KEY_PREFIX_BYTES,
};
use futures_util::TryStreamExt;
use sqlx::Row;

use super::{to_io, PgBackend};

/// The most records one declaration read holds at once. A row of [`DECLARATIONS_SQL`] is at most about
/// 100 KB (256 names of 256 bytes).
const DECLARATION_BATCH: usize = 64;

/// The members of a record a declaration read needs, as one [`DeclarationRow`]. `jsonb_to_record`
/// decompresses the record once, and a `strict` path raises on a declaration without the member it names.
const DECLARATIONS_SQL: &str = "SELECT jsonb_build_object(
    'route', r.route,
    'owner', r.owner,
    'read', r.read,
    'names', jsonb_path_query_array(r.data_properties, 'strict $[*].name'),
    'scopes', jsonb_path_query_array(r.data_properties, 'strict $[*].scope'))
    FROM deployments AS t,
    LATERAL jsonb_to_record(t.record) AS r(route jsonb, owner jsonb, read jsonb, data_properties jsonb)
    WHERE t.route = ANY($1)";

/// Every member is required, so a row that lacks one is an error and never reads as declaring nothing.
#[derive(serde::Deserialize)]
struct DeclarationRow {
    route: String,
    owner: String,
    #[serde(deserialize_with = "crate::store::de_string_or_vec")]
    read: Vec<String>,
    names: Vec<String>,
    scopes: Vec<String>,
}

/// A record of another shape than the declaration read expects is the error any unreadable record is; a
/// data exception (SQLSTATE class 22) is how the query says so.
fn map_declaration_query_err(e: sqlx::Error) -> io::Error {
    match &e {
        sqlx::Error::Database(db) if db.code().is_some_and(|c| c.starts_with("22")) => {
            io::Error::other("invalid deployments record (schema mismatch)")
        }
        _ => to_io(e),
    }
}

/// ADR-0100 D10: `deployments()`/
/// `deployment()` deserialize a stored `jsonb` row via `serde_json::from_value`.
/// A `Category::Data` error (`invalid type`/`invalid value`/`missing field`)
/// Displays the offending scalar VERBATIM -- reachable via row corruption or the
/// schema drift a rolling upgrade produces (a newer node widens a `String`
/// field, an older node reads the row) -- and the record's strings are all
/// DEPLOYER-chosen: `route`, `owner`, the policy subjects, `allowed_calls`,
/// `imports`. That error reaches `restact.wasm`, a HOST target the exporter
/// does not exclude (`facade.rs`'s `TARGET_WASM` doc). `from_value` has no
/// line/column (it parses an already-decoded `Value`, not raw bytes), so the
/// substitute names no position, only the shape -- mirroring `secrets.rs`'s
/// `FileSecretsBackend::read_map` S-1 pattern. Every OTHER category (there are
/// none reachable from `from_value` today, but this stays defensive) keeps
/// `to_io`'s ordinary `Display` -- this substitution is for `Category::Data`
/// only, and never touches an actual `sqlx` query-execution error (the
/// `.map_err(to_io)` calls around the `SELECT`s above are untouched).
///
/// The reads of a whole record call it through [`map_deployment_row_err_naming`]. See
/// [`map_stored_row_err`] for the sibling used by every OTHER
/// `serde_json::from_value` call site in this file.
fn map_deployment_row_err(e: serde_json::Error) -> io::Error {
    if e.classify() == serde_json::error::Category::Data {
        io::Error::other("invalid deployments record (schema mismatch)")
    } else {
        to_io(e)
    }
}

/// [`map_deployment_row_err`] with the operator's next step, naming the record on the guest log when its kind is what
/// was refused. Call it outside the store's future, so the line is logged on the caller's thread.
fn map_deployment_row_err_naming(e: serde_json::Error, found: Option<UnknownKind>) -> io::Error {
    io::Error::other(match UnknownKind::refusal(&e, || found) {
        Some(detail) => format!(
            "invalid deployments record: {detail}; set that record's kind to 'function' or 'action', or restore \
             deployments from a backup"
        ),
        None => format!("{}; restore deployments from a backup", map_deployment_row_err(e)),
    })
}

/// A database whose last migration predates `identity_mode` says to run a node once, not "relation does not exist".
fn mode_table_err(e: sqlx::Error) -> io::Error {
    match &e {
        sqlx::Error::Database(d) if d.code().as_deref() == Some("42P01") => io::Error::other(
            "the database has no identity_mode table, so it has not been migrated by this build: start a restactd node on it once, then run this again",
        ),
        _ => to_io(e),
    }
}

/// R2-m2 (2026-09-24): `get_attrs`/the `query`
/// row mapper (object attrs) and `registrations()` (registration records)
/// were routed through [`map_deployment_row_err`] too, so a corrupt object-
/// attrs or registration row was misreported as "invalid deployments
/// record (schema mismatch)" -- an operator chasing a corrupt attrs row was
/// told it is a deployments record. This sibling takes the record's own
/// `kind` (`"object"` or `"registration"`, the caller's choice, one per
/// call site) and never emits "deployments" text. Same `Category::Data`-
/// only, position-free substitution as `map_deployment_row_err`; every
/// other category keeps `to_io`'s ordinary `Display`.
///
/// (The filesystem store, `FsStore`, keeps its OWN, unrelated position-only
/// mapping keyed on line/column -- round 1's "one shared mapper" wording
/// covering both stores was corrected in the same ruling; `FsStore::get_attrs`
/// is unaffected by either mapper here.)
fn map_stored_row_err(e: serde_json::Error, kind: &str) -> io::Error {
    if e.classify() == serde_json::error::Category::Data {
        io::Error::other(format!("invalid {kind} record (schema mismatch)"))
    } else {
        to_io(e)
    }
}

/// The foreign-descendant probe (one bounded statement). `$1` = X + "/", `$2` = X + "0" (the
/// byte after `/`), `$3` = the writer's subject (NULL = every descendant is foreign), `$4` = the
/// bound. The pattern operators and `ORDER BY ... USING ~<~` keep the range on
/// `object_attrs_path_pattern` and the order bytewise. A row is foreign when it has no `$owner`,
/// is owned by `anonymous`, or by anyone but `$3`; the first foreign row (by path) wins, else the
/// `n = $4` row means the bound was reached.
#[cfg_attr(not(test), allow(dead_code))] // the ancestry guard calls the probe in the next step
pub(super) const PROBE_FOREIGN_DESCENDANT_SQL: &str = "SELECT n, is_foreign, object_path, owner FROM (SELECT row_number() OVER () AS n, object_path, (CASE WHEN jsonb_typeof(attrs->'$owner') = 'string' THEN attrs->>'$owner' END) AS owner, ($3::text IS NULL OR ((CASE WHEN jsonb_typeof(attrs->'$owner') = 'string' THEN attrs->>'$owner' END)) IS NULL OR ((CASE WHEN jsonb_typeof(attrs->'$owner') = 'string' THEN attrs->>'$owner' END)) = 'anonymous' OR ((CASE WHEN jsonb_typeof(attrs->'$owner') = 'string' THEN attrs->>'$owner' END)) <> $3::text) AS is_foreign FROM (SELECT object_path, attrs FROM object_attrs WHERE object_path ~>=~ $1 AND object_path ~<~ $2 ORDER BY object_path USING ~<~ LIMIT $4) s) w WHERE is_foreign OR n = $4 ORDER BY n LIMIT 1";

/// The parent of a key: the key minus its last `/segment` (NULL for a key with no `/`). The index of
/// migration 0021 is built on this expression, and the planner uses an expression index only when the
/// query holds the same expression, so the migration and the page query below must not drift from it.
macro_rules! children_parent_expr {
    () => {
        "CASE WHEN strpos(object_path, '/') > 0 THEN left(object_path, length(object_path) - strpos(reverse(object_path), '/')) END"
    };
}

/// One page of the direct children of a parent: `$1` = the parent, `$2` = the lower bound (exclusive,
/// never below `parent/`, which also drops a stored `parent/` key), `$3` = the page size. The partial
/// predicate is repeated so the planner can prove migration 0021's index applies; it also holds the
/// 1,024-byte path cap every store applies (the assert below only pins the cap's value, so a change to
/// the cap must edit this literal and the migration's predicate with it, the latter by a new migration
/// once 0021 has shipped). The index supplies the order, so there is no Sort.
pub(super) const CHILDREN_PAGE_SQL: &str = concat!(
    "SELECT object_path FROM object_attrs WHERE (",
    children_parent_expr!(),
    ") = $1 AND octet_length(object_path) <= 1024 AND object_path ~>~ $2 ORDER BY object_path USING ~<~ LIMIT $3"
);
// The SQL's literal 1024 and the migration's partial predicate are this cap; Mem and Fs apply the constant.
const _: () = assert!(crate::wasm_exec::MAX_OBJECT_PATH_BYTES == 1024);

/// One positional bind of a built query: the SQL text names it `$n` for `binds[n - 1]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum BindValue {
    Text(String),
    Int(i64),
}

/// A PostgreSQL text parameter cannot hold U+0000 (ADR-0140: nothing stored does), so a read
/// parameter carrying one matches nothing, as on Mem and Fs, rather than failing the bind.
pub(super) fn has_nul(s: &str) -> bool {
    s.contains('\0')
}

/// True when a NUL in the prefix, predicate or cursor means no stored object can match.
/// An order-by key with a NUL is not here: it orders as an absent key (see `build_query`).
pub(super) fn query_matches_nothing(q: &Query) -> bool {
    has_nul(&q.prefix)
        || q.predicate.as_ref().is_some_and(|(k, v)| has_nul(k) || has_nul(v))
        || q.cursor.as_ref().is_some_and(|c| has_nul(&c.path) || has_nul(&c.order_value))
}

/// The SQL and binds of one [`Query`], in placeholder order (`binds[i]` is `$(i+1)`).
#[derive(Debug)]
pub(super) struct BuiltQuery {
    pub sql: String,
    pub binds: Vec<BindValue>,
}

/// The first statement of a load asks for this many records, and each later one for twice the one before.
const FIRST_STATEMENT: usize = crate::store::ONE_MOMENT_ROWS;

#[cfg(test)]
thread_local! {
    static STATEMENT_SIZES: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
thread_local! {
    static READ_TRIPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static WHOLE_RULES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ROWS_BESIDE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static RULES_ASKED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The requests for rules on this thread that asked for an object's row too.
#[cfg(test)]
pub(crate) fn rows_beside() -> usize {
    ROWS_BESIDE.get()
}

/// The whole records read on this thread for their rules.
#[cfg(test)]
pub(crate) fn whole_rules() -> usize {
    WHOLE_RULES.get()
}

/// How many paths this thread has asked for the access rules of.
#[cfg(test)]
pub(crate) fn rules_asked() -> usize {
    RULES_ASKED.get()
}

/// The record and rule reads this thread has sent.
#[cfg(test)]
pub(crate) fn read_trips() -> usize {
    READ_TRIPS.get()
}

#[cfg(test)]
fn note_read_trip() {
    READ_TRIPS.set(READ_TRIPS.get() + 1);
}

/// How many paths each load statement of this thread asked for, since the last call.
#[cfg(test)]
pub(crate) fn take_statement_sizes() -> Vec<usize> {
    STATEMENT_SIZES.with(|s| s.take())
}

/// The records of `$1`, in its order; a path with no record has no row. Each record is looked up by key after
/// the order is fixed, so no sort carries it.
const LOAD_SQL: &str = "SELECT k.object_path, o.attrs FROM unnest($1::text[]) WITH ORDINALITY AS k(object_path, n) \
    JOIN LATERAL (SELECT attrs FROM object_attrs a WHERE a.object_path = k.object_path OFFSET 0) o ON true ORDER BY k.n";

/// [`LOAD_SQL`] for a load that names its members. Of each record: the `$` members and those in `$2` as one
/// object, and each other name with whether its value is the subject `$3` or a list holding it. `@>` is asked of
/// strings and lists only, and never `?`, which matches object keys too. A record that is no object comes back
/// as it is, to fail its decode. `#> '{}'` unpacks the stored record once; without it each use unpacks it again.
const LOAD_ONLY_SQL: &str = "SELECT k.object_path, \
    (CASE WHEN jsonb_typeof(o.attrs) = 'object' THEN r.kept ELSE o.attrs END)::text, r.left_out::text \
    FROM unnest($1::text[]) WITH ORDINALITY AS k(object_path, n) \
    JOIN LATERAL (SELECT attrs #> '{}' AS attrs FROM object_attrs a WHERE a.object_path = k.object_path OFFSET 0) o ON true \
    CROSS JOIN LATERAL (SELECT \
    COALESCE(jsonb_object_agg(m.key, m.value) FILTER (WHERE m.asked), '{}') AS kept, \
    COALESCE(jsonb_object_agg(m.key, COALESCE(jsonb_typeof(m.value) IN ('string', 'array') \
    AND m.value @> to_jsonb($3::text), false)) FILTER (WHERE NOT m.asked), '{}') AS left_out \
    FROM (SELECT e.key, e.value, starts_with(e.key, '$') OR e.key = ANY($2::text[]) AS asked \
    FROM jsonb_each(CASE WHEN jsonb_typeof(o.attrs) = 'object' THEN o.attrs ELSE '{}' END) e) m) r \
    ORDER BY k.n";

/// The `$policy`, the `$owner` and the seeding mark of each record of `$1`. The whole record comes in their place where
/// that policy can hold a `prop:` matcher, whose property is then needed too, and where the record is no object, to fail its decode. That is for
/// `$2` alone, which the walk judges next: another such record, or one with a rule over `$3` bytes, is only marked.
const RULE_SQL: &str = "SELECT r.object_path, m.later, \
    CASE WHEN NOT m.later AND NOT w.whole THEN r.attrs->'$policy' END, \
    CASE WHEN NOT m.later AND NOT w.whole THEN r.attrs->'$owner' END, \
    CASE WHEN NOT m.later AND w.whole THEN r.attrs END, \
    CASE WHEN NOT m.later AND NOT w.whole THEN r.attrs->'$seeded' END \
    FROM (SELECT object_path, attrs #> '{}' AS attrs FROM object_attrs WHERE object_path = ANY($1::text[]) OFFSET 0) r \
    CROSS JOIN LATERAL (SELECT COALESCE(jsonb_typeof(r.attrs) <> 'object' OR strpos(r.attrs->>'$policy', 'prop:') > 0 \
    OR strpos(r.attrs->>'$policy', chr(92)) > 0, false) AS whole OFFSET 0) w \
    CROSS JOIN LATERAL (SELECT r.object_path <> $2 AND (w.whole OR COALESCE(octet_length(r.attrs->>'$policy'), 0) \
    + COALESCE(octet_length(r.attrs->>'$owner'), 0) > $3) AS later OFFSET 0) m";

/// [`RULE_SQL`], and the whole record of `$4` as a row without a path. One statement, so all of it is from one snapshot.
static RULE_BESIDE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{RULE_SQL} UNION ALL SELECT NULL::text, false, NULL::jsonb, NULL::jsonb, attrs, NULL::jsonb \
         FROM object_attrs WHERE object_path = $4"
    )
});

/// The longest rule that is read before the walk reaches its record.
const MAX_AHEAD_BYTES: i32 = 16 * 1024;

/// The rule of a row of [`RULE_SQL`] that came without its whole record.
fn rule_row(row: &sqlx::postgres::PgRow) -> io::Result<Attrs> {
    let mut rule = Attrs::new();
    for (name, at) in [("$policy", 2), ("$owner", 3), (crate::policy::SEEDED_ATTR, 5)] {
        if let Some(value) = row.try_get(at).map_err(to_io)? {
            rule.insert(name.to_string(), value);
        }
    }
    Ok(rule)
}

/// One row of [`LOAD_ONLY_SQL`], its kept members decoded once.
fn reduced_row(row: &sqlx::postgres::PgRow) -> io::Result<(Attrs, LeftOut)> {
    let kept: &str = row.try_get(1).map_err(to_io)?;
    let attrs = serde_json::from_str(kept).map_err(|e| map_stored_row_err(e, "object"))?;
    let left_out: &str = row.try_get(2).map_err(to_io)?;
    let left_out = serde_json::from_str(left_out).map_err(|e| map_stored_row_err(e, "object"))?;
    Ok((attrs, LeftOut(left_out)))
}

/// One row of the property-order key statement. A string past the bound comes as its prefix and digest.
fn page_key(row: &sqlx::postgres::PgRow) -> io::Result<PageKey> {
    let path: String = row.try_get(0).map_err(to_io)?;
    let rank: i32 = row.try_get(1).map_err(to_io)?;
    let rank = u8::try_from(rank).map_err(io::Error::other)?;
    let value = match rank {
        1 => {
            let head: String = row.try_get(2).map_err(to_io)?;
            head[..head.floor_char_boundary(ORDER_KEY_PREFIX_BYTES)].to_string()
        }
        2 | 3 => {
            let v: Option<serde_json::Value> = row.try_get(4).map_err(to_io)?;
            sort_value(v.as_ref()).1
        }
        _ => String::new(),
    };
    let digest: Option<Vec<u8>> = row.try_get(3).map_err(to_io)?;
    let digest = digest.map(<[u8; 32]>::try_from).transpose().map_err(|_| io::Error::other("sort key digest"))?;
    Ok(PageKey { path, rank, value, digest })
}

/// Build the SQL for [`PgStore::query`]. Every comparison and ordering is BYTEWISE
/// (`text_pattern_ops` operators, `~<~` and friends), so the order is the same byte order
/// the in-memory and filesystem stores produce and the prefix range is served by
/// `object_attrs_path_pattern` even under a generic plan (restact#378).
pub(super) fn build_query(q: &Query) -> BuiltQuery {
    build_select(q, None)
}

/// [`build_query`], or with `keys_of` the statement of [`PgStore::page_keys`] for a page of that many rows
/// (`q.limit` being what to fetch): its rows in its order, as keys instead of records. An empty prefix leaves out the
/// host's own `@` keys.
fn build_select(q: &Query, keys_of: Option<usize>) -> BuiltQuery {
    let mut binds: Vec<BindValue> = Vec::new();
    let ph = |binds: &mut Vec<BindValue>, v: BindValue| -> String {
        binds.push(v);
        format!("${}", binds.len())
    };
    // The operator tokens are constants chosen by `q.descending`.
    let (lt, gt) = if q.descending { ("~>~", "~<~") } else { ("~<~", "~>~") };
    // The clauses after `WHERE true`.
    let mut sql = String::new();
    if !q.prefix.is_empty() {
        let lo = ph(&mut binds, BindValue::Text(q.prefix.clone()));
        sql.push_str(&format!(" AND object_path ~>=~ {lo}"));
        if let Some(hi) = prefix_upper_bound(&q.prefix) {
            let hi = ph(&mut binds, BindValue::Text(hi));
            sql.push_str(&format!(" AND object_path ~<~ {hi}"));
        }
    }
    // ADR-0136 D4: the sort key is (type rank, within-rank value, path); `K` is the order-by
    // property name, bound once. Rank 1 is strings and absent, 2 numbers, 3 booleans, 4/5 containers.
    // An order key holding U+0000 names a property no object has (ADR-0140): it is never bound
    // and reads as an absent property, which is how Mem and Fs order it.
    let ord_k: Option<(String, String)> = q.order_by.as_ref().map(|col| {
        if has_nul(col) {
            ("NULL::jsonb".to_string(), "NULL::text".to_string())
        } else {
            let k = ph(&mut binds, BindValue::Text(col.clone()));
            (format!("(attrs->{k})"), format!("(attrs->>{k})"))
        }
    });
    let (rank, txt, num, bol) = match &ord_k {
        Some((kj, kt)) => (
            format!("(CASE jsonb_typeof({kj}) WHEN 'number' THEN 2 WHEN 'boolean' THEN 3 WHEN 'array' THEN 4 WHEN 'object' THEN 5 ELSE 1 END)"),
            format!("(CASE WHEN jsonb_typeof({kj}) = 'string' THEN {kt} ELSE '' END)"),
            format!("(CASE WHEN jsonb_typeof({kj}) = 'number' THEN ({kt})::numeric END)"),
            format!("(CASE WHEN jsonb_typeof({kj}) = 'boolean' THEN ({kt})::boolean END)"),
        ),
        None => (String::new(), String::new(), String::new(), String::new()),
    };
    if let Some((k, v)) = &q.predicate {
        let kp = ph(&mut binds, BindValue::Text(k.clone()));
        let vp = ph(&mut binds, BindValue::Text(v.clone()));
        // D4 equality: a string matches byte for byte; a non-string matches when the literal parses
        // as JSON and the values are jsonb-equal. A literal that is not JSON can match no
        // non-string, so it keeps the plain (index-friendly) text comparison.
        let parsed = serde_json::from_str::<serde_json::Value>(v)
            .ok()
            .and_then(|p| crate::canonical_json::normalize_value(p).ok())
            .map(|p| crate::canonical_json::canonical_json(&p));
        match parsed {
            Some(pj) => {
                let pp = ph(&mut binds, BindValue::Text(pj));
                sql.push_str(&format!(
                    " AND ((jsonb_typeof(attrs->{kp}) = 'string' AND attrs->>{kp} = {vp}) OR (jsonb_typeof(attrs->{kp}) <> 'string' AND attrs->{kp} = ({pp}::text)::jsonb))"
                ));
            }
            None => sql.push_str(&format!(" AND attrs->>{kp} = {vp}")),
        }
    }
    if let Some(cur) = &q.cursor {
        let cp = ph(&mut binds, BindValue::Text(cur.path.clone()));
        if q.order_by.is_some() {
            let cmp = if q.descending { "<" } else { ">" };
            let r = cur.rank;
            let cv = ph(&mut binds, BindValue::Text(cur.order_value.clone()));
            let tie = format!("object_path {gt} {cp}");
            let within = match r {
                2 => {
                    let n = format!("({cv}::text)::numeric");
                    format!("({num} {cmp} {n} OR ({num} = {n} AND {tie}))")
                }
                3 => {
                    let b = format!("({cv}::text)::boolean");
                    format!("({bol} {cmp} {b} OR ({bol} = {b} AND {tie}))")
                }
                4 | 5 => tie,
                _ => format!("({txt} {gt} {cv} OR ({txt} = {cv} AND {tie}))"),
            };
            sql.push_str(&format!(" AND ({rank} {cmp} {r} OR ({rank} = {r} AND {within}))"));
        } else {
            sql.push_str(&format!(" AND object_path {gt} {cp}"));
        }
    }
    // Keys of the whole store are its objects': the host's own, which start with `@`, are left out.
    let own_left_out = keys_of.is_some() && q.prefix.is_empty();
    let (own, rest) = crate::store::INTERNAL_KEYS;
    let (below, above) = (format!("object_path ~<~ '{own}'"), format!("object_path ~>=~ '{rest}'"));
    let mut order = String::new();
    if q.order_by.is_some() {
        if own_left_out {
            sql.push_str(&format!(" AND ({below} OR {above})"));
        }
        let c = if q.descending { ">" } else { "<" };
        order.push_str(&format!(
            " ORDER BY {rank} USING {c}, {txt} USING {lt}, {num} USING {c}, {bol} USING {c}, object_path USING {lt}"
        ));
    } else {
        order.push_str(&format!(" ORDER BY object_path USING {lt}"));
    }
    if q.limit > 0 {
        let l = ph(&mut binds, BindValue::Int(q.limit as i64));
        order.push_str(&format!(" LIMIT {l}"));
    }
    if own_left_out && q.order_by.is_none() {
        // A range of the index on each side of those keys. As one condition it would be a filter, which walks them.
        let side = |range: &str| format!("(SELECT object_path FROM object_attrs WHERE true{sql} AND {range}{order})");
        let sql = format!("SELECT object_path FROM ({} UNION ALL {}) k{order}", side(&below), side(&above));
        return BuiltQuery { sql, binds };
    }
    let columns = match (keys_of, &ord_k) {
        (None, _) => "object_path, attrs".to_string(),
        (Some(_), None) => "object_path".to_string(),
        (Some(_), Some((kj, _))) => format!(
            "object_path, {rank} AS r, {txt} AS t, (CASE WHEN jsonb_typeof({kj}) IN ('number', 'boolean') THEN {kj} END) AS v"
        ),
    };
    let mut sql = format!("SELECT {columns} FROM object_attrs WHERE true{sql}{order}");
    if let (Some(page), Some(_)) = (keys_of, &ord_k) {
        // Cut after the sort and the limit. The whole string comes back for the page's last row only.
        let max = ORDER_KEY_PREFIX_BYTES;
        let last = ph(&mut binds, BindValue::Int(page as i64));
        sql = format!(
            "SELECT object_path, r, left(t, {max}), \
             CASE WHEN octet_length(t) > {max} THEN sha256(convert_to(t, 'UTF8')) END, v, \
             CASE WHEN n = {last} AND octet_length(t) > {max} THEN t END \
             FROM (SELECT s.*, row_number() OVER () AS n FROM ({sql}) s) w ORDER BY n"
        );
    }
    BuiltQuery { sql, binds }
}

/// Durable, shareable storage backed by PostgreSQL. Implements the same `Store`
/// trait as `FsStore`/`MemStore`, so every existing call site works unchanged; a
/// multi-node deployment points all nodes at one database.
pub struct PgStore {
    backend: Arc<PgBackend>,
    /// The per-owner creation cap, fixed at construction (`None`: no cap).
    object_cap: Option<u64>,
    /// The per-owner stored-bytes cap, fixed at construction (`None`: no cap).
    storage_cap: Option<u64>,
    /// The kill point of the next `release_blob_pins` (test-only).
    #[cfg(test)]
    release_kill: Arc<ReleaseKillSlot>,
}

#[cfg(test)]
type ReleaseKillSlot = std::sync::Mutex<Option<(ReleaseKillPoint, Box<dyn FnOnce(i32) + Send>)>>;

/// Where a test ends a `release_blob_pins` as a SIGKILL would (cfg(test)). The armed closure gets the
/// backend pid of the connection the release holds there and kills it server-side; the release then
/// returns without running any further statement or cleanup.
#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ReleaseKillPoint {
    BeforePinDelete,
    AfterPinDelete,
    AfterReclaim,
}

/// The charge rule of `crate::store::row_charge` as a SQL expression over a column named `attrs`
/// (ADR-0152 D1; migration 0018 seeds with the same text). S1 runs both over one vector table.
pub(crate) const ROW_CHARGE_SQL: &str = "CASE WHEN jsonb_typeof(attrs->'$owner') = 'string' \
      AND jsonb_typeof(attrs->'$blob') = 'string' \
      AND (attrs->>'$blob-size') ~ '^[0-9]{1,18}$' \
     THEN (attrs->>'$blob-size')::bigint ELSE 0 END";

/// Deletes one row and credits its owner. Both changes are CTEs because PostgreSQL locks a prepared statement's
/// top-level table before those of its CTEs, and the row's table comes first in the reset's `TRUNCATE`.
/// `ON CONFLICT` also reaches a counts row committed while the delete waited, which an `UPDATE` misses.
/// `held` reads the tally from the locked row, since a plain read sees it as it was before the wait. The
/// `INSERT` names `held` in its `WHERE` so that the read comes before the change.
/// `only`: a further condition on the row.
pub(super) fn delete_attrs_sql(only: &str) -> String {
    format!(
        "WITH gone AS (DELETE FROM object_attrs WHERE object_path = $1{only} \
         RETURNING (CASE WHEN jsonb_typeof(attrs->'$owner') = 'string' THEN attrs->>'$owner' END) AS owner, \
                   ({ROW_CHARGE_SQL}) AS charge), \
         held AS (SELECT n, bytes FROM object_counts WHERE owner = (SELECT owner FROM gone) FOR UPDATE), \
         credit AS (INSERT INTO object_counts AS c (owner, n, bytes) \
                    SELECT owner, 0, 0 FROM gone WHERE owner IS NOT NULL AND (SELECT count(*) FROM held) >= 0 \
                    ON CONFLICT (owner) DO UPDATE SET n = GREATEST(c.n - 1, 0), \
                           bytes = GREATEST(c.bytes - (SELECT charge FROM gone), 0) \
                    RETURNING (SELECT n FROM held) AS n, \
                              (SELECT bytes FROM held) AS bytes, \
                              (SELECT charge FROM gone) AS charge) \
         SELECT n, bytes, charge FROM credit"
    )
}

/// A `host_keys.key` value as 32 bytes (the table's CHECK already guarantees the length).
fn host_key_32(v: &[u8]) -> io::Result<zeroize::Zeroizing<[u8; 32]>> {
    let mut out = zeroize::Zeroizing::new([0u8; 32]);
    if v.len() != 32 {
        return Err(io::Error::other("page-token key: stored key is not 32 bytes"));
    }
    out.copy_from_slice(v);
    Ok(out)
}

impl PgStore {
    /// Whether a row that has an owner was deleted: where `read` is given, only while the row is still that.
    fn delete_row(&self, object_path: &str, read: Option<serde_json::Value>) -> io::Result<bool> {
        let pool = self.backend.pool();
        let key = object_path.to_string();
        let (gone, drifted) = self.backend.block(async move {
            // The "before" values are absent for a counts row this statement stored or could not see at its start.
            let sql = delete_attrs_sql(if read.is_some() { " AND attrs = $2" } else { "" });
            let mut delete = sqlx::query_as(sqlx::AssertSqlSafe(sql)).bind(&key);
            if let Some(read) = &read {
                delete = delete.bind(read);
            }
            let before: Option<(Option<i64>, Option<i64>, i64)> = delete.fetch_optional(&pool).await.map_err(to_io)?;
            let drifted = before.is_some_and(|(n, b, c)| n.is_some_and(|n| n < 1) || b.is_some_and(|b| b < c));
            Ok((before.is_some(), drifted))
        })?;
        if drifted {
            warn_count_drift();
        }
        Ok(gone)
    }

    /// The routes a declaration read visits, listed from the route index alone.
    fn declaration_routes(&self, prefixes: &[String], keep: &dyn Fn(&str) -> bool) -> io::Result<Vec<String>> {
        let mut routes = Vec::new();
        if prefixes.is_empty() {
            let pool = self.backend.pool();
            routes = self.backend.block(async move {
                sqlx::query_scalar::<_, String>("SELECT route FROM deployments ORDER BY route USING ~<~")
                    .fetch_all(&pool)
                    .await
                    .map_err(to_io)
            })?;
        }
        for prefix in prefixes {
            routes.extend(self.deployment_routes(prefix, None)?);
        }
        routes.retain(|r| keep(r));
        Ok(routes)
    }

    /// A `host_keys` row by name, `None` when absent.
    fn load_host_key(&self, name: &'static str) -> io::Result<Option<zeroize::Zeroizing<[u8; 32]>>> {
        let pool = self.backend.pool();
        self.backend.block(async move {
            let got: Option<Vec<u8>> = sqlx::query_scalar("SELECT key FROM host_keys WHERE name = $1")
                .bind(name)
                .fetch_optional(&pool)
                .await
                .map_err(to_io)?;
            got.map(|v| host_key_32(&zeroize::Zeroizing::new(v))).transpose()
        })
    }

    /// Insert a `host_keys` row, or overwrite it when `replace`.
    fn put_host_key(&self, name: &'static str, key: &[u8; 32], replace: bool) -> io::Result<()> {
        let pool = self.backend.pool();
        let key = zeroize::Zeroizing::new(key.to_vec());
        let sql = if replace {
            "INSERT INTO host_keys (name, key) VALUES ($1, $2) ON CONFLICT (name) DO UPDATE SET key = EXCLUDED.key"
        } else {
            "INSERT INTO host_keys (name, key) VALUES ($1, $2) ON CONFLICT (name) DO NOTHING"
        };
        self.backend.block(async move {
            sqlx::query(sql).bind(name).bind(&key[..]).execute(&pool).await.map_err(to_io)?;
            Ok(())
        })
    }

    /// Build over an already-connected backend, so the store + coordinator share one
    /// runtime + pool (the `pg::connect` path), with a per-owner object cap fixed for the
    /// store's life (`None`: no cap).
    pub(crate) fn from_backend_with_object_cap(backend: Arc<PgBackend>, object_cap: Option<u64>) -> Self {
        Self::from_backend_with_caps(backend, object_cap, None)
    }

    /// [`Self::from_backend_with_object_cap`] with the per-owner stored-bytes cap too.
    pub(crate) fn from_backend_with_caps(
        backend: Arc<PgBackend>,
        object_cap: Option<u64>,
        storage_cap: Option<u64>,
    ) -> Self {
        Self {
            backend,
            object_cap,
            storage_cap,
            #[cfg(test)]
            release_kill: Arc::default(),
        }
    }

    /// End the next `release_blob_pins` at `point` (test-only): `kill` is given the pid of the release's
    /// connection and the release then fails without another statement.
    #[cfg(test)]
    pub(crate) fn kill_next_release_at(&self, point: ReleaseKillPoint, kill: Box<dyn FnOnce(i32) + Send>) {
        *self.release_kill.lock().unwrap_or_else(|e| e.into_inner()) = Some((point, kill));
    }

    /// One write set in one transaction, the counts moving with the rows. A write that moves no count is
    /// tried first without that work ([`short_list_sql`] for a small list, whose blobs must stay too). Otherwise the old owners are read
    /// with the rows locked, the net per-owner change is checked against the object and storage caps
    /// (each skipped when `None`) and applied to `object_counts` in ascending owner order (so two writers never wait
    /// on each other in a cycle), and only then are the rows upserted. A refusal rolls back with
    /// nothing written. `fresh`: `AlreadyExists` when any of the paths has a row.
    fn write_rows(
        &self,
        writes: &[(String, crate::store::Attrs)],
        deletes: &[String],
        caps: (Option<u64>, Option<u64>),
        fresh: bool,
    ) -> io::Result<()> {
        let (cap, storage_cap) = caps;
        // Pre-serialize: the spawned future must be `'static` (the cross-runtime bridge).
        // Each row: path, owner, the bytes it charges that owner (ADR-0152 D1), the value.
        let rows: Vec<WriteRow> = writes
            .iter()
            .map(|(k, a)| {
                let charge = i64::try_from(crate::store::row_charge(a)).unwrap_or(i64::MAX);
                serde_json::to_value(a)
                    .map(|v| (k.clone(), a.str_of("$owner").map(String::from), charge, v))
                    .map_err(to_io)
            })
            .collect::<io::Result<_>>()?;
        let pool = self.backend.pool();
        let deletes: Vec<String> = deletes.to_vec();
        let drifted = self.backend.block(async move {
            // A repeat write by the owner the row already has moves no count: one statement, no
            // transaction. The WHERE is judged on the locked row, so a racing owner change makes
            // it match nothing and the write falls through to the full path below.
            if let ([(key, owner, charge, value)], true, false) = (rows.as_slice(), deletes.is_empty(), fresh) {
                // The old row must charge the same bytes too, else the owner's tally moves.
                let updated = sqlx::query(sqlx::AssertSqlSafe(format!(
                    "UPDATE object_attrs SET attrs = $2 WHERE object_path = $1 AND {}",
                    same_tally_sql("$3::text", "$4::bigint")
                )))
                .bind(key)
                .bind(value)
                .bind(owner)
                .bind(*charge)
                .execute(&pool)
                .await
                .map_err(map_blob_write_err)?;
                if updated.rows_affected() == 1 {
                    return Ok(false);
                }
            }
            // The same for a small list, whose rows are all stored or none: a row that does not match, or is not
            // there, sends the whole set down the full path.
            if deletes.is_empty() && !fresh && is_short_list(&rows) {
                let paths: Vec<String> = rows.iter().map(|r| r.0.clone()).collect();
                let owners: Vec<Option<String>> = rows.iter().map(|r| r.1.clone()).collect();
                let charges: Vec<i64> = rows.iter().map(|r| r.2).collect();
                let values: Vec<serde_json::Value> = rows.iter().map(|r| r.3.clone()).collect();
                let mut tx = pool.begin().await.map_err(to_io)?;
                let updated = sqlx::query(sqlx::AssertSqlSafe(short_list_sql()))
                    .bind(&paths)
                    .bind(&values)
                    .bind(&owners)
                    .bind(&charges)
                    .execute(&mut *tx)
                    .await
                    .map_err(map_blob_write_err)?;
                if updated.rows_affected() == rows.len() as u64 {
                    tx.commit().await.map_err(to_io)?;
                    return Ok(false);
                }
                tx.rollback().await.map_err(to_io)?;
            }
            let mut drifted = false;
            let mut tx = pool.begin().await.map_err(to_io)?;
            let keys: Vec<String> = rows.iter().map(|(k, _, _, _)| k.clone()).chain(deletes.iter().cloned()).collect();
            // A path with no row yet has nothing to lock, so a racing creator could slip in between the
            // read below and the upsert and hand the trigger an old blob that was not locked here. These
            // transaction locks, in hash order and before anything else, keep creators of a path in turn.
            // A deleted shared-scope row needs none: it has no owner and no blob to miscount, its writers hold
            // the anchor's coordinator lock, and one delete can remove many (the lock table is server-wide).
            let locked: Vec<&String> = rows
                .iter()
                .map(|(k, _, _, _)| k)
                .chain(deletes.iter().filter(|k| !k.starts_with("@shared/")))
                .collect();
            sqlx::query(
                "SELECT pg_advisory_xact_lock($2, h) FROM \
                 (SELECT DISTINCT hashtext(k) AS h FROM unnest($1::text[]) k ORDER BY 1) s",
            )
            .bind(&locked)
            .bind(PATH_LOCK_CLASS)
            .fetch_all(&mut *tx)
            .await
            .map_err(to_io)?;
            // One read of each old row, locked: its owner, its blob and the owner's charge for it
            // (`ROW_CHARGE_SQL`, the shared `row_charge` rule).
            let stored: Vec<(String, Option<String>, Option<String>, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "SELECT object_path, \
                   (CASE WHEN jsonb_typeof(attrs->'$owner') = 'string' THEN attrs->>'$owner' END), \
                   (CASE WHEN jsonb_typeof(attrs->'$blob') = 'string' THEN attrs->>'$blob' END), \
                   ({ROW_CHARGE_SQL}) \
                 FROM object_attrs WHERE object_path = ANY($1) ORDER BY object_path FOR UPDATE"
            )))
            .bind(&keys)
            .fetch_all(&mut *tx)
            .await
            .map_err(to_io)?;
            if fresh && !stored.is_empty() {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            let mut blobs: std::collections::BTreeSet<String> =
                stored.iter().filter_map(|(_, _, b, _)| b.clone()).collect();
            let gained: Vec<String> = rows
                .iter()
                .filter_map(|(_, _, _, v)| v.get("$blob").and_then(|b| b.as_str()).map(String::from))
                .collect();
            blobs.extend(gained.iter().cloned());
            // The owner and charge each path holds as the set is applied in order (a path may repeat).
            let mut held: std::collections::HashMap<String, Option<(String, u64)>> = stored
                .into_iter()
                .map(|(k, o, _, c)| (k, o.map(|o| (o, c.max(0) as u64))))
                .collect();
            type Held = Option<(String, u64)>;
            let mut moves: Vec<(Held, Held)> = Vec::new();
            for (key, new, charge, _) in &rows {
                let old = held.get(key).cloned().flatten();
                let new = new.clone().map(|o| (o, *charge as u64));
                moves.push((old, new.clone()));
                held.insert(key.clone(), new);
            }
            // A deletion is a write of no row: the owner's count and bytes fall in the same step.
            for key in &deletes {
                let old = held.get(key).cloned().flatten();
                moves.push((old, None));
                held.insert(key.clone(), None);
            }
            let deltas = crate::store::owner_charge_deltas(
                moves.iter().map(|(o, n)| (o.as_ref().map(|(s, b)| (s.as_str(), *b)), n.as_ref().map(|(s, b)| (s.as_str(), *b)))),
            );
            let cap_i = cap.map(|c| i64::try_from(c).unwrap_or(i64::MAX));
            let scap_i = storage_cap.map(|c| i64::try_from(c).unwrap_or(i64::MAX));
            for (owner, (dn, db)) in &deltas {
                let db = i64::try_from(*db).unwrap_or(if *db > 0 { i64::MAX } else { i64::MIN });
                if *dn > 0 || db > 0 {
                    // A brand-new owner has no row to lock, so its first insert is judged in the
                    // statement's own WHERE (rows above, bytes there); a racing insert falls into the conflict branch, which re-checks
                    // against the committed row. A write that keeps or lowers a dimension passes it.
                    if cap_i.is_some_and(|c| *dn > c) {
                        return Err(crate::store::object_quota_error(owner));
                    }
                    // One dimension may fall while the other rises, so `held` gives the locked tally for the
                    // drift warning, as below; the INSERT names it so that it is read before the change.
                    let applied: Option<(Option<i64>, Option<i64>)> = sqlx::query_as(
                        "WITH held AS (SELECT n, bytes FROM object_counts WHERE owner = $1 FOR UPDATE) \
                         INSERT INTO object_counts AS c (owner, n, bytes) \
                         SELECT $1, GREATEST($2, 0), GREATEST($3, 0) \
                         WHERE ($5::bigint IS NULL OR $3 <= $5) AND (SELECT count(*) FROM held) >= 0 \
                         ON CONFLICT (owner) DO UPDATE SET n = GREATEST(c.n + $2, 0), bytes = GREATEST(c.bytes + $3, 0) \
                         WHERE ($4::bigint IS NULL OR $2 <= 0 OR c.n + $2 <= $4) \
                           AND ($5::bigint IS NULL OR $3 <= 0 OR c.bytes + $3 <= $5) \
                         RETURNING (SELECT n FROM held), (SELECT bytes FROM held)",
                    )
                    .bind(owner)
                    .bind(*dn)
                    .bind(db)
                    .bind(cap_i)
                    .bind(scap_i)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(to_io)?;
                    if let Some((n, b)) = applied {
                        drifted |= n.is_some_and(|n| n + *dn < 0) || b.is_some_and(|b| b.saturating_add(db) < 0);
                    } else {
                        // Exact when the conflict branch refused (it holds the row lock); when the INSERT's
                        // own filter refused, bytes alone exceed the cap and this read only names the dimension.
                        let cur: Option<(i64, i64)> =
                            sqlx::query_as("SELECT n, bytes FROM object_counts WHERE owner = $1")
                                .bind(owner)
                                .fetch_optional(&mut *tx)
                                .await
                                .map_err(to_io)?;
                        let (n, _) = cur.unwrap_or((0, 0));
                        return Err(if cap_i.is_some_and(|c| *dn > 0 && n.saturating_add(*dn) > c) {
                            crate::store::object_quota_error(owner)
                        } else {
                            crate::store::storage_quota_error(owner)
                        });
                    }
                } else {
                    // The clamp at zero keeps a drifted tally from going negative; it is logged
                    // because it means the tally had already drifted (a recount repairs it). `held` is the
                    // locked row: a plain read would see the tally from before a wait for another node.
                    let before: Option<(i64, i64)> = sqlx::query_as(
                        "WITH held AS (SELECT n, bytes FROM object_counts WHERE owner = $1 FOR UPDATE) \
                         UPDATE object_counts c SET n = GREATEST(c.n + $2, 0), bytes = GREATEST(c.bytes + $3, 0) \
                         FROM held WHERE c.owner = $1 RETURNING held.n, held.bytes",
                    )
                    .bind(owner)
                    .bind(*dn)
                    .bind(db)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(to_io)?;
                    drifted |= before.is_some_and(|(n, b)| n + *dn < 0 || b.saturating_add(db) < 0);
                }
            }
            // The blob rows go last (rows, then owner counts, then blobs) and in sha order, in one
            // statement, so the trigger's own locks are already held and two sets that swap blobs
            // cannot wait on each other. An old blob's row is locked only if it exists.
            if !blobs.is_empty() {
                let all: Vec<String> = blobs.into_iter().collect();
                sqlx::query(
                    "INSERT INTO blob_refs (sha256) SELECT s FROM unnest($1::text[]) s \
                     WHERE s = ANY($2) OR EXISTS (SELECT 1 FROM blob_refs WHERE sha256 = s) ORDER BY s \
                     ON CONFLICT (sha256) DO UPDATE SET refs = blob_refs.refs",
                )
                .bind(&all)
                .bind(&gained)
                .execute(&mut *tx)
                .await
                .map_err(to_io)?;
            }
            for (paths, values) in upsert_runs(rows.into_iter().map(|(k, _, _, v)| (k, v)), MAX_UPSERT_BYTES) {
                sqlx::query(
                    "INSERT INTO object_attrs (object_path, attrs) \
                     SELECT k, v FROM unnest($1::text[], $2::jsonb[]) WITH ORDINALITY AS t(k, v, n) ORDER BY n \
                     ON CONFLICT (object_path) DO UPDATE SET attrs = EXCLUDED.attrs",
                )
                .bind(paths)
                .bind(values)
                .execute(&mut *tx)
                .await
                .map_err(map_blob_write_err)?;
            }
            // The trigger credits each deleted row's blob, as the row's own `DELETE` does.
            if !deletes.is_empty() {
                sqlx::query("DELETE FROM object_attrs WHERE object_path = ANY($1)")
                    .bind(&deletes)
                    .execute(&mut *tx)
                    .await
                    .map_err(to_io)?;
            }
            tx.commit().await.map_err(to_io)?;
            Ok(drifted)
        })?;
        if drifted {
            warn_count_drift();
        }
        Ok(())
    }
}

/// The estimated size past which the rows of a write set go in a further statement: PostgreSQL takes at most 1 GiB in one message.
const MAX_UPSERT_BYTES: usize = 8 * 1024 * 1024;

/// The most rows a list may hold to be tried as one update.
const MAX_SHORT_ROWS: usize = 4;

/// A row of a write set: path, owner, the bytes it charges that owner, the value.
type WriteRow = (String, Option<String>, i64, serde_json::Value);

/// Whether a stored row has the owner `owner` and charges `charge` bytes, so that replacing it moves no count.
fn same_tally_sql(owner: &str, charge: &str) -> String {
    format!(
        "(CASE WHEN jsonb_typeof(attrs->'$owner') = 'string' THEN attrs->>'$owner' END) IS NOT DISTINCT FROM {owner} \
         AND ({ROW_CHARGE_SQL}) = {charge}"
    )
}

/// One update of a list's rows, each only while its owner, charge and `$blob` are those of its new value.
/// `UPDATE ... FROM` promises no row order, so `held` locks the rows, in the full path's order. It is materialized
/// and a row is updated only once joined to it, so each row is locked after every row before it.
fn short_list_sql() -> String {
    format!(
        "WITH held AS MATERIALIZED (SELECT object_path FROM object_attrs WHERE object_path = ANY($1) \
             ORDER BY object_path FOR UPDATE) \
         UPDATE object_attrs SET attrs = t.v \
         FROM held, unnest($1::text[], $2::jsonb[], $3::text[], $4::bigint[]) AS t(k, v, owner, charge) \
         WHERE object_attrs.object_path = held.object_path AND t.k = held.object_path \
           AND object_attrs.attrs->'$blob' IS NOT DISTINCT FROM t.v->'$blob' AND {}",
        same_tally_sql("t.owner", "t.charge")
    )
}

/// Whether [`short_list_sql`] may take `rows`: a few, no path twice, within one statement's size.
fn is_short_list(rows: &[WriteRow]) -> bool {
    (2..=MAX_SHORT_ROWS).contains(&rows.len())
        && rows.iter().enumerate().all(|(i, r)| rows[..i].iter().all(|q| q.0 != r.0))
        && rows.iter().fold(0usize, |n, r| n.saturating_add(row_size(&r.0, &r.3))) <= MAX_UPSERT_BYTES
}

/// The estimated size of one row in a statement.
fn row_size(path: &str, value: &serde_json::Value) -> usize {
    path.len().saturating_add(crate::strict_json::parsed_size(value))
}

/// `rows` cut into what one upsert each can take, in order. An upsert cannot touch a row twice, so a path that comes again
/// starts the next one, as does a row that would take the estimate past `max`.
fn upsert_runs(
    rows: impl Iterator<Item = (String, serde_json::Value)>,
    max: usize,
) -> Vec<(Vec<String>, Vec<serde_json::Value>)> {
    let mut runs: Vec<(Vec<String>, Vec<serde_json::Value>)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut bytes = 0usize;
    for (path, value) in rows {
        let size = row_size(&path, &value);
        bytes = bytes.saturating_add(size);
        if runs.is_empty() || bytes > max || seen.contains(&path) {
            runs.push(Default::default());
            seen.clear();
            bytes = size;
        }
        seen.insert(path.clone());
        if let Some((paths, values)) = runs.last_mut() {
            paths.push(path);
            values.push(value);
        }
    }
    runs
}

/// A write error, with the trigger's refusal of a row that names an absent blob (SQLSTATE `RB722`)
/// mapped to the typed blob-gone fault.
fn map_blob_write_err(e: sqlx::Error) -> io::Error {
    if e.as_database_error().and_then(|d| d.code()).is_some_and(|c| c == BLOB_GONE_SQLSTATE) {
        let sha = e
            .as_database_error()
            .and_then(|d| d.message().strip_prefix("blob ")?.strip_suffix(" is not stored"))
            .unwrap_or("(unknown)")
            .to_string();
        return crate::store::blob_gone_error(&sha);
    }
    to_io(e)
}

/// The first key of the two-int advisory locks that serialize the writers of one object path. The coordinator's
/// per-object locks use the one-bigint form, a different key space.
pub(crate) const PATH_LOCK_CLASS: i32 = 0x0722;

/// The first key of the advisory lock that serializes one owner's creates of one registration kind across
/// nodes (`create_registration`); apart from `PATH_LOCK_CLASS` and the operations lock class in `shared.rs`.
const REG_CREATE_LOCK_CLASS: i32 = 0x7265_6763;

/// The bounded blob read: `$1` the sha, `$2` the max. `octet_length` reads the value's header without detoasting
/// it, and `CASE` leaves an over-max row's bytes on the server, so the row's size is known and its bytes never leave.
pub(crate) const BLOB_BOUNDED_SQL: &str = "SELECT octet_length(bytes)::bigint, \
     CASE WHEN octet_length(bytes) <= $2::bigint THEN bytes END FROM blobs WHERE sha256 = $1";

/// The SQLSTATE the blob triggers raise for a row or deployment that names bytes that are not stored.
const BLOB_GONE_SQLSTATE: &str = "RB722";

/// The pins a release or the prune deletes.
pub(crate) enum PinSelector<'a> {
    /// A scope's pins, or one tree's within it.
    Release { scope: &'a str, tree: Option<&'a str> },
    /// Every pin stamped before `cutoff`.
    Expired { cutoff: i64 },
}

/// The blobs the selected pins hold, in sha order. A plain read, so a caller can skip its transaction
/// when there is nothing to do. One static statement per selector keeps the `blob_pins` indexes usable.
pub(crate) async fn pinned_shas<'e>(
    exec: impl sqlx::PgExecutor<'e>,
    sel: &PinSelector<'_>,
) -> Result<Vec<String>, sqlx::Error> {
    let q = match *sel {
        PinSelector::Release { scope, tree } => sqlx::query_scalar(
            "SELECT DISTINCT sha256 FROM blob_pins WHERE scope = $1 AND ($2::text IS NULL OR tree = $2) ORDER BY sha256",
        )
        .bind(scope)
        .bind(tree),
        PinSelector::Expired { cutoff } => sqlx::query_scalar(
            "SELECT DISTINCT sha256 FROM blob_pins WHERE pinned_at < $1 ORDER BY sha256",
        )
        .bind(cutoff),
    };
    q.fetch_all(exec).await
}

/// Delete the selected pins on `shas` (from [`pinned_shas`]) inside the caller's transaction and return
/// the blobs they held. The blobs' `blob_refs` rows are locked first, in sha order, because a pin writer
/// takes that row before its pin row and a pin deleted first would deadlock with it. Reading `shas`
/// before the transaction is safe: a pin added after the read for a sha seen here is deleted or kept by
/// the same rule as one added after an in-transaction read, and one for an unseen sha stays for the next
/// release or the prune.
pub(crate) async fn delete_pins_in(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    sel: &PinSelector<'_>,
    shas: &[String],
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query("SELECT sha256 FROM blob_refs WHERE sha256 = ANY($1) ORDER BY sha256 FOR UPDATE")
        .bind(shas)
        .fetch_all(&mut **tx)
        .await?;
    let q = match *sel {
        PinSelector::Release { scope, tree } => sqlx::query_scalar(
            "DELETE FROM blob_pins WHERE scope = $1 AND ($2::text IS NULL OR tree = $2) AND sha256 = ANY($3) \
             RETURNING sha256",
        )
        .bind(scope)
        .bind(tree)
        .bind(shas),
        PinSelector::Expired { cutoff } => {
            sqlx::query_scalar("DELETE FROM blob_pins WHERE pinned_at < $1 AND sha256 = ANY($2) RETURNING sha256")
                .bind(cutoff)
                .bind(shas)
        }
    };
    q.fetch_all(&mut **tx).await
}

/// Delete each of `shas` that nothing holds: no reference, no code mark and no pin. It runs in the
/// caller's transaction, so a release or prune that deleted the pins commits (or loses) the reclaim
/// with them. The rows are locked in sha order, and the check is a separate, later statement so it sees
/// a pin that committed while the lock was awaited. Returns what was freed.
pub(crate) async fn reclaim_unheld_blobs_in(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    mut shas: Vec<String>,
) -> Result<crate::store::Reclaimed, sqlx::Error> {
    shas.sort();
    shas.dedup();
    if shas.is_empty() {
        return Ok(crate::store::Reclaimed::default());
    }
    sqlx::query("SELECT sha256 FROM blob_refs WHERE sha256 = ANY($1) ORDER BY sha256 FOR UPDATE")
        .bind(&shas)
        .fetch_all(&mut **tx)
        .await?;
    let (blobs, bytes): (i64, i64) = sqlx::query_as(
        "WITH unheld AS ( \
           SELECT r.sha256 FROM blob_refs r WHERE r.sha256 = ANY($1) AND r.refs = 0 AND NOT r.code \
             AND NOT EXISTS (SELECT 1 FROM blob_pins p WHERE p.sha256 = r.sha256)), \
         gone AS (DELETE FROM blobs b USING unheld u WHERE b.sha256 = u.sha256 RETURNING length(b.bytes) AS n), \
         rows_gone AS (DELETE FROM blob_refs r USING unheld u WHERE r.sha256 = u.sha256) \
         SELECT count(*), COALESCE(sum(n), 0)::bigint FROM gone",
    )
    .bind(&shas)
    .fetch_one(&mut **tx)
    .await?;
    Ok(crate::store::Reclaimed { blobs: blobs.max(0) as u64, bytes: bytes.max(0) as u64 })
}

/// Run the armed kill closure if it is armed for `point`, then fail the release (test-only).
#[cfg(test)]
async fn release_kill_point(
    slot: &ReleaseKillSlot,
    point: ReleaseKillPoint,
    conn: &mut sqlx::PgConnection,
) -> io::Result<()> {
    let armed = {
        let mut g = slot.lock().unwrap_or_else(|e| e.into_inner());
        if g.as_ref().is_some_and(|(p, _)| *p == point) {
            g.take()
        } else {
            None
        }
    };
    let Some((_, kill)) = armed else { return Ok(()) };
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(conn).await.map_err(to_io)?;
    kill(pid);
    Err(io::Error::other("test kill point reached"))
}

/// The tally was about to go below zero and was clamped: it had already drifted from the rows.
fn warn_count_drift() {
    tracing::warn!(
        target: crate::telemetry::facade::TARGET_STORE_PG,
        "warning: an owner's object count or stored bytes were already too low when a row was removed; the tally has drifted and a recount repairs it"
    );
}

/// A registration's columns, shared by the rewrite and the create so the two cannot drift.
struct RegRow {
    id: String,
    kind: String,
    record: serde_json::Value,
    interval: Option<i64>,
    last_fired: i64,
}

impl RegRow {
    fn new(rec: &RegistrationRecord) -> io::Result<Self> {
        let mut record = serde_json::to_value(rec).map_err(to_io)?;
        // The outcome lives in its own columns (migration 0012), written only by
        // `record_registration_outcome`; the jsonb never carries it, so rewriting a record can
        // neither stale nor reset it.
        if let Some(m) = record.as_object_mut() {
            m.remove("outcome");
        }
        Ok(Self {
            id: rec.id.clone(),
            kind: rec.kind.clone(),
            record,
            // Denormalized for the schedule single-fire claim; widened to i64 (unix seconds / intervals
            // are small positive values).
            interval: rec.interval_seconds.map(|i| i as i64),
            last_fired: rec.last_fired_unix as i64,
        })
    }

    /// Insert the row and, for a subscription, its cursor at the log head in the same transaction, so
    /// nothing published earlier is ever delivered. `upsert` rewrites an existing id (and keeps its
    /// cursor where it is); a create is a plain insert, so an id collision is an error, never an overwrite.
    async fn insert(&self, tx: &mut sqlx::PgConnection, upsert: bool) -> io::Result<()> {
        let sql = if upsert {
            "INSERT INTO registrations (id, record, kind, interval_seconds, last_fired_unix) \
             VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT (id) DO UPDATE SET \
               record = EXCLUDED.record, kind = EXCLUDED.kind, \
               interval_seconds = EXCLUDED.interval_seconds, \
               last_fired_unix = EXCLUDED.last_fired_unix"
        } else {
            "INSERT INTO registrations (id, record, kind, interval_seconds, last_fired_unix) \
             VALUES ($1, $2, $3, $4, $5)"
        };
        sqlx::query(sql)
            .bind(&self.id)
            .bind(&self.record)
            .bind(&self.kind)
            .bind(self.interval)
            .bind(self.last_fired)
            .execute(&mut *tx)
            .await
            .map_err(to_io)?;
        if self.kind == "subscription" {
            sqlx::query(concat!(
                "INSERT INTO subscription_cursors (sub_id, seq) SELECT $1, ",
                log_head_sql!(),
                " ON CONFLICT (sub_id) DO NOTHING"
            ))
            .bind(&self.id)
            .execute(&mut *tx)
            .await
            .map_err(to_io)?;
        }
        Ok(())
    }
}

impl PgStore {
    /// The rules of `paths`, and the whole record of `beside` where one is asked for and a statement is sent.
    fn read_rules(
        &self,
        paths: &mut dyn Iterator<Item = String>,
        beside: Option<&str>,
    ) -> io::Result<crate::store::RulesBeside> {
        let mut paths = paths.peekable();
        let Some(first) = paths.peek().cloned() else { return Ok((BTreeMap::new(), None)) };
        let mut rules: BTreeMap<_, _> = paths.map(|path| (path, Ok(Attrs::new()))).collect();
        let keys: Vec<String> = rules.keys().filter(|path| !has_nul(path)).cloned().collect();
        if keys.is_empty() {
            return Ok((rules, None));
        }
        let first = if has_nul(&first) { String::new() } else { first };
        #[cfg(test)]
        {
            note_read_trip();
            ROWS_BESIDE.set(ROWS_BESIDE.get() + usize::from(beside.is_some()));
            RULES_ASKED.set(RULES_ASKED.get() + keys.len());
        }
        let pool = self.backend.pool();
        let row_path = beside.map(String::from);
        let rows = self.backend.block(async move {
            let asked = match row_path {
                None => sqlx::query(RULE_SQL).bind(&keys).bind(&first).bind(MAX_AHEAD_BYTES),
                Some(path) => {
                    let both = sqlx::query(RULE_BESIDE_SQL.as_str());
                    both.bind(&keys).bind(&first).bind(MAX_AHEAD_BYTES).bind(path)
                }
            };
            asked.fetch_all(&pool).await.map_err(to_io)
        })?;
        let whole = |row: &sqlx::postgres::PgRow| -> io::Result<Option<Attrs>> {
            let record: Option<serde_json::Value> = row.try_get(4).map_err(to_io)?;
            record.map(|v| serde_json::from_value(v).map_err(|e| map_stored_row_err(e, "object"))).transpose()
        };
        // No row: nothing is stored at the path.
        let mut found = beside.map(|_| Ok(Attrs::new()));
        for row in rows {
            let Some(path) = row.try_get::<Option<String>, _>(0).map_err(to_io)? else {
                found = Some(whole(&row).map(Option::unwrap_or_default));
                continue;
            };
            if row.try_get(1).map_err(to_io)? {
                rules.remove(&path);
                continue;
            }
            let record = match whole(&row) {
                Err(e) => Err(e),
                Ok(None) => rule_row(&row),
                Ok(Some(record)) => {
                    #[cfg(test)]
                    WHOLE_RULES.set(WHOLE_RULES.get() + 1);
                    Ok(record)
                }
            };
            rules.insert(path, record.map(|record| crate::store::rule_of(&record)));
        }
        Ok((rules, found))
    }
}

impl Store for PgStore {
    fn put_blob(&self, sha256: &str, bytes: &[u8]) -> io::Result<()> {
        let pool = self.backend.pool();
        let sha = sha256.to_string();
        let bytes = bytes.to_vec();
        self.backend.block(async move {
            // Code is never reclaimed: the mark is taken under the blob's row lock, before the bytes,
            // so a reclaim either sees it or has already deleted the bytes, which are written again.
            let mut tx = pool.begin().await.map_err(to_io)?;
            sqlx::query(
                "INSERT INTO blob_refs (sha256, code) VALUES ($1, true) \
                 ON CONFLICT (sha256) DO UPDATE SET code = true",
            )
            .bind(&sha)
            .execute(&mut *tx)
            .await
            .map_err(to_io)?;
            // Content-addressed: write-once. Identical bytes already present → no-op.
            sqlx::query("INSERT INTO blobs (sha256, bytes) VALUES ($1, $2) ON CONFLICT (sha256) DO NOTHING")
                .bind(&sha)
                .bind(&bytes)
                .execute(&mut *tx)
                .await
                .map_err(to_io)?;
            tx.commit().await.map_err(to_io)?;
            Ok(())
        })
    }

    fn repair_code_blob(&self, sha256: &str, bytes: &[u8]) -> io::Result<()> {
        if !crate::store::blob_is_damaged(self, sha256, bytes)? {
            return Ok(());
        }
        let pool = self.backend.pool();
        let (sha, bytes) = (sha256.to_string(), bytes.to_vec());
        self.backend.block(async move {
            let update = sqlx::query("UPDATE blobs SET bytes = $2 WHERE sha256 = $1").bind(sha).bind(bytes);
            update.execute(&pool).await.map_err(to_io)?;
            Ok(())
        })
    }

    fn put_data_blob(&self, sha256: &str, bytes: &[u8], pin: &crate::store::BlobPin) -> io::Result<()> {
        let pool = self.backend.pool();
        let sha = sha256.to_string();
        let bytes = bytes.to_vec();
        let (scope, tree) = (pin.scope.clone(), pin.tree.clone());
        self.backend.block(async move {
            // Under the blob's row lock: pin it, then write the bytes if absent or damaged, so a reclaim that
            // takes the lock first leaves nothing to find and one that takes it later sees the pin.
            let mut tx = pool.begin().await.map_err(to_io)?;
            sqlx::query(
                "INSERT INTO blob_refs (sha256) VALUES ($1) \
                 ON CONFLICT (sha256) DO UPDATE SET refs = blob_refs.refs",
            )
            .bind(&sha)
            .execute(&mut *tx)
            .await
            .map_err(to_io)?;
            sqlx::query(
                "INSERT INTO blob_pins (sha256, scope, tree, pinned_at) VALUES ($1, $2, $3, $4) \
                 ON CONFLICT (sha256, scope, tree) DO UPDATE SET pinned_at = EXCLUDED.pinned_at",
            )
            .bind(&sha)
            .bind(&scope)
            .bind(&tree)
            .bind(crate::store::now_unix() as i64)
            .execute(&mut *tx)
            .await
            .map_err(to_io)?;
            // The stored bytes are hashed in the database, so checking them never sends them here. Bytes that do
            // not hash to the name replace nothing.
            sqlx::query(
                "INSERT INTO blobs (sha256, bytes) VALUES ($1, $2) \
                 ON CONFLICT (sha256) DO UPDATE SET bytes = EXCLUDED.bytes \
                 WHERE (octet_length(blobs.bytes) <> octet_length(EXCLUDED.bytes) \
                        OR encode(sha256(blobs.bytes), 'hex') <> EXCLUDED.sha256) \
                   AND encode(sha256(EXCLUDED.bytes), 'hex') = EXCLUDED.sha256",
            )
            .bind(&sha)
            .bind(&bytes)
            .execute(&mut *tx)
            .await
            .map_err(to_io)?;
            tx.commit().await.map_err(to_io)?;
            Ok(())
        })
    }

    fn discard_writer_temp(&self, _pid: u32) -> io::Result<()> {
        Ok(())
    }

    fn release_blob_pins(&self, scope: &str, tree: Option<&str>) -> io::Result<crate::store::Reclaimed> {
        let pool = self.backend.pool();
        let (scope, tree) = (scope.to_string(), tree.map(String::from));
        #[cfg(test)]
        let kill = self.release_kill.clone();
        self.backend.block(async move {
            #[cfg(test)]
            {
                let mut c = pool.acquire().await.map_err(to_io)?;
                release_kill_point(&kill, ReleaseKillPoint::BeforePinDelete, &mut c).await?;
            }
            // The pins and the reclaim commit together: a release that dies between them leaves the pins
            // for the parent's release or the prune, never an unpinned blob nothing will visit.
            // Most workers pinned nothing, so an empty release opens no transaction.
            let sel = PinSelector::Release { scope: &scope, tree: tree.as_deref() };
            let seen = pinned_shas(&pool, &sel).await.map_err(to_io)?;
            if seen.is_empty() {
                return Ok(crate::store::Reclaimed::default());
            }
            let mut tx = pool.begin().await.map_err(to_io)?;
            let shas = delete_pins_in(&mut tx, &sel, &seen).await.map_err(to_io)?;
            #[cfg(test)]
            release_kill_point(&kill, ReleaseKillPoint::AfterPinDelete, &mut tx).await?;
            let freed = reclaim_unheld_blobs_in(&mut tx, shas).await.map_err(to_io)?;
            #[cfg(test)]
            release_kill_point(&kill, ReleaseKillPoint::AfterReclaim, &mut tx).await?;
            tx.commit().await.map_err(to_io)?;
            crate::telemetry::facade::record_blob_reclaimed(
                "pg",
                crate::telemetry::facade::BlobReclaimPath::Release,
                &freed,
            );
            Ok(freed)
        })
    }

    fn recount_blob_refs(&self) -> io::Result<()> {
        let pool = self.backend.pool();
        self.backend.block(async move {
            // Writers wait, so the recount sees one state. Counts are rebuilt from the rows; the code
            // marks are only ever added to (a code blob stored by an older node has no deployment to
            // derive its mark from). Writers of `object_attrs` wait at the table lock, but a full-path writer already holding `blob_refs` rows, and every pin write and release, can still deadlock with these statements; PostgreSQL aborts one. Run it on a quiet database.
            // Nothing in production calls this; it is the repair path an operator or a test runs.
            let mut tx = pool.begin().await.map_err(to_io)?;
            sqlx::query("LOCK TABLE object_attrs, deployments IN SHARE ROW EXCLUSIVE MODE")
                .execute(&mut *tx)
                .await
                .map_err(to_io)?;
            sqlx::query(
                "INSERT INTO blob_refs (sha256, refs) \
                 SELECT attrs->>'$blob', count(*) FROM object_attrs \
                 WHERE jsonb_typeof(attrs->'$blob') = 'string' GROUP BY 1 ORDER BY 1 \
                 ON CONFLICT (sha256) DO UPDATE SET refs = EXCLUDED.refs",
            )
            .execute(&mut *tx)
            .await
            .map_err(to_io)?;
            sqlx::query(
                "WITH t AS (SELECT sha256 FROM blob_refs WHERE refs <> 0 AND sha256 NOT IN \
                 (SELECT attrs->>'$blob' FROM object_attrs WHERE jsonb_typeof(attrs->'$blob') = 'string') \
                 ORDER BY sha256 FOR UPDATE) \
                 UPDATE blob_refs b SET refs = 0 FROM t WHERE b.sha256 = t.sha256",
            )
            .execute(&mut *tx)
            .await
            .map_err(to_io)?;
            sqlx::query(
                "INSERT INTO blob_refs (sha256, code) \
                 SELECT DISTINCT h, true FROM deployments d, LATERAL ( \
                   SELECT d.record->>'sha256' AS h UNION ALL SELECT d.record->>'source_sha256' \
                   UNION ALL SELECT e->>'sha256' FROM jsonb_array_elements(CASE WHEN jsonb_typeof(d.record->'history') = 'array' THEN d.record->'history' ELSE '[]'::jsonb END) e \
                   UNION ALL SELECT e->>'source_sha256' FROM jsonb_array_elements(CASE WHEN jsonb_typeof(d.record->'history') = 'array' THEN d.record->'history' ELSE '[]'::jsonb END) e \
                 ) names WHERE h IS NOT NULL ORDER BY 1 \
                 ON CONFLICT (sha256) DO UPDATE SET code = true",
            )
            .execute(&mut *tx)
            .await
            .map_err(to_io)?;
            tx.commit().await.map_err(to_io)?;
            Ok(())
        })
    }

    fn reclaim_unreferenced_blobs(&self) -> io::Result<crate::store::Reclaimed> {
        // The triggers reclaim as the last reference goes, so no boot pass is needed. A scan could not be
        // made safe either: a code blob stored by an older node has no mark to tell it from an orphan.
        Ok(crate::store::Reclaimed::default())
    }

    fn get_blob_bounded(&self, sha256: &str, max: u64) -> io::Result<crate::store::BlobRead> {
        use crate::store::BlobRead;
        if has_nul(sha256) {
            return Ok(BlobRead::Missing);
        }
        let pool = self.backend.pool();
        let key = sha256.to_string();
        let max = i64::try_from(max).unwrap_or(i64::MAX);
        self.backend.block(async move {
            // One statement, so the size and the bytes are one snapshot; an oversize row is never sent.
            let row: Option<(i64, Option<Vec<u8>>)> =
                sqlx::query_as(BLOB_BOUNDED_SQL).bind(&key).bind(max).fetch_optional(&pool).await.map_err(to_io)?;
            match row {
                None => Ok(BlobRead::Missing),
                Some((len, None)) => Ok(BlobRead::TooLarge { len: u64::try_from(len).unwrap_or(u64::MAX) }),
                Some((_, Some(b))) => {
                    let actual = sha256_hex(&b);
                    if actual != key {
                        return Err(crate::store::blob_integrity_error(format!(
                            "blob {key} failed content-address verification (db hash {actual})"
                        )));
                    }
                    Ok(BlobRead::Found(b))
                }
            }
        })
    }

    fn put_deployment(&self, rec: &DeploymentRecord) -> io::Result<()> {
        let pool = self.backend.pool();
        let route = rec.route.clone();
        let record = serde_json::to_value(rec).map_err(to_io)?;
        self.backend.block(async move {
            sqlx::query(
                "INSERT INTO deployments (route, record) VALUES ($1, $2) \
                 ON CONFLICT (route) DO UPDATE SET record = EXCLUDED.record",
            )
            .bind(&route)
            .bind(&record)
            .execute(&pool)
            .await
            .map_err(map_blob_write_err)?;
            Ok(())
        })
    }

    fn deployments(&self) -> io::Result<Vec<DeploymentRecord>> {
        let pool = self.backend.pool();
        // Sorted by route: a deterministic rebuild order (matches FsStore/MemStore).
        let rows: Vec<serde_json::Value> = self.backend.block(async move {
            sqlx::query_scalar("SELECT record FROM deployments ORDER BY route").fetch_all(&pool).await.map_err(to_io)
        })?;
        let mut out = Vec::with_capacity(rows.len());
        for v in rows {
            let found = UnknownKind::in_record(&v);
            out.push(serde_json::from_value(v).map_err(|e| map_deployment_row_err_naming(e, found))?);
        }
        Ok(out)
    }

    fn deployments_anchored_under(&self, prefix: &str) -> io::Result<Vec<DeploymentRecord>> {
        if has_nul(prefix) {
            return Ok(Vec::new());
        }
        let want = crate::registry::split_segments(prefix).join("/");
        if want.is_empty() {
            return Ok(Vec::new());
        }
        // Two bytewise ranges (`want:` and `want/`) over the `text_pattern_ops` route index,
        // so the scan is bounded to the object's own subtree on a large table.
        let pool = self.backend.pool();
        let colon = format!("{want}:");
        let slash = format!("{want}/");
        // `want` is non-empty, so both prefixes have an upper bound.
        let (Some(colon_hi), Some(slash_hi)) = (prefix_upper_bound(&colon), prefix_upper_bound(&slash)) else {
            return Ok(Vec::new());
        };
        let rows: Vec<serde_json::Value> = self.backend.block(async move {
            sqlx::query_scalar(
                "SELECT record FROM deployments \
                 WHERE (route ~>=~ $1 AND route ~<~ $2) OR (route ~>=~ $3 AND route ~<~ $4) \
                 ORDER BY route",
            )
            .bind(&colon)
            .bind(&colon_hi)
            .bind(&slash)
            .bind(&slash_hi)
            .fetch_all(&pool)
            .await
            .map_err(to_io)
        })?;
        let mut out = Vec::with_capacity(rows.len());
        for v in rows {
            let found = UnknownKind::in_record(&v);
            out.push(serde_json::from_value(v).map_err(|e| map_deployment_row_err_naming(e, found))?);
        }
        Ok(out)
    }

    fn deployment_routes(&self, prefix: &str, verb: Option<&str>) -> io::Result<Vec<String>> {
        if prefix.is_empty() || has_nul(prefix) || verb.is_some_and(has_nul) {
            return Ok(Vec::new());
        }
        // Index-only: the bytewise range over `deployments_route_pattern` (migration 0008) yields
        // the routes without touching a record, and `USING ~<~` returns them in byte order straight
        // from that index. A prefix of only U+10FFFF has no upper end: the range is open.
        let hi = prefix_upper_bound(prefix);
        let pool = self.backend.pool();
        let prefix = prefix.to_string();
        let verb = verb.map(str::to_string);
        self.backend.block(async move {
            let rows = match &hi {
                Some(hi) => {
                    sqlx::query_scalar(
                        "SELECT route FROM deployments WHERE route ~>=~ $1 AND route ~<~ $2 \
                         AND ($3::text IS NULL OR right(route, char_length($3) + 1) = ':' || $3) \
                         ORDER BY route USING ~<~",
                    )
                    .bind(&prefix)
                    .bind(hi)
                    .bind(&verb)
                    .fetch_all(&pool)
                    .await
                }
                None => {
                    sqlx::query_scalar(
                        "SELECT route FROM deployments WHERE route ~>=~ $1 \
                         AND ($2::text IS NULL OR right(route, char_length($2) + 1) = ':' || $2) \
                         ORDER BY route USING ~<~",
                    )
                    .bind(&prefix)
                    .bind(&verb)
                    .fetch_all(&pool)
                    .await
                }
            };
            rows.map_err(to_io)
        })
    }

    fn visit_declarations(
        &self,
        prefixes: &[String],
        keep: &dyn Fn(&str) -> bool,
        visit: &mut dyn FnMut(StoredDeclarations),
    ) -> io::Result<()> {
        for batch in self.declaration_routes(prefixes, keep)?.chunks(DECLARATION_BATCH) {
            let pool = self.backend.pool();
            let batch = batch.to_vec();
            let rows = self.backend.block(async move {
                sqlx::query_scalar::<_, serde_json::Value>(DECLARATIONS_SQL)
                    .bind(&batch)
                    .fetch_all(&pool)
                    .await
                    .map_err(map_declaration_query_err)
            })?;
            for row in rows {
                let row: DeclarationRow = serde_json::from_value(row).map_err(map_deployment_row_err)?;
                let declared = row.names.into_iter().zip(row.scopes).map(|(name, scope)| DeclaredName { name, scope });
                visit(StoredDeclarations::new(row.route, row.owner, &row.read, declared.collect()));
            }
        }
        Ok(())
    }

    fn lifecycle_hook_owners(&self) -> io::Result<std::collections::HashSet<String>> {
        // Reads the partial index `deployments_hook_routes` (migration 0008): only hook routes.
        let pool = self.backend.pool();
        self.backend.block(async move {
            let owners: Vec<Option<String>> = sqlx::query_scalar(
                "SELECT DISTINCT record->>'owner' FROM deployments \
                 WHERE route ~ ':(onCreate|onChange|onDelete)$'",
            )
            .fetch_all(&pool)
            .await
            .map_err(to_io)?;
            Ok(owners.into_iter().map(|o| o.unwrap_or_else(|| "anonymous".to_string())).collect())
        })
    }

    fn deployment(&self, route: &str) -> io::Result<Option<DeploymentRecord>> {
        if has_nul(route) {
            return Ok(None);
        }
        // Indexed point lookup on the PK (review P-H1): the per-route cross-node reload
        // fetches one row instead of scanning + deserializing the whole table per node.
        let pool = self.backend.pool();
        let route = route.to_string();
        let row: Option<serde_json::Value> = self.backend.block(async move {
            sqlx::query_scalar("SELECT record FROM deployments WHERE route = $1")
                .bind(&route)
                .fetch_optional(&pool)
                .await
                .map_err(to_io)
        })?;
        match row {
            Some(v) => {
                let found = UnknownKind::in_record(&v);
                Ok(Some(serde_json::from_value(v).map_err(|e| map_deployment_row_err_naming(e, found))?))
            }
            None => Ok(None),
        }
    }

    fn delete_deployment(&self, route: &str) -> io::Result<()> {
        let pool = self.backend.pool();
        let route = route.to_string();
        self.backend.block(async move {
            sqlx::query("DELETE FROM deployments WHERE route = $1").bind(&route).execute(&pool).await.map_err(to_io)?;
            Ok(())
        })
    }

    fn label(&self) -> &'static str {
        "postgresql (durable, shared)"
    }

    fn backend_tag(&self) -> &'static str {
        "pg"
    }

    fn ping(&self) -> io::Result<()> {
        let pool = self.backend.pool();
        self.backend.block(async move {
            sqlx::query("SELECT 1").execute(&pool).await.map_err(to_io)?;
            Ok(())
        })
    }

    fn get_attrs(&self, object_path: &str) -> io::Result<crate::store::Attrs> {
        if has_nul(object_path) {
            return Ok(BTreeMap::new());
        }
        #[cfg(test)]
        note_read_trip();
        let pool = self.backend.pool();
        let key = object_path.to_string();
        self.backend.block(async move {
            let row: Option<serde_json::Value> =
                sqlx::query_scalar("SELECT attrs FROM object_attrs WHERE object_path = $1")
                    .bind(&key)
                    .fetch_optional(&pool)
                    .await
                    .map_err(to_io)?;
            match row {
                // B-3, 2026-09-24: a stored object's attrs are CALLER-chosen
                // content; a `Category::Data` shape mismatch must not echo
                // it. ROUND 2 R2-m2: routed through `map_stored_row_err`
                // (kind "object"), never `map_deployment_row_err` -- an
                // attrs row is not a deployments record, so it must not
                // say so (n-4: it still names no line/column, unlike the
                // JWKS/OpenBao position-only siblings).
                Some(v) => serde_json::from_value(v).map_err(|e| map_stored_row_err(e, "object")),
                None => Ok(BTreeMap::new()),
            }
        })
    }

    fn reads_pairs_whole(&self) -> bool {
        true
    }

    fn get_attrs_pair(&self, first: &str, second: &str) -> io::Result<(Attrs, Attrs)> {
        if has_nul(first) || has_nul(second) {
            return Ok((self.get_attrs(first)?, self.get_attrs(second)?));
        }
        #[cfg(test)]
        note_read_trip();
        let pool = self.backend.pool();
        let (a, b) = (first.to_string(), second.to_string());
        self.backend.block(async move {
            // One statement, so both rows are from its one snapshot.
            let rows: (Option<serde_json::Value>, Option<serde_json::Value>) = sqlx::query_as(
                "SELECT (SELECT attrs FROM object_attrs WHERE object_path = $1), \
                 (SELECT attrs FROM object_attrs WHERE object_path = $2)",
            )
            .bind(&a)
            .bind(&b)
            .fetch_one(&pool)
            .await
            .map_err(to_io)?;
            let parse = |row: Option<serde_json::Value>| match row {
                Some(v) => serde_json::from_value(v).map_err(|e| map_stored_row_err(e, "object")),
                None => Ok(BTreeMap::new()),
            };
            Ok((parse(rows.0)?, parse(rows.1)?))
        })
    }

    fn get_rule(&self, object_path: &str) -> io::Result<Attrs> {
        self.get_rules(&mut std::iter::once(object_path.to_string()))?
            .remove(object_path)
            .unwrap_or_else(|| Err(io::Error::other("the store gave no answer for the rule asked for")))
    }

    fn get_rules(&self, paths: &mut dyn Iterator<Item = String>) -> io::Result<BTreeMap<String, io::Result<Attrs>>> {
        self.read_rules(paths, None).map(|(rules, _)| rules)
    }

    fn get_rules_beside(
        &self,
        paths: &mut dyn Iterator<Item = String>,
        row: &str,
    ) -> io::Result<crate::store::RulesBeside> {
        self.read_rules(paths, Some(row).filter(|path| !has_nul(path)))
    }

    fn put_attrs(&self, object_path: &str, attrs: &crate::store::Attrs) -> io::Result<()> {
        self.write_rows(&[(object_path.to_string(), attrs.clone())], &[], (self.object_cap, self.storage_cap), false)
    }

    /// One statement that names the row it replaces, so a copy of it that lands late finds another row and does nothing.
    fn put_attrs_if(
        &self,
        object_path: &str,
        attrs: &crate::store::Attrs,
        read: &crate::store::Attrs,
    ) -> io::Result<bool> {
        if read.is_empty() {
            // "No row" can be true again after a delete, but the transaction holds the path's lock from its first statement:
            // a later creation succeeds only once an earlier one has ended, so none can land after it.
            let row = [(object_path.to_string(), attrs.clone())];
            return match self.write_rows(&row, &[], (self.object_cap, self.storage_cap), true) {
                Ok(()) => Ok(true),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
                Err(e) => Err(e),
            };
        }
        let tally = |a: &crate::store::Attrs| (a.str_of("$owner").map(String::from), crate::store::row_charge(a));
        if tally(attrs) != tally(read) {
            return Err(io::Error::other("a conditional write may not change the owner or its bytes"));
        }
        let (new, old) = (serde_json::to_value(attrs).map_err(to_io)?, serde_json::to_value(read).map_err(to_io)?);
        let (pool, key) = (self.backend.pool(), object_path.to_string());
        self.backend.block(async move {
            let done = sqlx::query("UPDATE object_attrs SET attrs = $2 WHERE object_path = $1 AND attrs = $3")
                .bind(&key)
                .bind(&new)
                .bind(&old)
                .execute(&pool)
                .await
                .map_err(map_blob_write_err)?;
            Ok(done.rows_affected() == 1)
        })
    }

    fn put_attrs_owner_move(&self, object_path: &str, attrs: &crate::store::Attrs) -> io::Result<()> {
        self.write_rows(&[(object_path.to_string(), attrs.clone())], &[], (None, None), false)
    }

    /// The whole write set commits in ONE transaction (review C1): all-or-nothing on a
    /// crash, and a reader on another node sees either the pre- or post-commit state of
    /// the entire set, never a torn subset. The caller (`persist_atomic`) holds every
    /// key's cross-node advisory lock across this call, so two writers of the same set
    /// still can't interleave — this adds the atomicity/isolation the per-key autocommit
    /// path lacked.
    fn put_attrs_batch(&self, writes: &[(String, crate::store::Attrs)]) -> io::Result<()> {
        if writes.is_empty() {
            return Ok(());
        }
        self.write_rows(writes, &[], (self.object_cap, self.storage_cap), false)
    }

    /// The writes and the deletions in ONE transaction: the deleted rows go with the writes, and the counts
    /// and blob references move with them, as a lone `delete_attrs` moves them.
    fn put_delete_batch(&self, writes: &[(String, crate::store::Attrs)], deletes: &[String]) -> io::Result<()> {
        if writes.is_empty() && deletes.is_empty() {
            return Ok(());
        }
        self.write_rows(writes, deletes, (self.object_cap, self.storage_cap), false)
    }

    fn delete_attrs(&self, object_path: &str) -> io::Result<()> {
        self.delete_row(object_path, None).map(drop)
    }

    fn delete_attrs_if(&self, object_path: &str, read: &crate::store::Attrs) -> io::Result<bool> {
        let read = serde_json::to_value(read).map_err(to_io)?;
        // No row with an owner went: there is none left, or it is another one.
        Ok(self.delete_row(object_path, Some(read))? || self.get_attrs(object_path)?.is_empty())
    }

    fn object_cap(&self) -> Option<u64> {
        self.object_cap
    }
    fn storage_cap(&self) -> Option<u64> {
        self.storage_cap
    }
    fn owner_stored_bytes(&self, owner: &str) -> io::Result<u64> {
        if has_nul(owner) {
            return Ok(0);
        }
        let pool = self.backend.pool();
        let owner = owner.to_string();
        self.backend.block(async move {
            let b: Option<i64> = sqlx::query_scalar("SELECT bytes FROM object_counts WHERE owner = $1")
                .bind(&owner)
                .fetch_optional(&pool)
                .await
                .map_err(to_io)?;
            Ok(b.unwrap_or(0).max(0) as u64)
        })
    }
    fn owner_object_count(&self, owner: &str) -> io::Result<u64> {
        if has_nul(owner) {
            return Ok(0);
        }
        let pool = self.backend.pool();
        let owner = owner.to_string();
        self.backend.block(async move {
            let n: Option<i64> = sqlx::query_scalar("SELECT n FROM object_counts WHERE owner = $1")
                .bind(&owner)
                .fetch_optional(&pool)
                .await
                .map_err(to_io)?;
            Ok(n.unwrap_or(0).max(0) as u64)
        })
    }

    /// Rebuild the tally from the rows in one transaction (the counts normally move with the
    /// rows, so this only repairs drift, e.g. after an operator edited the tables).
    fn recount_owner_objects(&self) -> io::Result<()> {
        let pool = self.backend.pool();
        self.backend.block(async move {
            let mut tx = pool.begin().await.map_err(to_io)?;
            // Lock order matches the reset's TRUNCATE (object_attrs, then object_counts): taking the
            // rows' table first means the two cannot each hold one and wait for the other (40P01).
            sqlx::query("LOCK TABLE object_attrs IN ACCESS SHARE MODE").execute(&mut *tx).await.map_err(to_io)?;
            // Writers take the table's row locks in owner order; the exclusive lock keeps a
            // concurrent write from landing between the delete and the reinsert.
            sqlx::query("LOCK TABLE object_counts IN EXCLUSIVE MODE").execute(&mut *tx).await.map_err(to_io)?;
            sqlx::query("DELETE FROM object_counts").execute(&mut *tx).await.map_err(to_io)?;
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO object_counts (owner, n, bytes) \
                 SELECT (CASE WHEN jsonb_typeof(attrs->'$owner') = 'string' THEN attrs->>'$owner' END), count(*), \
                        COALESCE(sum({ROW_CHARGE_SQL}), 0)::bigint FROM object_attrs \
                 WHERE (CASE WHEN jsonb_typeof(attrs->'$owner') = 'string' THEN attrs->>'$owner' END) IS NOT NULL GROUP BY 1"
            )))
            .execute(&mut *tx)
            .await
            .map_err(to_io)?;
            tx.commit().await.map_err(to_io)?;
            Ok(())
        })
    }

    fn list_objects(&self) -> io::Result<Vec<String>> {
        let pool = self.backend.pool();
        self.backend.block(async move {
            // The path IS the key, so no separate index table is needed; sorted bytewise.
            let rows: Vec<String> =
                sqlx::query_scalar("SELECT object_path FROM object_attrs ORDER BY object_path USING ~<~")
                    .fetch_all(&pool)
                    .await
                    .map_err(to_io)?;
            Ok(rows)
        })
    }

    fn probe_foreign_descendant(&self, prefix: &str, owner: Option<&str>, bound: usize) -> io::Result<Probe> {
        crate::store::check_probe_prefix(prefix)?;
        crate::store::check_probe_deadline()?;
        if bound == 0 {
            return Ok(Probe::BoundReached);
        }
        let pool = self.backend.pool();
        let lo = format!("{prefix}/");
        let hi = format!("{prefix}0");
        let owner = owner.map(str::to_string);
        let bound = i64::try_from(bound).unwrap_or(i64::MAX);
        self.backend.block(async move {
            let row: Option<(i64, bool, String, Option<String>)> = sqlx::query_as(PROBE_FOREIGN_DESCENDANT_SQL)
                .bind(&lo)
                .bind(&hi)
                .bind(owner.as_deref())
                .bind(bound)
                .fetch_optional(&pool)
                .await
                .map_err(to_io)?;
            Ok(match row {
                None => Probe::None,
                Some((_, true, path, owner)) => Probe::Foreign { path, owner },
                Some(_) => Probe::BoundReached,
            })
        })
    }

    fn object_children(
        &self,
        parent: &str,
        after: Option<&str>,
        limit: usize,
    ) -> io::Result<(Vec<String>, Option<String>)> {
        if parent.is_empty() || limit == 0 || has_nul(parent) || after.is_some_and(has_nul) {
            return Ok((Vec::new(), None));
        }
        let pool = self.backend.pool();
        let parent = parent.to_string();
        let floor = format!("{parent}/");
        // Byte order is the contract, and Rust's `str` order is bytewise like the `~>~` bound.
        let lower = match after {
            Some(a) if a > floor.as_str() => a.to_string(),
            _ => floor,
        };
        let n = i64::try_from(limit).unwrap_or(i64::MAX);
        self.backend.block(async move {
            let rows: Vec<String> = sqlx::query_scalar(CHILDREN_PAGE_SQL)
                .bind(&parent)
                .bind(&lower)
                .bind(n)
                .fetch_all(&pool)
                .await
                .map_err(to_io)?;
            let resume = if rows.len() >= limit { rows.last().cloned() } else { None };
            Ok((rows, resume))
        })
    }

    /// Indexed SQL query (the Collections query primitive): the prefix range, equality
    /// predicate, ordering, and keyset cursor all push down to Postgres, all BYTEWISE
    /// (`build_query`); we fetch one row beyond `limit` to detect a further page, then
    /// `page_from_sorted` trims + emits the cursor -- identical semantics and order to the
    /// in-memory `finish_query`. (For an empty `order_by` the order value IS the path, so the
    /// keyset reduces to `object_path ~</~>~ $cursor`.)
    fn query(&self, q: &Query) -> io::Result<(Vec<QueryRow>, Option<Cursor>)> {
        if query_matches_nothing(q) {
            return Ok((Vec::new(), None));
        }
        let pool = self.backend.pool();
        let q = q.clone();
        self.backend.block(async move {
            // Fetch one row beyond the page so a continuation cursor is emitted iff more
            // remain; `build_query` binds the limit it is given as-is.
            let mut fetch = q.clone();
            if fetch.limit > 0 {
                fetch.limit = fetch.limit.saturating_add(1);
            }
            let built = build_query(&fetch);
            // sqlx 0.9 requires literal SQL unless the caller asserts it audited the
            // string (`SqlSafeStr`). Audit, for `build_query`: the only pieces ever
            // concatenated into `sql` are (a) `$n` placeholder names built from the
            // length of the `binds` vector, never from input, (b) the constant operator
            // tokens (`~<~`/`~>~`, `~>=~`) chosen by the boolean `q.descending`, (c) the
            // ADR-0136 D4 `CASE jsonb_typeof(..)` expressions (rank/text/number/boolean),
            // built only from constant keywords and counter-built `$n` placeholders, and
            // (d) the cursor's rank `{r}`, a `u8` formatted as decimal digits (safe whatever
            // its source: the AEAD page token range-checks it 1..=5, an embedder's
            // `Cursor::with_rank` is still only a byte).
            // EVERY caller-supplied string (the prefix and its upper bound, the predicate key
            // AND value, both cursor components, the limit) reaches Postgres through
            // `query.bind(..)`, never through the string. No caller-controlled byte is
            // interpolated, so there is nothing here to escape.
            let mut query = sqlx::query_as::<_, (String, serde_json::Value)>(sqlx::AssertSqlSafe(built.sql));
            for b in built.binds {
                query = match b {
                    BindValue::Text(t) => query.bind(t),
                    BindValue::Int(n) => query.bind(n),
                };
            }
            let raw: Vec<(String, serde_json::Value)> = query.fetch_all(&pool).await.map_err(to_io)?;
            let rows: Vec<QueryRow> = raw
                .into_iter()
                .map(|(path, v)| {
                    // B-3, 2026-09-24: an arbitrary object's attrs page --
                    // CALLER-chosen content, same mapper as `get_attrs`.
                    // ROUND 2 R2-m2: `map_stored_row_err` (kind "object"),
                    // never `map_deployment_row_err`.
                    serde_json::from_value(v)
                        .map(|attrs: Attrs| QueryRow { path, attrs: attrs.into(), left_out: LeftOut::default() })
                        .map_err(|e| map_stored_row_err(e, "object"))
                })
                .collect::<io::Result<_>>()?;
            Ok(page_from_sorted(rows, &q))
        })
    }

    fn page_keys(&self, q: &Query) -> io::Result<(Vec<PageKey>, Option<Cursor>)> {
        if query_matches_nothing(q) {
            return Ok((Vec::new(), None));
        }
        deadline_check(q.deadline)?;
        let pool = self.backend.pool();
        let (limit, ordered) = (q.limit, q.order_by.is_some());
        let mut fetch = q.clone();
        if fetch.limit > 0 {
            fetch.limit = fetch.limit.saturating_add(1);
        }
        let built = build_select(&fetch, Some(limit));
        self.backend.block(async move {
            // Audit of `built.sql`: as in `query`; the key columns add only constants and placeholders.
            let mut query = sqlx::query(sqlx::AssertSqlSafe(built.sql));
            for b in built.binds {
                query = match b {
                    BindValue::Text(t) => query.bind(t),
                    BindValue::Int(n) => query.bind(n),
                };
            }
            let rows = query.fetch_all(&pool).await.map_err(to_io)?;
            let mut keys = rows
                .iter()
                .map(|row| match ordered {
                    true => page_key(row),
                    false => Ok(PageKey::cut(row.try_get(0).map_err(to_io)?, 1, "")),
                })
                .collect::<io::Result<Vec<_>>>()?;
            if limit == 0 || keys.len() <= limit {
                return Ok((keys, None));
            }
            keys.truncate(limit);
            let mut next = None;
            if let (Some(last), Some(row)) = (keys.last(), rows.get(limit - 1)) {
                next = Some(if ordered {
                    let whole: Option<String> = row.try_get(5).map_err(to_io)?;
                    Cursor::with_rank(whole.unwrap_or_else(|| last.value.clone()), last.path.clone(), last.rank)
                } else {
                    Cursor::new(last.path.clone(), last.path.clone())
                });
            }
            Ok((keys, next))
        })
    }

    fn load_rows(
        &self,
        paths: &[String],
        want: Want<'_>,
        max_bytes: usize,
        deadline: Option<std::time::Instant>,
    ) -> io::Result<(Vec<QueryRow>, usize)> {
        // The names and subject of `Want::Only`, owned for the statements' futures.
        let only = match want {
            Want::All => None,
            Want::Only { names, subject } => Some(Arc::new((names.clone(), nameable(subject).map(str::to_string)))),
        };
        let asked: Vec<String> = paths.iter().filter(|p| !has_nul(p)).cloned().collect();
        let mut rows: Vec<QueryRow> = Vec::new();
        let mut held = 0usize;
        let mut size = FIRST_STATEMENT;
        let mut rest = asked.as_slice();
        while !rest.is_empty() && held <= max_bytes {
            deadline_check(deadline)?;
            let (ask, after) = rest.split_at(size.min(rest.len()));
            rest = after;
            #[cfg(test)]
            STATEMENT_SIZES.with_borrow_mut(|s| s.push(ask.len()));
            let ask = ask.to_vec();
            let pool = self.backend.pool();
            let only = only.clone();
            let (got, total, failed) = self.backend.block(async move {
                let (want, query) = match &only {
                    None => (Want::All, sqlx::query(LOAD_SQL).bind(ask)),
                    Some(o) => {
                        let (names, subject) = (&o.0, o.1.as_deref());
                        let bound: Vec<String> = names.iter().filter(|n| !has_nul(n)).cloned().collect();
                        let query = sqlx::query(LOAD_ONLY_SQL).bind(ask).bind(bound).bind(subject.map(str::to_string));
                        (Want::Only { names, subject }, query)
                    }
                };
                let mut stream = query.fetch(&pool);
                let (mut got, mut held, mut failed) = (Vec::new(), held, None);
                // The statement is read to its end, so the connection goes back clean; a row past the
                // limit is neither decoded nor kept.
                while let Some(row) = stream.try_next().await.map_err(to_io)? {
                    if held > max_bytes || failed.is_some() {
                        continue;
                    }
                    let path: String = row.try_get(0).map_err(to_io)?;
                    let record = match want {
                        Want::All => row
                            .try_get(1)
                            .map_err(to_io)
                            .and_then(|v| {
                                serde_json::from_value::<Attrs>(v).map_err(|e| map_stored_row_err(e, "object"))
                            })
                            .map(|attrs| (attrs, LeftOut::default())),
                        Want::Only { .. } => reduced_row(&row),
                    };
                    match record {
                        Ok((attrs, left_out)) => {
                            let loaded = QueryRow { path, attrs: attrs.into(), left_out };
                            held = held.saturating_add(loaded_row_size(want, &loaded));
                            got.push(loaded);
                        }
                        Err(e) => failed = Some((path, e)),
                    }
                }
                Ok((got, held, failed))
            })?;
            rows.extend(got);
            held = total;
            size = size.saturating_mul(2);
            if let Some((path, e)) = failed {
                return match paths.iter().position(|p| *p == path) {
                    Some(at) if at > 0 => Ok((rows, at)),
                    _ => Err(e),
                };
            }
        }
        let covered = match rows.last() {
            Some(last) if held > max_bytes => {
                paths.iter().position(|p| *p == last.path).map_or(paths.len(), |at| at + 1)
            }
            _ => paths.len(),
        };
        Ok((rows, covered))
    }

    fn put_registration(&self, rec: &RegistrationRecord) -> io::Result<()> {
        let pool = self.backend.pool();
        let row = RegRow::new(rec)?;
        self.backend.block(async move {
            let mut tx = pool.begin().await.map_err(to_io)?;
            row.insert(&mut tx, true).await?;
            tx.commit().await.map_err(to_io)?;
            Ok(())
        })
    }

    fn create_registration(&self, rec: &RegistrationRecord, cap: usize) -> io::Result<bool> {
        let pool = self.backend.pool();
        let row = RegRow::new(rec)?;
        let (kind, owner) = (rec.kind.clone(), rec.owner.clone());
        let cap = i64::try_from(cap).unwrap_or(i64::MAX);
        self.backend.block(async move {
            let mut tx = pool.begin().await.map_err(to_io)?;
            // One owner's creates of one kind run one at a time across nodes: the lock is taken before the
            // count, so the count sees every earlier create. Without it, READ COMMITTED creators racing at
            // the cap would each count the same rows and all insert. A hash collision only makes two
            // unrelated creates wait for each other. Kinds are fixed words, so `kind:owner` is unambiguous.
            sqlx::query("SELECT pg_advisory_xact_lock($1, hashtext($2 || ':' || $3))")
                .bind(REG_CREATE_LOCK_CLASS)
                .bind(&kind)
                .bind(&owner)
                .execute(&mut *tx)
                .await
                .map_err(to_io)?;
            let held: i64 = sqlx::query_scalar("SELECT count(*) FROM registrations WHERE owner = $1 AND kind = $2")
                .bind(&owner)
                .bind(&kind)
                .fetch_one(&mut *tx)
                .await
                .map_err(to_io)?;
            if held >= cap {
                tx.rollback().await.map_err(to_io)?;
                return Ok(false);
            }
            row.insert(&mut tx, false).await?;
            tx.commit().await.map_err(to_io)?;
            Ok(true)
        })
    }

    fn decides_outcomes(&self) -> bool {
        true
    }

    fn record_registration_outcome(
        &self,
        rec: &RegistrationRecord,
        started_at: u64,
        outcome: &str,
        code: Option<&str>,
    ) -> io::Result<Option<crate::store::RegOutcome>> {
        let pool = self.backend.pool();
        let (id, outcome, code) = (rec.id.clone(), outcome.to_string(), code.map(str::to_string));
        let at = started_at as i64;
        type Row = (Option<String>, Option<String>, i64, i64, i64);
        self.backend.block(async move {
            // One atomic statement from the node that won the claim. The node's own copy of the
            // record may be stale, so EVERY outcome comes here and the row decides: the streak is
            // counted from the row, an outcome older than the newest applied is refused, an `ok`
            // over an `ok` and a repeated identical skip change nothing (write on change), and a
            // row deleted meanwhile matches nothing (no insert). An `ok` keeps the last error.
            let won: Option<Row> = sqlx::query_as(
                "UPDATE registrations SET \
                   consecutive_failures = CASE $2::text WHEN 'ok' THEN 0 \
                     WHEN 'error' THEN consecutive_failures + 1 ELSE consecutive_failures END, \
                   last_error_code = CASE WHEN $2::text = 'ok' THEN last_error_code ELSE $3::text END, \
                   last_error_at = CASE WHEN $2::text = 'ok' THEN last_error_at ELSE $4::bigint END, \
                   last_outcome = $2::text, last_outcome_at = $4::bigint \
                 WHERE id = $1 AND (last_outcome IS NULL OR last_outcome_at <= $4::bigint) \
                   AND NOT ($2::text = 'ok' AND last_outcome IS NOT DISTINCT FROM 'ok') \
                   AND NOT ($2::text = 'skipped' AND last_outcome IS NOT DISTINCT FROM 'skipped' \
                            AND last_error_code IS NOT DISTINCT FROM $3::text) \
                 RETURNING last_outcome, last_error_code, last_error_at, consecutive_failures, last_outcome_at",
            )
            .bind(&id)
            .bind(&outcome)
            .bind(&code)
            .bind(at)
            .fetch_optional(&pool)
            .await
            .map_err(to_io)?;
            let row = match won {
                Some(r) => Some(r),
                // Nothing changed (or the row is gone): read the row so the node's copy catches up.
                None => sqlx::query_as(
                    "SELECT last_outcome, last_error_code, last_error_at, consecutive_failures, \
                     last_outcome_at FROM registrations WHERE id = $1",
                )
                .bind(&id)
                .fetch_optional(&pool)
                .await
                .map_err(to_io)?,
            };
            Ok(row.map(|(last, code, err_at, fails, at)| crate::store::RegOutcome {
                last,
                error_code: code,
                error_at: err_at.max(0) as u64,
                consecutive_failures: fails.max(0) as u64,
                at: at.max(0) as u64,
            }))
        })
    }

    fn registrations(&self) -> io::Result<Vec<RegistrationRecord>> {
        let pool = self.backend.pool();
        self.backend.block(async move {
            // Read the denormalized `last_fired_unix` column alongside the jsonb and let
            // it OVERRIDE the value embedded in the record: `claim_schedule` advances only
            // the column (review P-M6), so the column is authoritative on reload.
            type Row = (serde_json::Value, i64, Option<String>, Option<String>, i64, i64, i64);
            let rows: Vec<Row> = sqlx::query_as(
                "SELECT record, last_fired_unix, last_outcome, last_error_code, last_error_at, \
                 consecutive_failures, last_outcome_at FROM registrations ORDER BY id",
            )
            .fetch_all(&pool)
            .await
            .map_err(to_io)?;
            let mut out = Vec::with_capacity(rows.len());
            for (v, last_fired, last, code, err_at, fails, at) in rows {
                // B-3/m-5, 2026-09-24: a registration record holds REGISTRANT-chosen
                // `target`/`owner`/input. ROUND 2 R2-m2: `map_stored_row_err`
                // (kind "registration"), never `map_deployment_row_err` --
                // a registration row is not a deployments record (n-4:
                // still names no line/column).
                let mut rec: RegistrationRecord =
                    serde_json::from_value(v).map_err(|e| map_stored_row_err(e, "registration"))?;
                rec.last_fired_unix = last_fired as u64;
                rec.outcome = crate::store::RegOutcome {
                    last,
                    error_code: code,
                    error_at: err_at.max(0) as u64,
                    consecutive_failures: fails.max(0) as u64,
                    at: at.max(0) as u64,
                };
                out.push(rec);
            }
            Ok(out)
        })
    }

    fn registration_present_shared(&self, id: &str) -> io::Result<Option<bool>> {
        if has_nul(id) {
            return Ok(Some(false));
        }
        let pool = self.backend.pool();
        let id = id.to_string();
        self.backend.block(async move {
            let present: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM registrations WHERE id = $1)")
                .bind(&id)
                .fetch_one(&pool)
                .await
                .map_err(to_io)?;
            Ok(Some(present))
        })
    }

    fn delete_registration(&self, id: &str) -> io::Result<()> {
        let pool = self.backend.pool();
        let id = id.to_string();
        self.backend.block(async move {
            sqlx::query("DELETE FROM registrations WHERE id = $1").bind(&id).execute(&pool).await.map_err(to_io)?;
            Ok(())
        })
    }

    fn put_grant(&self, rec: &GrantRecord) -> io::Result<()> {
        let pool = self.backend.pool();
        let id = rec.id.clone();
        let subject = rec.subject.clone();
        let actor_sub = match &rec.actor {
            GrantActor::Principal { sub } => Some(sub.clone()),
            GrantActor::Client { .. } => None,
        };
        let created_at = rec.created_at as i64;
        let exchanged_at = rec.exchanged_at.map(|v| v as i64);
        let record = serde_json::to_value(rec).map_err(to_io)?;
        self.backend.block(async move {
            sqlx::query(
                "INSERT INTO grants (id, subject, actor_sub, created_at, exchanged_at, record) \
                 VALUES ($1, $2, $3, $4, $6, $5) \
                 ON CONFLICT (id) DO UPDATE SET \
                   subject = EXCLUDED.subject, actor_sub = EXCLUDED.actor_sub, \
                   created_at = EXCLUDED.created_at, exchanged_at = EXCLUDED.exchanged_at, \
                   record = EXCLUDED.record",
            )
            .bind(&id)
            .bind(&subject)
            .bind(&actor_sub)
            .bind(created_at)
            .bind(&record)
            .bind(exchanged_at)
            .execute(&pool)
            .await
            .map_err(to_io)?;
            Ok(())
        })
    }

    fn create_grant_record(
        &self,
        rec: &GrantRecord,
        now: u64,
        prune_limit: usize,
        cap: usize,
    ) -> io::Result<Option<usize>> {
        let pool = self.backend.pool();
        let id = rec.id.clone();
        let subject = rec.subject.clone();
        let actor_sub = match &rec.actor {
            GrantActor::Principal { sub } => Some(sub.clone()),
            GrantActor::Client { .. } => None,
        };
        let created_at = rec.created_at as i64;
        let exchanged_at = rec.exchanged_at.map(|v| v as i64);
        let record = serde_json::to_value(rec).map_err(to_io)?;
        let now = now as i64;
        let limit = prune_limit as i64;
        let cap = cap as i64;
        self.backend.block(async move {
            let mut tx = pool.begin().await.map_err(to_io)?;
            // Serialize one subject's creations across nodes, so the cap check and
            // the insert are atomic (M4).
            sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
                .bind(&subject)
                .execute(&mut *tx)
                .await
                .map_err(to_io)?;
            let live: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM grants \
                 WHERE subject = $1 AND (record->>'expires_at')::bigint > $2 \
                   AND NOT (record ? 'prefixes')",
            )
            .bind(&subject)
            .bind(now)
            .fetch_one(&mut *tx)
            .await
            .map_err(to_io)?;
            if live >= cap {
                return Ok(None);
            }
            let removed = sqlx::query(
                "DELETE FROM grants WHERE id IN ( \
                   SELECT id FROM grants \
                   WHERE subject = $1 AND id <> $2 AND (record->>'expires_at')::bigint <= $3 \
                   ORDER BY (record->>'expires_at')::bigint, id LIMIT $4)",
            )
            .bind(&subject)
            .bind(&id)
            .bind(now)
            .bind(limit)
            .execute(&mut *tx)
            .await
            .map_err(to_io)?
            .rows_affected();
            sqlx::query(
                "INSERT INTO grants (id, subject, actor_sub, created_at, exchanged_at, record) \
                 VALUES ($1, $2, $3, $4, $5, $6)",
            )
            .bind(&id)
            .bind(&subject)
            .bind(&actor_sub)
            .bind(created_at)
            .bind(exchanged_at)
            .bind(&record)
            .execute(&mut *tx)
            .await
            .map_err(to_io)?;
            tx.commit().await.map_err(to_io)?;
            Ok(Some(removed as usize))
        })
    }

    fn record_exchange(
        &self,
        id: &str,
        now: u64,
        rotation: Option<&crate::store::SecretRotation>,
    ) -> io::Result<Option<GrantRecord>> {
        let pool = self.backend.pool();
        let (id, rotation) = (id.to_string(), rotation.cloned());
        self.backend.block(async move {
            // The row lock serializes this read-modify-write with every other
            // writer of the row (a PATCH, a revocation, another exchange): every
            // field the exchange does not own is taken from the LOCKED row, never
            // from the caller's earlier read (X1). The `exchanged_at` COLUMN is the
            // source of truth and is set once.
            let mut tx = pool.begin().await.map_err(to_io)?;
            let row: Option<(serde_json::Value, Option<i64>)> =
                sqlx::query_as("SELECT record, exchanged_at FROM grants WHERE id = $1 FOR UPDATE")
                    .bind(&id)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(to_io)?;
            let Some((value, exchanged_at)) = row else {
                return Ok(None);
            };
            let mut g: GrantRecord = serde_json::from_value(value).map_err(|e| map_stored_row_err(e, "grant"))?;
            g.exchanged_at = exchanged_at.map(|v| v as u64);
            if !g.apply_exchange(now, rotation.as_ref()) {
                return Ok(None);
            }
            let record = serde_json::to_value(&g).map_err(to_io)?;
            let column = g.exchanged_at.map(|v| v as i64);
            sqlx::query("UPDATE grants SET record = $2, exchanged_at = $3 WHERE id = $1")
                .bind(&id)
                .bind(&record)
                .bind(column)
                .execute(&mut *tx)
                .await
                .map_err(to_io)?;
            tx.commit().await.map_err(to_io)?;
            Ok(Some(g))
        })
    }

    fn consume_client_code(&self, code_hash: &str) -> io::Result<Option<GrantRecord>> {
        if has_nul(code_hash) {
            return Ok(None);
        }
        let pool = self.backend.pool();
        let code_hash = code_hash.to_string();
        self.backend.block(async move {
            let mut tx = pool.begin().await.map_err(to_io)?;
            // `FOR UPDATE` makes two concurrent redeems of one code serialize: the
            // second finds the code already cleared.
            let row: Option<(String, serde_json::Value, Option<i64>)> = sqlx::query_as(
                "SELECT id, record, exchanged_at FROM grants \
                 WHERE record ? 'pending_code' AND record->'pending_code'->>'hash' = $1 FOR UPDATE",
            )
            .bind(&code_hash)
            .fetch_optional(&mut *tx)
            .await
            .map_err(to_io)?;
            let Some((id, value, exchanged_at)) = row else {
                return Ok(None);
            };
            let before: GrantRecord = serde_json::from_value(value).map_err(|e| map_stored_row_err(e, "grant"))?;
            let mut after = before.clone();
            after.exchanged_at = exchanged_at.map(|v| v as u64);
            after.pending_code = None;
            let record = serde_json::to_value(&after).map_err(to_io)?;
            sqlx::query("UPDATE grants SET record = $2 WHERE id = $1")
                .bind(&id)
                .bind(&record)
                .execute(&mut *tx)
                .await
                .map_err(to_io)?;
            tx.commit().await.map_err(to_io)?;
            Ok(Some(before))
        })
    }

    fn set_initial_secret(&self, id: &str, now: u64, secret_hash: &str) -> io::Result<bool> {
        let pool = self.backend.pool();
        let (id, secret_hash) = (id.to_string(), secret_hash.to_string());
        self.backend.block(async move {
            let mut tx = pool.begin().await.map_err(to_io)?;
            let row: Option<(serde_json::Value, Option<i64>)> =
                sqlx::query_as("SELECT record, exchanged_at FROM grants WHERE id = $1 FOR UPDATE")
                    .bind(&id)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(to_io)?;
            let Some((value, exchanged_at)) = row else {
                return Ok(false);
            };
            let mut g: GrantRecord = serde_json::from_value(value).map_err(|e| map_stored_row_err(e, "grant"))?;
            g.exchanged_at = exchanged_at.map(|v| v as u64);
            if !g.apply_initial_secret(now, &secret_hash) {
                return Ok(false);
            }
            let record = serde_json::to_value(&g).map_err(to_io)?;
            sqlx::query("UPDATE grants SET record = $2 WHERE id = $1")
                .bind(&id)
                .bind(&record)
                .execute(&mut *tx)
                .await
                .map_err(to_io)?;
            tx.commit().await.map_err(to_io)?;
            Ok(true)
        })
    }

    fn grant(&self, id: &str) -> io::Result<Option<GrantRecord>> {
        if has_nul(id) {
            return Ok(None);
        }
        let pool = self.backend.pool();
        let id = id.to_string();
        self.backend.block(async move {
            let row: Option<(serde_json::Value, Option<i64>)> =
                sqlx::query_as("SELECT record, exchanged_at FROM grants WHERE id = $1")
                    .bind(&id)
                    .fetch_optional(&pool)
                    .await
                    .map_err(to_io)?;
            row.map(|(v, ex)| {
                let mut g: GrantRecord = serde_json::from_value(v).map_err(|e| map_stored_row_err(e, "grant"))?;
                g.exchanged_at = ex.map(|v| v as u64);
                Ok(g)
            })
            .transpose()
        })
    }

    fn delete_all_grants(&self) -> io::Result<()> {
        let pool = self.backend.pool();
        self.backend.block(async move {
            sqlx::query("DELETE FROM grants").execute(&pool).await.map_err(to_io)?;
            Ok(())
        })
    }

    fn patch_grant_fields(
        &self,
        id: &str,
        subject: &str,
        now: u64,
        patch: &crate::store::GrantPatch,
    ) -> io::Result<Option<GrantRecord>> {
        let pool = self.backend.pool();
        let (id, subject, patch) = (id.to_string(), subject.to_string(), patch.clone());
        self.backend.block(async move {
            // The row lock serializes this read-modify-write with any other writer
            // of the row (an exchange, a revocation): the fields a patch does not
            // own are taken from the locked row, never from an earlier read.
            let mut tx = pool.begin().await.map_err(to_io)?;
            let row: Option<(serde_json::Value, Option<i64>)> =
                sqlx::query_as("SELECT record, exchanged_at FROM grants WHERE id = $1 FOR UPDATE")
                    .bind(&id)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(to_io)?;
            let Some((value, exchanged_at)) = row else {
                return Ok(None);
            };
            let mut g: GrantRecord = serde_json::from_value(value).map_err(|e| map_stored_row_err(e, "grant"))?;
            if g.subject != subject || !g.is_live(now) {
                return Ok(None);
            }
            g.exchanged_at = exchanged_at.map(|v| v as u64);
            patch.apply(&mut g);
            let record = serde_json::to_value(&g).map_err(to_io)?;
            sqlx::query("UPDATE grants SET record = $2 WHERE id = $1")
                .bind(&id)
                .bind(&record)
                .execute(&mut *tx)
                .await
                .map_err(to_io)?;
            tx.commit().await.map_err(to_io)?;
            Ok(Some(g))
        })
    }

    fn grants(&self) -> io::Result<Vec<GrantRecord>> {
        let pool = self.backend.pool();
        self.backend.block(async move {
            let rows: Vec<serde_json::Value> =
                sqlx::query_scalar("SELECT record FROM grants ORDER BY id").fetch_all(&pool).await.map_err(to_io)?;
            rows.into_iter().map(|v| serde_json::from_value(v).map_err(|e| map_stored_row_err(e, "grant"))).collect()
        })
    }

    fn grants_of_subject(&self, subject: &str) -> io::Result<Vec<GrantRecord>> {
        if has_nul(subject) {
            return Ok(Vec::new());
        }
        let pool = self.backend.pool();
        let subject = subject.to_string();
        self.backend.block(async move {
            let rows: Vec<serde_json::Value> =
                sqlx::query_scalar("SELECT record FROM grants WHERE subject = $1 ORDER BY id")
                    .bind(&subject)
                    .fetch_all(&pool)
                    .await
                    .map_err(to_io)?;
            rows.into_iter().map(|v| serde_json::from_value(v).map_err(|e| map_stored_row_err(e, "grant"))).collect()
        })
    }

    fn grants_for_actor(&self, actor_sub: &str) -> io::Result<Vec<GrantRecord>> {
        if has_nul(actor_sub) {
            return Ok(Vec::new());
        }
        let pool = self.backend.pool();
        let actor_sub = actor_sub.to_string();
        self.backend.block(async move {
            let rows: Vec<serde_json::Value> =
                sqlx::query_scalar("SELECT record FROM grants WHERE actor_sub = $1 ORDER BY id")
                    .bind(&actor_sub)
                    .fetch_all(&pool)
                    .await
                    .map_err(to_io)?;
            rows.into_iter().map(|v| serde_json::from_value(v).map_err(|e| map_stored_row_err(e, "grant"))).collect()
        })
    }

    fn exchanged_grants_for_actor(&self, actor_sub: &str) -> io::Result<Vec<GrantRecord>> {
        if has_nul(actor_sub) {
            return Ok(Vec::new());
        }
        let pool = self.backend.pool();
        let actor_sub = actor_sub.to_string();
        self.backend.block(async move {
            let rows: Vec<serde_json::Value> = sqlx::query_scalar(
                "SELECT record FROM grants \
                 WHERE actor_sub = $1 AND exchanged_at IS NOT NULL ORDER BY id",
            )
            .bind(&actor_sub)
            .fetch_all(&pool)
            .await
            .map_err(to_io)?;
            rows.into_iter().map(|v| serde_json::from_value(v).map_err(|e| map_stored_row_err(e, "grant"))).collect()
        })
    }

    fn delete_grant(&self, id: &str) -> io::Result<()> {
        let pool = self.backend.pool();
        let id = id.to_string();
        self.backend.block(async move {
            sqlx::query("DELETE FROM grants WHERE id = $1").bind(&id).execute(&pool).await.map_err(to_io)?;
            Ok(())
        })
    }

    fn wipe_all(&self) -> io::Result<()> {
        let pool = self.backend.pool();
        self.backend.block(async move {
            // `host_keys` is deliberately absent: a reset wipes data, not the host's page-token
            // key, which every node shares (ADR-0071 A4). `identity_mode` stays with the identity key.
            // TRUNCATE every table. NOT `RESTART IDENTITY`: the event_log bigserial
            // (the SSE cursor seq) must SURVIVE a reset (ADR-0047 "seq survives"), so
            // sequences keep advancing across a wipe.
            //
            // The event log's ledger is locked FIRST: a publish holds it and then needs event_log, so
            // TRUNCATE's ACCESS EXCLUSIVE lock taken first would deadlock against one. The reset clears the
            // ledger and the marks, and raises both `trimmed_to` and `marks_floor` to the highest seq the
            // log ever held, so a cursor from before the reset (and a node still behind it) is told of a gap.
            let mut tx = pool.begin().await.map_err(to_io)?;
            let (trimmed_to, floor): (i64, i64) =
                sqlx::query_as("SELECT trimmed_to, marks_floor FROM event_log_ledger WHERE id = 1 FOR UPDATE")
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(to_io)?;
            // The next seq, spent here: above every seq the log ever held, so even a cursor (or a peer's
            // drain position) at the newest pre-reset event is below it.
            let top: i64 = sqlx::query_scalar("SELECT nextval(pg_get_serial_sequence('event_log', 'seq'))")
                .fetch_one(&mut *tx)
                .await
                .map_err(to_io)?;
            let reset_at = top.max(trimmed_to).max(floor);
            // TRUNCATE locks the tables in the order listed, so the order is the writers' own: a row before its
            // counts, and `blob_refs` after both row tables (whose triggers write it) but before the pins and bytes.
            sqlx::query(
                "TRUNCATE object_attrs, object_counts, deployments, blob_refs, blob_pins, blobs, registrations, grants, \
                 idempotency, operations, quota_usage, event_log, event_prune_marks, subscription_cursors",
            )
            .execute(&mut *tx)
            .await
            .map_err(to_io)?;
            sqlx::query(
                "UPDATE event_log_ledger SET bytes = 0, n_rows = 0, n_marks = 0, trimmed_to = $1, marks_floor = $1 WHERE id = 1",
            )
            .bind(reset_at)
            .execute(&mut *tx)
            .await
            .map_err(to_io)?;
            tx.commit().await.map_err(to_io)?;
            Ok(())
        })
    }

    fn page_token_key(&self, fresh: &[u8; 32]) -> io::Result<zeroize::Zeroizing<[u8; 32]>> {
        let pool = self.backend.pool();
        let fresh = zeroize::Zeroizing::new(fresh.to_vec());
        self.backend.block(async move {
            sqlx::query("INSERT INTO host_keys (name, key) VALUES ('page-token', $1) ON CONFLICT (name) DO NOTHING")
                .bind(&fresh[..])
                .execute(&pool)
                .await
                .map_err(to_io)?;
            let got: Option<Vec<u8>> = sqlx::query_scalar("SELECT key FROM host_keys WHERE name = 'page-token'")
                .fetch_optional(&pool)
                .await
                .map_err(to_io)?;
            let got = zeroize::Zeroizing::new(got.unwrap_or_default());
            host_key_32(&got)
        })
    }

    fn load_page_token_key(&self) -> io::Result<Option<zeroize::Zeroizing<[u8; 32]>>> {
        let pool = self.backend.pool();
        self.backend.block(async move {
            let got: Option<Vec<u8>> = sqlx::query_scalar("SELECT key FROM host_keys WHERE name = 'page-token'")
                .fetch_optional(&pool)
                .await
                .map_err(to_io)?;
            match got {
                None => Ok(None),
                Some(v) => host_key_32(&zeroize::Zeroizing::new(v)).map(Some),
            }
        })
    }

    fn load_identity_key(&self) -> io::Result<Option<zeroize::Zeroizing<[u8; 32]>>> {
        self.load_host_key("identity")
    }

    fn put_identity_key(&self, key: &[u8; 32], replace: bool) -> io::Result<zeroize::Zeroizing<[u8; 32]>> {
        self.put_host_key("identity", key, replace)?;
        self.load_host_key("identity")?.ok_or_else(|| io::Error::other("identity key: the row vanished"))
    }

    fn identity_key_id(&self) -> io::Result<Option<[u8; 32]>> {
        Ok(self.load_host_key("identity-id")?.map(|k| *k))
    }

    fn put_identity_key_id(&self, id: &[u8; 32]) -> io::Result<()> {
        self.put_host_key("identity-id", id, true)
    }

    fn identity_mode(&self) -> io::Result<Option<crate::identity::IdentityMode>> {
        let pool = self.backend.pool();
        self.backend.block(async move {
            let got: Option<String> = sqlx::query_scalar("SELECT mode FROM identity_mode WHERE id = 1")
                .fetch_optional(&pool)
                .await
                .map_err(mode_table_err)?;
            got.map(|m| {
                crate::identity::IdentityMode::parse(&m)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "identity_mode holds an unknown mode"))
            })
            .transpose()
        })
    }

    fn put_identity_mode(&self, mode: crate::identity::IdentityMode) -> io::Result<()> {
        let pool = self.backend.pool();
        self.backend.block(async move {
            sqlx::query("INSERT INTO identity_mode (id, mode) VALUES (1, $1) ON CONFLICT (id) DO UPDATE SET mode = EXCLUDED.mode")
                .bind(mode.as_str())
                .execute(&pool)
                .await
                .map_err(mode_table_err)?;
            Ok(())
        })
    }

    fn claim_identity_mode(&self, mode: crate::identity::IdentityMode) -> io::Result<crate::identity::IdentityMode> {
        let pool = self.backend.pool();
        self.backend.block(async move {
            // The read is its own statement: after a conflicting insert it sees the winner's committed row.
            sqlx::query("INSERT INTO identity_mode (id, mode) VALUES (1, $1) ON CONFLICT (id) DO NOTHING")
                .bind(mode.as_str())
                .execute(&pool)
                .await
                .map_err(mode_table_err)?;
            let recorded: String = sqlx::query_scalar("SELECT mode FROM identity_mode WHERE id = 1")
                .fetch_one(&pool)
                .await
                .map_err(mode_table_err)?;
            crate::identity::IdentityMode::parse(&recorded)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "identity_mode holds an unknown mode"))
        })
    }

    fn checkpoint(&self, _dest: &Path) -> io::Result<()> {
        // Postgres has its own point-in-time backup story (pg_dump, WAL archiving,
        // managed snapshots) that is far better than copying state through the host.
        // The file-copy checkpoint (ADR-0048) is an FsStore affordance; refuse here
        // rather than silently producing an empty/partial snapshot.
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "checkpoint is not supported for the postgresql backend; use the database's own \
             snapshot/backup tooling (pg_dump, WAL archiving, or a managed snapshot)",
        ))
    }

    fn supports_checkpoint(&self) -> bool {
        // Postgres has its own backup tooling (see `checkpoint`); the file-copy
        // checkpoint does not apply, so discovery must NOT advertise `admin-checkpoint`
        // on this backend (else the endpoint would 500 on a token a client trusted).
        false
    }
}

#[cfg(test)]
mod tests {
    use super::{map_deployment_row_err, map_deployment_row_err_naming, map_stored_row_err, UnknownKind};

    /// The deployment reads add the next step, and still echo nothing that is stored.
    #[test]
    fn map_deployment_row_err_naming_says_what_to_do() {
        let parse = |field: &str, v: serde_json::Value| {
            let mut rec = serde_json::json!({"route": "SENTINEL:go", "kind": "action", "sha256": "z", "fuel": 1,
                "memory_bytes": 1, "wall_clock_ms": 1});
            rec[field] = v;
            let found = UnknownKind::in_record(&rec);
            let e = serde_json::from_value::<crate::store::DeploymentRecord>(rec).map(drop).expect_err("malformed");
            map_deployment_row_err_naming(e, found).to_string()
        };
        assert_eq!(
            parse("fuel", serde_json::json!("SENTINEL")),
            "invalid deployments record (schema mismatch); restore deployments from a backup"
        );
        let kind = parse("kind", serde_json::json!("SENTINEL"));
        assert!(kind.starts_with("invalid deployments record: "), "{kind}");
        assert!(
            kind.ends_with("; set that record's kind to 'function' or 'action', or restore deployments from a backup"),
            "{kind}"
        );
        assert!(!kind.contains("SENTINEL"), "{kind}");
    }

    /// ADR-0100 D10: a `Category::Data`
    /// error never echoes the offending scalar. Exercised directly against the
    /// mapping function -- `serde_json`'s error classification doesn't depend
    /// on a live PostgreSQL connection, so a PG-gated live pin would prove no
    /// more than this unit test does (the review's own offered alternative).
    #[test]
    fn map_deployment_row_err_never_echoes_a_category_data_scalar() {
        #[derive(Debug, serde::Deserialize)]
        struct Probe {
            #[allow(dead_code)]
            n: u64,
        }
        let v = serde_json::json!({"n": "SENTINEL-DEPLOY-ROUTE"});
        let e = serde_json::from_value::<Probe>(v).expect_err("wrong type must fail to parse");
        assert_eq!(e.classify(), serde_json::error::Category::Data);
        let io_err = map_deployment_row_err(e);
        let text = io_err.to_string();
        assert!(!text.contains("SENTINEL-DEPLOY-ROUTE"), "{text:?}");
        assert_eq!(text, "invalid deployments record (schema mismatch)");
    }

    /// A category this mapping does NOT special-case stays on `to_io`'s
    /// ordinary `Display` (defensive -- `from_value` never actually produces
    /// Syntax/Eof, since it parses an already-decoded `Value`, not raw bytes).
    #[test]
    fn map_deployment_row_err_keeps_non_data_categories_as_is() {
        let e = serde_json::from_str::<serde_json::Value>("").expect_err("empty input");
        assert_eq!(e.classify(), serde_json::error::Category::Eof);
        let io_err = map_deployment_row_err(e);
        assert!(io_err.to_string().contains("EOF"), "{io_err}");
    }

    /// R2-m2: an OBJECT-ATTRS row's mapping
    /// must name the record kind accurately -- never the "deployments" text
    /// (an operator chasing a corrupt attrs row must not be told it is a
    /// deployments record).
    #[test]
    fn map_deployment_row_err_object_kind_names_the_record_kind_accurately() {
        #[derive(Debug, serde::Deserialize)]
        struct Probe {
            #[allow(dead_code)]
            n: u64,
        }
        let v = serde_json::json!({"n": "SENTINEL-OBJECT-ATTR"});
        let e = serde_json::from_value::<Probe>(v).expect_err("wrong type must fail to parse");
        let text = map_stored_row_err(e, "object").to_string();
        assert!(!text.contains("SENTINEL-OBJECT-ATTR"), "{text:?}");
        assert!(!text.contains("deployments"), "{text:?}");
        assert_eq!(text, "invalid object record (schema mismatch)");
    }

    /// R2-m2: a REGISTRATION row's mapping
    /// must likewise name its own kind, never "deployments".
    #[test]
    fn map_deployment_row_err_registration_kind_names_the_record_kind_accurately() {
        #[derive(Debug, serde::Deserialize)]
        struct Probe {
            #[allow(dead_code)]
            n: u64,
        }
        let v = serde_json::json!({"n": "SENTINEL-REGISTRATION"});
        let e = serde_json::from_value::<Probe>(v).expect_err("wrong type must fail to parse");
        let text = map_stored_row_err(e, "registration").to_string();
        assert!(!text.contains("SENTINEL-REGISTRATION"), "{text:?}");
        assert!(!text.contains("deployments"), "{text:?}");
        assert_eq!(text, "invalid registration record (schema mismatch)");
    }

    /// B-3/m-5: the mapper is
    /// `Category::Data`-safe for EVERY JSON shape a stored row can go wrong
    /// in, not just a wrong-typed string -- a numeric, bool, null, array or
    /// nested-object value, and a missing field entirely, must all collapse
    /// to the same fixed, position-free message.
    #[test]
    fn map_deployment_row_err_never_echoes_any_category_data_json_value_type() {
        #[derive(Debug, serde::Deserialize)]
        struct Probe {
            #[allow(dead_code)]
            n: u64,
        }
        let cases: &[(&str, serde_json::Value)] = &[
            ("string", serde_json::json!({"n": "SENTINEL-STRING"})),
            ("float", serde_json::json!({"n": 3.25})),
            ("bool", serde_json::json!({"n": true})),
            ("null", serde_json::json!({"n": null})),
            ("array", serde_json::json!({"n": ["SENTINEL-ARRAY"]})),
            ("nested object", serde_json::json!({"n": {"k": "SENTINEL-OBJECT"}})),
            ("missing field", serde_json::json!({})),
        ];
        for (label, v) in cases {
            let e = serde_json::from_value::<Probe>(v.clone())
                .err()
                .unwrap_or_else(|| panic!("{label}: must fail to parse"));
            assert_eq!(e.classify(), serde_json::error::Category::Data, "{label}: wrong error category");
            let io_err = map_deployment_row_err(e);
            assert_eq!(
                io_err.to_string(),
                "invalid deployments record (schema mismatch)",
                "{label}: must collapse to the fixed, position-free message"
            );
        }
    }

    /// B-3/m-5: `map_deployment_row_err`/`map_stored_row_err` are proved safe
    /// for every JSON type above, but every `serde_json::from_value` call
    /// site in this file's PRODUCTION code (the `#[cfg(test)] mod tests`
    /// block below this line is excluded, since its own probe calls are
    /// test fixtures, not stored-row sites) must route through ONE of them
    /// -- proving each open site is mapped, not left on a naked, echoing
    /// `.map_err(to_io)`. A revert of ANY site to a naked `to_io` is caught
    /// the same way (m-5's own named residual: reverting a mapped site must
    /// go RED here too, not just leave the mappers' own direct-call unit
    /// tests passing).
    ///
    /// R2-m3: the round-1 scan matched only
    /// the literal `serde_json::from_value(` substring, so a turbofish
    /// spelling -- `serde_json::from_value::<T>(v)` -- has NO `(` directly
    /// after `from_value` (the generic argument list sits in between) and
    /// evaded detection entirely (the reviewer's MUT-G: `get_attrs`
    /// rewritten with a turbofish and a naked `.map_err(to_io)` stayed
    /// GREEN). The scan now matches the bare `serde_json::from_value`
    /// identifier and accepts EITHER an immediate `(` or a turbofish
    /// `::<` after it, with a boundary check so a hypothetical
    /// `from_valueSomethingElse` (an unrelated identifier merely starting
    /// the same way) is never mistaken for a call.
    /// Shared by both structural scans below: the file's own source with the
    /// `#[cfg(test)] mod tests { ... }` block (this very module) stripped --
    /// the P-1 undriven-source-scan / c1 `count_production_eprintln`
    /// precedent for "production code only".
    fn production_src() -> String {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/pg/store.rs");
        let full_src = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        let mut production = String::with_capacity(full_src.len());
        let lines: Vec<&str> = full_src.lines().collect();
        let mut in_test_mod = false;
        for (i, line) in lines.iter().enumerate() {
            if in_test_mod {
                if line == &"}" {
                    in_test_mod = false;
                }
                continue;
            }
            let next_is_mod_tests = lines.get(i + 1).is_some_and(|n| n.trim_start() == "mod tests {");
            if line.trim() == "#[cfg(test)]" && next_is_mod_tests {
                in_test_mod = true;
                continue;
            }
            production.push_str(line);
            production.push('\n');
        }
        production
    }

    /// Every `from_value` occurrence in `production`, boundary-checked
    /// (R2-m3: accepts a bare call OR a turbofish, and excludes a
    /// hypothetical `from_valueX`), as `(byte_index, statement_text)`.
    ///
    /// R3-n2: the needle used to be the QUALIFIED
    /// `serde_json::from_value`, so a site reached via `use
    /// serde_json::from_value;` and called BARE (`from_value(v)`, no
    /// `serde_json::` prefix) would evade this scan entirely -- the same
    /// masked-mutation shape R2-m3 already fixed for the turbofish
    /// spelling. The needle is now the bare identifier `from_value`, with a
    /// LEFT boundary check added (the character immediately before it must
    /// not be alphanumeric/`_`) so this can never match INSIDE a longer
    /// identifier; a `::`-qualified call still matches (the qualifying
    /// path's own `:` is not an identifier byte), so every existing site
    /// is still found exactly as before.
    fn from_value_call_sites(production: &str) -> Vec<(usize, &str)> {
        const NEEDLE: &str = "from_value";
        let mut out = Vec::new();
        for (idx, _) in production.match_indices(NEEDLE) {
            let before_is_ident =
                production[..idx].chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_');
            if before_is_ident {
                continue;
            }
            let after = &production[idx + NEEDLE.len()..];
            let is_ident_continuation = after.chars().next().is_some_and(|c| c.is_alphanumeric() || c == '_');
            if is_ident_continuation {
                continue;
            }
            if !(after.starts_with('(') || after.starts_with("::<")) {
                continue;
            }
            let window_end = (idx + 400).min(production.len());
            let window = &production[idx..window_end];
            // Cut at the statement-ending `;` so a LATER unrelated call
            // never contaminates this one's own chain (the query-rows
            // closure wraps the call in `.map(...)` before `.map_err(...)`,
            // so the window must be generous enough to reach past that).
            let stmt = window.split(';').next().unwrap_or(window);
            out.push((idx, stmt));
        }
        out
    }

    #[test]
    fn from_value_call_sites_also_catches_an_imported_bare_call_review_b6_c7b_sec_r3_n2() {
        // R3-n2: a hypothetical site reached via `use
        // serde_json::from_value;` and called BARE, with no `serde_json::`
        // prefix, must still be found -- not just the qualified spelling.
        let synthetic = "fn deployments() -> Result<(), std::io::Error> {\n    \
                          let x = from_value(v).map_err(to_io)?;\n\
                          }\n";
        let sites = from_value_call_sites(synthetic);
        assert_eq!(sites.len(), 1, "a bare, imported `from_value(` call must be found too: {sites:?}");
        assert!(sites[0].1.contains("from_value(v)"), "{sites:?}");
        // And a hypothetical `xfrom_value(` (an unrelated identifier merely
        // ENDING the same way) must NOT be mistaken for one -- the added
        // left-boundary check.
        let unrelated = "fn deployments() -> Result<(), std::io::Error> {\n    \
                          let x = xfrom_value(v).map_err(to_io)?;\n\
                          }\n";
        assert!(
            from_value_call_sites(unrelated).is_empty(),
            "`xfrom_value(` must not be mistaken for a `from_value` call site"
        );
    }

    #[test]
    fn every_serde_json_from_value_call_site_in_this_file_routes_through_the_shared_mapper() {
        let production = production_src();
        let mut unmapped = Vec::new();
        for (idx, stmt) in from_value_call_sites(&production) {
            if !(stmt.contains("map_deployment_row_err") || stmt.contains("map_stored_row_err")) {
                let line_no = production[..idx].matches('\n').count() + 1;
                unmapped.push(format!("line {line_no}: {stmt:?}"));
            }
        }
        assert!(
            unmapped.is_empty(),
            "B-3: every `serde_json::from_value` call in pg/store.rs must route its \
             `Category::Data` case through `map_deployment_row_err`/`map_stored_row_err` \
             (or an eventual shared/renamed form) -- unmapped call site(s):\n{}",
            unmapped.join("\n")
        );
    }

    /// R2-m2 (2026-09-24): being ROUTED through
    /// *a* mapper (the scan above) is not enough -- the mapper used at each
    /// site must name that record's own kind. The nearest enclosing `fn` name
    /// before each `serde_json::from_value` occurrence identifies its site;
    /// `deployments`/`deployment` must keep `map_deployment_row_err`
    /// UNCHANGED, and `get_attrs`/`query` (object attrs) and `registrations`
    /// must call `map_stored_row_err` with the literal `"object"` /
    /// `"registration"` respectively -- so a corrupt attrs or registration
    /// row is never misreported as a "deployments" record.
    #[test]
    fn every_serde_json_from_value_call_site_in_this_file_names_its_own_record_kind() {
        let production = production_src();
        let mut wrong = Vec::new();
        for (idx, stmt) in from_value_call_sites(&production) {
            let enclosing_fn = production[..idx]
                .rmatch_indices("    fn ")
                .next()
                .map(|(fn_idx, _)| {
                    let after = &production[fn_idx + "    fn ".len()..];
                    after.split(['(', '<']).next().unwrap_or("").trim()
                })
                .unwrap_or("<unknown>");
            let (expect_mapper, forbid, require): (&str, &[&str], &[&str]) = match enclosing_fn {
                "deployments" | "deployment" | "deployments_anchored_under" | "visit_declarations" => {
                    ("map_deployment_row_err", &["\"object\"", "\"registration\""], &[])
                }
                "get_attrs" | "get_attrs_pair" | "read_rules" | "query" | "load_rows" => {
                    ("map_stored_row_err", &[], &["\"object\""])
                }
                "registrations" => ("map_stored_row_err", &[], &["\"registration\""]),
                "grants"
                | "grant"
                | "grants_of_subject"
                | "grants_for_actor"
                | "exchanged_grants_for_actor"
                | "patch_grant_fields"
                | "record_exchange"
                | "consume_client_code"
                | "set_initial_secret" => ("map_stored_row_err", &["\"object\"", "\"registration\""], &["\"grant\""]),
                other => panic!(
                    "unexpected enclosing fn {other:?} for a from_value call -- this test's \
                     per-site table needs a new arm: {stmt:?}"
                ),
            };
            if !stmt.contains(expect_mapper) {
                wrong.push(format!("fn {enclosing_fn}: expected `{expect_mapper}`, statement was {stmt:?}"));
                continue;
            }
            for f in forbid {
                if stmt.contains(f) {
                    wrong.push(format!("fn {enclosing_fn}: must never pass {f} as its kind: {stmt:?}"));
                }
            }
            for r in require {
                if !stmt.contains(r) {
                    wrong.push(format!("fn {enclosing_fn}: must pass {r} as its kind: {stmt:?}"));
                }
            }
        }
        assert!(
            wrong.is_empty(),
            "R2-m2: every from_value call site must name its own record kind accurately:\n{}",
            wrong.join("\n")
        );
    }

    // ---- restact#378 / #456: byte-order range scan and keyset (ADR-0028 L7) ----

    use super::{build_query, build_select, prefix_upper_bound, BindValue, BuiltQuery};
    use crate::store::{Cursor, Query};

    #[test]
    fn lp_upper_bound() {
        let cases: &[(&str, Option<&str>)] = &[
            ("ws/", Some("ws0")),
            ("", None),
            ("a", Some("b")),
            ("a\u{10FFFF}", Some("b")),
            ("\u{10FFFF}", None),
            ("a\u{D7FF}", Some("a\u{E000}")),
            ("é", Some("ê")),
            ("a\u{10FFFF}\u{10FFFF}\u{10FFFF}", Some("b")),
            ("ab\u{10FFFF}\u{10FFFF}", Some("ac")),
            ("\u{10FFFF}\u{10FFFF}", None),
        ];
        for (input, want) in cases {
            assert_eq!(prefix_upper_bound(input).as_deref(), *want, "prefix_upper_bound({input:?})");
        }
    }

    /// The highest `$n` placeholder in `sql`.
    fn highest_placeholder(sql: &str) -> usize {
        let b = sql.as_bytes();
        let mut max = 0usize;
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'$' {
                let mut j = i + 1;
                while j < b.len() && b[j].is_ascii_digit() {
                    j += 1;
                }
                if j > i + 1 {
                    max = max.max(sql[i + 1..j].parse().unwrap());
                }
                i = j;
            } else {
                i += 1;
            }
        }
        max
    }

    #[test]
    fn lp_sql_is_bytewise() {
        let path_order = Query {
            prefix: "ws/".to_string(),
            limit: 51,
            cursor: Some(Cursor::new("ws/5", "ws/5")),
            ..Default::default()
        };
        let prop_desc = Query {
            prefix: "ws/".to_string(),
            order_by: Some("k".to_string()),
            descending: true,
            predicate: Some(("p".to_string(), "v".to_string())),
            limit: 51,
            cursor: Some(Cursor::new("m", "ws/5")),
            deadline: None,
        };
        for (label, q) in [("path order", &path_order), ("property order desc", &prop_desc)] {
            let built = build_query(q);
            let sql = &built.sql;
            assert!(!sql.to_uppercase().contains("LIKE"), "{label}: {sql}");
            let range = sql.contains("~>=~") && sql.contains("~<~");
            let c_range = sql.contains("COLLATE \"C\"");
            assert!(range || c_range, "{label}: prefix must be a byte range: {sql}");
            let dir = if q.descending { "USING ~>~" } else { "USING ~<~" };
            assert!(sql.contains(dir) || sql.contains("COLLATE \"C\""), "{label}: bytewise order expected: {sql}");
            assert!(
                !sql.contains(") > (") && !sql.contains(") < ("),
                "{label}: no row comparison (it uses the database collation): {sql}"
            );
            assert_eq!(built.binds.len(), highest_placeholder(sql), "{label}: a placeholder per bind: {sql}");
            // The prefix range itself: the lower bound is the prefix, the upper bound is
            // `prefix_upper_bound(prefix)`, each bound by placeholder.
            let bind_text = |n: usize| match &built.binds[n - 1] {
                BindValue::Text(t) => t.clone(),
                other => panic!("{label}: ${n} is not text: {other:?}"),
            };
            let after = |op: &str| -> usize {
                let at = sql.find(op).unwrap_or_else(|| panic!("{label}: no {op}: {sql}"));
                let rest = sql[at + op.len()..].trim_start();
                let digits: String =
                    rest.strip_prefix('$').unwrap().chars().take_while(|c| c.is_ascii_digit()).collect();
                digits.parse().unwrap()
            };
            let lo = after("object_path ~>=~");
            assert_eq!(bind_text(lo), q.prefix, "{label}: lower bound is the prefix: {sql}");
            let hi = after("object_path ~<~");
            assert_eq!(
                Some(bind_text(hi)),
                prefix_upper_bound(&q.prefix),
                "{label}: upper bound is prefix_upper_bound(prefix): {sql}"
            );
            assert!(
                matches!(built.binds.last(), Some(BindValue::Int(51))),
                "{label}: LIMIT is the last bind, never inlined: {:?} / {sql}",
                built.binds
            );
        }
        // An empty prefix has no prefix predicate at all.
        let none = build_query(&Query { limit: 51, ..Default::default() });
        assert!(!none.sql.to_uppercase().contains("LIKE"), "{}", none.sql);
        assert!(!none.sql.contains("~>=~"), "{}", none.sql);
        assert_eq!(none.binds.len(), highest_placeholder(&none.sql), "{}", none.sql);
    }

    fn lp_connect(url: &str) -> crate::pg::PgBackends {
        crate::pg::test_support::connect(url).expect("connect postgres")
    }

    /// Reserve two backends up front for a two-node test.
    fn two_nodes() -> crate::pg::test_support::Scope {
        crate::pg::test_support::scope_for(2, 0)
    }

    /// Reserve a backend plus the locker allowance for a test that also opens raw connections.
    fn with_lockers() -> crate::pg::test_support::Scope {
        crate::pg::test_support::scope_for(1, crate::pg::test_support::MAX_EXTRA_LOCKERS)
    }

    /// Every node of a `FORMAT JSON` plan tree, depth first.
    fn plan_nodes<'a>(node: &'a serde_json::Value, out: &mut Vec<&'a serde_json::Value>) {
        out.push(node);
        if let Some(children) = node.get("Plans").and_then(|p| p.as_array()) {
            for c in children {
                plan_nodes(c, out);
            }
        }
    }

    fn sql_literal(b: &BindValue) -> String {
        match b {
            BindValue::Text(t) => format!("'{}'", t.replace('\'', "''")),
            BindValue::Int(n) => n.to_string(),
        }
    }

    fn sql_type(b: &BindValue) -> &'static str {
        match b {
            BindValue::Text(_) => "text",
            BindValue::Int(_) => "int8",
        }
    }

    /// Seed a throwaway table state inside the open transaction on `conn`, then PREPARE and
    /// EXPLAIN each query under a forced generic plan. Returns the plans; the caller rolls back.
    async fn lp_plans(
        conn: &mut sqlx::PgConnection,
        tag: &str,
        queries: &[BuiltQuery],
    ) -> Result<Vec<serde_json::Value>, sqlx::Error> {
        use sqlx::Row;
        sqlx::raw_sql("BEGIN").execute(&mut *conn).await?;
        let seed = format!(
            "INSERT INTO object_attrs (object_path, attrs) \
               SELECT '{tag}/f/' || n, '{{}}'::jsonb FROM generate_series(1, 2000) n; \
             INSERT INTO object_attrs (object_path, attrs) \
               SELECT '{tag}/ws/' || n, '{{}}'::jsonb FROM generate_series(1, 5) n; \
             INSERT INTO object_attrs (object_path, attrs) \
               SELECT '@replay-floor/{tag}/' || n, '{{}}'::jsonb FROM generate_series(1, 2000) n"
        );
        sqlx::raw_sql(sqlx::AssertSqlSafe(seed)).execute(&mut *conn).await?;
        sqlx::raw_sql("ANALYZE object_attrs").execute(&mut *conn).await?;
        sqlx::raw_sql("SET LOCAL plan_cache_mode = force_generic_plan").execute(&mut *conn).await?;
        sqlx::raw_sql("SET LOCAL enable_seqscan = off").execute(&mut *conn).await?;
        let mut plans = Vec::new();
        for (i, built) in queries.iter().enumerate() {
            let name = format!("lp_{}_{i}", tag.replace(|c: char| !c.is_ascii_alphanumeric(), "_"));
            let types: Vec<&str> = built.binds.iter().map(sql_type).collect();
            let lits: Vec<String> = built.binds.iter().map(sql_literal).collect();
            let prepare = format!("PREPARE {name}({}) AS {}", types.join(", "), built.sql);
            sqlx::raw_sql(sqlx::AssertSqlSafe(prepare)).execute(&mut *conn).await?;
            let explain = format!("EXPLAIN (FORMAT JSON) EXECUTE {name}({})", lits.join(", "));
            let rows = sqlx::raw_sql(sqlx::AssertSqlSafe(explain)).fetch_all(&mut *conn).await?;
            let plan: serde_json::Value = rows[0].try_get(0)?;
            plans.push(plan);
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DEALLOCATE {name}"))).execute(&mut *conn).await?;
        }
        Ok(plans)
    }

    /// restact#378: under a GENERIC plan (what a prepared statement degrades to after five
    /// executions) the prefix must still be an index range on `object_attrs`, and the index
    /// must supply the path order. On the old `LIKE $1` SQL the generic plan walks the primary
    /// key with a `Filter`.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_lp_prefix_range_keeps_the_index_under_a_generic_plan() {
        let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty()) else {
            assert!(
                std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
            );
            eprintln!(
                "SKIP pg_lp_prefix_range_keeps_the_index_under_a_generic_plan: \
                 RESTACT_DATABASE_URL unset"
            );
            return;
        };
        // Run the migrations once (creates the table and its indexes).
        let _lockers = with_lockers();
        let _pg = lp_connect(&url);
        let tag = format!(
            "lp{}x{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
        );
        let ws = format!("{tag}/ws/");
        let qa = Query { prefix: ws.clone(), limit: 51, ..Default::default() };
        let qb = Query {
            prefix: ws.clone(),
            limit: 51,
            cursor: Some(Cursor::new(format!("{tag}/ws/1"), format!("{tag}/ws/1"))),
            ..Default::default()
        };
        let qc = Query { prefix: ws.clone(), order_by: Some("k".to_string()), limit: 51, ..Default::default() };
        for (label, q) in [("a", &qa), ("b", &qb), ("c", &qc)] {
            assert!(
                matches!(build_query(q).binds.last(), Some(BindValue::Int(51))),
                "({label}) LIMIT must be bound as $n, never inlined"
            );
        }
        let mut conn = crate::pg::test_support::raw_connect(&url).await.expect("connect");
        let result = lp_plans(&mut conn, &tag, &[build_query(&qa), build_query(&qb), build_query(&qc)]).await;
        // Always roll back: the shared CI database must not keep these rows.
        let _ = sqlx::raw_sql("ROLLBACK").execute(&mut conn).await;
        let plans = result.expect("seed + explain");

        for (i, (label, plan)) in ["a", "b", "c"].iter().zip(&plans).enumerate() {
            let root = plan
                .get(0)
                .and_then(|p| p.get("Plan"))
                .unwrap_or_else(|| panic!("({label}) unexpected EXPLAIN shape: {plan}"));
            let mut nodes = Vec::new();
            plan_nodes(root, &mut nodes);
            let rel: Vec<_> = nodes
                .iter()
                .filter(|n| n.get("Relation Name").and_then(|r| r.as_str()) == Some("object_attrs"))
                .collect();
            assert_eq!(rel.len(), 1, "({label}) one object_attrs node: {plan}");
            let node = rel[0];
            let node_type = node["Node Type"].as_str().unwrap_or("");
            // The index node: the scan itself, or (variant c only) the Bitmap Index Scan child
            // of a Bitmap Heap Scan.
            let index_node: &serde_json::Value = match node_type {
                "Index Scan" | "Index Only Scan" => node,
                "Bitmap Heap Scan" if i == 2 => nodes
                    .iter()
                    .find(|n| n["Node Type"] == "Bitmap Index Scan")
                    .unwrap_or_else(|| panic!("({label}) bitmap heap without index: {plan}")),
                other => panic!("({label}) object_attrs read as {other}, not an index scan: {plan}"),
            };
            let index = index_node["Index Name"].as_str().unwrap_or("");
            assert!(
                index == "object_attrs_path_pattern" || index == "object_attrs_path_c",
                "({label}) index {index:?}: {plan}"
            );
            let cond = index_node["Index Cond"].as_str().unwrap_or("");
            let pattern_range = cond.contains("~>=~") && cond.contains("~<~");
            let c_range = cond.contains(">=") && cond.contains('<') && cond.contains("\"C\"");
            assert!(pattern_range || c_range, "({label}) Index Cond lacks the range: {cond:?} / {plan}");
            if i < 2 {
                let filter = node.get("Filter").and_then(|f| f.as_str()).unwrap_or("");
                assert!(
                    !filter.contains("object_path"),
                    "({label}) the prefix must not be a Filter: {filter:?} / {plan}"
                );
                assert!(
                    nodes.iter().all(|n| {
                        let t = n["Node Type"].as_str().unwrap_or("");
                        t != "Sort" && t != "Incremental Sort"
                    }),
                    "({label}) the index must supply the order, no Sort: {plan}"
                );
            }
        }
    }

    /// A page of keys of the whole store reads one index range on each side of the host's own `@` keys. As a
    /// `Filter` the same condition gives the same page, after reading every one of them.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_lp_a_page_of_the_whole_store_reads_no_internal_key() {
        let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty()) else {
            assert!(
                std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
            );
            eprintln!("SKIP pg_lp_a_page_of_the_whole_store_reads_no_internal_key: RESTACT_DATABASE_URL unset");
            return;
        };
        let _lockers = with_lockers();
        let _pg = lp_connect(&url);
        let tag = format!("lw{}", std::process::id());
        let mut cases = Vec::new();
        for descending in [false, true] {
            for from in [None, Some("0"), Some("@replay-floor/m"), Some("zz")] {
                let cursor = from.map(|p| Cursor::new(p.to_string(), p.to_string()));
                cases.push(Query { limit: 51, descending, cursor, ..Default::default() });
            }
        }
        let built: Vec<BuiltQuery> = cases.iter().map(|q| build_select(q, Some(50))).collect();
        let mut conn = crate::pg::test_support::raw_connect(&url).await.expect("connect");
        let result = lp_plans(&mut conn, &tag, &built).await;
        // Always roll back: the shared CI database must not keep these rows.
        let _ = sqlx::raw_sql("ROLLBACK").execute(&mut conn).await;

        for (q, plan) in cases.iter().zip(result.expect("seed + explain")) {
            let at = format!("desc={} from={:?}", q.descending, q.cursor.as_ref().map(|c| &c.path));
            let mut nodes = Vec::new();
            plan_nodes(&plan[0]["Plan"], &mut nodes);
            let scans: Vec<_> = nodes.iter().filter(|n| n["Relation Name"] == "object_attrs").collect();
            assert_eq!(scans.len(), 2, "{at}: one scan on each side: {plan}");
            for (bound, side) in [("'@'", "below"), ("'A'", "above")] {
                let scan = scans
                    .iter()
                    .find(|n| n["Index Cond"].as_str().is_some_and(|c| c.contains(bound)))
                    .unwrap_or_else(|| panic!("{at}: no index range {side} the internal keys: {plan}"));
                assert!(scan["Filter"].is_null(), "{at}: {side}: rows are read and dropped: {plan}");
            }
        }
    }

    /// The production children page (`CHILDREN_PAGE_SQL`) reads the parent index: under a forced
    /// generic plan it is an index scan on `object_attrs_parent_path`, with no Sort, and over
    /// 5,000 grandchildren it visits only the children. A page query whose parent expression
    /// differs from the migration's loses the index, so this is the pin on the two agreeing.
    /// The index is partial: a roughly 2,030-byte `@shared/` key with a roughly 2,027-byte parent (the tag adds to the round numbers) must still insert.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_lp_children_page_uses_the_parent_index() {
        use sqlx::Row;
        let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty()) else {
            assert!(
                std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
            );
            eprintln!("SKIP pg_lp_children_page_uses_the_parent_index: RESTACT_DATABASE_URL unset");
            return;
        };
        let _lockers = with_lockers();
        let _pg = lp_connect(&url);
        let tag = format!(
            "lc{}x{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
        );
        let parent = format!("{tag}/x");
        let mut conn = crate::pg::test_support::raw_connect(&url).await.expect("connect");
        let run = async {
            sqlx::raw_sql("BEGIN").execute(&mut conn).await?;
            let seed = format!(
                "INSERT INTO object_attrs (object_path, attrs) \
                   SELECT '@shared/{tag}/' || (SELECT string_agg(chr(48 + (random() * 74)::int), '') \
                     FROM generate_series(1, 1990)) || '/c', '{{}}'::jsonb; \
                 INSERT INTO object_attrs (object_path, attrs) \
                   SELECT '{parent}/c' || n, '{{}}'::jsonb FROM generate_series(1, 3) n; \
                 INSERT INTO object_attrs (object_path, attrs) \
                   SELECT '{parent}/c1/g' || n, '{{}}'::jsonb FROM generate_series(1, 5000) n; \
                 INSERT INTO object_attrs (object_path, attrs) \
                   SELECT '{tag}/other/' || n, '{{}}'::jsonb FROM generate_series(1, 2000) n"
            );
            sqlx::raw_sql(sqlx::AssertSqlSafe(seed)).execute(&mut conn).await?;
            sqlx::raw_sql("ANALYZE object_attrs").execute(&mut conn).await?;
            sqlx::raw_sql("SET LOCAL plan_cache_mode = force_generic_plan").execute(&mut conn).await?;
            sqlx::raw_sql("SET LOCAL enable_seqscan = off").execute(&mut conn).await?;
            let name = format!("lc_{}", tag.replace(|c: char| !c.is_ascii_alphanumeric(), "_"));
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "PREPARE {name}(text, text, int8) AS {}",
                super::CHILDREN_PAGE_SQL
            )))
            .execute(&mut conn)
            .await?;
            let explain = format!("EXPLAIN (ANALYZE, FORMAT JSON) EXECUTE {name}('{parent}', '{parent}/', 100)");
            let rows = sqlx::raw_sql(sqlx::AssertSqlSafe(explain)).fetch_all(&mut conn).await?;
            let plan: serde_json::Value = rows[0].try_get(0)?;
            Ok::<_, sqlx::Error>(plan)
        };
        let result = run.await;
        // Always roll back: the shared CI database must not keep these rows.
        let _ = sqlx::raw_sql("ROLLBACK").execute(&mut conn).await;
        let plan = result.expect("seed + explain");

        let root =
            plan.get(0).and_then(|p| p.get("Plan")).unwrap_or_else(|| panic!("unexpected EXPLAIN shape: {plan}"));
        let mut nodes = Vec::new();
        plan_nodes(root, &mut nodes);
        let scans: Vec<_> =
            nodes.iter().filter(|n| n.get("Relation Name").and_then(|r| r.as_str()) == Some("object_attrs")).collect();
        assert_eq!(scans.len(), 1, "one object_attrs node: {plan}");
        let scan = scans[0];
        let kind = scan["Node Type"].as_str().unwrap_or("");
        assert!(
            kind == "Index Scan" || kind == "Index Only Scan",
            "children page read as {kind}, not an index scan: {plan}"
        );
        assert_eq!(
            scan["Index Name"].as_str().unwrap_or(""),
            "object_attrs_parent_path",
            "the page must use the parent index: {plan}"
        );
        assert!(
            nodes.iter().all(|n| {
                let t = n["Node Type"].as_str().unwrap_or("");
                t != "Sort" && t != "Incremental Sort" && t != "Seq Scan"
            }),
            "the index supplies the order: no Sort, no Seq Scan: {plan}"
        );
        // 3 children, plus at most one boundary tuple; the 5,000 grandchildren are never read.
        let read = scan["Actual Rows"].as_f64().unwrap_or(f64::MAX)
            + scan["Rows Removed by Filter"].as_f64().unwrap_or(0.0)
            + scan["Rows Removed by Index Recheck"].as_f64().unwrap_or(0.0);
        assert!(read <= 4.0, "the page read {read} rows for 3 children: {plan}");
    }

    /// restact#378 / ADR-0028 L7: DESCENDING property order, paged by keyset across several
    /// pages, yields every row exactly once in `(value desc, path desc)` order, ties on the
    /// property value broken by path, and nothing outside the prefix.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_lp_desc_property_order_pages_exactly_once() {
        let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty()) else {
            assert!(
                std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
            );
            eprintln!("SKIP pg_lp_desc_property_order_pages_exactly_once: RESTACT_DATABASE_URL unset");
            return;
        };
        let pg = lp_connect(&url);
        let tag = format!(
            "lpd{}x{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
        );
        let attrs = |k: &str| crate::store::Attrs::from([("k".to_string(), k.into())]);
        // (path suffix, k): two rows share k = "d", two share "a".
        let rows = [("r1", "b"), ("r2", "d"), ("r3", "a"), ("r4", "c"), ("r5", "d"), ("r6", "e"), ("r7", "a")];
        let mut written: Vec<String> = Vec::new();
        // Outside the prefix and highest-valued: a sibling after the range, and a row
        // at exactly the exclusive upper bound (must be excluded).
        let outside = format!("{tag}x/r0");
        let bound = prefix_upper_bound(&format!("{tag}/")).expect("bound");
        let result = (|| -> Result<Vec<String>, String> {
            let io = |e: std::io::Error| e.to_string();
            for (name, k) in rows {
                let path = format!("{tag}/{name}");
                pg.store.put_attrs(&path, &attrs(k)).map_err(io)?;
                written.push(path);
            }
            for extra in [&outside, &bound] {
                pg.store.put_attrs(extra, &attrs("z")).map_err(io)?;
                written.push(extra.clone());
            }
            let mut got = Vec::new();
            let mut cursor = None;
            for _ in 0..20 {
                let (page, next) = pg
                    .store
                    .query(&Query {
                        prefix: format!("{tag}/"),
                        order_by: Some("k".to_string()),
                        descending: true,
                        limit: 2,
                        cursor: cursor.take(),
                        ..Default::default()
                    })
                    .map_err(io)?;
                if page.len() > 2 {
                    return Err(format!("page over the limit: {}", page.len()));
                }
                got.extend(page.into_iter().map(|r| r.path));
                match next {
                    Some(c) => cursor = Some(c),
                    None => return Ok(got),
                }
            }
            Err("keyset paging did not terminate".to_string())
        })();
        // The CI database is shared: always delete what this test wrote.
        for p in &written {
            let _ = pg.store.delete_attrs(p);
        }
        let got = result.expect("paged query");
        assert!(!got.contains(&bound) && !got.contains(&outside), "rows past the bound leaked: {got:?}");
        let mut want: Vec<(&str, &str)> = rows.to_vec();
        want.sort_by(|a, b| b.1.cmp(a.1).then(b.0.cmp(a.0)));
        let want: Vec<String> = want.iter().map(|(n, _)| format!("{tag}/{n}")).collect();
        assert_eq!(got, want, "every row exactly once, value desc then path desc");
    }

    // ---- ADR-0118 D3: the foreign-descendant probe on PostgreSQL ----

    use super::PROBE_FOREIGN_DESCENDANT_SQL;
    use crate::store::Probe;

    fn ancestry_tag(kind: &str) -> String {
        format!(
            "{kind}{}x{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
        )
    }

    fn ancestry_url(name: &str) -> Option<String> {
        let url = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty());
        if url.is_none() {
            assert!(
                std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
            );
            eprintln!("SKIP {name}: RESTACT_DATABASE_URL unset");
        }
        url
    }

    fn owned(owner: Option<&str>) -> crate::store::Attrs {
        let mut a = crate::store::Attrs::from([("k".to_string(), "v".into())]);
        if let Some(o) = owner {
            a.insert("$owner".to_string(), o.into());
        }
        a
    }

    /// Seed `paths` (each with `owner`), run `f`, always delete them again.
    fn with_rows<R>(pg: &crate::pg::PgBackends, rows: &[(String, Option<&str>)], f: impl FnOnce() -> R) -> R {
        for (p, o) in rows {
            pg.store.put_attrs(p, &owned(*o)).unwrap();
        }
        let r = f();
        for (p, _) in rows {
            let _ = pg.store.delete_attrs(p);
        }
        r
    }

    /// The collation rows on the stock image: every one of these is a foreign descendant of
    /// `ws`, and none of the look-alikes outside the subtree is.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_a_ancestry_collation_rows_are_found_bytewise() {
        let Some(url) = ancestry_url("pg_a_ancestry_collation_rows_are_found_bytewise") else {
            return;
        };
        let pg = lp_connect(&url);
        let tag = ancestry_tag("anc");
        let x = format!("{tag}/ws");
        for name in ["1", "A", "-x", " x", ".x", "\u{e9}", "~", "1/2", "%", "_", "\\", "zeta"] {
            let row = format!("{x}/{name}");
            let got = with_rows(&pg, &[(row.clone(), Some("bob"))], || {
                pg.store.probe_foreign_descendant(&x, Some("alice"), 10_000).unwrap()
            });
            match got {
                Probe::Foreign { path, .. } => assert_eq!(path, row),
                other => panic!("descendant {name:?}: expected Foreign, got {other:?}"),
            }
        }
        for outside in [format!("{tag}/WS/a"), format!("{tag}/ws-a"), format!("{tag}/wsx"), format!("{tag}/ws")] {
            let got = with_rows(&pg, &[(outside.clone(), Some("bob"))], || {
                pg.store.probe_foreign_descendant(&x, Some("alice"), 10_000).unwrap()
            });
            assert!(matches!(got, Probe::None), "{outside:?} is not a descendant: {got:?}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pg_a_ancestry_ownerless_row_is_foreign() {
        let Some(url) = ancestry_url("pg_a_ancestry_ownerless_row_is_foreign") else { return };
        let pg = lp_connect(&url);
        let x = format!("{}/ws", ancestry_tag("anc"));
        let row = format!("{x}/a");
        let got = with_rows(&pg, &[(row.clone(), None)], || {
            pg.store.probe_foreign_descendant(&x, Some("alice"), 10_000).unwrap()
        });
        assert!(matches!(got, Probe::Foreign { ref path, owner: None } if *path == row), "{got:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pg_a_ancestry_foreign_result_carries_path_and_owner() {
        let Some(url) = ancestry_url("pg_a_ancestry_foreign_result_carries_path_and_owner") else {
            return;
        };
        let pg = lp_connect(&url);
        let x = format!("{}/ws", ancestry_tag("anc"));
        let row = format!("{x}/a");
        let got = with_rows(&pg, &[(row.clone(), Some("bob"))], || {
            pg.store.probe_foreign_descendant(&x, Some("alice"), 10_000).unwrap()
        });
        assert!(
            matches!(got, Probe::Foreign { ref path, owner: Some(ref o) } if *path == row && o == "bob"),
            "{got:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pg_a_ancestry_no_owner_makes_every_descendant_foreign() {
        let Some(url) = ancestry_url("pg_a_ancestry_no_owner_makes_every_descendant_foreign") else {
            return;
        };
        let pg = lp_connect(&url);
        let x = format!("{}/ws", ancestry_tag("anc"));
        let row = format!("{x}/a");
        let got = with_rows(&pg, &[(row.clone(), Some("alice"))], || {
            pg.store.probe_foreign_descendant(&x, None, 10_000).unwrap()
        });
        assert!(matches!(got, Probe::Foreign { ref path, .. } if *path == row), "{got:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pg_a_ancestry_an_internal_prefix_is_refused() {
        let Some(url) = ancestry_url("pg_a_ancestry_an_internal_prefix_is_refused") else { return };
        let pg = lp_connect(&url);
        let e = pg.store.probe_foreign_descendant("@shared", Some("alice"), 100).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
    }

    /// D1/D3: anonymous-owned and ownerless rows are foreign even to a writer whose `sub`
    /// is the literal string `anonymous` (the `$3` binding), and own rows are not foreign.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_a_ancestry_sub_anonymous_binding() {
        let Some(url) = ancestry_url("pg_a_ancestry_sub_anonymous_binding") else { return };
        let pg = lp_connect(&url);
        let x = format!("{}/ws", ancestry_tag("anc"));
        let row = format!("{x}/a");
        for owner in [Some("anonymous"), None] {
            let got = with_rows(&pg, &[(row.clone(), owner)], || {
                pg.store.probe_foreign_descendant(&x, Some("anonymous"), 10_000).unwrap()
            });
            assert!(matches!(got, Probe::Foreign { .. }), "owner {owner:?}: {got:?}");
        }
        let got = with_rows(&pg, &[(row.clone(), Some("alice"))], || {
            pg.store.probe_foreign_descendant(&x, Some("alice"), 10_000).unwrap()
        });
        assert!(matches!(got, Probe::None), "{got:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pg_a_ancestry_bound_and_internal_keys() {
        let Some(url) = ancestry_url("pg_a_ancestry_bound_and_internal_keys") else { return };
        let pg = lp_connect(&url);
        let x = format!("{}/ws", ancestry_tag("anc"));
        let own: Vec<(String, Option<&str>)> = (0..6).map(|i| (format!("{x}/a{i}"), Some("alice"))).collect();
        let got = with_rows(&pg, &own, || pg.store.probe_foreign_descendant(&x, Some("alice"), 5).unwrap());
        assert!(matches!(got, Probe::BoundReached), "{got:?}");
        let got = with_rows(&pg, &own[..4], || pg.store.probe_foreign_descendant(&x, Some("alice"), 5).unwrap());
        assert!(matches!(got, Probe::None), "{got:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pg_a_ancestry_exactly_the_bound_of_own_rows_reaches_it() {
        let Some(url) = ancestry_url("pg_a_ancestry_exactly_the_bound_of_own_rows_reaches_it") else {
            return;
        };
        let pg = lp_connect(&url);
        let x = format!("{}/ws", ancestry_tag("anc"));
        let own: Vec<(String, Option<&str>)> = (0..5).map(|i| (format!("{x}/a{i}"), Some("alice"))).collect();
        let got = with_rows(&pg, &own, || pg.store.probe_foreign_descendant(&x, Some("alice"), 5).unwrap());
        assert!(matches!(got, Probe::BoundReached), "{got:?}");
    }

    /// Bench for the bound: one probe walking K own rows. `--ignored --nocapture`.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn pg_a_ancestry_bench_ten_thousand_own_rows() {
        let Some(url) = ancestry_url("pg_a_ancestry_bench") else { return };
        let pg = lp_connect(&url);
        let x = format!("{}/ws", ancestry_tag("anb"));
        let own: Vec<(String, Option<&str>)> = (0..10_000).map(|i| (format!("{x}/a{i:05}"), Some("alice"))).collect();
        with_rows(&pg, &own, || {
            let t = std::time::Instant::now();
            let p = pg.store.probe_foreign_descendant(&x, Some("alice"), 10_000).unwrap();
            eprintln!("BENCH pg probe K=10000: {:?} -> {p:?}", t.elapsed());
        });
    }

    /// Plan shape: with ~20k of the writer's own rows under the prefix, the statement the
    /// store issues is an Index Scan on `object_attrs_path_pattern` with the range in
    /// `Index Cond`, both as a literal execution and under a generic plan.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_a_ancestry_plan_is_the_pattern_index_range() {
        use sqlx::Row;
        let Some(url) = ancestry_url("pg_a_ancestry_plan_is_the_pattern_index_range") else {
            return;
        };
        let _lockers = with_lockers();
        let _pg = lp_connect(&url);
        let tag = ancestry_tag("anp");
        let x = format!("{tag}/ws");
        let mut conn = crate::pg::test_support::raw_connect(&url).await.expect("connect");
        let run = async {
            sqlx::raw_sql("BEGIN").execute(&mut conn).await?;
            // 2,000 rows inside the prefix and ~20k outside, with `$4 = 100`: the walk that stops
            // at the bound is a plain Index Scan on the pattern index only when `ORDER BY ...
            // USING ~<~` is present. Everything rolls back, so nothing is left behind.
            let seed = format!(
                "INSERT INTO object_attrs (object_path, attrs) \
                   SELECT '{x}/' || n, '{{\"$owner\":\"alice\"}}'::jsonb FROM generate_series(1, 2000) n; \
                 INSERT INTO object_attrs (object_path, attrs) \
                   SELECT '{tag}/o/' || n, '{{\"$owner\":\"bob\"}}'::jsonb FROM generate_series(1, 20000) n"
            );
            sqlx::raw_sql(sqlx::AssertSqlSafe(seed)).execute(&mut conn).await?;
            sqlx::raw_sql("ANALYZE object_attrs").execute(&mut conn).await?;
            let mut plans = Vec::new();
            for mode in ["force_custom_plan", "force_generic_plan"] {
                sqlx::raw_sql(sqlx::AssertSqlSafe(format!("SET plan_cache_mode = {mode}"))).execute(&mut conn).await?;
                let name = format!("anp_{}", mode);
                let prepare = format!("PREPARE {name}(text, text, text, bigint) AS {}", PROBE_FOREIGN_DESCENDANT_SQL);
                sqlx::raw_sql(sqlx::AssertSqlSafe(prepare)).execute(&mut conn).await?;
                let explain = format!("EXPLAIN (FORMAT JSON) EXECUTE {name}('{x}/', '{x}0', 'alice', 100)");
                let rows = sqlx::raw_sql(sqlx::AssertSqlSafe(explain)).fetch_all(&mut conn).await?;
                let plan: serde_json::Value = rows[0].try_get(0)?;
                plans.push((mode, plan));
            }
            Ok::<_, sqlx::Error>(plans)
        }
        .await;
        let _ = sqlx::raw_sql("ROLLBACK").execute(&mut conn).await;
        for (mode, plan) in run.expect("seed + explain") {
            let root = plan.get(0).and_then(|p| p.get("Plan")).expect("plan shape");
            let mut nodes = Vec::new();
            plan_nodes(root, &mut nodes);
            assert!(!nodes.iter().any(|n| n["Node Type"] == "Seq Scan"), "({mode}) seq scan: {plan}");
            let scan = nodes
                .iter()
                .find(|n| n.get("Relation Name").and_then(|r| r.as_str()) == Some("object_attrs"))
                .unwrap_or_else(|| panic!("({mode}) no object_attrs node: {plan}"));
            assert_eq!(scan["Node Type"], "Index Scan", "({mode}) {plan}");
            assert_eq!(scan["Index Name"], "object_attrs_path_pattern", "({mode}) {plan}");
            let cond = scan["Index Cond"].as_str().unwrap_or("");
            assert!(cond.contains("~>=~") && cond.contains("~<~"), "({mode}) cond {cond:?}");
        }
    }

    // ---- restact#391: the per-owner object-count quota on PostgreSQL ----
    //
    // The scenarios are shared with the Mem and Fs tests (`store::objcount_scenarios`). The CI
    // database is shared and tests run in parallel, so every scenario namespaces its paths and
    // owners by a unique tag. There is no PostgreSQL `wipe_all` scenario here: a reset truncates
    // every table and would race the other tests; the admin-reset cell covers it end to end.

    use crate::store::objcount_scenarios as oc;
    use std::sync::Arc;

    fn oc_url(what: &str) -> Option<String> {
        let url = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty());
        if url.is_none() {
            assert!(
                std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
            );
            eprintln!("SKIP {what}: RESTACT_DATABASE_URL unset");
        }
        url
    }

    fn oc_store(url: &str, cap: Option<u64>) -> Arc<dyn crate::store::Store> {
        let backend = crate::pg::test_support::backend(url).expect("connect postgres");
        Arc::new(super::PgStore::from_backend_with_object_cap(backend, cap))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pg_oc_s1_counts() {
        let Some(url) = oc_url("pg_oc_s1_counts") else { return };
        oc::s1_counts(&|cap| oc_store(&url, cap), &ancestry_tag("oc1"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pg_oc_s2_uncounted_rows() {
        let Some(url) = oc_url("pg_oc_s2_uncounted_rows") else { return };
        oc::s2_uncounted_rows(&|cap| oc_store(&url, cap), &ancestry_tag("oc2"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pg_oc_s3_cap() {
        let Some(url) = oc_url("pg_oc_s3_cap") else { return };
        oc::s3_cap(&|cap| oc_store(&url, cap), &ancestry_tag("oc3"), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pg_oc_s4_batch() {
        let Some(url) = oc_url("pg_oc_s4_batch") else { return };
        oc::s4_batch(&|cap| oc_store(&url, cap), &ancestry_tag("oc4"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pg_oc_s5_owner_move() {
        let Some(url) = oc_url("pg_oc_s5_owner_move") else { return };
        oc::s5_owner_move(&|cap| oc_store(&url, cap), &ancestry_tag("oc5"));
    }

    /// Two store instances (two nodes) over one database, the last slot of an owner who already
    /// holds `cap - 1` rows.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_oc_s6_race_last_slot_two_nodes() {
        let Some(url) = oc_url("pg_oc_s6_race_last_slot_two_nodes") else { return };
        let _two = two_nodes();
        oc::s6_race(&|cap| (oc_store(&url, cap), oc_store(&url, cap)), 5, 4, &ancestry_tag("oc6a"));
    }

    /// The insert branch of the counts row: a brand-new owner, cap 1, two nodes.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_oc_s6_race_new_owner_cap_one_two_nodes() {
        let Some(url) = oc_url("pg_oc_s6_race_new_owner_cap_one_two_nodes") else { return };
        let _two = two_nodes();
        oc::s6_race(&|cap| (oc_store(&url, cap), oc_store(&url, cap)), 1, 0, &ancestry_tag("oc6b"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pg_oc_s10_delete_race_two_nodes() {
        let Some(url) = oc_url("pg_oc_s10_delete_race_two_nodes") else { return };
        let _two = two_nodes();
        oc::s10_delete_race(&|cap| (oc_store(&url, cap), oc_store(&url, cap)), &ancestry_tag("oc10"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pg_oc_s11_batch_repeat() {
        let Some(url) = oc_url("pg_oc_s11_batch_repeat") else { return };
        oc::s11_batch_repeat(&|cap| oc_store(&url, cap), &ancestry_tag("oc11"));
    }

    /// A recount rebuilds the tally from the rows: drift in either direction is repaired.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_oc_recount_repairs_drift() {
        use sqlx::Executor;
        let Some(url) = oc_url("pg_oc_recount_repairs_drift") else { return };
        let _lockers = with_lockers();
        let tag = ancestry_tag("oc13");
        let (alice, ghost) = (format!("{tag}-alice"), format!("{tag}-ghost"));
        let s = oc_store(&url, None);
        let row = |o: &str| crate::store::Attrs::from([("$owner".to_string(), o.into())]);
        let paths = [format!("{tag}/a1"), format!("{tag}/a2")];
        for p in &paths {
            s.put_attrs(p, &row(&alice)).unwrap();
        }
        let mut conn = crate::pg::test_support::raw_connect(&url).await.expect("connect");
        conn.execute(sqlx::query("UPDATE object_counts SET n = 99 WHERE owner = $1").bind(&alice)).await.unwrap();
        conn.execute(sqlx::query("INSERT INTO object_counts (owner, n) VALUES ($1, 7)").bind(&ghost)).await.unwrap();
        s.recount_owner_objects().unwrap();
        assert_eq!(s.owner_object_count(&alice).unwrap(), 2, "an inflated count is rebuilt from the rows");
        assert_eq!(s.owner_object_count(&ghost).unwrap(), 0, "an owner with no rows ends at zero");
        for p in &paths {
            s.delete_attrs(p).unwrap();
        }
    }

    /// S9: the migration that creates `object_counts` seeds it from the rows already present
    /// (owned rows only), and the table refuses a negative count. The migration is found by what
    /// it creates, not by its number, and run in a scratch schema over seeded rows.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_oc_s9_migration_seeds_counts_from_existing_rows() {
        use sqlx::{Executor, Row};
        let Some(url) = oc_url("pg_oc_s9_migration_seeds_counts_from_existing_rows") else { return };
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/pg/migrations");
        let migration = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "sql"))
            .map(|p| std::fs::read_to_string(p).unwrap())
            .find(|sql| sql.contains("CREATE TABLE IF NOT EXISTS object_counts"))
            .expect("a migration under src/pg/migrations creates and seeds object_counts");
        let _lockers = with_lockers();
        let schema = format!("oc9_{}", ancestry_tag("s"));
        let mut conn = crate::pg::test_support::raw_connect(&url).await.expect("connect");
        conn.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "CREATE SCHEMA {schema}; SET search_path TO {schema};"
        ))))
        .await
        .unwrap();
        let outcome = async {
            conn.execute(sqlx::raw_sql(
                "CREATE TABLE object_attrs (object_path text PRIMARY KEY, attrs jsonb NOT NULL);
                 INSERT INTO object_attrs VALUES
                   ('a', '{\"$owner\":\"alice\",\"k\":\"v\"}'),
                   ('b', '{\"$owner\":\"alice\"}'),
                   ('c', '{\"$owner\":\"bob\"}'),
                   ('d', '{\"k\":\"v\"}'),
                   ('@shared/x', '{\"k\":\"v\"}');",
            ))
            .await
            .map_err(|e| format!("seeding the rows: {e}"))?;
            conn.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(migration.clone())))
                .await
                .map_err(|e| format!("the migration: {e}"))?;
            let rows = sqlx::query("SELECT owner, n FROM object_counts ORDER BY owner")
                .fetch_all(&mut conn)
                .await
                .map_err(|e| format!("reading object_counts: {e}"))?;
            let got: Vec<(String, i64)> = rows.iter().map(|r| (r.get::<String, _>(0), r.get::<i64, _>(1))).collect();
            let negative =
                sqlx::query("INSERT INTO object_counts (owner, n) VALUES ('neg', -1)").execute(&mut conn).await;
            Ok::<_, String>((got, negative.is_err()))
        }
        .await;
        let _ = conn.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))).await;
        let (got, negative_refused) = outcome.expect("migration run");
        assert_eq!(
            got,
            vec![("alice".to_string(), 2), ("bob".to_string(), 1)],
            "the seed counts owned rows per owner and nothing else"
        );
        assert!(negative_refused, "object_counts refuses a negative count");
    }

    // ---- restactd#183: the per-owner storage quota on PostgreSQL ----
    //
    // The scenarios are shared with the Mem and Fs tests (`store::ownerbytes_scenarios`), namespaced by
    // a unique tag like the `pg_oc_*` cells. There is no `wipe_all` cell (S14 here): a reset truncates
    // every table and would race the other tests; the Mem and Fs cells and the black-box suites cover it.

    use crate::store::ownerbytes_scenarios as ob;

    fn ob_store(url: &str, objects: Option<u64>, storage: Option<u64>) -> Arc<dyn crate::store::Store> {
        let backend = crate::pg::test_support::backend(url).expect("connect postgres");
        Arc::new(super::PgStore::from_backend_with_caps(backend, objects, storage))
    }

    /// Reserve `n` raw connections up front for a test that opens no backend.
    fn raw_units(n: u32) -> crate::pg::test_support::Scope {
        crate::pg::test_support::scope(crate::pg::test_support::reserve(n))
    }

    macro_rules! pg_ob_cells {
        ($($name:ident => $scenario:ident($tag:literal)),* $(,)?) => {$(
            #[tokio::test(flavor = "multi_thread")]
            async fn $name() {
                let Some(url) = oc_url(stringify!($name)) else { return };
                ob::$scenario(&|o, b| ob_store(&url, o, b), &ancestry_tag($tag));
            }
        )*};
    }

    pg_ob_cells! {
        pg_ob_s2_what_is_charged => s2_what_is_charged("ob2"),
        pg_ob_s3_overwrite_moves_the_delta => s3_overwrite_moves_the_delta("ob3"),
        pg_ob_s4_delete_credits => s4_delete_credits("ob4"),
        pg_ob_s5_dedup_does_not_hide_bytes => s5_dedup_does_not_hide_bytes("ob5"),
        pg_ob_s6_cap => s6_cap("ob6"),
        pg_ob_s7_batch => s7_batch("ob7"),
        pg_ob_s8_owner_move => s8_owner_move("ob8"),
        pg_ob_s10_string_sizes => s10_string_sizes("ob10"),
    }

    /// S1: the SQL expression gives the Rust rule's answer on every vector.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_ob_s1_row_charge_sql_matches_the_vectors() {
        use sqlx::Row;
        let Some(url) = oc_url("pg_ob_s1_row_charge_sql_matches_the_vectors") else { return };
        let _units = raw_units(1);
        let mut conn = crate::pg::test_support::raw_connect(&url).await.expect("connect");
        let sql = format!("SELECT ({})::bigint FROM (SELECT $1::jsonb AS attrs) t", super::ROW_CHARGE_SQL);
        for (attrs, want) in ob::charge_vectors() {
            let got: i64 = sqlx::query(sqlx::AssertSqlSafe(sql.clone()))
                .bind(&attrs)
                .fetch_one(&mut conn)
                .await
                .unwrap_or_else(|e| panic!("evaluating ROW_CHARGE_SQL over {attrs}: {e}"))
                .get(0);
            assert_eq!(got as u64, want, "ROW_CHARGE_SQL over {attrs}");
        }
    }

    /// S9: two nodes, two paths, one owner, room for one.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_ob_s9_race_two_nodes() {
        let Some(url) = oc_url("pg_ob_s9_race_two_nodes") else { return };
        let _nodes = two_nodes();
        ob::s9_race(&|o, b| (ob_store(&url, o, b), ob_store(&url, o, b)), 30, &ancestry_tag("ob9"));
    }

    /// S12: a same-owner write that keeps the charge (a JSON edit of a binary object) never touches the
    /// owner's `object_counts` row (its `xmin` is unchanged: the single-statement fast path); a
    /// same-owner binary overwrite that changes the size does, and moves the bytes.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_ob_s12_fast_path_leaves_the_counts_row_alone_until_the_charge_moves() {
        let Some(url) = oc_url("pg_ob_s12_fast_path_leaves_the_counts_row_alone_until_the_charge_moves") else {
            return;
        };
        let _units = crate::pg::test_support::scope_for(1, 4);
        let tag = ancestry_tag("ob12");
        let alice = format!("{tag}-alice");
        let path = format!("{tag}/p");
        let s = ob_store(&url, None, None);
        async fn xmin(url: &str, owner: &str) -> String {
            let mut c = crate::pg::test_support::raw_connect(url).await.expect("connect");
            sqlx::query_scalar::<_, String>("SELECT xmin::text FROM object_counts WHERE owner = $1")
                .bind(owner)
                .fetch_one(&mut c)
                .await
                .expect("the owner has a counts row")
        }
        ob::put(&*s, &tag, &path, "b1", &alice, 10).unwrap();
        let before = xmin(&url, &alice).await;
        let mut edit = ob::brow(&tag, "b1", Some(&alice), 10.into());
        edit.insert("k".to_string(), "v".into());
        s.put_attrs(&path, &edit).unwrap();
        assert_eq!(xmin(&url, &alice).await, before, "a same-owner, same-charge write must not update object_counts");
        ob::assert_bytes(&*s, &alice, 10, "after the JSON edit");
        ob::put(&*s, &tag, &path, "b2", &alice, 25).unwrap();
        assert_ne!(xmin(&url, &alice).await, before, "a size change must update the counts row");
        ob::assert_bytes(&*s, &alice, 25, "after the binary overwrite");
        crate::tests::blob_gc_tests::sc::finish(&*s, &tag, &[path]);
        ob::assert_bytes(&*s, &alice, 0, "credited back");
    }

    /// S13: the ADR-0151 R4 shape (two nodes on separate pools, concurrent loops) with size-changing
    /// writes, batches in opposite orders and deletes: no deadlock victim, an exact tally.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_ob_s13_two_nodes_size_changing_writes_never_deadlock_and_keep_exact_bytes() {
        let Some(url) = oc_url("pg_ob_s13_two_nodes_size_changing_writes_never_deadlock_and_keep_exact_bytes") else {
            return;
        };
        let _nodes = two_nodes();
        ob::s13_stress(vec![ob_store(&url, None, None), ob_store(&url, None, None)], 4, 150, &ancestry_tag("ob13"));
    }

    /// A delete that waited for an owner change credits the new owner, also when that change stored the
    /// owner's first counts row: the row is newer than the snapshot the delete's statement began with.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_ob_delete_credits_an_owner_whose_first_counts_row_it_waited_for() {
        let Some(url) = oc_url("pg_ob_delete_credits_an_owner_whose_first_counts_row_it_waited_for") else { return };
        // A database of its own, so only this test's delete can be the backend seen waiting below.
        let mut units = crate::pg::test_support::reserve(crate::pg::test_support::POOLS_WEIGHT + 3);
        let drop_unit = units.split(1);
        let _units = crate::pg::test_support::scope(units);
        let (url, _drop) = crate::pg::test_support::scratch_database(&url, "pgob", drop_unit).await;
        let tag = ancestry_tag("ob16");
        let (alice, bob) = (format!("{tag}-alice"), format!("{tag}-bob"));
        let path = format!("{tag}/a1");
        let s = ob_store(&url, None, None);
        ob::put(&*s, &tag, &path, "b1", &alice, 10).unwrap();
        ob::stage(&*s, &tag, "b2");
        let moved = serde_json::to_value(ob::brow(&tag, "b2", Some(&bob), 47.into())).unwrap();

        // The other node's owner change, held open with every row it writes already written.
        let mut other = crate::pg::test_support::raw_connect(&url).await.expect("connect");
        sqlx::query("BEGIN").execute(&mut other).await.unwrap();
        sqlx::query("UPDATE object_counts SET n = 0, bytes = 0 WHERE owner = $1")
            .bind(&alice)
            .execute(&mut other)
            .await
            .unwrap();
        sqlx::query("INSERT INTO object_counts (owner, n, bytes) VALUES ($1, 1, 47)")
            .bind(&bob)
            .execute(&mut other)
            .await
            .unwrap();
        sqlx::query("UPDATE object_attrs SET attrs = $2 WHERE object_path = $1")
            .bind(&path)
            .bind(&moved)
            .execute(&mut other)
            .await
            .unwrap();

        let (deleter, target) = (s.clone(), path.clone());
        let delete = std::thread::spawn(move || deleter.delete_attrs(&target));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let blocked: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_locks WHERE NOT granted AND locktype = 'transactionid' \
                 AND pg_backend_pid() = ANY (pg_blocking_pids(pid))",
            )
            .fetch_one(&mut other)
            .await
            .unwrap();
            if blocked > 0 {
                break;
            }
            assert!(std::time::Instant::now() < deadline && !delete.is_finished(), "the delete never waited");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        sqlx::query("COMMIT").execute(&mut other).await.unwrap();
        delete.join().expect("the delete thread").expect("the delete");

        assert!(s.get_attrs(&path).unwrap().is_empty(), "the row is gone");
        for owner in [&alice, &bob] {
            ob::assert_bytes(&*s, owner, 0, "no row is left");
            assert_eq!(s.owner_object_count(owner).unwrap(), 0, "no row is left: count of {owner}");
        }
        crate::tests::blob_gc_tests::sc::finish(&*s, &tag, &[path]);
    }

    /// The drift warning is judged on the tally the removal changed, not on the one it saw before it waited for
    /// another node's transaction: silent when the tally counts the row, logged when it does not.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_oc_the_drift_warning_judges_the_tally_a_removal_waited_for() {
        use tracing_subscriber::layer::SubscriberExt as _;
        struct Case {
            name: &'static str,
            /// The other node moves the object to bob while the removal waits; otherwise it is bob's from the start.
            moved: bool,
            /// Bob's count and bytes when the removal starts, and as the other node commits them.
            tally: [(i64, i64); 2],
            batch: bool,
            warns: bool,
            /// The bytes of each object the removal deletes, and of each one the same batch writes for bob.
            deletes: &'static [i64],
            writes: &'static [i64],
        }
        let case =
            |name, moved, tally, batch, warns| Case { name, moved, tally, batch, warns, deletes: &[10], writes: &[] };
        let swap =
            |name, deletes, writes, tally, warns| Case { deletes, writes, ..case(name, false, tally, true, warns) };
        const NONE: (i64, i64) = (0, 0);
        const COUNTED: (i64, i64) = (1, 10);
        const FEW_BYTES: (i64, i64) = (1, 9);
        let cases = [
            case("moved, counted", true, [NONE, COUNTED], false, false),
            case("moved, not counted", true, [COUNTED, NONE], false, true),
            case("lowered to zero", false, [COUNTED, NONE], false, true),
            case("raised from zero", false, [NONE, COUNTED], false, false),
            case("bytes lowered", false, [COUNTED, FEW_BYTES], false, true),
            case("bytes raised", false, [FEW_BYTES, COUNTED], false, false),
            case("batch, moved, counted", true, [NONE, COUNTED], true, false),
            case("batch, lowered to zero", false, [COUNTED, NONE], true, true),
            case("batch, raised from zero", false, [NONE, COUNTED], true, false),
            case("batch, bytes lowered", false, [COUNTED, FEW_BYTES], true, true),
            case("batch, bytes raised", false, [FEW_BYTES, COUNTED], true, false),
            swap("more bytes, count lowered", &[10, 10], &[50], [(2, 20), (0, 20)], true),
            swap("more bytes, count raised", &[10, 10], &[50], [(0, 20), (2, 20)], false),
            swap("more objects, bytes lowered", &[50], &[10, 10], [(1, 50), (1, 0)], true),
            swap("more objects, bytes raised", &[50], &[10, 10], [(1, 0), (1, 50)], false),
        ];
        let Some(url) = oc_url("pg_oc_the_drift_warning_judges_the_tally_a_removal_waited_for") else { return };
        // A database of its own, so only this test's removal can be the backend seen waiting below.
        let mut units = crate::pg::test_support::reserve(crate::pg::test_support::POOLS_WEIGHT + 3);
        let drop_unit = units.split(1);
        let _units = crate::pg::test_support::scope(units);
        let (url, _drop) = crate::pg::test_support::scratch_database(&url, "pgoc", drop_unit).await;
        let s = oc_store(&url, None);
        let mut other = crate::pg::test_support::raw_connect(&url).await.expect("connect");
        let tag = ancestry_tag("oc17");
        const SET_TALLY: &str = "INSERT INTO object_counts (owner, n, bytes) VALUES ($1, $2, $3) \
             ON CONFLICT (owner) DO UPDATE SET n = EXCLUDED.n, bytes = EXCLUDED.bytes";
        let mut wrong = Vec::new();
        for (i, c) in cases.iter().enumerate() {
            let (alice, bob) = (format!("alice{i}"), format!("bob{i}"));
            let paths: Vec<String> = (0..c.deletes.len()).map(|k| format!("drift{i}/{k}")).collect();
            for (path, bytes) in paths.iter().zip(c.deletes) {
                ob::put(&*s, &tag, path, "b", if c.moved { &alice } else { &bob }, *bytes as u64).unwrap();
            }
            let row = |bytes: i64| ob::brow(&tag, "b", Some(&bob), bytes.into());
            let writes: Vec<_> =
                c.writes.iter().enumerate().map(|(k, bytes)| (format!("drift{i}/new{k}"), row(*bytes))).collect();
            let [before, after] = c.tally;
            sqlx::query(SET_TALLY).bind(&bob).bind(before.0).bind(before.1).execute(&mut other).await.unwrap();

            sqlx::query("BEGIN").execute(&mut other).await.unwrap();
            if c.moved {
                sqlx::query("UPDATE object_attrs SET attrs = $2 WHERE object_path = $1")
                    .bind(&paths[0])
                    .bind(serde_json::to_value(row(c.deletes[0])).unwrap())
                    .execute(&mut other)
                    .await
                    .unwrap();
            }
            sqlx::query(SET_TALLY).bind(&bob).bind(after.0).bind(after.1).execute(&mut other).await.unwrap();

            let layer = crate::telemetry::test_capture::CaptureLayer::new();
            let (remover, targets, batch, seen) = (s.clone(), paths.clone(), c.batch, layer.clone());
            let removal = std::thread::spawn(move || {
                let _g = tracing::subscriber::set_default(tracing_subscriber::registry().with(seen));
                if batch {
                    remover.put_delete_batch(&writes, &targets)
                } else {
                    remover.delete_attrs(&targets[0])
                }
            });
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            loop {
                let blocked: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_locks WHERE NOT granted AND locktype = 'transactionid' \
                     AND pg_backend_pid() = ANY (pg_blocking_pids(pid))",
                )
                .fetch_one(&mut other)
                .await
                .unwrap();
                if blocked > 0 {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline && !removal.is_finished(),
                    "{}: the removal never waited",
                    c.name
                );
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            sqlx::query("COMMIT").execute(&mut other).await.unwrap();
            removal.join().expect("the removal thread").expect("the removal");

            assert!(paths.iter().all(|p| s.get_attrs(p).unwrap().is_empty()), "{}: the rows are gone", c.name);
            let left = |tally: i64, added: i64, removed: i64| (tally + added - removed).max(0) as u64;
            let count = left(after.0, c.writes.len() as i64, c.deletes.len() as i64);
            assert_eq!(s.owner_object_count(&bob).unwrap(), count, "{}: the stored count", c.name);
            ob::assert_bytes(&*s, &bob, left(after.1, c.writes.iter().sum(), c.deletes.iter().sum()), c.name);
            let warned = layer.all_text().contains("the tally has drifted");
            if warned != c.warns {
                wrong.push(format!("{}: warned {warned}", c.name));
            }
        }
        assert!(wrong.is_empty(), "{wrong:?}");
    }

    /// The server's lock table is shared by every node, so a delete must not fill it with one lock for each
    /// shared-scope row it removes: only the object's own path is locked.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_ob_a_batch_takes_no_path_lock_for_the_shared_rows_it_deletes() {
        let Some(url) = oc_url("pg_ob_a_batch_takes_no_path_lock_for_the_shared_rows_it_deletes") else { return };
        let _units = with_lockers();
        let path = format!("{}/o", ancestry_tag("ob15"));
        let s = ob_store(&url, None, None);
        let row = crate::store::Attrs::from_iter([("n".to_string(), 1.into())]);
        let mut rows = vec![(path.clone(), row.clone())];
        rows.extend((0..40).map(|i| (format!("@shared/{path}/{{id}}/{i}"), row.clone())));
        s.put_attrs_batch(&rows).unwrap();
        let paths: Vec<String> = rows.into_iter().map(|(p, _)| p).collect();

        // Hold the object's row, so the batch stops with every path lock it takes already held.
        let mut other = crate::pg::test_support::raw_connect(&url).await.expect("connect");
        sqlx::query("BEGIN").execute(&mut other).await.unwrap();
        sqlx::query("SELECT 1 FROM object_attrs WHERE object_path = $1 FOR UPDATE")
            .bind(&path)
            .execute(&mut other)
            .await
            .unwrap();
        let (deleter, gone) = (s.clone(), paths.clone());
        let delete = std::thread::spawn(move || deleter.put_delete_batch(&[], &gone));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let held: i64 = loop {
            // `objsubid = 2` is the two-key form of an advisory lock.
            let (blocked, held): (i64, i64) = sqlx::query_as(
                "SELECT count(DISTINCT w.pid), \
                   (SELECT count(*) FROM pg_locks l WHERE l.locktype = 'advisory' AND l.granted AND l.objsubid = 2 \
                    AND l.classid::bigint = $1 AND l.pid = ANY (array_agg(w.pid))) \
                 FROM pg_locks w WHERE NOT w.granted AND w.locktype = 'transactionid' \
                 AND pg_backend_pid() = ANY (pg_blocking_pids(w.pid))",
            )
            .bind(i64::from(super::PATH_LOCK_CLASS))
            .fetch_one(&mut other)
            .await
            .unwrap();
            if blocked > 0 {
                break held;
            }
            assert!(std::time::Instant::now() < deadline && !delete.is_finished(), "the batch never waited");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        };
        sqlx::query("COMMIT").execute(&mut other).await.unwrap();
        delete.join().expect("the delete thread").expect("the batch");

        assert_eq!(held, 1, "the object's path alone is locked");
        for p in &paths {
            assert!(s.get_attrs(p).unwrap().is_empty(), "{p} is gone");
        }
    }

    #[test]
    fn upsert_runs_cut_at_a_repeated_path_and_at_the_size_and_keep_the_order() {
        let cut = |rows: &[(&str, usize)], max: usize| -> Vec<Vec<String>> {
            let rows = rows.iter().map(|(p, n)| ((*p).to_string(), serde_json::json!("x".repeat(*n))));
            super::upsert_runs(rows, max)
                .into_iter()
                .map(|(paths, values)| {
                    assert_eq!(paths.len(), values.len());
                    paths
                })
                .collect()
        };
        assert!(cut(&[], 10_000).is_empty());
        assert_eq!(cut(&[("a", 1), ("b", 1), ("c", 1)], 10_000), [vec!["a", "b", "c"]]);
        assert_eq!(
            cut(&[("a", 1), ("b", 1), ("a", 1), ("c", 1), ("b", 1)], 10_000),
            [vec!["a", "b"], vec!["a", "c", "b"]]
        );
        assert_eq!(cut(&[("a", 1), ("a", 1), ("a", 1)], 10_000), [vec!["a"], vec!["a"], vec!["a"]]);
        // A row over the size goes alone, and those after it start afresh.
        assert_eq!(
            cut(&[("a", 4_000), ("b", 4_000), ("c", 4_000), ("d", 20_000), ("e", 1), ("f", 1)], 10_000),
            [vec!["a", "b"], vec!["c"], vec!["d"], vec!["e", "f"]]
        );
    }

    /// A recount rebuilds the bytes from the rows: drift in either direction is repaired.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_ob_recount_repairs_bytes_drift() {
        use sqlx::Executor;
        let Some(url) = oc_url("pg_ob_recount_repairs_bytes_drift") else { return };
        let _units = with_lockers();
        let tag = ancestry_tag("ob14");
        let (alice, ghost) = (format!("{tag}-alice"), format!("{tag}-ghost"));
        let s = ob_store(&url, None, None);
        let path = format!("{tag}/a1");
        ob::put(&*s, &tag, &path, "b1", &alice, 60).unwrap();
        ob::assert_bytes(&*s, &alice, 60, "as written");
        let mut conn = crate::pg::test_support::raw_connect(&url).await.expect("connect");
        conn.execute(sqlx::query("UPDATE object_counts SET bytes = 999 WHERE owner = $1").bind(&alice)).await.unwrap();
        conn.execute(sqlx::query("INSERT INTO object_counts (owner, n, bytes) VALUES ($1, 1, 500)").bind(&ghost))
            .await
            .unwrap();
        s.recount_owner_objects().unwrap();
        ob::assert_bytes(&*s, &alice, 60, "an inflated tally is rebuilt from the rows");
        ob::assert_bytes(&*s, &ghost, 0, "an owner with no rows ends at zero");
        crate::tests::blob_gc_tests::sc::finish(&*s, &tag, &[path]);
    }

    /// S11: migration 0018 seeds `bytes` from the rows already present (the 4.1 rule: string and number
    /// sizes, ownerless and non-decimal rows excluded), refuses a negative `bytes`, and leaves an older
    /// node's `INSERT INTO object_counts (owner, n) ... ON CONFLICT` working during a rolling upgrade.
    /// Run in a scratch schema over the schema every earlier migration builds.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_ob_s11_migration_0018_seeds_bytes_and_keeps_old_nodes_working() {
        use sqlx::{Executor, Row};
        let Some(url) = oc_url("pg_ob_s11_migration_0018_seeds_bytes_and_keeps_old_nodes_working") else { return };
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/pg/migrations");
        let mut files: Vec<(u32, std::path::PathBuf)> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "sql"))
            .map(|p| (p.file_name().unwrap().to_str().unwrap().split('_').next().unwrap().parse::<u32>().unwrap(), p))
            .collect();
        files.sort();
        let target = files
            .iter()
            .find(|(n, _)| *n == 18)
            .map(|(_, p)| std::fs::read_to_string(p).unwrap())
            .expect("migration 0018_owner_bytes.sql exists");
        let earlier: Vec<String> =
            files.iter().filter(|(n, _)| *n < 18).map(|(_, p)| std::fs::read_to_string(p).unwrap()).collect();
        let t = ancestry_tag("ob11");
        let (h1, h2) =
            (crate::tests::blob_gc_tests::sc::blob(&t, "h1"), crate::tests::blob_gc_tests::sc::blob(&t, "h2"));
        let schema = format!("ob11_{}", t.to_lowercase());
        let _units = raw_units(1);
        let mut conn = crate::pg::test_support::raw_connect(&url).await.expect("connect");
        conn.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "CREATE SCHEMA {schema}; SET search_path TO {schema};"
        ))))
        .await
        .unwrap();
        let outcome = async {
            for (i, sql) in earlier.iter().enumerate() {
                conn.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(sql.clone())))
                    .await
                    .map_err(|e| format!("earlier migration #{i}: {e}"))?;
            }
            let seed = format!(
                "INSERT INTO blobs (sha256, bytes) VALUES ('{h1}', 'a'), ('{h2}', 'b');
                 INSERT INTO object_attrs (object_path, attrs) VALUES
                   ('a', '{{\"$owner\":\"alice\",\"$blob\":\"{h1}\",\"$blob-size\":100}}'),
                   ('b', '{{\"$owner\":\"alice\",\"$blob\":\"{h1}\",\"$blob-size\":\"50\"}}'),
                   ('c', '{{\"$owner\":\"alice\",\"k\":\"v\"}}'),
                   ('d', '{{\"$blob\":\"{h1}\",\"$blob-size\":70}}'),
                   ('e', '{{\"$owner\":\"alice\",\"$blob\":\"{h1}\",\"$blob-size\":\"1e3\"}}'),
                   ('f', '{{\"$owner\":\"bob\",\"$blob\":\"{h2}\",\"$blob-size\":7}}');",
                h1 = h1.sha,
                h2 = h2.sha,
            );
            conn.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(seed))).await.map_err(|e| format!("seeding: {e}"))?;
            // Alice already has a counts row (the ON CONFLICT branch); bob has none (the INSERT branch).
            conn.execute(sqlx::raw_sql("INSERT INTO object_counts (owner, n) VALUES ('alice', 9)"))
                .await
                .map_err(|e| format!("pre-seeding alice: {e}"))?;
            conn.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(target.clone())))
                .await
                .map_err(|e| format!("the 0018 migration: {e}"))?;
            let ns: Vec<(String, i64)> = sqlx::query("SELECT owner, n FROM object_counts ORDER BY owner")
                .fetch_all(&mut conn)
                .await
                .map_err(|e| format!("reading object_counts.n: {e}"))?
                .iter()
                .map(|r| (r.get(0), r.get(1)))
                .collect();
            if ns != [("alice".to_string(), 9), ("bob".to_string(), 1)] {
                return Err(format!("the seed must keep alice's n and insert bob: {ns:?}"));
            }
            let rows = sqlx::query("SELECT owner, bytes FROM object_counts ORDER BY owner")
                .fetch_all(&mut conn)
                .await
                .map_err(|e| format!("reading object_counts.bytes: {e}"))?;
            let got: Vec<(String, i64)> = rows.iter().map(|r| (r.get(0), r.get(1))).collect();
            // An older node still runs the pre-0018 statement.
            let old_node = conn
                .execute(sqlx::raw_sql(
                    "INSERT INTO object_counts (owner, n) VALUES ('alice', 1)
                       ON CONFLICT (owner) DO UPDATE SET n = object_counts.n + 1;
                     INSERT INTO object_counts (owner, n) VALUES ('carol', 1)
                       ON CONFLICT (owner) DO UPDATE SET n = object_counts.n + 1;",
                ))
                .await
                .map_err(|e| format!("an older node's counts upsert: {e}"));
            let after = sqlx::query("SELECT owner, bytes FROM object_counts ORDER BY owner")
                .fetch_all(&mut conn)
                .await
                .map_err(|e| format!("reading after the old-node upsert: {e}"))?;
            let after: Vec<(String, i64)> = after.iter().map(|r| (r.get(0), r.get(1))).collect();
            let negative =
                conn.execute(sqlx::raw_sql("INSERT INTO object_counts (owner, n, bytes) VALUES ('neg', 0, -1)")).await;
            Ok::<_, String>((got, old_node, after, negative.is_err()))
        }
        .await;
        let _ = conn.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))).await;
        let (got, old_node, after, negative_refused) = outcome.expect("migration run");
        let seeded = |v: &[(String, i64)], o: &str| v.iter().find(|(k, _)| k == o).map(|(_, b)| *b);
        assert_eq!(
            seeded(&got, "alice"),
            Some(150),
            "alice: 100 + \"50\"; \"1e3\" and the JSON row charge nothing: {got:?}"
        );
        assert_eq!(seeded(&got, "bob"), Some(7), "bob: {got:?}");
        assert_eq!(got.len(), 2, "an ownerless row seeds no owner: {got:?}");
        old_node.expect("an older node's INSERT (owner, n) ON CONFLICT must keep working after 0018");
        assert_eq!(seeded(&after, "alice"), Some(150), "the older node's upsert does not disturb bytes: {after:?}");
        assert_eq!(seeded(&after, "carol"), Some(0), "a new owner from an older node starts at 0 bytes: {after:?}");
        assert!(negative_refused, "object_counts refuses a negative bytes");
    }

    /// Migration 0018 must not deadlock with an older node's `write_rows` (it locks `object_attrs`
    /// rows `FOR UPDATE`, upserts `object_counts`, then upserts `object_attrs`). The writer holds
    /// its locks until the migration is seen waiting on a lock; both must then finish.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_ob_s11b_migration_0018_does_not_deadlock_with_an_older_nodes_write() {
        use sqlx::{Executor, Row};
        let Some(url) = oc_url("pg_ob_s11b_migration_0018_does_not_deadlock_with_an_older_nodes_write") else { return };
        let schema = format!("ob15_{}", ancestry_tag("r").to_lowercase());
        async fn on(c: &mut sqlx::PgConnection, sql: String) -> Result<(), String> {
            c.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(sql))).await.map(|_| ()).map_err(|e| e.to_string())
        }
        let _units = raw_units(3);
        let mut w = crate::pg::test_support::raw_connect(&url).await.expect("connect writer");
        let mut mc = crate::pg::test_support::raw_connect(&url).await.expect("connect migrator");
        on(
            &mut w,
            format!(
                "CREATE SCHEMA {schema}; SET search_path TO {schema};
                 CREATE TABLE object_attrs (object_path text PRIMARY KEY, attrs jsonb NOT NULL);
                 CREATE TABLE object_counts (owner text PRIMARY KEY, n bigint NOT NULL CHECK (n >= 0));
                 INSERT INTO object_attrs VALUES ('a', '{{\"$owner\":\"alice\",\"$blob\":\"h\",\"$blob-size\":5}}');
                 INSERT INTO object_counts VALUES ('alice', 1);"
            ),
        )
        .await
        .expect("scratch schema");
        let outcome = async {
            on(
                &mut w,
                "BEGIN;
                 SELECT object_path FROM object_attrs WHERE object_path = 'b' FOR UPDATE;
                 INSERT INTO object_counts (owner, n) VALUES ('alice', 1)
                   ON CONFLICT (owner) DO UPDATE SET n = object_counts.n + 1;"
                    .to_string(),
            )
            .await?;
            let mschema = schema.clone();
            let m = tokio::spawn(async move {
                let c = &mut mc;
                c.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!("SET search_path TO {mschema}"))))
                    .await
                    .map_err(|e| e.to_string())?;
                c.execute(sqlx::raw_sql(include_str!("migrations/0018_owner_bytes.sql")))
                    .await
                    .map(|_| ())
                    .map_err(|e| format!("the 0018 migration: {e}"))
            });
            let mut p = crate::pg::test_support::raw_connect(&url).await.map_err(|e| e.to_string())?;
            on(&mut p, format!("SET search_path TO {schema}")).await?;
            let mut waiting = false;
            for _ in 0..200 {
                let n: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND query LIKE '-- 0018:%'",
                )
                .fetch_one(&mut p)
                .await
                .map_err(|e| e.to_string())?;
                if n > 0 {
                    waiting = true;
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            if !waiting {
                return Err("the migration never waited on a lock".to_string());
            }
            on(
                &mut w,
                "INSERT INTO object_attrs VALUES ('b', '{\"$owner\":\"alice\"}')
                   ON CONFLICT (object_path) DO UPDATE SET attrs = EXCLUDED.attrs;
                 COMMIT;"
                    .to_string(),
            )
            .await
            .map_err(|e| format!("the older node's write: {e}"))?;
            m.await.map_err(|e| e.to_string())??;
            let r = sqlx::query("SELECT n, bytes FROM object_counts WHERE owner = 'alice'")
                .fetch_one(&mut p)
                .await
                .map_err(|e| e.to_string())?;
            Ok::<_, String>((r.get::<i64, _>(0), r.get::<i64, _>(1)))
        }
        .await;
        let _ = on(&mut w, "ROLLBACK".to_string()).await;
        let _ = on(&mut w, format!("DROP SCHEMA {schema} CASCADE")).await;
        let (n, bytes) = outcome.expect("both the migration and the older node's write finish");
        assert_eq!((n, bytes), (2, 5), "the write's count and the seeded bytes both landed");
    }

    // ---- restact#1082 / #1011: a store READ error fails closed on PostgreSQL ----
    //
    // The deploy gate and the verb-side reads must answer 503 for a faulting PgStore, not read the
    // error as "absent". The fault is injected by wrapping the real PgStore in a `FaultStore` (the
    // read path under test is the same code the in-memory cells in `wasm_exec::store_read_fault_tests`
    // cover; this leg proves it over the PostgreSQL implementation of the same trait). Paths are
    // namespaced by a unique tag because the CI database is shared by parallel tests.

    #[tokio::test(flavor = "multi_thread")]
    async fn pg_sf_deploy_gate_store_fault_is_503_not_absent() {
        use crate::management::{object_binding_gate, GateDecision};
        use crate::policy::ObjectBinding;
        use crate::store::Store as _;
        use crate::wasm_exec::store_read_fault_tests::{principal, setup_on};
        let Some(url) = oc_url("pg_sf_deploy_gate_store_fault_is_503_not_absent") else { return };
        let tag = ancestry_tag("sfg");
        let obj = format!("{tag}/one");
        let route = format!("{obj}:v");
        let (store, exec) = setup_on(oc_store(&url, None));
        exec.object_put(
            &obj,
            &principal("alice"),
            [
                ("k".to_string(), serde_json::json!("v")),
                (
                    "$policy".to_string(),
                    serde_json::json!(r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#),
                ),
            ]
            .into_iter()
            .collect(),
            None,
        )
        .expect("seed on postgres");
        let binding = ObjectBinding::Strict;
        // Control: healthy, a non-owner is refused 403 and the owner proceeds.
        match object_binding_gate(binding, &*exec, &principal("bob"), &route, true) {
            GateDecision::Reject { status, .. } => assert_eq!(status.as_u16(), 403, "control"),
            other => panic!("control: {other:?}"),
        }
        assert!(matches!(
            object_binding_gate(binding, &*exec, &principal("alice"), &route, true),
            GateDecision::Proceed
        ));
        store.fail_get_attrs(&obj);
        let before = store.injected();
        for who in ["bob", "alice"] {
            match object_binding_gate(binding, &*exec, &principal(who), &route, true) {
                GateDecision::Reject { status, detail, .. } => {
                    assert_eq!(status.as_u16(), 503, "{who}: {detail}");
                    assert!(!detail.contains("injected"), "the store error text must not reach the client: {detail}");
                }
                other => panic!("{who}: a store read error must refuse 503, got {other:?}"),
            }
        }
        assert!(store.injected() > before, "the injected get_attrs fault never fired");
        store.heal();
        let a = store.get_attrs(&obj).expect("healed read");
        assert_eq!(a.get("$owner").and_then(|v| v.as_str()), Some("alice"), "ownership intact, nothing re-created");
    }

    /// restact#1117: a fault on a nearer ancestor of the inherited-value walk fails the read over the
    /// PostgreSQL store too, never answering the farther holder's value.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_sf_inherited_walk_fault_on_a_nearer_ancestor_fails_503() {
        use crate::wasm_exec::store_read_fault_tests::{inherit_exec_on, invoke_status, run};
        let Some(url) = oc_url("pg_sf_inherited_walk_fault_on_a_nearer_ancestor_fails_503") else { return };
        let family = ancestry_tag("sfi");
        let (store, exec) = inherit_exec_on(oc_store(&url, None), &family, false);
        let obj = format!("{family}/g1/o1");
        assert_eq!(run(&exec, &obj).expect("control"), "red");
        store.fail_get_attrs(&format!("{family}/g1"));
        let before = store.injected();
        match run(&exec, &obj) {
            Err(e) => assert_eq!(invoke_status(e), 503),
            Ok(out) => panic!("a store error on a nearer ancestor must fail the invocation, got {out:?}"),
        }
        assert!(store.injected() > before, "the injected ancestor fault never fired");
        store.heal();
        assert_eq!(run(&exec, &obj).expect("healed"), "red");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pg_sf_bound_snapshot_store_fault_fails_the_invocation_503() {
        use crate::wasm_exec::store_read_fault_tests::{invoke_status, run, snapshot_exec_on};
        let Some(url) = oc_url("pg_sf_bound_snapshot_store_fault_fails_the_invocation_503") else { return };
        let family = ancestry_tag("sfs");
        let (store, exec, ran) = snapshot_exec_on(oc_store(&url, None), &family);
        let obj = format!("{family}/o1");
        assert_eq!(run(&exec, &obj).expect("control"), "hello|5");
        let runs = ran.load(std::sync::atomic::Ordering::SeqCst);
        store.fail_get_attrs(&obj);
        let before = store.injected();
        match run(&exec, &obj) {
            Err(e) => assert_eq!(invoke_status(e), 503),
            Ok(out) => panic!("a store error loading the bound object must fail the invocation, the verb saw {out:?}"),
        }
        assert!(store.injected() > before, "the injected get_attrs fault never fired");
        assert_eq!(
            ran.load(std::sync::atomic::Ordering::SeqCst),
            runs,
            "the verb must not run on a snapshot it could not load"
        );
        store.heal();
        assert_eq!(run(&exec, &obj).expect("healed"), "hello|5");
    }
}
