-- A topic's prune mark remembers its last deletion (ADR-0156): once the onDelete row is trimmed, the gap
-- count of a cursor from an earlier incarnation still starts after it. A trim batch holding a deletion
-- restarts the mark's count after that deletion, so n may be 0. The append function that applies it is defined in 0016.
-- The index first: the trim locks event_log before event_prune_marks, and so must this.
CREATE INDEX event_log_ondelete ON event_log (topic_key, seq) WHERE name = 'onDelete';
ALTER TABLE event_prune_marks ADD COLUMN del_seq bigint NOT NULL DEFAULT 0;
ALTER TABLE event_prune_marks DROP CONSTRAINT event_prune_marks_n_check;
ALTER TABLE event_prune_marks ADD CONSTRAINT event_prune_marks_n_check CHECK (n >= 0);
