-- Rows per owner (restact#391): the tally behind the per-owner object cap. A store write that
-- creates, reowns or deletes a row moves the count in the same transaction, so the tally never
-- drifts from object_attrs. Seeded from the rows already present, counting only rows that carry
-- an owner.
CREATE TABLE IF NOT EXISTS object_counts (
    owner text PRIMARY KEY,
    n     bigint NOT NULL CHECK (n >= 0)
);

INSERT INTO object_counts (owner, n)
SELECT attrs->>'$owner', count(*)
FROM object_attrs
WHERE attrs->>'$owner' IS NOT NULL
GROUP BY 1
ON CONFLICT (owner) DO NOTHING;
