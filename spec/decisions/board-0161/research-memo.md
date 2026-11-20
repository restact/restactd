# Research memo: ADR-0161 board (merged index, 2026-11-10)

Three researcher memos answer `research-questions.md`. Read the full memo for the evidence. This index gives each answer's headline, in the researchers' words where possible.

- **A, webhook senders:** `research-memo-A.md`
- **B, repo and toolchain:** `research-memo-B.md` (cited at origin/main a4f01255; main has moved since, and the memo checks that no answer changes)
- **C, clients, standards and performance:** `research-memo-C.md`

## Headlines

### A. Senders
- **A1 Retries.**
  - GitHub never retries automatically. Only admins can redeliver, and only for 3 days.
  - Stripe, Slack, Shopify, Standard Webhooks/Svix and EventBridge retry `409`, `501`, `503` and timeouts.
- **A2 Redelivery and re-signing.**
  - GitHub documents that `X-GitHub-Delivery` stays the same on redelivery, which contradicts draft line 994.
  - GitHub's signature covers the body alone, so a same-body redelivery carries the same MAC. The researcher infers this; it is not documented.
  - Stripe, Standard Webhooks and Svix sign each attempt with a new timestamp. Slack doesn't document whether it does.
- **A3 Volume.**
  - No sender documents a delivery rate.
  - Slack caps deliveries at 30,000 per workspace per app per hour.
  - A GH Archive sample from November 2024 is a lower bound with no CI events: up to 160 events per hour per repo (a 16 per minute peak) and 545 per hour per org (46 per minute).
  - Stripe's 3-day retry window doesn't conflict with the 300 s tolerance, because each attempt is re-signed.
- **A4 Third-party triggers.** GitHub's content-creation limit is 80 per minute and 500 per hour per account, including web UI actions. Anyone can install a public GitHub App.
- **A5 Payload caps.** Only GitHub documents a cap: 25 MB, above the 12 MiB default. Standard Webhooks recommends under 20 kB.
- **A6 Rotation.**
  - GitHub allows one secret at a time.
  - Stripe overlaps old and new secrets for up to 24 h.
  - Svix overlaps for 24 h by default, up to 7 days.
- **A7 Receiver practice.**
  - No library surveyed keeps replay state, and none adds slack to the 5-minute window.
  - Stripe's libraries accept future timestamps.
  - Hookdeck doesn't reject old timestamps.
- **A8 Testing tools.** Stripe CLI, GitHub, Svix CLI, Standard Webhooks signers and Shopify CLI are covered. Slack and EventBridge were not.
- **Adjacent facts.**
  - The pinned Standard Webhooks commit adds endpoint verification (WEV), which uses a derived key.
  - GitHub leaked webhook secrets in an `X-Github-Encoded-Secret` header from 2025-09 to 2026-01.
  - GitHub documents no minimum secret length, so a short secret fails the draft's 16-byte key floor.

### B. Repo and toolchain
- **B1 Non-problem+json answers.** A `/v1` request over the body limit now gets a problem+json `payload-too-large` 413. Still not problem+json:
  - axum's Path 400;
  - hyper's bodiless 400, 414 and 431;
  - rmcp's plain errors on `/mcp`;
  - the MCP facet's JSON-RPC 400;
  - the embedder routes' panic 500s.
- **B2 Release builds.** No CI leg sets either switch, and no profile touches `debug-assertions`. T26's gate is exercised only by T26's own test.
- **B3 WIT tooling.**
  - Imports the code never calls are dropped from the component (wit-component source, plus an experiment).
  - The `generate!` macro accepts an undeclared inline world with `generate_all` or `with`.
  - restact-sdk's `build.rs` cannot do this, because it picks from fixed worlds.
- **B4 Isolation window.**
  - Nothing crosses to the worker to pin the record, not even a code sha. The worker snapshots every deployment after it spawns.
  - The compile and the commit both run outside the epoch limit and inside the 30 s kill.
  - From claim to the end of commit takes at most about T_req + W + ε, roughly **90 s + ε at defaults**, while D21's lapse is 90 s.
- **B5 Reaction billing.**
  - Registrant billing follows execution identity.
  - There is precedent for billing the trigger: the original ADR-0035 billed the caller, superseded three days later, and ADR-0044 still bills the caller under owner authority.
- **B6 sqlx 0.9.0.**
  - It refuses an applied version the binary lacks.
  - It silently applies a lower-numbered migration added later.
  - 0015 is claimed by two open PRs (#1255 and #1307). **0018 is the first free number.**
- **B7 Disconnects.**
  - An HTTP/1.1 FIN drops the handler future, but the `spawn_blocking` task runs on and commits. Pipelined bytes defeat the detection.
  - HTTP/2 isn't compiled in.
  - The request timeout also drops the future.
  - This is the Idempotency-Key bug, filed as restactd#1306 and being fixed on main.
- **B8 Same-uid access.**
  - A same-uid child can read both the parent's environ and a 0600 file. This was tested on odyssey and in an unprivileged container.
  - `PR_SET_DUMPABLE` blocks only the environ read.
  - The comparable sandboxes separate by uid, chroot, namespaces and seccomp.

### C. Clients and performance
- **C1 What reaches the model.**
  - In the code read (Claude Code 2.1.322, Codex, VS Code), result `_meta` never reaches the model.
  - With `structuredContent` present, Claude Code, Codex and VS Code drop the `content` text. Cursor keeps only `content`.
  - `content` without `structuredContent` is the only shape all five pass on.
  - On `isError`, Claude Code also drops `structuredContent`.
- **C2 Handler return shapes.**
  - No platform teaches returning a plain `{status, headers, body}`.
  - AWS and Netlify-compat teach `statusCode` with a string body. Netlify, Vercel and Cloudflare teach `new Response(body, {status})`.
  - A wrong key silently gives 200 on AWS payload 2.0 and in Fetch's `Response` init.
- **C3 `Location` bytes.**
  - url 2.5.8 changes form-1 bytes in exactly two ways: it removes dot segments, and it turns `'` into `%27` in the query.
  - **Open redirect:** `/..//evil.example` passes the draft's text rules and serializes to `//evil.example`. The T4a code review found the same thing independently. The facilitator's fix-the-fact list has the correction (`facilitator-facts.md`).
- **C4 HMAC.**
  - On odyssey (SHA-NI), at 12 MiB, ring runs at about 2.30 GB/s and hmac+sha2 at about 2.35 GB/s. Verify adds about 0.43 µs per call.
  - discovery and pathfinder lack SHA-NI: ring is estimated at about 0.4 GB/s, and sha2 at about 0.35 GB/s.
- **C5 `fdatasync`.**
  - Measured on odyssey's btrfs on NVMe: p50 1.2 ms, p99 1.6 to 2.3 ms, about 800 syncs/s.
  - Published figures: gp3 "single-digit ms" and about 0.3 to 1 ms; Longhorn p99 2.3 ms.
