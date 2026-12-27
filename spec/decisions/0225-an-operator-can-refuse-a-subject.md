---
status: accepted
amends: [26, 44, 45, 47, 48, 109, 111, 124, 125]
summary: >-
  restactd subject refuse, allow and list keep a stored list of subjects the server refuses. A listed subject cannot
  sign in by any method, its open event streams end, and no schedule, subscription, hook or owner-run verb starts as
  it. Servers read the list every two seconds. Nothing is deleted, and allow undoes it. No new route or feature token.
---
# ADR-0225 — An operator can refuse a subject (restactd#2699)

**Status.** Accepted. ·
**Amends:** ADR-0026 (a refused subject and the identity chain), ADR-0044 (a switch into a refused owner), ADR-0045 (a
firing for a refused registrant), ADR-0047 (what a reset keeps), ADR-0048 (what a snapshot holds), ADR-0109 (a grant
that names a refused subject or actor; residual 3), ADR-0111 (D5, residual 2), ADR-0124 (its list of commands),
ADR-0125 (D1 locks, D2 and D3 the list in a snapshot and a restore) ·
**Feature token:** none ·
**Driven by:** https://github.com/restact/restactd/issues/2699 ·
**Relates to:** ADR-0039, ADR-0092, ADR-0121, ADR-0131, ADR-0158, ADR-0161, ADR-0170, ADR-0173, ADR-0177, ADR-0196.

## Context

An operator decides that one person must stop using the server now: they left, their laptop was stolen, or an agent
that acts for them misbehaves. The identity provider can refuse them the next token. Two things go on after that.

- **The token they hold.** The host checks a signature and an expiry, not the provider's session. An HS256 token lives
  up to seven days by default, and the only way to end one is to rotate the secret, which signs everybody out.
- **The work that needs no token.** Schedules, subscriptions, lifecycle hooks and `runs_as=owner` verbs run as their
  owner. They go on when the last token of that owner has expired. A person who sees the end coming can publish a verb
  that runs as them and is open to everyone, and then call it without signing in.

A stop has to cover both, apply to every server of a deployment with one act, and be undone the same way when it was a
mistake.

## Decisions

### D1. `restactd subject refuse`, `allow` and `list`

```
restactd subject refuse NAME [--note TEXT]
restactd subject allow NAME
restactd subject list
```

- NAME is the subject as a credential carries it: a person, a service, an agent or a client actor (`client:…`). It is
  compared byte by byte, as every subject comparison in the host is, so `Sam` and `sub:sam` are not `sam`. A name that
  begins with `-` follows `--`.
- The command's authority is access to the store, as for `restactd reown`
  ([ADR-0131](0131-offline-reown.md)): write access to the data directory, or the credentials in the database URL. It
  needs no token and no server, and it runs beside live ones. It reads `RESTACT_DATA_DIR` and
  `RESTACT_DATABASE_URL`, with the server's own rules for them.
- `refuse` stores the name, the time and the note, and prints how many schedules, subscriptions, lifecycle hooks and
  `runs_as=owner` verbs the name owns, which is the work that stops. Four zeros hint at a misspelled name. The command
  stores it all the same, since a person can hold a token and own none of these. It also says that servers apply the
  change when they next read the list (D3), because it cannot see whether they have.
- Refusing a name twice succeeds. The first time stays, and a new note replaces the old one. Allowing a name that is
  not on the list succeeds and says so on stderr.
- `list` prints one line for each name, with the time and the note, separated by tabs.

| Exit | Meaning |
|---|---|
| 0 | Done. |
| 1 | Failed: a store error, a database that does not answer, or a damaged list, which the message names. |
| 2 | Usage or configuration: a name D2 does not accept, a full list, an in-memory host, a directory that is not a store root, a database without the table, or a command run as another system user than the owner of the store. |
| 6 | Busy: another `restactd subject` command held the list for about 10 seconds. |

The check of the system user keeps a `docker exec` as root from leaving a file the server cannot read.

### D2. The list

- **Filesystem:** `<data-dir>/refused-subjects.json`, beside `store/` and replaced in one step. The command holds
  `locks/refused-subjects.lock` while it changes the file and never takes the data-directory lock, so it works beside a
  live server. On a filesystem that cannot lock it says so, goes on, and reads the list back before it reports success.
  A worker that is confined can write only below `store/` (ADR-0177), so an escaped verb cannot reach the file.
- **PostgreSQL:** one table, `refused_subjects`, that a server creates with its other migrations. The command migrates
  nothing. When the table is missing it exits 2 and says to start this version of the server first.
- **In memory:** there is no list. The command exits 2.

A name is not accepted when it is empty or blank, has whitespace at either end, holds a control character, or is
`anonymous`, which is the absence of a credential and is governed by configuration and policy. A note is one line of at
most 500 characters.

The list holds at most 1,000 names, because every call that goes to an isolation worker carries them. It is a stop for
exceptional cases and not a user directory; people who leave in the normal way lose access at the identity provider.

`allow` never removes the file; the last one leaves an empty list. A missing file therefore means "nobody is refused"
only when a server starts, and a file that disappears later is a failed read (D3).

### D3. How servers learn of it

A server reads the list before it listens or fires anything, and every two seconds after that. On PostgreSQL it does so
over a connection of its own, outside the pool, so a flood of requests by the refused person cannot delay the refusal.
Every server reads for itself, so one command covers a deployment of many.

- **A failed read changes nothing.** The server keeps the last list it read and logs an error every 30 seconds until it
  can read again. No failure makes the list shorter.
- **A list that cannot be read at start, or is damaged, refuses the start** with exit 1 and a message that names the
  file or the table. Starting without it would let everyone on it back in.
- A change is logged with the number of names added and removed, and not with the names.

Only the server process reads the list. It sends the names to an isolation worker with each call, so both executors
decide alike and a worker needs no access to the file or the table.

### D4. Signing in

A credential for a refused subject is answered as one that failed to verify, on every path: an HS256 or OIDC bearer, the
trusted identity header, a path-scoped sub-token, and a delegated token whose grant names the refused subject as its
subject or as its actor. The answer is the `401` [ADR-0121](0121-reserved-external-subjects.md) D2 gives a subject it
does not accept, so the caller is not told why. It is never a step down to `anonymous`, and the identity chain does not
go on to the next source. The server log has the reason. Such a request counts in the anonymous shares of the request
slots and the body budget (ADR-0170).

An exchange (ADR-0109 D3) or a redemption (D8) that names such a grant gets the `invalid_grant` a revoked one gets. The
grant itself stays, and a subject that is not refused can still read and revoke it.

One rule reads the other way. The actor of a live grant it has exchanged may not mint grants or sub-tokens (ADR-0109
D7), and for that rule a grant whose subject or actor is refused still counts as live. Refusing the person an agent acts
for therefore gives the agent nothing.

### D5. Work that needs no token

No code starts under the authority of a refused subject.

| What would start | What happens |
|---|---|
| A schedule or subscription the subject registered | The firing does not start and charges no quota. It is recorded as an `error` with the code `unavailable`. The registration stays. |
| A lifecycle hook the subject registered | The hook is not fired, and the log says so. The write that would have set it off succeeds. |
| A `runs_as=owner` verb the subject owns, called directly, composed, as an accessor or by a webhook | `503` `unavailable`, after the `execute` check, without `Retry-After`. The detail is one fixed sentence that names no verb and no person: "a verb in this request runs as its owner, and this server runs nothing as that owner now". Native verbs are included. |
| Work installed under a grant whose subject or actor is refused | As if the grant were revoked (ADR-0109 D6): `delegation-bound`. |

A webhook delivery refused this way releases its claim on the replay identity, so the sender's next try is judged
afresh (ADR-0161).

The places that ask are few: the subject rules every credential passes, the delegated principal, the exchange and the
redemption, the grant state that installed work reads, the firing, the hook, the `runs_as=owner` switch and the open
stream. A path that signs somebody in or synthesizes an owner's principal without asking would be a silent hole, so a
test lists every place that builds a principal and fails when a new one is not classified.

### D6. Work that is already running

- **An open event stream** that a refused subject opened ends when the server reads the list. A client that reconnects
  gets the `401`.
- **A running call and an operation started with `respond-async`** finish. A call tree keeps the list the server held
  when it began, for each verb it composes and each hook its writes set off, so a tree never changes its answer half-way.
  To stop a running call as well, restart the server.

### D7. Nothing is deleted

The subject's objects, verbs, registrations, grants and policies stay as they are, and other people's access to them
does not change. No policy changes, so no event-replay floor moves (ADR-0158). After `allow`, a token that has not
expired works again and the schedules go on; firings that were missed are not made up.

- `POST /admin/reset` keeps the list. It wipes what tenants stored, and the list is the operator's.
- A checkpoint copies the list. `restactd restore` never replaces a list: one that is in the data directory stays, and
  the snapshot's is put in place only when there is none (ADR-0125 D3).
- On PostgreSQL a database restored from a dump has the list of the dump. The operator runs `restactd subject list`
  before starting the servers.

To hand the person's verbs and objects to somebody else, an operator uses `/admin/reown` or `restactd reown`.

## Alternatives considered

- **A `RESTACT_*` setting and a restart.** The least to build. Lost: each stop is a restart of every server, and a
  restart can take as long as the calls that are running.
- **A file or ConfigMap the server rereads.** Lost: no other setting is reread, a mounted ConfigMap arrives late or, with
  `subPath`, never, and nothing tells the operator which servers have it.
- **An operator route first.** Lost for now: it is a change to the standard, it needs a rule against one operator
  refusing another, a stolen operator token could lock people out, and a way back in is needed for when nobody can sign
  in. A route can be added on the same record.
- **A reserved object that holds the list.** The most native form and the least safe. A verb runs with its caller's
  authority, so any verb an operator calls could empty the list, and a reset would delete it.
- **"Refuse tokens issued before this time", or a list of token ids.** Lost as the answer here: both end tokens and
  leave the work that needs none. The first is a useful addition for a leaked token.
- **The identity provider alone.** Lost: a token works until it expires, and the unattended work goes on.
- **The stored list and a setting beside it.** Lost: the command needs no token, so it is already the way back in, and
  two sources raise the question which one refuses a person.
- **Deleting or pausing the person's schedules, hooks and verbs.** Lost: a mistake could not be undone, and it would not
  end their tokens.

## Consequences

- One command stops a person on every server within seconds, and one command undoes it.
- **It needs a shell or the database.** A platform that gives neither leaves the operator with the identity provider and
  a rotated secret.
- **Other people notice.** A call into a verb that runs as the refused owner gets `503` until the verb has a new owner.
  On a filesystem that takes `/admin/reown` or a stopped server.
- **The command writes into the data directory of a running server** (ADR-0125 D1), for this one file.
- Each server on PostgreSQL holds one more connection.
- Names of people, and what a note says about them, are in snapshots and database dumps.
- **What an attacker gains: nothing.** No route, object, capability or discovery member reaches the list, so somebody who
  controls a verb, a stored value or a request can neither read nor change it. The check only refuses, so nobody's
  authority grows with a name on the list or off it. A refused person sees the answer to an invalid token.

## Channel reach (consumer ADR-0052)

- **HTTP API:** no new route, error code or feature token. `401`, `503` `unavailable`, `invalid_grant` and
  `delegation-bound` have one more cause each. The Core, Events and Delegation drafts allow a server to do this.
- **`restact mcp`:** no change. It passes the answers on.
- **`plugins/`:** the host configuration skill lists the command, and the sign-in skill names the refusal as one reason
  for a `401`.

## Residual risk

1. **What a refusal does not stop.** The same person without a token or under another name; the person's ordinary verbs
   when others run them, with those others' authority; connectors and secret slots the person owns, for whoever may use
   them; and access the person gave to others.
2. **A database restored from a dump brings the older list back.** The storage guide has the step that checks it.
3. **The list does not say who changed it.** It has a time and a note. The person behind the command is in the shell or
   database log, if one is kept.
4. **A worker that escapes without confinement, or on PostgreSQL, could take a name off the list.** It could already
   rewrite every policy and owner there.
5. **A server that cannot read the store keeps an older list**, so a new refusal waits until it can.
6. **An older version of the server on the same database ignores the list.** Finish the upgrade before relying on it.

## References

- ADR-0026, ADR-0121 (signing in and the answer to a refused credential), ADR-0092 and ADR-0109 (sub-tokens and
  delegated tokens).
- ADR-0039, ADR-0044, ADR-0045, ADR-0161, ADR-0196 (work that runs as its owner).
- ADR-0047, ADR-0048, ADR-0111, ADR-0124, ADR-0125, ADR-0131 (operator commands, snapshots, resets and reown).
- ADR-0170 (anonymous shares), ADR-0177 (what a worker can write), ADR-0158 (replay floors).
- The Core draft's "Authentication" section, the Events draft's lifecycle hooks and the Delegation draft's delegated
  tokens.
