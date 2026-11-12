# Research memo A: webhook senders (ADR-0161 board, Phase 2)

Researcher (non-voting), 2026-11-10. This memo answers section A (A1 to A8) of `research-questions.md`.

**Method.** Vendor documentation was fetched on 2026-11-10. Where a page shows a version, it is given. Sender and
library behaviour was read from source at pinned commits:

- Standard Webhooks at `ab6844147ce9cdb0d2dbf2e60d1ea85001fd2554`, the commit the draft pins (2026-10-30).
- `svix/svix-webhooks` at `03e3488f` (2026-11-02).
- `stripe-python` at `0291a9a4` (2026-11-09).
- `stripe-node` at `308c948c` (2026-10-19).

Delivery volume was estimated by counting GH Archive public-event files.

**Labels.**
- "Not documented" means the vendor pages read for this memo do not state it.
- "Inference" marks reasoning that is not a quoted fact.
- "Vendor" marks a vendor describing its own product.
- "Community" marks a non-staff forum post.

Draft line numbers refer to
`/home/chris/code/restact-specs-wt/975-http-verbs/draft-byrd-restact-http-verbs-00.md`.

## Quick reference

| Sender | Success | Timeout | Automatic retry on 409 / 501 / 503 / timeout | Schedule and window | Retries re-signed with a new timestamp | Body cap | Overlapping secrets |
|---|---|---|---|---|---|---|---|
| GitHub | 2XX within 10 s | 10 s | None for any outcome | No automatic retries. Manual redelivery for 3 days. | No timestamp is signed. `X-GitHub-Delivery` is unchanged on redelivery. | 25 MB | No, one secret |
| Stripe | 2xx; 3xx counts as failure | Not documented | Yes, for all four | Exponential backoff for up to 3 days (live), 3 times over a few hours (sandbox). Exact schedule not documented. | Yes | Not documented | Yes. Up to 24 h, one `v1` per secret. |
| Slack | 2xx within 3 s | 3 s | Yes, unless the response carries `x-slack-no-retry: 1` | About immediately, then +1 min, then +5 min. Opt-in Delayed Events adds hourly retries for 24 h. | Not documented | Not documented | Not documented |
| Shopify | 2xx | 5 s | Yes, any non-2xx | 8 retries over 4 h | No timestamp is signed | Not documented | Yes, sender-side (see A6) |
| Standard Webhooks (spec) | 2xx | 15 to 30 s recommended | 429, 502, 504: throttle. 410: disable. Anything else: failure, then retry. | Example schedule: 10 attempts over 75 h 35 min | Yes. The attempt timestamp is renewed; the id stays fixed. | None. Under 20 kB recommended. | Yes, a space-delimited list |
| Svix (OSS server) | 2xx | 30 s | Yes. A timeout or 429 adds at least 60 s. | 0, 5 s, 5 min, 30 min, 2 h, 5 h, 10 h, 10 h (27 h 35 min), ±20% jitter | Yes | Not found | Yes. Grace period of 24 h by default, up to 7 days. |

---

## A1. Retries

> For GitHub, Stripe, Slack, Shopify and Standard Webhooks (Svix): which responses trigger an automatic retry: 4xx
> (`409` specifically), 5xx (`501`, `503`), or a timeout; the schedule and the total window; whether GitHub's
> redelivery is manual only.

**Direct answer.**
- GitHub never retries automatically, whatever the response, and redelivery is manual only. The receiver's owner can
  script it through the REST API.
- Stripe, Slack, Shopify and Standard Webhooks/Svix treat every non-2xx response as a failure and retry it, and
  treat a timeout the same way. That covers `409`, `501` and `503`.
- None of these senders documents a status-specific rule for `409` or `501`.
- Standard Webhooks singles out `410` (disable the endpoint) and `429`/`502`/`504` (throttle).
- Svix's code singles out `429` and timeouts, which add a delay of at least 60 s.

**Evidence.**

- **GitHub.**
  - "GitHub does not automatically redeliver failed deliveries."
    (https://docs.github.com/en/webhooks/testing-and-troubleshooting-webhooks/redelivering-webhooks)
  - Redelivery covers "deliveries that occurred in the past 3 days". On the same page, only these people may
    redeliver:
    - repository admins, for repository webhooks;
    - organization owners, for organization webhooks;
    - the app owner and designated app managers, for GitHub App webhooks;
    - the sponsored account's owner, for Sponsors webhooks.
  - The handling-failed-deliveries guide says failures are handled manually or by code the owner writes against the
    API (https://docs.github.com/en/webhooks/using-webhooks/handling-failed-webhook-deliveries).
    - The REST call is `POST /repos/{owner}/{repo}/hooks/{hook_id}/deliveries/{delivery_id}/attempts` and answers
      `202`. Delivery objects carry a `redelivery` boolean. (https://docs.github.com/en/rest/repos/webhooks, API
      version 2026-03-10)
  - "Your server should respond with a 2XX response within 10 seconds"
    (https://docs.github.com/en/webhooks/using-webhooks/best-practices-for-using-webhooks).
  - The troubleshooting page treats a 4xx or 5xx as an invalid HTTP response and a response over 10 s as a timeout.
    It also says "GitHub may temporarily throttle the rate of deliveries to your account", and the delivery object
    exposes this as `throttled_at`.
    (https://docs.github.com/en/webhooks/testing-and-troubleshooting-webhooks/troubleshooting-webhooks; the
    throttling sentence is also quoted by Mergify,
    https://mergify.com/blog/what-github-webhook-latency-actually-looks-like, 2026-04-29)
  - The REST list filter `status=success` "returns deliveries with a status_code in the 200-399 range", so GitHub's
    own filter files 3xx under success. (https://docs.github.com/en/rest/repos/webhooks)
- **Stripe.**
  - "Stripe attempts to deliver events to your destination for up to three days with an exponential back off in live
    mode … We retry event deliveries created in a sandbox three times over the course of a few hours."
    (https://docs.stripe.com/webhooks; the page's code samples carry `Stripe-Version: 2026-10-28.preview`)
  - The page's failure table lists all of these as failures:
    - unable to connect;
    - any `3xx` ("We consider redirect responses to webhook requests as failures");
    - any `4xx`, explicitly including 400, 401, 403, 404 and 405;
    - any `5xx`;
    - a TLS error;
    - a timeout.
  - No status is exempt from retry.
  - The exact intervals are not documented. The Dashboard shows "the time of pending future deliveries".
  - The timeout value is not documented.
  - Retries stop if the destination is disabled or deleted. A manual "Resend" does not cancel automatic retries,
    "even if it results in a 2xx".
- **Slack.**
  - A delivery fails when Slack gets no "HTTP 2xx within three seconds". It also fails on a non-2xx response, on
    more than 2 redirects, or on a TLS failure. (https://docs.slack.dev/apis/events-api/)
  - Up to 3 retries follow: the first "nearly immediately", the second "after 1 minute", the third "after 5
    minutes".
  - "Delayed Events", which is opt-in, adds "hourly retries for 24 hours". Without it, Slack does not deliver events
    more than two hours late.
  - Headers `x-slack-retry-num` and `x-slack-retry-reason` mark retries. A non-2xx response carrying
    `x-slack-no-retry: 1` stops retries for that event. (same page)
- **Shopify.**
  - Shopify expects a 2xx within 5 seconds, and anything else is a failure. It retries 8 times over 4 hours.
    (https://shopify.dev/docs/apps/build/webhooks/troubleshooting-webhooks)
  - A subscription created through the Admin API is deleted after 8 consecutive failures.
    (https://shopify.dev/docs/apps/build/webhooks/verify-deliveries)
  - Per-status rules: not documented.
- **Standard Webhooks spec v1.0.0 (pinned commit).**
  - Only `2xx` is success; "404 and 500", timeouts and connection resets are failures.
    (https://github.com/standard-webhooks/standard-webhooks/blob/ab6844147ce9cdb0d2dbf2e60d1ea85001fd2554/spec/standard-webhooks.md)
  - The suggested handling:
    - `410`: "disable the webhook endpoint";
    - `429`: "throttle";
    - `502`/`504`: "throttle";
    - "The rest of the status codes should be treated as a failure";
    - "some responses may also include a `retry-after` header (e.g. `503 Service Unavailable`)", which the sender
      should take into consideration.
  - Recommended timeout: "between 15 and 30s".
  - The example schedule is: immediately, 5 s, 5 min, 30 min, 2 h, 5 h, 10 h, 14 h, 20 h and 24 h. That ends at
    75:35:05 after the first attempt.
- **Svix.**
  - Vendor doc, schedule: "Immediately, 5 seconds, 5 minutes, 30 minutes, 2 hours, 5 hours, 10 hours, 10 hours".
    (https://docs.svix.com/retries)
  - Success is a 2xx "within … 30s". "Any other status code, including 3xx redirects are treated as failures."
  - A response header `webhook-delivery: abort-message` stops retries.
  - An endpoint is disabled after all attempts fail for 5 days.
  - The OSS server matches the doc:
    - `retry_schedule = [5,300,1800,7200,18000,36000,36000]` and `worker_request_timeout = 30`
      (`server/svix-server/config.default.toml:63,110` at `03e3488f`). That sums to 99,305 s, or 27 h 35 min.
    - `JITTER_DELTA = 0.2` (`worker.rs:54`).
    - A timeout or `429` gets at least `OVERLOAD_PENALTY_SECS = 60` (`worker.rs:55,520-522`).
    - `Retry-After` is clamped to `[base, 2×base]` (`worker.rs:510-511`).
    - Success is `res.status().is_success()` (`worker.rs:383`).
    - No `410`, `502` or `504` special case was found in `worker.rs`.
    - Source: https://github.com/svix/svix-webhooks/blob/03e3488f/server/svix-server/src/worker.rs
- **Related (not asked): EventBridge API destinations.** EventBridge retries `401`, `407`, `409`, `429` and `5xx`. It
  has a 5 s timeout and retries for up to 24 h or 185 attempts.
  (https://docs.aws.amazon.com/eventbridge/latest/userguide/eb-api-destinations.html)

**Confidence.**
- High for GitHub, Stripe's failure classes, Slack and Standard Webhooks.
- Medium for Shopify (the exact schedule within the 4 h is not documented).
- Stripe's schedule and timeout are not documented.

---

## A2. Redelivery and re-signing

> Is a GitHub redelivery, manual or automatic, byte-identical: the same body and the same `X-Hub-Signature-256`? Do
> Stripe, Slack and Standard Webhooks retries re-sign with a new timestamp?

**Direct answer.**
- **GitHub.**
  - Documented: the delivery GUID (`X-GitHub-Delivery`) is the same on redelivery.
  - Not documented: whether the body bytes and `X-Hub-Signature-256` are identical.
  - If the body and secret are unchanged, the signature must be identical, because the signature is an HMAC over the
    body alone (inference).
  - "Automatic" redelivery does not exist on GitHub's side. A script calling the REST endpoint is a manual
    redelivery made by code.
- **Stripe:** yes, documented.
- **Standard Webhooks:** yes, in both the spec and Svix's code.
- **Slack:** not documented.

**Evidence.**

- **GitHub.**
  - "If you request a redelivery, the `X-GitHub-Delivery` header will be the same as in the original delivery."
    (https://docs.github.com/en/webhooks/using-webhooks/best-practices-for-using-webhooks)
  - The redelivery page says nothing about payload, headers or signature
    (https://docs.github.com/en/webhooks/testing-and-troubleshooting-webhooks/redelivering-webhooks).
  - The signature "is generated using your webhook's secret token and the payload contents". No timestamp is
    involved. The page publishes a test vector:
    - secret `It's a Secret to Everybody`;
    - payload `Hello, World!`;
    - expected `sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17`.
    - Source: https://docs.github.com/en/webhooks/using-webhooks/validating-webhook-deliveries
  - Community, not staff (an accepted answer, 2025-12-19): the signature uses "the secret that is configured at the
    time the webhook delivery is sent". If that is accurate, a redelivery after a secret change carries a different
    signature. It cites no GitHub source. (https://github.com/orgs/community/discussions/182286)
  - The draft says the opposite of GitHub's docs. Line 994 reads: "GitHub's delivery identifier is not signed and
    changes on redelivery".
- **Stripe.** "Stripe generates the timestamp and signature each time we send an event to your endpoint. If Stripe
  retries an event … then we generate a new signature and timestamp for the new delivery attempt."
  (https://docs.stripe.com/webhooks)
- **Standard Webhooks.**
  - The spec: "Every time an attempt is retried the timestamp of the attempt is updated." The unique identifier
    "remains the same no matter how many times a webhook that has failed is retried."
    (https://github.com/standard-webhooks/standard-webhooks/blob/ab6844147ce9cdb0d2dbf2e60d1ea85001fd2554/spec/standard-webhooks.md)
  - Svix's code does the same. Each dispatch sets `attempt_created_at = Utc::now()` and signs
    `format!("{msg_id}.{timestamp}.{body}")` with that timestamp. (`worker.rs:175-182, 300-314` at `03e3488f`)
- **Slack.**
  - Retry signing is not documented (https://docs.slack.dev/apis/events-api/;
    https://docs.slack.dev/authentication/verifying-requests-from-slack/).
  - Inference, from two facts:
    - Slack's own Python SDK rejects `abs(now - timestamp) > 60 * 5` (`slack_sdk/signature/__init__.py`,
      https://github.com/slackapi/python-slack-sdk).
    - Delayed Events retries run hourly for 24 h.

    So SDK users could accept late retries only if each retry carried a fresh timestamp. This was not tested.
- **Shopify (not asked).** The signed content is the body only (`X-Shopify-Hmac-Sha256`), with no timestamp
  (https://shopify.dev/docs/apps/build/webhooks/verify-deliveries). Same body plus same secret gives the same HMAC
  (inference).
- **Bearing on the draft's line 876.** That line says "A sender that retries signs again with a new timestamp". This
  matches Stripe and Standard Webhooks/Svix. It does not apply to GitHub (no timestamp, no automatic retries). It is
  undocumented for Slack.

**Confidence.**
- High for Stripe, Standard Webhooks and the GitHub GUID.
- Medium for GitHub byte-identity (it is an inference from the HMAC definition, with no vendor statement).
- Low for Slack.

---

## A3. Volume

> Documented or observed peak delivery rates: GitHub for a busy public repo or a large org (per minute or hour,
> sustained over 72 h), and bursts during bulk operations; Stripe; Slack. Stripe's retry window set against a 300 s
> timestamp tolerance.

**Direct answer.**
- **GitHub.**
  - It documents no delivery rate. It documents throttling and some per-operation suppression limits.
  - Observed lower bound from GH Archive (November 2024): the busiest repositories produced about 90 to 160 public
    events per hour, peaking at 8 to 16 per minute. The busiest organisation produced 364 to 545 per hour, peaking at
    26 to 46 per minute.
  - That excludes CI events, which GH Archive does not carry.
  - One multi-tenant GitHub App (Mergify) reports about 11 events per second across its installations.
- **Stripe:** no documented rate. It documents month-start spikes.
- **Slack:** a documented ceiling of 30,000 deliveries per workspace per app per hour.
- **Stripe's 3-day retry window against 300 s.** The two do not interact. Each attempt is freshly timestamped and
  signed, so the 300 s tolerance bounds one attempt's age, not the event's.

**Evidence.**

- **GitHub, documented.**
  - No rate figure appears in the webhook docs.
    (https://docs.github.com/en/webhooks/webhook-events-and-payloads)
  - Push events: "Events will not be created if more than 5000 branches are pushed at once." and "Events will not be
    created for tags when more than three tags are pushed at once." (same page)
  - Create/delete events: they "will not occur when more than three tags are created [deleted] at once." (same page)
  - Throttling: "GitHub may temporarily throttle the rate of deliveries to your account" (`throttled_at`; see A1).
- **GitHub, observed (independent data, method described here).**
  - **Method.** GH Archive hourly files were counted by `repo.name` and by owner, with per-minute buckets on
    `created_at`. The hours were 2024-11-05 15:00, 2024-11-06 14:00 and 2024-11-07 17:00 UTC
    (https://data.gharchive.org/).
  - **Why 2024.** 2026 files hold about 3,529 events per hour, against 263,620 in a November 2024 hour. GitHub changed
    its Events API in 2025 (https://github.blog/changelog/2025-08-08-upcoming-changes-to-github-events-api-payloads/).
    Google's OSS blog estimates GH Archive "may be missing at least half of events" since then
    (https://opensource.googleblog.com/2026/09/how-much-should-you-trust-your-oss-data.html).
  - **Repositories, per hour (peak per minute in brackets):**
    - `llvm/llvm-project`: 99 to 160 (8 to 10);
    - `kubernetes/kubernetes`: 93 to 115 (8 to 9);
    - `pytorch/pytorch`: 53 to 142 (11 to 16);
    - `NixOS/nixpkgs`: 67 to 128 (6 to 7);
    - `microsoft/vscode`: 27 to 51 (3 to 7).
  - **Organisations, per hour (peak per minute):**
    - `microsoft`: 364 to 545 (26 to 46);
    - `elastic`: 257 to 436 (12 to 17);
    - `apache`: 268 to 397 (11 to 17);
    - `Azure`: 70 to 248 (5 to 14).
  - **Single bot or spam owners** reached 4,354 public events per hour (2024-11-05 15:00).
  - **All of GitHub:** 2,969 to 5,397 public events per minute in the 2024-11-07 17:00 hour.
  - **Caveats.**
    - These are public Events API events: issues, comments, PRs, reviews, pushes, stars, create/delete.
    - They exclude `check_run`, `check_suite`, `workflow_run`, `workflow_job`, `status` and `deployment`. Those are
      the CI events that dominate many webhook subscriptions.
    - Each is a single hour, not a sustained 72 h.
  - **72 h arithmetic (inference, not observation):**
    - 160/h for 72 h is 11,520 public events for the busiest repository;
    - 545/h for 72 h is 39,240 for the busiest organisation.
- **GitHub, multi-tenant App (vendor blog about its own App, 2026-04-29).**
  - Mergify's SLO tile shows "11 events per second". At that rate 72 h is about 2.85 million deliveries
    (arithmetic).
  - GitHub-to-receipt latency was p50 28.44 s and p95 37.15 s.
  - During an incident on 2026-04-27, `check_run` p95 rose "close to 40 minutes" for stretches.
  - Source: https://mergify.com/blog/what-github-webhook-latency-actually-looks-like
- **Bulk-operation bursts on GitHub.** Documented caps bound pushes (5,000 branches, 3 tags). No documented figure
  was found for other bulk operations, such as bulk issue edits, label changes or org-wide repo changes. For a
  `workflow_job` subscriber, each job emits queued, in-progress and completed events (inference). Not researched
  further.
- **Stripe.**
  - "Any large spike in webhook deliveries (for example, during the beginning of the month when all subscriptions
    renew) might overwhelm your endpoint hosts." (https://docs.stripe.com/webhooks)
  - Up to 16 event destinations per account (same page).
  - API rate limits are 100 operations per second in live mode and 25 in sandbox
    (https://docs.stripe.com/rate-limits). Events also arise from Stripe-internal activity such as renewals and
    payouts, so the API limit does not bound delivery rate (inference).
  - No delivery-rate figure was found.
- **Slack.**
  - "Event deliveries currently max out at 30,000 per workspace/team per app per 60 minutes". That averages 8.3 per
    second. Above it, the app receives `app_rate_limited` events every minute.
    (https://docs.slack.dev/apis/events-api/)
  - Apps under 1,000 events per hour are exempt from auto-disable (same page).
- **Stripe's retry window against 300 s.**
  - Retries run for up to 3 days in live mode, but every attempt gets a new `t` and signature
    (https://docs.stripe.com/webhooks). A day-3 retry therefore verifies under a 300 s tolerance if transit and clock
    skew are small.
  - Stripe's libraries check only that a timestamp is not too old. They do not reject future timestamps:
    - Python: `if tolerance and timestamp < time.time() - tolerance` (`stripe/_webhook.py:197` at `0291a9a4`);
    - Node: `timestampAge > tolerance` (`src/Webhooks.ts:494-499` at `308c948c`);
    - both default to 300.
  - Under the draft, each Stripe retry has a new MAC and so a new identity. A retry of an event already accepted at
    an earlier attempt (for example, after the verb's 2xx was lost in transit) runs again. The draft states this at
    line 876 ("anti-replay, not deduplication").

**Confidence.**
- High for the documented items.
- Medium for the GH Archive figures as a lower bound. They are low as a measure of webhook load, because CI events
  are excluded and only single hours were sampled.

---

## A4. Third-party triggers

> On those providers, which delivery-triggering events can a party with no privileges on the receiving account cause
> (for example, opening an issue or commenting on a public repo), and at what documented rate limits?

**Direct answer.**
- **GitHub.**
  - On a public repository with default settings, any signed-in account can cause these deliveries:
    - `issues` and `issue_comment` (open, comment, edit or close its own);
    - `pull_request`, from a fork. Every push to the fork's head branch is a `synchronize`.
    - `pull_request_review` and `pull_request_review_comment`;
    - `watch`/`star` and `fork`;
    - `discussion` and `discussion_comment`, if Discussions is on.
  - `gollum` (wiki) is restricted to collaborators by default.
  - Fork workflow runs wait for approval for first-time contributors by default.
  - The documented ceiling is 80 content-generating requests per minute and 500 per hour per account, and it covers
    the web UI.
  - Anyone can install a public GitHub App, which opens the App's webhook to that installer's whole event stream.
- **Stripe.** Anyone holding the publishable key, which is public by design, can create payment and setup attempts.
  These generate `payment_intent.*`, `charge.failed`, `setup_intent.*` and `checkout.session.*` events. Cardholders
  can open disputes. Card testing is a documented abuse.
- **Slack.** Any workspace member, and Slack Connect external users in shared channels, generate events. The ceiling
  is 30,000 per workspace per app per hour.
- **Shopify.** Storefront shoppers create carts and checkouts.
- **Standard Webhooks** says nothing; it depends on the producer.

**Evidence.**

- **GitHub content-creation limits.** "no more than 80 content-generating requests per minute and no more than 500
  content-generating requests per hour". Also: "Content creation limits include actions taken on the GitHub web
  interface as well as via the REST API and GraphQL API". "Some endpoints have lower content creation limits."
  Secondary limits "may change without notice".
  (https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api)
- **GitHub owner controls (interaction limits).**
  - Interaction limits can restrict "commenting, opening issues, creating pull requests, reacting with emojis,
    editing existing comments, and editing titles".
  - The restriction can target accounts under 24 h old without prior contributions, non-contributors, or
    non-collaborators.
  - It lasts 24 hours, 3 days, 1 week, 1 month or 6 months.
  - Source:
    https://docs.github.com/en/communities/moderating-comments-and-conversations/limiting-interactions-in-your-repository
- **GitHub owner controls (wiki).** "Only repository collaborators can edit a public repository's wiki by default"
  (the setting "Restrict editing to collaborators only").
  (https://docs.github.com/en/communities/documenting-your-project-with-wikis/changing-access-permissions-for-wikis)
- **GitHub owner controls (fork workflows).** "By default, all first-time contributors require approval to run
  workflows."
  (https://docs.github.com/en/repositories/managing-your-repositorys-settings-and-features/enabling-features-for-your-repository/managing-github-actions-settings-for-a-repository)
- **Star and watch events** need only the "Metadata" read permission to subscribe
  (https://docs.github.com/en/webhooks/webhook-events-and-payloads).
- **Public GitHub Apps.** "If your GitHub App is public, any user on GitHub can install it"; a private App installs
  only on the owning account. (https://docs.github.com/en/enterprise-cloud@latest/apps/creating-github-apps/registering-a-github-app/making-a-github-app-public-or-private;
  read through a search summary, not fetched directly)
- **Arithmetic (inference).** One account at the documented 500 per hour, for 72 h, is 36,000 content-creating
  actions. Each yields one delivery to each subscribed hook. Multiple accounts multiply this. GitHub's account-creation
  limits were not researched.
- **Stripe.**
  - The card-testing page says testers "use scripts to test a large amount of card information at once"
    (https://docs.stripe.com/disputes/prevention/card-testing). Each attempt creates PaymentIntent, SetupIntent or
    Charge objects, and with them events (inference from the event catalogue).
  - Disputes come from the cardholder (`charge.dispute.created`; https://docs.stripe.com/webhooks lists disputes as
    an event source).
  - A Connect platform's "Connected accounts" destination receives events from resources owned by connected
    accounts (https://docs.stripe.com/webhooks, Connect section).
  - The per-account API limit is 100 operations per second in live mode (https://docs.stripe.com/rate-limits).
    Whether publishable-key requests share that budget is not documented in the pages read.
- **Slack.**
  - Members' messages, reactions and joins are the core event types (https://docs.slack.dev/apis/events-api/).
  - External users in Slack Connect channels generate events delivered to the app
    (https://docs.slack.dev/apis/slack-connect/).
  - The ceiling is 30,000 per workspace per app per hour (A3). Human posting rates are not documented in the pages
    read.
- **Shopify.**
  - `CARTS_CREATE` fires for carts created in the online store, not in custom storefronts. `CHECKOUTS_CREATE` fires
    whenever a checkout is created. Both need `read_orders`.
    (https://shopify.dev/docs/api/admin-graphql/latest/enums/WebhookSubscriptionTopic)
  - Shoppers need no account to create a cart (inference).
  - Storefront rate limits and bot protection were not researched.

**Confidence.**
- High for GitHub's limits and defaults.
- Medium for public-App installability (search summary of the docs) and for Stripe and Slack (event catalogues read
  at headline level).
- Low for Shopify rates.

---

## A5. Payload caps

> The maximum delivery body for GitHub, Stripe, Slack, Shopify and Standard Webhooks, set against a 12 MiB default.

**Direct answer.**
- GitHub caps payloads at 25 MB and drops larger events. That is above 12 MiB (12,582,912 bytes) whether MB means
  10^6 or 2^20.
- Stripe, Slack and Shopify document no cap.
- Standard Webhooks sets no limit and recommends under 20 kB.
- So, among these senders, only GitHub is documented to exceed 12 MiB. A draft server would answer `413` to GitHub
  deliveries between 12 MiB and 25 MB, as the draft notes at line 1032.

**Evidence.**

- **GitHub.** "Payloads are capped at 25 MB. If an event generates a larger payload, GitHub will not deliver a payload
  for that webhook event." (https://docs.github.com/en/webhooks/webhook-events-and-payloads)
- **Stripe.** Not documented (https://docs.stripe.com/webhooks).
- **Slack.**
  - Not documented (https://docs.slack.dev/apis/events-api/).
  - Bolt for JS 5.1.0 added a configurable receiver body limit. That is a framework-side limit
    (https://newreleases.io/project/github/slackapi/bolt-js/release/v5.1.0).
- **Shopify.**
  - Not documented.
  - Secondary claims of truncation via a `truncated_fields` array are unverified against vendor docs
    (https://hookdeck.com/webhooks/platforms/shopify-webhooks-features-and-best-practices-guide).
- **Standard Webhooks.** "there are no technical limitations to the size of webhook payloads, it's recommended to keep
  the size of payloads small, usually smaller than 20kb" (spec, pinned commit).
- **Svix (vendor).**
  - No send cap was found.
  - Svix Ingest, its receiving product, accepts up to 3 MB (https://www.svix.com/blog/changelog-01-2025/).
  - Billing counts 64 KiB chunks (https://www.svix.com/pricing/).
- **Gateways.**
  - EventBridge `PutEvents` entries are limited to 1 MB
    (https://docs.aws.amazon.com/eventbridge/latest/userguide/eb-saas-furls.html).
  - Hookdeck has a `PAYLOAD_TOO_LARGE` rejection cause. Its value was not found (https://hookdeck.com/docs/requests).

**Confidence.**
- High for GitHub and Standard Webhooks.
- The others are confirmed as undocumented in the pages read.

---

## A6. Secret rotation

> Does each sender support overlapping secrets during a rotation (Stripe's multiple `v1`, Standard Webhooks'
> space-separated signatures, GitHub's single secret)? What is each one's documented rotation procedure?

**Direct answer.**
- **GitHub:** no overlap. Its docs only say you can update the secret.
- **Stripe:** yes. "Roll secret" keeps the old secret active for up to 24 h, with one `v1` signature per active
  secret.
- **Standard Webhooks:** yes, by design (a space-delimited signature list).
- **Svix:** yes. The old secret stays valid for 24 h by default, configurable from 0 to 7 days.
- **Shopify:** a sender-side overlap. While a new client secret is unrevoked, Shopify signs with the older secret and
  the receiver is told to accept both. There is one signature header, not two signatures.
- **Slack:** "Regenerate" exists; overlap is not documented.

**Evidence.**

- **GitHub.**
  - The validating page describes one secret per webhook. The troubleshooting text says only that "you can update
    your webhook's secret." (https://docs.github.com/en/webhooks/using-webhooks/validating-webhook-deliveries)
  - An AWS page states: "GitHub doesn't support having two secrets at the same time"
    (https://docs.aws.amazon.com/eventbridge/latest/userguide/eb-saas-furls.html).
  - A community issue reports deliveries rejected in the gap between changing the secret and updating the receiver
    (https://github.com/agentculture/culture-rules/issues/24, community).
  - Recovery after the gap is manual redelivery within 3 days (A1). Whether that redelivery is signed with the new
    secret rests on the community claim in A2.
- **Stripe.**
  - "You can choose to immediately expire the current secret or delay its expiration for up to 24 hours … During
    this time, multiple secrets are active for the endpoint. Stripe generates one signature per secret until
    expiration." (https://docs.stripe.com/webhooks, "Roll endpoint signing secrets periodically")
  - The CLI's `listen` secret is separate from the Dashboard endpoint's secret
    (https://docs.stripe.com/events/manage-webhook-endpoints).
- **Standard Webhooks.**
  - "The signature header is a space delimited list of signatures … to support zero downtime secret rotation."
    (spec, pinned commit)
  - The reference libraries hold one key per `Webhook` instance and accept if any `v1` entry matches
    (`libraries/javascript/src/index.ts`, `libraries/python/standardwebhooks/webhooks.py`, `libraries/rust/src/lib.rs`,
    `libraries/go/webhook.go` at the pinned commit).
- **Svix (vendor).**
  - `EndpointSecretRotateIn.gracePeriodSeconds`: "How long the old secret will be valid for … between 0 (immediate
    expiry) and 7 days. The default is 24 hours." (Svix OpenAPI, `svix/svix-webhooks` at `03e3488f`)
  - Earlier announcements: https://www.svix.com/blog/svix-update-december-2021-part-1/ (24 h) and
    https://www.svix.com/blog/changelog-07-2026/ (expiry option).
  - Key format: `whsec_` plus base64, "Recommended size: 24" bytes (same schema).
- **Shopify.**
  - During rotation, webhooks are signed with the older unrevoked secret, and apps should verify against both
    (https://shopify.dev/docs/apps/build/authentication-authorization/client-secrets).
  - A new secret can take up to an hour to be used for webhooks
    (https://shopify.dev/docs/apps/build/webhooks/verify-deliveries).
  - Community report: deliveries were still signed with the revoked secret about 30 minutes after revocation
    (https://community.shopify.dev/t/webhooks-sending-still-signed-with-old-revoked-client-secret/36441).
- **Slack.** The signing secret can be regenerated in app settings. Overlap is not documented
  (https://docs.slack.dev/authentication/verifying-requests-from-slack/).
- **Receiver-side gateway.** EventBridge's inbound template notes that a secret update may take up to one hour to
  propagate (https://docs.aws.amazon.com/eventbridge/latest/userguide/eb-saas-furls.html).

**Confidence.**
- High for Stripe, Standard Webhooks and Svix.
- Medium for GitHub (absence of a feature, confirmed by AWS's statement) and Shopify (vendor doc plus a community
  report).
- Low for Slack.

---

## A7. Receiver practice

> Do the Standard Webhooks reference libraries, Svix and Hookdeck keep replay identities across a restart? Do they add
> a skew margin beyond the 5-minute tolerance? Do gateways (Svix, Hookdeck, EventBridge API destinations, Stripe's
> dashboard) show the receiving owner recent verification failures, what do they reveal, and to whom?

**Direct answer.**
- **Replay identities across a restart.** No surveyed receiver library keeps replay identities at all, so the
  restart question does not arise. The Standard Webhooks libraries, Svix's SDK (a wrapper over them), Stripe's
  libraries and Slack's SDK are all stateless. The spec leaves de-duplication to the receiver ("save the IDs in redis
  for 5 minutes").
- **Hookdeck.**
  - It does not reject an old `webhook-timestamp`.
  - It offers a best-effort, per-connection, time-windowed deduplication rule. It calls this rule "not a correctness
    guarantee".
  - Its persistence across restarts is not described.
- **Skew margin.** None adds one. The Standard Webhooks libraries and Slack's SDK use exactly 300 s in both
  directions. Stripe's libraries use 300 s in the past only and accept any future timestamp.
- **Visibility.**
  - Sender dashboards show the receiver's response to the sender-side account's privileged users. GitHub shows the
    full response; Svix shows up to 20,000 bytes of the body; Stripe shows at least the status code.
  - Hookdeck, a receiving gateway, records verification failures as rejected requests with cause
    `VERIFICATION_FAILED`.
  - EventBridge API destinations is a sending gateway, and only its retry rules were researched.

**Evidence.**

- **Standard Webhooks libraries (pinned commit).**
  - The tolerance checks:
    - JS: `WEBHOOK_TOLERANCE_IN_SECONDS = 5 * 60`, rejecting `now - timestamp > tol` and `timestamp > now + tol`
      (`libraries/javascript/src/index.ts:5,193-196`);
    - Python: `timedelta(minutes=5)`, both directions (`webhooks.py:146-155`);
    - Rust: `TOLERANCE_IN_SECONDS = 5 * 60` (`lib.rs:60,180-182`);
    - Go: `5 * time.Minute` (`webhook.go:29,180-184`), plus a `VerifyIgnoringTimestamp`.
  - No library holds any store.
  - The spec says: "Use the `webhook-id` header as an idempotency key … (e.g. save the IDs in redis for 5 minutes)."
- **Svix SDK.** `javascript/src/webhook.ts` imports `Webhook` from `standardwebhooks` and delegates to it, so it is
  stateless (svix-webhooks main, 2026-11-10).
- **Stripe libraries.** Python `_webhook.py:73,197`; Node `Webhooks.ts:142,494-499` (A3). No store.
- **Slack SDK.** `abs(now - timestamp) > 60 * 5` (python-slack-sdk `slack_sdk/signature/__init__.py`). No store.
- **Hookdeck (vendor).**
  - On timestamps: "Event Gateway doesn't reject a request for an old `webhook-timestamp`", and it suggests
    deduplicating on `headers.webhook-id` (https://hookdeck.com/docs/authentication).
  - Deduplication is per connection and "time-windowed". The examples use windows of 180,000 to 3,600,000 ms. It is
    described as "Best-effort, rare false negatives possible" and "a load-reduction tool, not a correctness
    guarantee". (https://hookdeck.com/docs/guides/deduplication-guide)
  - Hookdeck preserves the original headers and body when routing, including on its retries and replays. So the
    sender's original timestamp travels with a late retry.
    (https://hookdeck.com/docs/use-cases/receive-webhooks)
- **Visibility, by gateway.**
  - **GitHub (sender).**
    - Recent Deliveries shows "The request headers and payload that GitHub sent" and "The response that GitHub
      received from your server", for the past 3 days.
    - It is visible to repository admins, organization owners, App owners and designated App managers, and the
      sponsored account's owner.
    - Source: https://docs.github.com/en/webhooks/testing-and-troubleshooting-webhooks/viewing-webhook-deliveries
    - The REST delivery object carries `response.headers` and `response.payload`
      (https://docs.github.com/en/rest/repos/webhooks).
  - **Stripe Dashboard (sender).**
    - The Workbench "Event deliveries" tab lists `Delivered`/`Pending`/`Failed`. Each event shows "the HTTP status
      code of the delivery attempt and the time of pending future deliveries". (https://docs.stripe.com/webhooks)
    - Viewing requires the Admin or Developer role, and delivery attempts show for events under 15 days old
      (https://docs.stripe.com/events/how-events-work).
    - Whether the response body is shown is not documented in the pages read.
  - **Svix (sender platform).**
    - `MessageAttemptOut` carries `response`, `responseStatusCode` and `responseDurationMs` (OpenAPI).
    - The OSS worker keeps the first `RESPONSE_MAX_SIZE = 20000` bytes of the response body (`worker.rs:72,396`).
    - The consumer sees attempts in the App Portal, opened by magic link with no Svix account, and can "inspect and
      replay past webhooks". (https://docs.svix.com/app-portal)
    - The producer sees attempts through the API.
  - **Hookdeck (receiving gateway).**
    - Rejected requests carry the cause `VERIFICATION_FAILED`, shown as "Authentication Failed" on the Requests page
      (https://hookdeck.com/docs/requests; https://hookdeck.com/docs/authentication).
    - What Hookdeck answers the sender depends on the source type:
      - HTTP 401 for GitHub, Shopify, generic HMAC, API key and Basic sources;
      - HTTP 200 for other source types;
      - for Standard Webhooks, "the source's usual response, not a HTTP 401".
    - Retrying a rejected request re-runs verification.
    - Retention follows the organisation's archival window. Which team members can see requests is not stated.
  - **EventBridge API destinations (sending gateway, AWS to HTTP).**
    - Retries cover `401`, `407`, `409`, `429` and `5xx`, with a 5 s timeout, for 24 h or 185 attempts
      (https://docs.aws.amazon.com/eventbridge/latest/userguide/eb-api-destinations.html).
    - What it shows the owner (metrics, dead-letter queue) was not researched in this session.
  - **EventBridge inbound template (Lambda function URL).**
    - Verification runs inside the customer's Lambda function. The Lambda's concurrency is set to 10.
      (https://docs.aws.amazon.com/eventbridge/latest/userguide/eb-saas-furls.html)
    - Failure visibility is not documented there.

**Confidence.**
- High for the library code and the GitHub, Svix and Hookdeck documentation.
- Medium for Stripe Dashboard detail (response body unknown).
- Low for EventBridge visibility (not researched).

---

## A8. Local-testing conventions

> Stripe CLI `listen`/`trigger`, GitHub "Redeliver", the Svix CLI, the Standard Webhooks reference signers.

**Direct answer.**
- **Stripe** forwards real (sandbox) events to localhost, signed with a CLI-specific secret that is stable across
  restarts. `trigger` creates real sandbox objects.
- **GitHub** offers:
  - Redeliver (UI or REST, 3 days, admins);
  - a REST `ping` and a test `push`;
  - `gh webhook forward` (repo and org webhooks only, one user at a time);
  - smee.io (unauthenticated);
  - a published HMAC test vector.
- **Svix** offers `svix listen` (a public relay with no account) and `svix signature` (sign/verify).
- **The Standard Webhooks reference libraries** expose `sign(msgId, timestamp, payload)`. The timestamp is a
  parameter, so tests can sign stale or future timestamps.
- **Shopify** has `shopify app webhook trigger`, which sends a fixed sample payload.

**Evidence.**

- **Stripe CLI `listen`.**
  - It forwards events with `--forward-to <url>`, which "Returns a webhook signing secret". "The webhook signing
    secret provided will not change between restarts to the `listen` command."
  - Other flags include `--events`, `--print-secret`, `-H/--headers`, `--latest`, `--live` and `--skip-verify`
    (TLS certificate checks).
  - Source: https://docs.stripe.com/cli/listen
- **Stripe CLI `trigger`.**
  - "Events are triggered by issuing HTTP requests against the Stripe API … triggering events causes side effects:
    all necessary API objects will be created." It supports `--override`, `--add`, `--remove`, `--skip`, `--edit` and
    `--stripe-account`. (https://docs.stripe.com/cli/trigger)
  - `stripe events resend <event_id> --webhook-endpoint=<id>` works for 30 days (https://docs.stripe.com/webhooks).
- **Stripe libraries.** stripe-node has `generateTestHeaderString` (`src/Webhooks.ts:123,208` at `308c948c`).
- **GitHub.**
  - Redeliver: see A1. Testing guide (https://docs.github.com/en/webhooks/testing-and-troubleshooting-webhooks/testing-webhooks):
    - it describes smee.io, noting "Smee channels are not authenticated or secure";
    - it lists ngrok, localtunnel and the Hookdeck Console as alternatives;
    - the REST API can trigger a `ping` and, for push-subscribed repository webhooks, a test `push`.
  - `gh webhook forward` (https://docs.github.com/en/webhooks/testing-and-troubleshooting-webhooks/using-the-github-cli-to-forward-webhooks-for-testing):
    - "only works with repository and organization webhooks";
    - "Only one person can use webhook forwarding at a time for each repository and organization";
    - it is "only designed for use during testing and development";
    - whether it signs forwarded deliveries is not documented on that page.
  - The test vector is in A2.
- **Svix CLI (vendor).**
  - `svix listen http://localhost:8000/webhook/` creates a public `https://play.svix.com/in/<token>/` URL and
    "forward[s] any POST requests it receives". Logs are at `play.svix.com/view/<token>/`. "You don't need a Svix
    account".
  - The command table lists `signature` ("Sign or Verify the signature of a webhook message") and `message-attempt`
    (resend).
  - Whether the relay preserves the timestamp headers is not documented.
  - Source: https://github.com/svix/svix-webhooks/blob/main/svix-cli/README.md
- **Standard Webhooks reference signers (pinned commit).** All four take the timestamp as a parameter:
  - JS `sign(msgId: string, timestamp: Date, payload)` (`index.ts:141`);
  - Python `sign(self, msg_id, timestamp: datetime, data)` (`webhooks.py:97`);
  - Rust `sign(msg_id, timestamp, payload)` (`lib.rs:117`);
  - Go `(wh *Webhook) Sign(msgId, timestamp time.Time, payload)` (`webhook.go:120`).
- **Shopify CLI.**
  - "Triggers the delivery of a sample Admin API event topic payload to a designated address". Such webhooks "always
    have the same payload".
  - `--client-secret` "allows us to return the X-Shopify-Hmac-SHA256 header". The page does not state outright that
    the triggered delivery is signed.
  - Source: https://shopify.dev/docs/api/shopify-cli/app/app-webhook-trigger
- **Slack.** Slack's local-testing tooling (Slack CLI, Socket Mode) was not researched.

**Confidence.**
- High for Stripe, GitHub, the Svix CLI and the reference signers.
- Medium for Shopify (signing implied, not stated).

---

## Adjacent facts the board did not ask about

1. **The draft's GitHub redelivery claim conflicts with GitHub's docs.** Line 994 says the delivery identifier
   "changes on redelivery". GitHub says it "will be the same as in the original delivery". The draft's replay identity
   does not use that header, so its mechanism is unaffected. Only the stated rationale is affected.
2. **The pinned Standard Webhooks commit is the one that added endpoint verification (WEV).** `ab6844147ce9` (2026-10-30)
   is "Extension: webhook endpoint verification (WEV) for webhook consent (#344)"
   (`spec/extensions/endpoint-verification.md`).
   - WEV's response is `base64(HMAC-SHA256(key=HMAC-SHA256(endpoint_key, "wev-v1"), msg=challenge))`. That is a MAC
     under a derived key. The extension argues that the `wev-v1` label cannot collide with signed webhook content.
   - It says consumers "should always respond to the challenge", even when verification fails.
   - It says "Real webhooks must not be delivered to an unverified endpoint", for producers that adopt it.
   - The draft's Handshakes section (lines 952-960) excludes "Standard Webhooks endpoint verification" on the ground
     that computing with the verification key over sender-chosen content makes the key a signing key.
3. **GitHub sent webhook secrets in a request header.**
   - GitHub told customers that a feature-flagged delivery path sent the secret base64-encoded in
     `X-Github-Encoded-Secret`. This happened from 2025-09-11 to 2025-12-10 and briefly on 2026-01-05, and was fixed
     on 2026-01-26.
   - GitHub advised rotating, and purging logs that captured headers.
   - Sources: https://gist.github.com/ltrgoddard/7abfc8e4123e403505dfbe767a2487ab (customer email, 2026-04-14);
     https://discuss.hashicorp.com/t/hcsec-2026-09-remediation-and-improved-secret-management-for-github-webhook-secret-exposure/77357
     (2026-04-20).
   - The draft forbids the key reaching "a verb, a response, a log" (line 804). A verb reads only header names that
     it declares within an operator ceiling (lines 340-356).
4. **Hookdeck and similar gateways forward the original signed headers on their own retries and replays.** A draft
   server behind such a gateway would refuse a retry older than 300 s with `stale-timestamp`. A retry carrying the
   same timestamp and MAC as an in-flight first copy would get `409`.
5. **EventBridge API destinations retries `409` explicitly**, alongside `401`, `407`, `429` and `5xx`.
6. **Stripe waits for the response on some event types.** It names `issuing_authorization.request`, Checkout redirect
   handling, and `invoice.created`'s effect on finalization. The draft's `409` and replay answers (`200` with an empty
   body) would be what Stripe sees for those. (https://docs.stripe.com/webhooks, Organization destinations section)
7. **Senders classify 3xx differently.**
   - GitHub's REST `status=success` filter counts 200-399 as success.
   - Stripe and Svix count any 3xx as failure.
   - Slack follows up to 2 redirects.
8. **Key length.**
   - GitHub secrets are user-chosen, with no documented minimum ("a random string of text with high entropy").
   - Svix recommends 24-byte keys, and its schema allows base64 strings of 32 to 100 characters.
   - The draft's 16-byte floor would refuse a shorter GitHub secret at deployment (lines 720, 844).
9. **Senders' "stop retrying" signals.**
   - Slack: `x-slack-no-retry: 1`.
   - Svix: `webhook-delivery: abort-message`.
   - Standard Webhooks: `410` disables the endpoint.
   - The draft's own guidance (line 1004) is that a verb answers a delivery it will not act on with a status below
     `400`.
10. **Auto-disable thresholds that sustained `503` or `409` answers could reach.**
    - Slack: 95% of attempts failing within 60 min, for apps at or above 1,000 events per hour.
    - Shopify: 8 consecutive failures (Admin API subscriptions).
    - Svix: 5 days of all attempts failing.
    - Standard Webhooks: the spec recommends disabling after consistent failure.
11. **GH Archive has under-counted since the 2025 GitHub Events API change.** Volume estimates from 2026 GH Archive
    data understate activity (A3 sources).

## Implications the board may want to check

- **GitHub redelivery of an accepted delivery.**
  - With an unchanged body and secret, a GitHub redelivery has the same MAC as the original (inference from the HMAC
    definition). Under the draft's identity it is therefore answered `200` with `Restact-Webhook-Replay: 1` and does
    not run.
  - GitHub's redelivery window (3 days from the original delivery) and the draft's retention (72 h from acceptance)
    are the same length.
- **Where `409` lands.**
  - GitHub never retries a `409`. Stripe, Slack, Shopify, Svix and EventBridge do.
  - Stripe's and Svix's own retries carry a new timestamp and MAC, so they never collide with an in-flight claim. A
    `409` arises from a copy with the same timestamp, such as a gateway-forwarded retry or a captured replay.
- **Where `503` lands.** Every sender except GitHub retries it. Svix honours `Retry-After` only within `[base,
  2×base]`. Repeated failures count toward the auto-disable thresholds in adjacent fact 10.
- **The 12 MiB cap.** It is below GitHub's documented 25 MB. No other sender here documents a cap.
- **The 300 s window in both directions.** It matches the Standard Webhooks libraries and Slack's SDK. It is stricter
  than Stripe's libraries, which accept any future timestamp. No surveyed library adds a margin.
- **Replay stores.** No surveyed receiver library keeps a replay store. Hookdeck's deduplication is described as
  best-effort.
- **GitHub secret rotation.** GitHub offers no overlap and no automatic retry, so deliveries in the rotation gap fail
  until the owner redelivers them. Stripe and Svix send one signature per active secret, and the draft accepts any
  matching candidate. Shopify sends one signature, made with the older secret, until revocation.
- **Who sees a refusal.** The status and body a draft server returns on a refusal are displayed:
  - to GitHub repository admins, organization owners and App owners and managers, for 3 days;
  - in the Svix App Portal, up to 20,000 bytes;
  - to Stripe Admin and Developer roles, the status code at least.
- **Third-party delivery volume.**
  - GitHub's documented per-account content-creation ceiling is 500 per hour, web UI included.
  - A public GitHub App can be installed by any account.
  - Slack caps deliveries at 30,000 per workspace per app per hour.
  - Stripe documents no delivery ceiling.
