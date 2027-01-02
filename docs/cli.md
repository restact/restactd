# The restact command line

Use `restact` to deploy verbs, call them and manage objects on any REST:ACT
server. The client reads the server’s discovery document, builds the request
URL and reports the result as an exit code. It sends braces literally, so
`items/{id}:get` needs no `curl -g`.

To run or configure the server, use `restactd`. See
[Configuration](configuration.md) and [Operate](operate/production.md).

To build the client from source, run these commands from the repository root.

```sh
cargo build -p restact          # target/debug/restact
cargo run -p restact -- --help  # or run it in place
```

The examples assume the client is on your PATH and the server is listening
at the default address, `http://127.0.0.1:8080`.

## Commands

| Command | What it does |
|---|---|
| `restact context add NAME --url URL [--token-stdin] [--use] [--allow-plaintext]` | Add or update a named server. |
| `restact context use NAME` | Make a context current. |
| `restact context ls` | List contexts. |
| `restact context rm NAME` | Remove a context and its stored token. For a grant context, forget its secret locally; the grant stays live. |
| `restact context show [NAME]` | Show a context (the current one by default). A grant context also shows its grant id, actor, read-only flag and where the secret is stored, never the secret. |
| `restact grant create AGENT [--write] [--ttl DURATION] [--label TEXT] [--token-stdin] [--force]` | Create a grant for an agent and a context `AGENT` that uses it. |
| `restact grant ls` | List your live grants and the local context that holds each. |
| `restact grant rm AGENT_OR_ID [--yes]` | Revoke a grant and forget its local context. |
| `restact grant set AGENT_OR_ID [--read-only \| --write] [--ttl DURATION] [--label TEXT]` | Change or renew a grant. |
| `restact discover [--raw]` | Show the server's version, binding mode, features, accepted languages and verbs. `--raw` prints the discovery document. |
| `restact deploy FILE --verb ROUTE:NAME --kind function\|action [options]` | Deploy a verb from a `.wasm`, `.js` or `.py` file. |
| `restact call ROUTE:VERB [options]` | Call a verb. A function is a `GET`, an action a `POST`, taken from discovery. |
| `restact ls verbs [PREFIX]` | List the verbs the server advertises. |
| `restact ls objects [--prefix P] [--filter K=V] [--limit N]` | List stored objects, following every page. |
| `restact get PATH [-o FILE]` | Read an object, or a verb property such as `docs:summarize/policy`. |
| `restact put PATH [FILE] [--content-type T] [--if-match ETAG] [--write-scope P]... [--write-scope-none]` | Store a file (or stdin) as an object. |
| `restact rm PATH [--yes] [--write-scope P]... [--write-scope-none]` | Remove an object, or a verb when the path is `ROUTE:VERB`. |
| `restact history ROUTE:VERB` | List a verb's superseded versions. |
| `restact rollback ROUTE:VERB --to N\|HASH [--yes]` | Restore an earlier version of a verb's code. Refused if the code changes meanwhile, except that when the server lost the stored code it warns that it cannot detect such a change. |
| `restact events tail PATH [--after ID]` | Follow an object's event stream: its stored events, not the [ephemeral ones](http-api.md#events-for-open-streams-only). |
| `restact admin reset --yes` | Wipe all tenant state. |
| `restact admin checkpoint` | Ask the server for a durable checkpoint. |
| `restact admin reown --from S --to S [--path P] [--subtree] [--dry-run] [--yes]` | Move the verbs and objects one subject owns to another. |
| `restact mcp` | Serve the MCP bridge. See [below](#restact-mcp). |
| `restact --version` | Print the version line. |

`restact COMMAND --help` prints the options of each command.

### Global flags

These work on every command.

| Flag | Meaning |
|---|---|
| `--url URL` | The server for this command only. No stored token is sent. |
| `--context NAME` | Use this named context. |
| `--json[=BOOL]` | Print one JSON document on stdout. A failure prints `{"error": {"exit": N, "message": "..."}}`, with `status` and `problem` added when the server answered. `events tail` prints one JSON event per line. |
| `-v`, `--verbose` | Log each request line and response status on stderr. The token is never logged. |
| `--timeout SECS` | Whole-request timeout, 30 by default. For `events tail` it is the idle timeout. |
| `--max-bytes N` | Largest body, 64 MiB by default. It caps request bodies, response bodies and the total of a listing. |

### Grants

A grant lets an agent act on your behalf with fewer permissions. Run
`restact grant create` yourself. It creates a read-only grant by default,
signs `restact` in as the grant’s client actor and saves a context named
`AGENT` for the agent.

Use your own credential (a stored context token, `RESTACT_TOKEN` or
`--token-stdin`). The server advertises
`delegated-client-actors` when `RESTACT_JWT_SECRET` is set and
`RESTACT_DELEGATION` isn’t `off`. If the server doesn’t advertise the
feature, the command exits 3 and creates no grant.

This example first lists verbs using the agent’s context. The last two
commands grant write access for two hours and then revoke the grant.

```sh
restact grant create agent --ttl 8h --label "docs agent"
restact --context agent ls verbs
restact grant ls
restact grant set agent --write --ttl 2h
restact grant rm agent --yes
```

- `--write` makes the grant allow changes; without it the grant is read-only. `--ttl` is a number of seconds or a number with `s`, `m`, `h` or `d`; the server clamps it to its own maximum.
- `create` refuses an existing context name unless you pass `--force`, and refuses a name outside 1 to 64 of `A-Za-z0-9._-` (exit 2). It prints the grant id, the actor and, for a read-only grant, `read-only`. With `--json` it prints no secret.
- `rm` revokes the grant on the server, then deletes the local secret and context. If the revoke fails it exits with the code that failure maps to (1 for a refusal or a server error, 3 for a `501`, 4 for authentication, 5 for transport, 2 for a local lock or file failure) and keeps the local state. Off a terminal it needs `--yes`.
- `set` accepts a grant id as well as a context name. It also renews the grant's roles and scopes to yours as they are now.
- `create` needs a host that advertises both `delegated-tokens` and `delegated-client-actors` (exit 3 otherwise). If anything fails after the host made the grant, `create` revokes it, and if that revoke fails too it prints the grant id and `restact grant rm -- ID` on stderr. A create reply whose grant id cannot go in a route exits 5 with nothing revoked, so that grant lives until it expires.
- Every `grant` command uses your own credential, so on a grant context it exits 2 before sending anything.
- While you are the actor of a live grant you have exchanged, `grant create` and `grant set` are refused with `403` `delegation-bound`, and print the id and expiry of each grant that binds you, at most 16.
- `restact mcp` runs on a grant context and exchanges for its own token. See [`restact mcp`](#restact-mcp).

### Deploy

The examples below use these two files.

```sh
echo 'function invoke(name) { return "Hello, " + name; }' > hello.js
echo 'function invoke(note) { obj.set("text", JSON.parse(note).text); }' > save.js
restact deploy hello.js --verb greeter:hello --kind function
restact deploy save.js --verb 'notes/{id}:save' --kind action
```

The language comes from the file extension: `.wasm` is a compiled component, `.js` is `text/javascript`, `.py` is `text/x-python`. Source files are checked against the server's accepted languages first, and a server that does not take that language gives exit 3. Any other extension is a usage error.

| Option | Meaning |
|---|---|
| `--kind function\|action` | Required, except with `--update`, which keeps the verb's kind. |
| `--calls ROUTE:VERB` | A verb this one composes. Repeat it or separate the values with commas; the client percent-encodes each entry and joins them with a raw comma. A comma always separates two entries here, so an entry that holds a comma (sent as `%2C`) has to be deployed with `POST /act/modules` directly or through `restact mcp`. |
| `--requires TOKEN,...` | Feature tokens the verb needs. Repeat it or separate the values with commas. A token the server does not advertise is refused with `501`. `--requires ''` clears the list explicitly. Not allowed with `--update`. |
| `--produces TYPE`, `--description TEXT` | The output media type, and a description for people and models. Left out, a script verb answers `application/json` and a `.wasm` verb `application/octet-stream`; a verb that returns text sets `--produces text/plain`. |
| `--input-schema FILE`, `--output-schema FILE` | A JSON Schema file for the verb's input or output, sent compact as `input_schema`/`output_schema`. The file is read and parsed first (subject to `--max-bytes`; not JSON is exit 2). A server that does not advertise `verb-schemas` is refused with exit 3. Not allowed with `--update`. |
| `--exec public\|owner` | Who may invoke the verb. The default is `owner`. |
| `--allow CAP` | Grant a capability the verb declares: `object`, `compose`, `event`, `llm` or `webhook`. `event`, `llm` and `webhook` are granted only when named; `object` and `compose` are granted unless denied. The server refuses `--allow` (400) for a capability it does not implement. Repeatable. |
| `--deny CAP` | Withhold a capability: `object`, `compose`, `event`, `llm` or `webhook`. Repeatable. Naming one capability in both `--allow` and `--deny` is a usage error. |
| `--fuel N`, `--mem-mb N`, `--wall-ms N` | Per-call limits. |
| `--runs-as owner\|caller` | Run with the owner's authority, or the caller's (the default). |
| `--http` | Declare an HTTP-shaped verb. The server must advertise `verb-http-handler`, else exit 3 naming it. |
| `--request-header NAME` | A request header the HTTP verb reads. Repeat it; sent as one comma list. Needs `--http`. |
| `--request-query NAME` | A query parameter the HTTP verb reads (`*` accepts and drops every other one). Repeat it; sent as one comma list. Needs `--http` and a server that advertises `verb-http-query`, else exit 3 naming it. |
| `--http-produces TYPE` | A media type the HTTP verb answers in. One per flag, repeatable; sent as one comma list. Needs `--http`. |
| `--redirects none\|same-origin\|listed-origins` | Where the HTTP verb may redirect. Needs `--http`. |
| `--lib FILE` | Put a library file in front of a `.js` or `.py` source. Repeatable; each file is followed by a newline. |
| `--update` | Replace the code of an existing verb. Where the verb is only inherited, this [creates your own definition](http-api.md#overriding-an-inherited-verb), and the command says so. |
| `--create-only` | Fail with `412` if the verb already exists. The server must advertise `verb-conditional-requests`. |
| `--if-match TAG` | Replace the verb only while its deployment tag is `TAG`, else `412`; `*` replaces any existing verb and never creates one. The tag is `deploymentTag` in the deploy answer and in `GET .../meta`, quotes included. The server must advertise `verb-conditional-deployment`, else exit 3 naming it. |

Use `--update` to replace only the code. A full redeploy replaces the
descriptor and resets omitted options to the server’s defaults, with some
exceptions. When the owner redeploys, the policy stays in place (`--exec`
overrides only the execute grant). The server also keeps data-property
declarations, a webhook `verify` gate and any capability grants you don’t
mention with `--allow` or `--deny`.

Before a full redeploy (without `--update` or `--create-only`), the client
runs local checks and reads the descriptor with `GET .../meta`. It prints one
`warning:` line on stderr naming the flags for options you omitted, then
continues with the deployment. With `--json`, this warning appears first in
`warnings` as `{"code": "redeploy-clears-options", "verb": "<ROUTE:NAME as given>", "options": ["--calls", ...]}`.
You won’t see the warning if the read fails, the route is unused or you
lack permission to read the verb.

When you replace a JavaScript or Python script with another script, the
warning omits `--produces` if the previous response type was exactly
`application/json`. Discovery shows the same type whether you chose JSON
explicitly or accepted the default. The new script still returns JSON, but
the server no longer stores `application/json` as an explicit declaration.

This matters if a compiled component later replaces the script or overrides
it at a child path. The component defaults to `application/octet-stream`,
and with `--http` it must declare JSON to use it. Repeat
`--produces application/json` to keep the explicit declaration. Uploading a
`.wasm` file over the script does trigger a warning because the component
defaults to `application/octet-stream`.

If you omit both `--allow` and `--deny` for a capability, the server keeps
its current grant. The client therefore skips grant flags in this warning.
The server has separate warnings, one per line, for capabilities a verb
declares but doesn’t receive because you omitted the flag.

A webhook `verify` gate also preserves the entire `http` declaration when
you omit `--http`. The warning then skips the `--http` options. If you do
pass `--http`, the server replaces the declaration and keeps only the gate.

The client warns only when the returned route matches the one you’re
deploying. It treats `{name}` as `{id}` when comparing them because `/meta`
can also return an ancestor’s verb.

The warning lists `--fuel`, `--mem-mb` and `--wall-ms` only for stored limits
that differ from `defaultCapabilities`. If the server advertises no defaults,
the client omits the limits. If the operator sets ceilings below the defaults,
the server stores the lower values, so those limits always appear in the
warning. Use `--update` to keep all settings.

`--if-match` cannot be combined with `--exec`, `--create-only` or `--update` (exit 2): the tag does not cover the policy, and `--update` compares the code tag, not the deployment tag.

`--update` and `--create-only` cannot be combined, and `--update` replaces only the code, so it refuses the descriptor options (`--kind` through `--redirects`) with exit 2. `--lib` still applies. A route with `{id}` is passed as written. A deploy that returns `warnings` prints each as a `warning:` line on stderr (not with `--json`, whose `result` carries them).

A deploy sends its options in the request target, and a target over 65,534 bytes (the host address counts) is refused before the deploy is sent, with exit 2. The message gives the size and names the largest field, usually `input_schema` or `output_schema`; shorten that field. Each byte outside `A-Z a-z 0-9 . _ ~ -` counts three once encoded. Any other command whose request URL is over that limit is refused the same way (exit 2) before it is sent.

### Call

```sh
restact call greeter:hello --input Ada
echo Grace > name.txt
restact call greeter:hello --input-file name.txt
restact call notes/todo:save --input '{"text":"call Sam"}'
restact call greeter:hello -o greeting.txt
```

The client looks up the route in discovery to choose the HTTP method.
A deployed verb may be missing from discovery if you can neither read nor
invoke it. In that case the client sends `OPTIONS` without credentials and
checks `Allow`. A `GET` identifies a function and a `POST` identifies an
action. The client then calls the verb with your token. A 401 or 403 from
the host gives exit 4. A 404 from the probe gives exit 1.

If the probe returns 405 or 501, or `Allow` lists both methods, the client
can’t determine the kind. Conflicting kinds in discovery have the same
effect. The client exits 2 and asks you to choose `--get` or `--post`.
Either flag skips the probe.

Supply input as `--input TEXT`, `--input-file FILE`, or `-` for stdin.

- For a function (`GET`), the client URL-encodes `--input TEXT` as the
  `input` query parameter. A request target over 64 KiB including the host
  address gives exit 2 and suggests `--input-file`. Use `--input-file` or
  `-` to send large inputs in the GET body. The client determines the body
  type the same way it does for a POST.
- For an action, the client sends the input in the POST body.

Combining `--query input=...` with any of those options supplies input twice.
The client exits 2 and names both options. For other parameters, use
`--query K=V`. The client checks names as it does for `--header`.
It always rejects `access_token`, names beginning with `_` and `input` on an
action. For a listed verb, it also rejects names outside `httpVerb.requestQuery`
unless that list includes `*`. A verb without `httpVerb` accepts only `input`.
These checks return exit 2 before sending the call. The server also rejects
undeclared names with `400`, even if you force `--get` or `--post` without
a discovery read.

`--accept TYPE` and `--idempotency-key KEY` set the corresponding headers.
Setting either header again with `--header` gives exit 2. Use `-o FILE` to
save the response body. If you get `409` `request-in-flight`, the first call
with that key is still running. Wait at least a second, then repeat the
command with the same key.

Use `--write-scope PATH` up to 16 times to limit writes throughout the call
tree, or `--write-scope-none` to block all writes. Each path is a prefix
matched by whole segments. For example, `ws/1` covers `ws/1` and `ws/1/a`
and excludes `ws/10`. These options send `Restact-Write-Scope` as an RFC 9651 List of Strings (or the Token `none`), and a write outside the scope is the host's `403` (exit 4). `put` and `rm` take them too, for an object path (not a verb or a verb property).

Supply a plain, concrete object path up to 1024 bytes long. The client
percent-encodes spaces and non-ASCII characters for you. It rejects `%`,
verb names, `*`, `{...}`, empty or `@` segments, a leading `/` and a trailing
`/`. Each path already covers its descendants, so use `ws/1` and omit the
trailing slash in `ws/1/`.

An invalid path, more than 16 paths, or combining `--write-scope` with
`--write-scope-none` gives exit 2 before the call. If the server doesn’t
advertise `invocation-write-scope`, the client exits 3 and names the missing
feature.

Check that the server echoes the `Restact-Write-Scope` you requested. A
missing or different scope can mean the server didn’t apply your limit. For
example, an `Idempotency-Key` replay can return a result from a call with a
different scope. The client prints a `warning:` on stderr in either case.

With `--json`, successful `call`, `put` and `rm` responses include
`writeScope`. It contains the echoed value including quotes (`"\"ws/1\""`),
or `null` if missing. The client includes any scope warning as a
`{"code": "write-scope-unconfirmed", "sent": "...", "applied": "..."|null}`
object in the `warnings` array.

Use the dedicated option. The client rejects `--header Restact-Write-Scope=...`,
and `restact mcp` has no equivalent option.

`--header NAME=VALUE` (repeatable) sends a request header. When discovery lists the verb, only the names its `httpVerb.requestHeaders` declares are accepted (any letter case); another name is refused with exit 2, naming the declared list, and nothing is sent. `--get` and `--post` do not change that. For a verb discovery does not list, the header is sent as given. `Authorization`, `Proxy-Authorization` and `Cookie` are refused locally (exit 2): the command sends its own token. So are the framing fields `Content-Length`, `Transfer-Encoding`, `Host`, `Connection`, `TE`, `Upgrade`, `Expect` and `Trailer`, and a name given twice, since each field goes out once. `--header content-type=...` replaces the type the input implies; `--header accept` or `--header idempotency-key` together with `--accept` or `--idempotency-key` is exit 2 naming both.

A `201`, or a `302` from a function or a `303` from an action whose discovery entry has `httpVerb` with `redirects` other than `none`, carrying a `Location`, is a success (exit 0): the `Location` goes to stderr as `Location: ...`, and `--json` adds a `location` member. The command never follows it. A `302` or `303` without a `Location`, or from any other verb, is still exit 1. The entry is read after the answer arrives, so `--get`, `--post` and `--header` change nothing about the outcome.

The CLI attributes an error to the verb only if discovery lists `httpVerb`,
the status is 400, 403, 404, 409, 410, 415 or 422, and `httpVerb.produces`
includes the response media type.

In that case stderr reads `the verb answered NNN: <body>`. The client limits
the body to 1024 characters and marks longer responses `(truncated)`. With
`--json`, the error’s `message` contains the same text and the `problem`
member is absent. Other failures, such as a proxy’s `502` or the host’s
`401`, keep the `HTTP NNN` text.

A verb that trapped or raised an error it did not catch prints its `restact_code` and fixed `detail`, and, when the host sends [`restact_failure`](reference/errors.md#a-failed-verbs-runtime-message) to your token, a second line with the verb, line, column and message:

```text
restact: script-error (HTTP 422): a script raised an error that it did not handle
  js:boom:1:49: Error: nope: x
```

With `--json` the member is in the error's `problem`. `restact mcp` passes it on in the tool error's structured content and text.

When the server answers a `get` or `list` accessor deploy with a `Restact-Warning` header (its `execute` policy is narrower than the read it fronts, which does not make it a read boundary), the command prints a `warning:` line on stderr; stdout and the exit status are unchanged. With `--json`, the document gains a `warnings` array of `{"code": "accessor-read-boundary", "verb": "get"|"list", "target": "object"|"instance"}`. The redeploy warning (see `deploy`) is a second kind of object in the same array, where `verb` is the route and not an accessor name; tell them apart by `code`. Only members the client knows are kept, rebuilt from fixed text. `restact put` prints the same line for a verb policy write, such as `restact put 'notes/{id}:get/policy'`. It also prints one, `{"code": "property-overlap"}` with `--json`, when a write such as `restact put 'notes/{id}:get/props'` declares a property that another verb's rule covers for some of the same objects. See [HTTP API](http-api.md#deploy-a-verb).

When stdout is piped or redirected, the response body goes out byte for byte, with no newline added. On a terminal, control characters are replaced, a newline is added if the body lacks one, and a binary body is refused unless you give `-o`.

### Objects

```sh
echo '{"text":"call Sam"}' > data.json
restact put notes/x data.json
restact get notes/x
restact ls objects --prefix notes/ --limit 20
restact rm notes/x --yes
```

An operator of the reference server (`RESTACT_ADMIN_REOWN`) is refused when a `put` or `rm` would run an accessor verb that somebody else owns or wrote. `--run-accessor` runs it and `--skip-accessor` acts on the stored object without it ([HTTP API](http-api.md#an-operators-object-write-and-accessor-verbs)). The two cannot be combined, and both apply to object paths only, not to a verb or a verb property.

`put` takes its type from `--content-type`; without it, a `.json` file is `application/json` and anything else is `application/octet-stream`. `rm` asks for confirmation on a terminal and needs `--yes` everywhere else. When the server refuses to delete an object because of verbs that run as their owner or have the invoker grant, `rm` lists them; remove each with `restact rm ROUTE:VERB`, then the object. It is refused the same way, with objects stored below, for a verb with a data property that is `shared` or not readable by `public`: declare that property open first ([HTTP API](http-api.md#keeping-a-closed-data-property)). `restact rm ROUTE:VERB` is refused too while the verb has such a property and objects it may cover are stored. `ls objects` needs the server to advertise `object-listing`, `--prefix` also needs `object-listing-prefix`, and `--filter` needs `object-query`; otherwise the command exits 3.

## Choosing the server

The server’s base URL can include a path prefix. The first setting in this
list that applies determines where the client sends the request.

1. `--url`
2. `--context`
3. `RESTACT_URL`
4. `RESTACT_CONTEXT`
5. the config file's `current-context`
6. `http://127.0.0.1:8080`, which gets no environment token (`RESTACT_TOKEN`, `RESTACT_MCP_BEARER`); `restact mcp` with `RESTACT_MCP_LISTEN` refuses to start on it

A **context** is a name for a URL, with an optional stored token:

```sh
restact context add prod --url https://restact.example.com --use
echo "$TOKEN" | restact context add prod --url https://restact.example.com --token-stdin
restact --context prod ls verbs
```

Contexts live in `config.toml`, at `$RESTACT_CONFIG` if that is set, else `$XDG_CONFIG_HOME/restact/config.toml`, else `~/.config/restact/config.toml` (on macOS too). The tokens live in `credentials.toml` in the same directory, created with mode 0600. The directory is created 0700. There is no config file inside a project directory, so a cloned repository cannot point the CLI at another server.

`config.toml` may be a symlink, as dotfile managers make it. A command that saves it keeps the link and writes the file at its end. The save is refused (exit 2) when that file is missing, is not a regular file, belongs to another user, is no longer the file the command read or sits in a directory you cannot write; edit the file in your dotfiles instead. `credentials.toml` is never written through a link.

A command that changes `config.toml` or `credentials.toml` holds a lock on `config.lock`, beside `config.toml` (beside the link, for a symlink). It exits 2 when it cannot create or open that file, or when the lock stays held for 15 seconds. A command that uses a stored token exits 2 when its context changes while the command is starting; run it again.

`context add` with a URL whose scheme, host or port differs from the context's removes the token or grant stored for that name; with `--token-stdin`, the new token is stored in its place. A new context does not take over a token or grant left under its name. If the new token cannot be stored, the context has the new URL and no token: the command exits 2 and says to run it again with `--token-stdin`.

The config is TOML:

```toml
current-context = "prod"

[contexts.prod]
url = "https://restact.example.com"

[contexts.lab]
url = "http://10.0.0.5:8080"
allow-plaintext = true
```

## Tokens

A token comes from `RESTACT_TOKEN` first, then from the stored token of the selected context. A grant context is a third source: the context holds a grant secret instead of a token, and `restact` exchanges it for its own access token when a command needs one. There is no `--token` flag, because command-line arguments are visible to every local user.

- An environment token goes only to a server someone chose. When nothing names one (no `--url`, `--context`, `RESTACT_URL`, `RESTACT_CONTEXT` or current context), the built-in `http://127.0.0.1:8080` gets no `RESTACT_TOKEN`: another local process may be listening there. The command runs without a token and prints one line on stderr naming `RESTACT_TOKEN` and saying to set `RESTACT_URL`. Writing `--url http://127.0.0.1:8080` or `RESTACT_URL=http://127.0.0.1:8080` is a chosen server and gets the token.
- A stored token goes only to its own context's URL. With `--url` or `RESTACT_URL`, only `RESTACT_TOKEN` is used, so `restact --url https://other.example get x` cannot leak the current context's token.
- The CLI refuses to send a token over plain `http://` to a host that is not loopback (`localhost`, `127.0.0.0/8`, `[::1]`). The refusal is exit 2. A context sets `allow-plaintext = true` (or `context add --allow-plaintext`) to accept the risk for that server.
- `credentials.toml` is refused (exit 2) when other users can read or change it, when another user owns it, or when it is a symlink.
- When a token would be sent to a URL that came from the config file, the config file must belong to you or to root and must not be writable by group or others. Otherwise whoever can edit it could redirect your token. The refusal is exit 2 and names the `chmod` to run.
- Redirects are not followed, and a `3xx` exits 1. The message names the target without userinfo, query or fragment, resolved against the URL that answered, and only when it is an `http` or `https` URL. A redirect that an HTTP verb is allowed to answer is printed as sent.
- A token is never printed. `context show` says `token: stored`, and `-v` leaves out the `Authorization` header.
- On a grant context the access token lasts at most 15 minutes and lives only in the running process. Each exchange returns a new grant secret and retires the old one, and `restact` saves the new one before it uses the token. A lock keeps parallel commands from exchanging the same secret, because presenting a retired secret revokes the grant. A `401` on an ordinary call triggers one new exchange and one retry.
- Once the grant has expired or been revoked, the context is marked ended and every command on it exits 4 with `the grant for context AGENT has ended; run `restact grant create AGENT` again`, without contacting the server.
- `RESTACT_TOKEN` set while a grant context is selected is refused (exit 2, and for `restact mcp` also `RESTACT_MCP_BEARER`), so a leftover variable cannot swap the grant for your full authority. Unset it or pick another context.
- On Linux and other Unix systems the grant secret is a file in `~/.config/restact/grants/` (mode 0600, directory 0700), next to `config.toml`. A file the agent's shell can read can be used by the agent, so `grant create` says so on stderr. On macOS the secret is a generic password in your login Keychain (service `restact`, account the grant id), and `grants/AGENT.toml` holds no secret, so `grant create` prints no file warning. A locked or missing login Keychain, as in an ssh session, makes `grant create` and every command on the context exit 2 and say so. `grant rm` and `context rm` delete the Keychain item. The `restact` binary is unsigned, so macOS asks you to allow it again after each rebuild or upgrade. In a desktop session a command waits on that dialog until someone answers; over ssh, or when no one can answer, it exits 2. With a `HOME` that has no login Keychain (a sandbox or a container), macOS may show a "keychain cannot be found" dialog, and the command exits 2 once it is dismissed.
- A context that has a grant file and a token in `credentials.toml` is refused (exit 2) when it is used, because the token would let an agent bypass the grant. Remove the token, or run `restact context rm`.
- **The limit.** A grant narrows an agent only if the agent cannot read your own token. That token is in `credentials.toml` in the same directory, or in the agent's environment. Keep it out of reach: pipe it with `--token-stdin` (from a password manager, for example) instead of storing it, and run the agent's shell so it cannot read `~/.config/restact`. An agent that reads `credentials.toml` has your full authority, grant or not.

To make an HS256 token for a server you operate, use `restactd token mint` (see [Authentication](guides/authentication.md)). Pipe it into the context:

```sh
restactd token mint --sub alice --ttl 1h | restact context add local --url http://127.0.0.1:8080 --token-stdin
```

## The server's identity-key command

`restactd identity-key create [--replace]` is a `restactd` command, not a `restact` one: it makes the store's pairwise-identity key offline and never prints it. Exit codes: `0` created or replaced, `1` a key id is recorded but the key is gone (or an interrupted restore), `2` usage or no store, `3` a key is already present, `6` a server holds the data directory. `restactd identity-key mode <pairwise|real>` records the identity mode the store's data is read under, offline; exit codes: `0` switched, `1` pairwise with no key (run `create` first), `2` usage or no store, `3` already in that mode, `6` a server holds the data directory. Every identifier verbs read changes. See [The identity key](operate/storage.md#the-identity-key).

## Exit codes

| Code | Meaning |
|---|---|
| 0 | Success. |
| 1 | The server refused or failed the request (4xx or 5xx not listed below), or a 3xx was not followed. A verb that answers with an error also exits 1. |
| 2 | Usage or local configuration error: a bad flag, a bad config file, an unsafe credentials or grant file, a refused plaintext token, a missing `--yes`, a `grant` command, `RESTACT_TOKEN` on a grant context (`RESTACT_MCP_BEARER` too, for `restact mcp`), a stored token beside a grant file. |
| 3 | The server does not support what you asked: a required feature is not advertised, a `501`, or a `404`/`405` where absence is not proof (deploy, verb properties), or a source language the server does not accept. |
| 4 | Authentication or authorization: `401` or `403`, or a grant context whose grant has ended. |
| 5 | Transport: connect, TLS, timeout, a response over `--max-bytes`, or an unreadable response (a grant reply whose id cannot go in a route counts as one). A request body over `--max-bytes` (`put`, `deploy --lib`, stdin) is a usage error, exit 2. |
| 130 | Interrupted. |

The server's problem document is printed on stderr, or inside the `--json` error object.

## Environment variables

The client reads these. The server's own `RESTACT_*` variables are in [Configuration](configuration.md); the two sets share no name.

| Variable | Meaning |
|---|---|
| `RESTACT_URL` | Server base URL, which may carry a path (`https://h.example/restact`). Below `--url` and `--context` in precedence. A target set this way gets no stored token. |
| `RESTACT_TOKEN` | Bearer token. Beats the stored token. Not sent to the built-in default `http://127.0.0.1:8080`; set `RESTACT_URL` to send it. Refused (exit 2) when the selected context is a grant context. |
| `RESTACT_CONTEXT` | Context name, below `--url`, `--context` and `RESTACT_URL`. |
| `RESTACT_CONFIG` | Path of `config.toml`. `credentials.toml` and the `grants/` directory sit next to it. |
| `RESTACT_MCP_*` | The bridge's settings, listed in the [bridge README](../cli/docs/mcp/README.md#configuration). |

`restactd` reads none of these. The one similar name `restactd` reads is `RESTACT_MCP` (exactly that name), which switches on the server's own MCP facet and is documented in [Configuration](configuration.md). `restactd checkpoint` takes its bearer from `--token-stdin`, never from `RESTACT_TOKEN`.

## restact mcp

`restact mcp` turns a REST:ACT server's verbs into MCP tools. It uses stdio by default and Streamable HTTP when you set `RESTACT_MCP_LISTEN`.

- **Choose a server.** The bridge uses the [CLI's server selection](#choosing-the-server), including `--url` and `--context`. With no server selected, stdio uses `http://127.0.0.1:8080` anonymously. Setting `RESTACT_MCP_HOST_URL` or `RESTACT_MCP_HOSTS` bypasses context and CLI credentials.
- **Use a token.** On stdio with a server selected through the CLI, `RESTACT_MCP_BEARER` takes precedence over `RESTACT_TOKEN`, then the context's stored token. For multiple hosts, set `RESTACT_MCP_BEARER_<NAME>` per host. With two or more hosts, using a global token for any host without its own requires `RESTACT_MCP_SHARED_BEARER=1`.
- **Use a grant.** A grant context rejects `RESTACT_MCP_BEARER`, `RESTACT_TOKEN` and a stored token under its name with exit 2. Over stdio the bridge exchanges the grant on demand and renews the token before expiry. The token lasts up to 15 minutes and cannot outlive the grant. Concurrent calls share one exchange. When the grant ends the bridge stays up and each tool call reports how to run `restact grant create AGENT`.
- **Share a listener.** Choose a server explicitly. A context supplies only the URL, and the bridge reports an unused grant on stderr. It ignores `RESTACT_TOKEN`. A client's bearer wins for a request to one host. Listings across multiple hosts use each host's configured credentials. Even on loopback, other local users can reach the listener. A file root (`RESTACT_MCP_FILE_ROOT`) or any fallback bearer, including a per-host token, requires `RESTACT_MCP_ALLOW_SHARED_LISTENER=1`. Listening off loopback separately requires `RESTACT_MCP_ALLOW_NONLOOPBACK=1` or `true`.

A bad target URL, listen address, number, switch or local OpenAPI file exits 2 with nothing on stdout and a message that never repeats a credential. The bridge does not check `RESTACT_MCP_FILE_ROOT` at startup.

`RESTACT_MCP_SHARED_BEARER`, `RESTACT_MCP_ALLOW_SHARED_LISTENER`, `RESTACT_MCP_ALLOW_PLAINTEXT`, `RESTACT_MCP_ALLOW_DEPLOY`, `RESTACT_MCP_ALLOW_DATA_WRITES`, `RESTACT_MCP_ALLOW_VERB_ADMIN` and `RESTACT_MCP_ALLOW_REGISTRATIONS` accept `1`, `true`, `on` or `yes` and `0`, `false`, `off` or `no`, case-insensitively. Leave `RESTACT_MCP_ALLOW_NONLOOPBACK` unset to keep the loopback restriction. It accepts only `1` or `true` (any case).

`RESTACT_MCP_ALLOW_PLAINTEXT` permits sending tokens to non-loopback HTTP URLs selected by the bridge host settings. Contexts use their own `allow-plaintext` option. Neither covers `--url` or `RESTACT_URL`. For stateful actions whose ownership cannot be established as the caller's, `RESTACT_MCP_FOREIGN_ACTIONS` takes `refuse`, `read-only` (default) or `allow`. See the [bridge configuration reference](../cli/docs/mcp/README.md#configuration) for all settings.

Each log and warning line the bridge writes to stderr starts with `restact mcp:`. A bridge refusal prints `restact mcp: <reason>` and exits with the CLI's usual code, like every other command. The bridge ignores the global `--json`, `--timeout` and `--max-bytes`: stdout is the MCP wire, and `RESTACT_MCP_REQUEST_TIMEOUT_SECS` sets the request timeout.

The MCP server still reports its name as `restact-mcp`, and the `restact-mcp:` resource URIs keep that prefix.

## Related

- [HTTP API](http-api.md) for the requests `restact` sends.
- [Quickstart](start/quickstart.md) for the commands in use.
