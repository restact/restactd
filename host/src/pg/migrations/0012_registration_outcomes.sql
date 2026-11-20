-- The last firing outcome of a schedule or subscription (restact#1002), as columns beside
-- `last_fired_unix` so recording one never rewrites the jsonb record. `last_outcome` is NULL
-- until the first firing is recorded, so every existing row stays valid as it is.
ALTER TABLE registrations
    ADD COLUMN last_outcome         text,
    ADD COLUMN last_error_code      text,
    ADD COLUMN last_error_at        bigint NOT NULL DEFAULT 0,
    ADD COLUMN consecutive_failures bigint NOT NULL DEFAULT 0,
    ADD COLUMN last_outcome_at      bigint NOT NULL DEFAULT 0;
