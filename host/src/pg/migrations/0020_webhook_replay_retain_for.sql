-- A relative retention (github: 72 h) runs from acceptance: the claim records the span and the accept restamps retain_until.
-- A row written before the column keeps its absolute retain_until, since NULL means no restamp.
ALTER TABLE webhook_replay ADD COLUMN retain_for bigint;
