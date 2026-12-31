# Seed content at startup

Set `RESTACT_SEED_DIRS` to preload verbs and objects from directories you mount. The host reads each
directory's manifest at startup and again after `POST /admin/reset`. It writes the content as the
`anonymous` owner, using the same checks as an HTTP deploy or a data-plane `PUT`.
Leave the variable unset or empty to skip seeding in any layout.

```sh
RESTACT_SEED_DIRS=/srv/seed/verbs:/srv/seed/pages restactd
```

Separate directories as you would in `PATH`, using `:`. The host processes them in the order listed.
Each manifest can name only files within its own directory, using paths relative to that directory.

The host resolves relative directory names against the working directory each time it reads the list,
at startup, on every `POST /admin/reset` and in `restactd audit`. Only the serving process and
`restactd audit` read the variable. Isolation workers never do.

The repository includes two seed bundles. The `examples/` bundle contains the demo verbs, both
document renderers and the JavaScript and Python sample verbs from `examples/playground/examples/`.
The `docs/` bundle loads these pages as `docs/<name>` objects. `make run` and `make docker-run` seed both.

## The manifest

Each directory holds one `restact-seed.json`:

```json
{
  "restact_seed": 1,
  "entries": [
    { "verb": "hello:greet", "module": "hello.js", "kind": "function", "exec": "public", "produces": "text/plain" },
    { "object": "docs/README", "members": { "title": "Hello" }, "text": { "document": "README.md" }, "optional": true }
  ]
}
```

The file is strict JSON of at most 1 MiB with at most 4096 entries, and an unknown field is refused. An entry is either a verb
entry or an object entry.

### Verb entries

A verb entry takes the parameters of `POST /act/modules` under their HTTP names.

| Field | Meaning |
|---|---|
| `verb` | The route, as in an upload. Required. |
| `module` | Relative path of the module. The extension sets the language: `.wasm`, `.js` (`text/javascript`) or `.py` (`text/x-python`). Required. A `.wasm` file may be up to 10 MiB and a script up to 256 KiB. |
| `kind` | `action` (the default) or `function`. |
| `exec` | One subject matcher for who may run the verb. The default is the anonymous caller's default policy. |
| `calls` | The routes the verb may compose. |
| `compose`, `object`, `event`, `llm` | Capability grants, `allow` or `deny`. **Every grant defaults to `deny`**, unlike an HTTP deploy: list what the verb needs. A function never holds `event`, even with `allow`. |
| `produces`, `description`, `fuel`, `mem_mb`, `wall_ms` | As in an upload, under the same bounds and clamps. A `produces` of `application/vnd.restact.ui+json` needs `kind` `function`, since an action may not declare it. |
| `optional` | See [failures](#failures). |

A seed cannot set `runs_as`, `invoker`, `input_schema`, `output_schema`, `requires`, `http` or `owner`, and cannot deploy at root
scope. A seed cannot create a [secret](http-api.md#secrets). A route declared twice is
refused.

### Object entries

| Field | Meaning |
|---|---|
| `object` | The path. It passes the data plane's path checks. Required. |
| `members` | Member values, under the data-plane `PUT` rules. `$policy` is allowed. `$owner`, other `$` names and `null` (a removal) are refused. |
| `text` | A map from member name to a UTF-8 file, read into that member. A name may not also appear in `members`. |
| `optional` | See [failures](#failures). |

A path declared twice is refused. A `text` member publishes the file's contents: `anonymous` owns a seeded object,
so everyone may read it unless its entry sets `$policy`. Seed only what you would publish. Who may change it is under
[what the host does](#what-the-host-does).

## What the host does

1. **Plan.** It reads every manifest and every file, checks each entry with the validators the HTTP plane uses, and records each
   file's sha256. It writes nothing.
2. **Apply.** After the script runners register, it applies the entries in list order. Each file is read once more and must match the
   plan's hash. A verb deploys only when its route is absent or owned by `anonymous`, and, under `strict` object binding, only when
   the object-binding gate admits its anchor. An object write goes through the ordinary write path as the anonymous principal, so
   the policy, the creation gate, hooks and events apply.

List a container before any objects its `$policy` covers. Likewise, list an accessor before the object it serves.
During a reset or on another server sharing the store, an entry can be visible as soon as the host writes it.
With policy inheritance on, the host warns if an object precedes its container. The container's `$policy` must
allow the anonymous principal to write, as `owner` does, or the host refuses the objects below it.

With authentication configured, the host marks every object it seeds, and only seeding then writes one as its `anonymous` owner. To
a caller who is not signed in, `owner` in the object's `write` and `delete` lists, and the default policy, mean nobody. This holds
inside a public verb, and for objects made or changed below a seeded folder whose `$policy` governs them (`"inherit": true`, with
`RESTACT_POLICY_INHERITANCE=1`). If visitors are meant to change an object through a verb, say so in its entry:
`"$policy": {"read": ["public"], "write": ["public"]}`, with `"delete": ["public"]` as well if they may delete it. No
response, event or `?meta=` view shows the mark. A server without authentication marks nothing, and each boot sets or removes
the marks on the objects it seeds.

Nothing records a deployer for a seeded verb. A seeded verb belongs to the anonymous owner and shares its pairwise namespace.

A restart applies the same entries again, so a seed is idempotent: it overwrites a seeded route and object with the manifest's
content. `POST /admin/reset` plans first and wipes only when the plan is clean, then applies again.

## Failures

| Situation | Result |
|---|---|
| The list has an empty element, a missing or non-directory element, or a directory twice | Boot refused (exit 1) |
| A directory has no `restact-seed.json`, or the manifest is not valid | Boot refused |
| An entry fails a check (a bad field, a refused field, a duplicate, a path outside the directory, an oversize file) | Boot refused, before anything is written |
| A required entry's file is missing | Boot refused |
| An `optional` entry's file is missing | The entry is skipped |
| An `optional` entry's file exists but cannot be read (permissions, a directory, not a regular file, over its size cap) | Boot refused. Only a missing file is skipped. |
| An `optional` entry names a language whose runner is not registered | The entry is skipped |
| An `optional` entry fails to apply | A warning; the rest go on |
| A required entry fails to apply | Boot refused; entries already applied stay and are applied again next boot |
| A route or anchor another owner holds | The entry fails, and what that owner holds is kept |
| A verb entry at a native verb's route, or one a shadow-denying native covers | The entry fails, as the HTTP deploy is refused (`403`) |
| The plan has an error during a reset | The reset answers `500` and wipes nothing |
| A required entry fails after a reset's wipe | The reset answers `500` and says the store was reset; the host keeps serving |

On PostgreSQL a refusal stops the booting node only.

Each directory logs one line, `seed: <dir>: verbs …; objects N; skipped K; failed F`, with routes and counts only. Member values
are never logged.

## Security notes

- The seed directory and the variable are operator authority. A caller, a verb or an object value cannot change what is seeded.
- Mount the directory read-only. The host never writes there, but it does not check the directory's permissions.
- Files open beneath the directory: a `..` component or a symlink that leaves it is refused. On Linux the kernel enforces this
  while it resolves the path. Elsewhere the host canonicalises the path and then opens it, which leaves a window for a swap by
  anyone who can write to the directory.
- A bundle acts as the anonymous principal. It owns the verbs and hooks below the anchors it owns, and under `strict` binding it
  cannot bind to another owner's anchor. It cannot take an invoker grant, run as owner or declare an HTTP verb.
- With no authentication configured every caller is anonymous, so a seeded verb runs for anyone its policy admits, and every caller
  owns the objects that boot seeds.
- An entry you take out of the manifest leaves its object and the object's mark in place, also on a server that later runs without
  authentication, where nobody may then change it. A folder that `anonymous` owns without the mark and whose `$policy` governs
  a seeded object decides for that object, so seed the folder too. An object that `anonymous` owns for
  another reason, such as one written before you configured authentication, has no such protection: a caller who is not signed in
  can change it through a public verb. Give it an owner with [`POST /admin/reown`](http-api.md#operator-ownership-recovery-post-adminreown).
- A script is checked under a fixed 60 s window, not the upload window, because it is operator configuration. See
  `RESTACT_SOURCE_VALIDATE_WALL_MS` in [configuration](configuration.md).
- There is no total size limit. Many large files make boot slow.
- Hosts started with different manifests against one store overwrite each other entry by entry; the last boot wins.

## Audit

`restactd audit ancestry` uses the same plan to identify seeded state. An exact match includes the seed's
`$policy`. The audit lists exact matches and a caller's instance under an exact seeded binding object as
`host-bootstrap` and excludes them from the count. Use the server's `RESTACT_SEED_DIRS` and working
directory when you run the audit, or seeds appear as foreign claims. A plan error causes the audit to exit 1.
A bundle that anchors broad paths hides those collections from the count. See [storage](operate/storage.md#audit-a-store-for-ancestor-claims).
