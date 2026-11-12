# Research questions: ADR-0161 board (Phase 2, 2026-11-10)

Consolidated from the six Phase-1 positions. Askers in brackets. Three researcher dispatches: A (webhook senders, web), B (repo and toolchain), C (clients, standards, performance; web).

## A. Webhook senders (web)
- **A1. Retries.** For GitHub, Stripe, Slack, Shopify and Standard Webhooks (Svix):
  - which responses trigger an automatic retry: 4xx (`409` specifically), 5xx (`501`, `503`), or a timeout;
  - the schedule and the total window;
  - whether GitHub's redelivery is manual only.
  [ai 2, architect 1, dx 1, engineer R4, restact 2, security 2]
- **A2. Redelivery and re-signing.**
  - Is a GitHub redelivery, manual or automatic, byte-identical: the same body and the same `X-Hub-Signature-256`?
  - Do Stripe, Slack and Standard Webhooks retries re-sign with a new timestamp?

  [engineer R4, security 2]
- **A3. Volume.**
  - Documented or observed peak delivery rates: GitHub for a busy public repo or a large org (per minute or hour, sustained over 72 h), and bursts during bulk operations; Stripe; Slack.
  - Stripe's retry window set against a 300 s timestamp tolerance.

  [ai 2, architect 1, security 3]
- **A4. Third-party triggers.** On those providers, which delivery-triggering events can a party with no privileges on the receiving account cause (for example, opening an issue or commenting on a public repo), and at what documented rate limits? [ai 3]
- **A5. Payload caps.** The maximum delivery body for GitHub, Stripe, Slack, Shopify and Standard Webhooks, set against a 12 MiB default. [dx 3, engineer R5]
- **A6. Secret rotation.** Does each sender support overlapping secrets during a rotation (Stripe's multiple `v1`, Standard Webhooks' space-separated signatures, GitHub's single secret)? What is each one's documented rotation procedure? [dx 2]
- **A7. Receiver practice.**
  - Do the Standard Webhooks reference libraries, Svix and Hookdeck keep replay identities across a restart?
  - Do they add a skew margin beyond the 5-minute tolerance?
  - Do gateways (Svix, Hookdeck, EventBridge API destinations, Stripe's dashboard) show the receiving owner recent verification failures, what do they reveal, and to whom?

  [restact 4, dx 4]
- **A8. Local-testing conventions.** Stripe CLI `listen`/`trigger`, GitHub "Redeliver", the Svix CLI, the Standard Webhooks reference signers. [dx 5]

## B. Repo and toolchain (repo first; web only for crate behaviour)
- **B1. Body-limit rejection.** With the pinned axum, what does a `Bytes` extractor rejected by `DefaultBodyLimit` answer on `/v1` (status and content type)? Which other host paths answer an error that is not `application/problem+json`? [ai 5]
- **B2. Release builds.** Does any CI leg, script, Makefile target or Dockerfile build restactd without `debug_assertions` and then set `RESTACT_VERB_HTTP_HANDLERS` or `RESTACT_WEBHOOK_VERIFICATION`? Does any profile override `debug-assertions`? [architect 2]
- **B3. WIT tooling.** At the pinned versions (wit-bindgen 0.63, cargo-component, wit-component, and `restact-sdk`'s `build.rs` `generate_to_out_dir`):
  - Is a world's imported interface dropped when the core module never calls it?
  - Can a guest generate against a world that `include`s a published base world plus `import request; import response;` without that world being declared in the package?

  [architect 3, restact 1]
- **B4. Isolation window.** Under `RESTACT_ISOLATION=process`:
  - How wide is the window between the parent's record resolution and the worker's?
  - Does anything pin the record, beyond the code sha?
  - Is a cold component compile in the worker, and the Fs or PostgreSQL commit, inside or outside the epoch wall-time limit?
  - What is the maximum time between a claim and the end of the commit, counting the permit wait and the worker's 30 s kill timer?

  [architect 4, security 4]
- **B5. Reaction billing.** How do ADR-0035, ADR-0039 and ADR-0045 justify registrant billing for hooks and subscriptions triggered by another principal's write? Is there a precedent for billing a reaction to the triggering account? [architect 5]
- **B6. sqlx migrations.** For the sqlx in `Cargo.lock`:
  - Does `Migrator::run` refuse a database holding an applied version absent from the binary?
  - Does it apply a lower-numbered migration added after a higher one was applied?
  - What is the next free number on origin/main?

  [engineer R1]
- **B7. Drop on disconnect.** With the pinned hyper and axum:
  - Does an HTTP/1.1 client disconnect drop the handler future while it awaits a `spawn_blocking` join?
  - Does an HTTP/2 `RST_STREAM` drop it?
  - Does the request timeout?

  [security 1]
- **B8. Same-uid secrets.** In the reference container image (non-root, default Docker seccomp), can a same-uid child read the parent's `/proc/<ppid>/environ` and a `0600` token file? What privilege separation do comparable re-exec sandboxes use? [security 5]

## C. Clients, standards and performance (web)
- **C1. What reaches the model.** In current Claude Code, Claude Desktop, Cursor, Codex CLI and VS Code Copilot agent mode, which parts of a `CallToolResult` reach the model: `content`, `structuredContent` or `_meta`? When both `content` and `structuredContent` are present, which one does it see? [ai 1]
- **C2. Handler return shapes.** Which shapes do AWS Lambda proxy integration, Netlify Functions, Vercel Functions and Cloudflare Workers teach: `statusCode` or `status`, a string body or an object body? [ai 4]
- **C3. WHATWG `Location` bytes.** For values matching the draft's form-1 `Location` grammar, exactly which bytes does the `url` crate 2.x serialization change, against base `https://origin.invalid`? For example `'` in the query, `%2e` and `%2E` segments, and the case of percent-encodings. [restact 3]
- **C4. HMAC throughput.** Single-core HMAC-SHA256 throughput for `ring` 0.17 and for RustCrypto `hmac` 0.13 with `sha2` 0.11, at 1 KiB and 12 MiB, on 4c/8t x86-64. Measuring on odyssey is acceptable if you label it. [engineer R2]
- **C5. Small-append `fdatasync` latency.** Typical p50 and p99 on local NVMe ext4 and btrfs, on EBS gp3, on a PD-balanced class, and on Longhorn. [engineer R3]
