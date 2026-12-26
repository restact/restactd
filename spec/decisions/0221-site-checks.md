---
status: accepted
amends: [52, 83, 147, 175, 214]
summary: >-
  An embedding application registers checks on HostBuilder. Unless a check skips its kind, every function result, action
  answer, raised error, plainly read stored object, listed value, HTTP response and event that leaves a covered address
  is judged before a commit, a parent or the edge sees it. A refusal is 422 result-refused, a code only the server
  attests while a registration exists.
---
# ADR-0221 — Site-owned checks on what leaves an address (restactd#2373)

**Status.** Accepted. Accepted by: Nathan Byrd, 2026-12-23, with its amendments to ADR-0052, 0083, 0147 and 0214. ·
**Date:** 2026-12-23 ·
**Amends:** ADR-0052 (HostBuilder; a native's word), ADR-0083 (when the read set is withheld), ADR-0147 (one conditional
reserved code; the refusal record of a covered frame), ADR-0175 (checks on events hold part of the read limit), ADR-0214
(a failure can carry another outward code) ·
**Feature token:** none, by contract: no protocol, discovery, x-restact schema, WIT or upload change ·
**Driven by:** https://github.com/restact/restactd/issues/2373 and the shared contract in restact/restact
`USAGE-CONSTRAINTS.md`, "Shared contract for embedding applications" · **Relates to:** ADR-0019, ADR-0027, ADR-0031,
ADR-0044, ADR-0084, ADR-0148, ADR-0161, ADR-0173, ADR-0180, ADR-0196, ADR-0198; restact-js ADR 0049.

## Context

A site lets members edit a function and still promises something about its answers: only games this reader may choose, no
banned words. A wrapper verb keeps that promise only at the wrapper's own address. The code it wraps can be called
directly, inherited at another address, or overridden below. The promise has to belong to the address and be kept by the
server that delivers the result, whoever wrote the code.

The shared contract fixes coverage, order, outcomes and codes for restactd and restact-js. This record says how this host
keeps it. Verbs are untrusted and
possibly malicious. The embedding application is trusted, as it is for native verbs (ADR-0052).

A verb's bytes and errors leave the engine through `invoke_core` and `run_tree`. The entity tag, `HEAD`, `304`, MCP
results, operation records and idempotency records are all made from what those two return. Two other things written by a
verb leave beside the return value, and both have to be closed. The record of host refusals (ADR-0147) is shared by
the whole tree and its details can quote text a verb chose. The read set (ADR-0083) names objects a verb chose to read.

## Decisions

**D1. Registration.** `HostBuilder::register_site_check(scope, revision, hook)` and
`HostBuilder::register_site_prepare(route, revision, prepare)` record rules. The types are in the public module
`restactd::site_checks`, so `Scope` and `Hook` are not read as credential scopes or lifecycle hooks. Hooks are ordinary
blocking functions. A check returns `bool`, or `Result<bool, E>` when it can fail. A preparation returns
`Option<Preparation>`, or a `Result` of one. `None` refuses the call.

**D2. Startup.** The host validates the whole list before it binds and then freezes it. It refuses to start on: a scope
the server's own route parser would not take as one concrete address (a pattern, a percent escape, a control character,
an invisible character (a format character, white space other than U+0020, or any other default-ignorable code point
except a variation selector), `\`, `?`, `#`, a `:` in the path, a segment that is empty, `.`, `..`, starts with `@` or
starts or ends with a space, a path over 1024 bytes); a route whose verb name is not `[a-z][a-zA-Z0-9]*`; a revision
that is empty, over 128 bytes or not visible ASCII; two preparations on one route; more than 256 registrations; and any
registration under `RESTACT_ISOLATION=process`. No kind has to be named in `skip`. An empty list is the same as none.

**D3. Coverage follows the called address.** The lookup takes the concrete route the frame was called on, after the alias
`/a/:v` is joined, and splits it with the registry's own segment splitter. It never looks at the definition, so
inheritance, an override and an address with no stored object are covered alike. A bare `GET` that a `:list` accessor
answers is looked up under `:list` and `:get`; the hook is told `:list`. A stored read is looked up as `<path>:get`.
An event is looked up by its topic, which has no verb, so only `under` scopes reach it. Order is the contract's: deepest path, `route`
before `under`, registration order.

**D4. One judging point per frame.** `invoke_core_resolved` judges a component or script frame, and `invoke_native` a
native one, after the frame ended and before its writes commit. A stored read, a listing row and an event run no frame.
The data plane, the page builder and the event gate each judge what they send. Nothing else is judged in the HTTP, MCP or
operation code. The host's own `gap` frames and `@host/` topics are not judged. A subscription's target still receives an
event that a stream leaves out. An event that a check leaves out sends no `gap`. A covered replayed event passes the read
gate and the check again when it is sent. The judge first applies the existing `verb-not-deployed` and forged-code rules, so a hook sees the code
and message the caller would get. A script runner rewrites a forged `cpu-budget`, `memory-limit`, `internal` or
`invalid-verb-response` before the host sees it, so on a prepared route such a call answers the fixed text of D6 without
naming the code.

An error is *raised* when the guest or native returned it, a parent passed a child's failure on, the host refused a
response the verb set (`invalid-verb-response`), a declared property refused the verb's write and so ended the call, or
the commit refused a write the verb chose. The frame's own trap, deadline, fuel or memory limit, a failed runner and a
store fault are the host ending the call: hooks are skipped and the existing path stays. A raised error is judged for
actions and HTTP verbs too. A composed HTTP verb's answer of 400 or more is judged once as a `response`. What its parent
gets is then an error, judged at the parent's address if the parent passes it on.

**D5. What a hook sees.** The contract's fields. A response also has its status and headers, as they are sent. An event
also has its name. An action that answers with no body is judged without a value, whatever its declared type. The media
type is the one the server sends, so an illegal or undeclared type is `application/octet-stream`. A JSON result must
pass the repository's strict parser plus a limit of 64 nesting levels. The caller is the frame's originator (ADR-0084):
the request's principal with its real subject and claims, also below a `runs_as=owner` parent, and the registrant for a
hook, a schedule or a subscription. A verified webhook delivery runs as the anonymous sender, but the caller a check
sees is the principal that sent the request. For an event the caller is the subscriber. Nothing of the caller a check
sees is written to a guest, a response or a record.

The declared type decides what is JSON (restact/restact#375). A result with no declared type is not JSON: `value` is
`None` and `strings` holds the text as written, never its decoded strings. A script that declares no type is declared
`application/json` (ADR-0198), so it is parsed. The `/mcp` facet follows the same rule
(ADR-0153).

`strings` of a JSON result lists strings and member names depth first, each name before its value, members in name order.
A check sees the parameters of the declared `produces` in the media type. A preparation's predicate sees the parsed value
only, so D6 limits them.

**D6. Preparation.** It runs after authorization, the composition rules and the component load, and before fuel is
reserved. A covered target must be an uploaded function that runs as its caller and answers `application/json`, and not
an HTTP verb; otherwise the call is refused and no hook runs. The type may carry one parameter, an unquoted
`charset=utf-8` (restact/restact#390): callers receive the type, so any other could hold text the predicate never sees.
A preparation may read one member of one object with the original caller's permissions. The expected owner, the object's
read policy and the member's access are decided on one stored record. No inherited, default or shared value and nothing
on the secrets mount is returned. A failed read decides the outcome whatever the hook does next. The predicate judges a
function's answer, not an error. A preparation on `:get` refuses a plain read of stored data, and a listing withholds that
object's values, because no predicate runs on storage.

On such a route an accepted error keeps its code if it is `invalid-input`, `forbidden`, `not-found` or `conflict`, or a code
only the server attests that the host did raise in this tree, `script-error` apart. Any other becomes `422 invalid-input`. The message becomes
fixed text, which names the raised code only when it is one the server attests.

**D7. Outcomes.** A refusal, a malformed answer or a passed byte limit is `422 result-refused` with one fixed detail. A
hook that returns an error or panics is `500 internal` with a fixed detail and one log line. A passed deadline is `504
timeout`, even after an accept. A judged answer of a function or an action, or a judged HTTP response, over 12 MiB is
`500 internal`, which takes precedence over a prepared limit. A stored object is bounded when it is written. A failure
keeps its `restact_failure` member for a caller who may replace the code, so `Failure` carries an outward code and
detail beside its own kind. A listed value or an event has no status of its own: a refused, failed or late one is left
out and logged. A listed value that is late but is not the first the page judged is not left out: it is on the next
page.

**D8. `result-refused` is reserved while a registration exists.** The tree's refusal record carries the flag, and
`gate_guest_codes` and the native check read it. A verb that raises the code itself gets `invalid-input`, at covered and
uncovered addresses, native verbs included. A parent may pass a real one on. Without registrations the code is a verb's own
as before, so it has no row in the code table. A firing records it as `application-error`, as any unregistered code.

**D9. The two side ways out are closed.** A covered frame notes the length of the tree's refusal record when it starts and
cuts the record back when it ends. What it returns is recorded again, as judged. So a covered verb cannot provoke a host
refusal that quotes its data and leave it for a parent to raise. What stays in the record of a native verb's own refusal
is what was judged. And when a preparation replaced the input of any frame of a request, the response carries no `Restact-Read-Set` field; the client
falls back to an untargeted refresh.

**D10. Threads, time and panics.** Hooks run on the invocation's blocking thread, holding its wasm permit and principal
slot, with no host lock held. A stored read holds the same two. A listing and an event hold a read permit. Checks on
events hold at most half of the read permits, and at most half of the anonymous share, but at least one of each. So slow
ones cannot use up what listings and discovery need, unless the limit or the share is 1: then a check and a listing
cannot hold it at the same time. `HostBuilder::site_check_time_ms` gives judging more time: an integer from 0 to 30,000,
0 by default. A larger value refuses to start. Without registrations it has no effect. A stored read gives its hooks
2,000 ms plus that time, a listing page the same in all, and never more than the request has left. An event gives its
hooks 2,000 ms and none of that time. Hooks burn no fuel. In a call, their time counts against the frame's wall limit,
the tree's deadline and the wall of every frame that called it, so a hook's time ends with the earliest of them:
preparation starts the clock, the guest is armed with what is left, and the clock is read before and after each hook. In
a call, a check or a predicate may run that much past the frame's wall limit, but never past the request deadline or the
wall of a frame around it. The guest and `prepare` get nothing more. The commit of an accepted action or HTTP answer may
run in the same extra time; a lifecycle hook that the commit fires gets none of it, so one that would start after the
wall limit of the outermost verb of the call does not run. The epoch interrupts guest code only, so a hook that blocks
is not cut short; its late result is dropped. Each hook runs under `catch_unwind`. A panic is a hook failure, and no
shared state is held that it could poison.

**D11. Caching.** Every answer to a call of a covered verb, or to a request for a covered object, has
`Cache-Control: private` or stricter, for every method, status and kind, skipped ones included. Verb properties,
refusals sent before the dispatcher and the request timeout's own `504` are not marked. The listing `GET /act` is marked
when it returns or filters on values that a check reaches. A covered binary value is sent `private, no-cache`.

**D12. Workers come later, and fail closed now.** The parent refuses to start. A worker process whose own builder has
registrations answers every request `500 internal` before any guest code, since today's request frame has no list to compare.
Worker parity adds a separate request frame with the ordered list of scope, hook, skip names, network need and revision;
the revision and its bounds are required now so that change adds no new argument.

## Alternatives considered

- **Judge at the HTTP edge.** Composition, MCP, operations and commits would each need their own copy, and a missed one
  fails open. Rejected.
- **Judge inside `instantiate_and_call`.** It would cover components only, and hook time would be counted as guest run time
  in the forfeit charge (ADR-0022). Rejected.
- **A new `InvokeError` variant for judged results.** Each exhaustive match would need a decision and `restact_failure`
  would need a second carrier. The outward code on `Failure` is smaller. Rejected.
- **An unconditional row for `result-refused` in the code table.** Simpler, but takes the code from verbs on every host,
  which the contract forbids.
- **A registration trait object with async hooks.** The engine is synchronous and holds a blocking thread already.
- **Pass hooks the pairwise subject.** A site could not compare it with its own records. The contract asks for the real one.
- **Withhold the read set on every covered address.** It would turn targeted refresh off for a site-wide word check, while
  the field only names stored objects the caller can already read. Limited to prepared input.
- **Refuse under isolation only for scopes a worker could reach.** Any root can compose a covered address.
- **Skip names as strings.** An enum makes an unknown name impossible to write.

## Consequences

- A host without registrations does one `Option` test per frame, stored read, listed row, event and `/act` response. Nothing
  else changes.
- A site can promise something about an address and keep the promise when the code there is edited, inherited or replaced.
- A slow hook uses a wasm permit and a principal slot, or the read permit of a listing or an event. The verb's own wall
  limit, or the 2,000 ms of a stored read or a listing page, each plus `site_check_time_ms`, or the 2,000 ms of an event,
  bounds the wait for it. A verb with a low
  `wall_ms` can make its own address answer `504`.
- Hook time is not charged to anyone's quota.
- A covered verb can pass on fewer host refusals than before: only those its judged result carries.
- `Restact-Read-Set` is missing on views built from prepared input, so those views refresh in full.
- An operator who wants process isolation cannot use registrations until worker parity lands.

Differences from restact-js, all deliberate:

| Point | restact-js | restactd |
|---|---|---|
| Kinds served | no listings of values and no events | all |
| Hook failure of the wrong type | checked at run time | mostly impossible in Rust's types; `Err`, a panic and a byte limit of 0 remain |
| Input that cannot be serialized | `500` | cannot occur: the input is a `serde_json::Value` |
| Integers above 2^53 | rounded | exact |
| Parser ceilings | none | 1,048,576 values and 65,536 non-empty objects, and one reserved member name; past them the answer is malformed |
| Passing on a host refusal | a frame may pass on what it was handed itself | the record is tree-wide, so it is cut back (D9) |
| Read-set field | not sent | withheld after a prepared input (D9) |
| Revision | none | required |
| Extra time for hooks | `siteCheckTimeMs` | `site_check_time_ms`, the same range |
| Order of member names in `strings` | as written | name order |
| Error text on a prepared route | a few fixed host texts are kept | every message is replaced |
| Leading slash in the read's path | stripped | `422` |
| Malformed read arguments | hook failure, `500` | `422` |
| A slot held while a stored read is judged | none | the wasm permit and the principal's slot |
| A replacement input | charged to the caller's admission share | not charged; capped at 12 MiB |

## Channel reach (consumer ADR-0052)

- **HTTP API:** a covered address can answer `422 result-refused`; D9 and D11 change two response fields. Nothing is
  advertised, by contract.
- **MCP facet:** a refusal is a tool error with the same code. `get_object` sets the request deadline around its read.
- **`restact` and `restact mcp`:** no change. The bridge passes on a code it does not know.
- **Plugins:** the embed-host sheet gains the API, the client error-code sheet and the host config sheet one line each.

Both executors share the engine, but registrations are in-process only (D12). The only store calls are `get_attrs` and the
blob read of a binary value, so the memory, file and PostgreSQL stores behave alike.

## Residual risk

- What an attacker gains with a covered **verb**: refusals and timeouts at its own address, and CPU time in hooks over up to
  12 MiB of output per call, limited by the per-principal wasm cap. It gains no authority: a hook grants the guest nothing.
- A covered verb that got a prepared input can put it in an uncaught error. Whoever may replace the failing code then reads
  it in `restact_failure`. The contract accepts this. Do not prepare data that the function's editor may not see.
- Time, fuel use, the `Vary: Accept` field and the choice between statuses can each carry a few bits past a check.
- With a stored **object**, an attacker who may write the member a preparation reads decides the rule. The owner check does
  not cover a member others may write. Whoever may write a covered object can make a check spend time on it at each read,
  and make it unreadable by storing refused content.
- With a **request**, an attacker gains nothing new: the read uses that caller's own permissions.
- A scope at a deeper address leaves the caller able to choose the text of the address below it, and a function bound to
  `{id}` learns that path through `obj.path()`, so it can read caller text even where a preparation replaced the input.
- A refused action that is not an HTTP verb has run, as has one whose check failed or was late. Only the writes held
  until its end are dropped. At the `conditional` level, writes to other objects, and a `set-at-if` on any object, are
  made at the call and stay, with the lifecycle hooks they fired. At every level, what a finished child action wrote, a
  published event, an outbound call and anything a native handler changed in the host stay.
- A skipped kind is unchecked. Whoever can deploy at, below or above the scope can choose a kind that a check skips and
  say anything. A verb outside the scope can return content stored under it. The time a filtered listing takes, or a
  token after it, can tell a caller that a refused value matched. A paid check runs once for each open stream and event,
  and again when a reconnect replays the event.
- A hook that blocks for ever holds a thread and a permit until the process ends.
- A panicking hook prints its message on standard error through Rust's panic hook, before the host logs it.

## References

https://github.com/restact/restactd/issues/2373; restact/restact `USAGE-CONSTRAINTS.md` and
`interop/usage-constraints/README.md`; restact-js `docs/decisions/0049-site-checks.md`; ADR-0052, ADR-0083, ADR-0147,
ADR-0214.
