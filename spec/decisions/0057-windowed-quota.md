# ADR-0057 — Windowed per-tenant quota (`RESTACT_QUOTA_WINDOW_SECS`)

- Status: accepted
- Date: 2026-07-13
- **Disambiguation: this number is used twice.** Two ADRs were numbered 0057 on branches that
  merged independently. This one is the windowed-quota record; the other is
  [`0057-presentation-verbs-normative.md`](0057-presentation-verbs-normative.md) (presentation
  verbs promoted to normative + the UI Catalog Node Types registry, dated 2026-07-14). They are
  unrelated. **Neither is renumbered** — both are cited by number from other ADRs, the draft, the
  registries and downstream repos, and renumbering would silently redirect every one of those
  citations. Cite this one as "ADR-0057 (windowed quota)" where the context does not already make
  it unambiguous.

## Context

The per-tenant quota (ADR-0022 / C-3) is a **lifetime cumulative** circuit breaker: fuel and
call tallies only ever grow, so once a tenant crosses `RESTACT_QUOTA_FUEL` /
`RESTACT_QUOTA_CALLS` they are locked out until a host restart or a full `POST /admin/reset`
(ADR-0047) — which wipes *all* tenant state, not just quota. `quota.rs` flagged the windowed
variant as "a later refinement" from day one. On any long-running deployment the lifetime
semantics degenerate into "every active tenant eventually trips, permanently", which is a
denial-of-wallet *defense* behaving as a denial of *service*.

## Decision

One new env knob, **`RESTACT_QUOTA_WINDOW_SECS`**: when set (> 0), a tenant's fuel/calls tally
**expires** that many seconds after its window opened, turning the caps into a per-window budget
(`86400` = a daily budget). Unset or `0` → the exact prior lifetime behavior; fully backward
compatible, and deployment config (like the caps themselves), so nothing is advertised in
discovery.

Design choices, deliberately minimal:

- **Lazy reset, no sweeper.** No timer thread and no background scan. Each `Usage` carries a
  `window_start`; on the admission check an expired tally simply *reads as zero* (so a tripped
  tenant recovers on the read path — a tripped tenant is refused before any debit could land),
  and the next debit performs the actual zero-and-restamp. A window opens at the tenant's first
  debit, not at a global epoch — tenants roll over independently.
- **Fixed window, not sliding.** A sliding window needs a per-tenant debit log; the fixed window
  needs one timestamp. The overshoot semantics of the existing soft cap (MOD-C1,
  check-then-debit) already tolerate boundary fuzz of this order.
- **Storage is NOT windowed.** `RESTACT_QUOTA_STORAGE_BYTES` meters a *level* (bytes currently
  stored), not a *rate*; stored blobs don't evaporate with time, so their tally must not either.
  Only fuel/calls — the rate-like dimensions — expire.
- **PostgreSQL (ADR-0050): the DB clock judges the rollover.** `quota_usage` gains a
  `window_start timestamptz` (migration `0004_quota_window.sql`); the expiry predicate is folded
  into the existing usage `SELECT` (an expired row doesn't match → reads as zero) and the debit
  upsert (a debit past the window resets the tally and restamps, atomically, in the same single
  round-trip). Using `now()` server-side means N nodes agree on the rollover with no clock-skew
  coordination. The fail-open-on-DB-error posture is unchanged.
- **The worker never consults the window** — unchanged from ADR-0022: under
  `RESTACT_ISOLATION=process` the parent owns the ledger and debits the reported fuel; the
  worker's own quota state stays ephemeral and unconsulted.

### 429 signaling (audit follow-up)

A budget a tenant recovers from is a budget the tenant must be able to *see*, so the quota
check returns a `QuotaHit` (which dimension tripped + seconds to rollover) instead of a bool,
threaded through `InvokeError::Quota` into the response:

- **`Retry-After` is honest.** A windowed fuel/calls 429 carries the tenant's actual remaining
  window (DB-clock-derived on PostgreSQL, cold-path only). Where waiting genuinely won't help —
  lifetime caps, the storage dimension — the header is **omitted** rather than lying; the
  pre-existing generic advisory `Retry-After: 1` (MIN-8) still applies to transient
  compute-budget (`cpu-budget`) 429s.
- **The problem `detail` names the dimension** (`fuel` / `calls` / `storage`) and, when
  windowed, the rollover ("window resets in ~Ns"). A storage 429 says stored bytes don't
  expire and deleting objects/blobs is the remedy. `restact_code` stays `quota` (frozen).
- **Startup echoes the resolved posture** (`quota: fuel=… calls=… storage_bytes=… window=…`)
  and **warns on an unusable `RESTACT_QUOTA_WINDOW_SECS`** (units like `1h`, negatives,
  absurd magnitudes) instead of silently reverting to the lifetime lockout the operator set
  the var to escape. One shared env reader (`window_secs_from_env`, bounded at 100 years so
  the PostgreSQL interval math can't overflow into its fail-open path) feeds both backends,
  so they can never disagree on the window.

## Consequences

- A long-running host can finally run with quotas on without tenants bricking themselves;
  `RESTACT_QUOTA_*` + a window is now the recommended posture (docs/configuration.md).
- The caps stay global (one budget for every subject) and keyed on `Principal::label()` — i.e.
  effectively per-user, with all anonymous traffic sharing one bucket. Per-principal cap
  overrides remain out of scope (a follow-up if a real deployment needs tiering).
- Coverage: unit (`windowed_quota_recovers_after_the_window`), black-box
  (`scripts/quota-test.sh` windowed phase), and cross-node (`scripts/postgres-test.sh` Phase B2:
  trip on node A, recover on node B after the window — proving the DB-clock rollover).
