-- The event log is bounded in bytes and rows on every insert, with per-topic prune marks
-- (restact#669). Every publish runs restact_event_append: it locks the one-row ledger, trims the
-- oldest rows until the new event fits, folds the trimmed rows into the marks, inserts, and notifies,
-- in one transaction. Seqs are allocated under the lock, so seq order is commit order.

ALTER TABLE event_log ADD COLUMN bytes bigint, ADD COLUMN topic_key bytea;
UPDATE event_log SET bytes = 64 + octet_length(topic) + octet_length(name) + octet_length(data),
                     topic_key = sha256(convert_to(topic, 'UTF8'));
ALTER TABLE event_log ALTER COLUMN bytes SET NOT NULL, ALTER COLUMN topic_key SET NOT NULL,
                      ADD CONSTRAINT event_log_bytes_positive CHECK (bytes > 0);
DROP INDEX IF EXISTS event_log_topic_seq;
CREATE INDEX event_log_key_seq ON event_log (topic_key, seq);

CREATE TABLE event_log_ledger (
    id          smallint PRIMARY KEY CHECK (id = 1),
    bytes       bigint NOT NULL CHECK (bytes >= 0),
    n_rows      bigint NOT NULL CHECK (n_rows >= 0),
    n_marks     bigint NOT NULL CHECK (n_marks >= 0),
    trimmed_to  bigint NOT NULL,
    marks_floor bigint NOT NULL
);

CREATE TABLE event_prune_marks (
    topic_key bytea  PRIMARY KEY,
    seq       bigint NOT NULL,
    n         bigint NOT NULL CHECK (n > 0)
);
CREATE INDEX event_prune_marks_seq ON event_prune_marks (seq);

-- Rows pruned before this migration left no marks, so the floor starts at the oldest retained seq
-- (or at the last allocated seq when the log is empty): a resume below it is told of a gap.
INSERT INTO event_log_ledger
SELECT 1, COALESCE(sum(bytes), 0), count(*), 0,
       COALESCE(min(seq) - 1, (SELECT CASE WHEN is_called THEN last_value ELSE 0 END FROM event_log_seq_seq)),
       COALESCE(min(seq) - 1, (SELECT CASE WHEN is_called THEN last_value ELSE 0 END FROM event_log_seq_seq))
FROM event_log;

CREATE FUNCTION restact_event_append(
    p_topic text, p_name text, p_data text, p_created_at bigint,
    p_bytes bigint, p_topic_key bytea, p_max_bytes bigint, p_max_rows bigint
) RETURNS bigint
LANGUAGE plpgsql VOLATILE SET search_path FROM CURRENT AS $$
DECLARE
    l            event_log_ledger%ROWTYPE;
    r            record;
    v_cut        bigint;
    v_acc_bytes  bigint := 0;
    v_acc_rows   bigint := 0;
    v_del_bytes  bigint := 0;
    v_del_rows   bigint := 0;
    v_new_marks  bigint := 0;
    v_folded     bigint := 0;
    v_floor      bigint;
    v_excess     bigint;
    v_fold_seq   bigint;
    v_seq        bigint;
BEGIN
    SELECT * INTO l FROM event_log_ledger WHERE id = 1 FOR UPDATE;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'event_log_ledger has no row';
    END IF;
    v_floor := l.marks_floor;

    IF l.bytes + p_bytes > p_max_bytes OR l.n_rows + 1 > p_max_rows THEN
        -- The shortest prefix by seq that lets the new event fit; every row if it cannot fit at all.
        FOR r IN SELECT seq, bytes FROM event_log WHERE seq > l.trimmed_to ORDER BY seq LOOP
            v_cut := r.seq;
            v_acc_bytes := v_acc_bytes + r.bytes;
            v_acc_rows := v_acc_rows + 1;
            EXIT WHEN l.bytes - v_acc_bytes + p_bytes <= p_max_bytes
                  AND l.n_rows - v_acc_rows + 1 <= p_max_rows;
        END LOOP;

        IF v_cut IS NOT NULL THEN
            WITH del AS (
                DELETE FROM event_log WHERE seq > l.trimmed_to AND seq <= v_cut
                RETURNING seq, topic_key, bytes
            ), agg AS (
                SELECT topic_key, max(seq) AS s, count(*) AS n FROM del GROUP BY topic_key
            ), ups AS (
                INSERT INTO event_prune_marks AS m (topic_key, seq, n)
                SELECT topic_key, s, n FROM agg
                ON CONFLICT (topic_key) DO UPDATE
                    SET seq = GREATEST(m.seq, EXCLUDED.seq), n = m.n + EXCLUDED.n
                RETURNING (xmax = 0) AS inserted
            )
            SELECT (SELECT COALESCE(sum(bytes), 0) FROM del),
                   (SELECT count(*) FROM del),
                   (SELECT count(*) FROM ups WHERE inserted)
            INTO v_del_bytes, v_del_rows, v_new_marks;

            -- The marks are capped at the row cap: the lowest-seq marks fold into the floor, which gaps
            -- every resume below it.
            v_excess := l.n_marks + v_new_marks - p_max_rows;
            IF v_excess > 0 THEN
                WITH f AS (
                    DELETE FROM event_prune_marks
                    WHERE topic_key IN (SELECT topic_key FROM event_prune_marks ORDER BY seq LIMIT v_excess)
                    RETURNING seq
                )
                SELECT max(seq), count(*) INTO v_fold_seq, v_folded FROM f;
                v_floor := GREATEST(v_floor, COALESCE(v_fold_seq, 0));
            END IF;
        END IF;
    END IF;

    INSERT INTO event_log (topic, name, data, created_at, bytes, topic_key)
    VALUES (p_topic, p_name, p_data, p_created_at, p_bytes, p_topic_key)
    RETURNING seq INTO v_seq;

    UPDATE event_log_ledger
       SET bytes = l.bytes - v_del_bytes + p_bytes,
           n_rows = l.n_rows - v_del_rows + 1,
           n_marks = l.n_marks + v_new_marks - v_folded,
           trimmed_to = GREATEST(l.trimmed_to, COALESCE(v_cut, l.trimmed_to)),
           marks_floor = v_floor
     WHERE id = 1;

    PERFORM pg_notify('restact_events', v_seq::text);
    RETURN v_seq;
END
$$;
