-- The webhook replay guard (ADR-0161 D21): one row per claimed or accepted delivery identity. Every
-- time in it is the database's, so nodes with different clocks and timeouts agree on a lapse.
CREATE TABLE webhook_replay (
    id           bytea PRIMARY KEY,
    owner        bytea NOT NULL,
    holder       bytea NOT NULL,
    state        text NOT NULL CHECK (state IN ('pending', 'accepted')),
    retain_until bigint NOT NULL,
    -- A relative retention (github: 72 h) runs from acceptance: the claim records the span and the accept restamps retain_until.
    retain_for   bigint,
    claimed_at   bigint NOT NULL,
    lapse_at     timestamptz,
    -- A pending row with no lapse would never lapse, so no claim could take it over.
    CHECK (state = 'accepted' OR lapse_at IS NOT NULL)
);
CREATE INDEX webhook_replay_owner_retain ON webhook_replay (owner, retain_until);
CREATE INDEX webhook_replay_retain ON webhook_replay (retain_until);
