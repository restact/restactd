# #975 HTTP-shaped verbs: implementation plan

**Board outcome (2026-11-10, `spec/decisions/board-0161/board-report.md`):** consensus with
dissents; every motion 6/6 (M10 5/6 if rst's condition is read strictly).

**Maintainer rulings (Chris, 2026-11-10).** ADR-0161 is `accepted`. The board's open questions are
decided, and ADR-0161 states each as current design:
- WIT item 1: the four curated worlds (W-1 A). This is also the `wit/` approval under ADR-0116 (T1).
- Bridge result shape: the envelope (A-ai-2r), amending ADR-0137 D8 (T23).
- A second same-owner key resolve: `503` with `Retry-After: 1`, no queue (D17, T21a).
- The PostgreSQL lease: E + 30 s, 95 s at the defaults (D21, T17).
- A host with no quota: the webhook account gets a finite default (S-2 A; D20, T19). T22 no longer
  waits on PR #90 item 7.
- Reaction billing: R-1 A plus rst's R-2 sentence; hooks a delivery fires bill their registrant
  (D20).
- Names: `RESTACT_WEBHOOK_MAX_REPLAY_IDS` and `RESTACT_WEBHOOK_MAX_REPLAY_IDS_PER_OWNER`.
- PR #90: every sentence the board recommends, item 2 (the names) and item 5 (replay identities
  survive a restart) are approved.

Written 2026-11-10 by the architect for the release coordinator. Design: ADR-0161 (accepted, on
`feat/975-http-verbs` in `.claude/worktrees/fix-975`). Normative text: stackumi/restact PR #90,
`draft-byrd-restact-http-verbs-00` (every decision item approved: 3, 4 and 6 to 10 earlier, 1, 2
and 5 on 2026-11-10; the approved sentences still have to be written into the PR, and section 7
item 7 says which one changes under S-2 A). The 2026-11-05 maintainer decisions on the security review (restactd#975
comments) are in force.

Amended 2026-11-10 for the coordinator's critical review
(`spec/decisions/board-0161/critical-review.md`, F1 to F10), Chris's rulings of 2026-11-10 on F5
and F6, and the T3 review (`975-t3-review.md`, C1, I1, m7). New tasks: T4a (normalized
`Location`), T7a (the off-switch `501`, early) and T26 (the release gate). Follow-ups filed:
restactd#1302 (discovery describes imports as a set, after the release; F7) and restactd#1303 (a
host-wide byte budget for buffered request bodies; F9).

Amended again 2026-11-10 for the expert board's adopted amendments
(`spec/decisions/board-0161/board-report.md`, "Plan:" sections). T5 splits into T5a and T5b, T21's
two dispatches are named T21a and T21b, T23 splits into an HTTP half and a webhook half, and a new
T27 adds the `restact` CLI. Where this plan says "board item N", N is a consolidated text in
`spec/decisions/board-0161/debate/r2-ballot.md` (a); a bare "item N" is still a PR #90 item.

Amended a third time 2026-11-10 for the maintainer rulings above. **Unblocked by the rulings:** T1's
merge (the `wit/` approval), T5a onward (ADR-0161 accepted), the Fs half of T17 (item 5), T22's
switch-on (no longer waits on item 7), and T23's result shape. **Sizes changed:** T19 (+20, the
default), T21a (+5, the `503` case), T23 (+10, the envelope), T17 (+5, the rename; +30, the durable-store rule), T22 (+5, the
rows and cell), T1 and T14 (each -5, four worlds).

Wording: a token is **switched on** when its task (T16 or T22) sets its readiness constant, which
turns its default on. **The public release** is the OSS release. The two are different events.

Read ADR-0161 first. Every task below names the ADR decision (D1 to D24) it implements.

## 0. Gates before code

| Gate | Blocks | Who | State |
|---|---|---|---|
| The `wit/` change (ADR-0116): `request`, `response` and the four curated worlds | PR 1's merge | a maintainer | approved 2026-11-10 |
| x-restact schema change (`httpVerb`, `service.httpVerbs`, 2 tokens, the four world names) | T2, T11 | a maintainer | open |
| ADR-0161 accepted | T5a onward; before T16 sets the first readiness constant | a maintainer | met 2026-11-10 |
| PR #90 carries a token's sentences (`spec/decisions/board-0161/board-report.md`, "PR #90 sentences"), merged or approved for merging, and its WIT text names the four worlds | that token's readiness flip (T16, T22) | the spec lane, then a maintainer | sentences approved 2026-11-10; not yet in the PR |
| The security review of the T8, T17 and T21 diffs (A-security-14): the claim's fate (D21, A-security-1), the isolation pin and the lapse (board items 1 and 2), and the entry gate (D18, A-security-12) | T22. If it does not clear in time, the scope fallback is taken | the coordinator | open |
| T26 merged, and each token either switched on (T16, T22) or refused by T26 in release builds | the public release | the coordinator | open |
| The release check refuses to tag a commit holding `wit/http.wit` while `verb-http-handler`'s readiness constant is false (T26) | every tag | the coordinator | open |
| T7a merged with, or before, the T3 + T4 + T18 PR | that PR's merge to main | the coordinator | open |

The x-restact schema is now the only maintainer gate left in front of code (T2, then T11). Ask for
it first.

**Scope fallback (Chris, 2026-11-10), the only cut (board item 14).** If time runs short before
the public release, `verb-http-handler` ships alone (through T16, T23 (HTTP half), T27 (PR-5 half)
and T24) and `webhook-verification` follows as its own token after the release. T26 keeps
`RESTACT_WEBHOOK_VERIFICATION` refused in release builds until T22 switches it on.
- The fallback can be taken only after the stamped `requires` (D4, board item 5, in T3) has merged.
- It is taken "if T16 has merged and T21b has not, five working days before the planned flip", or
  if the A-security-14 review (above) does not clear in time.
- Never cut: T7a, T8, T26, the isolation pin (board item 1), the stamped `requires` (board item 5),
  the claim's fate (A-security-1), the CI wiring (section 2), T10, the `handle` rules (board item 7),
  T23's HTTP half, T27's PR-5 half, and T24 and T25 while their token ships.

**Flips.** A readiness constant is set only in or after the PR that carries that token's T23 half
and its T24 or T25 section, and T26 fails while a set token lacks its `m13` suite or its doc
section.

## 1. Rules for every task

- TDD by dispatch order: test-engineer writes the "Tests first" list and confirms it fails, the
  implementer makes it pass without weakening it, code-reviewer reviews the diff, findings are fixed
  and re-reviewed.
- Both executor backends (in-process and `RESTACT_ISOLATION=process`) behave identically in every
  black-box leg. Where the task touches storage (T17, T19, T20, T21), Mem, Fs and PostgreSQL do too
  (`make postgres-test`).
- No edit to `wit/`, `host/wit/`, `openapi/x-restact-extension.schema.json` or the draft outside
  T1 and T2. T1's gate is met (approved 2026-11-10, exactly the text in section 6 item 1); T2 waits
  for the schema approval. A task that finds it needs any other such edit stops and escalates.
- Comments say why, briefly, with an ADR-0161 link. No history words.
- A new Rust module under `host/src/http_verb/` needs a `docs/architecture/subsystems/` note
  whose `sources:` lists it (`make check-c4`, run by the docs-site workflow). T4 creates the note
  and later tasks extend it.
- Docs move with the code: each task updates the doc rows its behaviour changes. T24 and T25
  are the program sweep.
- Git: commit only, never push. Use `git -C <abs path>`. Never checkout, switch, reset, `clean -f`,
  a bare stash or `--no-verify`. The coordinator assigns each lane its worktree, a `RESTACT_TEST_PORT`
  block and a heavy-gate lock file.
- Context hygiene: `rg` scoped to directories, logs read with
  `grep -niE 'fail|error|panic|mismatch|EXIT=' LOG | tail -50`.
- Compile gate before handing back: `cargo clippy -p restactd --lib --bins --tests -- -D warnings`,
  plus `make clippy-guests` when the task touches `examples/` or `sdk/`, and the postgres clippy
  leg when it touches `host/src/pg/`.

## 2. Lanes

```
           ┌─ T1 WIT ─┬─ T5a → T5b ─┬─ T6 commit ─┬─ T8 isolation ─┬─ T9 entries ─────────┐
           │          │             ├─ T7 edge ───┤                 ├─ T15 request hdrs ─┐ │
           │          │             │             └─ T10 facet      │                    │ │
           │          ├─ T12 JS ────┤                               │                    │ │
           │          ├─ T13 Py ────┤                               │                    ▼ ▼
           │          └─ T14 SDK    │                               │           T16 conformance + SWITCH ON
           ├─ T2 schema ── T11 discovery                            │                    │
T3 config/deploy ──────────────────┘ (T3 + T4 needed no approval)                        │
T4 response rules ─────────────────┘                                                     │
T17 replay guard ────────────┐                                                            │
T18 schemes + MAC ───────────┤                                                            │
T19 webhook account (after T8)┼─ T21a → T21b pipeline  ── T22 webhook conformance + SWITCH ON
T20 verify deploy (after T3) ┘        (also after T15)
T23 bridge: HTTP half (after T7, T10, T11) · webhook half (after T20)
T27 CLI: PR-5 half (after T3) · PR-6 half (after T20)
T24 docs HTTP (after T16) · T25 docs webhook (after T22)
```

Board changes to the order (A-engineer-6r, A-architect-9r; the board's own figures):
- The critical path is T1 → T5a → T5b → T6 → T8 → T15 → T21a → T21b → T22, about 930 turns. The
  verb-only path ends at T16, about 760 turns.
- T6's flag-to-predicate refactor lands first, as its own commit, before the rest of T6.
- T7 depends on #1306 (approved, up as PR #1312, not yet merged). T6 depends softly on #1286.
- T16 does not depend on T14.

T3, T4, T17 and T18 have no approval dependency and can start at once in three lanes.

Three small tasks sit beside the diagram:
- T4a follows T4, on T4's branch.
- T7a follows T3 and joins the T3 + T4 + T18 PR, so that PR never puts a stored HTTP verb on main
  without the off-switch `501` (T3 review m7).
- T26 follows T3, and it must merge before the public release (section 0). T16 and T22 set the
  constants it adds.

**CI wiring (A-engineer-7r; never cut).** Each item lands with the task named:
- `scripts/ci/lanes.txt` gains a lane `http-verbs` (T8, which creates `scripts/http-verbs-test.sh`)
  and a lane `webhook` (T21b, which creates `scripts/webhook-test.sh`).
- PostgreSQL cells in `scripts/postgres-test.sh` for the guard, the account and `verify` (T17,
  T19, T20, T22).
- A conformance leg that runs with a secrets mount, so the `webhook-verification` checks run
  instead of skipping (T22).
- `hmac` and `sha2` in `conformance/Cargo.toml`, cleared by cargo-deny (T22).
- An `image-boot-smoke.sh --release` cell (T26).

## 3. Task briefs

Each brief lists: Implements, Owner, Depends on, Size (implementer turns), Scope, Files,
Tests first, Done when, Touches (`wit/`, schema, SDK, runners, conformance, plugins, docs).

### T1: WIT change set and host bindings
- **Implements:** item 1 as approved; D6 (link side); D24's four worlds; ADR-0116 additive change.
- **Owner:** host-engineer. **Depends on:** nothing. **Unblocked:** Chris approved the `wit/`
  change on 2026-11-10 under ADR-0116 (W-1 A): the `request` and `response` interfaces and exactly
  four worlds, `plugin-http-handler`, `plugin-object-http-handler`,
  `plugin-object-compose-event-http-handler` and `plugin-object-compose-event-llm-http-handler`.
  Any other `wit/` edit still needs its own approval. **Size:** 115.
- **Scope:**
  - Add `wit/http.wit` with the text of recommendation 1 below (four worlds, no others), and copy
    it to `host/wit/`.
  - Update `wit/.contract-baseline` (`scripts/check-wit-contract.sh`) and the worlds table in `wit/README.md`.
  - Switch `bindgen!` in `wasm_exec.rs` to `plugin-object-compose-event-llm-http-handler`.
  - Add `request` and `response` to `HOST_INTERFACES`, with stub `Host` impls. Every setter is a sticky
    `invalid-verb-response` refusal ("not an HTTP verb"). `method()` returns the kind's method.
    `header()` returns `invalid-input` naming `request_headers`.
  - Refuse at upload a component importing either interface while `verb-http-handler` is not
    advertised, with `403 disallowed-import`, as any import the host does not grant (D2/D6).
  - Rebind both runners to the new superset world: `examples/{js,py}-runner/Cargo.toml` and the regenerated
    `bindings.rs`, with no script surface yet.
  - Update the SDK's vendored `sdk/rust/wit` copy.
- **Files:** `wit/*`, `host/wit/*`, `host/src/wasm_exec.rs`, `host/src/wasm_exec/types.rs`,
  `examples/js-runner/`, `examples/py-runner/`, `sdk/rust/wit/`.
- **Tests first:**
  - A cargo test that the linker defines `rest-act:plugin/request` and `/response`.
  - A cargo test that a component importing `response` is refused `403 disallowed-import` at upload on a host without the token.
  - A cargo test that a non-HTTP script verb calling a setter gets a sticky `500 invalid-verb-response`.
    Use a hand-built test component, or drive it through the runner once T12 lands. Mark it `#[ignore]` until then.
  - `make check-host-wit` and `scripts/check-wit-contract.sh` stay green.
- **Done when:**
  - `make clippy clippy-guests check-host-wit` is green, and both runners build with `scripts/build-*-runner.sh`.
  - spike-smoke passes on both backends, so no existing verb changes.
  - `wit/http.wit` declares exactly the four worlds above, checked against the contract baseline.
- **Touches:** `wit/` (approved 2026-11-10), runners (bindings only), SDK (vendored WIT).

### T2: x-restact schema
- **Implements:** the schema half of D24.
- **Owner:** host-engineer. **Depends on:** schema approval. **Size:** 40.
- **Scope:**
  - `$defs/httpVerb`: `requestHeaders`, `produces`, `redirects` enum, and an optional `verify{scheme}`.
  - `$defs/httpVerbs`: `requestHeaders` and an optional `webhookSchemes`.
  - Add `serviceConfig.httpVerbs` and `verb.httpVerb`.
  - Add `verb-http-handler` and `webhook-verification` to the `featureToken` enum.
  - Add the four `-http-handler` names (D24) to the `world` enum and description, and say that a
    verb of any other combination reports its base world with `request` and `response` in
    `interfaces`.
  - Add a worked example in `openapi/examples/`.
- **Files:** `openapi/x-restact-extension.schema.json`, `openapi/examples/*`.
- **Tests first:** add a valid and an invalid fixture to `openapi/scripts/validate.py`. The invalid one has an
  `httpVerb` with an unknown member, which `additionalProperties: false` must refuse. A fixture
  whose `world` is `plugin-compose-http-handler` (not one of the four) is refused.
- **Done when:** `python3 openapi/scripts/validate.py` is green.
- **Touches:** schema (approval).

### T3: switches, ceiling, deployment record and parameters
- **Implements:** D1, D2, D3 (the stamp it reads), D4, D5, D6 (deploy side), D7 (deploy refusal),
  D12 (config half); board item 5 (the stamped `requires`) and the boot lines.
- **Owner:** host-engineer. **Depends on:** nothing (the names are approved). **Size:** 130.
- **Status.** Implemented on `feat/975-t3` (cf696a83). Its fix round for `975-t3-review.md` must
  bring two points in line with D12 as amended: the default ceiling (I1: it is empty there) and the
  OIDC token header on the deny (C1). Both are in the scope and tests below. The test
  `switched_on_alone_has_an_empty_ceiling_and_no_origins_or_webhooks` encodes the empty default;
  test-engineer changes it to expect the 14 names, which brings it in line with D12 rather than
  weakening it. The subsystem note's "empty by default" changes with it. The board's additions
  below (the stamped `requires` and the boot lines) are new work on that branch.
- **Scope:**
  - New `host/src/http_verb/mod.rs` with `HttpVerbsConfig` and `WebhookConfig`.
  - Parse `RESTACT_VERB_HTTP_HANDLERS` and `RESTACT_WEBHOOK_VERIFICATION` with `parse_switch`. Both default off until T16 and T22.
  - The ceiling (D12) is the default list unioned with `RESTACT_VERB_HTTP_REQUEST_HEADERS`:
    - the default is the draft appendix's 14 names: `accept`, `accept-language`, `content-type`, `x-hub-signature-256`, `x-github-event`, `x-github-delivery`, `x-github-hook-id`, `stripe-signature`, `x-slack-signature`, `x-slack-request-timestamp`, `x-slack-retry-num`, `webhook-id`, `webhook-timestamp`, `webhook-signature`;
    - the variable holds exact field-name tokens, lowercased, and only adds. A name of its own on the fixed deny is a boot refusal naming the field, and so is a `*` or other non-token. A name already in the default is a no-op;
    - a default name that the fixed deny holds leaves the effective ceiling, with one boot line naming the field and the variable that denied it. Boot goes on.
  - Parse `RESTACT_VERB_HTTP_REDIRECT_ORIGINS`: https origins, serialized by the `url` crate, exact. Anything else refuses boot.
  - Build the fixed deny: the draft list, every header the host reads identity from, and the connection-specific fields. The identity headers come from the resolved authentication configuration that `serve()` builds, not from a second list of variable names: each configured `RESTACT_TRUSTED_*_HEADER` (identity, roles, scopes, groups) and the OIDC token header (`RESTACT_OIDC_JWT_HEADER`, whose default `authorization` is denied anyway). T15's `extract` takes this same deny.
  - Add `AppState.http_verbs`.
  - Add `DeploymentRecord.http` (`#[serde(default)]`) and mirror it on `DeployedVerb` and `VerbInfo`.
  - Make `DEPLOY_PARAMS` token-dependent.
  - Validate `http`, `request_headers` (at most 16, inside the ceiling, not on the deny), `http_produces` and `redirects` as the draft's deployment section requires, all `400 invalid-input` naming the parameter:
    - a refused name gets the shared detail "not in this server's request-header allowlist";
    - `http_produces` may not name a server-only type (`application/problem+json`, `application/problem+xml`, `text/event-stream`);
    - `redirects` other than `none` is refused on an accessor name;
    - D7: `http=true` with a declared action call or a `*:` pattern is `400 invalid-call-graph`.
  - A component importing `request` or `response` without `http=true` is `400` naming `http`.
  - Code replacement and rollback carry `http` over. A profile deploy re-declares it. (T20 adds D4's exception for a verify-gated verb.)
  - **The stamped `requires` (D4, board item 5).** `HttpDecl` carries `verify` (scheme, reference, `accepted_by`) from this PR on, whether or not the scope fallback is taken. At the single chokepoint where a record is saved, derive `requires` from the record's shape (`verb-http-handler` whenever `http` is present, `webhook-verification` whenever `http.verify` is) and merge it with the deployer's tokens; a deployer can't remove a stamp. Every write goes through it: deploy, profile redeploy, options redeploy, profile write, `PUT …:verb/policy`, code replacement and rollback. The `requires` check in `invoke_core` and the worker takes the union of the stored tokens and the shape-implied ones (RQ-2), so the existing `501 unsupported-feature` refuses the verb wherever it is reached. The record view and the docs say the server adds the stamps (RQ-4). A later restrictive `HttpDecl` member gets its own stamped token (RQ-3).
  - **Boot lines (D1, D12).** No mount: `warning: RESTACT_WEBHOOK_VERIFICATION is on but no secrets mount is configured, so webhook verification is not offered`. A default ceiling name on the deny: `warning: 'webhook-id' leaves the default request-header ceiling: RESTACT_TRUSTED_IDENTITY_HEADER names it as a header the server reads identity from; a deployment that declares it is refused, and a stored verb that declares it answers 501`. An info line prints the effective ceiling. The dependent variables (`RESTACT_VERB_HTTP_REQUEST_HEADERS`, `RESTACT_VERB_HTTP_REDIRECT_ORIGINS`, the three webhook limits) are always parsed and validated, so a bad value refuses boot with the switches off; an inert valid one logs `warning: <VAR> has no effect while <SWITCH> is off` (T26 adds the release-build wording).
  - The D7 deploy refusal's detail: "an HTTP verb may call only functions in this version; '<callee>' is an action. To start work, write a work item that a schedule drains (see the webhook guide), or publish an event for a best-effort subscription".
  - A refused `request_headers` name's detail adds "see `service.httpVerbs.requestHeaders` in discovery".
- **Files:** `host/src/http_verb/mod.rs` (new), `host/src/app_state.rs`, `host/src/lib.rs`,
  `host/src/management.rs`, `host/src/store.rs`, `host/src/registry.rs`,
  `host/src/wasm_exec/deploy.rs`, `host/src/wasm_exec/manage.rs`.
- **Tests first:**
  - Unit tests for each env parse: the default, a bad boolean refused, a deny name in the ceiling refused, and an origin with a path refused.
  - The ceiling:
    - with only the switch on, the ceiling is exactly the 14 default names;
    - `RESTACT_VERB_HTTP_REQUEST_HEADERS=x-custom` adds `x-custom` and keeps the 14;
    - `RESTACT_TRUSTED_IDENTITY_HEADER=webhook-id` boots, with `webhook-id` out of the ceiling and on the deny;
    - `RESTACT_OIDC_JWT_HEADER=X-Id-Token` puts `x-id-token` on the deny, and adding `x-id-token` to the ceiling variable refuses boot (extends `the_configured_identity_headers_join_the_deny`);
    - a deployment declaring `x-id-token` under that configuration gets the shared "not in this server's request-header allowlist" detail.
  - `management` tests:
    - with the token off, `?http=true` is `400` naming `http`;
    - with it on, each refusal rule fires with its detail;
    - the DEPLOY_PARAMS completeness test is extended for the token-dependent list.
  - A record round-trip on Mem, Fs and PostgreSQL: the old JSON without `http` loads as `None`.
  - Replace-code keeps `http`.
  - The stamp, one cell per write path (deploy, profile redeploy, options redeploy, profile write, `PUT …:verb/policy`, code replacement, rollback): the stored `requires` holds the shape's tokens, and a redeploy that omits a stamped token still stores it.
  - A stored record carrying `http.verify`, loaded by a build with webhook verification off, answers `501` naming `webhook-verification` at the `:verb` route, the MCP facet and accessor dispatch, and in the worker; a record whose stored `requires` lacks the stamp is refused the same (the union). T7a adds the discovery and `/openapi.json` absence to this test (RQ-5).
  - Each boot line above, and a bad `RESTACT_WEBHOOK_MAX_REPLAY_IDS` refusing boot with both switches off.
- **Done when:** clippy is green and `cargo test -p restactd` passes the new tests.
- **Touches:** docs rows deferred to T16 (the switches are undocumented staging controls until T16 and T22 switch their tokens on).

### T4: the response rules, pure
- **Implements:** D11, D23.
- **Owner:** host-engineer. **Depends on:** nothing. **Size:** 100.
- **Scope:** new `host/src/http_verb/response.rs`, with no executor dependency:
  - The status admission table by kind, accessor name and grant, with the draft's refusal reason for each refused status. Its detail says which of `302`/`303` applies.
  - The header field allowlist and the reserved list (refused regardless).
  - Value characters, and the total of 8192 bytes, names included.
  - `Content-Disposition` parse and rebuild: RFC 6266 type, `filename`, and `filename*` per RFC 8187. A file name is refused over 255 bytes or holding `/ \ " %` or a control character.
  - `Cache-Control`: only `no-store` and `must-revalidate`, from a function only. The detail lists the two and never repeats the value.
  - `Content-Language` tags.
  - The `Location` grammar, both forms, with the D11 placeholder-origin resolution through `url`.
  - Content type: membership in the declared set, exactly one media type, no control character.
  - The assembled checks.
  - `CODES` gains `invalid-verb-response` (500, false) and `signature-invalid` (403, false).
  - Create the subsystem note `docs/architecture/subsystems/http-verbs.md`.
- **Files:** `host/src/http_verb/response.rs` (new), `host/src/http_util.rs`, the subsystem note.
- **Tests first:**
  - Every row of the draft's `Location` test-vector table as a table-driven test.
  - Each refused status with its reason.
  - The accessor subset.
  - Header byte overflow at exactly 8192/8193.
  - Disposition rebuild never echoing the verb's text.
  - `exactly_the_four_codes_are_guest_raisable` stays green with the two new rows.
- **Done when:** the unit tests pass and `make check-c4` is green.

### T4a: the `Location` sent is the checked serialization
- **Implements:** D11 ("The `Location` sent"). Critical review F8; board item 17 (LO-1, LO-2).
- **Owner:** host-engineer. **Depends on:** T4 (on `feat/975-t4`). **Size:** 40.
- **Status.** The `//` refusal is already on `feat/975-t3` (de8ba7fa, 84b63cca).
- **Scope:**
  - `check_location` returns the `url` crate's serialization in place of `()`:
    - path form: the path, `?query` and `#fragment` of the URL resolved against the placeholder origin;
    - listed-origin form: the whole serialized URL.
  - `validate_header`'s `location` arm returns that value, so `check_response`'s stored fields, and the stored 8192-byte total it already checks, carry it. The raw total stays as it is.
  - A serialization longer than `MAX_LOCATION_BYTES` (2048) is refused like a longer value.
  - Backslashes need nothing new: the text rules already refuse them.
  - The check works on the bytes sent: re-parse the exact serialization, resolve it against the request URL (the placeholder origin), check the grant against the resulting origin, and return exactly that value. A path-form grant passes only when the resolved origin equals the request's. A path-form value whose serialization begins `//` is refused.
- **Files:** `host/src/http_verb/response.rs`, the subsystem note's `Location` paragraph.
- **Tests first:**
  - `/a/./b/../c` is sent as `/a/c`, and `/a/%2e%2e/b` as `/b`.
  - A listed origin written `https://Example.COM:443/x` is sent as `https://example.com/x`.
  - A `'` in a query is sent as `%27`.
  - A value whose serialization passes 2048 bytes is refused, and so is a field set whose stored total passes 8192 because of it.
  - Serializing a serialized value gives it back unchanged, for every accepted row of the draft's `Location` vectors, so the isolation parent's own serialization matches.
  - Every vector keeps its accept or refuse result.
  - Five fixed cells, each refused under every grant: `/.//evil.example/x`, `/..//evil.example`, `/%2e%2e//evil.example`, `/%2E//evil.example`, `/\evil.example`.
- **Done when:** the unit tests pass.

### T5a: the root carrier and `invoke_http`
- **Implements:** D8, D9 (refusal precedence only). Board: A-architect-4, A-engineer-6r.
- **Owner:** host-engineer. **Depends on:** T1, T3, T4. **Size:** 80 (T5a and T5b together are
  T5's former 150).
- **Scope:**
  - `HttpEntry` and `HttpOutcome` types.
  - `Executor::invoke_http` on all three executors, as `invoke_core` plus the entry and the extraction of the outcome, never a parallel path. The trait is `pub(crate)`, so there are no embedder concerns. The in-process implementation is in `wasm_exec/executor_impl.rs`.
  - The cost account is a parameter of the existing tenant quota check and debit (the account type and its key arrive in T19); there is no second quota path.
  - `HostState.http: Option<HttpFrame>`:
    - the explicit entry sets the root frame's request for every verb kind, in place of reading the thread-local when the call stack is empty;
    - every other frame, including a hook run inside the call, gets the synthetic request (kind method, or the accessor's data-plane method when the caller passes one);
    - the `request.rs` thread-local stays only for the tree-wide collectors (the read set, the `produces` the root ran).
  - A root HTTP frame's content type is written through `RequestContext`'s content-type channel when the frame returns, so the edge reads one place (D8).
  - The sticky first refusal. A trap or limit outcome takes precedence over it.
  - A non-HTTP verb yields `200` + bytes from `invoke_http`.
  - Request headers stay empty here (T15).
- **Files:** `host/src/executors.rs`, `host/src/wasm_exec.rs`,
  `host/src/wasm_exec/executor_impl.rs`, `host/src/http_verb/frame.rs` (new).
- **Tests first:**
  - `invoke_http` on a plain verb returns `200` and the same bytes as `invoke`.
  - A lifecycle hook fired inside the call sees `method()` = `POST` and no headers; the root sees the entry's method.
  - A test-only cost account is the one the quota check and debit see.
  - The sticky refusal and a trap after it, on a stub frame.
- **Done when:** the cargo tests pass and spike-smoke passes on the in-process backend.

### T5b: the setters and the assembled response
- **Implements:** D11 (setter side), the setter details. Board: A-engineer-6r, A-dx-6(e).
- **Owner:** host-engineer. **Depends on:** T5a. **Size:** 70.
- **Scope:**
  - Real `request::Host` and `response::Host` impls that call T4 at each setter.
  - Assembled validation at frame return, producing `HttpOutcome`.
  - Setter details name the call made and the declaration it needs, for example "response.setStatus is available only to a verb deployed with http=true". The sticky refusal's detail names the first refused call and the rule it broke.
  - Add an example verb `examples/http-probe` (cargo-component, world `plugin-object-compose-event-http-handler`). It takes a JSON script of setter calls and object writes as its input. Add it to `scripts/build-examples.sh`. T16 ships it as a Wasm conformance fixture.
- **Files:** `host/src/http_verb/frame.rs`, `host/src/wasm_exec.rs`, `examples/http-probe/` (new),
  `scripts/build-examples.sh`.
- **Tests first:**
  - In-process cargo tests driving `http-probe`:
    - the status is set and returned;
    - the second setter call replaces the first;
    - a refused setter makes the outcome `500 invalid-verb-response`, with the first refusal's detail, even if the verb then sets a valid status;
    - a trap after a refused setter is the trap's outcome;
    - `204` with a body is refused;
    - `302` without the grant is refused, and so is `303` from a function;
    - a composed child's setter calls never reach the root's outcome.
- **Done when:** the cargo tests pass and spike-smoke passes on the in-process backend.
- **Touches:** examples (new probe).

### T6: the commit predicate
- **Implements:** D7 (run-time half), D9, D10. Board item 4 (CAS) and A-restact-3 (the floor).
- **Owner:** host-engineer. **Depends on:** T5b; softly on #1286. **Size:** 120.
- **Scope:**
  - First, as its own commit: replace each check of the global `ctx.atomic_invocation` with the per-frame predicate. At the time of writing the sites are around lines 1156, 2178, 2439, 2492, 2547, 2638, 3268 and 5116 of `wasm_exec.rs`; find them with `rg -n atomic_invocation host/src`.
  - A status of 400 or more is an error return for `persist_object_data_checked` and the atomic commit. The verb's body is still served.
  - Buffer `event.publish` in an HTTP frame (validation stays at the call) and publish after a successful commit.
  - Refuse at run time a compose from an HTTP frame to an action or through a `*:` pattern, with D7's detail (T3 has the text).
  - `remove` and `remove-at` (ADR-0127) are buffered beside `set-at` and discarded with it.
  - `set-at-if` in, or beneath, an HTTP frame fails with `unsupported-consistency`, is never compared and writes nothing. Its detail names the HTTP frame, for example "set-at-if is not available in an HTTP verb's call tree: its writes commit together when the root returns". `object-cas` stays advertised.
  - The frame captures the bus's high-water sequence `S0` when it starts. Before each buffered event is published, ADR-0158's shared floor predicate drops it, with a sequence-0 `gap`, once the topic's floor has reached `S0`.
  - Release nothing here; idempotency is in T7.
- **Files:** `host/src/wasm_exec.rs`, `host/src/wasm_exec/data.rs`.
- **Tests first:** cargo tests at each of `eventual`, `conditional` and `atomic-invocation`. For each:
  - the verb sets a bound property and a foreign `set-at`, publishes an event, and answers `409`;
  - neither write is visible after the call, no hook fired, and no event is on the bus;
  - the same run answering `201` persists both, fires the hooks and publishes the event after the commit.
  - A compose to an action from an HTTP frame is refused.
  - A foreign write by an HTTP frame under `eventual` is not visible to a concurrent reader before the frame returns. Use a two-thread test with a barrier.
  - `set-at-if` from an HTTP frame, and from a function it composes, fails `unsupported-consistency` and writes nothing, in Wasm, JS and Python, on both backends, at `eventual` and at the atomic level (the JS and Python cells join once T12 and T13 land).
  - `remove-at` is discarded on a `4xx`.
  - An event buffered before a `$policy` or `$owner` change on its topic, and published after it, is dropped and the subscriber gets a sequence-0 `gap`.
- **Done when:** the tests pass, plus the ADR-0046 suite `scripts/atomic-test.sh` and `scripts/object-parity-test.sh` on both backends.

### T7: the edge
- **Implements:** D14; D21's claim fate for `Idempotency-Key`. Board item 3 and A-security-1r. (D3 and the hiding half of D24 moved to T7a.)
- **Owner:** host-engineer. **Depends on:** T5b, and #1306 (approved, up as PR #1312, not yet merged). **Parallel with:** T6. **Size:** 120.
- **Scope:**
  - In the `:verb` arm, build `HttpEntry` from the raw `HeaderMap` and call `invoke_http`.
  - Map `HttpOutcome` to the response:
    - function `Cache-Control: private, no-cache` plus the verb's directives, action `no-store`, and `Vary: Authorization`;
    - an `ETag` only on `200`, over the framed tuple (D14), with `If-None-Match`/`If-Match` evaluated only on `200` and ignored otherwise;
    - hardening last, with the disposition rebuilt on a forced `attachment`;
    - `Prefer: respond-async` ignored for an HTTP verb.
  - Idempotency envelope v2 (status, headers, content type, body), opening with a format byte (A-engineer-9). Store it only below 400 and release the claim otherwise.
  - The claim's fate (D21, A-security-1r), on top of #1306: the idempotency claim guard lives in the blocking closure beside the in-flight slot and the wasm permit. A request future dropped before the closure starts releases the claim; once it starts, only the execution's outcome decides. Accept on a commit that returned `Ok`, or on a decodable worker response that reports one. Release only on an error return, a status of 400 or more, a refusal before the verb ran, the pin refusal (T8) or a `Command::spawn` error. An unknown outcome (a worker killed at the deadline, by a signal, with bad or over-limit stdout, or lost to a wait error) is accepted. T21b applies the same rules to the replay claim.
  - A verify-gated route ignores `Idempotency-Key`, keyed on the record (`verify` present): the host never looks it up, claims it or stores an entry for it, under any principal. The cells that need a signed delivery are in T21b.
  - Add `Content-Disposition` to the CORS `expose_headers`.
  - Keep T7a's off-switch `501` and hiding green as the `:verb` arm changes.
- **Files:** `host/src/lib.rs`, `host/src/invoke.rs`, `host/src/discovery.rs`, `host/src/openapi_doc.rs`.
- **Tests first:** `http_tests.rs` cases:
  - an action answers `201` with `Location: /a/b`;
  - a function answers `302` under `same-origin`;
  - a `404` from the verb carries the verb's body and no `ETag`;
  - `If-None-Match` on a `200` gives `304`;
  - two responses with the same body and different `Content-Language` get different tags;
  - an idempotent replay returns the original status and headers;
  - a `409` result is not replayed (the second call runs);
  - `Prefer: respond-async` gives the verb's own response, not `202`;
  - `text/html` stays inline while `image/svg+xml` set `inline` becomes `attachment` with its filename;
  - T7a's cells stay green;
  - the CORS expose list contains `content-disposition`;
  - with an `Idempotency-Key`, on Mem, Fs and PostgreSQL and under both isolation modes: a client that disconnects mid-run and resends gets `409`; after the commit a resend gets the stored response; exactly one write persists; a worker killed between its commit and its response leaves the key accepted;
  - an envelope without the format byte is not read as v2.
- **Done when:** the tests pass and spike-smoke passes on both backends.

### T7a: the off-switch `501`, early
- **Implements:** D3, the hiding half of D24, and D2's "a stored HTTP verb answers `501`". T3 review m7.
- **Owner:** host-engineer. **Depends on:** T3. **Size:** 60.
- **Why early.** T3 lets a switched-on host store an HTTP record. Without this task, a host whose
  switch is off (a restart, or a node sharing the store) runs that verb as a plain one. T7a joins
  the T3 + T4 + T18 PR so that PR never lands on main without it.
- **Scope:**
  - The run-time `501` is the existing `requires` check in `invoke_core` and the worker, fed by T3's stamp and its union with the shape-implied tokens (board item 5). T7a adds no second run-time predicate. It confirms the check runs before the verb at every entry (the `:verb` route, composition, a hook, a subscription delivery, a scheduled firing, accessor dispatch and the MCP facet) and before the entry gate (D18), so a missing token answers `501`, never `403`.
  - Leave the verb out of discovery and `/openapi.json` while its token is off, keyed on the same predicate (the union of the stored and the shape-implied tokens against the advertised set).
- **Files:** `host/src/http_verb/mod.rs`, `host/src/wasm_exec.rs`, `host/src/process_exec.rs`, `host/src/discovery.rs`, `host/src/openapi_doc.rs`, `host/src/mcp_facet.rs`.
- **Tests first:** on both backends, deploy an HTTP verb with the switch on, restart with it off (Fs), then:
  - the `:verb` route gives `501` naming `verb-http-handler`;
  - a plain verb that composes it gets the mapped `501`;
  - a schedule firing it records a failed firing with that code;
  - the facet's `tools/call` is a tool error with `501`;
  - discovery and `/openapi.json` omit it, and list it again after a restart with the switch on;
  - a record planted without the stamp, whose shape declares `http`, is refused and hidden the same (the union).
  - With T20 merged, the same holds for a verify-gated verb with only `RESTACT_WEBHOOK_VERIFICATION` off (T20 adds that cell).
- **Done when:** the tests pass on both backends.

### T8: isolation parity
- **Implements:** D10 (parent side), D13. Board item 1 (I-1 A, I-2 A, I-3 A, I-4).
- **Owner:** host-engineer. **Depends on:** T6, T7. **Size:** 110.
- **Scope:**
  - Add `WireRequest.http_entry` (method, entry kind, the verified mark reserved for T21b, `cost_account` reserved for T19). The mark, the account and the switch values reach the worker only by this explicit hand-over, never by a re-parse of the environment. The parent never takes the account or the mark from `WireResponse`.
  - **The pin.** `WireRequest` carries the SHA-256 of the whole resolved `DeploymentRecord`, serialized canonically, `input_schema` and `output_schema` included. Before it runs any guest code the worker computes the same digest over the record it resolves. On a mismatch it runs and commits nothing and answers `503 unavailable` with `Retry-After: 1` and the detail "the verb's deployment changed while this request was starting; retry"; the parent releases any replay or idempotency claim.
  - The worker validates the assembled response against the pinned declaration before it commits, and returns `WireResponse.http { status, headers, content_type }`.
  - The parent re-validates the assembled response against its own record with T4, and never uses `WireResponse.status` for an HTTP outcome. A breach found after the worker returned is audited `worker-integrity`, answers `500 invalid-verb-response`, and accepts the claim, never releases it.
  - The parent captures the bus's `S0` before it starts the worker, and publishes the worker's events only below 400, through T6's floor predicate.
  - The served detail of a refused setter is the worker's first refusal.
  - Create `scripts/http-verbs-test.sh`, both backends, using `http-probe`. Use `RESTACT_VERB_HTTP_HANDLERS=on` as the staging switch.
- **Files:** `host/src/process_exec.rs`, `scripts/http-verbs-test.sh` (new).
- **Tests first:**
  - A process_exec unit test: a forged `WireResponse.http` (status 401, or a `Set-Cookie` header) is turned into `500 invalid-verb-response` by the parent.
  - Deterministic cells (no sleeps): a redeploy between the parent's lookup and the worker's start gives `503` with `Retry-After: 1`, no persisted write and a released claim; a narrowing redeploy never yields persisted writes with a `500`; a worker answer with `application/problem+json` gives `500 invalid-verb-response`; a forged `WireResponse` account or mark changes nothing; a setter refusal's served detail is identical on both backends.
  - Black-box cells, run identically on both backends:
    - the status and Location cells of T7;
    - the 4xx-discard cells of T6;
    - the event-drop cell.
    - the identity-header wiring through `serve()`, from T3's R3 review:
      - boot with `RESTACT_TRUSTED_IDENTITY_HEADER=X-Remote-User` and `RESTACT_VERB_HTTP_REQUEST_HEADERS=x-remote-user` is refused;
      - with the ceiling unset, a deploy with `request_headers=x-remote-user` answers `400` with the shared detail.
- **Done when:** `./scripts/http-verbs-test.sh` passes on both backends, and so does `./scripts/isolation-test.sh`.

### T9: composition, registrations, accessors
- **Implements:** D15 (minus the facet).
- **Owner:** host-engineer. **Depends on:** T6, T8. **Size:** 120.
- **Scope:**
  - **Composition.** In the compose path, an HTTP child's outcome below 400 returns its body. At 400 or more it returns the draft's code-table `invocation-error`, whose message names the status. Header fields are dropped.
  - **Registrations.** A hook, schedule or subscription firing that answers 400 or more fails with the mapped code. ADR-0146 records the outcome.
  - **Accessor dispatch.** `data_plane.rs` passes the real method. The data-plane response is the verb's status and header fields, under the accessor subset, and the commit predicate applies.
- **Files:** `host/src/wasm_exec.rs` (compose), `host/src/registrations.rs`, `host/src/data_plane.rs`,
  `host/src/lib.rs` (accessor dispatch).
- **Tests first:**
  - Cargo and black-box tests:
    - each composition table row (400, 415, 422, 403, 404, 410, 409);
    - a composed `302` returns the body as a success;
    - a schedule firing an HTTP verb that answers `422` records a failed firing with `invalid-input`;
    - a `PUT` dispatched to an HTTP `:set` accessor answering `204` returns `204`;
    - the same accessor answering `409` leaves the object unchanged;
    - an accessor named `get` that tries `302` gets `500 invalid-verb-response`;
    - an accessor sees `method()` = `PUT`.
  - Add the cells to `scripts/http-verbs-test.sh` and `scripts/accessor-test.sh` on both backends.
- **Done when:** those suites pass on both backends.

### T10: the host's MCP facet
- **Implements:** D15 (facet).
- **Owner:** host-engineer. **Depends on:** T7. **Size:** 60.
- **Scope:** in `mcp_facet.rs`, `invoke_verb` passes no `HttpEntry` for an HTTP verb, so it sees the synthetic request and none of the MCP request's own header fields. `response_to_tool_result` reads an `HttpVerbResponse` response extension (set by T7):
  - it adds `_meta["restact/http-response"] = {status, location?, contentType?}`;
  - at 400 or more it gives `isError: true`, no `structuredContent`, the first content item "the verb answered NNN; its content follows (the verb's own, not a refusal of the server)", and then the body as text.
- **Files:** `host/src/mcp_facet.rs`, `host/src/invoke.rs` (extension marker).
- **Tests first:**
  - Facet cargo tests:
    - a `201` with JSON gives structured content plus `_meta`;
    - a `409` gives the error with the lead text and no structured content;
    - a verb that reads `header("accept")` sees none even though the MCP request carried `Accept`;
    - `method()` is `POST` for an action.
- **Done when:** the tests pass with `RESTACT_MCP=1`.

### T11: discovery and OpenAPI
- **Implements:** D24.
- **Owner:** host-engineer. **Depends on:** T2, T3. **Size:** 80.
- **Scope:**
  - `service.httpVerbs.requestHeaders` holds the ceiling, lowercased and sorted, never a deny name. `webhookSchemes` is present only under `webhook-verification`, which T22 fills.
  - The descriptor's `httpVerb` carries `requestHeaders`, `produces` (with the `produces` type first), `redirects`, and `verify{scheme}` without the reference.
  - When the record declares `http`, both for script verbs (from the grant) and for wasm verbs: the world is the `-http-handler` world that extends the base world `capabilities_json` would report without `request` and `response`, when one of the four does (`plugin` → `plugin-http-handler`, `plugin-object` → `plugin-object-http-handler`, `plugin-object-compose-event` → `plugin-object-compose-event-http-handler`, `plugin-object-compose-event-llm` → the superset). Any other base world (`plugin-identity`, `plugin-compose`, `plugin-object-compose`, `plugin-object-event`, `plugin-llm`, `plugin-object-llm`) is reported unchanged. `interfaces` lists `rest-act:plugin/request` and `/response` for every HTTP verb (D24).
  - Each OpenAPI operation lists the statuses its kind and grant admit, and the declared header fields as header parameters.
- **Files:** `host/src/discovery.rs`, `host/src/openapi_doc.rs`.
- **Tests first:**
  - The discovery descriptor of an HTTP verb validates against the T2 schema. Use the existing schema-validation test helper.
  - The ceiling never lists `authorization`.
  - The OpenAPI operation for a `same-origin` function lists `302`.
  - A world table: an HTTP component targeting `plugin-object-http-handler` reports that world; an HTTP script verb with no grants reports `plugin-identity`, and one granted object, compose and event reports `plugin-object-compose-event-http-handler`; an HTTP component importing `compose` alone reports `plugin-compose`; each lists `request` and `response` in `interfaces`. A non-HTTP verb's world is unchanged.
- **Done when:** the tests pass and `python3 openapi/scripts/validate.py` is green.

### T12: JavaScript runner
- **Implements:** D16 (JS).
- **Owner:** host-engineer. **Depends on:** T1, T5b. **Parallel with:** T13. **Size:** 90.
- **Scope:**
  - Frame mode `0x03`. The host sends it for an HTTP verb (`wasm_exec.rs`, where the frame is built).
  - In that mode, call `handle(input)` if defined, else `invoke(input)`, and apply the returned `{status, headers, body}` through the setters (`content-type` goes to `set-content-type`). Board item 7 (H-1 B, H-2 B, H-3):
    - an object return's keys must be a subset of `status`, `headers` and `body`; any other key is `500 invalid-verb-response` with "handle returned 'statusCode'; its keys are status, headers, body";
    - a return that is not an object is the same error, "handle returned a <type>; return {status, headers, body}", except that `undefined` counts as `{}`;
    - `headers` names match case-insensitively; an absent member leaves earlier setter calls in force; a returned member replaces an earlier setter's value, and only a refused setter is sticky;
    - mode `0x01` never looks for `handle`.
  - Expose the `request` and `response` globals in both modes.
  - Update `sdk/js/restact.d.ts` and `sdk/bindings.json` (`scripts/check-verb-types.py`). Rebuild the runner and update the pins.
- **Files:** `examples/js-runner/src/lib.rs`, `host/src/wasm_exec.rs` (frame mode), `sdk/js/restact.d.ts`,
  `sdk/bindings.json`.
- **Tests first:** runner-level cargo tests and black-box cells in `scripts/http-verbs-test.sh`:
  - a JS `handle` returning `{status: 201, headers: {Location: "/x"}, body: "ok"}` gives `201` with `Location`;
  - a non-HTTP JS verb with a function named `handle` still runs `invoke`;
  - `response.setStatus(401)` throws, and the call answers `500 invalid-verb-response`;
  - a returned `statusCode` key, a returned string, and a `handle` that returns `undefined` after calling `setStatus(201)` (answers `201`);
  - a returned `status` replaces an earlier `setStatus`;
  - a top-level `const response` or `let request` shadows the global in both modes;
  - a setter call in a non-HTTP verb is refused naming `http=true`.
- **Done when:** the cells pass on both backends and `scripts/check-verb-types.py` is green. `restact.d.ts` documents `handle` and its rules.

### T13: Python runner
- **Implements:** D16 (Python).
- **Owner:** host-engineer. **Depends on:** T1, T5b. **Size:** 90.
- **Scope:** the same as T12 for monty. `request` and `response` are host dataclasses like `caller`, with snake_case methods. Update `sdk/python/restact.pyi`, `__builtins__.pyi` and `sdk/bindings.json`.
- **Files:** `examples/py-runner/src/lib.rs`, `examples/py-runner/src/test_host.rs`, `sdk/python/*`, `sdk/bindings.json`. `restact.pyi` documents `handle` and its rules.
- **Tests first:**
  - The T12 cells in Python, each `handle` rule included (`None` counts as `{}`; a module-level assignment shadows the global).
  - `examples/py-runner` test-host unit tests for the dataclass bridging.
- **Done when:** the cells pass on both backends. The `scripts/py-parity-test.sh` cells added for `request` and `response` pass.

### T14: Rust SDK
- **Implements:** item 1 for the SDK (ADR-0036).
- **Owner:** host-engineer. **Depends on:** T1. **Size:** 65.
- **Scope:**
  - An `http` Cargo feature. With it, `build.rs` maps each feature combination to the smallest of the four curated worlds that includes it (D24): none → `plugin-http-handler`; `object` → `plugin-object-http-handler`; any combination with `compose` or `event` → `plugin-object-compose-event-http-handler`. The component imports only what it calls, so discovery still reports its exact base world.
  - A `restact_sdk::http` module with thin wrappers: `request::method`, `request::header`, `response::set_status`, `set_header` and `set_content_type`.
  - A new example `examples/http-sdk` (plain `cargo build --target wasm32-wasip2`), added to `scripts/build-examples.sh`.
  - Update `sdk/rust/CHANGELOG.md`, `README.md` and `abi-golden` as the SDK's own tests require.
- **Files:** `sdk/rust/*`, `examples/http-sdk/` (new), `scripts/build-examples.sh`.
- **Tests first:** the SDK's own world-selection test for each `http` combination (six rows, three worlds), and a black-box cell deploying `http-sdk` that answers `201`.
- **Done when:** `make clippy-guests` and the cell are green.
- **Touches:** SDK, plugins (`sdk-cheatsheet.md` in T24).

### T15: request header access
- **Implements:** D12 (run time), D13 (request half).
- **Owner:** host-engineer. **Depends on:** T5b, T8. **Size:** 120.
- **Scope:**
  - Add `http_verb/request.rs::extract(decl, ceiling, deny, raw)`. `ceiling` and `deny` are T3's effective values: the default list plus the variable's names minus the deny, and a deny that holds every header the authentication configuration reads identity from, the OIDC token header included.
  - Values are trimmed. Only `accept` and `accept-language` combine across lines; any other field on more than one line is `400`. A byte outside visible ASCII, space and tab is `400`.
  - A declared name outside the ceiling or on the deny is `501`. The detail names the field and `RESTACT_VERB_HTTP_REQUEST_HEADERS`, except for a deny name.
  - Call `extract` after resolution and before the run: in `invoke_http` in-process, and in the parent under isolation. Ship the pairs; the worker does not filter them again, since T8's pin guarantees it runs the record the parent resolved (board I-2 A). The parent's D11 re-validation of the response stays as the `worker-integrity` detector.
  - Implement `request.header` as the draft specifies.
  - At boot, log one `warning:` line per stored verb whose names fall outside the ceiling, naming the verb and the missing field.
  - Add the declared names to the function `Vary` list.
- **Files:** `host/src/http_verb/request.rs` (new), `host/src/wasm_exec/executor_impl.rs`,
  `host/src/process_exec.rs`, `host/src/lib.rs` (boot scan), `host/src/invoke.rs` (Vary).
- **Tests first:**
  - Unit tests for each extraction rule.
  - Black-box cells on both backends:
    - a declared `x-github-event` is read;
    - an undeclared `accept` is `invalid-input` naming `request_headers`;
    - a composed child and a hook see none;
    - `x-github-event` sent twice is `400`;
    - a value with byte 0x80 is `400`;
    - a stored verb declaring `x-custom` after a restart without it in the ceiling is `501` naming `x-custom`;
    - a verb whose stored record names `cookie` (planted in the store) gets a `501` whose detail does not say `cookie`;
    - with `RESTACT_OIDC_JWT_HEADER=X-Id-Token`, a stored record naming `x-id-token` (planted) gets a `501` whose detail does not say it, and the verb never sees the token;
    - with only the switch on, a declared `stripe-signature` is read, with no ceiling variable set.
- **Done when:** `scripts/http-verbs-test.sh` passes on both backends.

### T16: conformance for `verb-http-handler`, and switching it on
- **Implements:** the token's advertisement (D1, D2).
- **Owner:** test-engineer writes the checks, host-engineer switches it on. **Depends on:** T6 to T13, T15, T26 (not T14). The flip also waits on the gates in section 0 (ADR-0161 is accepted; PR #90 must carry this token's sentences) and lands in or after the PR carrying T23's HTTP half and T24's HTTP section. **Size:** 140.
- **Scope:**
  - New conformance checks gated on `verb-http-handler`, using `examples/http-probe`, shipped as a Wasm conformance fixture. Conformance asserts only what the draft says (A-restact-10); host choices such as D7's refusal, the CAS and `llm` deploy refusals and D22's `runs_as` refusal are tested in the host's suites, not here. The checks:
    - the status baseline accepted;
    - each refused-status class giving `500 invalid-verb-response`;
    - the header allowlist and reserved names;
    - the Location vectors, checked on the `Location` the server sent: its origin resolved against the request URL (RFC 3986 §5) and the absence of a leading `//` or `/\`, never its exact bytes (LO-3 B);
    - the commit predicate at the server's advertised consistency;
    - the composition table;
    - the discovery members;
    - the facet `_meta` gated on `mcp-facet` as well.
  - A check that runs when the token is absent: `?http=true` is refused `400` naming `http`.
  - Add spike-smoke assertions for the happy path.
  - Set the token's readiness constant (T26), which turns `RESTACT_VERB_HTTP_HANDLERS` on by default.
  - Add the `docs/configuration.md` rows for the two `VERB_HTTP` variables and the redirect origins. The `RESTACT_VERB_HTTP_REQUEST_HEADERS` row lists the 14 default names, says the variable only adds, and says a default name that an identity header takes leaves the ceiling (D12).
- **Files:** `conformance/src/main.rs`, `conformance/src/profile_tests.rs`, `scripts/spike-smoke.sh`,
  `host/src/http_verb/mod.rs`, `docs/configuration.md`.
- **Tests first:** the conformance checks themselves, failing against a host with the switch off and passing with it on.
- **Done when:**
  - `./scripts/conformance-test.sh` passes on both backends with the default config.
  - `make ci` is green.
  - T24's HTTP section is at least drafted, since the authoring guide is a release gate for the token.
  - T26 carries the check that a set constant's token has its `m13` suite and its doc section (`scripts/check-release-gate.sh`); nothing to add here.

### T17: the replay guard on every store
- **Implements:** D21. Critical review F1 (owner cap), F4 (store artifact) and F10 (clocks). Board item 2 (the lapse: L-1 A, L-2 B, L-3 C, L-4 A, L-5), item 13 (rate) and A-engineer-4r (guard I/O).
- **Owner:** host-engineer. **Depends on:** nothing; item 5 is approved, so the Fs half is unblocked. **Size:** 170, plus 5 for the rename below. Split it in two dispatches at the store boundary: Mem with the shared tests first, then Fs and PostgreSQL.
- **Scope:** `SharedState` gains `webhook_claim(id, owner, retention) -> Claimed(token) | Accepted | InFlight | Full(Owner | Host)`, and `webhook_accept(id, token)` and `webhook_release(id, token)`. The holder token is 128 random bits; accept and release act only for the holder. A start re-stamp, `webhook_start(id, token)`, is a no-op on Mem and Fs (the plan's name for the call; the implementer may fold it elsewhere).
  - **Arguments.** `owner` is the 16-byte tag of D21 (the first 16 bytes of the SHA-256 of the webhook account key). `retention` is `Until(unix secs)` for a timestamped scheme, which the caller computes as the signed timestamp plus 360 s, or `For(secs)` for `github` (72 h), which the store adds to its own clock.
  - **Caps.**
    - `RESTACT_WEBHOOK_MAX_REPLAY_IDS` (default 262144) caps the host's identities.
    - `RESTACT_WEBHOOK_MAX_REPLAY_IDS_PER_OWNER` caps one owner's. Default: a quarter of the host cap, at least 1. `0` or `off` disables it. A value above the host cap, or anything not a whole number, refuses boot. Parse it as `RESTACT_MAX_WASM_INFLIGHT_PER_PRINCIPAL` is parsed.
    - Both count unexpired pending and accepted identities. An identity already present answers `Accepted` or `InFlight` before either cap is tested. No unexpired identity is ever evicted.
  - **Lapse.**
    - Mem and Fs: a pending claim never lapses. It ends only with the execution's outcome (T7's claim-fate rules), and a restart clears it.
    - PostgreSQL: each row carries the holder token and `lapse_at` (`timestamptz`) in database time. Every node's lapse test is `now() > lapse_at`, never a lapse computed from its own configuration. The claim stamps `lapse_at = now() + lease`. When execution starts the holder stamps it again, `UPDATE … SET lapse_at = now() + lease WHERE id AND token AND state = 'pending'`; zero rows means the claim was lost, the verb does not run, and the delivery answers as `webhook_claim` would now answer for that identity (`InFlight` → `409`; `Accepted` → the `200` replay). An accept or release that updates no row writes a `claim-lost` audit line.
    - The lease is E + 30 s, E = max(`RESTACT_MAX_VERB_WALL_MS` + `RESTACT_PG_OP_TIMEOUT_MS`, `RESTACT_WORKER_TIMEOUT_MS`): 95 s at the defaults (L-3 C, decided).
    - No special case for a disabled request timeout; no lapse reads it.
  - **Rate (board item 13).** A gauge reports each owner's fill, and an audit warning fires once each time an owner crosses 80% of its cap.
  - **Reset.** `SharedState::reset` keeps the guard on every store, while it goes on clearing idempotency and operations.
  - **In-process (Mem):** a map with exact counts, total and per owner, under the guard's lock, and an expiry prune on claim.
  - **Fs (item 5):**
    - One file at the store root, `webhook-replay.log`, of fixed-size records: the 32-byte id, the 16-byte owner tag, a `u64` retain-until and a state byte. Append and `fdatasync` on accept, before the response.
    - At boot, load the unexpired records and compact. Compact again when the file is twice its live size: write `webhook-replay.log.tmp`, rename it over the file, fsync the directory. Boot removes a leftover `.tmp`. All pending claims lapse at boot.
    - `webhook_accept` runs on the blocking pool, appends under the guard's mutex and calls `fdatasync` before the response.
    - The file is loaded, compacted and cleaned only when the parent builds its `SharedState`, never in `FsStore::open`, so a worker's open of the store leaves it untouched (D13).
    - Add `webhook-replay.log` to `STORE_ARTIFACTS` in `store.rs` as a plain file (the array grows by one). `checkpoint_plan` then copies it with the index files, before `state/`; `restactd restore` installs the snapshot's copy, and a snapshot without one restores an empty guard.
    - `wipe_all` skips it as it skips `FORMAT_FILE`, so a reset never unlinks the open file.
  - **PostgreSQL:**
    - A new migration. It takes the next free number at dispatch (0018 today; 0015 to 0017 are claimed by open branches) and is re-checked against `origin/main` at merge, since the migration runner applies a late lower number without complaint. Create `webhook_replay(id bytea primary key, owner bytea not null, holder bytea not null, state text not null, retain_until bigint not null, claimed_at bigint not null, lapse_at timestamptz)`, with indexes on `(owner, retain_until)` and `(retain_until)`.
    - Every time in the guard comes from the database: `claimed_at`, `lapse_at`, the lapse test and `github`'s `For(72 h)` all read `now()` in SQL. No node time is bound.
    - Claim, accept, release and the start re-stamp run in blocking context, as the other store calls do.
    - Claim with `INSERT … ON CONFLICT`, folding in the lapse. Prune in the existing prune job with its own `retain_until < now()` test, not the leader's cutoff argument.
    - The caps test counts refreshed at most every 10 s (the host total, and the claiming owner's), plus the claims this node made since the refresh.
    - `reset` leaves the table alone.
- **Files:** `host/src/shared_state.rs`, `host/src/pg/shared.rs`, `host/src/pg/mod.rs` (prune), `host/src/pg/migrations/00NN_webhook_replay.sql`, `host/src/webhook_replay_fs.rs` (new), `host/src/store.rs` (`STORE_ARTIFACTS`, `wipe_all`), `host/src/cli/checkpoint.rs` and `host/src/cli/restore.rs` (tests only, unless they need a change), and `host/src/lib.rs` (wiring by store and the two variables).
- **Tests first:** a shared conformance-style test module run against each implementation, as `idem_claim_is_single_flight_then_replays_and_releases` is:
  - claim, then claim again is `InFlight`;
  - accept, then claim is `Accepted`;
  - release, then claim is `Claimed`;
  - expiry frees an identity;
  - `Full(Host)` at the host cap never evicts an unexpired identity;
  - owner A at its cap gets `Full(Owner)` while owner B still claims;
  - an accepted identity still answers `Accepted` when the guard is full;
  - the owner cap's default is a quarter of the host cap, at least 1; `0` and `off` disable it; a value above the host cap refuses boot;
  - one cap-semantics table (host cap, owner cap, full, retention) runs against Mem, Fs and PostgreSQL on an injected clock;
  - on Mem and Fs a pending claim stays `InFlight` however far the injected clock moves, until its accept or release;
  - an accept or release with a token that is not the holder's changes nothing;
  - the fill gauge, and the 80% warning firing once per crossing;
  - `reset` keeps an accepted identity and clears an idempotency entry.
  - **Durable store only (maintainer ruling 2026-11-10, ADR-0161 D1 and D21).**
    - Boot with `RESTACT_WEBHOOK_VERIFICATION=on` on the in-memory store (no `RESTACT_DATA_DIR`, no PostgreSQL) refuses to start, naming the variable and the stores that keep identities; the same switch on Fs or PostgreSQL boots.
    - On Fs and PostgreSQL an accepted identity is still `Accepted` after an operator reset (`wipe_all` plus restore of the data directory; the PostgreSQL reset), so a redeployed route with the same secret refuses the old delivery.
  - Fs:
    - an identity accepted before a simulated restart is `Accepted` after it, and a pending one is `Claimed`;
    - a torn last record is ignored, and a leftover `.tmp` is removed at boot;
    - `checkpoint_plan` lists `webhook-replay.log` before `state/`;
    - a checkpoint and restore round trip carries an accepted identity, and restoring an older snapshot forgets a later one;
    - `wipe_all` leaves the file in place;
    - opening the store as a worker does (`FsStore::open`) leaves the file untouched, a leftover `.tmp` included.
  - PG legs under `make postgres-test`:
    - two connections race a claim and exactly one wins;
    - a row whose `lapse_at` the test moves back through SQL lapses;
    - a two-node leg, two hosts with different timeouts on one database, with no timer waits (the test moves `lapse_at` through SQL): both agree on when a claim has lapsed; a holder whose claim lapsed and was re-claimed finds its start re-stamp updating no row, does not run the verb, and answers `409` or the `200` replay as the identity's state says; its accept writes a `claim-lost` line;
    - a `github` row's `retain_until` is within a few seconds of the database's `now()` plus 72 h;
    - the prune removes an expired row whatever cutoff the leader passes;
    - with the refresh interval forced to zero, the owner cap gives `Full(Owner)` at its count.
  - **Inert variables.** `RESTACT_WEBHOOK_MAX_REPLAY_IDS` and `RESTACT_WEBHOOK_MAX_REPLAY_IDS_PER_OWNER` are parsed and validated on every boot, so a bad value refuses boot with the switch off; a valid one logs `warning: <VAR> has no effect while RESTACT_WEBHOOK_VERIFICATION is off`. Under the release gate (T26) the wording is `warning: <VAR> has no effect: webhook verification is not in this release`.
  - **Host work for the durable-store rule (about 30 turns, test-engineer then host-engineer, inside this task).** Gate `WebhookConfig` construction in T3's `HttpVerbsConfig` on the store type (boot refusal above). Check that Fs `wipe_all` skips `webhook-replay.log` and that the PostgreSQL reset leaves `webhook_replay` alone (T17's commit `fd7478a7` does both; the tests above pin them). Give the T22 and m13 webhook legs and the `scripts/webhook-test.sh` cells a data directory. Docs: the `RESTACT_WEBHOOK_VERIFICATION` row in `docs/configuration.md` states the requirement and the refusal; the webhook cheat-sheet (T25) gets one line.
- **Done when:** the cargo and postgres tests are green.

### T18: schemes and the MAC, pure
- **Implements:** the draft's scheme rules; D17 (MAC primitive).
- **Owner:** host-engineer. **Depends on:** nothing. **Size:** 80.
- **Scope:** add `host/src/http_verb/webhook/schemes.rs`:
  - per-scheme field parse (`github`, `stripe`, `slack`, `standard-webhooks`) to the draft's rules;
  - the timestamp grammar (at most 19 digits) and the ±300 s window;
  - hex and base64 candidates;
  - the signed content assembly, built with no copy of the body where possible (feed `ring::hmac::Context` in parts);
  - `verify(key, signed parts, candidates)` computing once and checking each candidate with `ring::hmac::verify`;
  - standard-webhooks key decoding (`whsec_` or bare base64, an undecodable value treated as below the floor);
  - the 16-byte floor;
  - the closed failure reasons.
- **Files:** `host/src/http_verb/webhook/schemes.rs` (new).
- **Tests first:**
  - Every vector from the webhook-scheme registry recomputes.
  - Each malformed form gives its reason. For stripe: two `t` elements, no `v1`, an element without `=`.
  - A `v0` element is ignored.
  - 20 timestamp digits is malformed.
  - +301 s is `future-timestamp`.
  - A 15-byte key is refused.
- **Done when:** the unit tests pass.

### T19: the webhook account
- **Implements:** D20. Board items 8 and 9 (D-1 A, R-1 A), A-architect-11 (the typed account) and S-2 A (the default, Chris 2026-11-10).
- **Owner:** host-engineer. **Depends on:** T8. **Size:** 120 (the default adds 20). Split it in two dispatches if it runs long: the account and its billing first, then the default.
- **Scope:**
  - A typed `CostAccount`: a principal's label, or the webhook account of an owner. It becomes the `"\u{1}webhook\u{1}"` + owner string only at the quota-key and storage boundary, never as a sentinel passed beside principal labels.
  - The account key constructor and a test that no subject path can produce it.
  - `HttpEntry.cost_account`, then the tree's billing tenant in `wasm_exec.rs`, replacing `principal.label()` at the quota check and debit sites (including the compose site that bills the invoker).
  - `WireRequest.cost_account`.
  - `PrincipalInflight` keyed by the account for a verified delivery, with the per-principal cap.
  - The account pays for fuel and calls; egress calls, bytes and wall time; the guest-log bucket; the in-flight slot; and blob-storage bytes (the blob meter only adds, so moving that debit can't make the ledger drift). The object count stays with each object's `$owner`.
  - Reactions: subscriptions, schedules and hooks registered by anyone but the verb's owner bill their registrant (ADR-0039, ADR-0045); hooks the owner registered bill the owner's own account.
  - A `429` detail naming "the owner's webhook account".
  - PostgreSQL `quota_usage.tenant` holds U+0001; check the column type and add a test.
  - **The default (D20).** For each dimension the operator leaves unset, the webhook account takes: calls 65536 and fuel 13107200000000 (65536 × the 200,000,000 default verb fuel) per window. The account's window is `RESTACT_QUOTA_WINDOW_SECS` when set, else 86400 s. A dimension the operator sets applies as it does to a principal. Storage and the egress dimensions take no default.
    - `Quotas` keeps webhook-account tallies even when `enabled()` is false; a principal's tallies are unchanged. The window becomes per account kind: `window_elapsed` and the remaining-window `Retry-After` take the account's window, and the PostgreSQL quota calls pass it per call instead of reading one `window_secs`. Name the constants beside `DEFAULT_MAX_VERB_FUEL`, with a comment linking D20.
    - The boot summary's quota line gains `webhook: calls=… fuel=… window=…s` when `webhook-verification` is on, and says which values are defaults.
    - The worker needs nothing new: the parent passes `WireRequest.cost_account`, and the worker's quota view takes the same defaults from the same constants.
- **Files:** `host/src/quota.rs`, `host/src/wasm_exec.rs`, `host/src/process_exec.rs`,
  `host/src/principal_inflight.rs`, `host/src/http_verb/webhook/account.rs` (new).
- **Tests first:**
  - A cargo test that an invocation with a cost account debits it and leaves both `anonymous` and the owner's own usage unchanged, on both backends.
  - Egress calls and bytes, and the guest-log bucket, land on the account.
  - With `set_storage_cap`, a delivery that writes a blob leaves the owner's and `anonymous`'s storage tallies unchanged and debits the account.
  - A hook registered by a third party, fired by a delivery's write, bills that registrant; one registered by the owner bills the owner's own account.
  - An exhausted account gives `429`.
  - A PG quota test with the U+0001 key.
  - **The default**, on Mem, Fs and PostgreSQL, under both backends:
    - with no `RESTACT_QUOTA_*` set, a delivery billed to an account whose calls tally stands at 65536 is refused `429` naming the owner's webhook account, with a `Retry-After` no greater than 86400; a principal's 65537th call on the same host is admitted;
    - the same with the fuel tally at 13107200000000;
    - `RESTACT_QUOTA_CALLS=5` caps both a principal and the account at 5, and the account's fuel stays at its default;
    - `RESTACT_QUOTA_WINDOW_SECS=60` sets the account's window to 60 s; with it unset and `RESTACT_QUOTA_CALLS` set, a principal's cap stays lifetime while the account's window is 86400 s;
    - an injected clock past the window resets the account's tally;
    - the boot line names the account's effective values, and is absent with the switch off.
- **Done when:** the tests pass and `scripts/quota-test.sh` is unchanged and green.

### T20: `verify` at deployment
- **Implements:** D22, D5's deploy response, D9's CAS deploy refusal, and D4's verify-gated exception. Chris's F5 ruling (2026-11-10). Board: S-1 A, C-1 A, A-dx-7r, A-dx-8, A-ai-4, A-security-11.
- **Owner:** host-engineer. **Depends on:** T3, T7a. **Size:** 130.
- **Scope:**
  - Parse `verify` and `verify_secret` under the token.
  - Enforce the invariants on every record write, `PUT …:verb/policy` included: http, action, concrete route, no reserved name, `redirects=none`, `execute` admitting anonymous (with the draft's detail text), and an owner who is not anonymous.
  - Run the secret checks in order: not-mount, denied (read as the deployer), not-bound (`verifiers` parsed like `connectors`, byte for byte), too-short where it resolves at deploy.
    - At deployment, once `read` has passed, `secret-not-bound` says whether `verifiers` was malformed or parsed without this route, and prints the exact entry expected, `{"route":"…","owner":"…"}`. A delivery's `503` stays the same in every case.
    - `secret-too-short`: "the secret is shorter than the 16 bytes webhook verification needs; generate a longer one at the sender (GitHub accepts any length; `openssl rand -hex 32` gives 64 characters) and write it to the reference again". It never prints the length.
  - Owner-only set, keep and clear (`403`). Record `accepted_by`.
  - A replacement keeps the gate, and the response names the kept declarations. A profile deploy of a verify-gated verb that omits `verify` keeps the scheme, the reference and the whole `http` declaration (D4); only `verify=none` clears them.
  - Clearing the gate of a verb that runs as its owner (D22): a deploy with `verify=none`, on a verify-gated verb whose current record has `runs_as_owner`, is `400 invalid-input` unless the same deploy states `runs_as` (`owner` or `caller`). The detail, exactly: "verify=none removes the signature check from a verb that runs as its owner, so anyone could run it as the owner; add runs_as=owner to confirm that, or runs_as=caller to run it as each caller". The record is unchanged on refusal.
  - `verify=none` with an explicit `runs_as=owner`, on a verb whose `execute` admits the anonymous principal, deploys with a warning.
  - `llm` (S-1 A): deploying `llm=allow` with `verify` set, or setting `verify` on a verb that holds `llm`, is `400 invalid-input`, keyed on the effective grant after the write, so the order of the two deployments makes no difference. The detail: "a verify-gated verb cannot be granted llm in this version; write a work item and drain it from a schedule (see the webhook guide)", and it names `llm=deny` as the way to deploy. The `llm` parameter stays strict (`allow` or `deny`).
  - CAS (C-1 A): `http=true` with `requires: object-cas` is `400 invalid-input`, naming both.
  - The deploy response (D5): `warnings` is always present, an array of strings, empty when there are none; `http` is the effective declaration after the write. A profile deploy that removes `http` from a verb that had it warns.
  - A warning when `verify` is set on a verb that runs as the caller and imports `object`: "this receiver's writes count against the shared anonymous storage" (A-security-11).
  - Details (A-dx-7r): an unknown parameter of an unadvertised token names the feature ("unknown deploy parameter 'verify': it needs the feature 'webhook-verification', which this server does not advertise"); no deploy detail says "not supported by this server" once this task is done.
  - A rollback keeps `verify`, as a code replacement does.
  - Move `SecretValue` to `secrets.rs`.
- **Files:** `host/src/management.rs`, `host/src/wasm_exec/deploy.rs`, `host/src/wasm_exec/manage.rs`,
  `host/src/secrets.rs`, `host/src/egress.rs` (import path only).
- **Tests first:**
  - Each refusal with its code and order: a reference the deployer can't read whose `verifiers` lists them is still `secret-denied`.
  - A non-owner replace of a verify-gated verb is `403`.
  - A policy write that drops public execute is `400`.
  - A replace without `verify` keeps it.
  - A `verifiers` member listing two routes produces the warning.
  - A profile deploy that omits `verify` keeps the gate and the declared request headers.
  - The F5 refusal:
    - `verify=none` on a verify-gated `runs_as=owner` verb, with no `runs_as`, is `400` with the exact detail, and the verb stays verify-gated and runs as its owner;
    - with `runs_as=caller` it deploys, and the verb runs as the caller;
    - with `runs_as=owner` and public `execute` it deploys with the warning;
    - `verify=none` on a verify-gated verb that runs as the caller needs no `runs_as`.
  - The T7a cell for a verify-gated verb with only `RESTACT_WEBHOOK_VERIFICATION` off: `501` naming `webhook-verification`.
  - The `llm` refusal in both deploy orders, with the detail, and `llm=deny` deploying.
  - `http=true` with `requires: object-cas` refused, naming both.
  - `warnings` present and empty on a plain deploy; the effective `http` in the response; the `http`-removal warning; the anonymous-storage warning.
  - Each A-dx-7r detail: the unknown-parameter detail with the token off, both `secret-not-bound` cases with the expected entry, the `secret-too-short` text, and no response body containing "not supported by this server".
  - A rollback of a verify-gated verb keeps `verify`.
- **Not adopted:** `#[serde(deny_unknown_fields)]` on `HttpDecl` (T3 review m7). No main build writes `verify` before this task merges, and T26 keeps an unfinished token out of releases.
- **Done when:** the tests pass on Mem, Fs and PG.

### T21: the verifier pipeline and the entry gate
- **Implements:** D17, D18, D19, D21's claim fate for the replay claim. Critical review F2 (key cache) and F9 (body facts). Board: A-security-8r, A-security-12, item 3, A-security-1r, A-dx-10.
- **Owner:** host-engineer. **Depends on:** T8 (the pin and the claim fate under isolation), T15, T17, T18, T19, T20. **Size:** 195, so two dispatches: T21a, the key cache (`keys.rs` and its tests, about 45 with the second-resolve `503`), then T21b, the pipeline (about 150).
- **Scope:**
  - Add `http_verb/webhook/verify.rs`, steps 1 to 9 in the `:verb` `POST` arm:
    1. The size cap `RESTACT_WEBHOOK_MAX_BODY_BYTES` (default 12 MiB, lower-only). It bounds the MAC's content and the verb's input, not memory: the body arrives buffered under the router's 12 MiB limit, held under a `RESTACT_MAX_INFLIGHT` permit and the body deadline like any `/v1` body. Nothing new to build for that.
    2. The exact-route check.
    3. The execute check against the real caller.
    4. The header fields.
    5. The key: `accepted_by`, mount, `verifiers`, the owner's read as `registrant_principal(owner)` (store reads, every delivery), then the key value from the cache below, then the floor. Every failure here is the same `503` with the same detail and `Retry-After: 1`, so neither tells a sender which check failed. Nothing in steps 1 to 4 touches the secrets backend.
    6. The MAC, on a blocking thread under the semaphore of `max(2, cores / 2)` permits. One owner tag holds at most half of them.
    7. The claim.
    8. The account.
    9. The start re-stamp (T17), then `invoke_http` with the verified mark. The claim follows T7's claim-fate rules: its guard moves into the blocking closure beside the in-flight slot and the wasm permit, as #1306 moves `IdemClaim`. A request future dropped before the closure starts releases the claim; once it starts, only the outcome decides, so a client that disconnects mid-run changes nothing. Accept on a commit that returned `Ok` or a decodable worker response that reports one; release only on an error return, a status of 400 or more, a refusal before the verb ran, the pin refusal or a `Command::spawn` error; accept an unknown outcome and audit `outcome=unknown`.
  - The key cache, `http_verb/webhook/keys.rs` (D17):
    - Entries keyed by reference path, each value a `SecretValue` (moved to `secrets.rs` by T20), served for 30 s from its resolve. A sweep once a minute and a check on lookup drop expired entries. The 30 s, 5 s and 4 below are constants, not variables.
    - A miss resolves through `SecretsBackend::resolve` in `spawn_blocking`, never on the reactor. Concurrent misses for one reference share one resolve (single-flight). One owner tag has at most one resolve in flight. A delivery that needs a resolve for another reference of an owner whose one resolve is in flight does not wait: it gets the step-5 `503` with `Retry-After: 1` at once, audited `rate-limited`, and takes no resolve permit (D17). Deliveries for the reference already resolving still share that resolve. Resolves take a permit from a 4-permit semaphore; the permit moves into the blocking closure, so it bounds the blocking threads that backend calls hold even after a request gives up. The request timeout bounds a delivery's wait.
    - A resolve that errs or finds nothing is remembered for 5 s, then the delivery gets the step-5 `503` (`secret-unavailable`).
    - On a step-6 mismatch with a key resolved more than 5 s earlier: `try_acquire` a permit. With one, resolve again (single-flight) and check once more. Without one, refuse as a mismatch and audit `rate-limited`. A mismatch with a key resolved in the last 5 s is final, audited `mismatch`.
    - Invalidation: wrap the configured backend in a decorator whose `put` and `delete` drop the reference's entry, so every mount write path invalidates on this node.
    - The cache serves the file backend too.
  - `Restact-Webhook-Replay: 1` on an accepted replay.
  - The `guard-full` audit line carries `scope=owner` or `scope=host` from T17's `Full`, and the `503`'s detail names the scope and its variable: "the replay guard for this route's owner is full; the server operator can raise RESTACT_WEBHOOK_MAX_REPLAY_IDS_PER_OWNER", or "this server's replay guard is full; the server operator can raise RESTACT_WEBHOOK_MAX_REPLAY_IDS".
  - The entry gate in `invoke_core`, which the worker honours. It runs after the `requires` check, refuses in every frame but the root of an `invoke_http` call carrying the verified mark, and takes no claim. The mark is consumed at the root.
  - The facet path runs the same pipeline with no header fields, so it gets `403 signature-invalid`, reason `missing-header`.
  - `webhook-audit:` lines under the log target `restact.webhook.audit`, the step 1 to 4 lines rate-limited per reason with a dropped-line counter, and a counter `restact.webhook.deliveries` with `scheme`, `outcome` and `reason` labels and no route label (A-dx-10).
  - Run the delivery as anonymous (D19). Drop the delegation actor, the sub-token scope and `Idempotency-Key` at the swap, before idempotency handling. A verify-gated route never looks up, claims or stores an idempotency entry (T7).
- **Files:** `host/src/http_verb/webhook/verify.rs` (new), `host/src/http_verb/webhook/keys.rs` (new), `host/src/secrets.rs` (the invalidating decorator), `host/src/lib.rs`, `host/src/wasm_exec.rs`,
  `host/src/process_exec.rs`, `host/src/mcp_facet.rs`.
- **Tests first:**
  - Cargo and black-box `scripts/webhook-test.sh` cells, both backends:
    - a valid github delivery runs once;
    - the same delivery again gives `200`, empty, with the replay header;
    - a delivery while the first is in flight is `409` (a slow verb plus a concurrent request);
    - a `422` from the verb releases the claim, so a redelivery runs;
    - each `403` reason and the `503` for each step-5 condition, with byte-identical bodies and the same `Retry-After: 1` across the `503`s;
    - inherited-route `403`;
    - the oversize `413`;
    - compose, hook, schedule and facet are all refused;
    - a verified delivery's fuel lands on the webhook account;
    - the audit line contains the reason and not the signature;
    - a delivery with a stale timestamp, or with no signature field, never calls the backend (a counting test backend);
    - owner A's guard-full `503` leaves owner B's route accepting;
    - a body over a lowered `RESTACT_WEBHOOK_MAX_BODY_BYTES` is `413` (`too-large`), and a trickled delivery body is cut with `408` and its permit returns;
    - the claim's fate: a disconnect mid-run, then a resend, gives `409`; after the commit the resend gives `200` with `Restact-Webhook-Replay: 1`; exactly one write persists; a worker killed between its commit and its response leaves the identity accepted; all under both isolation modes;
    - a percent-encoded spelling of the route is answered as a replay;
    - the entry gate: a verify-gated verb reached through a named compose, a `*:` pattern, accessor dispatch, a hook, a schedule, a subscription or the facet answers `403` (the facet `signature-invalid`, reason `missing-header`) and takes no claim;
    - a delivery carrying `Idempotency-Key` writes no idempotency entry and is not served one, on Mem, Fs and PostgreSQL; an unsigned request with the same key gets the `403`, never a stored response; the verb sees no actor and no scope;
    - one owner's flood holds at most half the MAC permits, and another owner's delivery still verifies;
    - each `guard-full` detail;
    - the audit counter's labels, and the dropped-line counter under a burst of step 1 to 4 refusals.
  - Key cache unit tests, with a counting, slow test backend and an injectable clock:
    - 50 concurrent misses for one reference make one backend call;
    - a second delivery within 30 s makes none, and one after 30 s makes one;
    - a backend error is cached for 5 s, then retried;
    - while owner A's resolve for reference R1 is held open, a delivery for A's reference R2 gets `503` with `Retry-After: 1` at once, audited `rate-limited`, makes no backend call and holds no resolve permit; a delivery for R1 waits and shares R1's resolve; a delivery for owner B's reference resolves in parallel; once R1's resolve ends, R2 resolves on its next delivery;
    - a mismatch with a key older than 5 s refreshes once and verifies a rotated key; with all permits held it is refused and audited `rate-limited`; a mismatch within 5 s of a resolve makes no call;
    - a `put` or `delete` through the mount drops the entry;
    - a request that times out while its resolve runs leaves the permit held until the resolve ends, and the result still fills the cache.
  - **Inert variable.** `RESTACT_WEBHOOK_MAX_BODY_BYTES` follows the same rule: always parsed and validated; valid but inert, it logs `warning: <VAR> has no effect while RESTACT_WEBHOOK_VERIFICATION is off`, and under the release gate (T26) `warning: <VAR> has no effect: webhook verification is not in this release`.
- **Done when:** `scripts/webhook-test.sh` passes on both backends.
- **Review:** the A-security-14 review (section 0) reads this diff with T8's and T17's before T22.

### T22: webhook conformance, and switching it on
- **Implements:** the `webhook-verification` advertisement.
- **Owner:** test-engineer, then host-engineer. **Depends on:** T21, T16, T26. The switch-on waits on the A-security-14 review and the section 0 gates for this token's sentences, and lands in or after the PR carrying T23's webhook half and T25's section. It no longer waits on PR #90 item 7: under S-2 A the account has a finite default (D20, T19), so the draft's bound holds on a host with no quota. **Size:** 125.
- **Scope:**
  - Conformance checks gated on `webhook-verification`. They need a secret under the mount, so skip with a reason when setup can't write one. They cover each scheme's happy path and the main refusals.
  - Fill `service.httpVerbs.webhookSchemes`.
  - Add the Fs restart cell to `scripts/webhook-test.sh`: an accepted github delivery stays a replay after a restart. Every webhook leg starts its host with `RESTACT_DATA_DIR` (T17's durable-store rule).
  - Add a PG leg, and the PostgreSQL cells in `scripts/postgres-test.sh`.
  - A conformance leg with a secrets mount, so these checks run in CI rather than skip; `hmac` and `sha2` in `conformance/Cargo.toml`, cleared by cargo-deny.
  - Set the token's readiness constant (T26), which turns `RESTACT_WEBHOOK_VERIFICATION` on by default.
  - Add the `docs/configuration.md` rows for it, `RESTACT_WEBHOOK_MAX_BODY_BYTES` (it bounds the verified content, not buffered memory), `RESTACT_WEBHOOK_MAX_REPLAY_IDS` and `RESTACT_WEBHOOK_MAX_REPLAY_IDS_PER_OWNER`.
  - Extend the `RESTACT_QUOTA_FUEL`, `RESTACT_QUOTA_CALLS` and `RESTACT_QUOTA_WINDOW_SECS` rows with the webhook account's default (D20): while webhook verification is on, each owner's webhook account is capped at 65536 calls and 13107200000000 fuel per window for any dimension left unset, over `RESTACT_QUOTA_WINDOW_SECS` or else 86400 s; setting a variable applies it to principals and webhook accounts alike, so raising the account's cap means setting it (high) for principals too. The `RESTACT_QUOTA_STORAGE_BYTES` row says storage takes no webhook default.
  - A `scripts/webhook-test.sh` cell: with no `RESTACT_QUOTA_*` set, the boot line names the webhook account's default, and a receiver whose account is driven past a lowered cap (`RESTACT_QUOTA_CALLS=2`) answers `429` naming the owner's webhook account while the owner's own call is admitted.
  - Say in the PostgreSQL section that nodes need NTP, within 60 s of the database's clock (D21).
  - One `docs/configuration.md` row on several nodes (board item 15): identical `RESTACT_VERB_HTTP_*` and `RESTACT_WEBHOOK_*` values on every node; the in-flight slot and MAC permits are per node (N times the cap); PostgreSQL's per-owner count can overshoot between 10 s refreshes; NTP; a receiver under process isolation with `RESTACT_QUOTA_STORAGE_BYTES` set has its binary writes refused.
  - The `RESTACT_WEBHOOK_MAX_REPLAY_IDS_PER_OWNER` row states the `github` rate at the defaults (about 910 deliveries an hour per owner), that a full owner cap refuses all that owner's verify-gated routes for up to 72 h and GitHub never retries, and that a public-repository `github` receiver gets its own owner principal (board item 13).
  - If this sets the last readiness constant, it deletes T26's gate and its constants.
  - Add `webhook-replay.log` to the checkpoint and restore docs' artifact list, and say a reset keeps it.
  - Add a checkpoint and restore cell to `scripts/webhook-test.sh` (Fs): a delivery accepted before the checkpoint is still a replay after a restore.
- **Files:** `conformance/src/main.rs`, `scripts/webhook-test.sh`, `host/src/http_verb/mod.rs`,
  `host/src/discovery.rs`, `docs/configuration.md`.
- **Done when:** conformance passes on both backends, `make postgres-test` passes, and `make ci` is green.

### T23: the `restact mcp` bridge
- **Implements:** the bridge reach of D15 and ADR-0161's Channel reach; restactd#1157. Board: A-ai-1r, A-ai-5r, A-ai-6r, A-ai-17, A-dx-2r.
- **Owner:** mcp-engineer. **Size:** about 180 across two halves (the envelope adds 10 to the HTTP half).
- **HTTP half.** **Depends on:** T7, T10, T11. Ships in cut 5 with T16.
  - Read `httpVerb` from discovery.
  - **Whose error it is** (A-ai-1r). Open a tool error with the facet's lead text only when `httpVerb` is present, the status is one of that kind's statuses at 400 or more, and the content type is in `httpVerb.produces`. Anything else keeps "HTTP NNN". Server refusals keep their current shape.
  - **The result envelope** (A-ai-2r, Chris 2026-11-10; amends ADR-0137 D8 for HTTP verbs; ADR-0161 Channel reach). For #1157:
    - every HTTP verb's tool declares the `outputSchema` `{status: integer, location?: string, body?: S}`, `status` required, `S` the verb's declared output schema or any value;
    - `structuredContent` is always that envelope; `status` is the status the bridge received, never read from the body; `body` is the parsed JSON or the text of a text body; a binary body stays in its content block, with no `body`;
    - the content text leads with "the verb answered NNN", then "; Location: <value>" when there is one, marked "(cross-origin; not followed)" when it is, then the body text;
    - a `204`, or a `201` or `202` with no body, is `{status: N}`, a valid success;
    - a verb-set status of 400 or more is a tool error carrying the same envelope; ADR-0137 D8's non-object rule applies to `body`;
    - the status, `Location` and content type also go in `_meta["restact/http-response"]` for apps, never as the only carrier;
    - a plain (non-HTTP) verb's tool result is unchanged.
  - Add the HTTP parameters and an HTTP section to the `deploy_verb` description. `runs_as` takes `owner` or `caller`, behind `allow_verb_admin`; `llm` stays `deny` only.
  - The host's `warnings` merge into the bridge's own, as text and in `structuredContent.warnings`.
  - An options redeploy carries `http`, `request_headers`, `http_produces` and `redirects` over from `httpVerb`; an explicit argument overrides, and `http=false` is the only way to drop the declaration.
  - A tool whose declared header names fall outside the host's ceiling is omitted, or annotated "always 501 on this host".
  - Add a new suite, `cli/scripts/mcp/m13-http-verbs.sh`.
- **Webhook half.** **Depends on:** T20 (and T11's `verify`). Ships in cut 6 with T22.
  - Don't list a verify-gated verb as a tool. Its deploy returns `reachable: "signed deliveries only"` and no `invoke_verb` recipe, and the verb's resource says it is reachable only by a signed delivery.
  - `verify=none` and `runs_as` on a verify-gated verb need `allow_verb_admin`.
  - The `deploy_verb` description names the D22 rule ("clearing verify on a verb that runs as its owner also needs runs_as"), and the tool passes that refusal through as any other `400`.
  - `verify` and `verify_secret` in the `deploy_verb` description.
- **Files:** `cli/src/mcp/*`, `cli/docs/mcp/DESIGN.md`, `cli/scripts/mcp/m13-http-verbs.sh` (new), `Makefile` (`mcp-black-box`).
- **Tests first:**
  - Bridge cargo tests for each mapping.
  - m13 cells (HTTP half):
    - a real granted `303` end to end, through a tool that declares an output schema, validating, with the `Location` in both `structuredContent` and the text;
    - a `201` with `Location`, and a `204` against an object output schema, each a success whose `structuredContent` is `{status: N}` (plus `location`);
    - a `200` whose body is `{"status": 404}` comes back as `{status: 200, body: {"status": 404}}`;
    - a cross-origin `Location` is marked "(cross-origin; not followed)";
    - a plain verb's result keeps D8's shape;
    - a `409` tool error;
    - provenance: a non-problem `400` from hyper or axum, or a stub proxy's `502`, keeps "HTTP NNN";
    - host warnings in text and `structuredContent.warnings`;
    - an options redeploy keeps the declaration;
    - a tool whose names fall outside the ceiling is omitted or annotated.
  - m13 cells (webhook half): a verify-gated verb absent from `tools/list`; its deploy result's `reachable` and no recipe; `verify=none` without `allow_verb_admin` refused.
- **Done when:** `make mcp-black-box` is green.
- **Touches:** plugins (the `restact-client` bridge docs in T24).

### T24: docs and plugins, HTTP verbs
- **Implements:** docs for D1 to D16 and D24.
- **Owner:** docs-keeper. **Depends on:** T16 (draft from T11). **Size:** 90.
- **Scope:**
  - `docs/authoring-verbs.md`: the HTTP section. This is the release gate.
  - `docs/http-api.md`: statuses, header fields, caching and `Location`.
  - The `wit/README.md` worlds table, if T1 didn't finish it.
  - The plugin cheat-sheets: `publish-options.md`, `management-plane.md`, `script-verb-contract.md`, `http-cheatsheet.md`, `error-codes.md`, `discovery.md`, `sdk-cheatsheet.md`, `config-cheatsheet.md`. Then `make plugins-sync` and the `--update-lock` re-bless.
  - The subsystem note.
  - The CLAUDE.md capability paragraph.
  - An HTTP section in `cli/src/mcp/guide/` (A-ai-15r).
  - A triage row for `worker-integrity`.
  - One clean-room agent run against a local host: an agent with only the shipped docs and plugins writes and deploys an action that answers `201` with a `Location`. The transcript goes in the review file.
- **Done when:** `make plugins-check` and `make check-c4` are green. This section is in or before the PR that sets `verb-http-handler`'s constant.

### T25: docs and plugins, webhooks
- **Implements:** docs for D17 to D22.
- **Owner:** docs-keeper. **Depends on:** T22 (drafted from T21b, since it lands in or before the PR that sets `webhook-verification`'s constant). **Size:** 60.
- **Scope:**
  - A webhook guide under `docs/guides/`: the secret, `verifiers`, deploy, the replay semantics, and "anti-replay, not dedup". It also says:
    - `github` carries no timestamp, so after 72 h a captured delivery is accepted again, every 72 h. Its `X-GitHub-Delivery` is unsigned, so deduplicate on signed content, such as the identifiers in the payload. Prefer a sender's timestamped scheme where it offers one;
    - restoring an older checkpoint or a PostgreSQL backup forgets later identities, and a reset keeps them;
    - one owner can fill at most its share of the guard (`RESTACT_WEBHOOK_MAX_REPLAY_IDS_PER_OWNER`);
    - each owner's deliveries draw on a webhook account capped, on a host with no quota, at 65536 calls a day; past it they get `429` naming the account, and `github` never retries, so a busy receiver's operator sets `RESTACT_QUOTA_CALLS` and `RESTACT_QUOTA_FUEL` (D20);
    - a delivery that needs a key while another of the same owner's keys is loading gets `503` with `Retry-After: 1`, at most once per key every 30 s; a sender that retries sends it again, and a `github` delivery needs a redelivery (D17);
    - a key changed directly in OpenBao takes up to 30 s to apply on each node; a change through the mount applies at once on the node that made it;
    - clearing `verify` from a verb that runs as its owner needs an explicit `runs_as` (D22);
    - a verify-gated route ignores `Idempotency-Key`; the replay guard is its deduplication;
    - `set-at-if` is refused in an HTTP verb's call tree, and a verify-gated verb can't hold `llm` (D9, D22).
  - **The receiver pattern** (board item 16, ADR-0161 Consequences): answer every delivery `2xx` unless a retry is wanted, and never `3xx`; never run a model call or other slow work in the receiver, or in a hook on a path it writes; write a work item keyed by a signed identifier, never an unsigned header, and answer `202` within the sender's timeout; an owner-registered schedule (never a hook) drains a fixed batch per tick through `obj.query` and claims each item with `set-at-if` (the pattern needs `object-cas`, which `atomic-invocation` withdraws). What remains: a re-signed retry is a new identity, a crash repeats work once, and a subscription is best-effort and drops firings inside its min-gap. No subscriber-dedupe pattern.
  - **The sender's view** (A-dx-9r, A-security-8r, A-security-9r): what a sender sees on a resend (`409` during a run, the `200` replay after a commit, a new run after a release); GitHub's Redeliver of an accepted delivery within 72 h is a `200` replay; answer `2xx` for ignored events, since a released `github` delivery stays replayable by anyone holding its bytes until the secret rotates; revoke through `verifiers` or `read` before rotating; rotate per sender.
  - Signing recipes: openssl per scheme, the Stripe CLI, Standard Webhooks, `svix`, and GitHub's test vector.
  - A `verifiers` cheat-sheet, a webhook section in `cli/src/mcp/guide/`, and a triage row for `key-too-short`.
  - `docs/operate/observability.md`: the `restact.webhook.audit` target and the `restact.webhook.deliveries` counter.
  - One clean-room agent run against a local host: an agent with only the shipped docs and plugins builds a `github` work-item receiver. The transcript goes in the review file.
  - The cheat-sheet rows.
  - The error codes `signature-invalid` and `invalid-verb-response`.
  - `docs/configuration.md` cross-links.
- **Done when:** `make plugins-check` is green.

### T26: the release gate
- **Implements:** D2 (readiness and the release gate). Chris's F6 ruling (2026-11-10).
- **Owner:** host-engineer. **Depends on:** T3. **Size:** 50.
- **Scope:**
  - In `host/src/http_verb/mod.rs`, one readiness constant per token, both `false`: one for `verb-http-handler`, one for `webhook-verification`.
  - Each switch's default follows its constant: off while `false`, on once `true`. T16 and T22 set them; nothing else does.
  - A pure function of (the token's constant, whether this is a release build, whether the switch is on). It refuses when the switch is on, the constant is `false` and the build is a release build. The boot line names the variable and says the feature is not finished in this build. `config_from_env` calls it with `!cfg!(debug_assertions)`, read at that one call site.
  - A release build is any build without `debug_assertions`: `make build-release`, the release tarballs and both images. The black-box suites build debug hosts, so they keep the switches as staging controls.
- **Files:** `host/src/http_verb/mod.rs`, its tests.
- **Tests first:**
  - The pure function in every combination: only switch on, constant `false` and release build refuses, and its message names the variable.
  - Each switch's default equals its constant.
  - Each switch variable appears in `docs/configuration.md` exactly when its constant is `true`. Read the file from the test, so a switch-on change that forgets the doc row fails, and so does a doc row that lands early.
  - The tag check against a fixture tree holding `wit/http.wit` with the constant `false`; the profile check against a fixture profile with `debug-assertions = true`.
  - The release check also fails while a set constant's token lacks its `m13` suite or its doc section, and refuses to tag a commit holding `wit/http.wit` while `verb-http-handler`'s constant is `false`.
  - The artifacts (A-security-10r): a static check fails when a Cargo profile used for release artifacts sets `debug-assertions`; the release workflow runs each built binary with each unfinished switch on and expects the refusal; `image-boot-smoke.sh` gains a `--release` cell. The docs say an embedder whose own profile turns `debug-assertions` on voids the gate.
  - Under the release gate an inert dependent variable logs `warning: <VAR> has no effect: webhook verification is not in this release`, and the fatal line reads `fatal: RESTACT_WEBHOOK_VERIFICATION=on, but webhook verification is not finished in this release; unset the variable or set it to off`.
  - Whichever change sets the last constant deletes the gate and its constants.
- **Done when:** the tests pass and clippy is green. It must merge before the public release (section 0).
- **Touches:** CI (the release workflow and the image boot smoke). No doc row: the switches stay undocumented until T16 and T22. Under the scope fallback, the changelog, the release notes and the `RESTACT_WEBHOOK_VERIFICATION` row say webhook verification is not in this release.

### T27: the `restact` CLI
- **Implements:** ADR-0161 Channel reach (the CLI). Board item 6 (CLI-2 A, CLI-3 A, CLI-4 B, CLI-5 PR 6).
- **Owner:** host-engineer (per roster). **Depends on:** T3 (PR-5 half), T20 (PR-6 half). **Size:** 90 to 100.
- **PR-5 half** (ships in cut 5, never cut):
  - `restact deploy` gains `--http`, `--request-header` (repeatable), `--http-produces` (repeatable) and `--redirects`, and `RunsAsArg` gains `Caller`. Each flag is refused locally, naming the feature, when discovery lacks its token. A human-mode deploy prints the host's `warnings` to stderr.
  - `restact call`: a `201`, `302` or `303` with a `Location` exits 0 and prints the `Location` to stderr; `--json` includes `location`. A repeatable `--header` is refused locally with the declared list when discovery lists the verb, and sent as given otherwise (`--get`/`--post`, or a verb absent from the caller's discovery).
  - Whose error it is: the bridge's three-part test (T23, A-ai-1r): the verb's own error only when `httpVerb` is present, the status is one of that kind's statuses at 400 or more, and the content type is in `httpVerb.produces`; else "HTTP NNN".
- **PR-6 half** (ships in cut 6): `--verify <scheme>` and `--verify-secret <ref>`, and the line "replayed: the verb did not run" when a response carries `Restact-Webhook-Replay: 1`. There is no `--llm allow`, since a verify-gated verb can't hold `llm`.
- **Files:** `cli/src/` (the client core and the command line, not `cli/src/mcp/`), `scripts/cli-test.sh`, `docs/cli.md`, the plugin cheat-sheet rows that teach the CLI path, and `restact-pins.env` at the release ritual.
- **Tests first:** `scripts/cli-test.sh` cells:
  - each deploy flag accepted with its token and refused locally, naming the feature, without it;
  - `--runs-as caller` deploys;
  - the host's `warnings` on stderr in human mode;
  - `restact call` on a `201` with `Location` exits 0 and prints it, and `--json` carries `location`;
  - `--header` with an undeclared name refused locally with the declared list, and sent as given with `--post` against a verb the caller's discovery does not list;
  - provenance: a verb's own `text/plain` `409` is the verb's error; a non-problem `400` from hyper, or a stub proxy's `502`, is "HTTP NNN";
  - PR-6 half: `--verify` and `--verify-secret` round trip; the replay line on a replayed delivery.
- **Done when:** `scripts/cli-test.sh` passes, `cargo clippy -p restact` is green, and `make plugins-check` is green.
- **Touches:** plugins (cheat-sheet rows), docs (`docs/cli.md`).

## 4. Advertisement

- `verb-http-handler` is advertised only after T16 merges, with the default switched on in the same
  change, in or after the PR carrying T23's HTTP half and T24's section (section 0, Flips). Before that, a default host refuses the parameters (`400`), refuses an import of
  `request`/`response`, and answers `501` for a stored HTTP verb (D2, D3).
- `webhook-verification` is advertised only after T22, and only where `verb-http-handler` and
  `secrets-management` are advertised too, in or after the PR carrying T23's webhook half and T25's
  section.
- At the public release each token is either switched on (complete on both backends, documented,
  default on) or refused by T26 in a release build. A staging variable never reaches a release in a
  usable state (Chris, 2026-11-10).
- Scope fallback: `verb-http-handler` alone at the public release, through T16, T23 (HTTP half),
  T27 (PR-5 half) and T24; `webhook-verification` after it (section 0). PR 6, T25, T23's webhook
  half and T27's PR-6 half then wait.

## 5. Size

- **Implementer:** about 3,100 turns across 33 or 34 dispatches (30 tasks; T17, T21 and T23 take
  two each, and T19 may). The board's additions are T23's growth to about 170 and T27's 90 to 100;
  T5's split keeps its 150. The rulings add about 65 (T19's default 20, T23's envelope 10, T21a's
  `503` 5, T17's rename 5, T17's durable-store rule 30, T22's rows and cell 5, less 5 each on T1 and T14 for four worlds). The
  largest single dispatch is T21b (150).
- **test-engineer:** about 1,000 turns. **Review and fix rounds:** about 1,300 turns, plus the
  A-security-14 review before T22.
- **Total:** about 4,950 to 6,450 agent turns.
- **Code:** about 15,000 to 25,000 lines in all, Rust, shell, conformance and docs (the board's
  estimate, A-engineer-6r), about half of it tests.
- **Critical path:** T1 → T5a → T5b → T6 → T8 → T15 → T21a → T21b → T22, about 935 turns. The
  verb-only path ends at T16, about 755 turns. T11 also waits on the schema approval (T2).
- **Calendar:** with three lanes and two heavy CI slots, 12 to 16 working days for both tokens and 8
  to 11 for the verb token alone, counted from 2026-11-10, plus review latency on the schema PR.
- **Suggested PR cut:**
  1. T1 (the approved `wit/` change), with T2 in the same PR if the schema approval has come, else
     T2 on its own as soon as it does;
  2. T3 + T4 + T4a + T7a + T18 + T26 (T7a and T26 are what let it merge to main early; T3 carries
     the stamped `requires`, so the scope fallback is available from here);
  3. T5a, T5b, T6 to T8;
  4. T9 to T14;
  5. T15 + T16 + T23 (HTTP half) + T27 (PR-5 half), with T24's HTTP section in it or merged before
     (`verb-http-handler` switched on);
  6. T17, T19 to T22 + T23 (webhook half) + T27 (PR-6 half: the verify flags), with T25's section in
     it or merged before (`webhook-verification` switched on);
  7. the rest of T24 and T25.

## 6. Recommendations on PR #90's open items

### Item 1: the WIT text and the worlds

**Decided (Chris, 2026-11-10): option D,** the curated set of four worlds. This is also the
`wit/` approval under ADR-0116 for T1, covering `wit/http.wit` exactly as below. PR #90's WIT text
names the same four worlds (the spec lane writes it).

**Options considered.**
- **A. Ten worlds, one per existing world.** This plan's recommendation before the board.
  - Buys: every capability set keeps a named world, and discovery's world name stays a function of
    what the verb imports.
  - Costs: about 40 lines of WIT, ten more values in the x-restact `world` enum, and a doubled
    feature table in the SDK's `build.rs`.
- **B. Two worlds:** `plugin-http-handler` and the superset.
  - Buys: less WIT.
  - Costs: an object-and-HTTP verb has no exact world to name, so discovery has to invent a name or
    report the superset, which over-reports.
- **C. No worlds,** interfaces only.
  - Costs: cargo-component and wit-bindgen guests need a world to generate against, so every
    author writes their own. This also breaks the convention in `wit/README.md`.
- **D. A curated set of four worlds. The board's recommendation (W-1 A, 6/6); chosen.**
  `plugin-http-handler`, `plugin-object-http-handler`, `plugin-object-compose-event-http-handler`
  and the superset `plugin-object-compose-event-llm-http-handler`. Discovery reports a verb of any
  other combination as its base world, with `request` and `response` listed in `interfaces`.
  - The board restates item 1 with corrected facts: discovery emits no `llm` worlds;
    wit-component prunes imports a guest never calls; `generate!` accepts an inline world; the host
    cannot infer the world an author chose.
  - Buys: four worlds instead of ten, and no doubling of the world set by each later gated
    interface.
  - Costs: discovery's world name is no longer exact for the other six combinations; the
    `interfaces` list carries the difference.
  - The board's W-2 (how T11 derives `llm` and HTTP world names under A) is moot under D.
  - So T1's text has four worlds, T2's `world` enum gains four names, T11 reports the base world
    plus `interfaces` for the other combinations, and T14 maps each SDK combination to the
    smallest of the four that includes it.

**Exact approved text.** A new file, `wit/http.wit` (copied to `host/wit/http.wit`):

```wit
package rest-act:plugin@0.1.0;

// REST:ACT HTTP verbs (feature `verb-http-handler`): the request that started a
// frame, and the verb's own HTTP response. Added as two gated interfaces in the
// same package, like `object` and `llm`; the `invoke` export is unchanged and its
// payload is the response body. Only a verb deployed with `http=true` may set a
// response; the host validates every setter (ADR-0161).

interface request {
    use types.{invocation-error};

    /// The method of the request that started this frame, or the
    /// method of the synthetic request every other frame sees.
    method: func() -> string;

    /// The value of a request header field that the verb declared
    /// in `request_headers`, matched case-insensitively; none when
    /// the request does not carry it. An undeclared name is an
    /// error (`invalid-input`) that names `request_headers`.
    header: func(name: string) -> result<option<string>, invocation-error>;
}

interface response {
    use types.{invocation-error};

    /// Set the response status. Refused (`invalid-verb-response`)
    /// when the status is outside what this verb may answer.
    set-status: func(status: u16) -> result<_, invocation-error>;

    /// Set a response header field from the allowed set.
    set-header: func(name: string, value: string) -> result<_, invocation-error>;

    /// Set the content type, one of the verb's declared types.
    set-content-type: func(value: string) -> result<_, invocation-error>;
}

world plugin-http-handler {
    include plugin;
    import request;
    import response;
}

world plugin-object-http-handler {
    include plugin-object;
    import request;
    import response;
}

world plugin-object-compose-event-http-handler {
    include plugin-object-compose-event;
    import request;
    import response;
}

/// The superset: the world the host binds and the script runners import.
world plugin-object-compose-event-llm-http-handler {
    include plugin-object-compose-event-llm;
    import request;
    import response;
}
```

The interface text is the draft's, word for word. Each world includes its base world instead of
repeating that world's imports, as `llm.wit` and `event.wit` already do. No other world of the
package gains a counterpart (D24). The draft's own example
writes `include plugin; import request; import response;`, which is the same thing for the first
world.

### Item 2: the names

**Decided (Chris, 2026-11-10): option A,** the names as drafted. The names are the tokens `verb-http-handler` and `webhook-verification`, and the variables
`RESTACT_VERB_HTTP_HANDLERS`, `RESTACT_WEBHOOK_VERIFICATION`, `RESTACT_VERB_HTTP_REQUEST_HEADERS`
and `RESTACT_VERB_HTTP_REDIRECT_ORIGINS`.

**Options considered.**
- **A. As drafted. Chosen.**
  - Buys: the token matches the world suffix (`-http-handler`), so token, world and interface read
    as one feature. The three verb variables share one prefix, `RESTACT_VERB_HTTP_`, and the
    webhook switch is named for its token.
  - Costs: the token differs from the issue's original `http-verbs`.
- **B. The review's spelling:** `http-verbs` and `RESTACT_HTTP_VERB_*`.
  - Buys: a shorter token.
  - Costs: the token no longer matches the world names.

**Host-only names in ADR-0161,** approved with the rest (the board's renames of the two replay
caps, A-dx-11):
- `RESTACT_WEBHOOK_MAX_BODY_BYTES`, the verified-content cap, lower-only, default 12 MiB.
- `RESTACT_WEBHOOK_MAX_REPLAY_IDS`, the replay guard's capacity, default 262144.
- `RESTACT_WEBHOOK_MAX_REPLAY_IDS_PER_OWNER`, one owner's share of it, default a quarter of the host cap.

### Item 5: replay identities survive a restart

**Decided (Chris, 2026-11-10): option A.** A filesystem host keeps accepted delivery identities
across a restart, as drafted; T17's Fs half proceeds.

**Options considered.**
- **A. Yes, as drafted. Chosen.**
  - Buys: no restart window. `github` has no timestamp and a 72-hour retention, so with the
    in-memory guard a delivery captured from a log or a proxy replays once after every restart
    (every upgrade and redeploy) for three days. PostgreSQL meets the rule anyway.
  - Costs: the Fs journal in T17, about 60 implementer turns plus tests. It adds an `fdatasync` per
    accepted delivery, boot-time load and compaction, one more store artifact for checkpoints and
    restores, and a crash window between a commit and the identity's sync (ADR-0161 residual risk).
- **B. No.** The draft would weaken it to a SHOULD.
  - Buys: an in-memory guard on Fs and a smaller T17.
  - Costs: the replay-after-restart window above. It is narrow for the timestamped schemes (at most
    about 10 minutes) and three days for `github`.

## 7. Where the draft and the host disagree, or the draft is silent

None of these edits the draft here. Each is a sentence for PR #90, which the spec lane writes.

The board's recommended sentences for PR #90 are in `spec/decisions/board-0161/board-report.md`,
section "PR #90 sentences the board recommends". Chris approved all of them on 2026-11-10, with
items 2, 13 and 14 riding along; each token's set gates its flip once PR #90 carries it (section
0). Where the list below and the board's differ, the board's is the later text, except item 7.

1. **Commit predicate and composed actions. This one changes behaviour.**
   - The draft discards the writes "of the frame that set it and of the frames beneath it".
   - The engine commits each frame when it returns (ADR-0046 is per frame too), so a composed
     action's writes are durable before its HTTP caller sets 409.
   - ADR-0161 D7 narrows the host instead: an HTTP verb may compose functions only.
   - The draft has no rule that lets a server refuse such a deployment. Add "A server MAY refuse to
     deploy an HTTP verb whose call graph names an action", or require subtree buffering. The MAY
     is recommended.
   - Board: this conflicts with D7-1 A (5/6), a fixed v1 refusal of an HTTP verb's call to an
     action on every server, which a server that buffers whole subtrees later lifts behind its own
     token. The board's sentence replaces the MAY.
2. **Events.** The commit predicate lists writes, hooks, idempotency and the replay claim, but not
   events the frame published. The host drops them at 400 or more (D10). Add "publishes no event the
   frame published".
3. **The `Location` origin.**
   - "Resolves it against the request's own origin" assumes the server knows its public origin. A
     server behind a TLS-terminating proxy often does not.
   - For the path form, resolving against any fixed origin gives the same result.
   - Suggest "against an origin; accepted when the result keeps that origin" (D11).
4. **Preconditions when the status isn't 200.** The validator and its evaluation are 200-only. The
   draft doesn't say what `If-Match` or `If-None-Match` do on a function that answers 404. The host
   ignores them and serves the verb's status. One sentence would settle it.
5. **A credential on a signed delivery.** The draft assumes the sender is anonymous ("which is the
   anonymous caller's unless the verb runs as its owner"). It doesn't say what happens when a signed
   delivery also carries a valid bearer. The host runs it as anonymous either way (D19, per the
   2026-11-05 decision), after authenticating the credential. The draft should say so.
   - Board: a MUST (r1 6/6); the sentence is in the board's list.
6. **Concurrency of deliveries.**
   - E12 moves compute cost to the webhook account but says nothing about concurrency.
   - A host that keys its in-flight cap on the principal would put every sender in the shared
     anonymous bucket with public traffic.
   - The host keys it on the webhook account (D20). Suggest a SHOULD that concurrency limits follow
     the cost account.
7. **An unbounded owner account.** "A server MUST bound each webhook account" next to the reference
   default "the size of the owner's own account": on a host with no quota configured (the reference
   host's default), the owner's account has no bound, so neither does the webhook account. Suggest
   "bound it whenever the owner's own account is bounded", or name a separate minimum.
   - Board (S-2 B, 4/6): rewrite http:1000-1004 and :1021-1022 to fit the purpose clause.
   - **Decided otherwise (Chris, 2026-11-10, S-2 A):** the host gives the webhook account a finite
     default on a host with no quota (D20), so the draft's MUST holds as written and T22 does not
     wait on this item. The approval of "all the board's sentences" also covers S-2 B's rewrite,
     which no longer fits: it would relax the bound for a server with no quota. Recommended for
     PR #90 instead: keep the MUST, and make the reference default at :1092 read "the owner's own
     account's caps where they are set, and otherwise a finite default of the server's choosing".
     This needs a maintainer's confirmation before the spec lane writes it.
8. **Scheme fields and the ceiling.** The draft doesn't say that verification reads the scheme's
   fields whatever the ceiling holds, so a reader may think a ceiling without `x-hub-signature-256`
   disables verification. The host reads them directly (D17). One sentence would settle it.
9. **A narrowed ceiling and discovery.** A verb whose declared names fall outside a narrowed ceiling
   (the operator drops a name it had added, or an identity header takes a default name) answers 501, but the draft doesn't say whether discovery still lists it (it says "omit" only for a
   missing token). The host keeps listing it, since the descriptor is still accurate.
10. **Lapse with no request timeout.** "MAY lapse, but not while the first delivery could still be
    running" has no bound when a server runs without a request timeout, which the reference host
    allows (`RESTACT_REQUEST_TIMEOUT_MS=0`). The host uses twice the maximum verb wall time plus
    60 s (D21). This is informative, not a conflict.
    - Moot under the board's lapse (D21): Mem and Fs claims never lapse, and PostgreSQL's lapse
      reads no request timeout.
11. **Names drift.** The issue and the security review say `http-verbs` and `RESTACT_HTTP_VERB_*`,
    while the draft says `verb-http-handler` and `RESTACT_VERB_HTTP_*`. Item 2 is decided for the
    draft's names, so the issue text should be brought in line.
12. **Clearing `verify` from a verb that runs as its owner. The host is stricter.**
    - The draft asks a server only to warn about `verify=none` on a public verb that runs as its
      owner.
    - Per Chris's ruling of 2026-11-10, the host refuses `400` a deployment that clears `verify`
      from such a verb unless it states `runs_as` (D22). A deployment that states it deploys as on
      any other server.
    - Suggest "A server MAY refuse a deployment that clears `verify` from a verb that runs as its
      owner unless the deployment states how the verb runs", so the refusal is conformant on paper.
    - Board: a MUST, 4/6 (arc and rst: MAY).
13. **A default ceiling name on the fixed deny.**
    - "MUST refuse to start with a ceiling that names a field on the fixed deny", read literally,
      refuses boot when a configured identity header equals a name in the reference host's default
      list, which the operator never wrote.
    - The host drops that name from the effective ceiling and logs it (D12).
    - Suggest the refusal apply to names the operator adds, and say that a default name on the deny
      is not part of the ceiling.
14. **What `rate-limited` promises.**
    - The audit table says a server limits work "without refusing a delivery whose signature
      verifies".
    - Under D17, while forged deliveries hold every resolve permit, a delivery signed with a key just
      rotated on another node is refused, because it does not verify against the key this node
      holds. The sender's retry verifies within 30 s.
    - Suggest "whose signature verifies against the key the server holds".
    - It also covers D17's second resolve for one owner: that delivery is refused `503` and audited
      `rate-limited` before any key for its reference is held, so no signature has been checked
      against a key the server holds.

## 8. Issues to file after the release

The board's follow-ups (`spec/decisions/board-0161/board-report.md`, "Post-release issues"). None is filed yet;
each becomes a `gh issue create` in stackumi/restactd with the post-release Program:
- An owner-facing verification status for a verify-gated verb.
- `restact webhook sign`, to sign a test delivery from the CLI.
- An owner-only `forget` for a replay identity.
- A discovery hash of the settings every node must share (ADR-0161 Residual risk, Several nodes).
- A variable of its own for the webhook account's caps, so an operator can raise them without
  capping principals (D20, Alternatives). File it only if operators ask.

The board's re-keying of owner-registered hook usage to the webhook account (R-2) is not filed:
the hooks a delivery fires bill their registrant, and PR #90 scopes the draft's promise to the
delivery's own tree (D20, Chris 2026-11-10).
- Joining the replay accept to the commit's transaction, fenced on the holder token (D21).
- The A-security-5 follow-up: narrow what a worker holds (drop `RESTACT_SECRETS_TOKEN_FILE` and take
  the mount pattern from `WireRequest`, `PR_SET_DUMPABLE` 0 in the parent, review the compile-cache
  HMAC key `WireRequest` hands the worker, weigh uid, landlock or seccomp separation).

Already filed: restactd#1311 (the `quota.rs` detail that promises a credit for deleting objects or
blobs, which does not exist).
