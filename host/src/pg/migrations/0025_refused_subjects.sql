-- The subjects the operator refuses (ADR-0225 D2). Written only by `restactd subject`; a reset leaves it.
-- Keyed by a hash because a subject has no length limit and an index entry has one.
CREATE TABLE refused_subjects (
    name_sha256 text PRIMARY KEY,
    name        text NOT NULL,
    refused_at  bigint NOT NULL,
    note        text
);
