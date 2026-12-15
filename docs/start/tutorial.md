# Tutorial: build a small app

You will build a link shelf: a shared collection of bookmarks that two users add to, click through and search. Along the way you store object data, write verbs that act on it, query a collection, turn on authentication so callers cannot overwrite each other, and react to new links with a lifecycle hook. Plan on about 30 minutes.

You need a running restactd with the JavaScript runner (see [Install](install.md)) and `curl`. If you have not yet deployed a verb, do the [Quickstart](quickstart.md) first.

## 1. Start a host with authentication

A shared app needs to know who is calling. Start the host with a signing secret for HS256 bearer tokens and a data directory, from the repository root:

```bash
SECRET=$(openssl rand -base64 48)
echo "$SECRET"
RESTACT_JWT_SECRET="$SECRET" RESTACT_DATA_DIR=./shelf-data cargo run -p restactd
```

The host refuses to start with a secret shorter than 32 bytes. The host runs in the foreground, so copy the secret printed above; step 2 needs the same value in the second terminal.

Two things change when authentication is on. Anonymous callers can read but cannot deploy verbs or write data, and the host defaults to strict object binding, which means you must create an object before you deploy a verb on it. The tutorial uses both.

In a second terminal, also at the repository root, make a directory for the rest of the steps:

```sh
mkdir link-shelf && cd link-shelf
```

## 2. Make two users

restactd checks the signature on a token and trusts its `sub` claim as the caller's identity. `restactd token mint` signs a token with the same secret. It reads `RESTACT_JWT_SECRET` from its own environment, so export it in the `link-shelf` terminal, giving it the secret printed in step 1. In a checkout, as in step 1, run it through cargo. The manifest path points cargo back at the repository root, one level above `link-shelf`:

```sh
export RESTACT_JWT_SECRET='<the secret printed in step 1>'
ALICE=$(cargo run -q -p restactd --manifest-path ../Cargo.toml -- token mint --sub alice --ttl 1h)
BOB=$(cargo run -q -p restactd --manifest-path ../Cargo.toml -- token mint --sub bob --ttl 1h)
```

With an installed `restactd`, the last two lines are shorter:

```sh
ALICE=$(restactd token mint --sub alice --ttl 1h)
BOB=$(restactd token mint --sub bob --ttl 1h)
```

The variables `ALICE` and `BOB` hold the two tokens for the rest of the tutorial. Keep the same shell open. In a new shell, `cd` to `link-shelf`, export `RESTACT_JWT_SECRET` again with the same secret, and re-run the two mint lines.

## 3. Store links as object data

An object is a path with data attached. Start with the collection root `links`, then put the first link under it. Alice does both, so she owns them:

```sh
curl -i -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' \
  --data '{"title":"Link shelf"}' localhost:8080/v1/links

curl -i -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' \
  --data '{"title":"The Rust Book","url":"https://doc.rust-lang.org/book/","tag":"rust"}' \
  localhost:8080/v1/links/rust-book
```

Each creates its object and returns `201 Created`. Read the link back as Bob:

```sh
curl -H "Authorization: Bearer $BOB" localhost:8080/v1/links/rust-book
```

```json
{"tag":"rust","title":"The Rust Book","url":"https://doc.rust-lang.org/book/"}
```

Anyone can read an object's properties by default. The first writer owns the object and is the only one who can change it. Check that Bob cannot overwrite Alice's link, and that an anonymous caller cannot write at all:

```sh
curl -X PUT -H "Authorization: Bearer $BOB" -H 'Content-Type: application/json' \
  --data '{"title":"mine"}' localhost:8080/v1/links/rust-book

curl -i -X PUT -H 'Content-Type: application/json' \
  --data '{"title":"anon"}' localhost:8080/v1/links/anon
```

```json
{"detail":"may not write 'links/rust-book'","restact_code":"forbidden","restact_verb":"","status":403,"title":"Forbidden","type":"about:blank"}
```

```http
HTTP/1.1 401 Unauthorized
www-authenticate: Bearer
…

{"detail":"authentication required to mutate on this server","restact_code":"unauthorized","restact_verb":"","status":401,"title":"Unauthorized","type":"about:blank"}
```

A property can hold any JSON value, so the click count in the next step is stored as a number.

## 4. Count clicks with an action

A verb bound to `links/{id}` acts on whichever link the URL names. This one returns the link's URL and counts the click:

```sh
cat > visit.js <<'EOF'
// links/{id}:visit  counts a click and returns the target URL
function invoke(input) {
  const url = obj.get("url");
  if (!url) throw new Error("this link has no url");
  const clicks = Number(obj.get("clicks") ?? 0) + 1;
  obj.set("clicks", clicks);
  return { url, clicks };
}
EOF
```

Alice deploys it. Two extra parameters decide who can call it and as whom it runs:

```sh
curl -g -X POST -H "Authorization: Bearer $ALICE" --data-binary @visit.js \
  'localhost:8080/v1/modules?verb=links/{id}:visit&kind=action&lang=text/javascript&runs_as=owner&exec=public'
```

Every deploy answers `201 Created` with a small JSON object (`verb`, `kind`, `sha256`, `imports`), which the tutorial does not repeat.

A new verb is private to its owner. `exec=public` lets anyone call it. Normally a verb runs with its caller's authority and so cannot write an object the caller does not own, which would stop Bob from bumping Alice's counter. `runs_as=owner` makes this one verb run with its owner's authority instead. That is a deliberate widening you opt into per verb; the default stays run-as-the-caller.

Bob and an anonymous caller can both click:

```sh
curl -X POST -H "Authorization: Bearer $BOB" localhost:8080/v1/links/rust-book:visit
curl -X POST localhost:8080/v1/links/rust-book:visit
```

```json
{"url":"https://doc.rust-lang.org/book/","clicks":1}
{"url":"https://doc.rust-lang.org/book/","clicks":2}
```

The count is now part of the object's data, readable with a plain `GET`:

```sh
curl localhost:8080/v1/links/rust-book
```

```json
{"clicks":2,"tag":"rust","title":"The Rust Book","url":"https://doc.rust-lang.org/book/"}
```

## 5. Search the collection

A function bound to `links` can read every object under the prefix `links/` in one call with `obj.query`. It returns an ordered, filtered page of objects, limited to what the caller may read:

```sh
cat > search.js <<'EOF'
// links:search  input: {"tag": "rust"} (optional); returns the links under links/
function invoke(input) {
  const opts = input ? JSON.parse(input) : {};
  const q = { prefix: "links/", orderBy: "title", limit: 50 };
  if (opts.tag) q.predicate = { key: "tag", value: opts.tag };
  const page = obj.query(q);
  return page.objects.map(o => ({
    id: o.path.slice("links/".length),
    title: o.properties.title,
    url: o.properties.url,
    tag: o.properties.tag,
    clicks: o.properties.clicks ?? 0,
  }));
}
EOF
curl -X POST -H "Authorization: Bearer $ALICE" --data-binary @search.js \
  'localhost:8080/v1/modules?verb=links:search&kind=function&lang=text/javascript&exec=public'
```

It is a function because it only reads, so you call it with `GET`:

```sh
curl localhost:8080/v1/links:search
```

```json
[{"id":"rust-book","title":"The Rust Book","url":"https://doc.rust-lang.org/book/","tag":"rust","clicks":2}]
```

`orderBy` and `predicate` run in the store. A page holds at most 1000 objects, and a longer result carries a `cursor` to pass back as `cursor` in the next call. With this many links one page is enough.

> [!TIP]
> Name verbs that are not accessors with care. `get`, `list`, `set`, `create`, `update` and `delete` are reserved names that the host dispatches on plain reads and writes of an object. That is why this verb is `search`, not `list`.

## 6. Let users add links as themselves

A direct `PUT` stores whatever the client sends and records no author. A verb can validate the input and stamp the caller's name on the link. Inside a verb, `obj.setSubject(name)` stores the caller's real subject in a property, and `obj.setAt` writes to another object *as the caller*. (`caller.subject()` is an opaque per-owner identifier by default, not the login name; see [Authentication](../guides/authentication.md#what-a-verb-sees-of-the-caller).)

```sh
cat > add.js <<'EOF'
// links:add  input: {"id","title","url","tag"}; records who added the link
function invoke(input) {
  const l = JSON.parse(input);
  if (!l.id || !l.url) throw new Error("id and url are required");
  const path = "links/" + l.id;
  obj.setAt(path, "title", l.title ?? l.id);
  obj.setAt(path, "url", l.url);
  obj.setAt(path, "tag", l.tag ?? "misc");
  obj.setSubjectAt(path, "addedBy");
  return { added: path };
}
EOF
curl -X POST -H "Authorization: Bearer $ALICE" --data-binary @add.js \
  'localhost:8080/v1/modules?verb=links:add&kind=action&lang=text/javascript&exec=public'
```

This verb does not set `runs_as=owner`, so it runs as whoever calls it. Storing the caller's real name is something the caller has to agree to, so a token whose holder allows it carries the `identity:disclose` scope. Without it the call is refused. Mint Bob a new token with `--scope identity:disclose` added to the command from step 2, and he adds two links. From a checkout, run the mint through cargo as step 2 shows (`cargo run -q -p restactd --manifest-path ../Cargo.toml -- token mint --sub bob --scope identity:disclose --ttl 1h`); with an installed `restactd`:

```sh
BOB=$(restactd token mint --sub bob --scope identity:disclose --ttl 1h)
curl -X POST -H "Authorization: Bearer $BOB" \
  --data '{"id":"axum","title":"Axum","url":"https://docs.rs/axum","tag":"rust"}' \
  localhost:8080/v1/links:add

curl -X POST -H "Authorization: Bearer $BOB" \
  --data '{"id":"docs-rs","title":"docs.rs","url":"https://docs.rs","tag":"tools"}' \
  localhost:8080/v1/links:add
```

```json
{"added":"links/axum"}
{"added":"links/docs-rs"}
```

Bob now owns those two objects. Because the verb runs as Bob, it cannot be used to overwrite Alice's link:

```sh
curl -X POST -H "Authorization: Bearer $BOB" \
  --data '{"id":"rust-book","url":"https://evil.example"}' \
  localhost:8080/v1/links:add
```

```json
{"detail":"may not write 'links/rust-book'","restact_code":"forbidden","restact_verb":":add","status":403,"title":"Forbidden","type":"about:blank"}
```

The same write check that blocked Bob's direct `PUT` in step 3 applies inside the verb. A verb can never do more than its caller. See [Identity and authority](../concepts/identity-and-authority.md).

Search again, filtering on a tag. `input` is a query parameter; `--data-urlencode` with `-G` encodes it:

```sh
curl -G --data-urlencode 'input={"tag":"rust"}' localhost:8080/v1/links:search
```

```json
[{"id":"axum","title":"Axum","url":"https://docs.rs/axum","tag":"rust","clicks":0},{"id":"rust-book","title":"The Rust Book","url":"https://doc.rust-lang.org/book/","tag":"rust","clicks":2}]
```

## 7. React to new links with a hook

A lifecycle hook is a verb with a reserved name that the host calls after a write. `onCreate` runs when an object is first written. Keep a `feed` object holding the most recent addition. Alice creates the object and deploys the hook:

```sh
curl -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' \
  --data '{"title":"Latest link"}' localhost:8080/v1/feed

cat > oncreate.js <<'EOF'
// links/{id}:onCreate  runs after a new link object is first written
function invoke(event) {
  obj.setAt("feed", "latest", event);
  return "ok";
}
EOF
curl -g -X POST -H "Authorization: Bearer $ALICE" --data-binary @oncreate.js \
  'localhost:8080/v1/modules?verb=links/{id}:onCreate&kind=action&lang=text/javascript'
```

A hook runs with its owner's authority, not the writer's. That is why Alice's hook can write to `feed`, which Bob does not own. The writer's identity arrives in the event payload for information only. Bob adds one more link:

```sh
curl -X POST -H "Authorization: Bearer $BOB" \
  --data '{"id":"tokio","title":"Tokio","url":"https://tokio.rs","tag":"rust"}' \
  localhost:8080/v1/links:add
curl localhost:8080/v1/feed
curl localhost:8080/v1/links/tokio
```

```json
{"added":"links/tokio"}
{"latest":"{\"event\":\"onCreate\",\"object\":\"links/tokio\",\"subject\":\"bob\"}","title":"Latest link"}
{"addedBy":"bob","tag":"rust","title":"Tokio","url":"https://tokio.rs"}
```

Hooks are synchronous and best-effort: if a hook fails, the write that triggered it is kept. See [Lifecycle hooks](../guides/lifecycle-hooks.md).

## What you built

| Piece | Where it is used |
|---|---|
| Object data over `PUT` and `GET` | Links, with the first writer owning each one |
| An action bound to `links/{id}` | `visit`, using `obj.get` and `obj.set` |
| A function over a collection | `search`, using `obj.query` |
| Authentication and run-as-caller | `add`, where Bob's identity limits what the verb can write |
| A per-verb opt-out of run-as-caller | `visit`, with `runs_as=owner` |
| A lifecycle hook | `onCreate`, feeding the `feed` object |

## Where to go next

- Run a verb on a timer, for example to purge stale links: [Schedules and subscriptions](../guides/schedules.md).
- Keep API keys out of verbs and route model calls through a connector: [Outbound calls and secrets](../guides/egress.md).
- Call one verb from another: [Compose verbs](../guides/composition.md).
- Replace the shared secret with your identity provider: [Add authentication](../guides/authentication.md).
- Everything about objects, ownership and queries: [Store and query object data](../guides/object-data.md).
- Before you expose this to anyone else: [Production checklist](../operate/production.md).
