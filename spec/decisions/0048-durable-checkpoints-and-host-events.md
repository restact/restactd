# ADR-0048 — Durable checkpoints + host lifecycle events (`POST /admin/checkpoint`, `@host/…`, feature `admin-checkpoint`)

- Status: accepted
- Date: 2026-06-12

## Context

A durable REST/ACT host persists every write as it happens (`FsStore`, ADR-0016), so in one sense
"the store is always the checkpoint." But continuous persistence is not the same as a **recoverable
moment**: there was no way to capture a point-in-time copy of the world ("before the upgrade",
"end of the open-house session"), no way to roll back to one, and no way for the *world itself* to
observe that a save happened. LambdaMOO had all three — `dump_database()`, the `$dump_interval`
checkpoint loop, and the in-DB `#0:checkpoint_started/finished` hooks worlds used to announce
"the dust settles for a moment…" — and the REST/ACT MOO demo (HOST-REQUESTS item f) needs their
analogue to claim persistence fidelity.

A second LambdaMOO lesson rides along: its dump format was famously **un-self-identifying** (a
loader had to guess at versions from shape), which made every restore-into-a-different-server a
gamble. The FsStore root had the same gap — `blobs/`, `state/`, three JSON files, nothing naming
the layout.

Also: lifecycle announcements need a topic. Every existing topic is an object path with a read-ACL
gate, and guests can publish on any path they can write — so a world-visible host announcement on
an object topic would be **spoofable** (any guest could fake a "checkpoint finished"). The host
needs a namespace guests can hear but never speak in.

## Decision

1. **`Store::checkpoint(dest)` + `Executor::checkpoint(dest)`** — copy the durable state into
   `dest`. For `FsStore` the copy enumerates ONLY the known artifacts (`blobs/`, `state/`,
   `deployments.json`, `objects.json`, `registrations.json`, `format.json` — never a root walk, so
   a snapshots dir under the root is never recursed into) and the result is **layout-compatible**:
   a snapshot directory is itself a valid store root, restorable by pointing `RESTACT_DATA_DIR` at
   it (or copying it over a wiped root). `MemStore::checkpoint` writes a single-file JSON dump
   (`memstore.json`, format `restact-memstore-dump/1`) — a diagnostic artifact; restore is an
   FsStore story and the asymmetry is deliberate (an ephemeral store has nothing durable to
   restore into).
2. **Consistency: a crash-stop image.** Each source file is internally atomic (`write_atomic`),
   but there is no global lock — a write racing the copy lands in the snapshot or not, exactly the
   consistency LambdaMOO's fork-and-dump gave (the child's COW image was equally a moment chosen
   mid-flight). Closing the window would need the global write lock the host deliberately does not
   have (the ADR-0047 precedent). DEFERRED.md records the leftover (write-intent journal / global
   lock) explicitly.
3. **`POST /admin/checkpoint`** (top-level, beside `/admin/reset`; operator surface, not `/v1`):
   gated by **`RESTACT_ADMIN_CHECKPOINT`** with the same fail-closed matcher parsing as reset
   (now shared: `policy::parse_admin_matchers`), 404 (OPTIONS included) when unconfigured, M3
   anonymous-mutation rule, 403 on a non-matching principal. 200 returns
   `{"checkpoint":true,"snapshot":"checkpoint-<ts>-<seq>","durationMs":…}`. Snapshots land under
   **`RESTACT_CHECKPOINT_DIR`** (default `<data-dir>/snapshots`), each stamped with a
   `CHECKPOINT.json` (`restact-checkpoint/1`, createdAt, reason), retention pruned to the newest
   **`RESTACT_CHECKPOINT_KEEP`** (default 8; 0 = keep all).
4. **Interval checkpoints**: **`RESTACT_CHECKPOINT_INTERVAL_SECS`** spawns a loop over the same
   `run_checkpoint` (reason `interval`), floored at 30 s — the `$dump_interval` "less than 60 →
   3600" rule, scaled down. The loop runs even when the HTTP endpoint is unconfigured: the
   interval is operator config, not a caller-reachable mutation.
5. **The `@host/` reserved event namespace.** Checkpoints announce on **`@host/checkpoint`**:
   `checkpoint-started {at, reason}` then `checkpoint-finished {at, ok, durationMs?, snapshot?,
   error?}` — failures are announced too (the `$checkpoint_finished(success)` contract). The
   namespace is **guest-unspoofable for free**: `is_addressable_object_path` already rejects any
   `@`-segment path, so guest `event.publish` and the data plane can never name it. Two
   consume-only carve-ins make it hearable: verb-subscription topic validation accepts
   `is_host_topic` topics (fired under registrant authority like any subscription), and the SSE
   subscribe path admits `@host/…` for any **authenticated** principal (anonymous only on a
   no-auth deployment — there is no backing object, so the read-ACL gate cannot apply; requiring
   a principal is the conservative default).
6. **Self-identifying store (`format.json`).** `FsStore::open` stamps a fresh root with
   `{"format":"restact-fsstore/1","createdAt":…}`; on reopen it **refuses** a root whose stamp
   names a different format (or does not parse) and **adopts** a pre-stamp root that already
   holds data (refusing would brick every existing deployment), stamping it on the way. The stamp
   **survives `wipe_all`** deliberately — a reset empties the world, but the root remains a
   restact store. The snapshot copy carries the stamp, so a restored root self-identifies too.
7. **Discovery**: the feature token **`admin-checkpoint`** is advertised when the endpoint OR the
   interval loop is configured — either way `@host/checkpoint` carries events a world can
   usefully subscribe to.

## Consequences

- The MOO demo gets the full LambdaMOO persistence story: wizard `@checkpoint` →
  `dump_database()`, the interval env → `$dump_interval`, a world subscription on
  `@host/checkpoint` → `$checkpoint_started/finished` ("The dust settles for a moment…"), and a
  real restore drill (stop, copy snapshot over root, start). The demo KB's persistence page is
  the consuming document.
- A snapshot taken mid-write is a crash-stop image (see Decision 2) — identical to what a crash
  at that instant would have left, which the store already tolerates on open.
- `@host/` is a one-way mirror by construction, not by an ACL that could be misconfigured: the
  publish path *cannot* name it. The carve-ins are read-side only.
- Pre-stamp stores upgrade transparently; foreign roots fail loudly at startup instead of being
  half-loaded. The un-self-identifying-dump lesson is closed (DEFERRED.md updated).
- Coverage: in-crate tests (stamp fresh/refuse/adopt + wipe survival, checkpoint copy fidelity +
  no-snapshot-recursion, MemStore dump, gating matrix 404/401/403/200 + snapshot layout, host-topic
  event pair, subscription carve-in + firing, SSE carve-in auth matrix, same-second name
  uniqueness), `scripts/checkpoint-test.sh` black-box on both executor backends (restore drill +
  foreign-format refusal; `make suites`), and conformance `OPT/ADMIN-CKPT-01` (skips when not
  advertised).
