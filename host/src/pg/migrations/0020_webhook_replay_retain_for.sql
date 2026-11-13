-- A relative retention (github: 72 h) runs from acceptance, so the claim records the span and the accept restamps retain_until.
ALTER TABLE webhook_replay ADD COLUMN retain_for bigint;
