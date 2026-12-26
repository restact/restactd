# Seed content at startup

`RESTACT_SEED_DIRS` preloads verbs and objects from directories you mount, the way an init container would. The host reads each
directory's manifest at boot and again after `POST /admin/reset`, and writes the content as the `anonymous` owner through the
same checks an HTTP deploy and a data-plane `PUT` apply. With the variable unset or empty the host seeds nothing, in every layout.

```sh
RESTACT_SEED_DIRS=/srv/seed/verbs:/srv/seed/pages restactd
```

The variable is a `PATH`-style list (`:`). Directories are applied in the order listed, and each is its own root: a manifest
names files relative to its own directory and cannot reach outside it. A relative directory resolves against the working
directory each time the list is read: at boot, at every `POST /admin/reset` and in `restactd audit`. The serving process and `restactd audit` read the variable; isolation workers never do.

The repository carries two bundles you can point it at: `examples/` (the demo verbs, the two document renderers and the
JavaScript and Python sample verbs from `examples/playground/examples/`) and `docs/` (these pages as `docs/<name>` objects).
`make run` and `make docker-run` seed both.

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

A seed cannot set `runs_as`, `invoker`, `input_schema`, `output_schema`, `requires`, `http` or `owner`, cannot deploy at root
scope, and cannot anchor a route at or below any object the [secrets mount](configuration.md) names. A route declared twice is
refused.

### Object entries

| Field | Meaning |
|---|---|
| `object` | The path. It passes the data plane's path checks and may not be at or below an object the secrets mount names. Required. |
| `members` | Member values, under the data-plane `PUT` rules. `$policy` is allowed. `$owner`, other `$` names and `null` (a removal) are refused. |
| `text` | A map from member name to a UTF-8 file, read into that member. A name may not also appear in `members`. |
| `optional` | See [failures](#failures). |

A path declared twice is refused. A `text` member publishes the file's contents: `anonymous` owns a seeded object,
so everyone may read it unless its entry sets `$policy`. Seed only what you would publish.

## What the host does

1. **Plan.** It reads every manifest and every file, checks each entry with the validators the HTTP plane uses, and records each
   file's sha256. It writes nothing.
2. **Apply.** After the script runners register, it applies the entries in list order. Each file is read once more and must match the
   plan's hash. A verb deploys only when its route is absent or owned by `anonymous`, and, under `strict` object binding, only when
   the object-binding gate admits its anchor. An object write goes through the ordinary write path as the anonymous principal, so
   the policy, the creation gate, hooks and events apply.

List a container whose `$policy` covers other objects before those objects, and an accessor before the object it serves:
during a reset, and on another server of the same store, an entry can be visible as soon as it is written. With policy
inheritance on, the host logs a warning for an object listed before such a container, and the container's `$policy` must
let the anonymous principal write, as `owner` does, or the objects below it are refused.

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
- With no authentication configured every caller is anonymous, so a seeded verb runs for anyone its policy admits.
- A script is checked under a fixed 60 s window, not the upload window, because it is operator configuration. See
  `RESTACT_SOURCE_VALIDATE_WALL_MS` in [configuration](configuration.md).
- There is no total size limit. Many large files make boot slow.
- Hosts started with different manifests against one store overwrite each other entry by entry; the last boot wins.

## Audit

`restactd audit ancestry` builds its list of seeded state from the same plan. An exact seed, its `$policy` included, and a
caller's instance under an exact seeded binding object are listed as `host-bootstrap` and not counted. Run the audit with the
server's `RESTACT_SEED_DIRS` and working directory, or the seeds show as foreign claims. A plan error makes it exit 1. A bundle
that anchors broad paths hides those collections from the audit's count. See [storage](operate/storage.md#audit-a-store-for-ancestor-claims).
