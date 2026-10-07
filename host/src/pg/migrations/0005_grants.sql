-- ADR-0109 D1: delegation grants. The whole GrantRecord as jsonb (the record
-- holds the credential snapshot and, for a client actor, the secret hash, so
-- it is never selected by anything that reaches the wire), with the lookups
-- the grants API needs denormalized out of the json: a subject's own grants
-- (list, ownership) and "is this principal the actor of any live grant it has
-- exchanged" (D2/D7, ADR-0109 amendment E1).
-- Expiry is judged by the caller against the node clock, like every other
-- stored deadline here; revocation deletes the row.
CREATE TABLE IF NOT EXISTS grants (
    id         text   PRIMARY KEY,
    subject    text   NOT NULL,
    actor_sub  text,                        -- NULL for a client actor (D8)
    created_at bigint NOT NULL,
    exchanged_at bigint,                    -- first exchange by the actor; NULL until then
    record     jsonb  NOT NULL
);
CREATE INDEX IF NOT EXISTS grants_subject ON grants (subject, created_at DESC);
-- Only EXCHANGED grants bind their actor (D7), so only they are indexed: a grant
-- that merely names someone never enters that principal's lookup.
CREATE INDEX IF NOT EXISTS grants_actor ON grants (actor_sub)
    WHERE actor_sub IS NOT NULL AND exchanged_at IS NOT NULL;
