# Security model

restactd treats every upload as potentially malicious. The host limits what uploaded code can do at each stage, from deployment through execution.

## Threat model

The assets are the host process, other tenants' data and compute, and the secrets the host holds. The attacker is a caller who can upload a verb (where policy allows it) and invoke verbs, and who controls the verb's code, input and the data it writes. The attacker has no access to the host's operating system, the network between operator and server, or the operator's configuration.

Wasmtime isolates uploaded code from the host. Uploaded components and scripts are untrusted.
The host, Wasmtime and the shared interpreters belong to the [trusted computing base](#trusted-computing-base).

## Layers

### Sandbox

Uploaded components run in Wasmtime. JavaScript and Python run inside shared WebAssembly
components that interpret the scripts. No world offers sockets, and the filesystem interface
has no directories. The host rejects disallowed component imports at upload with `403`.

### Capability confinement

- A compiled verb can use only interfaces its component imports. Each script has its own
  grants even though its runner imports a wider set of interfaces. The host also checks
  declared call targets and policies. See [Capabilities and budgets](../concepts/capabilities-and-budgets.md).
- The `object` capability and the HTTP data plane share their access checks. The host evaluates
  object policies and property ACLs for the principal the verb runs as. An object without
  a `$policy` is read, written and deleted by its owner only; one that `anonymous` owns is readable by everyone.
- Functions cannot write, publish or call actions. The host enforces these rules at runtime
  even when an interface offers both read and write operations.

### Metering

Both executors limit fuel, wall-clock time and memory for every invocation. The host caps the limits an uploader requests at the operator's ceilings. Operators also set per-tenant quotas on fuel, calls and storage. Composed calls share one budget across the entire call tree. The host limits depth and fan-out and checks for cycles. See [Capabilities and budgets](../concepts/capabilities-and-budgets.md#metering).

### Run as the caller

By default, a verb acts as the caller. A composed call passes that authority to the next verb.
If the next verb was deployed with `runs_as=owner`, the host first checks whether the calling
principal may execute it. It then runs that verb with the verb owner's subject alone, without
the owner's roles, groups or scopes. This can permit a write the original caller could not make
directly. For ordinary invocations, the host charges the entire call tree to the original
caller. For verified webhook deliveries, it charges the verb owner's separate webhook account.

Lifecycle hooks run as their deployer. Schedules and subscriptions run as their registrant.
When these operations or an owner-run verb pass a named principal's permissions to other
verbs, the host checks both who owns the target and who wrote its current code. These
checks also cover the target of a schedule or subscription. They prevent someone with a
write share or delegated token from replacing a helper and having it run with someone
else's authority.

An uploaded helper that inherits those permissions must have been saved by its owner
with their own full credential. It must belong to the principal lending the permissions
or to the owner recorded for that exact call. A wildcard or a more specific definition
by a different owner cannot introduce a new owner into the chain. Native verbs are
exempt. A helper that runs as its own owner switches authority and starts a new chain.
See [Lent authority](../concepts/identity-and-authority.md#lent-authority).

To restrict where a verb can write on your behalf, send `Restact-Write-Scope` (feature `invocation-write-scope`). The host returns `403` for any write the call tree makes as the caller outside the listed path prefixes, including through composed verbs and asynchronous operations. It also refuses to enter another owner's `runs_as=owner` verb or call a connector the caller doesn't own.

This prevents a confused deputy from using the caller's permissions to write elsewhere. The scope never grants access. It places no additional limits on reads or on writes within the listed prefixes. See [Write scope](../http-api.md#write-scope-invocation-write-scope).

An operator can limit whose code runs with a signed-in caller's authority. With `RESTACT_TRUSTED_AUTHORS` set, a verb that holds `object`, `compose`, `event` or `llm` runs as such a caller only if the caller or a listed author owns it and saved its current code. The check runs for every verb in a call, on both executors. It does not protect the input a caller sends to a verb, and it trusts all code of a listed author. See [Trusted authors](../concepts/identity-and-authority.md#trusted-authors).

### Anonymous mutation

Once any authentication is configured, anonymous callers can read public data and invoke public actions. Deploys, management writes and direct data-plane `PUT`, `PATCH` and `DELETE` requests return `401`. A public verb can still change what `anonymous` owns for them, except the objects startup [seeding](../seeding.md#what-the-host-does) wrote, whose `owner` does not match an anonymous caller for a write or a delete. With no authentication configured, the server is open by design and meant for loopback only. A non-loopback bind with no authentication refuses to start unless `RESTACT_ALLOW_UNAUTHENTICATED_BIND` is set.

### Request admission

Every request's `Host` header must be a loopback name or listed in `RESTACT_ALLOWED_HOSTS`, which stops DNS-rebinding pages from reaching the server. `/healthz` and `/readyz` are exempt, so probes that address the container by IP work. A non-loopback bind without that list refuses to start. Browser-origin writes and, while the MCP facet is mounted, every `/mcp` request from another origin are refused unless `RESTACT_CORS_ALLOW_ORIGIN` admits the origin. Global limits cap in-flight requests and concurrently executing verbs, and requests have a timeout that also covers the body transfer.

### Authentication

Identity comes from a verified OIDC token (RS256 or ES256, with the algorithm pinned from the signing key and a mandatory audience), an HS256 token (which must carry `exp` and may not live longer than `RESTACT_JWT_MAX_TTL_SECS`, seven days by default), or a trusted header from a proxy. OIDC and proxy authentication both work without an HS256 secret. If a JWKS refresh fails, cached keys remain usable and a token requiring an unknown key cannot pass OIDC verification. All three OIDC variables (issuer, JWKS URL and audience) are required: setting only some of them, or any to an empty value, refuses boot and names what is missing. The JWKS URL must be `https://` (plain `http://` only to a loopback address), and the boot line `auth: OIDC/JWKS verification enabled …` confirms it. Roles and groups come from the one claim each that the operator names (`roles` and `groups` by default), and a claim that is not a list of strings gives none. The host trusts what the provider puts there, so a claim that users can edit lets them choose their roles. A set-but-unusable JWT secret or trusted-header setting refuses boot too, so a host never starts with auth silently off. The trusted identity, roles, groups and scopes headers are unsigned, so they are safe only when the server is reachable solely through a proxy that removes the client's copy of each one, including one the proxy does not set itself.

The `/mcp` facet authenticates each `POST` on its own, before it reads the message, and answers a credential that fails verification with an HTTP `401`. It admits a delegated token while delegation is on and gives each tool the outcome of the equivalent HTTP request made with it, so a read-only grant refuses an action there as it does over HTTP. It refuses a path-scoped sub-token. A read-only grant limits changes only: an agent holding one still reads whatever its subject can read, including verb output and object values other principals wrote.

An operator can refuse one subject with `restactd subject refuse`. Every kind of credential for it then fails as an invalid one does, its open event streams end, and no schedule, subscription, lifecycle hook or `runs_as=owner` verb starts as it. The list is kept in the store, outside every object and capability, and a server that cannot read it keeps refusing the names it knows. See [Refuse a subject](../operate/storage.md#refuse-a-subject).

### Process isolation

With `RESTACT_ISOLATION=process`, each request runs in a separate worker subprocess, so tenants do not share a process address space. The worker carries the full principal and applies the same limits, and the full conformance suite passes on both backends. The compile cache is sealed with an HMAC and checked before each load, and only the server holds the key or touches the cache: a worker asks the server for each component and gets it re-sealed under a key made at boot, so an escaped, confined worker cannot plant an entry anyone else loads. On Linux each worker also starts from an empty environment, marks itself non-dumpable and confines itself with a Landlock domain and a seccomp filter before it reads a request, so an escaped worker reaches the store and little else: not the parent's environment, the signing secret, the secrets files, the identity key, the compile-cache key or cache, this binary (no rule grants execute and the filter refuses exec and new processes, so a worker runs no other program) or the server user's other files. What stays is the same operating-system user, the store and its credentials, and, where confinement is `best-effort` without Landlock or `off`, the key file. Under the default setting a host that cannot apply that refuses to start. [What process isolation buys](../project/limits.md#what-process-isolation-buys) lists what stays reachable.

### Egress mediation

A verb has no network access. When the host makes an outbound call on a verb's behalf, such as for the `llm` interface, the host does the work:

- The destination must match an operator allowlist on the declared name. The host resolves it once, checks every resolved address against blocked ranges, and pins one, so DNS cannot rebind between check and use. Redirects are refused, and TLS verification is on.
- The credential is stored as a secret, spliced in by the host at send time, and never visible to the verb. Secret values are zeroed on drop and never printed. A value enters only with `PUT /secrets/<name>` ([Secrets](../http-api.md#secrets)), which no verb and neither MCP surface can reach.
- Request and response sizes, time and call counts are bounded and metered per principal.
- A server configured with an egress allowlist but no secrets, or without a connector prefix, refuses to start.
- Connector records must be governed so that only their owner can change them, both at call time and when they are created. No verb can create, change or delete a record under the connector prefix, whoever calls it.

### Secrets handling in logs

Caller-, guest- and deployer-chosen values are escaped before they reach a log line, so they cannot forge entries. Credentials embedded in operator-configured URLs are stripped before logging.

### Storage

PostgreSQL connections require TLS by default. Weaker modes are refused unless you set the explicit plaintext opt-out, which is intended for loopback development. A durable data directory that cannot be opened stops the server rather than silently falling back to memory.

The compile cache is bounded while the host runs, so a flood of uploads cannot fill its disk.

Memory for loaded components is bounded the same way. Each process keeps at most `RESTACT_LOADED_COMPONENTS_MAX_BYTES` of them, each charged twice its compiled image plus a term for every function, export, type and instantiation the engine builds from it, counted from the compiled form so a few kilobytes of upload cannot hide a large heap; a component charged over twice the artifact cap is refused at deploy. Eviction is by fair share: a principal's entries go first once it holds more than its share and someone else needs room, and the key that pays for a load is the caller whose request caused it (the writer, for a lifecycle hook), not the owner of a verb merely because someone else's request loaded it (a deploy is charged to the deployer, a schedule to its registrant). A reload that must compile takes a turn in the deploy queue, shared by every caller waiting on it, so rotating among many verbs cannot hold the compile slot ahead of other callers' deploys. Under process isolation a worker takes the host's bound in its request, and the host itself keeps loaded only the script runners and the hooks that data-plane writes fire.

## Trusted computing base

These components must be correct for the guarantees above to hold:

- The host (`restactd`), including its HTTP layer, policy engine and executor.
- Wasmtime, the WebAssembly runtime.
- The two runner components, QuickJS and monty, which interpret all script verbs. Every script verb shares a runner, so a runner defect would affect all of them. They are built once and the host loads them from files you choose. The QuickJS runner builds against a vendored, patched QuickJS whose native builtins honour the interrupt; that bounds a fuel-less embedder's loops, not restactd's, which meters fuel. The builtins it does not yet cover are listed in `examples/js-runner/quickjs/POLL-INVENTORY.md`, each with an issue.
- Native verbs registered by an embedding program, which run as trusted host code.

## Known limitations

These are places where the guarantees above stop. Each is a property of the current design, not a configuration mistake.

### Not independently audited

No third party has audited restactd. The guarantees on this page are the intended design, backed by the project's own tests, and they still need outside review. See [Limits](../project/limits.md#what-the-sandbox-does-not-cover).

### Side channels

The default backend runs every verb inside the host process, so concurrent invocations share that process's address space and its CPU caches. The sandbox keeps a verb from reading another tenant's memory through the host's interfaces. It does not stop a microarchitectural side channel such as Spectre. Verb clocks are floored to 1 ms with no jitter, which removes the cheap timer. A verb that spins to a tick edge and counts iterations can still recover finer timing, so the floor raises the cost of a timing attack and does not remove it. Randomness is not withheld.

`RESTACT_ISOLATION=process` runs each invocation in its own worker process, so tenants no longer share an address space with each other or with the host's secrets. The workers still run on the same machine: they share the CPU, its caches and the kernel, run as the same operating-system user and open the same store. On Linux each worker is confined by Landlock and a seccomp filter on sockets, exec and new processes, which narrows what an escaped worker can reach but does not filter its other syscalls or change what it shares with its neighbours. Process isolation narrows a Spectre-class attack and does not close it. It is not a boundary against a co-resident attacker with a precise timer on the same cores. Operators who cannot accept that should keep mutually distrusting tenants on separate hosts. There is no microVM backend. The [process isolation](../project/limits.md#what-process-isolation-buys) note lists what else a worker shares with the host.

### Shadowed verbs

Resolution picks the most specific definition that matches the object's path. A literal segment beats an `{id}` wildcard, so `ws/bobws:pageView` replaces `ws/{id}:pageView` for that one object, and an upload at a more specific route replaces a native verb on the paths it matches, when the embedder registered that native with `Shadow::Allow`. By default the host refuses such an upload, and refuses every write at a native verb's own route. This is how a user customizes their own object, and it also means the verb that runs is not always the one a caller expects. The same rule applies to the accessor verbs (`:get`, `:list`, `:update`, `:set`, `:create`, `:delete`) that serve the plain `GET` and `PUT` of an object, so a shadowing accessor can answer for the object's data.

By default, invoking a verb on someone else's object runs code the object's owner chose with the caller's own authority. If the owner deployed the shadow with `runs_as=owner`, it runs with the owner's authority instead, and the caller has still asked for something other than they expected. What limits this:

- A deployed verb is private to its deployer. One made by [saving code over an inherited verb](../http-api.md#overriding-an-inherited-verb) keeps that verb's audience and is reachable at once. Any other shadow reaches other callers only after its owner grants them `execute`.
- On a host with authentication, the default `strict` binding mode refuses a verb deployed on an object the deployer does not own, or may not write. Under `implicit` binding, which is the default only without authentication, any caller can define a verb at a route nothing is registered at, including under another principal's objects.
- A read-only delegated grant admits only function invocations, so a shadow it reaches can return false output but cannot change state. A path-scoped sub-token runs no verb and no accessor: it reads the stored representation of an object directly.

An operator's own `PUT`, `PATCH`, `POST` or `DELETE` on an object does not run an accessor that somebody else owns or wrote until the operator chooses to, unless it is native or trusted by `RESTACT_TRUSTED_AUTHORS` ([HTTP API](../http-api.md#an-operators-object-write-and-accessor-verbs)).

An object's owner can shadow a verb the collection's owner deployed. The server offers no way to seal a definition against shadowing. Clients should treat verb output as untrusted when they don't own the object. Operators decide who may own the objects that shared verbs run against and, in doing so, who may define verbs there.

### Uploaded code is not scanned

The host checks a component's imports against the offered set and nothing else. It does not sign modules and does not inspect their code, so it cannot tell whether an upload is malicious, including code written by a model. The sandbox and the budgets are the defence, not review of the code.

### Route scan on PostgreSQL management writes

On PostgreSQL, an instance-path management write whose exact key is absent scans the stored routes under its first path segment before the write is applied. Anonymous and out-of-scope callers are refused first, so the scan is paid only by an authenticated, in-scope caller for their own request, and its cost grows with the routes under that segment. Operators who want to bound it can rate limit management writes at the proxy.

### Object ownership is first-writer-owns

On a fresh authenticated host, the first user to create an ungoverned collection root owns that root and can define wildcard verbs there. Other users can own individual objects below it and still invoke those verbs. Seed the roots as the operator before users arrive. See [Who may define a verb where](../configuration.md#who-may-define-a-verb-where) and [Audit a store for ancestor claims](../operate/storage.md#audit-a-store-for-ancestor-claims) for finding claims already made.

An operator can limit who creates. `RESTACT_CREATION_ALLOW` lists the accounts that may create an object where no governing anchor reaches the path, and `RESTACT_REGISTRATION_ALLOW` those that may create a schedule or a subscription. Both only refuse. A verb that runs as its caller is judged as the caller, so an unlisted account cannot create through another owner's public verb; a `runs_as=owner` verb of a listed owner can create for others. A role, group, scope or claim entry does not admit a `runs_as=owner` verb, a lifecycle hook or a firing. The startup seeds and the usage rows of an llm budget are exempt. Removing an account from the registration list does not stop its existing schedules and subscriptions.

Below a governing anchor (`inherit: true`), the anchor's `create` list, or its `write` list where it has none, says who may create. `creator` in its `write` or `delete` gives the owner of an object rights over that object's data, and none to bind a verb to it or to set a `$policy`, so an author cannot attach code that runs for a later reader or shut a moderator out. See [Who may create below a folder](../concepts/identity-and-authority.md#who-may-create-below-a-folder).

One limit stays: an unlisted account that owns a stored object no anchor governs can mark it `inherit: true` and create below it. It needs an object made before the list was set, or one made for it.

## Operator responsibilities

The server cannot enforce these for you:

- Configure authentication before exposing the server beyond loopback.
- Terminate TLS in front of the server and set `RESTACT_ALLOWED_HOSTS` to the names clients use.
- Keep the trusted-header mode behind a proxy that removes the client's copy of every trusted header (identity, roles, groups, scopes), or use OIDC.
- Decide who may deploy verbs, and seed collection roots before users arrive. Object ownership is first-writer-owns.
- Set quotas and request ceilings that fit your load, and use a durable store.
- Protect the secrets backend, the JWT secret and the compile cache key.
- Work through the [Production checklist](../operate/production.md).

## Reporting a vulnerability

Report a suspected vulnerability privately, using GitHub's private vulnerability reporting on the restactd repository. Please do not open a public issue for a security problem.
