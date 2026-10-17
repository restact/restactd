# C9 review: the wording of D1's invariant (ADR-0118)

One independent reviewer, not a board member, 2026-10-17. I checked each candidate against the ADR
as it read when I reviewed it: D1's invariant is at 0118:145-149 and the C9 note at :151-154. Line
numbers have moved since the board report, which cites :81-85. The check applies Chris's rulings of
2026-10-17: C1 and C2 are approved, B4-B carried, and the operator exemption covers only direct
requests by REOWN `sub:` subjects.

## Summary

1. (b), the current text, is false as written. Its bold sentence fails as soon as an owner creates an ancestor above its own object, because that adds the owner to the set without an operator act. Its "decided at birth" is the phrase four members rejected.
2. (a) moves the same flaw to its lead. "No creation adds ancestor authority over another principal's object" is false for the operator's exempt create, which (a)'s third sentence allows.
3. Neither authority-set wording states what phase 1 enforces. A principal who already owns an ancestor and inserts a nearer object above someone else's object adds no one to the set, yet D1 refuses the write (B4-B, Q1(a')). Only DX's positional rule says so.
4. (a+) fixes the lead and meets every recorded objection, but "H7b is the one exception" is false on Fs while H8 stands. It also keeps a wrong cross-reference and drops the consent sentence that D6 cites.
5. I recommend (a+) with those three repairs, plus a scope sentence and an ownerless sentence (the text below). That text is true under C1, C2, B4-B and the direct-request exemption.

## The mechanics checked against

- **Where the guard applies.** Only when auth is configured and the mode is coupled or policy
  inheritance is on (D2). It is off under `implicit` with inheritance off.
- **The refusal.** P's create of X is refused if any stored object below X is not P's, or, under a
  coupled mode, if a non-native definition anchored at or below X is not P's (D1, D3). Ownerless
  and anonymous-owned objects are foreign to every writer, the anonymous identity included.
- **The operator.** Exempt only on a direct request, never for an orphan definition, and on the
  reference host only with the request signal (D1).
- **No other admission (B4-B).** Owning an existing ancestor of X does not admit P.
- **Ownership is fixed.** Only `/admin/reown` changes an object's or a definition's owner
  (ADR-0111), and it is refused to delegated tokens (ADR-0111 D8 item 6).
- **Deploys under a coupled mode.**
  - The deployer must own the anchor, `concrete_ancestor(route)`.
  - Strict refuses an absent anchor, and auto-create creates it through the guard.
  - A wildcard-rooted route is refused.
  - The unbound service root is exempt from the gate (`management.rs:305-312`, `:350-391`).
- **C1.** A coupled DELETE removes every definition anchored at X; if any of them cannot be
  removed, the fail-closed precheck refuses the DELETE.
- **C2.** A reown without `subtree` also moves the old owner's deployments anchored at the path.
- **H7b.** A descendant committed between X's probe and X's commit ends up below X.
- **H8.** On Fs the probe reads the object index, which can miss an object that is already
  committed.

## The candidate texts

**(a) A-ra-r2-1, as written** (restact-r2:40-52):

> "**No creation adds ancestor authority over another principal's object.** Ancestor authority
> over an object means owning an object above it or, under a coupled mode, a definition anchored
> above it (under `implicit`, any deployer may bind verbs anywhere; D9). Once an object exists,
> the set of principals holding ancestor authority over it grows only by that object's owner's own
> act, or by an operator act on a direct request; no other creation adds a principal to it.
> Deletion and reown never leave a definition holding authority its anchor no longer grants."
>
> Plain-language summary (DX's modifier), kept only if B4-B carries: "No object is created above
> an existing object owned by another principal, except through an operator act."

**(a+) (a) with DX's rule as the bold lead and H7b named.** I built it this way: DX's sentence
(dx-r2:298-299) replaces (a)'s first sentence and makes the separate summary redundant, and the
Architect's B24 condition is added at the end.

> **No object may be created above an existing object owned by another principal, except by an
> operator act on a direct request.** Ancestor authority over an object means owning an object
> above it or, under a coupled mode, a definition anchored above it (under `implicit`, any deployer
> may bind verbs anywhere; D9). Once an object exists, the set of principals holding ancestor
> authority over it grows only by that object's owner's own act, or by an operator act on a direct
> request; no other creation adds a principal to it. Deletion and reown never leave a definition
> holding authority its anchor no longer grants. The one exception is H7b: a descendant committed
> between X's probe and X's commit ends up below X.

**(b) The current ADR text** (0118:145-149):

> The invariant: **the set of principals who own an ancestor of an existing object never grows,
> except through an operator act.** Creating an object under an existing ancestor accepts that
> ancestor's owner as a class owner. That is the class/instance model ADR-0029 and ADR-0079
> describe, and it is decided at birth. This one seam covers every consumer in the Context table,
> because each consumer needs the prefix to exist.

**(c) The recommended variant.** It is (a+) with five small edits, and the full text is under
Recommendation. The edits:
- a scope sentence;
- an ownerless sentence;
- the D9 parenthetical dropped;
- H8 named beside H7b;
- the deletion sentence scoped to coupled modes and pointed at D6.

It also keeps (b)'s consent sentence.

## Truth check, sentence by sentence

| # | Sentence (shortened) | True of the amended mechanism? | Where it breaks, or why it holds |
|---|---|---|---|
| b1 | "set of principals who own an ancestor … never grows, except through an operator act" | **No** | **Owner's own act:** Q owns `ws/1` and creates the absent `ws`. The probe sees only Q's rows and admits it, so Q now owns an ancestor of `ws/1`, with no operator act. Se's own reading was "never grows except by the owner or an operator act" (security-r2:320); (b) leaves out the owner. **Also false** in H7b and H8, and under `implicit` with inheritance off unless it is read inside D1's "when the guard applies". **Holds** for the operator's create, reown, deletion (which only shrinks the set) and ownerless objects. **Silent on definitions.** "Operator act" is wider than the direct-request exemption. |
| b2 | "Creating an object under an existing ancestor accepts that ancestor's owner as a class owner" | Yes | D6 rests on it: "Consent is given at creation (D1)", 0118:357. An H7b descendant never gave that consent, which is why H7b needs naming. |
| b3 | "…and it is decided at birth" | **No** | After an object's birth, its owner may add ancestors above it, the operator may create above it or reown an ancestor (with C2, the ancestor's anchored definitions move too), and H7b can add one. Only consent to the ancestors present at birth is decided then. |
| b4 | "This one seam covers every consumer …, because each consumer needs the prefix to exist" | Partly | **Under coupled modes the seam covers all five rows,** but not for the stated reason: D3 counts definitions directly, and orphans (H1b) need no prefix. **Under `implicit` with inheritance on,** the rows carried by definitions (inherited verbs, accessors, hooks, and connector spend through them) are closed by no seam, because any deployer may bind them. |
| a1 | "No creation adds ancestor authority over another principal's object" | **No** | **The operator's exempt create** puts the operator above Q's object, and a3 allows it. That is the objection RA made to B1-A's fifth sentence (restact-r2:28-30). **Also false** in H7b and H8, and outside the guard's scope, where a2 still counts owning an object above as authority. |
| a2 | Definition: owning an object above, or under a coupled mode a definition anchored above (…; D9) | Yes, as a definition | **The coupled scope meets AI's objection.** **The cross-reference is wrong:** the ADR's D9 says nothing about `implicit`, while D2 and the draft's "Substituted definitions" bullet do. **"Anchored" must mean D3's `concrete_ancestor`,** so an unbound service-root verb, which has no anchor, is outside the definition (Residual risks, item 1). |
| a3 | "grows only by that object's owner's own act, or by an operator act on a direct request" | Yes, except H7b and H8 | **The owner's creation above itself** adds only the owner. **The operator's exempt create** is a direct request. **Reown** is operator-only and refused to delegated tokens; with C2 the new owner also takes the anchored definitions, by the same operator act. **Deletion** shrinks the set, and re-creation goes through the guard. **A coupled deploy** needs the anchor's ownership, so the deployer is already in the set. **Every other ownership change** is closed by ADR-0111. **Ownerless and anonymous-owned objects** have no owner who can act; "only by" allows that. **Under `implicit` with inheritance on,** a2 excludes definitions and objects are guarded. |
| a4 | "Deletion and reown never leave a definition holding authority its anchor no longer grants" | Yes, from the upgrade on | **C1:** a coupled DELETE removes every anchored definition, or the precheck refuses it. **C2:** a reown moves the anchored definitions with the anchor. **The Architect's objection** (it is false if C2 is declined) is moot. **It is unscoped,** though only coupled DELETE cascades; under `implicit` it is vacuous, since an anchor grants nothing there. **Older orphans** (H1b, or a restart out of `implicit`) remain, and audit item 3 lists them. |
| a5 | Summary: "No object is created above … except through an operator act" | Yes, except H7b and H8 | It lacks "on a direct request", and it is not the bold lead. |
| a+1 | DX's lead: "No object may be created above an existing object owned by another principal, except by an operator act on a direct request" | Yes, with its exceptions named | **This is what D1 enforces for objects,** including the Q1(a') case, which a1 to a3 do not reach. **"Owned by another principal" understates:** an ownerless object is refused too. **It is unscoped,** so quoted alone it is false on an `implicit` host with inheritance off. |
| a+5 | "The one exception is H7b" | **No**, while H8 stands | **On Fs the probe reads the object index.** A committed first write can be missing from it after a cross-process interleave (H8), or after a crash between the state write and the index write (`store.rs:2409-2411`). An existing object can then sit below a new X long after any race. |
| c0 | "The invariant holds wherever the guard applies (D2)" | Yes | D2, and D5 advertises the token on exactly that condition. |
| c2 | "An ownerless or anonymous-owned object counts as another principal's" | Yes | D1 and D3, owners compared by type. |
| c5 | "The only exceptions are H7b … and H8 on Fs while it stands" | Yes | It matches Residual risk as it stands. If the store fixes the index, this sentence drops H8. |
| c6 | a4, scoped "Under a coupled mode", citing D6 | Yes | Same as a4, without the unscoped reading. |

Rows c1, c3, c4 and c7 are a+1, a2 (without the parenthetical), a3 and b2. Their verdicts carry over
once c0, c2 and c5 are in place.

## Member objections

| Member | Recorded objection | (a) | (a+) | (b) | (c) |
|---|---|---|---|---|---|
| En | "Fixed when the object is created" is false (engineer-r1:155-156; engineer-r2:299) | met | met | **not met** ("decided at birth") | met |
| En | Wants the per-object creation oracle that audit item 1 checks (engineer-r2:295-298) | only in the summary | met (the lead) | **not met** | met |
| AI | "Fixed at birth" is false (ai-r2:202-203) | met | met | **not met** | met |
| AI | Scope the definition clause to coupled modes (ai-r2:198-201) | met | met | no clause, so F2 is outside the invariant | met |
| AI | The invariant must be true as stated (ai-r1:226); do not omit the operator (ai-r2:204) | **not met** (a1) | met, except "one exception" | **not met** (b1) | met |
| DX | Drop "fixed at birth"; headings get quoted alone (dx-r2:291-296) | met | met | **not met** | met |
| DX | His plain rule as the bold lead (dx-r2:297-301, :319-320) | **not met**: summary only, without "on a direct request" | met | **not met** | met, verbatim |
| RA | "Fixed" is false; the operator create contradicts "never adds"; scope definitions; "grows" (restact-r2:20-30) | three of four; a1 repeats the operator contradiction | met | **not met** | met |
| RA | His condition: A-ra-r2-1 as merged (restact-r2:269-270) | met | not literally: a2 to a4 kept, and his own summary, true under B4-B, promoted | **not met** | not literally, as for (a+) |
| Se | "On a direct request" (security-r1:235; security-r2:319) | met in a3, missing in a5 | met | **not met** | met |
| Se | "Grows", not "changes" (security-r2:320-321) | met | met | wording met, but omits the owner | met |
| Ar | Name H7b as the exception (architect-r2:32; B24) | **not met** | met, but "one" is false while H8 stands | **not met** | met: H7b and H8 |
| Ar | a4 is false if C2 is declined (architect-r2:26-29) | moot (C2 approved) | moot | not applicable | moot; cites D6 |

RA's literal condition is the one objection (c) cannot meet without carrying a1, and a1 is false.
Everything RA argued for in his own text is kept: the authority framing, the coupled scope,
"grows", "on a direct request" and the deletion-and-reown sentence. The only change at his end is
that the sentence he offered as a summary "kept only if B4-B carries" becomes the lead, and B4-B
carried.

## Recommendation

Paste this in place of 0118:145-149, and remove the C9 note at :151-154:

> The invariant holds wherever the guard applies (D2). **No object may be created above an existing
> object owned by another principal, except by an operator act on a direct request.** An ownerless
> or anonymous-owned object counts as another principal's. Ancestor authority over an object means
> owning an object above it or, under a coupled mode, a definition anchored above it. Once an object
> exists, the set of principals with ancestor authority over it grows only by that object's owner's
> own act, or by an operator act on a direct request. The only exceptions are H7b, a descendant
> committed between X's probe and X's commit, and H8 on Fs while it stands. Under a coupled mode,
> deletion and reown never leave a definition holding authority its anchor no longer grants (D6).
> Creating an object under an existing ancestor accepts that ancestor's owner as a class owner, the
> class/instance model of ADR-0029 and ADR-0079.

In the frontmatter summary (0118:6-7), replace "fixing an object's ancestor owners at its birth"
with:

> so once an object exists, only its owner, or the operator on a direct request, can create an object above it

**Why the positional lead, not only the authority set.** Take Q1(a'): P owns `ws`, Q owns `ws/1`
and `ws/1/pages/c1`, and P creates `ws/1/pages`. P is already in c1's ancestor set, so neither (a)
nor (b) forbids it. Phase 1 refuses it, and the lead says why. Under this text, Q1(a') can be
re-argued without D8:
- P's new object sits nearer to c1 than Q's `ws/1` does.
- ADR-0062 walks strict ancestors nearest-first, so an `inherit:true` anchor at `ws/1/pages`
  governs a policy-less c1 ahead of Q's.
- Registry resolution walks deepest-first, so P's hooks and accessors bound at `ws/1/pages`
  outrank Q's at `ws/1` by depth alone.

**Why the seam sentence goes.** (b)'s "each consumer needs the prefix to exist" is not how
definitions are covered (D3 counts them directly), and under `implicit` with inheritance on the
seam does not cover them at all. Q1(a) already carries the "one rule at one seam" rationale.

## Residual risks of the recommended text

1. **Service-root verbs fall outside "anchored".** Under every binding mode, any authenticated
   principal may deploy a plain unbound service-root verb. ADR-0031 §4 makes only root accessors,
   hooks and property declarations operator-only, and the binding gate exempts the root
   (`management.rs:310`). Resolution walks down to the root (`registry.rs:223`), so such a verb
   runs by name on any object that has no more specific definition of that name. It has no anchor,
   so the invariant does not cover it. Nothing changes here, but a reader could take the invariant
   to mean that only the owner's and the class owner's code can run on an object. One line in
   Residual risk, beside H5, would prevent that.
2. **The invariant fixes who holds ancestor authority, not what they deploy.** A class owner
   already in the set may add accessors and hooks over an existing descendant at any time. That is
   D6's consent at creation, and the text should not be quoted as more.
3. **H8 is wider than the ADR says.** The Fs index also misses an object after a crash between
   the state write and the index write (`store.rs:2409-2411`), in any isolation mode. The store fix,
   or H8's text, should cover both causes. If the fix lands, drop H8 from the exceptions sentence.
4. **Mode switches.** Restarting an `implicit` host in a coupled mode turns its definitions
   anchored above other principals' objects into ancestor authority. That is an operator act, but
   not one made on a request. Audit item 3 lists them as orphan definitions. The deletion-and-reown
   sentence is also forward-only, and older orphans are H1b.
5. **M12 will amend the lead.** A future `create` grant lets someone other than the owner create
   above an owner's object, so the parent-authority ADR has to amend the lead. The authority
   sentence already allows it, since a grant is the owner's own act, and that matches H2's "the
   only delegation the invariant permits". (b) contradicts that H2 sentence today.
6. **The lead is not the whole refusal set.** D1 also refuses a create because of foreign
   definitions (under a coupled mode), at the probe's bound K, and for an anonymous writer above
   anonymous-owned objects. A host may exempt the operator in fewer cases than the lead allows (C7's
   signal; the draft's MAY). Readers who need the full set read D1's first paragraph and D3.
