# Formal Verification of the REST/ACT Host — Feasibility Research

**Status:** research report for future consideration — no verification work has been started.
**Date:** 2026-07-19.
**Method:** multi-agent deep-research sweep (5 search angles, 21 primary sources fetched, 104
claims extracted, top 25 adversarially verified by 3 independent votes each → 24 confirmed,
1 refuted) combined with a systematic map of this repo's security-critical code surfaces.
Confidence labels below are per-claim outcomes of that verification pass.

---

## Bottom line

**Formally verifying core security guarantees of the REST/ACT host is technically feasible and
practically achievable today — for a specific and valuable subset.** AI-assisted formal
verification of Rust crossed a practicality threshold in 2024–2026, but only for *pure,
synchronous, loop-light* code. The host is unusually well-shaped for it: the C1/C2 enforcement
cores are already pure, factored, and `unsafe`-free. The async request path, tokio concurrency,
and the wasmtime embedding are **out of reach** of current tools and should stay covered by the
existing test suites and (future) fuzzing. AI is a **proof-labor multiplier, not a verification
autopilot**: spec design, invariant discovery, and abstraction choice remain human work as of
2026.

---

## Part 1 — What the research established

### 1.1 The Rust verification tool landscape

Rust verification splits into **bounded model checking** (Kani: MIR → Goto-C → CBMC) and
**deductive / dialect verifiers** (Verus, Prusti, Creusot, Aeneas), each with disqualifying
limits for whole-codebase verification *(confidence: high; [HATRA '24 survey], [Kani ASE '26],
[verify-rust-std goal])*:

- **Kani**: guarantees are *bounded* (unbounded structures like linked lists resist proof);
  verifies only monomorphic code; struggles with loops absent experimental loop contracts;
  misses data races, aliasing/lifetime UB, and un-stubbed intrinsics/FFI. Its experimental
  function/loop contracts can yield unbounded guarantees in some cases.
- **Verus**: can verify `unsafe` Rust but requires a macro-mediated *extended Rust dialect* —
  existing code must be **rewritten**, not merely annotated.
- **Prusti / Creusot / Aeneas**: handle only safe Rust (per the survey's exclusion criteria);
  they can still verify safe *clients* of unsafe code via trusted specs. (A stronger claim —
  that Prusti/Creusot *categorically* cannot reason about unsafe Rust — was **refuted 0–3** in
  verification; the survey-based exclusion above is the defensible form.)

**The hard constraint for this host** *(high; [Kani ASE '26] — the Kani team's own stated
soundness assumptions, a statement against interest)*: Kani verification assumes **sequential
execution (no threads or async)**, does not model Stacked/Tree Borrows aliasing (the primary UB
class in unsafe Rust), executes FFI outside CBMC's memory model unless stubbed, and its contract
language does not address generics beyond per-monomorphization, dynamic trait dispatch, or
concurrency. Corroborated by Kani's live docs (concurrent code is compiled as sequential with a
warning). **Verification effort must therefore target synchronous, monomorphic, loop-light
kernels — not the axum request path or the wasmtime embedding.**

**Maturity trajectory** *(high; [verify-rust-std goal], [HATRA '24 survey])*: the Rust project
accepted the official 2024H2 `verify-rust-std` goal (instrument a std fork with safety
contracts; verify with Kani/Verus/Creusot/Prusti; renewed 2025H1). As of Oct 2024 Kani was the
only tool explicitly supporting std verification and the effort was "just beginning"; by
2025–2026 the campaign had grown to ~725 hand-written Kani harnesses plus 50+ VeriFast proofs
with four tools (Kani, VeriFast, Flux, ESBMC transcoder) in CI. The field moves quarterly —
snapshots go stale fast.

### 1.2 Production precedents — Kani on security-critical Rust

**Kani runs in production CI at scale on Rust that executes untrusted input — the closest
existing precedent to this host** *(high; [Kani ASE '26], [AWS blog])*: proof harnesses run on
every code change in **Firecracker** (the VMM behind AWS Lambda/Fargate), **s2n-quic**,
**Hifitime**, and the std-lib campaign (16,000+ harnesses per change — possibly counting
verification runs rather than all-passing). In evaluation it found **eleven bugs across those
four codebases that testing and fuzzing missed** (Table 2: s2n-quic 2, Firecracker 2, Cedar 1,
Hifitime 6), including:

- an s2n-quic encoding-boundary bug that survived **~16.7 M libfuzzer iterations** (10+ minutes)
  — Kani found the failing assertion in **20 seconds**;
- a silent logic bug in **Cedar** despite Cedar's differential testing against a formal Lean
  reference model.

**The metering / trust-boundary precedent maps directly onto this host** *(high; [AWS blog],
[Kani Firecracker case study] with the public fix commit `7909c5e`)*: Kani applied to
Firecracker's **I/O rate limiter** found five bugs, the most significant a **rounding error
letting guests exceed their prescribed I/O bandwidth** (by up to 0.01%, timing-dependent and
untestable deterministically) — precisely the bug class REST/ACT's fuel/quota debit arithmetic
could harbor. Kani harnesses on Firecracker's **VirtIO stack** found that an untrusted guest
could configure a virtio queue partially overlapping the MMIO region, crashing Firecracker on
boot — a guest-triggered **DoS at the trust boundary** (note: a DoS, *not* a sandbox escape;
citing it as evidence of finding confidentiality bugs would overreach).

### 1.3 AI/LLM-driven proof synthesis — what the numbers actually say

**Verifier-in-the-loop AI specification works today when the spec language is an extension of
Rust itself** *(high; [Kani ASE '26], Hifitime Phase II)*: an AI coding assistant with shell
access ran a propose → `cargo kani` → observe → refine loop, annotating **84 functions with
`ensures`** and **41 with `requires`**, yielding **153 unbounded functional-correctness proofs**
that uncovered **six previously unknown bugs**. Three AI-generated contracts were wrong
(self-referential postcondition causing solver timeout; overly broad symbolic input pulling
`sin()` into the SAT formula; const-fn incompatibility) — **all three caught by Kani rather than
human review**, and diagnosed + fixed by the assistant from Kani's output in the same session.
Load-bearing caveat: the verifier only catches specs *inconsistent with the code* — a **vacuously
weak spec still verifies**, so spec *adequacy* still needs human review. Single case study,
author-team self-report.

**Function-level LLM proof synthesis for Verus is strong — given pre-written specs** *(high;
[AutoVerus], [KVerus], [VeruSAGE])*:

| System | Result | Notes |
|---|---|---|
| **AutoVerus** (Microsoft, OOPSLA 2025) | **>90%** (137/150) correct proofs on its benchmark of non-trivial Rust proof tasks | Peer-reviewed, Distinguished Artifact Award; benchmark self-constructed; specs/proofs written in Rust itself |
| **KVerus** (Ant Group, 2026; retrieval-augmented, Claude Sonnet 4.0) | **80.2%** (251/313) across three single-file benchmarks vs 56.9% for AutoVerus under the same LLM/toolchain, at <½ the tokens | Non-peer-reviewed self-evaluation; the AutoVerus baseline was re-run under a toolchain that degraded it ~24% |
| **VeruSAGE** (Microsoft, 2026) | **81%** of 849 tasks from eight real Verus-verified systems, hands-off generic coding agent (Sonnet 4.5), 7.2 min/task | Memorization ruled out: **83%** on 157 tasks from the Atmosphere OS, unreleased until after all models' training cutoffs |

The caveat all three share: these are **proof completion for pre-written specifications on
small / already-verified code**, not end-to-end verification of unspecified systems.

**At repository scale — the setting closest to this host — LLM verification is roughly a coin
flip** *(medium; [KVerus], single non-peer-reviewed preprint, author-chosen benchmarks)*: on
benchmarks with cross-file dependencies KVerus achieves **51.0%** success; a multi-round
prompting baseline achieves **4.5%** (naive prompting essentially fails on multi-module code).
The one real-systems landing: **Asterinas** (Rust OS kernel), where the pipeline produced
upstream-accepted proofs for 23 previously-unverified functions covering 21.0% of the
memory-management module's proof code (~8× over prompting baselines) — **but 10 of 15
state-machine transitions remained unproven due to incorrect specs**. (Ant Group both authored
KVerus and backs Asterinas, so upstream acceptance is partly intra-organizational.)

**Rust→Lean extraction pipelines (Aeneas/Hax on production crypto code)** *(high; [RV experience
report], independently corroborated by the public `p3-hax-lean-fri-pipeline` repo — merged
`aleph-prover[bot]` PRs #1 and #3, Feb 2026)*: AI provers reliably close *mechanical*
obligations — control-flow/structural lemmas (monad inversions, if-bounds, enum case-splits),
linear arithmetic with mild side conditions, simp-closeable boilerplate. Three classes remain
manual: **domain-specific algebraic identities** needing curated Mathlib lemma selection, **loop
invariants** on recursive extracted functions ("we did not observe AI provers bypassing the
inherent difficulty of finding the right invariant"), and **axiomatization of external
interfaces**. On a concrete production target (Plonky3's FRI round scheduling), the Aleph prover
autonomously closed **2 of 6** stated bounds/boundary theorems via auditable GitHub PRs, 4 still
at `sorry` as of July 2026 — a ~33% autonomous close rate. Results are from cryptographic Rust;
generalization untested.

**The shape of the work** *(medium — one dissenting verifier vote; [RV experience report], [Kani
ASE '26])*: as of 2026, AI provers are a **productivity multiplier on mechanical proof
obligations** but do not change the fundamental shape of verification: specification design,
invariant discovery, and choice of mathematical abstractions remain human proof-engineering
tasks. (The dissent: AI *can* discover invariants on small benchmarks — AutoVerus >90% includes
invariants; NeuroInv 99.5% on 150 Java programs — but no credible source shows AI performing
spec design or abstraction selection for real systems software; vericoding benchmarks report
only 44.2% (Verus) / 26.8% (Lean) for end-to-end spec+proof.) For REST/ACT this means the
expensive step is writing correct specs for properties like C1 ("the object capability never
exceeds caller authority") or C2 (function purity) — AI then discharges much of the proof labor,
with the verifier catching AI spec errors inconsistent with the code.

---

## Part 2 — The host's verification surface (codebase map, 2026-07-19)

Facts gathered by a systematic sweep of `host/src` at the time of this research.

### 2.1 Size, shape, and the free win

- **~30,469 LOC of Rust across 44 files** in `host/src` (6,996 of which is `http_tests.rs`, the
  in-crate integration tests). Largest production files: `lib.rs` 2,447 · `wasm_exec.rs` 1,885 ·
  `wasm_exec/data.rs` 1,840 · `store.rs` 1,755.
- **Async throughout the outer layer**: full tokio + axum; the wasm execution core runs
  synchronously inside `spawn_blocking` under a bounded semaphore; the JWKS fetch (`ureq`,
  blocking) is driven via `spawn_blocking`.
- **Zero `unsafe`**: the workspace sets `unsafe_code = "forbid"` plus `unwrap_used`/
  `expect_used`/`panic = "deny"` on non-test code. **This removes the entire memory-safety
  verification burden** — the type system covers it, and the verification target reduces to
  *logic* correctness (exactly where Kani/Verus effort pays off).
- Dependencies: axum 0.8, tokio 1, wasmtime/wasmtime-wasi 45, serde/serde_json, sha2/hmac,
  jsonwebtoken 10 (`rust_crypto`), ureq 2, optional sqlx 0.8 (`postgres` feature).

### 2.2 The policy/ACL kernel — `policy.rs` (755 LOC) — **fully pure**

No `async`/`await`/tokio/filesystem/`Store`/network references anywhere in the file. All
functions are pure computations over `Principal` + matcher data + an optional instance-attribute
`BTreeMap`. This is the Cedar-shaped "extractable policy kernel" — **already extracted**.

- Types: `Action`, `ObjectBinding`, `Policy`, `Subject` (the matcher vocabulary), `PropScope`,
  `PropAcl`, `PropertyDef`, `ObjectPolicy`.
- `Subject::parse` **fails closed** to `Subject::Never` on anything unknown; `try_parse` is the
  strict management-path variant; `is_valid_prop_matcher_name` keeps the `$`/`@` reserved
  namespaces unrepresentable.
- Decision core: `Subject::matches`/`matches_ctx` (the single matcher-eval core),
  `Policy::allows`, `PropAcl::allows_read_ctx`/`allows_write_ctx`,
  `ObjectPolicy::allows_read_ctx`/`allows_write_ctx`/`allows_delete_ctx`.
- `parse_subjects`/`render_subjects` are the single wire codec shared by `Policy`, `PropAcl`,
  and `ObjectPolicy`. 17 in-file `#[test]`s.
- 19 files consume the kernel; `.allows(...)` production call sites: `wasm_exec.rs`,
  `management.rs` (×2), `registrations.rs`, `wasm_exec/data.rs`.

### 2.3 C1 enforcement (capability ≤ caller authority) — factored, not duplicated

- `store.rs`: `object_policy_from_attrs` — the **single point** reconstructing an
  `ObjectPolicy` from stored attributes (~11 call sites).
- `wasm_exec/data.rs`: `check_object_write` (the shared write-authorization core),
  `check_object_size`, `object_read_allowed` (documented as the single object-level read gate
  shared by `read_object`, `buffered_prop_read`, and `object_get_at`), `object_get_at`,
  `buffered_prop_read`, `buffered_prop_write_check`.
- `wasm_exec/props.rs`: `prop_read`, `prop_write_check` (reserved-scope + per-property ACL,
  returning a `Deny` variant).
- The two write cores have **3 production call sites** (`persist_atomic` re-validation under
  lock; the buffered synchronous write; `write_object_props`); the `allows_*_ctx` context-eval
  appears at ~18 sites clustered in `wasm_exec/data.rs`, all routing through
  `object_policy_from_attrs` + the pure kernel.
- The HTTP data plane (`data_plane.rs`) holds **no inline authz** — it delegates entirely into
  the shared cores. Authorization is **re-checked inside `persist_atomic` under the write
  lock**, so a decision gone stale between buffer and commit fails closed.

### 2.4 C2 enforcement (function purity) — under ~10 code locations

- Deploy-time (static): `validate_function_call_edges` (~20 LOC — a `Function` may not declare a
  call edge to an `Action`) and `validate_call_patterns` (a `Function` may not declare a dynamic
  `*:<verb>` compose pattern) in `wasm_exec/deploy.rs`.
- Runtime (dynamic): two `forbidden-side-effect` 403 gates in `wasm_exec.rs`, each guarded by
  `self.kind == VerbKind::Function`; the compose gate `call_allowed` in
  `wasm_exec/types.rs` (exact + wildcard); error mapping in `http_util.rs`.

### 2.5 C3 (shared compose budget) — the hostile terrain

- `HostState` implements `wasmtime::ResourceLimiter` (memory/table caps);
  `instantiate_and_call` is the single place both request and validate paths drive a component
  (`limiter`/`set_epoch_deadline`/`set_fuel`).
- The **compose boundary-debit** is a ~50-line region tightly coupled to wasmtime
  `Store`/`StoreContextMut` fuel APIs: `build_linker` hand-wraps `compose.invoke` as
  `compose_invoke_trampoline`, which lends the parent frame's unburned fuel to a shared
  `AtomicU64` pool (`reserve_fuel`/`refund_fuel`), zeroes the parent store, dispatches the
  child, then reclaims — the mechanism enforcing "one shared budget across the whole composition
  tree."
- **`quota.rs` (487 LOC) is decoupled from wasmtime** — it takes a `fuel: u64` scalar. Windowed
  fuel/calls accounting (ADR-0057) + independent storage-bytes tracking; `Quotas`, `QuotaHit`,
  `Usage`, `QuotaStore`; 11 in-file `#[test]`s. This is the direct Firecracker-rate-limiter
  analogue.

### 2.6 Identity chain

- **`auth.rs` (448 LOC) — pure.** Zero async/I/O. `Principal`, `TrustedHeaders`, `AuthError`,
  `Claims`; `principal_from_trusted_headers`, `authenticate`, `scalar_claims`, `verify_hs256`
  (pure HMAC-SHA256). JWT verification and `Principal` construction are separable pure
  functions. 17 `#[test]`s.
- **`oidc.rs` (819 LOC) — mixed, with the impurity isolated behind the `JwksProvider` trait**
  (`HttpJwksProvider` does the blocking HTTPS fetch; `StaticJwksProvider` is the pure double).
  `OidcVerifier`, `pin_algorithm`, `verify_time`, `scalar_string` are pure verification logic.
  25 `#[test]`s.

### 2.7 State/store layer

- `store.rs` (1,755 LOC): the `Store` trait; `MemStore`/`FsStore` (+ `pg/store.rs` behind the
  feature). 28 `#[test]`s.
- `coordinator.rs` (288 LOC): fixed striped `Vec<Arc<Mutex<()>>>`, `with_locks` acquires stripes
  in sorted+deduped order → deadlock-free by construction. 5 `#[test]`s.
- `persist_atomic` (`wasm_exec.rs`, ~90 LOC): builds the `Pending` write set (instance /
  `@shared` / foreign `set-at`), sorts by key, two-phase commit inside
  `coordinator.with_locks` — Phase A reloads and **re-validates each key through
  `check_object_write`** (all-or-nothing on any failure); Phase B writes. The pure decision
  logic is already extracted; `persist_atomic` itself interleaves store I/O, locking, and
  lifecycle-hook staging (coupled to the `Store`/`Coordinator` traits, not to concrete
  backends).

### 2.8 Existing assurance base (seed material for specs)

~365 in-crate Rust test functions (225 `#[test]` + 140 `#[tokio::test]`, 43 `#[cfg(test)]`
modules; densest: `store.rs` 28, `oidc.rs` 25, `policy.rs`/`auth.rs`/`registry.rs` 17 each);
32 shell suites in `scripts/` with ~442 assertion-like lines; the external `conformance/` runner
(1,555 LOC) with 89 conformance cases incl. a dedicated `authz_checks` section.

---

## Part 3 — Feasibility tiers for the REST/ACT host

Synthesis-level inference (confidence: medium — the mapping to this host is judgment layered on
the verified claims above, not itself a source-verified claim).

### Tier 1 — provable now, Hifitime-scale effort (weeks; one engineer + AI assistant)

Plain-Kani annotation of existing code — no dialect rewrite, no architecture change:

| Target | Example provable properties |
|---|---|
| **`policy.rs`** (pure, 755 LOC) | `Subject::parse` of unknown input always yields `Never` (fail-closed); no matcher grants an anonymous principal unless `public`; `allows_write_ctx` implies a matcher non-trivially matched; `parse_subjects`/`render_subjects` round-trip; reserved `$`/`@` namespaces unrepresentable |
| **`quota.rs`** (pure arithmetic) | No overflow / no negative balance in debit; window-rollover correctness; storage tally monotonicity — the direct Firecracker rate-limiter analogue |
| **`auth.rs`** (pure) | `Principal` construction properties; `verify_hs256` correctness against a reference; claims-parsing fail-closed behavior |
| **The C1 write/read cores** | Function-level contracts on `check_object_write` / `object_read_allowed` / `object_policy_from_attrs`: every accepted write satisfies the object policy for the acting principal; read gate equivalence across the three read paths |

### Tier 2 — feasible with modest refactoring

- **C2 purity gates**: the deploy-time validators are trivially harnessable; the runtime gates
  need "function frames never reach a side-effecting host call" stated as per-function
  contracts.
- **`persist_atomic` decision logic**: extract the pure "compute write set + validate" step from
  the Store/Coordinator interleaving to make the all-or-nothing property provable.
- **`coordinator.rs` ordering**: the sorted+deduped stripe-acquisition (deadlock-freedom
  argument) is small and pure enough to harness.
- **`oidc.rs` pure path**: `pin_algorithm` (alg-confusion resistance), `verify_time`
  (fail-closed time validation) — the `JwksProvider` seam already isolates the I/O.

### Tier 3 — out of reach with current tools; keep testing/fuzzing

- **The C3 compose fuel trampoline**: coupled to wasmtime `StoreContextMut` (FFI-adjacent,
  concurrent). *Partial mitigation*: extract the ledger arithmetic into a pure module
  ("total fuel across pool + all frames never increases"; reserve/refund/zero invariants) and
  verify that with wasmtime stubbed — worthwhile, since this is exactly where a
  Firecracker-style accounting bug would live.
- **Whole-host non-interference / information flow** (e.g. "a lifecycle hook cannot exfiltrate
  the triggering caller's identity", run-as-caller confinement as a hyperproperty): no practical
  Rust hyperproperty tooling surfaced in the research (an argument from absence — nothing on
  this survived the verification gate either way).
- **The async axum request path, tokio concurrency, the wasmtime embedding itself**: excluded by
  Kani's sequential-execution assumption. The ~365 Rust tests, 89 conformance cases, and shell
  suites remain the right tool here — consistent with the eleven-bugs evidence that model
  checking *complements* rather than replaces testing/fuzzing.

### Recommended pilot (when/if this is picked up)

1. **AI-drafted Kani contracts on `policy.rs` + `quota.rs`, wired into CI** — the Hifitime
   workflow: the assistant writes `#[kani::proof]` harnesses + `requires`/`ensures` contracts,
   runs `cargo kani`, refines from counterexamples; a human reviews spec *adequacy* (the
   verifier cannot catch vacuously weak specs).
2. If that lands: extend to the **`check_object_write`/`object_read_allowed` C1 core**.
3. Then: **extract + verify the fuel-ledger arithmetic** (the C3 pure module above).
4. Ambitious follow-on, only if unbounded proofs of the full matcher semantics are wanted as a
   spec artifact: a **Verus or Lean model of the policy kernel** (Cedar-style
   "verification-guided development" — an executable model + differential testing against
   `policy.rs`).

---

## Part 4 — Caveats, refuted claims, open questions

### Caveats (from the research verification pass)

- **Self-reporting bias is pervasive**: the strongest quantitative results come from tool
  authors evaluating their own tools (Kani paper by the AWS Kani team; KVerus by Ant Group,
  which also backs Asterinas; AutoVerus and VeruSAGE by Microsoft's Verus-adjacent teams). The
  load-bearing facts were independently corroborated, but success-rate framing is favorable.
- **Benchmark scope inflation**: the 80–91% LLM success rates are for proof completion given
  pre-written specs on function-level or already-verified code — not end-to-end verification of
  unspecified systems. Repository-level (51%) is the relevant comparison for a real codebase.
- **Time-sensitivity is acute**: the Oct-2024 survey snapshot was already partially superseded
  by 2025–2026 (VeriFast, Flux, ESBMC in verify-rust-std; Kani loop contracts maturing). This
  field moves quarterly — **re-check the landscape before starting the pilot.**
- **Coverage gaps in the surviving evidence**: no claims about Cedar's own Lean verification
  effort, seL4 person-years, VeriWasm, s2n, HACL*, or Cranelift/Wasmtime verification survived
  the 3-vote gate, so the "verified access-control/sandboxing precedents" leg rests only on the
  Firecracker/Cedar-via-Kani evidence, and **effort calibration beyond the single Hifitime case
  study is unanswered**. Likewise nothing survived on information-flow/non-interference tooling
  for Rust, so its infeasibility is an argument from absence.
- **"The verifier gates AI specs" holds only for specs inconsistent with the code** — vacuously
  weak or wrong-intent specs still verify and need human review.
- The Part-3 feasibility mapping is synthesis-level inference, not a verified source claim.

### Refuted in verification (0–3)

- ~~"Creusot and Prusti cannot reason about unsafe Rust (and Prusti additionally lacks full
  automation), ruling them out for verifying unsafe-heavy layers like FFI or wasmtime
  bindings."~~ — as stated by the project-goals page this was refuted; the defensible form is
  the survey's exclusion criterion (§1.1).

### Open questions

1. **What did the verified access-control precedents actually cost?** No effort-calibration
   claims (Cedar's Lean effort, seL4 person-years, VeriWasm, s2n/HACL*) survived verification —
   so "person-months for a Cedar-style verified policy kernel over REST/ACT's matcher
   vocabulary" is unknown.
2. **Is there any practical tooling for information-flow / non-interference in Rust** — e.g.
   proving a lifecycle hook cannot exfiltrate the triggering caller's identity, or
   run-as-caller confinement as a hyperproperty? Nothing in the surviving evidence addresses
   hyperproperty verification for Rust at all.
3. **Can Kani-style verification be soundly composed with an async executor** — verifying
   synchronous kernels plus a separately-argued "the async layer only sequences calls to
   verified kernels" obligation — or do the sequential-execution assumptions leak? No surviving
   source addresses sound composition for tokio-based hosts.
4. **How do LLM agents perform on spec *inference* (not proof completion) for unspecified
   production code at repository scale** — i.e. what fraction of the Hifitime workflow transfers
   to a codebase with cross-module invariants like REST/ACT's registry/policy/store interplay,
   where Asterinas showed 10 of 15 state-machine transitions failing on incorrect specs?

---

## Sources

All verified claims trace to these primary sources (fetched 2026-07-19; 21 fetched, those below
carried the surviving claims):

- [Kani ASE '26]: *Kani at scale / Hifitime Phase II* — <https://arxiv.org/pdf/2607.01504>
- [HATRA '24 survey]: *Surveying the Rust Verification Landscape* (Le Blanc & Atlee, U. Waterloo)
  — <https://arxiv.org/pdf/2410.01981>
- [verify-rust-std goal]: Rust project 2024H2 goal, *std verification* —
  <https://rust-lang.github.io/rust-project-goals/2024h2/std-verification.html>
- [AWS blog]: *How open-source projects are using Kani* (Nov 2023) —
  <https://aws.amazon.com/blogs/opensource/how-open-source-projects-are-using-kani-to-write-better-software-in-rust/>
- [Kani Firecracker case study]: *Using Kani to validate security boundaries in AWS Firecracker*
  — <https://model-checking.github.io//kani-verifier-blog/2023/08/31/using-kani-to-validate-security-boundaries-in-aws-firecracker.html>
- [AutoVerus]: *AutoVerus: Automated Proof Generation for Rust Code* (OOPSLA 2025) —
  <https://arxiv.org/abs/2409.13082>
- [KVerus]: retrieval-augmented Verus proof generation + Asterinas case study (Ant Group, 2026)
  — <https://arxiv.org/pdf/2605.03822>
- [VeruSAGE]: coding agents + Verus tooling on real verified systems (Microsoft, 2026) —
  <https://arxiv.org/pdf/2512.18436>
- [RV experience report]: AI provers on Rust→Lean-extracted production crypto (Runtime
  Verification, 2026) — <https://arxiv.org/pdf/2605.30106>
- Additional fetched sources informing the sweep (claims did not individually survive the
  verification gate or were merged): *How We Built Cedar* (<https://arxiv.org/pdf/2407.01688>),
  *seL4 CACM retrospective*
  (<https://cacm.acm.org/research/sel4-formal-verification-of-an-operating-system-kernel/>),
  *VeriWasm* (<https://cseweb.ucsd.edu/~dstefan/pubs/johnson:2021:veriwasm.pdf>),
  *WaVe* (<https://cseweb.ucsd.edu/~dstefan/pubs/johnson:2023:wave.pdf>),
  *Crocus/veri-isle Cranelift lowering verification*
  (<https://cfallin.org/pubs/asplos2024_veri_isle.pdf>),
  *Baldur* (<https://arxiv.org/abs/2303.04910>),
  *Verina* (<https://arxiv.org/pdf/2505.23135>),
  *ExVerus* (<https://arxiv.org/pdf/2603.25810>),
  *VeruSyn* (<https://arxiv.org/pdf/2602.04910>),
  Trail of Bits, *Why fuzzing over formal verification*
  (<https://blog.trailofbits.com/2024/03/22/why-fuzzing-over-formal-verification/>),
  and an ACM practitioner study (<https://dl.acm.org/doi/10.1145/3763174>).
