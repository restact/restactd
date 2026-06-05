# REST/ACT MOO — design notes

How a LambdaMOO-style world maps onto REST/ACT, and the one constraint that shaped the whole thing.

## The constraint that decided the architecture

Two facts about the REST/ACT host drive every design choice here:

1. **`compose(verb, input)` resolves the target by EXACT string match** against the calling verb's
   declared `calls` allowlist (`host/src/wasm_exec.rs`). A declared pattern like `moo/{id}:look` does
   **not** match a concrete `moo/7:look` at compose time — only an exact, literal verb id does.
2. **The `object` capability is bound to one object.** A verb can `obj.get`/`obj.set` **its own**
   bound object's data; it can read others via `obj.get-at` but cannot *write* across objects.

Together these kill the intuitive design ("each MOO object is a REST/ACT object with its own verbs
that compose to other objects' verbs at runtime"). You can neither compose to a dynamically-named
per-object verb, nor have one verb mutate several objects.

### The resolution: one central `world` object

So the entire mutable game graph lives as data-plane properties on a **single `world` object**, and
every command verb is **bound to `world` at a fixed name**. The parser composes to `world:look`,
`world:say`, … — all literal strings in a fixed allowlist, satisfying (1) — and every verb writes
only `world`'s own properties, satisfying (2).

```
world  (one REST/ACT object)
  objects : id -> {name,description,parent,owner,class,aliases[],source,dest}   # the static graph
  loc     : id -> containerId        # location graph; "contents of X" = inverse lookup
  players : subject -> {id,name,seen} # bearer subject -> player object id
  log:<roomId> : {n, events:[…]}      # per-room event ring buffer (poll target)
  next, gseq : integer counters       # next object id, global event sequence
```

Properties are string→string (the `object` capability's value type), so each is a JSON blob.
**Per-room** log keys (`log:42`) matter: writes are last-writer-wins *per key*, so a `say` in room A
can't clobber a `say` in room B. The lower-frequency `objects`/`loc` share a key each and can race
under concurrent builds — acceptable for a demo, called out in the README.

## Request flow

```
POST /v1/world:command   body: "say hello"      (action, run as your bearer identity)
  └─ world:command parses the line, resolves dobj/iobj in your context,
     and  compose("world:say", {text, dobj, …})        ← exact-name compose
        └─ world:say reads caller.subject() (UNCHANGED through compose),
           looks up your player, appends to log:<room>, returns "You say…"
```

`world:command` is the only verb that composes; it declares the fixed sub-verb set as `calls=`. The
sub-verbs (`look`, `say`, `go`, `get`, `drop`, `dig`, `create`, `describe`, `who`, `page`, `emote`,
`inventory`, `examine`) are **also directly invocable over HTTP** — `POST /v1/world:say` works on its
own, which is what makes a *live-authored* verb playable even though the fixed parser can't compose to
it (the SPA falls back to direct invocation for any word the parser doesn't recognize).

Read-only verbs (`look`, `examine`, `inventory`, `who`, `events`) are **functions** (`GET`, safe,
cacheable); state-changing verbs are **actions** (`POST`). Identity is never passed through the
compose frame — each verb re-derives the actor from `caller.subject()`, because the principal is
preserved across composition.

## Identity & multiplayer

- Each demo character is a minted **HS256 bearer token** (`seed.sh`, signed with
  `RESTACT_JWT_SECRET`). `caller.subject()` returns `wizard`/`player1`/`player2`; `world:join` maps a
  subject to a player object on first connect.
- Presence is time-free: every command bumps a global sequence `gseq` and stamps the player's `seen`;
  `who` calls a player "online" if seen within the last few events. (The QuickJS runner has no
  ambient clock to depend on — by design.)
- The SPA polls `GET /v1/world:events?input=<room>:<sinceSeq>` ~once a second and renders new room-log
  entries, skipping the caller's own (already echoed first-person) and showing `page` events only to
  their addressee.

## The verbs: one shared library, sandbox-friendly

`verbs/_lib.js` is prepended to every verb at deploy time (`seed.sh` does `cat _lib.js verb.js`), so
helpers like `S()` (load state), `emit()`, `resolveRef()`, `renderRoom()` are in scope everywhere
without a module system. A verb is just `function invoke(input){…}`; globals `obj`, `caller`,
`compose`, `log` are the host capabilities (ADR-0023/0024/0027). The same `_lib.js` is served as
`/moo-lib.js` so the browser's `@program` panel can prepend it to user code before upload.

## Importing LambdaCore

`tools/import-core.mjs` parses the LambdaMOO **DB v4** text format: a header, then per-object blocks
(name, flags, owner, location/parent links, verbdefs, **propdefs**, **propvals**). The one subtlety:
an object's property *values* are stored in the order **own-properties-first, then inherited up the
parent chain** — verified against `#0` (whose first propval is its own `builder` = `#4`). Get that
order wrong and every description binds to the wrong name. We resolve `description`/`aliases` by
walking that order with `TYPE_CLEAR` meaning "inherit from parent".

The importer keeps a **curated subset** — the generic class hierarchy (`$root`/`$room`/`$exit`/
`$thing`/`$container`/`$note`/`$player`/`$prog`), the first room, and the player objects — because
bare LambdaCore ships almost no actual rooms. It then **synthesizes** a tiny explorable starter area
(a Living Room, a Garden, two exits, two things), logging exactly what was imported vs. synthesized.

## Why this is a good REST/ACT demo

A MOO is the *original* "users program the running server" system — and that is exactly the dangerous
capability REST/ACT is built to make safe. Here, an anonymous-ish player can `POST` JavaScript that
becomes a live API endpoint, runs as them, touches shared state through a gated capability, and is
metered and confined — with the threat model being *malicious uploads from day one*. The MOO just
makes that property tangible and fun.
