-- ADR-0233: an ephemeral event is stored nowhere. Under the ledger lock every append takes, this checks that the
-- topic was not deleted after the caller's mark, takes a number of the log's sequence and sends the whole event in
-- the notification. No row, ledger entry or prune mark changes.

CREATE FUNCTION restact_event_send_ephemeral(
    p_topic text, p_topic_key bytea, p_mark bigint, p_body text
) RETURNS bigint
LANGUAGE plpgsql VOLATILE SET search_path FROM CURRENT AS $$
DECLARE
    v_floor bigint;
    v_seq   bigint;
BEGIN
    SELECT marks_floor INTO v_floor FROM event_log_ledger WHERE id = 1 FOR UPDATE;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'event_log_ledger has no row';
    END IF;

    -- Deleted since the mark, or history that could say so is gone: NULL, and nothing is sent.
    IF p_mark IS NOT NULL AND (
        v_floor > p_mark
        OR EXISTS (SELECT 1 FROM event_log
                    WHERE topic_key = p_topic_key AND topic = p_topic AND name = 'onDelete' AND seq > p_mark)
        OR EXISTS (SELECT 1 FROM event_prune_marks
                    WHERE topic_key = p_topic_key AND (seq > p_mark OR del_seq > p_mark))
    ) THEN
        RETURN NULL;
    END IF;

    v_seq := nextval('event_log_seq_seq');
    PERFORM pg_notify('restact_events_ephemeral', v_seq::text || ' ' || p_body);
    RETURN v_seq;
END
$$;
