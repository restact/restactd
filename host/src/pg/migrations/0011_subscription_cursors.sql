-- One claim cursor per subscription replaces the per-event fire markers (restact#683). A claim advances the
-- subscription's cursor and wins only when the cursor was below the event's seq, so the claim state is one row
-- per live subscription and nothing prunes it.
DROP TABLE subscription_fires;
CREATE TABLE subscription_cursors (
    sub_id text   PRIMARY KEY REFERENCES registrations (id) ON DELETE CASCADE,
    seq    bigint NOT NULL CHECK (seq >= 0)
) WITH (fillfactor = 50);
-- An existing subscription starts at the log head, as a new registration does.
INSERT INTO subscription_cursors (sub_id, seq)
SELECT id, GREATEST(COALESCE((SELECT max(seq) FROM event_log), 0), (SELECT trimmed_to FROM event_log_ledger))
FROM registrations WHERE kind = 'subscription';
