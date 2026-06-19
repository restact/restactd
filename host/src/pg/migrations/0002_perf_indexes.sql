-- ADR-0050 review follow-up: indexes for the hot/periodic queries that 0001 left as
-- sequential scans (review SEC-H4/P-H3, P-H4). Append-only migration (0001 is immutable
-- once applied). All IF NOT EXISTS so re-running is a no-op.

-- op_create's per-tenant in-flight bound: count(*) WHERE owner = $ AND NOT done.
-- A partial index on the live rows only, keyed by owner, keeps the count cheap and
-- per-tenant (0001's operations_owner leads with owner but includes settled rows).
CREATE INDEX IF NOT EXISTS operations_inflight ON operations (owner) WHERE NOT done;

-- Prune-loop predicates (the background job runs these every interval; 0001 indexed
-- none of them, so each DELETE was a full sequential scan).
CREATE INDEX IF NOT EXISTS idempotency_created      ON idempotency (created_at);
CREATE INDEX IF NOT EXISTS operations_done_created  ON operations (created_at) WHERE done;
-- subscription_fires is pruned by `WHERE ev_seq <= <event_log window>` (NOT by
-- fired_at — that column is only ever written), so the index must be on ev_seq; the
-- (sub_id, ev_seq) PK can't serve a range scan on ev_seq alone.
CREATE INDEX IF NOT EXISTS subscription_fires_evseq ON subscription_fires (ev_seq);
