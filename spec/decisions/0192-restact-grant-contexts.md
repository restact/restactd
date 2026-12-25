---
status: accepted
amends: [128]
summary: >-
  restact grant create makes a grant with the user's own token, redeems its client code at once and writes a grant
  context. A command or restact mcp on that context exchanges the rotating secret for a 15-minute token under a file
  lock, saving the new secret first. The secret sits in the macOS Keychain or a 0600 file. An inherited env token
  is refused there.
---
# ADR-0192 — The restact client holds a grant and exchanges for its own token (restactd#1845)

**Status.** Accepted 2026-12-03, approved by Christopher Byrd (maintainer). **Date:** 2026-12-03 · **Amends:**
ADR-0128 (D3: a third credential source, the grant context; the client still does not mint, because the server
mints at the exchange) · **Feature token:** none of its own; it reads `delegated-tokens` and
`delegated-client-actors` · **Driven by:** restactd#1845 · **Relates to:** ADR-0109 (D3, D7, D8, D12, honest
limit 8), ADR-0188 (the facet admits delegated tokens), ADR-0190 (the bridge's foreign-action gate),
restact/restact#245 (a sign-in page contract), restactd#510, restactd#527. No draft, `wit/`, x-restact schema or
registry change.

## Context

ADR-0109 lets a user hand an actor part of their authority through a **grant**: read-only unless asked
otherwise, one hour by default, 30 days at most. A **client actor** (D8) is a program on the user's machine with
no account of its own. It proves it holds the grant with a **grant secret**, which it trades for a delegated
token at `POST /act/tokens/exchange`. The token lasts at most 900 seconds. Every exchange returns a new secret
and retires the old one, and a retired secret presented again revokes the grant. So a client must run one
exchange at a time and store the new secret before it uses the token. D8 also says where the secret may live:
in a credential store bound to the program where the OS has one, otherwise in a file only its OS user can read,
with a notice to the user, and never in an environment variable the agent's tools inherit.

The host side is done, and ADR-0188 lets the `/mcp` facet admit delegated tokens. The bridge already sends
whatever bearer it is handed. What is missing is a client that gets and refreshes one: nothing under `cli/src`
calls the grants API, redeem or the exchange. Today an agent user either gives the agent their own full token or
scripts the exchange with `curl` (as `cli/scripts/mcp/m10-auth-delegation.sh` does). A token handed over in a file
or a variable dies within 15 minutes and is readable by the agent's tools meanwhile (ADR-0109 honest limit 8).

ADR-0128 D3 names two credential sources, `RESTACT_TOKEN` and the context's stored token, and says the client
does not mint. Both variables `RESTACT_TOKEN` and `RESTACT_MCP_BEARER` override every stored credential.

Facts that shape the design:

- The D8 sign-in flow needs a page that creates the grant in the user's browser. No restactd route serves one,
  and the Delegation draft does not say where the page lives or what it takes (restact/restact#245).
- A delegated token is refused `403` `delegation-bound` on the grants API, so only the user's own credential
  can create, renew or revoke a grant. Actor-side relinquishing is undecided (ADR-0109, "Not decided here").
- The host limits failed exchanges (20 per actor and 60 per source per minute), never successful ones.
- Every table in `config.toml` and `credentials.toml` denies unknown fields, so an older binary refuses a file
  that carries a new field, and every context in it with the file.
- Release targets are x86_64 and aarch64 Linux and aarch64 macOS. There is no Windows build. The macOS binary
  ships unsigned. `security-framework` is already in `Cargo.lock` through `rustls-platform-verifier`.

## Decisions

### D1. `restact` becomes the client actor itself, with the user's own token

`restact grant create` makes a PKCE pair (RFC 7636: a 43-character verifier and its S256 challenge). It creates
the grant with the user's bearer, `POST /act/tokens/grants` with `client: {label, code_challenge,
code_challenge_method: "S256"}`, and at once redeems the returned code with no `Authorization` header, `POST
/act/tokens/grants/redeem` with `{code, code_verifier}`. The host sees the same requests a sign-in page would
send, and every host rule applies. The user's bearer comes from the selected context's stored token,
`RESTACT_TOKEN` or `--token-stdin`.

Why: it works on any server that advertises `delegated-client-actors`, with no host, draft or conformance
change. The browser flow waits for restact/restact#245.

### D2. Commands

Every `grant` command runs with the user's own credential from the selected context. On a grant context it exits
2, since the host would refuse it anyway. A server that does not advertise `delegated-tokens` and
`delegated-client-actors` gives exit 3. A command that names a grant context acts on the server recorded in its
grant file; if the selected context's URL has another origin, exit 2.

| Command | What it does |
|---|---|
| `grant create AGENT [--write] [--ttl DURATION] [--label TEXT] [--token-stdin] [--force]` | Creates and redeems (D1), stores the secret (D3), writes context `AGENT` with the issuing context's URL and `allow-plaintext`. Prints the grant id, actor, read-only or write, and expiry, and the D8 notice on stderr when the store is a file. An existing `AGENT` is refused without `--force`. If redeem or storing fails, it deletes the grant before exiting. |
| `grant ls` | The user's live grants (paginated): id, actor, read-only, expiry, label, last used, and the local context that holds each. |
| `grant rm AGENT_OR_ID [--yes]` | Revokes the grant, then deletes the local secret and context (D8). |
| `grant set AGENT_OR_ID [--read-only \| --write] [--ttl DURATION] [--label TEXT]` | `PATCH`: changes or renews the grant. The host re-captures the user's current roles and scopes. Updates the local copy of the expiry and mode. |
| `context show AGENT` | Also shows the grant id, actor, read-only, expiry and store. Never the secret. |
| `context rm AGENT` | Local only. Says the grant stays live until its expiry and names `restact grant rm`. |
| `--context AGENT <command>`, `--context AGENT mcp` | Run with a token from the grant (D4). |

`--ttl` is sent as `ttl_seconds`, which the host clamps. No command prints a token or the secret. There is no
`--actor PRINCIPAL` (grants to another account are outside this record) and no `exchange` command, since all it
could do is print a token.

### D3. Where the secret lives

- **macOS:** the Keychain, as a generic password with service `restact` and account set to the grant id,
  through `security-framework`'s safe `passwords` API. No new crate and no `unsafe` of ours. A locked or missing
  login keychain (an ssh session, a CI runner) makes `grant create` and the refresh fail with exit 2, saying why.
  There is no fallback to a file, because D8 does not allow one where a bound store exists.
- **Elsewhere:** the file `grants/AGENT.toml` in the config directory (so `RESTACT_CONFIG` moves it too), mode
  0600 in a 0700 directory, opened with the owner, mode and no-symlink checks `credentials.toml` already gets.
  The D8 notice is printed at `grant create`.

Why: this meets D8 on every release target at no dependency cost. Linux Secret Service is not bound to the
program (any process of the user can read the item), so the D8 notice would still be owed, and it is absent on
headless machines, CI and containers, which would fall back to the file anyway.

### D4. The process that needs a token exchanges for it

Each `restact` command and `restact mcp` on a grant context exchanges for itself when it holds no token or the
token has under 60 seconds left. The order is fixed: take the lock, read the current secret from the store,
exchange, check the reply, save the new secret where other processes see it (D5), release the lock, make the save
durable, then use the token. The token lives only in that process's memory. One exchange runs at a time per
process; concurrent tool calls share it.

- **Reply checks.** The reply's `subject` must equal the subject recorded at creation (the ADR-0109 D3 MUST). On
  a mismatch the token is never used and the grant context is marked ended. A token is kept no longer than 900
  seconds, whatever `expires_in` says.
- **Lost reply.** After a transport error the client retries once with the same secret. If the first request
  never arrived, the retry works. If it did, the retry presents a retired secret and the host revokes the grant.
  Either way the state is clear. There is no second retry.
- **`429` or `5xx` from the exchange** rotates nothing (the host issues no token and keeps the secret). The
  command fails, exit 1, and the grant is not marked ended.
- **Ended grant.** `invalid_grant` (expired, revoked, retired secret, delegation turned off) marks the grant
  ended on disk. Every later command or tool call on that context then fails locally, exit 4, with "the grant for
  context AGENT has ended; run `restact grant create AGENT` again". A looping agent never reaches the host's
  failure limit.
- **A `401` on an ordinary call** (clock skew, a revoked grant) triggers one more exchange. If that fails, the
  grant is ended as above.
- **The bridge** takes the current token at each of its request entry points, where it already threads a
  per-request bearer into `HostClient::with_bearer`. Every host call it makes outside them, the start-up
  discovery read and the multi-route fan-out included, uses the same source. A test pins that no host call
  leaves without it. So the bridge skips the bearer-less shared OpenAPI lookup on a grant context and uses only
  an operator override or the host's advertised document fetched with the grant token. Concurrent `401`s on one
  token share a single exchange.

Why: no bearer on disk, no second process, and nothing that stops working without saying so. A one-shot command
pays one extra round trip and rotates the secret each run, which the host's failure-only limits allow.

### D5. On disk: the grant file, the lock and the save

- **No new field in `config.toml` or `credentials.toml`.** A grant context is an ordinary `[contexts.AGENT]`
  entry (`url`, `allow-plaintext`) plus `grants/AGENT.toml`. An older binary sees a context with no token and
  runs anonymous: less authority, not more.
- **`grants/AGENT.toml`** holds `format = 1`, `url`, `grant_id`, `actor`, `subject`, `read_only`,
  `expires_at`, `label`, `store` (`file` or `keychain`), `ended`, and `secret` only when the store is the
  file.
- **The file name** is the context name plus `.toml`. Context names are 1 to 64 letters, digits, `-`, `_` or
  `.`, so there is no `/`, and the suffix keeps `.` and `..` from naming a directory.
- **The secret goes only to `/act/tokens/exchange` at the grant file's `url`.** When `config.toml` gives that
  context a URL of another origin, exit 2, so an edit to `config.toml` cannot send the secret elsewhere. ADR-0128
  D3's config-trust and plaintext rules apply to create, redeem and the exchange.
- **One credential per context.** A context with both a grant file and a stored token is refused, exit 2. `grant
  create --force` removes any stored token under that name.
- **The lock** is `grants/AGENT.lock`, taken with the standard library's `File::lock` (`flock` on Linux and
  macOS, so the kernel drops it when a process dies and a crash never wedges the grant). The client waits up to
  10 seconds, then exits 2 naming the lock file. It re-reads the secret inside the lock and never keeps it in
  memory across a release. Removing a grant takes the same lock, and the lock file is never unlinked, so a
  refresh in flight cannot recreate a removed record. A command that changes `config.toml` or
  `credentials.toml` holds a second lock, `config.lock` beside `config.toml`, and takes it before a grant lock,
  never after.
- **Save before use.** Under the lock, the file store writes a temporary file and renames it over the old one;
  the Keychain store updates the item. After the lock is released, the file store syncs the file and the
  directory, and only then is the token used. A sync can take seconds on a busy disk, so keeping it outside the
  lock makes parallel commands queue only on exchanges. If saving fails, the token is dropped and the command
  fails. The grant is then stranded and the next exchange revokes it, the trade D8 accepts. If only the sync
  fails, the token is dropped too, but the saved secret stays in use.
  - The next command takes the lock as soon as the rename is done and reads the new secret from the page cache,
    so it never presents the retired one. A late sync from the first command leaves the newer record in place.
  - A process that dies between the release and its sync leaves the renamed record, which every later reader
    sees.
  - Only a machine crash in that window can lose the save. A crash before the sync finishes lost the grant
    before this order too, since the host had already retired the old secret; the file may now be empty or
    partial instead of stale, and either way the next command on the context fails and the grant is created
    again.

### D6. The user's own token beside the grant

A read-only grant restrains nothing if the agent can use the user's own token instead.

1. On a grant context, a non-empty `RESTACT_TOKEN` (commands) or `RESTACT_MCP_BEARER` (the bridge) exits 2.
   Both override every stored credential, so a variable left in the agent's environment would quietly swap the
   grant for full authority. A user who means to use one picks another context.
2. `grant create` warns when `credentials.toml` holds tokens and names `--token-stdin` (piped from a password
   manager, for example) as the way to never store one's own token.
3. The docs give the real fix on Linux: confine the agent's shell so it cannot read the restact config directory.
   A harness that sandboxes its shell tool but starts MCP servers as ordinary processes lets the bridge read the
   grant while the agent's commands cannot. The plugin docs give each harness's settings, checked against that
   harness's own docs.

Keeping the user's own context tokens in the macOS Keychain is restactd#510. It changes ADR-0128 for every user,
so it is not decided here.

### D7. Grant length

With no `--ttl` the host default applies (one hour). `grant create` prints the expiry and the renewal command
(`restact grant set AGENT --ttl 8h`). Renewal needs the user's own credential, which the agent does not hold.

Why: it keeps ADR-0109's chosen default instead of overriding it in one client.

### D8. Logout and revocation

`grant rm AGENT` is logout. It revokes on the host first (`DELETE /act/tokens/grants/{id}`) and deletes the
local state only on `204` or `404`. On any other answer, or none, it keeps the local state so the user can
retry, and exits non-zero naming the grant id and its expiry. `context rm AGENT` stays local-only, as today, and
says plainly that the grant is live until its expiry. When an operator turns delegation off (ADR-0109 D12), the
next exchange gets `invalid_grant` and the context is marked ended.

### D9. The bridge when listening, and with several hosts

Under `RESTACT_MCP_LISTEN` a grant context gives the URL only, as a stored token does today, with one stderr
line saying the grant is not used. Multi-host mode (`RESTACT_MCP_HOSTS`, `RESTACT_MCP_HOST_URL`) reads no
contexts, so grants never reach it.

Why: a listener serves anyone who can reach its port, loopback included. A grant that refreshed itself there
would hand every local process the grant for up to 30 days.

### D10. Tests, written first

- **Unit (`cli/`):** PKCE (length, S256, a known vector); the exchange form encoding and no `Authorization`
  header; reply handling (`invalid_grant` ends the grant, `429` and `5xx` rotate nothing); the subject check;
  the 900-second cap; save before use (a failing store means the token is never used); one retry after a
  transport error and no second; the lock serialising two refreshes (two threads, one file); file mode, owner
  and symlink refusals; the name-to-file mapping; no secret in `Debug`, logs or any output; the env-token
  refusal; the URL-origin check; the plaintext rule over create, redeem and exchange. Refresh timing runs
  against the `restact::testing` mock host answering `expires_in: 2`, since the host's 900 seconds is fixed.
- **Black-box CLI:** a grant leg in `scripts/cli-test.sh`, which runs on both backends. Create on an HS256 host;
  a read works and a write is refused under a read-only grant (exit 4); a `--write` grant writes and provenance
  shows `client:`; 20 parallel `restact --context agent get` runs leave the grant live; after `grant rm` the
  next call fails locally; a host with delegation off gives exit 3.
- **Black-box bridge:** `cli/scripts/mcp/m10-auth-delegation.sh` (its M17 section) in `make mcp-black-box`. On a grant context the
  bridge lists verbs, runs a function and gets `delegation-bound` for an action under read-only; a parallel CLI
  exchange rotates the secret while the bridge runs and the bridge keeps working; after `grant rm` the next tool
  call gets the ended message. its M10 section then drops its hand-written exchange.
- **plugins-e2e:** one leg that drives the bootstrap bridge with `RESTACT_CONTEXT` naming a grant context.
- **macOS:** Keychain tests behind `cfg(target_os = "macos")`, run by hand on a Mac before release.
- **Conformance:** none. This is client behaviour; `AUTHZ/DELEG-CLIENT` and `AUTHZ/DELEG-CLIENT-SUBJECT`
  already cover the server side.

### D11. What this changes in ADR-0128 and the docs

ADR-0128 D3 reads, after this record:

- A token comes from `RESTACT_TOKEN`, then from the selected context's stored token, or, on a grant context,
  from the exchange alone: the server mints it in return for the grant secret. On a grant context the first two
  are refused (D5, D6). The client still does not mint.
- "A token reaches only its own origin" covers the grant secret: it goes only to the exchange at the grant's
  recorded URL.
- "A token is never printed" covers the grant secret.

Docs that change with the code: `cli/docs/mcp/DESIGN.md` (its "never mints, validates, or exchanges tokens"
sentence stays true of the listening bridge; the stdio wording gains the grant-context case),
`cli/docs/mcp/README.md`, `docs/cli.md` (the commands, the token section, the exit codes),
`docs/guides/ai-agents.md`, the `restact-client` plugin README and cheat-sheets (then `make plugins-sync`), and
`docs/architecture/subsystems/mcp-bridge.md` if its sources move.

## Threat model

- **The agent itself**, misled by a prompt injection or just wrong, holds the grant: read-only unless the user
  chose `--write`, never more than the user (the host's snapshot), never past the expiry. It cannot create, renew
  or widen a grant: the host refuses a delegated token on the grants API. If its shell can read the Linux secret
  file it can exchange the secret, but the next exchange by either side revokes the grant, and the secret opens
  that grant only. If its shell can read `credentials.toml`, it has the user's full authority (see Residual risk).
- **A verb or an object value** the agent reads learns nothing new. A verb never sees the client's bearer, the
  secret goes only to the exchange on the grant's own origin, and no redirect is followed.
- **A hostile server at the grant's URL** was chosen by the user at creation, and the secret goes nowhere else.
  The subject check and the 900-second cap bound what its replies can do to the client.
- **Another local process** of the same OS user can do what the agent can. The lock only stops honest processes
  from revoking the grant by accident.

Every authority check stays on the host. The client adds no authority: a delegated request is bounded by the
grant, and the grant by the user. No invariant in `CLAUDE.md` is weakened.

## Alternatives considered

- **Browser sign-in now (D1).** About 300 lines in the CLI plus a page on each server, and the page's address and
  parameters would need a Delegation draft change. It serves the user who can sign in only through a browser.
  Deferred to restact/restact#245, not rejected. Doing both now costs both and still waits on the draft.
- **`restact login` and `logout` (D2).** Shorter, but "login" reads as the user signing in, which `context add`
  already does. **Only `context add --grant`:** smaller help, but listing, renewing and revoking would still need
  `curl`.
- **The `keyring` crate on every OS (D3).** Its Linux store adds 39 crates not in our lock, proc-macros included,
  for a store that is not bound to the program and is missing on headless machines. Windows Credential Manager
  has the same weakness, and Windows is not a release target. **A file on every OS:** breaks D8's MUST on macOS.
  **The file under `$XDG_STATE_HOME`:** the textbook place for state, but a second directory to protect, deny to
  the agent and relocate in tests, and `RESTACT_CONFIG` would no longer move everything. It lost narrowly.
- **A helper that keeps a token file fresh (D4).** A second long-lived process, a bearer on disk (ADR-0109 honest
  limit 8), and a bridge that fails at the next expiry with no warning when the helper dies. **A wrapper that
  passes the token in an environment variable:** dead after 15 minutes and inherited by the agent's tools.
- **A grant table in `credentials.toml` (D5).** It would rewrite the user's own tokens every 15 minutes and break
  older binaries. **JSON instead of TOML:** a second parser for one file, for no gain.
- **Revoking by presenting a retired secret on purpose (D8).** It would make every revocation look like a theft.
- **An 8-hour CLI default, or a required `--ttl` (D7).** The first overrides the ADR's default in one client; it
  is a fair taste call. The second is one more thing to type.
- **Refreshing a grant in the listening bridge (D9).** Hands the grant to every process that can reach the port.

## Consequences

- An agent user gets a scoped, self-refreshing credential with one command and no `curl`.
- A third kind of file sits in the config directory. Dotfile tools that sync `~/.config` copy it, as they copy
  `credentials.toml` today. The layout is hard to change after release, because the plugin pins a release binary
  and old and new binaries share the directory; `format = 1` leaves room for one change.
- A lost exchange reply or a failed save ends the grant, and the user runs `grant create` again.
- No CI job runs on macOS, so the Keychain store is checked by hand before release; a hosted macOS job needs a
  maintainer's approval.
- restact-js advertises no delegation, so `grant create` against it exits 3. If a JS client ever reads these
  files, D5's format becomes a shared contract and is written down as one.

## Implementation plan

Four PRs, each opened with test-engineer's failing tests, then the implementer, then code-reviewer.

1. **Library and commands, file store** (`cli/` only): a new `cli/src/grant.rs` (PKCE, create and redeem,
   exchange, refresh, lock, the store interface, the file store), the `grant` subcommands, `context show` and
   `rm`, grant-context resolution and the env-token refusal in `cli/src/config.rs`. `ring`, already an optional
   dependency, joins the `cli` feature for SHA-256 and random bytes. Two implementer dispatches: the library, then
   the commands.
2. **Bridge** (mcp-engineer): `cli/src/mcp/target.rs`, `mod.rs` and the token source at the bridge's entry
   points, with the M17 section of `m10-auth-delegation.sh`.
3. **macOS Keychain store**, checked by hand on a Mac.
4. **Docs and plugins** (docs-keeper): D11's list. The `restact-pins.env` bump follows the next release.

## Channel reach (consumer ADR-0052)

- **HTTP API:** none. The host is unchanged. The client uses only the draft's wire (grants, redeem, exchange), so
  it works with any server advertising `delegated-tokens` and `delegated-client-actors`, and exits 3 elsewhere.
- **`restact mcp`:** gains the grant context over stdio with self-refresh (D4), refuses an inherited env bearer
  on it (D6), and uses the URL only when listening (D9). It talks to `/act`, not to the host's `/mcp` facet, so
  it does not need `mcp-delegated-tokens`.
- **`plugins/`:** the `restact-client` plugin starts the bridge with no context flag, so a grant context reaches
  it through `RESTACT_CONTEXT`. Whether `.mcp.json` should name a context is settled in the docs PR, and
  `restact-pins.env` must name a release with this work before the plugin docs point to it.
- **Executor backends and stores:** no host change, so in-process and process isolation and the Mem, Fs and
  PostgreSQL stores are untouched. The `cli-test.sh` grant leg runs on both backends.
- **Off switch:** nothing changes until a user runs `grant create`. With delegation off, creation exits 3 and an
  existing grant context ends at its next exchange.

## Residual risk

- **A grant narrows only an agent that cannot read the user's own token.** `credentials.toml` is mode 0600 but
  the agent runs as the same OS user. D6 closes the environment path and points to confinement; the file itself
  stays readable to an unconfined agent. Keychain storage for those tokens is restactd#510.
- **On Linux the grant secret is readable by any process of the user.** Rotation turns a theft into a revocation
  at the next exchange; it does not prevent the theft (ADR-0109 honest limit 8).
- **macOS:** the binary is unsigned and has no hardened runtime, so a process of the same user can start
  `restact` with `DYLD_INSERT_LIBRARIES` or swap the binary and read the item. Each upgrade changes the code
  hash and macOS asks the user again. Signing is restactd#527. The binding still stops a plain `security
  find-generic-password` from the agent's shell: that prompts the user.
- **`flock` on an NFS home directory** is emulated and weaker; two machines sharing one home can race and
  revoke the grant.
- **Off Unix** the owner and mode checks assume a safe file. That matters only if Windows becomes a release
  target.
- **A user who can sign in only through a browser** (behind an authenticating proxy) cannot use the direct flow
  until restact/restact#245 lands.

## Amendment (2026-12-15, restactd#2168): the save's syncs run after the lock is released

Approved by Christopher Byrd. A refresh releases the lock after the rename and syncs the grant file afterwards,
still before it uses the token (D4, D5). With the syncs under the lock, twelve parallel commands on a busy btrfs
disk queued past the 10-second lock wait.

## References

- ADR-0109 (D3 exchange, D7 refused surfaces, D8 client actors, D12 off switch, honest limit 8), ADR-0128 (D3, D4,
  D5), ADR-0188, ADR-0190.
- The Delegation draft: the grants API, the token exchange, §Client actors.
- RFC 8693 (token exchange), RFC 7636 (PKCE), RFC 8252 (native apps), RFC 9700 (refresh-token rotation).
- restactd#1845, restact/restact#245, restactd#510, restactd#527.
- Code: `host/src/grants.rs` (TTLs, failure limits, exchange, redeem), `cli/src/config.rs` (checked open, token
  precedence), `cli/src/context.rs` (context names), `cli/src/mcp/target.rs` (bridge bearer and listening rule),
  `cli/src/client.rs` (no redirects), `cli/docs/mcp/DESIGN.md`, `docs/cli.md`.
