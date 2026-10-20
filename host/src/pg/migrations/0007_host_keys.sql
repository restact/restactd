-- Host-wide secrets shared by every node (ADR-0071 A4): the page-token AEAD key.
-- Written only by the server at boot (INSERT .. ON CONFLICT DO NOTHING, then SELECT);
-- deliberately outside wipe_all's TRUNCATE list.
CREATE TABLE host_keys (
    name       text PRIMARY KEY,
    key        bytea NOT NULL CHECK (octet_length(key) = 32),
    created_at timestamptz NOT NULL DEFAULT now()
);
