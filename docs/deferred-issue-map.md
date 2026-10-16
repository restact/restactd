# restact backlog → GitHub issues

Generated once on 2026-10-06 by stackumi's migration tool (stackumi/stackumi#563; ledger at `docs/notes/deferred-migration-ledger-2026-10.json` in that repo). Source: `DEFERRED.md`, `TODO.md` at 7d08937d7b2d3de64c59980765d851b408377563.

| Source | Outcome |
|---|---|
| restact DEFERRED.md: Generic JWT verification (RS256/ES256 + JWKS / OIDC) | closed before migration (done): struck in source: SHIPPED |
| restact DEFERRED.md: OIDC verify: cache the parsed `DecodingKey` | [#202](https://github.com/stackumi/restactd/issues/202) |
| restact DEFERRED.md: OIDC deps: bump `jsonwebtoken` 9→10 and `ureq` 2→3 | merged into [#216](https://github.com/stackumi/restactd/issues/216) |
| restact DEFERRED.md: Cryptographic signing + transparency log | [#203](https://github.com/stackumi/restactd/issues/203) |
| restact DEFERRED.md: Canonical policy matchers | closed before migration (done): struck in source: SHIPPED (ADR-0032) |
| restact DEFERRED.md: Cross-node create-only and verb critical section on the Post | [#204](https://github.com/stackumi/restactd/issues/204) |
| restact DEFERRED.md: The inheritance walk skips an unreadable ancestor (object pl | [#205](https://github.com/stackumi/restactd/issues/205) |
| restact DEFERRED.md: `readers:` evaluation cost before quota | [#206](https://github.com/stackumi/restactd/issues/206) |
| restact DEFERRED.md: Vendored QuickJS C CVE watch | [#207](https://github.com/stackumi/restactd/issues/207) |
| restact DEFERRED.md: Pinned monty version / advisory watch | [#208](https://github.com/stackumi/restactd/issues/208) |
| restact DEFERRED.md: `rsa` crate / Marvin advisory watch | [#209](https://github.com/stackumi/restactd/issues/209) |
| restact DEFERRED.md: Ambient `identity.groups()` accessor | closed before migration (done): struck in source: SHIPPED (ADR-0027 addendum) |
| restact DEFERRED.md: Python static type-checking tier | [#210](https://github.com/stackumi/restactd/issues/210) |
| restact DEFERRED.md: Formal verification of the security kernels (Kani + AI-draft | [#211](https://github.com/stackumi/restactd/issues/211) |
| restact DEFERRED.md: Conformance items for the redeploy write-ACL replacement rul | [#212](https://github.com/stackumi/restactd/issues/212) |
| restact DEFERRED.md: Should an entity's owner be able to shadow a collection owne | [#213](https://github.com/stackumi/restactd/issues/213) |
| restact DEFERRED.md: Conformance items for the fresh-key / coupled-mode deploy ga | [#214](https://github.com/stackumi/restactd/issues/214) |
| restact DEFERRED.md: Body-transfer deadlines + stateless CSRF protection | [#215](https://github.com/stackumi/restactd/issues/215) |
| restact DEFERRED.md: `ureq` 2 → 3 migration (HELD) | [#216](https://github.com/stackumi/restactd/issues/216) |
| restact DEFERRED.md: `reqwest` 0.12 → 0.13 migration (HELD) | [#217](https://github.com/stackumi/restactd/issues/217) |
| restact DEFERRED.md: Verb subscriptions: capture role/group/scope/claim grants at | [#218](https://github.com/stackumi/restactd/issues/218) |
| restact DEFERRED.md: PostgreSQL: carry the pre-delete snapshot across the event t | [#219](https://github.com/stackumi/restactd/issues/219) |
| restact DEFERRED.md: PostgreSQL: a node's start-up drain re-fires unclaimed retai | [#220](https://github.com/stackumi/restactd/issues/220) |
| restact DEFERRED.md: `$policy` writes silently drop an unknown `deny` key instead | [#221](https://github.com/stackumi/restactd/issues/221) |
| restact DEFERRED.md: `provider` label on `restact.llm.calls`/`restact.llm.tokens` | [#222](https://github.com/stackumi/restactd/issues/222) |
| restact DEFERRED.md: Checkpoint hardening | [#223](https://github.com/stackumi/restactd/issues/223) |
| restact DEFERRED.md: Events / triggers / scheduling | closed before migration (done): Row itself says FULLY IMPLEMENTED. Shipped: schedules and subscriptions firing loops in host/src/lib.rs:1390-1421 (ADR-0045), registrations in host/src/registrations.rs. Cron syntax is covered by the  |
| restact DEFERRED.md: Guest `event.publish` from the scripting tiers | closed before migration (done): Row says IMPLEMENTED; wit/event.wit exists in the restact snapshot (event publish import) and host/src/discovery.rs advertises it; MOO chat uses it. |
| restact DEFERRED.md: Events under process isolation | closed before migration (done): Row says IMPLEMENTED; host/src/process_exec.rs:493 republishes the worker's events to the parent's bus. |
| restact DEFERRED.md: SSE / request-timeout interaction | closed before migration (done): host/src/lib.rs:1465-1495: custom timeout middleware exempts the SSE subscribe path (is_sse_subscribe) from RESTACT_REQUEST_TIMEOUT_MS. |
| restact DEFERRED.md: Domain interaction hooks + `profile-interaction` example | [#224](https://github.com/stackumi/restactd/issues/224) |
| restact DEFERRED.md: Non-`application/wasm` source languages | [#225](https://github.com/stackumi/restactd/issues/225) |
| restact DEFERRED.md: Collections (query conventions) + JSON:API representation | [#226](https://github.com/stackumi/restactd/issues/226) |
| restact DEFERRED.md: Object-data capability: binary values | [#227](https://github.com/stackumi/restactd/issues/227) |
| restact DEFERRED.md: Object ownership transfer/grant + readable `$policy` | closed before migration (done): struck in source: SHIPPED (ADR-0034) |
| restact DEFERRED.md: Object-data performance: large values + lock map | [#228](https://github.com/stackumi/restactd/issues/228) |
| restact DEFERRED.md: Atomic-invocation / transactional data consistency | [#229](https://github.com/stackumi/restactd/issues/229) |
| restact DEFERRED.md: Object-listing (`GET /v1`) follow-ups | [#230](https://github.com/stackumi/restactd/issues/230) |
| restact DEFERRED.md: Host capability tier (external/effectful abilities: HTTP / s | closed before migration (superseded): spec/decisions/0051-host-capability-tier-broker.md header: Status rejected (2026-08-08), nothing implemented (no wit/capability.wit, broker or host-capabilities token); the downstream consumer decline |
| restact DEFERRED.md: Native verbs + host embedding API (the extension SDK) | closed before migration (done): struck in source: SHIPPED (ADR-0052) |
| restact DEFERRED.md: Host capability tier — increments deferred even after the ba | closed before migration (superseded): These increments extend ADR-0051's capability tier, which was rejected 2026-08-08 (spec/decisions/0051-host-capability-tier-broker.md) and never built; there is no base to increment. |
| restact DEFERRED.md: Presentation verbs — increments deferred after the base land | [#231](https://github.com/stackumi/restactd/issues/231) |
| restact DEFERRED.md: A resuming range cursor for `Store::query` | closed before migration (done): struck in source: SHIPPED (ADR-0077, accepted 2026-08-08) |
| restact DEFERRED.md: Targeted live-view invalidation | closed before migration (done): spec/decisions/0083-targeted-live-view-invalidation.md status accepted 2026-08-08, both halves shipped; half 1 stackumi/restactd#55 (099e1f4), half 2 stackumi/restactd#57 (f45ef88); host/src/discovery.r |
| restact DEFERRED.md: `identity.invoker()` — the host-asserted frame originator | closed before migration (done): struck in source: SHIPPED (ADR-0084, accepted 2026-08-10, PR #62) |
| restact DEFERRED.md: Reusable `restact-sdk` guest crate | closed before migration (done): struck in source: SHIPPED (ADR-0036) |
| restact DEFERRED.md: Cloud `Executor` backends | [#232](https://github.com/stackumi/restactd/issues/232) |
| restact DEFERRED.md: `wit-bindgen` currency — generate bindings in `build.rs` and | [#233](https://github.com/stackumi/restactd/issues/233) |
| restact DEFERRED.md: Async / streaming verbs in the guest SDK | [#234](https://github.com/stackumi/restactd/issues/234) |
| restact DEFERRED.md: Wikilinks + superscript/subscript in the markdown render ver | [#235](https://github.com/stackumi/restactd/issues/235) |
| restact DEFERRED.md: `wasmtime` major cadence — stay on the 48 LTS, revisit at 60 | [#236](https://github.com/stackumi/restactd/issues/236) |
| restact DEFERRED.md: Two hygiene items found in the 2026-09 dependency audit | [#237](https://github.com/stackumi/restactd/issues/237) |
| restact DEFERRED.md: Five committed `bindings.rs` files have drifted from the can | closed before migration (done): Commit 084463a "ci: fail on drift between committed bindings.rs and wit/" added `make check-bindings` (scripts/check-bindings.sh), wired into .github/workflows/ci.yml:105-106; examples/README.md docum |
| restact DEFERRED.md: `wkg` OCI publish of the frozen WIT | [#238](https://github.com/stackumi/restactd/issues/238) |
| restact DEFERRED.md: Per-verb OpenAPI input schemas | [#239](https://github.com/stackumi/restactd/issues/239) |
| restact DEFERRED.md: A CONDITIONAL `conformance/` check for verb `description` | [#240](https://github.com/stackumi/restactd/issues/240) |
| restact TODO.md: M7.2: Deferred to M18 (conformance `fixture()` probe-and-ski | [#241](https://github.com/stackumi/restactd/issues/241) |
| restact TODO.md: M18.1: Added `AUTHZ/OBJPOL-ENFORCE` (object-policy *enforcem | [#242](https://github.com/stackumi/restactd/issues/242) |
| restact TODO.md: MOD-T6: ADR counts fixed (README + development.md → 0001–004 | [#243](https://github.com/stackumi/restactd/issues/243) |
| restact TODO.md: MIN-2: Documented at the deadline-computation site: the wall | [#244](https://github.com/stackumi/restactd/issues/244) |
| restact TODO.md: MIN-8: `201` module-upload now carries `Location` (the verb' | [#245](https://github.com/stackumi/restactd/issues/245) |
| restact TODO.md: MIN-19: Fixed the headline cross-ref bug — the broken `({#co | [#246](https://github.com/stackumi/restactd/issues/246) |
