---
status: accepted
amends: [180, 221]
summary: >-
  Under RESTACT_ISOLATION=process every hook of an embedding application runs in the server. A worker gets the scopes
  with its request, asks the server to judge each covered result before it commits, and never calls a hook. The server
  sends a covered root's answer only if it is the one it accepted.
---
# ADR-0229 — Site checks under process isolation run in the server

**Status.** Accepted. · **Amends:** ADR-0180 (new frames), ADR-0221 (D12) · **Feature
token:** none · **Driven by:** https://github.com/restact/restactd/issues/2373 and "Isolated workers" in
restact/restact `USAGE-CONSTRAINTS.md` · **Relates to:** ADR-0177, ADR-0185, ADR-0196.

No protocol, discovery, x-restact schema, WIT or upload change, and no new variable.

## Context

A site registers checks and preparations on `HostBuilder` (ADR-0221). Under `RESTACT_ISOLATION=process` each call runs
in a worker process that serves one request and is confined (ADR-0177). A hook there would lose its state after each
call, could not open the files or sockets it needs, and would run in the process that also runs the guest.

Stored reads, listings and events are judged in the server on both backends. This record is about calls.

## Decisions

**D1. Every hook runs in the server.** The worker builds the site's registrations with the rest of the embedder's
builder and never calls one. A site registers the same hooks on both backends and gets the same answers.

**D2. The request names the scopes.** A host with registrations sends its worker a `checked-request` frame: the
ordinary request plus each registration's scope, its hook type and the kinds it skips, and the site's check time. The
worker uses the list only to know when to ask. A frame that no scope covers asks nothing. A host without registrations
sends the ordinary request. A host whose scope names are too long in all for the frame refuses to start.

**D3. Judge and prepare.** The worker sends a `judge` frame for a covered result at the point where ADR-0221 D4 judges
it, and a `prepare` frame where ADR-0221 D6 prepares. It then waits. The answer to `judge` is accepted, refused, failed or
late, and the worker turns it into the same error as in-process judging. The answer to `prepare` holds the replacement
input, the byte limit and a ticket for the predicate, which stays in the server and ends with the exchange. When it
accepts nothing it says so as a verdict, as an input that is too large, or as the kind of fault the preparation's read
met. Each frame carries at most 12 MiB of result or input. Parsing and `strings` are the server's; the worker applies
the size limits before it asks, and the server applies them again.

**D4. Nothing commits before its verdict.** The worker asks for a commit (ADR-0185) only after an accept, so a
refused, failed or late result commits nothing that is held until the end.

**D5. The server checks what it sends.** It decides the kind of the root result from its own record, before the worker
starts, and keeps its last verdict on the root result: a later one that is not an accept replaces an earlier accept.
Where a check judges that kind, a reply whose bytes, media type, status or headers differ from the accepted result, or
that has none, is `500 internal`. A verb that answers HTTP but was called without a request, by a schedule for
example, serves no status or header, so its bytes and media type are compared. Where a preparation covers the root,
only an accepted function result is served. The hooks are shown what the server will send: the declared media type,
and a relative `Location` resolved against the server's own copy of the request target.

**D6. The worker names no caller.** A frame says only which of the request's callers it means: the originator, or the
registrant of a hook route that it names. The server looks the principal up itself.

**D7. Time.** The worker sends the time its frame has left. The hook's deadline is the earlier of that and the end of
the exchange. The worker reads its clock again after the answer, so a late accept is `504 timeout`. A hook runs on its
own thread, so the server can end the worker at the end of the exchange while a hook blocks. That thread holds the
wasm permit and the principal's slot until the hook returns.

**D8. It fails closed.** A worker that does not know `checked-request` stops before guest code, and a worker whose
builder has registrations refuses an ordinary request. A malformed or oversized frame, or an unknown ticket, ends the
exchange. A result that does not fit a frame fails its own call. Each is `500 internal`, and the call is not tried
again without checks.

**D9. Confinement is unchanged.** The frames use the pipe the worker has. It gets no new path, socket or variable.

## Alternatives considered

- **Hooks in the worker, with a list both sides compare.** It needs a second path for hooks that use the network, a
  comparison of revisions and a wider confinement plan for each site, and state kept between calls is lost. Rejected.
- **Refuse to start.** A site would have to choose between isolation and its checks. Rejected.
- **Judge only the root's reply in the server.** A composed child's result would reach its parent unjudged, and the
  commit would come first. Rejected.

## Consequences

- Each judged result costs one exchange with the server over the worker's pipe.
- A call tree makes one exchange for each covered frame, and two where a preparation runs. The tree's deadline bounds
  them. One call holds at most as many open preparations as the depth limit times the fan-out limit; one more is
  `500 internal`.
- The server holds one result and its parsed value for each judged call, bounded by the wasm permits.
- A hook that aborts the process or overflows its stack ends the server, as it does without isolation.
- The embedder's builder runs in every worker, because native verbs need it. Open connections on first use, not there.

## Channel reach

The HTTP API, the MCP facet, `restact`, `restact mcp` and the plugins see the answers of ADR-0221 and nothing new.

## Residual risk

- What an attacker gains with a **verb**: the server parses up to 12 MiB of its output per judged result, as it does
  without isolation.
- A worker that does not follow the protocol can spend hook time within the request's permit and deadline. It cannot
  name a caller, or get an unjudged success answer past D5.
- A stored **object** or a **request** gives an attacker nothing beyond ADR-0221.
- A hook that blocks for ever holds a thread and a permit until the server ends.

## References

https://github.com/restact/restactd/issues/2373; restact/restact `USAGE-CONSTRAINTS.md`; ADR-0177, ADR-0180, ADR-0185,
ADR-0221.
