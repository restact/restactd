-- 0018: the bytes each owner's binary rows charge, beside the row count (restact#183, ADR-0152).
--
-- The column goes on the existing `object_counts` table, not a new one: during a rolling upgrade an
-- older node still runs `INSERT INTO object_counts (owner, n)`, which the column's default keeps
-- working. The charge rule is `ROW_CHARGE_SQL` in pg/store.rs (design 4.1): the row's `$owner` and
-- `$blob` are JSON strings and the text of `$blob-size` is 1 to 18 decimal digits.

-- Writers wait here, so the seed below sees one state. EXCLUSIVE, not SHARE ROW EXCLUSIVE: an older
-- node's write_rows holds ROW SHARE on object_attrs (FOR UPDATE) and then wants ROW EXCLUSIVE on
-- object_counts, which would deadlock with the ALTER below; EXCLUSIVE queues behind it instead.
LOCK TABLE object_attrs IN EXCLUSIVE MODE;

ALTER TABLE object_counts ADD COLUMN IF NOT EXISTS bytes bigint NOT NULL DEFAULT 0 CHECK (bytes >= 0);

INSERT INTO object_counts (owner, n, bytes)
SELECT attrs->>'$owner', count(*),
       sum(CASE WHEN jsonb_typeof(attrs->'$owner') = 'string'
                 AND jsonb_typeof(attrs->'$blob') = 'string'
                 AND (attrs->>'$blob-size') ~ '^[0-9]{1,18}$'
                THEN (attrs->>'$blob-size')::bigint ELSE 0 END)
FROM object_attrs
WHERE jsonb_typeof(attrs->'$owner') = 'string'
GROUP BY 1
ON CONFLICT (owner) DO UPDATE SET bytes = EXCLUDED.bytes;
