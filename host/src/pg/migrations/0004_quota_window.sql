-- Windowed quota (ADR-0057): with RESTACT_QUOTA_WINDOW_SECS set, a tenant's
-- fuel/calls tally expires once now() - window_start exceeds the window. The
-- rollover is lazy — folded into the usage SELECT and the debit upsert, no
-- sweeper — and judged by the DB clock so all nodes agree. Lifetime
-- deployments (no window configured) never consult the column.
ALTER TABLE quota_usage
    ADD COLUMN IF NOT EXISTS window_start timestamptz NOT NULL DEFAULT now();
