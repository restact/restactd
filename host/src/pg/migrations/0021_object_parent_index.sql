-- 0021: the parent-path index behind PgStore::object_children (the direct children of one object).
--
-- A children page reads only the children of one parent, in path order, without scanning the
-- parent's whole subtree: the parent expression is the leading column and the path the second, so
-- `parent = $1 AND object_path > $2 ORDER BY object_path LIMIT n` is one ordered index range.
-- The expression is the key minus its last `/segment`; the page query in host/src/pg/store.rs
-- (CHILDREN_PARENT_EXPR) repeats it verbatim, because the planner matches an expression index only
-- on identical text:
--
--   CASE WHEN strpos(object_path, '/') > 0
--        THEN left(object_path, length(object_path) - strpos(reverse(object_path), '/')) END
--
-- The index is partial. A btree entry is capped near 2,700 bytes, and this one holds the parent
-- (up to 1,023 bytes) plus the path (up to 1,024), so an unrestricted index could refuse an INSERT of a
-- longer key (for example an `@shared/` path when RESTACT_MAX_ROUTE_BYTES is raised). Addressable paths
-- are capped at 1,024 bytes anyway, and the page query repeats the predicate so the planner can prove the
-- index applies.
--
-- ROLLOUT NOTE: as in 0003, this is a plain `CREATE INDEX` (sqlx runs a migration in a transaction, so
-- `CONCURRENTLY` is not usable): on a large `object_attrs` it takes a write-blocking SHARE lock for the
-- build. An operator may pre-create it out of band BEFORE deploying (the `IF NOT EXISTS` then makes this
-- a no-op):
--   CREATE INDEX CONCURRENTLY IF NOT EXISTS object_attrs_parent_path
--       ON object_attrs (
--         (CASE WHEN strpos(object_path, '/') > 0
--               THEN left(object_path, length(object_path) - strpos(reverse(object_path), '/')) END)
--           text_pattern_ops,
--         object_path text_pattern_ops)
--       WHERE octet_length(object_path) <= 1024;
CREATE INDEX IF NOT EXISTS object_attrs_parent_path
    ON object_attrs (
      (CASE WHEN strpos(object_path, '/') > 0
            THEN left(object_path, length(object_path) - strpos(reverse(object_path), '/')) END)
        text_pattern_ops,
      object_path text_pattern_ops)
    WHERE octet_length(object_path) <= 1024;
