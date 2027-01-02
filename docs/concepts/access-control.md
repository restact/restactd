# Access control

This page says how restactd decides who may do what, and shows four things people often set up: sharing with one person, sharing with a group, blocking a sender, and running a forum. [Identity and authority](identity-and-authority.md) covers the other half: whose permissions a verb uses while it runs.

## The model in short

- An access rule is a list of the people who are allowed. If one entry matches the caller, the caller is in. Everybody else is refused.
- A new object and a new verb belong to whoever creates them, and nobody else can use them until the owner says so.
- There is no entry that keeps a person out. To keep somebody out, leave them off the list, or put a verb in front of the object that decides.
- Every request is checked when it arrives. A change to a rule counts from the next request.

On a server without authentication every caller is `anonymous`, and so is the owner of everything they create. The rules on this page start to matter once you [add authentication](../guides/authentication.md).

## Who can be named

| Entry | Who it lets in |
|---|---|
| `owner` | the owner of the object or verb |
| `public` | everyone, also without signing in |
| `sub:<id>` | one person or service, by the name in their token |
| `group:<g>`, `role:<r>`, `scope:<s>`, `claim:<k>=<v>` | whoever has it in their token |
| `prop:<name>` | the people named in that property of the object: one name, or a list of names |
| `inherited` | whoever a folder above lets read it ([only in an object's `read` list](identity-and-authority.md#share-what-is-below-a-folder)) |
| `creator` | the owner of the object that is written or deleted ([only in `write` and `delete` of a governing folder](identity-and-authority.md#who-may-create-below-a-folder)) |
| `readers:<path>` | whoever may read that object (verb policies only) |

A list is exact. `"read": ["sub:bob"]` lets Bob in and leaves the owner out, so name `owner` too. An empty list, an unknown word or a policy without `read` is refused with `400`, and nothing is stored.

## Which list decides

| Request | List that decides | If you set nothing |
|---|---|---|
| Read an object | `read` in its `$policy` | the owner |
| Find it in a listing | `list` in its `$policy` | whoever may read it |
| Create an object below a governing folder | `create` in the folder's `$policy`, or its `write` where it has none | the folder's owner |
| Change it | `write` | the owner |
| Delete it | `delete` | the owner |
| Publish to its topic | `publish` | the owner, and code the owner wrote |
| Change its `$policy` | no list: only the owner, or below a governing folder only that folder's owner | the same |
| Call a verb | `execute` in the verb's policy | the verb's owner |
| Read a verb's code | `read` in the verb's policy | the verb's owner |
| Replace a verb's code | `write` in the verb's policy, and strict binding also asks for the object | the verb's owner |

An object that `anonymous` owns can be read by everyone. Where authentication is configured, a caller who is not signed in does not count as the owner of a [seeded one](../seeding.md#what-the-host-does) when it would be changed or deleted. A caller who may not read an object gets `404`, as if it were not there. One who may only [find it in a listing](identity-and-authority.md#who-finds-an-object) gets `403`.

## Rules come from the nearest place

A folder is an object with other objects below its path: `team` is the folder of `team/plan`. When someone reads `team/plan`, the host looks for one rule and uses that one alone:

1. If a folder above it governs it (`"inherit": true`), `team/plan` uses its own `$policy` if it has one, and the nearest governing folder's otherwise.
2. Without a governing folder, `team/plan` uses its own `$policy` if it has one.
3. If it has none, the nearest folder that has a `$policy` is asked. With `"inherit": ["read"]` there, that folder's readers may read `team/plan` too, and so may its owner. `"list"` there hands down who finds it in a listing. Changing and deleting are not handed down this way.
4. Otherwise the object is private to its owner.

The rules of several folders are never added together. `GET /act/<object>?meta=policy` shows the owner the rule that applies, and `readFrom` names the folder when a folder supplies the readers. See [Share what is below a folder](identity-and-authority.md#share-what-is-below-a-folder). `"inherit": true` needs `RESTACT_POLICY_INHERITANCE` on the server.

## Limits add up

Some settings can only take access away. All of them apply together, on top of the rule above:

- the access list and `final` of a [declared property](../http-api.md#data-plane-the-noun)
- the bounds of a [delegated token](../guides/authentication.md), which never does more than the person who issued it
- a [`Restact-Write-Scope`](../http-api.md#write-scope-invocation-write-scope) header, which limits what one call may write
- the capabilities a verb was deployed with
- `RESTACT_CREATION_ALLOW` and `RESTACT_REGISTRATION_ALLOW`, which limit who may create objects, and schedules and subscriptions
- [`RESTACT_TRUSTED_AUTHORS`](identity-and-authority.md#trusted-authors), which limits whose code may use a caller's permissions
- the operator's list of refused subjects, which stops one person everywhere (see [Revoking access](../guides/authentication.md#revoking-access))

## Verbs, events and schedules

A verb reads and writes with its caller's permissions. If Bob may not read an object, a verb he calls can't read it for him. Two things change that:

- A verb deployed with `runs_as=owner` uses its owner's permissions. Its `execute` list decides who may call it, and its code decides what they get.
- Hooks, schedules and subscriptions run as the person who set them up. They carry that person's name and none of their roles or groups, so a rule meant for them needs `owner` or `sub:`.

An event stream shows an object's events only to people who may read the object, and it asks again for every event. An accessor verb changes how a `GET` or `PUT` looks. It doesn't guard the data, so set the `$policy` as well.

## Change a rule safely

A `$policy` is replaced as a whole. If you send only the entry you want to add, the entries you had are gone. Read the `ETag` first, then the policy, and send the full new policy with `If-Match`:

```sh
ETAG=$(curl -fsS -D - -o /dev/null -H "Authorization: Bearer $ANN" "$RESTACT_URL/act/notes/plan" |
  tr -d '\r' | sed -n 's/^[Ee][Tt][Aa][Gg]: //p')
curl -fsS -H "Authorization: Bearer $ANN" "$RESTACT_URL/act/notes/plan?meta=policy&raw=1"
echo '{"$policy":{"read":["owner","sub:bob","sub:carl"]}}' |
  RESTACT_TOKEN=$ANN restact put notes/plan --content-type application/json --if-match "$ETAG"
```

A `412` means someone changed the object in the meantime. Start again from the `ETag`. `raw=1` prints only what the object itself stores. On an object that somebody else owns, name `read`, `write` and `delete`, because `owner` in that policy means them and not you.

## The recipes

The recipes use a server with authentication on and the `restact` command, as in [one verb, two callers](../guides/caller-walkthrough.md). `RESTACT_URL` names the server. `ANN`, `BOB`, `CARL`, `DANA` and `POST` hold a token for each person and for the account that delivers messages. The names in the rules are the names in the tokens.

### Share with one person

Ann writes a note. It is private:

```sh
echo '{"text":"Launch in May"}' |
  RESTACT_TOKEN=$ANN restact put notes/plan --content-type application/json
```

She lets Bob read it:

```sh
echo '{"$policy":{"read":["owner","sub:bob"]}}' |
  RESTACT_TOKEN=$ANN restact put notes/plan --content-type application/json
RESTACT_TOKEN=$BOB restact get notes/plan
```

The text stays, because a `PUT` changes only the members it names. Carl gets `404`. Bob can read and not write; for that, add `"write": ["owner","sub:bob"]`. To take the note back, send `{"$policy":{"read":["owner"]}}`. What Bob has already read stays with him.

### Share with a group that someone else looks after

If your identity provider puts groups into the token, write `group:team` in the list and manage the members there. Otherwise keep the members in a property of a folder. Ann owns the folder `team`, and Carl looks after the members:

```sh
echo '{"members":["bob"],"$policy":{
  "read":["owner","sub:carl","prop:members"],
  "write":["owner","sub:carl"],
  "inherit":["read"]}}' |
  RESTACT_TOKEN=$ANN restact put team --content-type application/json
echo '{"text":"Agenda"}' |
  RESTACT_TOKEN=$ANN restact put team/agenda --content-type application/json
RESTACT_TOKEN=$BOB restact get team/agenda
```

`"inherit": ["read"]` lets the members read what is below `team` as well. Carl adds Dana. He sends the whole list, with the `ETag` he read, so that two changes at once don't overwrite each other:

```sh
ETAG=$(curl -fsS -D - -o /dev/null -H "Authorization: Bearer $CARL" "$RESTACT_URL/act/team" |
  tr -d '\r' | sed -n 's/^[Ee][Tt][Aa][Gg]: //p')
echo '{"members":["bob","dana"]}' |
  RESTACT_TOKEN=$CARL restact put team --content-type application/json --if-match "$ETAG"
RESTACT_TOKEN=$DANA restact get team/agenda
```

- Carl can change every property of `team`, but not its `$policy`. Keep only the member list there.
- A name in `members` is compared letter by letter. `group:staff` in it is a person with that name, not a group.
- No verb can change `members` while the `$policy` names it, whoever calls the verb. Otherwise somebody's code could add a name when Carl runs it.
- Someone taken off the list is refused from the next request on.
- An object below `team` with a `$policy` of its own follows that one. And any signed-in user may create an object below `team` where none exists. To decide that too, use a governing folder, as in the next recipe.

### Block a sender

A rule can't say "everyone except Bob". A verb can. Here nobody writes into Ann's inbox directly: the verb `send` delivers, and it looks at Ann's block list first. The account `post` owns the inboxes and the verb. This recipe needs `RESTACT_POLICY_INHERITANCE=1`, because without a governing folder any signed-in user could create a message below `inbox/ann` and skip the verb.

Set up the folder and Ann's inbox as `post`:

```sh
echo '{"$policy":{"read":["owner"],"write":["owner"],"delete":["owner"],"inherit":true}}' |
  RESTACT_TOKEN=$POST restact put inbox --content-type application/json
echo '{"blocked":[],"$policy":{
  "read":["owner","sub:ann"],
  "write":["owner","sub:ann"],
  "delete":["owner","sub:ann"],
  "inherit":true}}' |
  RESTACT_TOKEN=$POST restact put inbox/ann --content-type application/json
```

The verb runs as `post` and asks who started the call:

```sh
cat > send.js <<'EOF'
function invoke(input) {
  const sender = caller.invoker();
  if (sender === undefined) throw new Error("sign in to send a message");
  const blocked = obj.get("blocked");
  if (!Array.isArray(blocked)) throw new Error("the block list cannot be read");
  if (blocked.includes(sender)) throw new Error("this message was refused");
  const { id, text } = JSON.parse(input);
  if (!/^[a-z0-9-]{1,64}$/.test(id)) throw new Error("the id is not valid");
  obj.setAtIf(obj.path() + "/" + id, "message", { from: sender, text: String(text) }, null);
  return "sent";
}
EOF
curl -fsSg -X POST -H "Authorization: Bearer $POST" -H 'Content-Type: text/javascript' --data-binary @send.js \
  "$RESTACT_URL/act/modules?verb=inbox/{id}:send&kind=action&lang=text/javascript&runs_as=owner&invoker=1&exec=public"
```

Bob sends a message, and Ann reads it:

```sh
RESTACT_TOKEN=$BOB restact call inbox/ann:send --input '{"id":"m1","text":"Buy now"}'
RESTACT_TOKEN=$ANN restact get inbox/ann/m1
```

`from` is not `bob`. By default a verb sees a stable name that stands for the caller and is not their real one. So Ann blocks the sender of a message she has received, by copying `from` into her list:

```sh
FROM=$(RESTACT_TOKEN=$ANN restact get inbox/ann/m1 | sed -n 's/.*"from": *"\([^"]*\)".*/\1/p')
ETAG=$(curl -fsS -D - -o /dev/null -H "Authorization: Bearer $ANN" "$RESTACT_URL/act/inbox/ann" |
  tr -d '\r' | sed -n 's/^[Ee][Tt][Aa][Gg]: //p')
echo "{\"blocked\":[\"$FROM\"]}" |
  RESTACT_TOKEN=$ANN restact put inbox/ann --content-type application/json --if-match "$ETAG"
```

Bob's next message is answered `422`, and nothing is stored. Three things to keep:

- A name that Ann types, such as `bob`, matches nobody. The application should offer "block" on a message, not a text field.
- If the list is missing or is not a list, the verb refuses the message. A block that fails must not let the message through.
- Keep `post` as the owner of the verb. Another owner's verb sees other names, and the stored blocks would match nobody.

The verb uses `setAtIf` with `null` so that a sender can't overwrite a message that is already there. That needs a server that advertises `object-cas`. A person with a second account can still write to Ann from it.

### Run a forum

A board is a folder. Members add posts and edit their own, moderators edit and remove any post, and only moderators and the owner of the board change the board. This needs `RESTACT_POLICY_INHERITANCE=1`, and tokens that carry the roles `member` and `moderator`. The owner of the board stores one policy:

```json
{"$policy":{"inherit":true,
  "read":["role:member"],
  "create":["role:member"],
  "write":["owner","role:moderator","creator"],
  "delete":["owner","role:moderator","creator"]}}
```

| | member | author of the post | moderator | owner of the board |
|---|---|---|---|---|
| add a post | yes | yes | if also a member | if also a member |
| change or remove the post | no | yes | yes | yes |
| change the board | no | no | yes | yes |
| set a `$policy` on the board or a post | no | no | no | yes |

- [`create` and `creator`](identity-and-authority.md#who-may-create-below-a-folder) have their rules on the identity page.
- `read` names members alone, so add `role:moderator` and `owner` to it if they are not members.
- Whoever moderates posts may also change the board. Keep what moderators must not change in an object beside the board.
- Put replies beside posts, not below them. When somebody's reply lies below a deleted post, the post cannot be made again (`409`).

## What is left out

There are no deny rules, no policy language and no call to an outside policy service, and the rules of several folders don't add up. That is on purpose; the [decision record](../../spec/decisions/0224-what-the-access-model-leaves-out.md) gives the reasons and says what would change them.

## Next steps

- [Identity and authority](identity-and-authority.md): whose permissions a verb uses, and who owns a new object.
- [HTTP API](../http-api.md#data-plane-the-noun): every member of `$policy` and every answer.
- [Production checklist](../operate/production.md): the settings to review before you expose a server.
