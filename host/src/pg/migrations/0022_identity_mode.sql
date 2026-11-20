-- The identity mode the stored data was written under, `pairwise` or `real` (ADR-0173 D3): one row, outside
-- wipe_all's TRUNCATE list beside host_keys.
CREATE TABLE identity_mode (
    id   smallint PRIMARY KEY CHECK (id = 1),
    mode text NOT NULL CHECK (mode IN ('pairwise', 'real'))
);
