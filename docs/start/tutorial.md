# Tutorial: build a small app

In about 30 minutes you'll build a shared collection of bookmarks called a link shelf.
Alice and Bob can both add links and search by tag. You'll give Bob a way to count
a visit to Alice's link while keeping the URL under her control. A lifecycle hook
will record the newest link in a feed.

You'll need [restactd with the JavaScript runner](install.md), `curl` and `openssl`.
If you're coming from the [Quickstart](quickstart.md), stop its server with
Ctrl-C. This tutorial starts its own server with authentication.

## 1. Start a host with authentication

A shared app needs to know who is calling. From the repository root, start
the server with a signing secret for HS256 bearer tokens and a fresh data
directory. If you installed a release, work in an empty directory and replace
`cargo run -p restactd` with `restactd`.

```bash
SECRET=$(openssl rand -base64 48)
echo "$SECRET"
RESTACT_JWT_SECRET="$SECRET" RESTACT_DATA_DIR=./shelf-data cargo run -p restactd
```

The host requires a secret of at least 32 bytes. Leave the server running in this terminal. Copy the secret printed by the shell for step 2 and keep it private. Anyone with this secret can sign tokens for either user.

With authentication on, anonymous callers can still read public data and
invoke public verbs. They can't deploy code or write objects directly. The
server also defaults to strict object binding, so create an object before
deploying a verb on it.

In a second terminal, start in the same directory and make a folder for the rest of the steps.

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
  --data '{"title":"Link shelf","$policy":{"read":["public"],"inherit":["read"]}}' localhost:8080/act/links

curl -i -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' \
  --data '{"title":"The Rust Book","url":"https://doc.rust-lang.org/book/","tag":"rust"}' \
  localhost:8080/act/links/rust-book
```

Each creates its object and returns `201 Created`. Read the link back as Bob:

```sh
curl -H "Authorization: Bearer $BOB" localhost:8080/act/links/rust-book
```

```json
{"tag":"rust","title":"The Rust Book","url":"https://doc.rust-lang.org/book/"}
```

A new object is private to its first writer. Here `links` says that anyone may
read it and what is below it, so Bob can read this link, and only Alice can
change it. Check that Bob can't overwrite Alice's link and
an anonymous caller can't create a link with `PUT`.

```sh
curl -X PUT -H "Authorization: Bearer $BOB" -H 'Content-Type: application/json' \
  --data '{"title":"mine"}' localhost:8080/act/links/rust-book

curl -i -X PUT -H 'Content-Type: application/json' \
  --data '{"title":"anon"}' localhost:8080/act/links/anon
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

The title, URL and tag are strings. In the next step you'll add a numeric property for the click count.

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
  'localhost:8080/act/modules?verb=links/{id}:visit&kind=action&lang=text/javascript&runs_as=owner&exec=public'
```

Each successful deploy in this tutorial returns `201 Created` and a JSON
object with `verb`, `kind`, `sha256`, `imports` and `warnings`. The `warnings`
array is empty when the server has no warnings to report. For a script action
it says `event is withheld`. Nothing is wrong: the verbs here publish no events.
Add `event=allow` when you deploy one that does.

A new verb is private to its owner by default. `exec=public` lets anyone
call `visit`. That alone wouldn't let Bob change Alice's counter, because
verbs normally run as the caller. With `runs_as=owner`, the server runs
`visit` as Alice, the verb's owner. Bob can now count a visit while Alice
keeps control of the link.

Bob and an anonymous caller can both click:

```sh
curl -X POST -H "Authorization: Bearer $BOB" localhost:8080/act/links/rust-book:visit
curl -X POST localhost:8080/act/links/rust-book:visit
```

```json
{"url":"https://doc.rust-lang.org/book/","clicks":1}
{"url":"https://doc.rust-lang.org/book/","clicks":2}
```

The count is now part of the object's data, readable with a plain `GET`:

```sh
curl localhost:8080/act/links/rust-book
```

```json
{"clicks":2,"tag":"rust","title":"The Rust Book","url":"https://doc.rust-lang.org/book/"}
```

## 5. Search the collection

Bind a search function to `links`. It fetches one page of objects under `links/` with `obj.query`, sorted by title and optionally filtered by tag. The server includes only objects the caller can read.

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
  'localhost:8080/act/modules?verb=links:search&kind=function&lang=text/javascript&exec=public'
```

It is a function because it only reads, so you call it with `GET`:

```sh
curl localhost:8080/act/links:search
```

```json
[{"id":"rust-book","title":"The Rust Book","url":"https://doc.rust-lang.org/book/","tag":"rust","clicks":2}]
```

The store applies `orderBy` and `predicate`. A page can hold up to 1000 objects, but this function asks for at most 50 and returns only the first page. For a larger collection, read the page's `cursor` and pass it as `cursor` in the next call.

> [!TIP]
> Name verbs that are not accessors with care. `get`, `list`, `set`, `create`, `update` and `delete` are reserved names that the host dispatches on plain reads and writes of an object. That is why this verb is `search`, not `list`.

## 6. Let users add links as themselves

Alice wants each link to show who added it. Have `add` check the input,
write the link with `obj.setAt`, then record the caller's real subject with
`obj.setSubjectAt`. By default, [`caller.subject()`](../guides/authentication.md#what-a-verb-sees-of-the-caller)
would give the verb an opaque identifier specific to its owner.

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
  'localhost:8080/act/modules?verb=links:add&kind=action&lang=text/javascript&exec=public'
```

`add` keeps the default of running as the caller. For Alice's verb to record
Bob's real subject, Bob needs to consent with the `identity:disclose` scope.
From a checkout, mint a new token in the `link-shelf` terminal.

```sh
BOB=$(cargo run -q -p restactd --manifest-path ../Cargo.toml -- token mint --sub bob --scope identity:disclose --ttl 1h)
```

With an installed binary, use this command instead.

```sh
BOB=$(restactd token mint --sub bob --scope identity:disclose --ttl 1h)
```

Add two links as Bob.

```sh
curl -X POST -H "Authorization: Bearer $BOB" \
  --data '{"id":"axum","title":"Axum","url":"https://docs.rs/axum","tag":"rust"}' \
  localhost:8080/act/links:add

curl -X POST -H "Authorization: Bearer $BOB" \
  --data '{"id":"docs-rs","title":"docs.rs","url":"https://docs.rs","tag":"tools"}' \
  localhost:8080/act/links:add
```

```json
{"added":"links/axum"}
{"added":"links/docs-rs"}
```

Bob now owns those two objects. Because the verb runs as Bob, it cannot be used to overwrite Alice's link:

```sh
curl -X POST -H "Authorization: Bearer $BOB" \
  --data '{"id":"rust-book","url":"https://evil.example"}' \
  localhost:8080/act/links:add
```

```json
{"detail":"may not write 'links/rust-book'","restact_code":"forbidden","restact_verb":":add","status":403,"title":"Forbidden","type":"about:blank"}
```

The server checks Bob's permissions inside `add` just as it did for his direct
`PUT` in step 3. In step 4, `visit` could change the counter because Alice
explicitly chose `runs_as=owner` for that action. See [Identity and authority](../concepts/identity-and-authority.md).

Search again, filtering on a tag. `input` is a query parameter; `--data-urlencode` with `-G` encodes it:

```sh
curl -G --data-urlencode 'input={"tag":"rust"}' localhost:8080/act/links:search
```

```json
[{"id":"axum","title":"Axum","url":"https://docs.rs/axum","tag":"rust","clicks":0},{"id":"rust-book","title":"The Rust Book","url":"https://doc.rust-lang.org/book/","tag":"rust","clicks":2}]
```

## 7. React to new links with a hook

A lifecycle hook is a verb with a reserved name that the host calls after a write. `onCreate` runs when an object is first written. Keep a `feed` object holding the most recent addition. Alice creates the object and deploys the hook:

```sh
curl -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' \
  --data '{"title":"Latest link","$policy":{"read":["public"]}}' localhost:8080/act/feed

cat > oncreate.js <<'EOF'
// links/{id}:onCreate  runs after a new link object is first written
function invoke(event) {
  obj.setAt("feed", "latest", event);
  return { ok: true };
}
EOF
curl -g -X POST -H "Authorization: Bearer $ALICE" --data-binary @oncreate.js \
  'localhost:8080/act/modules?verb=links/{id}:onCreate&kind=action&lang=text/javascript'
```

The hook runs as Alice, its owner, so it can write to her `feed`. The event
identifies the writer in `subject`, which is `null` for an anonymous write.
Only a delegated write includes an `actor` field. These fields describe the
write and grant no permissions. Bob adds one more link with his own token.

```sh
curl -X POST -H "Authorization: Bearer $BOB" \
  --data '{"id":"tokio","title":"Tokio","url":"https://tokio.rs","tag":"rust"}' \
  localhost:8080/act/links:add
curl localhost:8080/act/feed
curl localhost:8080/act/links/tokio
```

```json
{"added":"links/tokio"}
{"latest":"{\"event\":\"onCreate\",\"object\":\"links/tokio\",\"subject\":\"bob\"}","title":"Latest link"}
{"addedBy":"bob","tag":"rust","title":"Tokio","url":"https://tokio.rs"}
```

The server waits for the hook to finish. If it fails, the write that triggered it still stands. See [Lifecycle hooks](../guides/lifecycle-hooks.md).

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
