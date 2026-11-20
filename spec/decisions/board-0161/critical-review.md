# ADR-0161 coordinator critical review (2026-11-10, session 53c705eb)

Amend ADR-0161 and 975-plan.md for F1-F4 and F7-F10 (no standard change needed). F5 and F6 wait on Chris.

- F1 (high): the replay-guard cap (`RESTACT_WEBHOOK_REPLAY_MAX`, D21) is global. Deployers know their own
  secret, so one owner can mint unlimited validly signed deliveries (github scheme: 72 h retention each),
  fill the guard, and every route on the host answers `503 guard-full` for up to 72 h.
  Fix: a per-owner (webhook-account) sub-cap, default a quarter of the global, like the per-principal wasm cap;
  `Full` refuses only that owner. PG needs the owner in the row plus an index to count it.
- F2 (high): the key resolves per delivery with no cache. The "a file read is cheap" reasoning covers only
  the file backend. `secrets_openbao.rs` is a blocking ureq call (timeout 15 s) on an anonymously triggerable path.
  Fix: run header parse, scheme syntax and timestamp freshness before resolving; add a short-TTL (about 30 s)
  resolved-key cache for OpenBao held in `SecretValue`, or a per-route resolve limiter; count `rate-limited`.
- F3 (medium): github has no timestamp, so replay protection lasts only the 72 h retention. After that a
  captured delivery replays indefinitely. Add to Residual risk and the docs (verbs dedupe on the payload's own id;
  prefer timestamped schemes); consider making github retention configurable.
- F4 (medium): `checkpoint_plan` (store.rs) copies a fixed list (STORE_ARTIFACTS + state + blobs).
  `webhook-replay/` must join it. Document that restoring an older checkpoint or PG backup forgets later
  identities (a replay window).
- F7 (low): ten `-http-handler` worlds double the world set, and every future capability doubles it again. WIT
  freezes at the first public release. Keep the design; file a post-release issue for an import-set descriptor in
  discovery.
- F8 (low): D11 Location: emit the url crate's resolved serialization (path, query, fragment), not the verb's
  original string, so no non-WHATWG parser downstream reads it differently (backslashes etc.).
- F9 (low): the 12 MiB webhook body is buffered for anonymous senders before the MAC. Confirm it counts against
  the existing body-memory permits and the total body deadline, so N connections cannot hold N x 12 MiB.
- F10 (clock): on PostgreSQL the claim lapse, github retention and prune all use the database `now()`;
  timestamp-scheme retention = signed ts + 300 s + a 60 s skew margin; docs say nodes need NTP.
- F5 (Chris): D19 runs as anonymous, so owners must grant anonymous write, which every anonymous verb can then
  use. And `runs_as=owner` plus a later `verify=none` is a public owner-authority route behind only a warning.
- F6 (Chris): D2 staging env vars would ship in the public release if #975 is not finished at the flip.
