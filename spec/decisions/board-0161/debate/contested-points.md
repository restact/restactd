# Contested points: ADR-0161 board, debate round 1 (2026-11-10)

## Phase 1 tally
| Motion | Approve | Approve with conditions | Object |
|---|---|---|---|
| M1 WIT shape | ai, dx, engineer, security | architect, restact | none |
| M2 D7 functions-only | ai, architect, engineer, security | dx, restact | none |
| M3 execution model | none | all six | none |
| M4 isolation and trust | ai, dx | architect, engineer, restact, security | none |
| M5 webhook account, D22, F5 | none | all six | none |
| M6 replay guard | none | all six (security: **object unless A-security-1 and A-security-2**) | conditional |
| M7 key cache | ai, architect, dx, engineer, restact | security | none |
| M8 response rules, ceiling, deny | ai, architect, engineer | dx, restact, security | none |
| M9 switches and release gate | restact | ai, architect, dx, engineer, security | none |
| M10 plan | none | all six | none |
| M11 names | ai, architect, engineer, restact, security | dx | none |
| M-final | none | all six | none |

No motion has an unconditional objection. The conditions are amendments, so each motion's outcome depends on which amendments pass. Below, by motion: where members agree in substance but propose different mechanisms (a **merge** question), and where they actually disagree (a **contest**).

## Facts that changed after Phase 1. Read these before responding.
1. **The Idempotency-Key claim lifetime (security F1) is a live bug on main.** It is filed as restactd#1306 and is being fixed. The claim now lives in the blocking closure, and Pending claims are no longer evicted at the cache cap. Research B7 confirms that an HTTP/1.1 FIN drops the future while the verb commits. The replay guard can reuse the same structure.
2. **The `Location` serialization (D11 and F8, which M8 carries) is an open redirect as written.** `/.//evil.example/x` serializes to `//evil.example/x`. The T4a code review and research C3 found this independently. The facilitator will add a fix-the-fact clause to D11: "a path-form value whose serialization begins `//` is refused". T4a's fix is in progress. Members may comment on it, but it is not a motion.
3. **T3 has landed the exhaustive `identity_headers` derivation**, the condition of security M8. Each header now carries its source variable. The boot line for a dropped default is logged at `info` and names the variable. DX's A-dx-4 asks for `warning:`.
4. **Research B4.** Nothing pins the record across the worker IPC, not even a code sha. The claim-to-commit time can reach about 90 s + ε at defaults, against D21's 90 s lapse.
5. **Research B6.** 0018 is the next free migration number. sqlx silently applies a lower-numbered migration added later.
6. **Research A1 and A2.** GitHub never auto-retries, and a redelivery keeps the same `X-GitHub-Delivery`, which contradicts draft :994. The other senders retry `409`, `501`, `503` and timeouts, and they re-sign each attempt.

## By motion

### M1: WIT shape
- **Contest: ten worlds, or a curated set?**
  - architect A-architect-8 recommends the llm-precedent curated set:
    - `plugin-http-handler`;
    - `plugin-object-http-handler`;
    - `plugin-object-compose-event-http-handler`;
    - the superset;
    - discovery reporting the base world plus `request` and `response` in `interfaces`.

    Failing that, the ADR records that no further gated interface adds a world family before #1302.
  - restact A-restact-9 instead fixes T11's world derivation for `llm` as well as `http`. Its F10 argues that the case for ten worlds rests on a label that discovery already drops for llm.
  - Research B3 bears on both: unused imports are dropped from the component, and `generate!` accepts an undeclared inline world. The SDK's `build.rs` cannot do the latter.
  - engineer, security, dx and ai approve ten worlds and weigh this lightly.
- **Contest: may T1 merge early?**
  - restact A-restact-8: T1 does not merge to main without a go decision on switching `verb-http-handler` on before the release.
  - architect A-architect-9: T1 starts now on a branch, and item 1 gates only PR 1's merge.
  - These may be compatible. Members should say whether they are.

### M2: D7
- **Contest: is the PR #90 sentence a MAY or a fixed v1 refusal?**
  - restact wants a fixed v1 refusal: `400 invalid-call-graph` at deploy and a named run-time code, relaxed later by a token. If it stays a MAY, `service.httpVerbs` must say whether action calls are admitted.
  - The plan and engineer N1 have a MAY.
  - dx A-dx-6d asks that the detail name the workaround.

### M3: execution model
- **Merge: `set-at-if` in an HTTP frame.** It is raised by architect A-architect-3, engineer A-engineer-1, restact A-restact-2 (which adds `remove-at`) and ai. All agree it must be stated and tested.
  - Open: is it refused in every HTTP frame (engineer, architect), or is the draft sentence a MAY (engineer N1)?
  - Open: does `object-cas` stay advertised?
- **Merge: Idempotency-Key on a verify-gated verb.**
  - architect A-architect-6: ignored.
  - restact A-restact-5: covered in D14.
  - security A-security-6: D19 drops the actor, the sub-token and Idempotency-Key before idempotency handling.

  Pick one wording.
- **restact A-restact-3:** buffered events keep ADR-0158's replay floor. Nobody opposes it so far.
- **architect A-architect-4:** one root-request carrier, with `invoke_http` as a wrapper over `invoke_core`. engineer's T5 split (A-engineer-6) touches the same seam.
- **The D16 envelope applies to `handle` only, with strict keys.** Proposed by dx A-dx-3 and ai A-ai-8. Research C2 says platforms teach `statusCode` and `Response`, and a wrong key silently gives 200 elsewhere. No member opposes.

### M4: isolation
- **Merge: four mechanisms for one gap.** The worker commits before the parent re-validates, so a disagreement answers 500 while the writes persist and the claim is released.
  - architect A-architect-2: pin the parent's resolved declaration in `WireRequest`. Re-validation guards the response edge, not the commit. Claim, accept and release are parent-only.
  - restact A-restact-1: the worker commits on the same verdict the parent will serve. State the compromised-worker residual.
  - engineer A-engineer-3: a record pin in `WireRequest` refuses a skewed worker before it runs. The ADR states that commit integrity rests on the worker's host code.
  - security A-security-4: the worker runs exactly the parent's record, and no check that runs after the commit can release a claim. A-security-5 adds a residual-risk sentence and a follow-up issue: the worker is not a privilege boundary (research B8: same uid, it can read the parent's environ and the token file).

  Members should say whether one combined amendment satisfies them, and which parts it needs.

### M5: webhook account, D22, F5
- **Contest: model spend from a verified delivery.**
  - ai A-ai-9 (needs a maintainer, because it qualifies ADR-0095 item 8): a completion from a verified delivery is refused when its budget names no ceiling. The alternative is to refuse `llm=allow` in v1 (ai F15).
  - restact A-restact-14: either give webhook accounts a finite default bound, or make D20 depend on PR #90 adopting item 7.
  - Nobody else has voted on these.
- **Contest: reaction billing for hooks and subscriptions fired by a delivery.**
  - architect A-architect-5 says the ADR must decide.
  - ai A-ai-13 wants it stated, with the cost documented.
  - Research B5: registrant billing follows execution identity, and there is precedent for billing the trigger in ADR-0044 and the superseded ADR-0035.
  - Which way should it go?
- **Contest: which dimensions move to the webhook account?**
  - engineer A-engineer-2: a table that adds egress and the guest-log bucket, with the storage and object residual stated.
  - security A-security-7: storage is billed to the webhook account.
  - These conflict on storage. Which one?
- **Consensus candidate: a CLI and bridge path to `runs_as=caller`.** It is proposed by dx A-dx-1 and A-dx-2, ai A-ai-5 and A-ai-7, and engineer A-engineer-8, all as a new CLI task (T23a or T27). Pick one task and its size.
- **security A-security-11:** recommended, not required.

### M6: replay guard
- **Contest: the lapse.**
  - security A-security-2, which is required:
    - no lapse at all on Mem and Fs, since the claim is in-process;
    - on PostgreSQL, a lease timed from the start of execution.
  - restact A-restact-4: a `lapse_at` column on PostgreSQL, so the node that checks a claim doesn't decide its lapse.
  - Research B4: the claim-to-commit time is about 90 s + ε, against the 90 s lapse.
  - Are these compatible? A lease column measured from the start of execution would satisfy both.
- **security A-security-1 (required): the claim's fate belongs to the execution, never to the request future.** It is the same structure #1306 now uses. Nobody opposes it so far.
- **security A-security-3: the identity route is the definition route.**
- **engineer A-engineer-4:**
  - Fs `fdatasync` runs off the reactor, with group commit.
  - Guard file maintenance happens in the parent only.
  - The migration number is fixed against main (now 0018).
  - One shared cap-semantics test table covers all three stores.

  Research C5 (`fdatasync` at about 1 to 2 ms) bears on whether group commit is needed.
- **architect A-architect-7: state the sustained-rate ceiling.** Research A3: a busy org sees about 46 events per minute at peak. Security notes that third parties can fill one owner's 72 h cap from a public repo; research A4 puts GitHub content creation at 80 per minute per account.
- **ai A-ai-12:** a receiver that has called a model answers below 400, and deduplicates on signed payload identifiers.
- **dx A-dx-9:** the guide documents the replay trap.

### M7: key cache
- **security A-security-8:** per-owner resolve fairness across the 4 permits, or a residual-risk line. Five members approve unconditionally.

### M8: response rules, ceiling and deny
- **Contest: the boot-line level.**
  - dx A-dx-4: dropping a default name logs a `warning:`.
  - T3 implements `info`.
- **restact:** F8's serialization and D12's default name go on the PR #90 list. Conformance compares `Location` after serialization.
- **The open-redirect clause** (fact 2 above) also belongs here.

### M9: switches and release gate
- **Merge: forward compatibility for `HttpDecl.verify`.**
  - architect A-architect-1: stamp `verb-http-handler` and `webhook-verification` into the record's existing `requires` (from main, #1159). The existing `invoke_core` and worker check then answers 501, and T7a's call sites collapse into that one check.
  - engineer A-engineer-5: the field and its 501 land in PR 2.
  - restact A-restact-11: `requires` tokens, or a release-blocking issue.

  These look like one amendment.
- **More conditions:**
  - security A-security-10: a smoke test at artifact level, plus a profile check for no debug assertions.
  - engineer A-engineer-7: a boot cell for the release image.
  - ai: T26 also fails while a token is ready but its docs or bridge suite is absent.
  - dx A-dx-5: dependent variables are always validated, and warned about when inert.
  - dx A-dx-12: copy for the release gate.

### M10: plan
- **Consensus candidate: a CLI task.** See M5.
- **Contest: what to cut first.**
  - security, dx and restact: the `webhook-verification` token first, through D2's fallback.
  - architect: T14, then T23, then the webhook token, and only after A-architect-1 has merged.
  - ai: `llm=allow` on verify-gated verbs first, and never `handle`.
  - engineer: give the fallback a concrete trigger. Never cut T7a, T8, T26, A-engineer-3 or A-engineer-5.
- **Contest: the calendar.**
  - engineer: about 930 implementer turns, or 760 without webhooks. T21 does not depend on T16.
  - architect: 12 to 16 working days for both tokens, and 8 to 11 for `verb-http-handler` alone.
  - The plan says about 2,900 turns, and 8 to 12 days.
- **More plan edits:**
  - security: a security review round on the T17 and T21 diffs before T22.
  - engineer A-engineer-7:
    - wire the CI lanes;
    - add a conformance secrets leg and the HMAC dependency;
    - use migration 0018.
  - restact A-restact-10: `http-probe` becomes a Wasm conformance fixture.
  - ai A-ai-18: tie the readiness flip to T23 to T25.

### M11: names
- **Contest: the replay-cap names.**
  - dx A-dx-11 renames them to `RESTACT_WEBHOOK_MAX_REPLAY_IDS` and `RESTACT_WEBHOOK_MAX_REPLAY_IDS_PER_OWNER`.
  - The others approve the ADR's names.

### PR #90 sentences (maintainer question 3)
- Plan §7 items 1 to 8 and 12 to 14 are broadly supported. restact and dx also back 9.
- Proposed additions:
  - engineer N1 (`set-at-if` MAY) and N2 (E12 compute cost);
  - architect 15 to 17;
  - security A-security-13 (claim release, identity route);
  - ai F16 (five sentences);
  - restact F19 and F7, which add the `Location` serialization, CAS, `Idempotency-Key`, the `http_produces` bound and the T4 and T18 readings as vectors;
  - facilitator facts: the `//` vector, and the GitHub delivery-id sentence.
- restact wants MUSTs, not MAYs, landing before each token switches on.
