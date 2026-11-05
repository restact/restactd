-- 0014: per-blob reference counts, code marks and pins, kept by triggers (restact#722).
--
-- `blob_refs` holds one row per blob that some row names, some deployment names as code, or some
-- writer has pinned; its row lock is the cluster-wide per-blob lock. `blob_pins` holds the bytes a
-- writer has stored but not yet committed a row for, so a reclaim cannot delete them in between.
-- The counts move in the same transaction as the `object_attrs` row that names the blob, for every
-- writer (an older node and operator SQL included), which is why this is a trigger.

-- Writers wait here, so the seed below and the triggers see one state.
LOCK TABLE object_attrs, deployments IN SHARE ROW EXCLUSIVE MODE;

CREATE TABLE IF NOT EXISTS blob_refs (
    sha256 text    PRIMARY KEY,
    refs   bigint  NOT NULL DEFAULT 0 CHECK (refs >= 0),
    code   boolean NOT NULL DEFAULT false
);

CREATE TABLE IF NOT EXISTS blob_pins (
    sha256    text   NOT NULL,
    scope     text   NOT NULL,
    tree      text   NOT NULL,
    pinned_at bigint NOT NULL,
    PRIMARY KEY (sha256, scope, tree)
);
CREATE INDEX IF NOT EXISTS blob_pins_scope ON blob_pins (scope, tree);
CREATE INDEX IF NOT EXISTS blob_pins_pinned_at ON blob_pins (pinned_at);

INSERT INTO blob_refs (sha256, refs)
SELECT attrs->>'$blob', count(*)
FROM object_attrs
WHERE jsonb_typeof(attrs->'$blob') = 'string'
GROUP BY 1
ON CONFLICT (sha256) DO UPDATE SET refs = EXCLUDED.refs;

-- Every hash a deployment record names, current and history, is code.
INSERT INTO blob_refs (sha256, code)
SELECT DISTINCT h, true
FROM deployments d,
     LATERAL (
         SELECT d.record->>'sha256' AS h
         UNION ALL SELECT d.record->>'source_sha256'
         UNION ALL SELECT e->>'sha256'
             FROM jsonb_array_elements(CASE WHEN jsonb_typeof(d.record->'history') = 'array'
                                            THEN d.record->'history' ELSE '[]'::jsonb END) e
         UNION ALL SELECT e->>'source_sha256'
             FROM jsonb_array_elements(CASE WHEN jsonb_typeof(d.record->'history') = 'array'
                                            THEN d.record->'history' ELSE '[]'::jsonb END) e
     ) names
WHERE h IS NOT NULL
ON CONFLICT (sha256) DO UPDATE SET code = true;

-- Rules C and D of the design: a row that gains a `$blob` commits only while the blob's bytes are
-- stored and counts itself in the same transaction; the bytes go only when the last reference is
-- dropped, nothing marks them as code and nobody has them pinned. SQLSTATE RB722 is the refusal of a
-- row that names an absent blob; the host maps it to its typed blob-gone fault.
CREATE FUNCTION restact_blob_ref_diff() RETURNS trigger
LANGUAGE plpgsql VOLATILE SET search_path FROM CURRENT AS $$
DECLARE
    ho text := CASE WHEN TG_OP <> 'INSERT' AND jsonb_typeof(OLD.attrs->'$blob') = 'string'
                    THEN OLD.attrs->>'$blob' END;
    hn text := CASE WHEN TG_OP <> 'DELETE' AND jsonb_typeof(NEW.attrs->'$blob') = 'string'
                    THEN NEW.attrs->>'$blob' END;
    r  record;
BEGIN
    IF ho IS NOT DISTINCT FROM hn THEN
        RETURN NULL;
    END IF;
    -- Take the rows in sha order, in one statement: a lock on one blob taken after an insert of another,
    -- or the other way round, is what makes two writers wait on each other. This is a no-op when
    -- write_rows already holds them. The old blob's row is locked only if it exists.
    INSERT INTO blob_refs (sha256)
    SELECT s FROM unnest(ARRAY[ho, hn]) s
    WHERE s IS NOT NULL AND (s = hn OR EXISTS (SELECT 1 FROM blob_refs WHERE sha256 = s))
    ORDER BY s
    ON CONFLICT (sha256) DO UPDATE SET refs = blob_refs.refs;
    IF hn IS NOT NULL THEN
        UPDATE blob_refs SET refs = refs + 1 WHERE sha256 = hn;
        IF NOT EXISTS (SELECT 1 FROM blobs WHERE sha256 = hn) THEN
            RAISE EXCEPTION 'blob % is not stored', hn USING ERRCODE = 'RB722';
        END IF;
    END IF;
    IF ho IS NOT NULL THEN
        SELECT refs, code INTO r FROM blob_refs WHERE sha256 = ho;
        IF NOT FOUND OR r.refs = 0 THEN
            -- The count was already zero: it has drifted, so the blob is kept and not reclaimed here.
            RAISE WARNING 'restact: the reference count of blob % was already zero; the blob is kept and this trigger does not reclaim it (check blob_refs and object_attrs for it)', ho;
        ELSE
            UPDATE blob_refs SET refs = refs - 1 WHERE sha256 = ho RETURNING refs, code INTO r;
            -- The pin check is a separate, later statement: it sees a pin committed while we waited.
            IF r.refs = 0 AND NOT r.code
               AND NOT EXISTS (SELECT 1 FROM blob_pins WHERE sha256 = ho) THEN
                DELETE FROM blobs WHERE sha256 = ho;
                DELETE FROM blob_refs WHERE sha256 = ho;
            END IF;
        END IF;
    END IF;
    RETURN NULL;
END
$$;

CREATE TRIGGER object_attrs_blob_ins AFTER INSERT ON object_attrs
    FOR EACH ROW WHEN (jsonb_typeof(NEW.attrs->'$blob') = 'string')
    EXECUTE FUNCTION restact_blob_ref_diff();
CREATE TRIGGER object_attrs_blob_del AFTER DELETE ON object_attrs
    FOR EACH ROW WHEN (jsonb_typeof(OLD.attrs->'$blob') = 'string')
    EXECUTE FUNCTION restact_blob_ref_diff();
CREATE TRIGGER object_attrs_blob_upd AFTER UPDATE ON object_attrs
    FOR EACH ROW WHEN (OLD.attrs->'$blob' IS DISTINCT FROM NEW.attrs->'$blob')
    EXECUTE FUNCTION restact_blob_ref_diff();

-- A deployment record marks every hash it names as code, and is refused if one is not stored, so a
-- deploy from an older node is covered too.
CREATE FUNCTION restact_blob_mark_code() RETURNS trigger
LANGUAGE plpgsql VOLATILE SET search_path FROM CURRENT AS $$
DECLARE
    hs        text[];
    r_missing text;
    history   jsonb := CASE WHEN jsonb_typeof(NEW.record->'history') = 'array'
                            THEN NEW.record->'history' ELSE '[]'::jsonb END;
BEGIN
    SELECT array_agg(DISTINCT h) INTO hs FROM (
        SELECT NEW.record->>'sha256' AS h
        UNION ALL SELECT NEW.record->>'source_sha256'
        UNION ALL SELECT e->>'sha256' FROM jsonb_array_elements(history) e
        UNION ALL SELECT e->>'source_sha256' FROM jsonb_array_elements(history) e
    ) names WHERE h IS NOT NULL;
    IF hs IS NULL THEN
        RETURN NULL;
    END IF;
    INSERT INTO blob_refs (sha256, code)
    SELECT h, true FROM unnest(hs) h ORDER BY h
    ON CONFLICT (sha256) DO UPDATE SET code = true;
    SELECT h INTO r_missing FROM unnest(hs) h
    WHERE NOT EXISTS (SELECT 1 FROM blobs WHERE sha256 = h) LIMIT 1;
    IF FOUND THEN
        RAISE EXCEPTION 'blob % is not stored', r_missing USING ERRCODE = 'RB722';
    END IF;
    RETURN NULL;
END
$$;

CREATE TRIGGER deployments_blob_code AFTER INSERT OR UPDATE ON deployments
    FOR EACH ROW EXECUTE FUNCTION restact_blob_mark_code();
