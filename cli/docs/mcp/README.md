# restact mcp

`restact mcp` connects an AI agent to a REST:ACT server through the Model Context
Protocol (MCP). The bridge reads the server's discovery document and turns verbs
into tools. It works with restactd and other REST:ACT implementations.

By default the bridge also offers tools to write object data and deploy verbs.
An agent can write a verb, deploy it and call it in the same session if the
server allows it. The server checks each request against the caller's permissions.
It runs deployed code in the same sandbox with the same capability grants,
resource limits and policies as any other verb.

For a single local client, start with the default standard input and output
transport. An HTTP listener is reachable by other local processes, even on
loopback. They can use a configured fallback token or file root, so the bridge
requires explicit approval to share either. See [Transport](#transport).

If you only need to read data and invoke verbs, restactd has a built-in MCP
endpoint (`RESTACT_MCP=1`) with four tools and no deployment support.
[Use restactd from AI agents](../../../docs/guides/ai-agents.md) compares the
two options and shows how to connect Claude Code to each.

## Install

The `restact` client includes the `mcp` subcommand. Download the
`restact-vVERSION-TARGET.tar.gz` archive for your platform (see
[Install](../../../docs/start/install.md)) or build the client from a checkout.

```sh
cargo build -p restact        # writes target/debug/restact
```

On Claude Code, the `restact-client` plugin registers the bridge for you as an MCP server named
`restact`; its [README](../../../plugins/restact-client/README.md) explains how it finds a binary.

## Run it

A local MCP client normally starts the bridge and talks to it over standard
input and output. Choose the server with a `restact` context, `--url` or the
environment variables below. If you run this command in a terminal, the bridge
waits for MCP messages.

```sh
RESTACT_MCP_HOST_URL=https://api.example.com \
RESTACT_MCP_BEARER="$TOKEN" \
restact mcp
```

To register the bridge manually in Claude Code, add this entry to the project's
`.mcp.json`. Use the path to your client binary and keep real tokens out of version control.

```json
{
  "mcpServers": {
    "restact": {
      "command": "/path/to/restact",
      "args": ["mcp"],
      "env": {
        "RESTACT_MCP_HOST_URL": "http://127.0.0.1:8080",
        "RESTACT_MCP_BEARER": "<token>"
      }
    }
  }
}
```

To serve several clients over the network instead, set `RESTACT_MCP_LISTEN` (see
[Transport](#transport)). A client can then send its own `Authorization` header and act as itself. A listener is reachable
by every user and process on the machine, loopback included.

## What the agent gets

**One tool per verb.** Discovery lists verbs the caller can read or invoke, so
two callers can see different tools. The bridge calls a function with
`GET /act/<object>:<verb>` and an action with `POST`. It marks functions read-only
because the server refuses writes from functions. Signed webhooks and secret
values have additional restrictions below.

The bridge takes input and output schemas from the verb's deployment, then
looks in the server's OpenAPI document for the route. Without either source,
the tool accepts any object and has no output schema.

A problem response becomes a tool error with the server's problem JSON.
The bridge rejects URLs longer than 65,534 bytes, including the server address,
before sending the request. A tool reports `request too long` and names the
largest query field. A resource request returns a protocol error with the
same message.

An HTTP-shaped verb (discovery lists `httpVerb`) answers a status, `Location` and body, so its tool's
`outputSchema` is the envelope `{status, location?, body?}`, the verb's declared output schema types `body`,
and `structuredContent` is that envelope. A cross-origin `Location` is marked "(cross-origin; not followed)".
`call_function` and `call_action` on such a route return the envelope too.
The verb's own `400`, `403`, `404`, `409`, `410`, `415` or `422` in one of its declared types is a tool
error carrying the envelope; any other failure is the problem as for a plain verb. `deploy_verb` takes
`http`, `request_headers`, `request_query`, `http_produces` and `redirects` for such a verb.

A verb that declares query parameters (discovery's `httpVerb.requestQuery`, feature `verb-http-query`) gets a reserved
`__query` argument on its tool: an object keyed by the declared names, each a string or an array of strings for a repeated
parameter, with no other key (a `*` adds nothing, since the verb cannot read the extra names). A verb that declares none has
no `__query`, and a plain verb's tool never does. `__query` is the bridge's only where the tool offers it; a verb whose own
input schema names `__query` and whose tool offers none gets it as its own input, in the body (listed with a warning). On
every other tool `__query` is checked against the verb's declaration: refused unless the verb lists the name or `*` (a `*`-only
verb's tool offers no `__query` but takes one and sends it in the URL).
`call_function` and `call_action` take the same object as `query`, checked against discovery when it lists the route. Both `__query` and `query` refuse locally, with
nothing sent, `access_token`, a name that starts with `_`, `input` and a name the verb did not declare (unless it
lists `*`); the host refuses them `400` too ([HTTP API](../../../docs/http-api.md#query-parameters-on-a-verb-call)). `deploy_verb`'s
`request_query` is offered only when the host advertises `verb-http-query` and needs `http`.

**Signed webhooks.** When discovery lists `httpVerb.verify`, the verb accepts only
signed deliveries. The bridge omits its tool, and `call_function` and `call_action`
refuse it. Both `get_verb` and the deploy result show `reachable: "signed deliveries only"`
and omit the `call_function` or `call_action` recipe.

For webhooks, `deploy_verb` takes `verify` (a scheme or `none`) and `verify_secret`
(the secret's name). If the server lacks `webhook-verification`, the error names
that feature. Choosing a scheme on creation also sets `exec=public` and `llm=deny`
as the host requires. The sender calls anonymously and the signature authenticates
the delivery. Only this creation step can set `execute` without verb admin.
Redeploying never does so. See DESIGN.md D33.

**Secrets.** No tool reads, writes or lists a [secret](../../../docs/http-api.md#secrets), so its value stays out of
the model's context. Set one yourself with `PUT /secrets/<name>`, with the value on stdin. The same request says which
connectors and webhook receivers may use it. An agent can then name the secret in a connector or in `verify_secret`.

**Built-in tools.** The last column lists the settings and server features each tool needs.

| Tool | What it does | Needs |
|---|---|---|
| `call_function`, `call_action` | Call any verb by its route, including one deployed after the client listed its tools: `call_function` a function (read-only), `call_action` an action (takes `idempotency_key`). Both take `query` for a verb that declares parameters. A route of the other kind is refused, naming the other tool. | |
| `list_objects`, `get_object` | List and read object data (`GET /act`, `GET /act/<path>`). `get_object` returns the `ETag` in `_meta.etag`; it also covers the object's `$owner` and `$policy`. | |
| `put_object`, `delete_object` | Write and delete object data. Both take `if_match` and `idempotency_key`; the server honours `idempotency_key` only when an accessor verb serves the write. `put_object` also takes `if_none_match: "*"` to create only. Under strict object binding the server refuses to delete an object while it has a verb that runs as its owner or has the invoker grant, or, with objects stored below it, a verb with a data property that is `shared` or not readable by `public`; `restact_blocking_verbs` lists them. `set_verb_props` declares such a property open, with `if_match` set to the tag of the current list (it needs `RESTACT_MCP_ALLOW_VERB_ADMIN`), and `delete_verb` removes a verb. The object's other verbs are deleted with it, except with deploys off (see [Tools and limits](#tools-and-limits)). | `RESTACT_MCP_ALLOW_DATA_WRITES` (on by default) |
| `deploy_verb`, `delete_verb` | Create or redeploy a verb from source in a language the server accepts (JavaScript by default), and delete one. `requires` (an array of feature tokens) declares the features the verb needs: an unadvertised token answers `501`, `[]` clears the list, and an options redeploy that omits it carries the verb's current list over. `if_match` replaces a verb only while a tag matches: `get_verb`'s `etags.code` for a source-only redeploy, `etags.deployment` for one that names an option (not with `exec`; set that in a second call). On a server that advertises `verb-conditional-deployment`, an options redeploy without `if_match` and without `exec` sends the tag of the declarations it read, so a deploy made in between answers `412` and is kept. A deploy whose request target would pass 65,534 bytes (the host address counts) is refused before it is sent, as a tool error that names the largest field, usually `input_schema` or `output_schema`. | `RESTACT_MCP_ALLOW_DEPLOY` (on by default) |
| `get_verb`, `verb_history` | A verb's `meta` members (`route`, `verb`, `owner`, `grants`, `limits`, `sourceMediaType`, `boundVia`, `paused`), its policy and its declared data properties as `props` (read only with `data-properties`; `propsUnreadable` names the HTTP status when they cannot be read) and, with `source: true`, its source; its deploy history. | |
| `rollback_verb` | Rolls a verb back to an earlier version. | `RESTACT_MCP_ALLOW_DEPLOY` |
| `set_verb_policy`, `set_verb_props` | Change a verb's policy or properties. | `RESTACT_MCP_ALLOW_VERB_ADMIN` (off by default) |
| `get_policy` | An object's policy; its response has no ETag. To edit a policy without a race: `get_object` and keep `_meta.etag`, `get_policy`, then `put_object` the new `$policy` with `if_match` set to that tag, and on a `412` start again (ADR-0148). Always listed; the bridge refuses it, sending nothing, when the server does not advertise `object-policy-read`. | |
| `get_provenance` | Who created and last changed an object, and when. | `object-provenance` |
| `get_access` | The caller's own `read`, `write`, `delete` and `manage` decisions for an object (`?meta=access`); advisory. | `object-access-read` |
| `get_verb_access` | Which definition a verb path runs (`route`, `kind`, `runsAs`, `invoker`) and whether the caller may `read` and `execute` it (`GET …/access`). `execute: true` is no promise that a call succeeds; a webhook-signed verb also needs a valid signature. | `verb-access-read` |
| `put_blob`, `get_blob` | Upload a file as an object's binary value, or save one to a file. | `RESTACT_MCP_FILE_ROOT`, and `binary-values`; `put_blob` and `get_blob`'s `overwrite` also need `RESTACT_MCP_ALLOW_DATA_WRITES` |
| `create_schedule`, `create_subscription`, `delete_registration` | Run a verb on a schedule or on an event, and remove either. | `RESTACT_MCP_ALLOW_REGISTRATIONS` (off by default), and `schedules` or `verb-subscriptions` |
| `list_registrations`, `get_operation` | List schedules and subscriptions; read an async operation. | `schedules` or `verb-subscriptions`; `get_operation` needs `async-operations` |
| `host_features` | The features the server advertises. | |

In a `get_verb` answer, a `meta` member already named `policy` or `props` is kept, and the bridge's read lands under `policyFacet` or `propsFacet`. The `props` read is made only when the server advertises `data-properties`. The other members the bridge adds (`reachable`, `policyUnreadable`, `propsUnreadable`, `source`, `etags`) replace a `meta` member of the same name.

After a successful deploy, rollback or delete, the bridge sends `notifications/tools/list_changed`
so the new tool appears in the agent's list. Some clients read the tool list once at connect and
never refresh it; `call_function` or `call_action` reaches a new verb in that case.

**Resources.** Each object the caller can read is an MCP resource whose URI is the object's URL,
and a `restact-object` resource template gives the URL shape. The bridge also serves
`restact-mcp:guide/authoring`, a short guide to writing a verb (the `invoke(input)` entry point, the
`obj.*` API and the verb-name rules), and `restact-mcp:spec/openapi`, the server's OpenAPI document
when it has one (`restact-mcp:spec/openapi/<name>` for each server under `RESTACT_MCP_HOSTS`).

**Instructions.** The bridge's `initialize` response tells the agent to read the OpenAPI resource
first, then use the data tools, then call verbs, and only then, if deploy is allowed, write a verb
after reading the authoring guide.

## Configuration

The bridge reads only `RESTACT_MCP_*` variables, plus the `restact` client's own `--url`,
`--context`, `RESTACT_URL`, `RESTACT_CONTEXT` and `RESTACT_TOKEN`
([`docs/cli.md`](../../../docs/cli.md)). It checks them all before it serves anything: a bad value
exits 2 with nothing on stdout and a message that names the variable and never repeats a
credential.

The boolean switches `RESTACT_MCP_ALLOW_PLAINTEXT`, `RESTACT_MCP_ALLOW_DEPLOY`,
`RESTACT_MCP_ALLOW_DATA_WRITES`, `RESTACT_MCP_ALLOW_VERB_ADMIN`, `RESTACT_MCP_ALLOW_REGISTRATIONS`,
`RESTACT_MCP_ALLOW_SHARED_LISTENER` and `RESTACT_MCP_SHARED_BEARER` accept `1`, `true`, `on` or
`yes` to turn on and `0`, `false`, `off` or `no` to turn off, case-insensitively.
Unset keeps the default. An empty value is an error. `RESTACT_MCP_ALLOW_NONLOOPBACK`
accepts only `1` or `true` (any case) or must be left unset.

### Server

- `RESTACT_MCP_HOST_URL` selects one server by base URL, which may carry a path prefix.
  This setting and `RESTACT_MCP_HOSTS` bypass CLI credentials and conflict with `--context`
  and `--url`. Without either bridge setting, the bridge uses the
  [CLI's server selection](../../../docs/cli.md#choosing-the-server).
  With no server chosen, stdio uses `http://127.0.0.1:8080` anonymously.
- `RESTACT_MCP_HOSTS`: several servers at once, as `alpha=http://a:8080,beta=http://b:8080`. It
  replaces `RESTACT_MCP_HOST_URL`. Each name matches `^[a-zA-Z0-9_-]{1,32}$`, may not contain `--` or end in `-` (tool names are
  `<name>--<tool>`), and a duplicate or malformed entry exits 2. With any named entry, even one, every verb tool is named
  `<name>--<encoded-route>` (for example `alpha--demo__greet`), resource names get a `<name>:` prefix
  (their URIs stay the object's real URL), and the built-in tools take an optional `host` argument
  that defaults to the first entry.
- `RESTACT_MCP_ALLOW_PLAINTEXT`: by default the bridge refuses to send a token to a non-loopback
  `http://` URL. That covers `RESTACT_MCP_BEARER` and, under `RESTACT_MCP_LISTEN`, every client's own
  header. Turn this on to allow it for the URLs named by `RESTACT_MCP_HOST_URL` and `RESTACT_MCP_HOSTS`.
  A context follows its own `allow-plaintext` setting, and `RESTACT_URL` and `--url` are never covered. Every URL must still be `http` or `https` with a host and no
  credentials, query or fragment.
- `RESTACT_MCP_PAGE_SIZE`: sent as `pageSize` on the listing behind `resources/list`. Unset leaves
  the server's default. With `RESTACT_MCP_HOSTS` set, `resources/list` fetches each server's full
  listing and is not paginated, because one MCP cursor cannot carry several servers' cursors.

### Authentication

- `RESTACT_MCP_BEARER` supplies a token for the selected server. Over stdio with a CLI-selected
  server, the bridge otherwise uses `RESTACT_TOKEN`, then the selected context's stored token,
  then anonymous access. Grant contexts have separate rules below. On an HTTP listener this
  fallback token requires `RESTACT_MCP_ALLOW_SHARED_LISTENER`.
- `RESTACT_MCP_BEARER_<NAME>`: the token for one `RESTACT_MCP_HOSTS` entry, with the name
  uppercased (`RESTACT_MCP_BEARER_ALPHA` for `alpha`).
- `RESTACT_MCP_SHARED_BEARER`: with two or more `RESTACT_MCP_HOSTS`, set `1` to let
  `RESTACT_MCP_BEARER` also serve every host that has no `RESTACT_MCP_BEARER_<NAME>`. Without it, that
  combination refuses to start, over stdio and under `RESTACT_MCP_LISTEN` alike, and the error names
  each host lacking its own token. A listener sharing a token across hosts needs both
  `RESTACT_MCP_SHARED_BEARER` and `RESTACT_MCP_ALLOW_SHARED_LISTENER`.
- Over HTTP (`RESTACT_MCP_LISTEN`), a request's own `Authorization: Bearer` header wins for a call
  that addresses one host. With several hosts, calls that fan out to all of them (`tools/list`,
  `resources/list`, `resources/templates/list`, the guide) use each host's configured bearer
  (per-host, shared or none). The bridge cannot tell which host issued a client's token,
  so a call addressed to host B sends the header to B.
  A listed tool can be unknown to the client's own token at call time. Such a client calls
  the route through `call_function` or `call_action` instead.

A grant context (`restact grant create AGENT`, then `restact --context AGENT mcp`) is a stdio-only
credential. The bridge exchanges the grant for a token the first time a call needs one and again
shortly before the token expires. Each token lasts up to 15 minutes and cannot outlive the grant.
Concurrent calls share one exchange, and the token stays in
memory. `RESTACT_MCP_BEARER` or `RESTACT_TOKEN` set beside a grant context exits 2, so a leftover
variable cannot replace the grant. A stored token under the same context name exits 2 too. Once the
grant has expired or been revoked, every tool call is a tool error that names
`restact grant create AGENT`, and the bridge stays up. On macOS, where the grant
secret is in the login Keychain, a locked or unavailable Keychain is a tool error on a tool call and an
internal error on `tools/list` and `resources/*`; the bridge stays up there too. Under
`RESTACT_MCP_LISTEN` the context supplies the URL only and a stderr line says the grant is not
used. `RESTACT_MCP_HOSTS` and `RESTACT_MCP_HOST_URL` read no contexts, so no grant applies. See
[Tokens](../../../docs/cli.md#tokens).

A session ID never acts as a credential. A request without its own bearer uses the configured
fallback, even if an earlier request in the same session supplied a token.

At startup the bridge writes one line per host on stderr, `restact mcp: host '<name>' token source:
own`, `shared` or `none (anonymous)`. It never prints a token.

Neither `RESTACT_MCP_BEARER` nor `RESTACT_TOKEN` is sent to the default `http://127.0.0.1:8080`
when no server was chosen. The bridge runs anonymously and prints one line on stderr naming the
variable it held back. Set `RESTACT_URL` to select the server explicitly with CLI credentials.
For `RESTACT_MCP_HOST_URL`, supply a bridge token.

### Transport

- `RESTACT_MCP_LISTEN`: unset serves stdio. Set to a `host:port`, such as `127.0.0.1:8787`, to serve
  MCP's Streamable HTTP transport at `http://<host:port>/mcp`.
  - A non-loopback address would make a configured `RESTACT_MCP_BEARER` the identity of anyone who
    can reach the port, so the bridge refuses to start unless `RESTACT_MCP_ALLOW_NONLOOPBACK` is `1`
    or `true`. With it, the bridge starts and prints one warning on stderr. Loopback means an
    address in 127.0.0.0/8 or `::1`; `::ffff:127.0.0.1` is not loopback, and hostnames are refused.
  - A listener, loopback included, is reachable by every local user and process. A request with no
    `Authorization` header of its own falls back to the bridge's token, and `put_blob` and
    `get_blob` act as the bridge's user under `RESTACT_MCP_FILE_ROOT`. So `RESTACT_MCP_LISTEN` with
    `RESTACT_MCP_FILE_ROOT`, or with a fallback token (`RESTACT_MCP_BEARER`, a
    `RESTACT_MCP_BEARER_<NAME>`), refuses to start, naming the variables,
    unless `RESTACT_MCP_ALLOW_SHARED_LISTENER` is `1`, `true`, `on` or `yes`. It takes the same
    values as the other switches, and any other value, an empty one included, exits 2. It is
    separate from `RESTACT_MCP_ALLOW_NONLOOPBACK`, which a non-loopback address still needs. A
    listener with neither part needs nothing: each client sends its own token. Stdio is unchanged.
  - A `restact` context supplies the URL only. Neither its stored token, its grant nor `RESTACT_TOKEN` becomes
    the default identity; only `RESTACT_MCP_BEARER` does.
  - The bridge needs a chosen server here (`RESTACT_URL`, `RESTACT_MCP_HOST_URL`, `--url` or a
    context), since otherwise each client's header would go to the unchosen default.

- `RESTACT_MCP_ALLOW_SHARED_LISTENER`: acknowledges that a listening bridge shares its fallback
  token and its file root with every local user and process. Unset (or `0`/`false`/`off`/`no`)
  keeps the refusal described above.

### Tools and limits

- `RESTACT_MCP_ALLOW_DEPLOY`: off hides `deploy_verb`, `delete_verb` and `rollback_verb`.
  This setting defaults to on. Turning it off still allows data writes and action calls
  subject to the separate controls below.
- `RESTACT_MCP_ALLOW_DATA_WRITES`: off hides `put_object` and `delete_object` (and so `put_blob`), and refuses `get_blob`'s `overwrite: true` (`invalid_params`; `get_blob` to a new file still works).
  The read tools are not affected. On by default, and independent of `RESTACT_MCP_ALLOW_DEPLOY`.
  With deploys off, `delete_object` removes no verb. It reads discovery first and, on a server that advertises
  `delete-refuse-cascade`, sends `_cascade=refuse`, so under strict object binding the server refuses to delete an object while any verb is
  stored on it (under `implicit` the object goes and its verbs stay). Without the token it sends a plain `DELETE` to a server with `implicit` object binding (or one that
  names no mode), which removes no verb, and sends nothing to any other. It also sends nothing when discovery cannot
  be read.
- `RESTACT_MCP_ALLOW_VERB_ADMIN`: on lists `set_verb_policy` and `set_verb_props`, and adds
  `runs_as`, `invoker` and `exec` to `deploy_verb` and allows `verify: "none"` there (refused at call time
  while off). Off by default.
- `RESTACT_MCP_ALLOW_REGISTRATIONS`: on lists `create_schedule`, `create_subscription` and
  `delete_registration` when the server advertises the feature. Off by default.
- `RESTACT_MCP_FOREIGN_ACTIONS`: `refuse`, `read-only` or `allow` (default `read-only`; any other value exits 2). It decides what the
  bridge does with a stateful action that is not provably the caller's own: another principal's, or one that composes (ADR-0190).
  `allow` runs it as the caller. `read-only` runs it with `Restact-Write-Scope: none`, so it can read but not write, and refuses it
  where the host does not advertise `invocation-write-scope`. `refuse` refuses it. Ownership comes from the host's
  `ownedByCaller` marker (`verb-owned-by-caller`); a host that sends none makes every stateful action foreign, so set `allow` for
  such a host. Functions, inert actions and anonymous calls are never gated.
- `RESTACT_MCP_WRITE_SCOPE`: unset by default. Either `none` or a list of 1 to 16 object paths in the wire form of the
  `Restact-Write-Scope` field, for example `"agent/notes", "agent/logs"`; an empty value, a malformed list or an invalid path exits 2.
  When set, the bridge bounds every host request that can carry the field (see "Write scope" below) and refuses every tool call to a host
  that does not advertise `invocation-write-scope`. It composes with `RESTACT_MCP_FOREIGN_ACTIONS`: a call that one would send
  with `none` still goes with `none`, and one it would refuse is still refused. The scope is the same for every host of a multi-host bridge.
- A tool that a setting hides is refused if a client calls it anyway.
- `RESTACT_MCP_FILE_ROOT`: a directory. Together with `RESTACT_MCP_LISTEN` it needs
  `RESTACT_MCP_ALLOW_SHARED_LISTENER`, because every local process that reaches the listener can use
  the two tools. `put_blob` reads files from it and `get_blob` writes files
  to it. A path with `..` in it, an absolute path, or one that leaves the root through a symbolic link is
  refused.
  Unset leaves both tools out. Point it at a dedicated directory, not `$HOME`: `put_blob` reads any
  regular file under it and `get_blob` can replace one.
- `RESTACT_MCP_MAX_BLOB_BYTES`: the largest file `put_blob` sends or `get_blob` saves, and the
  largest success body `get_object`, `resources/read`, `call_function` and `call_action` (or a verb's own tool)
  return inline. A longer body is refused with an error that names this variable (an object read also
  points at `get_blob`), and the read stops at the cap. Default 26214400 (25 MiB).
- `RESTACT_MCP_MAX_SOURCE_BYTES`: the largest verb source `get_verb` returns. Default 262144. A
  larger source is an error, never truncated.
- `RESTACT_MCP_REQUEST_TIMEOUT_SECS`: the timeout for each request to the server. Default 30.

### Write scope

`RESTACT_MCP_WRITE_SCOPE` bounds what the model can write through the bridge, whoever owns the verb it calls. The host takes
`Restact-Write-Scope` only on the object and invocation routes, so each tool is in one class:

| Class | Tools | With the variable set |
|---|---|---|
| Send | `call_function`, `call_action` and every discovered verb tool, `put_object`, `delete_object`, `get_object`, `get_provenance`, `get_access`, `get_policy`, `put_blob`, `get_blob` | the request carries the scope |
| Plain | `list_objects`, `get_verb`, `verb_history`, `get_verb_access`, `list_registrations`, `get_operation` | a safe read on a route that takes no scope: sent without it |
| Refuse | `deploy_verb`, `delete_verb`, `rollback_verb`, `set_verb_policy`, `set_verb_props`, `create_schedule`, `create_subscription`, `delete_registration` | refused by the bridge, nothing sent |
| Local | `host_features` | reads discovery only |

The host refuses the field on a route it has no rule for rather than accept a bound it cannot apply, so a `Refuse` request
would change state outside the scope; the bridge refuses it instead of sending it unbounded. A schedule or subscription fires later with no
request scope, and a deploy can register lifecycle hooks, which run under their registrant (ADR-0187 D11). A call that starts a
respond-async operation keeps the scope it started under, so polling it needs none (ADR-0187 D7). A resource read is classed by the route the host will see after the URL is normalised and decoded: only a plain
`<object>:<verb>/<property>` goes without the scope, `resources/list` (`GET /act`) goes without it, and every other read (an object, `?meta`,
`<object>:<verb>`, anything with a percent escape) carries it. Under the variable, a verb-property read whose path needs a percent escape is
therefore sent with the scope and the host answers 400. `resources/read` refuses, with or without the variable, a uri whose path holds a dot
segment, a backslash, a control character or a bad escape, with nothing sent; an object whose name holds such a character is listed but not
readable as a resource, and the object tools apply their own path rules. Every tool call and every resource read to a host without
`invocation-write-scope` is refused before anything but discovery is sent; `resources/list` is refused on a single host, and in multi-host
mode it leaves that host's resources out and sends it nothing.
The host's own refusals (a write outside the scope, entry into another owner's `runs_as=owner` verb) reach the client as the host sent
them. A successful answer to a request that sent a scope carries a warning when the host's `Restact-Write-Scope` echo does not match what
was sent (paths compared exactly): on an invocation, a data tool, a blob tool, a `?meta` read and a resource read (as an added text
content). The write has already committed by then; the discovery check is the defence.

### OpenAPI document

The bridge looks for an OpenAPI document to give verb tools real schemas. In order, it uses
`RESTACT_MCP_OPENAPI`, then the `service.openapi` the server advertises in discovery, then
`<base>/openapi.json` or `<base>/openapi.yaml`. If none is found, the tools take any object. A
server that is down when the bridge starts is tried again on the next `tools/list`. When a request
carries a token, the document the server advertises at its own address is fetched again with that
token, so the schemas cover the verbs this caller can see; the token is never sent anywhere else. On a
grant context the bridge makes no request without the grant's token, so it skips the shared lookup and the
`<base>/openapi.json` probe: only `RESTACT_MCP_OPENAPI` or the advertised document, fetched with the token,
applies, and the `restact-mcp:spec/openapi` resource is absent.

- `RESTACT_MCP_OPENAPI`: a file path or `http(s)://` URL to use instead. It only adds schemas to
  tools discovery already lists; it never adds tools. When it is set, it is the only source: a local
  file that cannot be read or parsed exits 2, and a URL that fails to fetch prints a warning and
  leaves the tools without schemas, with no fallback to discovery or the probe. The document is
  loaded once at startup.
  Single-server only.
- `RESTACT_MCP_OPENAPI_<NAME>`: the same for one `RESTACT_MCP_HOSTS` entry. There is no shared
  fallback; an entry without one uses the discovery chain.

### TLS trust

An `https://` server is verified against the operating system's CA store, the same as for the rest
of the `restact` command ([ADR-0133](../../../spec/decisions/0133-client-https-trust-store.md)). A
slim container image needs the `ca-certificates` package. On Linux, `SSL_CERT_FILE` and
`SSL_CERT_DIR` replace the system store rather than add to it. There is no switch to skip
verification. An `http://` server that redirects to `https://` is refused, so configure the https
URL.

### Redirects

A request that carries the bearer follows no redirect, so a verb that answers `3xx` cannot send
the token or a request body elsewhere. `call_function`, `call_action` and the tool of a plain verb report a `302` or
`303` as a success whose `structuredContent` is `{status, location, contentType}`, with one
`HTTP <status>` line and, for a same-origin `/act/` target that `get_object` accepts, the path to read it
with; a target whose path needs percent-encoding, such as `/act/café`, gets no path.
An HTTP verb's tool reports a `302` from a function or a `303` from an action its `redirects`
grants as the result envelope described under "What the agent gets". A `301`, `307` or `308`, or a redirect not granted, is a tool
error naming the status and the target, without userinfo, query or fragment. Only requests that
carry no bearer follow redirects: discovery without a bearer and the OpenAPI document fetches.
With a bearer, a discovery `3xx` is a failure naming the status and the `Location`, which is shown
without userinfo, query or fragment. A relative `Location` is resolved against the URL of the
request that returned it.

## Troubleshooting

The bridge writes its log and warnings to stderr, each line starting with `restact mcp:` (the
`--verbose` line `* target …` is the exception). stdout is the MCP connection.

- **It exits 2 at startup.** A setting is invalid. The message names the variable.
- **The log says discovery failed at startup.** The line names the cause: a redirect (configure the
  URL it names), an HTTP status, an invalid discovery document, or an unreachable server (which includes a redirect target that did
  not answer). The bridge
  keeps running and tries again on the next `tools/list`.
- **A tool or `resources/list` fails because the answer is not JSON.** Something answered `2xx` in the
  server's place, such as a proxy's sign-in page. After a write, check what changed before sending
  it again.
- **A write succeeds with a note that the answer is not JSON.** `put_object`, `delete_object` and
  `put_blob` report any `2xx` as success, and add the note, with the media type, when its body is
  neither empty nor JSON. An accessor verb of the object may have served the write and answered in text of its own,
  or something in between, such as a proxy, may have answered. Read the object to see what changed.
- **Requests are anonymous although a token is set.** No server was chosen, so the bridge is using
  the default `http://127.0.0.1:8080` and held the token back. Set `RESTACT_URL` or
  `RESTACT_MCP_HOST_URL`.
- **The agent cannot see a verb it just deployed.** The client cached the tool list. Have the agent
  call it through `call_function` or `call_action`.
- **A verb is deployed but has no tool.** Check whether the server lists it for this caller.
  For an ordinary verb, try `call_function` or `call_action` and let the server check access.
  The bridge deliberately excludes signed webhooks.
- **A tool is missing.** Check the switch for it under [Tools and limits](#tools-and-limits), then
  `host_features`: tools that need a server feature are listed only when the server advertises it.
- **A call fails with `unexpected argument`.** A built-in tool refuses an argument its input schema
  does not list and sends the server nothing. The message names the argument. `idempotency_key` is an
  argument of `call_action`, `put_object` and `delete_object` only, and `host` exists only with `RESTACT_MCP_HOSTS`. A tool that takes
  no arguments ignores one named `random_string`, a filler parameter that a client may show a model.
- **`if_match` or `if_none_match` is refused.** The server does not advertise `conditional-requests`
  (object data) or `verb-conditional-requests` (verbs), so the bridge refuses the option rather than
  send a write that would not be checked.
- **A deploy fails with `422`.** The server rejected the source. The error points at
  `restact-mcp:guide/authoring`; the agent should read it and deploy again.
- **A call fails with "a delegation refused this call; the host's detail says which one".**
  Either this session's delegated grant does not allow the action, or the call reached a verb
  installed under a delegation that is now paused. The host's detail says which, and what ends it
  (for a paused stamp, its owner re-saving it).
  The host's own `/mcp` facet admits the same delegated token where the host advertises
  `mcp-delegated-tokens`.
- **A tool call returns a tool error naming an HTTP status from discovery.** The host answered the
  discovery fetch with a failure (a `401` or `503`, say). A problem body comes back as the problem; a
  non-problem body as an `HTTP <status>` problem line. This covers every tool, including
  `deploy_verb`, `call_function`, `call_action` and discovered-verb tools. Only a failure with no HTTP answer at all
  (connection refused, DNS, TLS), or a discovery document that does not parse or is larger than
  8 MiB, is a protocol error.

## Development

```sh
cargo build -p restact                                 # the CLI, bridge included
cargo test -p restact                                  # unit and integration tests
cargo clippy -p restact --all-targets -- -D warnings
make mcp-black-box                                     # end-to-end suites, from the repo root
```

The end-to-end suites in `cli/scripts/mcp/` (`m0-core.sh`, `m4-transport.sh`, `m7-data-blobs.sh`, `m9-admin-reg.sh`, `m10-auth-delegation.sh` and `m14-http-verbs.sh`) start a real
restactd and drive the bridge over MCP. They need `jq`, `curl` and `openssl` on `PATH`, a built
restactd, and the JavaScript runner:

```sh
cargo build -p restactd
bash scripts/build-js-runner.sh   # needs cargo-component and the wasm32-wasip2 target
```

[`DEMO.md`](../../../DEMO.md) at the repository root walks through the deploy-and-call loop by hand
against a real book library.

| Path | What |
|---|---|
| `cli/src/mcp/` | The bridge. |
| `cli/src/*.rs` | The `restact` client it builds on: the HTTP client, discovery, problems, the route builder. |
| `cli/tests/mcp_*.rs`, `cli/tests/fixtures/` | Integration tests and their OpenAPI fixtures. Unit tests sit beside the code. |
| `cli/scripts/mcp/` | The end-to-end suites and their fixtures. |
| [`DESIGN.md`](DESIGN.md) | Why the bridge works the way it does, section by section. |
| [`SPEC-GAPS.md`](SPEC-GAPS.md) | Places where the bridge needed something the REST:ACT draft does not specify. |

When you change what the bridge does, extend the end-to-end suite that covers it, and record any
decision that isn't obvious from the code in `DESIGN.md`.

## License

Licensed under the [Apache License, Version 2.0](../../../LICENSE), like the rest of restactd.
