-- ADR-0050: schema for the optional PostgreSQL active-active backend.
-- One database; only core PostgreSQL features (advisory locks, LISTEN/NOTIFY,
-- jsonb, bigserial) — NO extensions, so any managed Postgres works.
--
-- Whole records are stored as `jsonb` of the existing serde forms, so the
-- on-the-wire/on-disk backward-compatibility the FsStore relies on (e.g.
-- DeploymentRecord's `de_string_or_vec`) is preserved verbatim.

-- Content-addressed component blobs (write-once; the bytes MUST hash to the key,
-- re-verified on read since the blob is the untrusted-code TCB).
CREATE TABLE IF NOT EXISTS blobs (
    sha256 text  PRIMARY KEY,
    bytes  bytea NOT NULL
);

-- Verb deployments, keyed by route; the whole DeploymentRecord as jsonb.
CREATE TABLE IF NOT EXISTS deployments (
    route  text  PRIMARY KEY,
    record jsonb NOT NULL
);

-- Per-object attribute state: one row per concrete object path (including the
-- internal `@shared/<def>` and `@events/log` keys). `attrs` is a jsonb object of
-- string -> string. The object index is DERIVED (`SELECT object_path`), so there
-- is no separate index table — the FsStore's objects.json existed only because its
-- state filenames are path hashes; here the path IS the primary key.
CREATE TABLE IF NOT EXISTS object_attrs (
    object_path text  PRIMARY KEY,
    attrs       jsonb NOT NULL
);

-- Schedule/subscription registrations; the whole record as jsonb, with the fields
-- the single-fire schedule claim query needs denormalized out of the json so the
-- claim's WHERE/UPDATE never parses jsonb.
CREATE TABLE IF NOT EXISTS registrations (
    id               text   PRIMARY KEY,
    record           jsonb  NOT NULL,
    kind             text   NOT NULL,
    interval_seconds bigint,                  -- NULL for subscriptions
    last_fired_unix  bigint NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS registrations_due
    ON registrations (kind, last_fired_unix) WHERE kind = 'schedule';

-- Idempotency single-flight (M4): the row IS the claim (INSERT ... ON CONFLICT).
CREATE TABLE IF NOT EXISTS idempotency (
    ck         text   PRIMARY KEY,           -- "principal\0route\0key"
    state      text   NOT NULL,              -- 'pending' | 'done'
    result     bytea,                        -- NULL while pending
    owner      text   NOT NULL,
    created_at bigint NOT NULL
);

-- Async operations (AIP-151), owner-scoped, pollable/cancellable from any node.
CREATE TABLE IF NOT EXISTS operations (
    id         text    PRIMARY KEY,          -- "op-<n>-<randsuffix>"
    owner      text    NOT NULL,
    done       boolean NOT NULL DEFAULT false,
    cancelled  boolean NOT NULL DEFAULT false,
    result     bytea,                        -- success output
    error      jsonb,                        -- problem+json on failure
    created_at bigint  NOT NULL
);
CREATE INDEX IF NOT EXISTS operations_owner ON operations (owner, created_at);

-- Per-tenant cumulative quota (cluster-wide circuit breaker).
CREATE TABLE IF NOT EXISTS quota_usage (
    tenant text   PRIMARY KEY,
    fuel   bigint NOT NULL DEFAULT 0,
    calls  bigint NOT NULL DEFAULT 0
);

-- Durable event log + the cluster-wide monotonic seq. ONE bigserial allocates
-- ids cluster-wide (the SSE event id + replay cursor). Deliberately NOT reset by
-- wipe_all (TRUNCATE without RESTART IDENTITY), so the cursor survives a reset.
CREATE TABLE IF NOT EXISTS event_log (
    seq        bigserial PRIMARY KEY,
    topic      text      NOT NULL,
    name       text      NOT NULL,
    data       text      NOT NULL,
    created_at bigint    NOT NULL
);
CREATE INDEX IF NOT EXISTS event_log_topic_seq ON event_log (topic, seq);

-- Cross-node subscription-fire dedupe: one node fires each (subscription, event)
-- exactly once cluster-wide (INSERT ... ON CONFLICT DO NOTHING wins the claim).
CREATE TABLE IF NOT EXISTS subscription_fires (
    sub_id   text   NOT NULL,
    ev_seq   bigint NOT NULL,
    fired_at bigint NOT NULL,
    PRIMARY KEY (sub_id, ev_seq)
);
