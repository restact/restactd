-- ADR-0109 D8: a client grant's pending sign-in code is found by the hash of the
-- one-time code the redeem presents. Only grants that still hold a pending code
-- are indexed, so the index is empty once every code is spent or expired.
CREATE INDEX IF NOT EXISTS grants_pending_code
    ON grants ((record->'pending_code'->>'hash'))
    WHERE record ? 'pending_code';
