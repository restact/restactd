-- 0023: the registrant as a column, so a node counts one owner's schedules or subscriptions in the
-- database (PgStore::create_registration) instead of in its own, possibly stale, copy.
--
-- Generated from the record rather than written beside it, so a rewrite or a reown of the record can
-- never leave the column behind, and existing rows are filled by the ALTER itself.
--
-- ROLLOUT NOTE: adding a stored generated column rewrites `registrations` under an ACCESS EXCLUSIVE
-- lock; the table holds one row per schedule or subscription, so the rewrite is short.
ALTER TABLE registrations
    ADD COLUMN owner text GENERATED ALWAYS AS (record->>'owner') STORED NOT NULL;

CREATE INDEX registrations_owner_kind ON registrations (owner, kind);
