-- A failed operation's typed failure, shown only to a reader who may replace the code (ADR-0214).
ALTER TABLE operations ADD COLUMN failure jsonb;
