-- A topic's prune mark remembers its last deletion (ADR-0156): once the onDelete row is trimmed, the gap
-- count of a cursor from an earlier incarnation still starts after it. A trim batch holding a deletion
-- restarts the mark's count after that deletion, so n may be 0. Same signature, so older nodes keep working.
-- The index first: the trim locks event_log before event_prune_marks, and so must this.
CREATE INDEX event_log_ondelete ON event_log (topic_key, seq) WHERE name = 'onDelete';
ALTER TABLE event_prune_marks ADD COLUMN del_seq bigint NOT NULL DEFAULT 0;
ALTER TABLE event_prune_marks DROP CONSTRAINT event_prune_marks_n_check;
ALTER TABLE event_prune_marks ADD CONSTRAINT event_prune_marks_n_check CHECK (n >= 0);

CREATE OR REPLACE FUNCTION restact_event_append(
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
                RETURNING seq, topic_key, bytes, name
            ), agg AS (
                SELECT topic_key, max(seq) AS s, count(*) AS n,
                       max(seq) FILTER (WHERE name = 'onDelete') AS d
                FROM del GROUP BY topic_key
            ), fold AS (
                -- A batch holding a deletion restarts the topic's count after it (ADR-0156).
                SELECT a.topic_key, a.s, COALESCE(a.d, 0) AS d,
                       CASE WHEN a.d IS NULL THEN a.n ELSE count(x.seq) END AS n
                FROM agg a LEFT JOIN del x ON x.topic_key = a.topic_key AND x.seq > a.d
                GROUP BY a.topic_key, a.s, a.d, a.n
            ), ups AS (
                INSERT INTO event_prune_marks AS m (topic_key, seq, n, del_seq)
                SELECT topic_key, s, n, d FROM fold
                ON CONFLICT (topic_key) DO UPDATE
                    SET seq = GREATEST(m.seq, EXCLUDED.seq),
                        n = CASE WHEN EXCLUDED.del_seq > 0 THEN EXCLUDED.n ELSE m.n + EXCLUDED.n END,
                        del_seq = GREATEST(m.del_seq, EXCLUDED.del_seq)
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
